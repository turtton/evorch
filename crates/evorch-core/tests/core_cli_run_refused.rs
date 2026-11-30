//! `evorch run` through the core says why the provider refused the run.
//!
//! The core is composed from a real `config.toml` (in an isolated directory, with
//! an offline mock provider and no real credential). The provider refuses the
//! run at admission, before it is registered: the core drops the prompt as
//! `spawn_failed`. The invocation a CLI reads must then be failed with the
//! refusal's cause, not with a statement that the core lost the run.
//!
//! No test waits for time: the wait is for the run's own admission result.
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
    GetInvocation, InvocationRole, InvocationState, StartInvocation,
};
use workbench_protocol::namespaces::{
    ExecutionCommand, ExecutionQuery, ExecutionReply, ExecutionResult,
};
use workbench_protocol::queries::{Query, QueryReply};

const MODEL: &str = "mock-model";

#[tokio::test(flavor = "multi_thread")]
async fn a_cli_invocation_the_provider_refuses_reports_the_cause() {
    let dir = test_socket_dir::SplitDir::new();
    // The provider serves `MODEL` only; the config names no model, so the
    // profile's default is selected and the provider does not advertise it.
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(vec![], vec![MODEL.into()]);
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "EVORCH_TEST_KEY"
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
            sandbox::credential::FileCredentialStore::open(dir.path().join("credentials")).unwrap(),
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
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    let socket_backend = backend.clone();
    let _socket_task = tokio::spawn(async move {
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
    let invocation = InvocationId::new("run-refused-1").unwrap();
    let reply = client
        .command(Command::Execution(ExecutionCommand::StartInvocation(
            StartInvocation {
                invocation: invocation.clone(),
                project_root: dir.path().to_string_lossy().into_owned(),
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
    // The run is never registered: its own wait ends with the refusal.
    let run: runtime::RunId = started.run.as_str().parse().unwrap();
    let refusal = runtime
        .wait(run)
        .await
        .expect_err("the provider refuses the run");

    let QueryReply::Execution(ExecutionReply::Invocation(view)) = client
        .query(Query::Execution(ExecutionQuery::GetInvocation(
            GetInvocation { invocation },
        )))
        .await
        .unwrap()
    else {
        panic!("invocation reply")
    };
    assert_eq!(view.state, InvocationState::Failed, "{view:?}");
    let detail = view.detail.expect("a failed invocation says why");
    assert!(
        detail.contains("model is not advertised by provider"),
        "the refusal ({refusal}) is not reported: {detail}"
    );
    assert!(mock.remaining_scripts() == 0);
}
