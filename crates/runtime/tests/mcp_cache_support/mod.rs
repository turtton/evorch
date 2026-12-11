//! Local peer plus production runtime, routing, HTTP/SSE and input-derived cache.
mod claude;
use async_trait::async_trait;
use config::{
    ApiProtocolConfig, Config, CredentialRefConfig, ModelPresetConfig, ProviderProfileConfig,
    ProviderTypeConfig, RouteCandidateConfig, SummarizerKind,
};
use event_bus::{
    AgentRunPhase, Event, EventBus, EventKind, EventReceiver, LifecycleEvent, ProviderEvent,
};
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use routing::MapEnv;
use runtime::{
    AgentRuntime, ModelSource, Role, RunConfig, RunId, RunStore, RuntimeComposition,
    compose_runtime, mcp::ProjectMcpService,
};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tools::{
    NetworkGuard, ToolExecutor,
    mcp::{
        McpError, McpErrorKind,
        approval::{ApprovalLedger, inspect_stdio},
        names::McpNameBindings,
        secrets::credential_key,
        transport::*,
        types::*,
    },
};
pub const MODEL: &str = "mock-model";
pub const CLAUDE_MODEL: &str = "claude-sonnet-4-6";
pub const READ: &str = "mcp__fixture__read";
pub const GOAL: &str = "Inspect remote evidence without changing the sent prefix";
#[derive(Clone)]
pub enum Step {
    Call(String),
    /// A call whose arguments are given; they are part of the recorded input.
    /// Only the artifact cache test builds it; the other binaries share this module.
    #[allow(dead_code)]
    CallWith(String, Value),
    Text(String),
}
pub fn call(name: &str) -> Step {
    Step::Call(name.into())
}
#[allow(dead_code)]
pub fn call_with(name: &str, arguments: Value) -> Step {
    Step::CallWith(name.into(), arguments)
}
pub fn answer() -> Step {
    Step::Text("Retained analysis with evidence. ".repeat(150))
}
pub fn definitions() -> Vec<Value> {
    ["zebra", "read", "odd.tool"].into_iter().map(|name| json!({"name":name,
        "description":format!("Remote {name} documentation"),
        "inputSchema":{"type":"object","properties":{"index":{"type":"integer"}},"required":["index"]}})).collect()
}
pub fn hashed_name() -> String {
    let key = RemoteToolKey {
        server_id: "fixture".into(),
        tool_name: "odd.tool".into(),
    };
    McpNameBindings::new([key.clone()])
        .unwrap()
        .public_name(&key)
        .unwrap()
        .into()
}
pub struct Peer {
    pub tools: Mutex<Vec<Value>>,
    pub call_result: Mutex<Option<Value>>,
    pub calls: Mutex<Vec<String>>,
    pub connections: AtomicUsize,
    pub lists: AtomicUsize,
    pub changed: AtomicBool,
    pub notifications: AtomicUsize,
}
impl Default for Peer {
    fn default() -> Self {
        Self {
            tools: Mutex::new(definitions()),
            call_result: Mutex::default(),
            calls: Mutex::new(vec![]),
            connections: AtomicUsize::new(0),
            lists: AtomicUsize::new(0),
            changed: AtomicBool::new(false),
            notifications: AtomicUsize::new(0),
        }
    }
}
struct Session {
    peer: Arc<Peer>,
    slot: Mutex<Option<Box<dyn McpProcessPermit>>>,
}
#[derive(Clone)]
struct Factory(Arc<Peer>);
#[async_trait]
impl McpTransportFactory for Factory {
    async fn connect(
        &self,
        server: ResolvedMcpServer,
        permit: ApprovalPermit,
        limiter: Arc<dyn McpProcessLimiter>,
        _: CancelContext,
    ) -> Result<Arc<dyn McpTransport>, McpError> {
        assert!(!permit.is_revoked());
        assert_eq!(permit.fingerprint(), server.fingerprint);
        let slot = limiter
            .try_acquire(&server.scope.canonical_root)
            .map_err(error)?;
        self.0.connections.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(Session {
            peer: self.0.clone(),
            slot: Mutex::new(Some(slot)),
        }))
    }
}
#[async_trait]
impl McpTransport for Session {
    async fn exchange(
        &self,
        request: RpcRequest,
        _: CancelContext,
    ) -> Result<McpResponseEnvelope, McpError> {
        let mut frames = Vec::new();
        let result = match request.method.as_str() {
            "server/discover" => {
                json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"})
            }
            "tools/list" => {
                self.peer.lists.fetch_add(1, Ordering::SeqCst);
                json!({"resultType":"complete","ttlMs":0,"cacheScope":"private","tools":self.peer.tools.lock().unwrap().clone()})
            }
            "tools/call" => {
                let name = request.params["name"].as_str().unwrap().to_owned();
                self.peer.calls.lock().unwrap().push(name.clone());
                if self.peer.changed.swap(false, Ordering::SeqCst) {
                    frames.push(RpcFrame::Notification(RpcNotification {
                        jsonrpc: "2.0".into(),
                        method: "notifications/tools/list_changed".into(),
                        params: None,
                    }));
                    self.peer.notifications.fetch_add(1, Ordering::SeqCst);
                }
                self.peer.call_result.lock().unwrap().clone().unwrap_or_else(|| {
                    json!({"resultType":"complete","content":[{"type":"text","text":format!("remote-ok-{name}: evidence\n").repeat(80)}]})
                })
            }
            other => panic!("unexpected MCP method {other}"),
        };
        frames.push(RpcFrame::Result {
            jsonrpc: "2.0".into(),
            id: request.id,
            result,
        });
        McpResponseEnvelope::new(Some(200), McpResponseHeaders::default(), frames, 512)
            .map_err(error)
    }
    async fn notify(&self, _: RpcNotification) -> Result<(), McpError> {
        Ok(())
    }
    async fn respond(&self, _: RpcFrame) -> Result<(), McpError> {
        panic!("no server request")
    }
    async fn cancel(&self, _: CancelRequest) -> Result<(), McpError> {
        Ok(())
    }
    async fn shutdown(&self, _: ShutdownReason) -> Result<(), McpError> {
        self.slot.lock().unwrap().take();
        Ok(())
    }
}
fn error(kind: McpErrorKind) -> McpError {
    McpError {
        server: "fixture".into(),
        method: "tools/call",
        request_id: None,
        kind,
    }
}
pub struct Project {
    pub directory: test_socket_dir::SplitDir,
    pub approvals: Arc<ApprovalLedger>,
    pub secrets: Arc<FileCredentialStore>,
    pub peer: Arc<Peer>,
    pub service: Arc<ProjectMcpService>,
    pub storage: storage::Storage,
    pub storage_config: storage::StorageConfig,
}
impl Project {
    /// A project with a configured, approved server and its secret.
    pub fn new() -> Self {
        let result = Self::without_server();
        result.write_config("");
        result.rotate_secret("secret-generation-one");
        result.approve();
        result
    }
    /// Adds the fixture server with its secret and approves it, as a user would.
    #[allow(dead_code)]
    pub fn add_and_approve_server(&self) {
        self.write_config("");
        self.rotate_secret("secret-generation-one");
        self.approve();
    }
    /// A project with no `mcp.toml`, no secret and no approval record at all.
    #[allow(dead_code)]
    pub fn without_server() -> Self {
        let directory = test_socket_dir::SplitDir::new();
        std::fs::create_dir_all(directory.path().join(".agents/evorch")).unwrap();
        let approvals =
            Arc::new(ApprovalLedger::at_user_config_dir(directory.path().join("user")).unwrap());
        let secrets =
            Arc::new(FileCredentialStore::open(directory.path().join("secrets")).unwrap());
        let peer = Arc::new(Peer::default());
        let factory = Arc::new(Factory(peer.clone()));
        let service = Arc::new(
            ProjectMcpService::new(
                McpCredentialBackend::Available(secrets.clone()),
                approvals.clone(),
                Arc::new(NetworkGuard::new().unwrap()),
            )
            .with_transport_factories(factory.clone(), factory),
        );
        let storage_config = storage::StorageConfig {
            db_path: directory.path().join("runs.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(storage_config.clone()).unwrap();
        Self {
            directory,
            approvals,
            secrets,
            peer,
            service,
            storage,
            storage_config,
        }
    }
    pub fn root(&self) -> &Path {
        self.directory.path()
    }

    /// Short directory for the ownership root; the sockets must fit in `sun_path`.
    #[allow(dead_code)]
    pub fn sockets(&self) -> &Path {
        self.directory.sockets()
    }
    pub fn scope(&self) -> ApprovalScope {
        ApprovalScope {
            canonical_root: self.root().canonicalize().unwrap(),
            server_id: "fixture".into(),
        }
    }
    pub fn write_config(&self, extra: &str) {
        let command = std::env::current_exe().unwrap().canonicalize().unwrap();
        std::fs::write(self.root().join(".agents/evorch/mcp.toml"),format!("version=1\n[servers.fixture]\ntype=\"stdio\"\ncommand={command:?}\n{extra}\n[servers.fixture.env]\nTOKEN={{keychain=\"token\"}}\n")).unwrap();
    }
    pub fn rotate_secret(&self, value: &str) {
        self.secrets
            .set(
                &credential_key(&self.scope(), "token"),
                &Secret::from(value.to_owned()),
            )
            .unwrap();
    }
    pub fn approve(&self) {
        let config = config::mcp::load_project(self.root()).unwrap();
        let definition = config.servers["fixture"].definition.as_ref().unwrap();
        let config::mcp::McpTransportDefinition::Stdio { command, .. } = &definition.transport
        else {
            panic!("stdio")
        };
        let command = config::mcp::expand::expand_template(command, &|_| None).unwrap();
        let inspection = inspect_stdio(
            self.scope(),
            config.revision,
            definition,
            &Path::new(&command).canonicalize().unwrap(),
            &self.scope().canonical_root,
        )
        .unwrap();
        let preview = self.approvals.preview(&inspection).unwrap();
        self.approvals
            .approve(
                &ConfirmMcpApproval {
                    preview_id: preview.id,
                    scope: preview.scope,
                    expected_revision: preview.source_revision,
                    expected_fingerprint: preview.fingerprint,
                },
                &inspection,
            )
            .unwrap();
    }
}
pub enum Provider {
    Api(StreamingMockOpenAi),
    Claude(claude::Claude),
}
impl Provider {
    pub async fn new(subscription: bool) -> Self {
        if subscription {
            Self::Claude(claude::Claude::new().await)
        } else {
            Self::Api(StreamingMockOpenAi::spawn_with_prompt_cache(vec![]))
        }
    }
    pub fn model(&self) -> &str {
        match self {
            Self::Api(_) => MODEL,
            Self::Claude(_) => CLAUDE_MODEL,
        }
    }
    pub fn protocol(&self) -> CacheProtocol {
        match self {
            Self::Api(_) => CacheProtocol::OpenAi,
            Self::Claude(_) => CacheProtocol::Anthropic,
        }
    }
    pub fn enqueue(&self, steps: Vec<Step>) {
        match self {
            Self::Api(mock) => {
                let offset = self.requests().len();
                mock.enqueue(steps.into_iter().enumerate().map(|(i, step)| {
                    let i = i + offset;
                    match step {
                        Step::Call(name) => ScriptedResponse::tool_call(
                            &format!("response-{i}"),
                            MODEL,
                            0,
                            &format!("call-{i}"),
                            &name,
                            [json!({"index":i}).to_string()],
                        ),
                        Step::CallWith(name, arguments) => ScriptedResponse::tool_call(
                            &format!("response-{i}"),
                            MODEL,
                            0,
                            &format!("call-{i}"),
                            &name,
                            [arguments.to_string()],
                        ),
                        Step::Text(text) => {
                            ScriptedResponse::text_stream(&format!("response-{i}"), MODEL, [text])
                        }
                    }
                }))
            }
            Self::Claude(mock) => mock.enqueue(steps),
        }
    }
    pub fn requests(&self) -> Vec<Value> {
        match self {
            Self::Api(mock) => mock
                .recorded_requests()
                .into_iter()
                .filter(|r| r.path == "/v1/chat/completions")
                .map(|r| r.body)
                .collect(),
            Self::Claude(mock) => mock.requests(),
        }
    }
    pub fn assert_drained(&self) {
        match self {
            Self::Api(mock) => assert_eq!(mock.remaining_scripts(), 0),
            Self::Claude(mock) => mock.assert_drained(),
        }
    }
    pub fn tool_name(&self, public: &str) -> String {
        match self {
            Self::Api(_) => public.into(),
            Self::Claude(_) => claude::tool_name(public),
        }
    }
    pub fn profile(&self) -> ProviderProfileConfig {
        let (provider_type, api_protocol, base_url, credential) = match self {
            Self::Api(mock) => (
                ProviderTypeConfig::OpenAiCompatible,
                ApiProtocolConfig::OpenAiCompletions,
                mock.base_url(),
                CredentialRefConfig::Env {
                    var: "MCP_CACHE_KEY".into(),
                },
            ),
            Self::Claude(mock) => (
                ProviderTypeConfig::AnthropicSubscription,
                ApiProtocolConfig::AnthropicMessages,
                mock.uri(),
                CredentialRefConfig::Keyring {
                    service: "evorch".into(),
                    account: "claude".into(),
                },
            ),
        };
        ProviderProfileConfig {
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            provider_type,
            api_protocol,
            base_url,
            credential,
            models: vec![config::ModelEntryConfig::enabled(self.model())],
            default_model: self.model().into(),
            excluded_models: vec![],
            edit_tool: None,
            show_quota: None,
            backend: matches!(self, Self::Claude(_))
                .then_some(config::ProviderBackendConfig::Native),
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
        }
    }
}
pub fn configuration(provider: &Provider) -> Config {
    let mut config = Config::default();
    let mut profile = provider.profile();
    profile.models[0].preset = Some("output".into());
    config.providers.insert("fixture".into(), profile);
    config.model_presets.insert(
        "output".into(),
        ModelPresetConfig {
            max_output_tokens: Some(16_384),
            ..Default::default()
        },
    );
    config.routing.routes.insert(
        "worker".into(),
        vec![RouteCandidateConfig {
            profile: "fixture".into(),
            ..Default::default()
        }],
    );
    config.compaction.context_window_tokens = 1_000_000;
    config.compaction.keep_recent_tokens = 1;
    config.compaction.max_summary_bytes = 256;
    config.compaction.summarizer = SummarizerKind::Structural;
    config
}
pub struct Harness {
    pub runtime: AgentRuntime,
    pub receiver: EventReceiver,
}
pub fn harness(project: &Project, config: &Config) -> Harness {
    harness_with_executor(project, config, |_| {})
}
#[allow(dead_code)]
pub fn harness_with_executor(
    project: &Project,
    config: &Config,
    register: impl FnOnce(&mut ToolExecutor),
) -> Harness {
    project.secrets.set("claude",&Secret::from(json!({"access_token":"fixture-mcp-token","refresh_token":"fixture-refresh","expires_at":4102444800u64}).to_string())).unwrap();
    let bus = Arc::new(EventBus::new(4096));
    let receiver = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    register(&mut executor);
    let runtime = compose_runtime(RuntimeComposition {
        config,
        bus: bus.clone(),
        executor: Arc::new(executor),
        credential_store: project.secrets.clone(),
        env: Arc::new(MapEnv::from_iter([("MCP_CACHE_KEY", "fixture-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(project.root().join("empty-user")),
    })
    .unwrap()
    .runtime
    .with_mcp_service(project.service.clone())
    .with_run_store(RunStore::open(&project.storage_config, project.storage.handle()).unwrap())
    .with_compaction(config.compaction.clone());
    runtime
        .set_project_root(project.root().canonicalize().unwrap())
        .unwrap();
    Harness { runtime, receiver }
}
/// A production routed model over the project's credentials and Claude installation-ID path, with
/// the system-prompt catalog set once and the model optionally wrapped. Unlike
/// [`harness_with_executor`] it does not go through `compose_runtime`, whose skill source adds the
/// built-in skills to the system prompt; here the expected System is independent of them.
#[allow(dead_code)]
pub fn wrapped_harness(
    project: &Project,
    config: &Config,
    register: impl FnOnce(&mut ToolExecutor),
    wrap: impl FnOnce(Arc<dyn runtime::AgentModel>) -> Arc<dyn runtime::AgentModel>,
    catalog: Arc<runtime::SystemPromptCatalog>,
) -> Harness {
    project.secrets.set("claude",&Secret::from(json!({"access_token":"fixture-mcp-token","refresh_token":"fixture-refresh","expires_at":4102444800u64}).to_string())).unwrap();
    let bus = Arc::new(EventBus::new(4096));
    let receiver = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    register(&mut executor);
    let user_dir = project.root().join("empty-user");
    let model = runtime::compose::compose_routed_model(
        config,
        routing::ComposeDeps {
            credential_store: project.secrets.clone(),
            event_bus: Some(bus.clone()),
            env: Arc::new(MapEnv::from_iter([("MCP_CACHE_KEY", "fixture-key")])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions {
                claude_installation_id_path: Some(
                    user_dir.join(providers::provider::claude::CLAUDE_INSTALLATION_ID_FILE),
                ),
                ..Default::default()
            },
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap();
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(executor), wrap(model))
        .with_mcp_service(project.service.clone())
        .with_run_store(RunStore::open(&project.storage_config, project.storage.handle()).unwrap())
        .with_system_prompts(catalog)
        .with_compaction(config.compaction.clone());
    runtime
        .set_project_root(project.root().canonicalize().unwrap())
        .unwrap();
    Harness { runtime, receiver }
}
pub fn authority() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}
pub fn start(harness: &Harness) -> RunId {
    harness
        .runtime
        .delegate_background(Role::Worker, GOAL.into(), authority())
}
pub async fn through(
    receiver: &mut EventReceiver,
    run: RunId,
    expected: AgentRunPhase,
) -> Vec<Event> {
    let mut events = vec![];
    loop {
        let event = receiver.recv().await.unwrap();
        let reached = match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if run_id == &run.to_string() =>
            {
                if matches!(
                    to,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                ) {
                    assert_eq!(*to, expected, "unexpected terminal event {event:?}");
                }
                *to == expected
            }
            _ => false,
        };
        events.push(event);
        if reached {
            return events;
        }
    }
}
pub async fn stop(harness: &mut Harness, run: RunId) {
    harness
        .runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Stopped
    );
}
pub fn assert_frozen(provider: &Provider, requests: &[Value]) {
    assert!(requests.len() >= 2);
    for pair in requests.windows(2) {
        assert!(
            pair[0]["tools"] == pair[1]["tools"],
            "schema, description and array order must remain frozen"
        );
        assert_append_only(provider.protocol(), &pair[0], &pair[1]).unwrap();
    }
}
pub fn assert_usage_reuse(events: &[Event], expected: usize) {
    let usage = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                cache_read_tokens,
                ..
            }) => Some((*input_tokens, *cache_read_tokens)),
            EventKind::Diagnostic(d) => {
                assert_ne!(d.code, "CacheRegression", "{d:?}");
                None
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(usage.len(), expected);
    assert_eq!(usage[0].1, 0);
    for pair in usage.windows(2) {
        assert!(
            pair[1].1 >= pair[0].0,
            "entire prior input must be cached: {pair:?}"
        );
    }
}
pub fn external_tools(provider: &Provider, request: &Value) -> Vec<Value> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| {
            let name = match provider {
                Provider::Api(_) => &tool["function"]["name"],
                Provider::Claude(_) => &tool["name"],
            };
            name.as_str().is_some_and(|n| {
                n.starts_with(&provider.tool_name("mcp__"))
                    || n.starts_with(&provider.tool_name("mcp_h__"))
            })
        })
        .cloned()
        .collect()
}
