//! Shared rig of the Claude Agent SDK backend E2E (ADR 0048): the real routing
//! factory, the real runtime and agent loop, the pinned bundle in the product
//! sandbox, and an offline loopback mock of the Messages API as the only upstream.
//!
//! The bundle is required: without `EVORCH_CLAUDE_AGENT_SDK_BUNDLE` a test fails
//! with how to get it. Nothing here skips.
#![allow(dead_code)]

#[path = "../../../providers/tests/claude_agent_sdk_bridge/mock.rs"]
pub mod mock;
#[path = "../../../providers/tests/claude_agent_sdk_bridge/tree.rs"]
pub mod tree;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use config::types::AgentSdkOfflineMock;
use config::{
    ApiProtocolConfig, Config, CredentialRefConfig, ProviderBackendConfig, ProviderProfileConfig,
    ProviderTypeConfig, RouteCandidateConfig,
};
use event_bus::{AgentRunPhase, EventBus};
use routing::{ComposeDeps, MapEnv};
use runtime::{AgentRuntime, ModelPreference, Role, RunConfig, RunId};
use sandbox::SpawnLedger;
use serde_json::{Value, json};
use tools::{Permissions, Tool, ToolError, ToolExecutor, ToolImage, ToolResult};

pub const MODEL: &str = "claude-sonnet-4-6";
pub const PROFILE: &str = "claude";

// The names the worker role is shown, bound to the behaviours the scenarios need:
// text, an image, an output far over the limit, and an error.
pub const READ: &str = "read";
pub const SHOT: &str = "grep";
pub const BIG: &str = "write";
pub const FAIL: &str = "edit";

/// A 1x1 PNG.
pub const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

pub fn bundle_dir() -> PathBuf {
    std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE")
        .map(PathBuf::from)
        .expect(
            "EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of \
             `nix build .#claude-agent-sdk-bridge`; these tests never skip",
        )
}

/// What the host tools were asked to do, in order: the one record that shows a tool
/// ran (or did not).
#[derive(Default)]
pub struct Executed(Mutex<Vec<(String, Value)>>);

impl Executed {
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.0.lock().unwrap().clone()
    }

    pub fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Read,
    Shot,
    Big,
    Fail,
}

struct HostTool {
    name: &'static str,
    kind: Kind,
    executed: Arc<Executed>,
}

#[async_trait::async_trait]
impl Tool for HostTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "A host tool of the SDK backend E2E"
    }

    fn schema(&self) -> Value {
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})
    }

    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }

    async fn execute(&self, input: Value) -> Result<ToolResult, ToolError> {
        self.executed
            .0
            .lock()
            .unwrap()
            .push((self.name.to_owned(), input.clone()));
        let path = input["path"].as_str().unwrap_or_default();
        Ok(match self.kind {
            Kind::Read => ToolResult::success(format!("contents of {path}")),
            Kind::Shot => ToolResult::success("a screenshot").with_image(ToolImage {
                media_type: "image/png".into(),
                data: PNG.into(),
                path: None,
            }),
            Kind::Big => ToolResult::success("line of a long output\n".repeat(60_000)),
            Kind::Fail => ToolResult::error(format!("could not read {path}")),
        })
    }
}

pub fn host_tools(executed: &Arc<Executed>) -> Vec<Arc<dyn Tool>> {
    [
        (READ, Kind::Read),
        (SHOT, Kind::Shot),
        (BIG, Kind::Big),
        (FAIL, Kind::Fail),
    ]
    .into_iter()
    .map(|(name, kind)| {
        Arc::new(HostTool {
            name,
            kind,
            executed: executed.clone(),
        }) as Arc<dyn Tool>
    })
    .collect()
}

pub struct Rig {
    pub runtime: AgentRuntime,
    pub bus: Arc<EventBus>,
    pub mock: mock::Mock,
    pub ledger: SpawnLedger,
    pub executed: Arc<Executed>,
    pub dir: test_socket_dir::SplitDir,
    pub work_base: PathBuf,
    pub db: Option<storage::Storage>,
}

/// The profile config of the SDK backend against a loopback mock.
pub fn sdk_profile(mock: &mock::Mock, ca: PathBuf) -> ProviderProfileConfig {
    ProviderProfileConfig {
        provider_type: ProviderTypeConfig::AnthropicSubscription,
        api_protocol: ApiProtocolConfig::AnthropicMessages,
        credential: CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: PROFILE.into(),
        },
        models: vec![config::ModelEntryConfig::enabled(MODEL)],
        default_model: MODEL.into(),
        backend: Some(ProviderBackendConfig::AgentSdk {
            offline_mock: AgentSdkOfflineMock {
                bundle: bundle_dir(),
                address: mock.addr,
                ca_file: ca,
            },
        }),
        ..Default::default()
    }
}

pub fn config_with(profile: ProviderProfileConfig) -> Config {
    let mut config = Config::default();
    config.providers.insert(PROFILE.into(), profile);
    config.providers.get_mut(PROFILE).unwrap().models[0].preset = Some("output-limit".into());
    config.model_presets.insert(
        "output-limit".into(),
        config::ModelPresetConfig {
            max_output_tokens: Some(64_000),
            ..Default::default()
        },
    );
    config.routing.routes.insert(
        "worker".into(),
        vec![RouteCandidateConfig {
            profile: PROFILE.into(),
            model: None,
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        }],
    );
    config
}

pub fn compose_model(
    config: &Config,
    bus: &Arc<EventBus>,
) -> Result<Arc<runtime::compose::RoutedModel>, runtime::compose::CompositionError> {
    runtime::compose::compose_routed_model(
        config,
        ComposeDeps {
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(
                    tempfile::tempdir().unwrap().keep().join("credentials"),
                )
                .unwrap(),
            ),
            event_bus: Some(bus.clone()),
            env: Arc::new(MapEnv::from_iter([("UNUSED", "x")])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
}

/// Fixed instructions: the same text every turn, as the cache contract needs.
pub fn prompts() -> Arc<runtime::SystemPromptCatalog> {
    let mut catalog = runtime::SystemPromptCatalog::builder();
    for role in [
        Role::Orchestrator,
        Role::Explorer,
        Role::WebResearcher,
        Role::Worker,
        Role::Reviewer,
        Role::Planner,
        Role::Evaluator,
    ] {
        catalog = catalog.role_baseline(role, "You are the worker of the SDK backend E2E.");
    }
    for family in [
        "family-claude",
        "family-openai-reasoning",
        "family-gpt",
        "family-gemini",
        "family-kimi",
        "family-generic",
    ] {
        catalog = catalog.family_section(family, "Use tools and preserve context");
    }
    Arc::new(catalog.build().unwrap())
}

impl Rig {
    pub async fn start() -> Self {
        Self::start_with(|_, _| {}).await
    }

    /// `configure` may add an approval gate or a policy to the executor.
    pub async fn start_with(configure: impl FnOnce(&mut ToolExecutor, &Arc<EventBus>)) -> Self {
        Self::start_inner(false, configure).await
    }

    /// The product's own instructions (the real prompt catalog) and tools (the standard
    /// tool set plus the runtime's meta operations) instead of the test tools.
    pub async fn start_product() -> Self {
        Self::start_inner(true, |_, _| {}).await
    }

    async fn start_inner(
        product: bool,
        configure: impl FnOnce(&mut ToolExecutor, &Arc<EventBus>),
    ) -> Self {
        let mock = mock::Mock::start().await;
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("mock-ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let work_base = dir.sockets().join("sdk");
        providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), &work_base)
            .unwrap();
        let bus = Arc::new(EventBus::new(1024));
        let config = config_with(sdk_profile(&mock, ca));
        let model = compose_model(&config, &bus).expect("the SDK profile composes");
        let executed = Arc::new(Executed::default());
        let mut executor = if product {
            ToolExecutor::with_standard_tools(
                bus.clone(),
                Arc::new(sandbox::DirectSandbox::new_unchecked()),
            )
        } else {
            ToolExecutor::new(bus.clone())
        };
        if !product {
            for tool in host_tools(&executed) {
                executor.register(tool).unwrap();
            }
        }
        configure(&mut executor, &bus);
        let runtime = AgentRuntime::new(bus.clone(), Arc::new(executor), model);
        let runtime = if product {
            runtime
                .with_config_prompts(&runtime::CatalogBuildInput {
                    config: &config,
                    user_presets_dir: None,
                    available_agents: &[],
                    available_skills: &[],
                })
                .expect("the product prompt catalog builds")
        } else {
            runtime.with_system_prompts(prompts())
        };
        Self {
            runtime,
            bus,
            mock,
            ledger,
            executed,
            dir,
            work_base,
            db: None,
        }
    }

    pub fn spawn(&self, prompt: &str) -> RunId {
        self.runtime.delegate_background(
            Role::Worker,
            prompt.to_owned(),
            RunConfig {
                model_preference: Some(ModelPreference {
                    profile: PROFILE.into(),
                    model: Some(MODEL.into()),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
                ..Default::default()
            },
        )
    }

    pub async fn finish(&self, run: RunId) -> AgentRunPhase {
        self.runtime.wait(run).await.expect("the run ends")
    }

    /// Every process that descends from this test process.
    pub fn children(&self) -> Vec<tree::Proc> {
        let mut all = tree::tree(std::process::id());
        all.retain(|p| p.pid != std::process::id());
        all
    }

    /// The session directories this core still holds.
    pub fn session_dirs(&self) -> Vec<PathBuf> {
        let own = self.work_base.join(std::process::id().to_string());
        std::fs::read_dir(own)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    }

    /// Waits for every ended session to be confirmed stopped and its copy removed,
    /// then for the ledger to account for every child.
    pub async fn settle(&self) {
        providers::provider::claude_agent_sdk::wait_retired().await;
        self.ledger
            .reap_all_children()
            .await
            .expect("every registered child reaped");
        let stats = self.ledger.child_stats();
        assert_eq!(stats.unconfirmed, 0);
        assert_eq!(stats.registered, stats.reaped);
    }
}

/// Waits for `run` to reach `phase`; any other terminal phase is a failure.
pub async fn until_phase(events: &mut event_bus::EventReceiver, run: RunId, phase: AgentRunPhase) {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
            && run_id == &run.to_string()
        {
            if *to == phase {
                return;
            }
            assert!(
                !matches!(
                    to,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                ),
                "the run ended as {to:?} while waiting for {phase:?}: {event:?}"
            );
        }
    }
}

impl Rig {
    /// Persistence for chat runs, which need a run store.
    pub fn with_storage(mut self) -> Self {
        let config = storage::StorageConfig {
            db_path: self.dir.path().join("sdk-e2e.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        self.runtime = self
            .runtime
            .clone()
            .with_run_store(runtime::RunStore::open(&config, db.handle()).unwrap());
        self.db = Some(db);
        self
    }

    /// A chat run that stays alive between turns, holding its session.
    pub fn chat(&self, name: &str, prompt: &str) -> RunId {
        self.chat_as(Role::Worker, name, prompt)
    }

    pub fn chat_as(&self, role: Role, name: &str, prompt: &str) -> RunId {
        self.runtime
            .delegate_chat(
                name,
                role,
                prompt.to_owned(),
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    model_preference: Some(ModelPreference {
                        profile: PROFILE.into(),
                        model: Some(MODEL.into()),
                        reasoning_effort: None,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    }),
                    ..Default::default()
                },
            )
            .expect("the chat starts")
    }
}
