//! `evorch run` through the core says why a run did not succeed.
//!
//! The core is composed from a real `config.toml` (in an isolated directory, with
//! an offline mock provider and no real credential). Two ways a run fails must
//! each report their cause, not a generic statement:
//! - the provider refuses the run at admission, before it is registered: the core
//!   drops the prompt as `spawn_failed`;
//! - the run is registered and then ends in `Error` because the provider fails
//!   the request.
//!
//! No test waits for time: the wait is for the run's own result.
use std::sync::{Arc, RwLock};
use std::time::Duration;

use event_bus::EventBus;
use evorch_core::{backend::HostBackend, instance::Instance, unix};
use mock_openai::StreamingMockOpenAi;
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_host::areas::{Areas, execution::ExecutionArea};
use workbench_host::{CommandHost, commands::CommandService, projects::StaticProjects};
use workbench_protocol::commands::{Command, CommandResult};
use workbench_protocol::handshake::{BuildInfo, LocalSurface};
use workbench_protocol::ids::{ClientId, InvocationId, ProjectId};
use workbench_protocol::namespaces::execution::invocation::{
    GetInvocation, InvocationRole, InvocationState, InvocationView, StartInvocation,
};
use workbench_protocol::namespaces::{
    ExecutionCommand, ExecutionQuery, ExecutionReply, ExecutionResult,
};
use workbench_protocol::queries::{Query, QueryReply};

const MODEL: &str = "mock-model";

/// A core composed from a `config.toml` that points at `mock`, and a client of it.
/// The fields keep the pieces the core needs alive for the test's duration.
struct Core {
    dir: test_socket_dir::SplitDir,
    runtime: runtime::AgentRuntime,
    client: WorkbenchClient,
    _bridge: OwnedStorageBridge,
    _instance: Instance,
    _stop: tokio::sync::watch::Sender<bool>,
    _socket_task: tokio::task::JoinHandle<()>,
}

impl Core {
    async fn start(mock: &StreamingMockOpenAi, provider_models: &str) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                r#"
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "EVORCH_TEST_KEY"
{provider_models}
[[routing.routes.orchestrator]]
profile = "local"
"#,
                mock.base_url()
            ),
        )
        .unwrap();
        let config = config::Config::load(&config::LoadOptions {
            user_config_dir: Some(dir.path().into()),
            read_env: false,
            ..Default::default()
        })
        .unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let storage_config = storage::StorageConfig {
            db_path: dir.path().join("events.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(storage_config.clone()).unwrap();
        let pricing = Arc::new(RwLock::new(recorder::pricing::UsagePricing::new(
            config.providers.clone(),
            None,
        )));
        let bridge = OwnedStorageBridge::spawn(
            bus.clone(),
            store,
            |h| StorageBridge::new(h, "core-test").with_usage_ledger(pricing),
            Duration::from_secs(3600),
        )
        .unwrap();
        let runtime = runtime::compose_runtime(runtime::RuntimeComposition {
            config: &config,
            bus: bus.clone(),
            executor: Arc::new(tools::ToolExecutor::new(bus.clone())),
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(dir.path().join("credentials"))
                    .unwrap(),
            ),
            env: Arc::new(routing::MapEnv::from_iter([(
                "EVORCH_TEST_KEY",
                "offline-test-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(dir.path().into()),
            model_source: runtime::ModelSource::Configured,
            workspace: None,
        })
        .unwrap()
        .runtime
        .with_run_store(runtime::RunStore::open(&storage_config, bridge.handle()).unwrap());
        let mut sidebar = workspace_state::SidebarState::default();
        sidebar
            .add_project(
                workspace_state::ProjectId::new("project"),
                "cache-test",
                dir.path(),
            )
            .unwrap();
        sidebar.projects[0].trust = workspace_state::TrustState::Approved;
        let sidebar_path = dir.path().join("sidebar.json");
        std::fs::write(&sidebar_path, serde_json::to_vec(&sidebar).unwrap()).unwrap();
        let service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current())
            .with_event_bus(bus.clone())
            .with_team_writer(bridge.handle())
            .with_sidebar_path(sidebar_path);
        let mut projects = StaticProjects::default();
        projects.insert(&ProjectId::new("project").unwrap(), dir.path().into());
        let host = Arc::new(std::sync::Mutex::new(
            CommandHost::new(service)
                .with_projects(projects)
                .with_areas(Areas {
                    execution: ExecutionArea::with_runtime(runtime.clone()),
                    ..Areas::default()
                }),
        ));
        let instance = Instance::acquire(
            &evorch_core::instance::LaunchGuard::acquire(
                &evorch_core::instance::ConfigIdentity::new(&dir.path().join("config")).unwrap(),
            )
            .unwrap(),
            dir.sockets(),
        )
        .unwrap();
        let listener = instance.bind().unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        let backend = Arc::new(HostBackend::new(host, instance.identity.clone()));
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let socket_backend = backend.clone();
        let socket_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            unix::connection(stream, socket_backend, stopped)
                .await
                .unwrap();
        });

        let mut client_config = ClientConfig::new(
            ClientId::new("cli-cache-test").unwrap(),
            BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        );
        client_config.local_surface = Some(LocalSurface::Cli);
        let client = WorkbenchClient::connect(
            UnixTransport::connect(&instance.socket).await.unwrap(),
            client_config,
        )
        .await
        .unwrap();
        Self {
            dir,
            runtime,
            client,
            _bridge: bridge,
            _instance: instance,
            _stop: stop,
            _socket_task: socket_task,
        }
    }

    /// Start a CLI invocation and return the run it owns.
    async fn invoke(&self, invocation: &InvocationId) -> runtime::RunId {
        let reply = self
            .client
            .command(Command::Execution(ExecutionCommand::StartInvocation(
                StartInvocation {
                    invocation: invocation.clone(),
                    project_root: self.dir.path().to_string_lossy().into_owned(),
                    role: InvocationRole::Orchestrator,
                    prompt: "hello".into(),
                    thread: None,
                },
            )))
            .await
            .unwrap();
        let Some(CommandResult::Execution(ExecutionResult::InvocationStarted(started))) =
            reply.result.as_deref()
        else {
            panic!("not an invocation start: {reply:?}")
        };
        started.run.as_str().parse().unwrap()
    }

    /// The view once the invocation has read its run's end (until then it is Running).
    async fn view(&self, invocation: InvocationId) -> InvocationView {
        loop {
            let QueryReply::Execution(ExecutionReply::Invocation(view)) = self
                .client
                .query(Query::Execution(ExecutionQuery::GetInvocation(
                    GetInvocation {
                        invocation: invocation.clone(),
                    },
                )))
                .await
                .unwrap()
            else {
                panic!("invocation reply")
            };
            if view.state != InvocationState::Running {
                return *view;
            }
            tokio::task::yield_now().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cli_invocation_the_provider_refuses_reports_the_cause() {
    // The provider serves `MODEL` only; the config names no model, so the
    // profile's default is selected and the provider does not advertise it.
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(vec![], vec![MODEL.into()]);
    let core = Core::start(&mock, "").await;
    let invocation = InvocationId::new("run-refused-1").unwrap();
    let run = core.invoke(&invocation).await;
    // The run is never registered: its own wait ends with the refusal.
    let refusal = core
        .runtime
        .wait(run)
        .await
        .expect_err("the provider refuses the run");

    let view = core.view(invocation).await;
    assert_eq!(view.state, InvocationState::Failed, "{view:?}");
    let detail = view.detail.expect("a failed invocation says why");
    assert!(
        detail.contains("model is not advertised by provider"),
        "the refusal ({refusal}) is not reported: {detail}"
    );
    assert!(mock.remaining_scripts() == 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cli_invocation_whose_run_ends_in_error_reports_the_cause() {
    // The provider admits the run, then fails its request: the run is registered
    // and ends in `Error`. The mock has no script, so it answers with its
    // "unscripted request" error.
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(vec![], vec![MODEL.into()]);
    let core = Core::start(
        &mock,
        &format!("models = [\"{MODEL}\"]\ndefault_model = \"{MODEL}\""),
    )
    .await;
    let invocation = InvocationId::new("run-error-1").unwrap();
    let run = core.invoke(&invocation).await;
    let phase = core.runtime.wait(run).await.expect("the run is registered");
    assert_eq!(phase, runtime::AgentRunPhase::Error);

    let view = core.view(invocation).await;
    assert_eq!(view.state, InvocationState::Failed, "{view:?}");
    let detail = view.detail.expect("a failed invocation says why");
    assert!(
        detail.contains("unscripted request"),
        "the run's error is not reported: {detail}"
    );
}
