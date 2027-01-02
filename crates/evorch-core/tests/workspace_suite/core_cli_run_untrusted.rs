//! `evorch run` started below the root of an unapproved project is under that
//! project's write boundary, and approving or revoking the project reaches the
//! running run from its next call.
//!
//! The project's trust is changed only while the run waits for a blocking
//! question, so no model turn is in flight when it changes.
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent, WaitingCause};
use evorch_core::{backend::HostBackend, instance::Instance, unix};
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use runtime::ProjectTrust;
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_host::areas::{Areas, execution::ExecutionArea};
use workbench_host::{CommandHost, commands::CommandService, projects::StaticProjects};
use workbench_protocol::commands::{Command, CommandResult};
use workbench_protocol::handshake::{BuildInfo, LocalSurface};
use workbench_protocol::ids::{ClientId, InvocationId, ProjectId};
use workbench_protocol::namespaces::execution::invocation::{InvocationRole, StartInvocation};
use workbench_protocol::namespaces::{ExecutionCommand, ExecutionResult};

const MODEL: &str = "mock-model";

/// An unisolated sandbox that records the mounts each run asked for.
#[derive(Default)]
struct RecordingDirect(Mutex<Vec<runtime::WorkspaceMounts>>);

impl runtime::SandboxFactory for RecordingDirect {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        mounts: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        self.0.lock().unwrap().push(mounts.clone());
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

fn call(id: usize, name: &str, arguments: &serde_json::Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(
        &format!("turn-{id}"),
        MODEL,
        0,
        &format!("call-{id}"),
        name,
        [arguments.to_string()],
    )
}

fn question(id: usize) -> ScriptedResponse {
    call(
        id,
        "ask_user",
        &serde_json::json!({
            "title": "Continue?",
            "questions": [{"heading": "Continue", "body": "Continue?", "blocking": true}],
        }),
    )
}

fn write(id: usize, path: &Path) -> ScriptedResponse {
    call(
        id,
        "write",
        &serde_json::json!({"path": path, "content": "x"}),
    )
}

/// Waits for the run to stop on its blocking question. The bus was subscribed
/// before the run started, so the event cannot be missed.
async fn until_waiting(events: &mut EventReceiver, run: &str) {
    loop {
        let event = events.recv().await.expect("the bus is open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            waiting,
            reason,
            ..
        }) = &event.kind
            && run_id == run
        {
            match to {
                AgentRunPhase::Waiting => {
                    assert_eq!(*waiting, Some(WaitingCause::BlockingQuestions));
                    return;
                }
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped => {
                    panic!("run ended before waiting for the question: {to:?}, {reason:?}");
                }
                AgentRunPhase::Pending | AgentRunPhase::Running => {}
            }
        }
    }
}

/// Answers the open question of `call-<id>`, as its result told the model.
/// The host is asked directly: a thread started below a project's root is not
/// listed in the sidebar, so no client query shows its questions.
fn answer(runtime: &runtime::AgentRuntime, mock: &StreamingMockOpenAi, id: usize) {
    let result: String = serde_json::from_str(&result_of(&chat_requests(mock), id)).unwrap();
    let asked: serde_json::Value = serde_json::from_str(&result).unwrap();
    runtime
        .answer_user_question_group_from_host(
            asked["group_id"].as_str().unwrap(),
            &[storage::GroupAnswerItem {
                question_id: asked["questions"][0]["question_id"]
                    .as_str()
                    .unwrap()
                    .into(),
                answer: "yes".into(),
                expected_routing_revision: None,
            }],
        )
        .unwrap();
}

fn chat_requests(mock: &StreamingMockOpenAi) -> Vec<serde_json::Value> {
    mock.recorded_requests()
        .into_iter()
        .filter(|request| request.method == "POST" && request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect()
}

/// The result of `call-<id>` as the model was sent it.
fn result_of(requests: &[serde_json::Value], id: usize) -> String {
    let call = format!("call-{id}");
    requests
        .last()
        .and_then(|request| request["messages"].as_array())
        .into_iter()
        .flatten()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == call.as_str())
        .unwrap_or_else(|| panic!("no result of {call}"))["content"]
        .to_string()
}

// Given: a project declared unapproved and `evorch run` started in its `src`
// When: the project is approved and then revoked while the run goes on
// Then: the run is read-only, then writable, then read-only again
#[tokio::test(flavor = "multi_thread")]
async fn a_cli_run_below_an_unapproved_project_follows_its_live_trust() {
    let dir = test_socket_dir::SplitDir::new();
    let project = dir.path().join("p");
    let source = project.join("src");
    std::fs::create_dir_all(&source).unwrap();
    let project = project.canonicalize().unwrap();
    let source = source.canonicalize().unwrap();
    let file = source.join("a.txt");
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            write(1, &file),
            call(
                2,
                "shell",
                &serde_json::json!({
                    "command": "true",
                    "sandbox_access": "unsandboxed",
                    "justification": "needed",
                }),
            ),
            question(3),
            ScriptedResponse::text_stream("wait-1", MODEL, ["waiting"]),
            write(4, &file),
            question(5),
            ScriptedResponse::text_stream("wait-2", MODEL, ["waiting"]),
            write(6, &file),
            ScriptedResponse::text_stream("done", MODEL, ["all done"]),
        ],
        vec![MODEL.into()],
    );
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "EVORCH_TEST_KEY"
models = ["{MODEL}"]
default_model = "{MODEL}"
[[routing.routes.orchestrator]]
profile = "local"
[[routing.routes.worker]]
profile = "local"
[compaction]
context_window_tokens = 1000000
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
    let mut events = bus.subscribe();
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
    let factory = Arc::new(RecordingDirect::default());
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
        workspace: Some(
            runtime::WorkspaceSeam::with_factory(project.clone(), factory.clone()).unwrap(),
        ),
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, bridge.handle()).unwrap())
    // As the host does: every run gets its own sandbox and executor.
    .with_sandbox_root(project.clone());
    // Only the project's root is declared; `src` is never registered.
    runtime.set_project_trust(project.clone(), ProjectTrust::Unapproved);
    let service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current())
        .with_event_bus(bus.clone())
        .with_sidebar_path(dir.path().join("sidebar.json"));
    let mut projects = StaticProjects::default();
    projects.insert(&ProjectId::new("project").unwrap(), project.clone());
    let host = Arc::new(Mutex::new(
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
    let _socket_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        unix::connection(stream, backend, stopped).await.unwrap();
    });
    let mut client_config = ClientConfig::new(
        ClientId::new("cli-untrusted-test").unwrap(),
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
    let reply = client
        .command(Command::Execution(ExecutionCommand::StartInvocation(
            StartInvocation {
                invocation: InvocationId::new("run-untrusted-1").unwrap(),
                project_root: source.to_string_lossy().into_owned(),
                role: InvocationRole::Worker,
                prompt: "write a.txt".into(),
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
    let run: runtime::RunId = started.run.as_str().parse().unwrap();

    until_waiting(&mut events, started.run.as_str()).await;
    assert!(!file.exists(), "the unapproved write changed nothing");
    runtime.set_project_trust(project.clone(), ProjectTrust::Approved);
    answer(&runtime, &mock, 3);

    until_waiting(&mut events, started.run.as_str()).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
    std::fs::remove_file(&file).unwrap();
    runtime.set_project_trust(project.clone(), ProjectTrust::Unapproved);
    answer(&runtime, &mock, 5);

    runtime.wait(run).await.unwrap();
    assert!(!file.exists(), "the revoked write changed nothing");
    assert_eq!(mock.remaining_scripts(), 0);

    let requests = chat_requests(&mock);
    let read_only = format!("is read-only: the project {}", source.display());
    let refused = result_of(&requests, 1);
    assert!(refused.contains(&read_only), "{refused}");
    let escalation = result_of(&requests, 2);
    assert!(
        escalation.contains("is not available while the project"),
        "{escalation}"
    );
    let revoked = result_of(&requests, 6);
    assert!(revoked.contains(&read_only), "{revoked}");

    let mounts = factory.0.lock().unwrap();
    let mounted = mounts.last().expect("the run built a sandbox");
    assert_eq!(mounted.workspace_root, source);
    // The run holds its ancestor's flag: it changes with the project's trust.
    let flag = mounted.read_only_project.as_ref().expect("a worker's flag");
    assert!(flag.get());
    runtime.set_project_trust(project.clone(), ProjectTrust::Approved);
    assert!(!flag.get());
}
