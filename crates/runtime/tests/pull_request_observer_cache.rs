//! ADR 0043 cache contract: watching tool output for pull requests, and the events that follow,
//! never touch what a model is sent. The observer reads events after the fact; it adds no tool,
//! rewrites no result and writes nothing into any history. A run observed by the pull request
//! service sends byte-for-byte the requests an unobserved run sends, and its provider wire
//! prefix stays append-only.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use event_bus::{EventBus, EventKind, EventReceiver, PullRequestEvent};
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole, ToolSpec, Usage,
};
use runtime::pull_requests::{
    FakePullRequestSource, PullRequestService, ServiceParts, SystemWallClock, ThreadEnvironment,
};
use runtime::{AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RuntimeError};
use serde_json::{Value, json};
use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolResult};

const THREAD: &str = "thread-1";
const REPOSITORY: &str = "turtton/evorch";

/// What the model sends to create a pull request: exactly the shape the harness links on its own.
fn create_input(number: u64) -> Value {
    json!({
        "command": "cd /work/wt && gh pr create --base main --head feat --title t --body b 2>&1",
        "cwd": "/work/wt",
        "sandbox_access": "unsandboxed",
        "number": number,
    })
}

/// A shell that "creates a pull request": its output names one, and it publishes a pull
/// request event while it runs, as the service would.
struct CreatePullRequest {
    bus: Arc<EventBus>,
}

#[async_trait]
impl Tool for CreatePullRequest {
    fn name(&self) -> &'static str {
        "shell"
    }

    fn schema(&self) -> Value {
        json!({"type":"object", "required":["number"], "properties":{
            "number":{"type":"integer"},
            "command":{"type":"string"},
            "cwd":{"type":"string"},
            "sandbox_access":{"type":"string"}
        }})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        let number = input["number"].as_u64().unwrap();
        self.bus
            .emit(event_bus::Event::new(PullRequestEvent::Changed {
                thread_id: THREAD.into(),
                link_revision: 1,
                transition_seq: number,
                pull_request: event_bus::PullRequestRef {
                    provider: "github".into(),
                    host: "github.com".into(),
                    repository: "turtton/evorch".into(),
                    number,
                },
                fields: vec![event_bus::PullRequestChangedField::Checks],
                notifications: vec!["checks_failed".into()],
            }));
        // `gh` ran and found the pull request that already exists: it exits 1 and says so.
        Ok(ToolResult::error(format!(
            "exit_code: 1\na pull request for branch \"feat\" into branch \"main\" already exists:\nhttps://github.com/{REPOSITORY}/pull/{number}\n"
        )))
    }
}

/// A tool that returns when the test lets it, so the test decides how far a run has got.
struct Gate(Arc<tokio::sync::Notify>);

#[async_trait]
impl Tool for Gate {
    fn name(&self) -> &'static str {
        "gate"
    }

    fn schema(&self) -> Value {
        json!({"type":"object", "properties":{}})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, _input: Value) -> Result<ToolResult, ToolError> {
        self.0.notified().await;
        Ok(ToolResult::success("released"))
    }
}

struct EveryRunIsInOneThread;

impl ThreadEnvironment for EveryRunIsInOneThread {
    fn thread_of_run(&self, _run_id: &str) -> Option<String> {
        Some(THREAD.into())
    }

    fn checkout_directories(&self, _thread_id: &str) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    fn resolve_call_checkout(
        &self,
        _directories: &[std::path::PathBuf],
        call_dir: &std::path::Path,
        _head_repository: Option<&str>,
        _head_branch: &str,
        _budget: std::time::Duration,
    ) -> runtime::pull_requests::CheckoutResolution {
        runtime::pull_requests::CheckoutResolution::Found(
            runtime::pull_requests::checkout::Checkout {
                path: call_dir.to_owned(),
                head_sha: "a".repeat(40),
                remote: "origin".into(),
            },
        )
    }

    fn shell_shares_gh_auth(&self) -> bool {
        true
    }
}

/// Records every request's messages and offered tools; replies from a script.
struct Recording {
    script: Mutex<VecDeque<ChatResponse>>,
    requests: Mutex<Vec<(Vec<Message>, Vec<ToolSpec>)>>,
}

impl Recording {
    fn new(script: Vec<ChatResponse>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into()),
            requests: Mutex::default(),
        })
    }

    fn requests(&self) -> Vec<(Vec<Message>, Vec<ToolSpec>)> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentModel for Recording {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.requests
            .lock()
            .unwrap()
            .push((messages.to_vec(), tools.to_vec()));
        Ok(self.script.lock().unwrap().pop_front().unwrap_or_else(|| {
            response(
                vec![ContentBlock::Text {
                    text: "done".into(),
                }],
                FinishReason::Stop,
            )
        }))
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "pull-request-observer-cache".into()
    }
}

fn response(content: Vec<ContentBlock>, finish_reason: FinishReason) -> ChatResponse {
    ChatResponse {
        usage_reported: true,
        message: Message {
            role: MessageRole::Assistant,
            content,
        },
        finish_reason,
        usage: Usage::default(),
    }
}

fn call(id: &str, number: u64) -> ChatResponse {
    response(
        vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "shell".into(),
            input: create_input(number),
        }],
        FinishReason::ToolUse,
    )
}

fn gate_call(id: &str) -> ChatResponse {
    response(
        vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "gate".into(),
            input: json!({}),
        }],
        FinishReason::ToolUse,
    )
}

/// A runtime whose executor offers [`CreatePullRequest`], optionally watched by the service.
struct Fixture {
    runtime: AgentRuntime,
    events: EventReceiver,
    storage: storage::Storage,
    gate: Arc<tokio::sync::Notify>,
    _service: Option<PullRequestService>,
    _directory: test_socket_dir::SplitDir,
}

fn fixture(model: Arc<dyn AgentModel>, observed: bool) -> Fixture {
    let directory = test_socket_dir::SplitDir::new();
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: directory.path().join("observer.db"),
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(4096));
    let events = bus.subscribe();
    let mut executor = ToolExecutor::new(bus.clone());
    executor
        .register(Arc::new(CreatePullRequest { bus: bus.clone() }))
        .unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    executor.register(Arc::new(Gate(gate.clone()))).unwrap();
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(executor), model);
    // GitHub says the account opened each pull request (long ago, as an "already exists" answer
    // does) from the branch the call ran on.
    let source = FakePullRequestSource::new();
    for number in [11, 12, 21, 22] {
        let key = storage::pull_requests::PullRequestKey::github(REPOSITORY, number).unwrap();
        source.push_origin(
            &key,
            Ok(runtime::pull_requests::PullRequestOrigin {
                canonical: key.clone(),
                viewer_login: "me".into(),
                author_login: "me".into(),
                state: storage::pull_requests::PullRequestState::Open,
                created_at_ns: 0,
                base_branch: "main".into(),
                head_repository: Some(REPOSITORY.into()),
                head_branch: "feat".into(),
            }),
        );
    }
    let service = observed.then(|| {
        PullRequestService::start(ServiceParts {
            storage: storage.handle(),
            source: Arc::new(source),
            environment: Arc::new(EveryRunIsInOneThread),
            bus,
            settings: config::PullRequestsConfig {
                enabled: true,
                ..Default::default()
            },
            clock: Arc::new(SystemWallClock),
        })
        .unwrap()
    });
    Fixture {
        runtime,
        events,
        storage,
        gate,
        _service: service,
        _directory: directory,
    }
}

/// Runs to the end with the gate held until the first pull request is linked (when the run is
/// watched), so the requests after the gate are made once the link is stored.
async fn run_through_gate(fixture: &mut Fixture, watched: bool) -> String {
    let run = fixture.runtime.delegate_background(
        Role::Worker,
        "open the pull requests".into(),
        RunConfig::default(),
    );
    if watched {
        linked(fixture, 1).await;
    }
    fixture.gate.notify_one();
    assert_eq!(
        fixture.runtime.wait(run).await,
        Ok(event_bus::AgentRunPhase::Done)
    );
    run.to_string()
}

/// Waits for the service to have linked `count` pull requests of its own accord, by their events.
async fn linked(fixture: &mut Fixture, count: usize) {
    let mut seen = 0;
    while seen < count {
        let event = fixture.events.recv().await.unwrap();
        if matches!(
            event.kind,
            EventKind::PullRequest(PullRequestEvent::Linked {
                origin: event_bus::PullRequestLinkOrigin::Automatic,
                ..
            })
        ) {
            seen += 1;
        }
    }
}

#[tokio::test]
async fn an_observed_run_sends_the_requests_an_unobserved_run_sends() {
    // Given: the same two pull requests created in two runs, one of them watched.
    let script = || vec![call("c1", 11), gate_call("g1"), call("c2", 12)];
    let plain_model = Recording::new(script());
    let mut plain = fixture(plain_model.clone(), false);
    let watched_model = Recording::new(script());
    let mut watched = fixture(watched_model.clone(), true);

    // When: both run to the end, and the observer has offered the pull requests.
    run_through_gate(&mut plain, false).await;
    run_through_gate(&mut watched, true).await;
    linked(&mut watched, 1).await;

    // Then: every request is byte-identical: no tool result, history or tool list changed.
    let (plain_requests, watched_requests) = (plain_model.requests(), watched_model.requests());
    assert_eq!(plain_requests.len(), 4);
    assert_eq!(
        serde_json::to_string(&watched_requests).unwrap(),
        serde_json::to_string(&plain_requests).unwrap()
    );
    for pair in watched_requests.windows(2) {
        assert!(
            pair[1].0.starts_with(&pair[0].0),
            "a sent message was rewritten"
        );
    }
    let tool_output = watched_requests[1]
        .0
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .map(|part| part.text_or_image_note().into_owned())
                    .collect::<String>(),
            ),
            _ => None,
        })
        .unwrap();
    assert!(
        tool_output.contains("https://github.com/turtton/evorch/pull/11"),
        "{tool_output}"
    );
    assert!(!tool_output.contains("candidate"), "{tool_output}");
    let state = watched
        .storage
        .handle()
        .pull_request_thread_state(THREAD)
        .unwrap();
    assert_eq!(
        state.active_links.len(),
        2,
        "the service linked what the calls created"
    );
    assert!(state.active_links.iter().all(|link| link.origin
        == storage::pull_requests::LinkOrigin::Automatic
        && link.source.is_some()));
    let candidates = watched
        .storage
        .handle()
        .pull_request_candidates(THREAD, None)
        .unwrap();
    assert_eq!(candidates.len(), 2, "the observer did its work");
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate.state == storage::pull_requests::CandidateState::Confirmed)
    );
}

/// The wire a watched run is served over: the provider's configuration, where its requests go, the
/// prefix contract it is held to and whether it carries the run's cache affinity key.
struct Wire {
    provider_type: config::ProviderTypeConfig,
    api_protocol: config::ApiProtocolConfig,
    path: &'static str,
    protocol: mock_openai::cache_contract::CacheProtocol,
    carries_affinity_key: bool,
}

#[tokio::test]
async fn an_observed_run_keeps_the_chat_completions_prefix_and_the_input_derived_cache() {
    watched_run_keeps_the_prefix(Wire {
        provider_type: config::ProviderTypeConfig::OpenAiCompatible,
        api_protocol: config::ApiProtocolConfig::OpenAiCompletions,
        path: "/v1/chat/completions",
        protocol: mock_openai::cache_contract::CacheProtocol::OpenAi,
        carries_affinity_key: false,
    })
    .await;
}

// The Responses wire sends `prompt_cache_key` (the run's id), so the affinity key is checked on the
// requests that carry it.
#[tokio::test]
async fn an_observed_run_keeps_the_responses_prefix_cache_and_affinity_key() {
    watched_run_keeps_the_prefix(Wire {
        provider_type: config::ProviderTypeConfig::OpenAi,
        api_protocol: config::ApiProtocolConfig::OpenAiResponses,
        path: "/v1/responses",
        protocol: mock_openai::cache_contract::CacheProtocol::Codex,
        carries_affinity_key: true,
    })
    .await;
}

async fn watched_run_keeps_the_prefix(wire: Wire) {
    use mock_openai::cache_contract::assert_append_only;
    use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
    const MODEL: &str = "mock-model";

    // Given: a provider mock that derives cached tokens from the input it receives.
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache(vec![
        ScriptedResponse::tool_call(
            "s1",
            MODEL,
            0,
            "create-1",
            "shell",
            [create_input(21).to_string()],
        ),
        ScriptedResponse::tool_call("s2", MODEL, 0, "gate-1", "gate", ["{}".to_string()]),
        ScriptedResponse::text_stream("s3", MODEL, ["done"]),
    ]);
    let config = config::Config {
        providers: std::collections::BTreeMap::from([(
            "local".into(),
            config::ProviderProfileConfig {
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
                management_credential: None,
                provider_type: wire.provider_type,
                api_protocol: wire.api_protocol,
                base_url: mock.base_url(),
                credential: config::CredentialRefConfig::Env {
                    var: "EVORCH_PR_OBSERVER_CACHE_KEY".into(),
                },
                models: vec![config::ModelEntryConfig::enabled(MODEL)],
                default_model: MODEL.into(),
                excluded_models: vec![],
                edit_tool: None,
                show_quota: None,
                backend: None,
                sdk_live: None,
                sdk_fallback: None,
                max_concurrent_requests: None,
                supports_fast: false,
            },
        )]),
        routing: config::RoutingConfig {
            routes: std::collections::BTreeMap::from([(
                "worker".into(),
                vec![config::RouteCandidateConfig {
                    profile: "local".into(),
                    model: Some(MODEL.into()),
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }],
            )]),
            ..Default::default()
        },
        compaction: config::CompactionConfig {
            context_window_tokens: 1_000_000,
            ..Default::default()
        },
        ..Default::default()
    };
    let credentials_directory = tempfile::tempdir().unwrap();
    let bus = Arc::new(EventBus::new(4096));
    let mut provider_events = bus.subscribe();
    let credentials = sandbox::credential::FileCredentialStore::open(
        credentials_directory.path().join("credentials"),
    )
    .unwrap();
    let model = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: Arc::new(credentials),
            event_bus: Some(bus),
            env: Arc::new(routing::MapEnv::from_iter([(
                "EVORCH_PR_OBSERVER_CACHE_KEY",
                "offline-key",
            )])),
            catalog: model::ModelCatalog::new(),
            factory: Default::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap();
    let mut watched = fixture(model, true);

    // When: the watched run creates two pull requests.
    let run = run_through_gate(&mut watched, true).await;

    // Then: the wire prefix only grows, and the mock reuses the whole previous prefix.
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path)
        .map(|request| request.body)
        .collect();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        assert_append_only(wire.protocol, &pair[0], &pair[1]).unwrap();
    }
    // The key the provider request carries is the run's, from the first request on.
    for request in &requests {
        if wire.carries_affinity_key {
            assert_eq!(
                request["prompt_cache_key"], run,
                "the cache affinity key does not change"
            );
        } else {
            assert!(request.get("prompt_cache_key").is_none_or(Value::is_null));
        }
    }
    let mut usage = Vec::new();
    while usage.len() < 3 {
        let event = provider_events.recv().await.unwrap();
        if let EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
            input_tokens,
            cache_read_tokens,
            ..
        }) = event.kind
        {
            usage.push((input_tokens, cache_read_tokens));
        }
    }
    for pair in usage.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(
            pair[1].1, pair[0].0,
            "the input-derived mock must reuse the full previous prefix"
        );
    }
}
