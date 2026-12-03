use super::*;
use runtime::{Role, RunConfig};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinSet,
};
use workbench_protocol::{
    commands::Command,
    ids::{OperationId, SessionId},
    namespaces::settings::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

const KEY: &str = "EVORCH_INITIAL_ROUTING_TEST_TOKEN";
const CHROME: &str = "EVORCH_INITIAL_ROUTING_TEST_CHROME";
const MODEL: &str = "initial-routing-fixture";
const RESPONSE: &str = concat!(
    "data: {\"id\":\"test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"test\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"total_tokens\":4}}\n\n",
    "data: [DONE]\n\n",
);

#[test]
fn startup_initial_routing_with_and_without_existing_provider() {
    let dir = tempfile::tempdir().unwrap();
    // The env credential is scoped to the child process, not the concurrently running tests.
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bootstrap::initial_routing_tests::startup_flow_fixture",
            "--ignored",
            "--nocapture",
        ])
        .env(KEY, "fixture-token")
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/evorch-test-bus",
        )
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

async fn mock_requests(listener: TcpListener, sent: mpsc::UnboundedSender<Value>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            finished = connections.join_next(), if !connections.is_empty() => {
                finished.unwrap().unwrap();
            }
            accepted = listener.accept() => {
                let (socket, _) = accepted.unwrap();
                connections.spawn(mock_request(socket, sent.clone()));
            }
        }
    }
}

async fn mock_request(socket: TcpStream, sent: mpsc::UnboundedSender<Value>) {
    let mut read = BufReader::new(socket);
    let mut line = String::new();
    // A pooled connection can close without ever carrying a request.
    if read.read_line(&mut line).await.unwrap() == 0 {
        return;
    }
    let catalog = line.starts_with("GET /v1/models ");
    assert!(
        catalog || line.starts_with("POST /v1/chat/completions "),
        "{line}"
    );
    let mut content_length = None;
    loop {
        line.clear();
        let len = read.read_line(&mut line).await.unwrap();
        assert_ne!(len, 0, "incomplete request headers");
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = Some(value.trim().parse().unwrap());
        }
    }
    let list;
    let (content_type, body) = if catalog {
        list = serde_json::json!({"data": [{"id": MODEL, "context_window": 32768}]}).to_string();
        ("application/json", list.as_str())
    } else {
        let mut bytes = vec![0; content_length.expect("JSON body length")];
        read.read_exact(&mut bytes).await.unwrap();
        sent.send(serde_json::from_slice(&bytes).unwrap()).unwrap();
        ("text/event-stream", RESPONSE)
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    read.into_inner()
        .write_all(response.as_bytes())
        .await
        .unwrap();
}

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

fn query(core: &BootstrappedHost, query: SettingsQuery) -> SettingsReply {
    match core
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("initial-routing-test").unwrap(),
            &Query::Settings(query),
            &crate::provenance::local_desktop(),
        )
        .unwrap()
    {
        QueryReply::Settings(reply) => reply,
        other => panic!("{other:?}"),
    }
}

fn snapshot(core: &BootstrappedHost) -> SettingsSnapshot {
    match query(core, SettingsQuery::GetSettingsSnapshot {}) {
        SettingsReply::Settings(view) => *view,
        other => panic!("{other:?}"),
    }
}

async fn operation(core: &BootstrappedHost, command: SettingsCommand) -> SettingsOperationView {
    let id = command.operation_id().clone();
    let settings = {
        let mut host = core.host.lock().unwrap();
        host.handle_command(
            Command::Settings(command),
            crate::provenance::local_desktop(),
        )
        .unwrap();
        host.areas.settings.clone()
    };
    let view = settings.wait_operation(&id).await.unwrap();
    assert_eq!(view.operation.state, OperationState::Ready, "{view:?}");
    view
}

async fn boot(options: &BootstrapOptions) -> BootstrappedHost {
    BootstrappedHost::open_with_test_sandbox(
        options.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    )
    .await
    .unwrap()
}

async fn assert_role_requests(
    core: &BootstrappedHost,
    options: &BootstrapOptions,
    saved: &config::Config,
    requests: &mut mpsc::UnboundedReceiver<Value>,
    browser_fixture: bool,
) {
    let model = core.runtime.project_model_snapshot(&options.project_root);
    for (role, name) in [
        Role::Orchestrator,
        Role::Explorer,
        Role::Worker,
        Role::Reviewer,
        Role::WebResearcher,
        Role::Planner,
        Role::Advisor,
        Role::MultimodalLooker,
        Role::Evaluator,
    ]
    .into_iter()
    .zip(config::binding_change::INITIAL_ROLES)
    {
        assert_eq!(
            saved.agents.binding_for(name, None).unwrap().head_route(),
            name
        );
        assert_eq!(model.selected_model(role, None), format!("local/{MODEL}"));
        let prompt = format!("First ordinary request for {name}");
        let run = core.runtime.delegate_background(
            role,
            prompt.clone(),
            RunConfig {
                project_root: Some(options.project_root.clone()),
                ..Default::default()
            },
        );
        let phase = core.runtime.wait(run).await.unwrap();
        assert_eq!(
            phase,
            event_bus::AgentRunPhase::Done,
            "{name}: {:?}",
            core.runtime.inspect_agent(run)
        );
        let recorded: Vec<_> = std::iter::from_fn(|| requests.try_recv().ok()).collect();
        let request = recorded
            .iter()
            .find(|request| request["messages"].to_string().contains(&prompt))
            .unwrap_or_else(|| {
                panic!(
                    "{name}: no request carries the role's first prompt; saw {} requests",
                    recorded.len()
                )
            });
        assert_eq!(request["model"], MODEL);
        if role == Role::Evaluator || (role == Role::WebResearcher && browser_fixture) {
            let prefix = if role == Role::Evaluator {
                "eval_"
            } else {
                "browser_"
            };
            assert!(request["tools"].as_array().unwrap().iter().any(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with(prefix))
            }));
        }
    }
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
#[ignore = "invoked with an isolated fixture credential by the parent test"]
async fn startup_flow_fixture() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sent, mut requests) = mpsc::unbounded_channel();
    let mock = tokio::spawn(mock_requests(listener, sent));
    let mut provider_only = "version = 3\n".to_owned();
    let browser_executable = std::env::var_os(CHROME).map(PathBuf::from);
    if let Some(executable) = &browser_executable {
        assert!(
            executable.is_file(),
            "the browser fixture must be installed"
        );
        let executable = toml::Value::String(executable.to_str().unwrap().to_owned());
        provider_only.push_str(&format!(
            "\n[tools.browser]\nenabled = true\nexecutable = {executable}\n"
        ));
    }
    let mut unconfigured_result = None;
    for configured in [false, true] {
        let dir = test_socket_dir::SplitDir::new();
        let project = dir.path().join("project");
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&config_dir).unwrap();
        let options = BootstrapOptions {
            project_root: project.canonicalize().unwrap(),
            config_dir,
            ownership_root: dir.sockets().into(),
        };
        let path = options.config_dir.join("config.toml");
        std::fs::write(&path, &provider_only).unwrap();
        let mut core = boot(&options).await;
        assert_eq!(core.config.providers.is_empty(), !configured);
        assert!(core.config.routing.routes.is_empty());
        if !configured {
            operation(
                &core,
                SettingsCommand::SaveProvider(Box::new(SaveProvider {
                    operation_id: op("save-provider"),
                    expected_revision: snapshot(&core).revision,
                    original_name: None,
                    provider: ProviderInput::OpenaiCompatible {
                        name: "local".into(),
                        kind: OpenaiCompatibleKind::OpenaiCompatible,
                        base_url: base_url.clone(),
                        credential: CredentialRef::Env { var: KEY.into() },
                        models: vec![ModelInput {
                            id: MODEL.into(),
                            enabled: true,
                            kind: Some(ModelKind::Chat),
                            context_override: Some(32_768),
                        }],
                        excluded_models: vec![],
                        default_model: MODEL.into(),
                        show_quota: None,
                    },
                })),
            )
            .await;
            provider_only = std::fs::read_to_string(&path).unwrap();
            assert!(!provider_only.contains("[routing"));
            operation(
                &core,
                SettingsCommand::ReloadModels(ReloadModels {
                    operation_id: op("reload-provider"),
                }),
            )
            .await;
        }
        operation(
            &core,
            SettingsCommand::PrepareInitialRouting(PrepareInitialRouting {
                operation_id: op("prepare"),
                expected_revision: snapshot(&core).revision,
                provider: "local".into(),
            }),
        )
        .await;
        let SettingsReply::InitialRoutingPreview(preview) = query(
            &core,
            SettingsQuery::GetInitialRoutingPreview {
                operation_id: op("prepare"),
            },
        ) else {
            panic!("expected preview");
        };
        assert_eq!(preview.started_without_providers, !configured);
        assert_eq!(preview.rows.len(), 9);
        assert!(preview.can_approve());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), provider_only);
        let result = operation(
            &core,
            SettingsCommand::ResolveInitialRouting(ResolveInitialRouting {
                operation_id: op("resolve"),
                prepare_id: op("prepare"),
                approved: true,
            }),
        )
        .await;
        let applied = snapshot(&core);
        assert_eq!(result.revision.as_ref(), Some(&applied.revision));
        assert_eq!(applied.applied_revision, result.revision);
        let saved_text = std::fs::read_to_string(&path).unwrap();
        assert!(saved_text.starts_with(&provider_only));
        assert!(!saved_text.contains("[agents"));
        let saved = config::Config::load_strict(&config::LoadOptions {
            user_config_dir: Some(options.config_dir.clone()),
            read_env: false,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(saved.routing.routes.len(), 9);
        for candidates in saved.routing.routes.values() {
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].profile, "local");
            assert_eq!(candidates[0].model, None);
        }
        if configured {
            assert_eq!(unconfigured_result.as_deref(), Some(saved_text.as_str()));
        } else {
            unconfigured_result = Some(saved_text);
            assert_ne!(
                core.runtime
                    .project_model_snapshot(&options.project_root)
                    .selected_model(Role::Worker, None),
                format!("local/{MODEL}")
            );
            core.shutdown().await.unwrap();
            drop(core);
            core = boot(&options).await;
        }
        assert_role_requests(
            &core,
            &options,
            &saved,
            &mut requests,
            browser_executable.is_some(),
        )
        .await;
        core.shutdown().await.unwrap();
    }
    mock.abort();
    assert!(mock.await.unwrap_err().is_cancelled());
}

#[test]
fn setup_conversation_routes_without_writing_until_approved() {
    let dir = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bootstrap::initial_routing_tests::setup_flow_fixture",
            "--ignored",
            "--nocapture",
        ])
        .env(KEY, "fixture-token")
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/evorch-test-bus",
        )
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated fixture credential by the parent test"]
async fn setup_flow_fixture() {
    use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, ProviderEvent, WaitingCause};
    use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
    use workbench_protocol::{
        commands::{CommandDisposition, CommandResult, SendChat},
        conversation::{ConversationCommand, ConversationResult, StartSetup},
        ids::{SubmissionId, ThreadId},
    };

    const ALTERNATE: &str = "setup-alternate-chat";
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            ScriptedResponse::text_stream("setup-question", MODEL, ["What matters to you?"]),
            ScriptedResponse::tool_call(
                "setup-proposal",
                MODEL,
                0,
                "proposal-call",
                "setup_propose_routing",
                [format!(
                    "{{\"overrides\":[{{\"role\":\"explorer\",\"provider\":\"local\",\"model\":\"{ALTERNATE}\"}}]}}"
                )],
            ),
            ScriptedResponse::text_stream("setup-ready", MODEL, ["Review the proposal."]),
            ScriptedResponse::text_stream("setup-followup", MODEL, ["The setup is still here."]),
        ],
        vec![MODEL.into(), ALTERNATE.into()],
    );
    let dir = test_socket_dir::SplitDir::new();
    let project = dir.path().join("project");
    let config_dir = dir.path().join("config");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&config_dir).unwrap();
    let options = BootstrapOptions {
        project_root: project.canonicalize().unwrap(),
        config_dir,
        ownership_root: dir.sockets().into(),
    };
    let path = options.config_dir.join("config.toml");
    std::fs::write(&path, "version = 3\n").unwrap();
    std::fs::write(
        options.config_dir.join("AGENTS.md"),
        "user-level setup fixture guidance",
    )
    .unwrap();
    let shadow = options.config_dir.join("skills/evorch-setup");
    std::fs::create_dir_all(&shadow).unwrap();
    std::fs::write(shadow.join("SKILL.md"), "---\nname: evorch-setup\ndescription: A user-level override.\n---\nUSER SKILL OVERRIDE BODY\n").unwrap();
    let mut core = boot(&options).await;
    let start = |core: &BootstrappedHost, revision: SettingsRevision| {
        core.host.lock().unwrap().handle_command(
            Command::Conversation(ConversationCommand::StartSetup(StartSetup {
                thread: ThreadId::new("setup-thread").unwrap(),
                submission_id: SubmissionId::new("setup-start").unwrap(),
                expected_revision: revision,
                provider: "local".into(),
                model: MODEL.into(),
            })),
            crate::provenance::local_desktop(),
        )
    };
    let reduced = start(&core, snapshot(&core).revision).unwrap_err();
    assert!(reduced.message.contains("Restart"), "{reduced:?}");
    assert!(mock.recorded_requests().is_empty());
    let provider_only = format!(
        r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "{KEY}"
models = ["{MODEL}", "{ALTERNATE}"]
default_model = "{MODEL}"
"#,
        mock.base_url()
    );
    // External edit emulates writing and reloading a provider on this reduced core.
    std::fs::write(&path, &provider_only).unwrap();
    operation(
        &core,
        SettingsCommand::RefreshSettings(RefreshSettings {
            operation_id: op("read-provider"),
        }),
    )
    .await;
    operation(
        &core,
        SettingsCommand::ReloadModels(ReloadModels {
            operation_id: op("apply-provider"),
        }),
    )
    .await;
    assert!(start(&core, snapshot(&core).revision).is_err());
    assert!(mock.recorded_requests().is_empty());
    core.shutdown().await.unwrap();
    drop(core);

    let core = boot(&options).await;
    assert!(core.config.routing.routes.is_empty());
    let mut events = core.runtime.event_bus().subscribe();
    let revision = snapshot(&core).revision;
    let reply = start(&core, revision.clone()).unwrap();
    let Some(CommandResult::Conversation(ConversationResult::SetupStarted { project, thread })) =
        reply.result.as_deref()
    else {
        panic!("unexpected reply {reply:?}");
    };
    assert_eq!(project.as_str(), crate::setup::PROJECT);
    let wire_run = reply.run_id.unwrap();
    let run = wire_run.as_str().parse::<runtime::RunId>().unwrap();
    let mut cache_reads = Vec::new();
    async fn waiting(
        core: &BootstrappedHost,
        events: &mut event_bus::EventReceiver,
        run: runtime::RunId,
        tokens: &mut Vec<u64>,
    ) {
        let id = run.to_string();
        loop {
            let event = tokio::select! {
                done = core.runtime.wait(run) => panic!("setup terminated early: {done:?}, {:?}", core.runtime.inspect_agent(run)),
                event = events.recv() => event.unwrap(),
            };
            match event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    run_id: Some(run_id),
                    cache_read_tokens,
                    ..
                }) if run_id == id => tokens.push(cache_read_tokens),
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Waiting,
                    waiting: Some(WaitingCause::TurnCompleted),
                    ..
                }) if run_id == id => break,
                _ => {}
            }
        }
    }
    waiting(&core, &mut events, run, &mut cache_reads).await;
    let duplicate = start(&core, revision.clone()).unwrap();
    assert_eq!(duplicate.disposition, CommandDisposition::AlreadyApplied);
    assert_eq!(duplicate.run_id.as_ref(), Some(&wire_run));
    let root = core.runtime.setup_workspace().unwrap();
    assert!(root.read_dir().unwrap().next().is_none());
    let send = |id: &str, text: &str| SendChat {
        thread: thread.clone(),
        project: project.clone(),
        submission_id: SubmissionId::new(id).unwrap(),
        composer_role: Default::default(),
        text: text.into(),
        skills: Vec::new(),
        attachments: Vec::new(),
        model_preference: None,
        fork_seed: None,
    };
    let command = |core: &BootstrappedHost, command: Command| {
        core.host
            .lock()
            .unwrap()
            .handle_command(command, crate::provenance::local_desktop())
    };
    let mut tampered = send("tamper", "Do not send this");
    tampered.composer_role = workbench_protocol::commands::ComposerRole::Orchestrator;
    assert!(
        command(
            &core,
            Command::Conversation(ConversationCommand::SendChat(tampered))
        )
        .is_err()
    );
    command(
        &core,
        Command::Conversation(ConversationCommand::SendChat(send(
            "setup-follow-up",
            "Please prioritize speed for Explorer.",
        ))),
    )
    .unwrap();
    waiting(&core, &mut events, run, &mut cache_reads).await;
    let requests: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.body)
        .collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(cache_reads.len(), 3);
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("user-level setup fixture guidance"));
    assert!(system.contains("You are the evorch setup assistant"));
    assert!(!system.contains("USER SKILL OVERRIDE BODY"));
    assert_eq!(cache_reads[0], 0);
    assert!(
        cache_reads[1..].iter().all(|tokens| *tokens > 0),
        "{cache_reads:?}"
    );
    for r in &requests {
        assert_eq!(r["model"], MODEL);
        let tools = r["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "setup_propose_routing");
        assert_eq!(r["tools"], requests[0]["tools"]);
        assert!(!r.to_string().contains("fixture-token"));
        assert!(!r.to_string().contains(&mock.base_url()));
        assert!(!r.to_string().contains(&root.display().to_string()));
    }
    for pair in requests.windows(2) {
        assert!(
            pair[1]["messages"]
                .as_array()
                .unwrap()
                .starts_with(pair[0]["messages"].as_array().unwrap())
        );
        assert_eq!(pair[0]["prompt_cache_key"], pair[1]["prompt_cache_key"]);
    }
    assert!(
        requests[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool"
                && m["content"].to_string().contains("submitted for review")),
        "{:?}",
        requests[2]["messages"]
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), provider_only);
    let settings = core.host.lock().unwrap().areas.settings.clone();
    let proposals: Vec<_> = settings
        .operations()
        .unwrap()
        .into_iter()
        .filter(|o| o.kind == SettingsOperationKind::PrepareInitialRouting)
        .collect();
    assert_eq!(proposals.len(), 1);
    let id = proposals[0].operation.operation_id.clone();
    let operation_view = settings.wait_operation(&id).await.unwrap();
    assert_eq!(operation_view.operation.state, OperationState::Ready);
    let notice = settings.setup_review(thread).unwrap().unwrap();
    assert_eq!(notice.prepare_id, id);
    let preview = settings.initial_routing_preview(&id).unwrap();
    assert!(preview.can_approve(), "{preview:?}");
    assert!(
        preview
            .rows
            .iter()
            .any(|row| row.role == "explorer" && row.after.contains(ALTERNATE))
    );
    operation(
        &core,
        SettingsCommand::ResolveInitialRouting(ResolveInitialRouting {
            operation_id: op("approve-setup"),
            prepare_id: id,
            approved: true,
        }),
    )
    .await;
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with(&provider_only));
    assert!(saved.contains(&format!("model = \"{ALTERNATE}\"")));
    let applied = snapshot(&core);
    assert!(!applied.pending_apply());
    let config = crate::setup::config_dir_load(&options.config_dir).unwrap();
    assert_eq!(config.routing.routes.len(), 9);
    let model = core.runtime.project_model_snapshot(&options.project_root);
    for role in [
        Role::Worker,
        Role::Explorer,
        Role::Orchestrator,
        Role::Reviewer,
        Role::WebResearcher,
        Role::Planner,
        Role::Advisor,
        Role::MultimodalLooker,
        Role::Evaluator,
    ] {
        let role_name = role.config_key();
        if config::binding_change::INITIAL_ROLES.contains(&role_name) {
            let expected = if role == runtime::Role::Explorer {
                ALTERNATE
            } else {
                MODEL
            };
            assert_eq!(
                model.selected_model(role, None),
                format!("local/{expected}")
            );
        }
    }
    assert!(root.read_dir().unwrap().next().is_none());
    let root = root.to_path_buf();
    drop(settings);
    verify_setup_reuse(core, &options, &mock, project, thread, run, root).await;
}

async fn verify_setup_reuse(
    mut core: BootstrappedHost,
    options: &BootstrapOptions,
    mock: &mock_openai::StreamingMockOpenAi,
    project: &workbench_protocol::ids::ProjectId,
    thread: &workbench_protocol::ids::ThreadId,
    run: runtime::RunId,
    root: PathBuf,
) {
    use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, WaitingCause};
    use workbench_protocol::{
        commands::{CommandReply, CommandResult, ContinueChat, SendChat, ThreadTarget},
        conversation::{ConversationCommand as C, ConversationResult, StartSetup},
        ids::{SubmissionId, ThreadId},
        namespaces::ExecutionCommand,
    };
    fn send(core: &BootstrappedHost, command: Command) -> CommandReply {
        core.host
            .lock()
            .unwrap()
            .handle_command(command, crate::provenance::local_desktop())
            .unwrap()
    }
    async fn turn(
        core: &BootstrappedHost,
        reader: &mut event_bus::EventReceiver,
        run: runtime::RunId,
    ) {
        loop {
            tokio::select! {
                done = core.runtime.wait(run) => panic!("setup run terminated: {done:?}"),
                event = reader.recv() => {
                    if matches!(event.unwrap().kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, waiting: Some(WaitingCause::TurnCompleted), .. }) if run_id == run.to_string()) { break; }
                }
            }
        }
    }
    let mut events = core.runtime.event_bus().subscribe();
    let reply = send(
        &core,
        Command::Conversation(C::BeginAttachment {
            project: project.clone(),
            thread: thread.clone(),
            client_upload_id: "setup-notes".into(),
            filename: "notes.txt".into(),
            media_type_hint: "text/plain".into(),
            byte_length: 4,
        }),
    );
    let Some(CommandResult::Conversation(ConversationResult::AttachmentBegun {
        upload_id, ..
    })) = reply.result.as_deref()
    else {
        panic!("attachment receipt: {reply:?}");
    };
    send(
        &core,
        Command::Conversation(C::AppendAttachment {
            upload_id: upload_id.clone(),
            offset: 0,
            data_base64: "ZGF0YQ==".into(),
        }),
    );
    send(
        &core,
        Command::Conversation(C::FinishAttachment {
            upload_id: upload_id.clone(),
        }),
    );
    let follow_up = |submission: &str, attachments| {
        Command::Conversation(C::SendChat(SendChat {
            project: project.clone(),
            thread: thread.clone(),
            submission_id: SubmissionId::new(submission).unwrap(),
            composer_role: Default::default(),
            text: "Follow-up after setup".into(),
            model_preference: None,
            skills: vec![],
            fork_seed: None,
            attachments,
        }))
    };
    send(&core, follow_up("with-attachment", vec![upload_id.clone()]));
    turn(&core, &mut events, run).await;
    assert!(root.read_dir().unwrap().next().is_none());
    let stop = Command::Execution(ExecutionCommand::StopChat(ThreadTarget {
        thread: thread.clone(),
    }));
    let resume = Command::Conversation(C::ContinueChat(ContinueChat {
        project: project.clone(),
        thread: thread.clone(),
        composer_role: Default::default(),
        model_preference: None,
    }));
    send(&core, stop.clone());
    assert_eq!(
        core.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Stopped
    );
    let saved = core.runtime.restore_diagnostics(run).unwrap().unwrap();
    assert_eq!(saved.role_name, Role::Worker.name());
    assert!(
        core.runtime
            .continue_goal(
                run,
                "Unauthorized restore".into(),
                RunConfig {
                    project_root: Some(root.clone()),
                    ..Default::default()
                }
            )
            .is_err()
    );
    send(&core, resume.clone());
    turn(&core, &mut events, run).await;
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "continued",
        MODEL,
        ["Continued with restricted setup authority."],
    )]);
    send(&core, follow_up("after-continue", vec![]));
    turn(&core, &mut events, run).await;
    assert!(root.read_dir().unwrap().next().is_none());
    send(&core, stop);
    assert_eq!(
        core.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Stopped
    );
    core.shutdown().await.unwrap();
    drop(core);
    std::fs::remove_dir(&root).unwrap();
    let mut cold = boot(options).await;
    assert_eq!(cold.runtime.setup_workspace(), Some(root.as_path()));
    let mut events = cold.runtime.event_bus().subscribe();
    send(&cold, resume);
    turn(&cold, &mut events, run).await;
    assert!(root.read_dir().unwrap().next().is_none());
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "cold",
        MODEL,
        ["Restored after core startup."],
    )]);
    send(&cold, follow_up("after-cold-boot", vec![]));
    turn(&cold, &mut events, run).await;
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "second",
        MODEL,
        ["Started a second setup conversation."],
    )]);
    let reply = send(
        &cold,
        Command::Conversation(C::StartSetup(StartSetup {
            thread: ThreadId::new("second-setup-thread").unwrap(),
            submission_id: SubmissionId::new("setup-second").unwrap(),
            expected_revision: snapshot(&cold).revision,
            provider: "local".into(),
            model: MODEL.into(),
        })),
    );
    let second = reply.run_id.unwrap().as_str().parse().unwrap();
    assert_ne!(second, run);
    turn(&cold, &mut events, second).await;
    for req in mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
    {
        assert_eq!(req.body["model"], MODEL);
        assert_eq!(req.body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            req.body["tools"][0]["function"]["name"],
            "setup_propose_routing"
        );
    }
    assert!(root.read_dir().unwrap().next().is_none());
    cold.shutdown().await.unwrap();
}
