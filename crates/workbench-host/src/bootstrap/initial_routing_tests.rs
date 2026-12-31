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
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "agent runs build a bubblewrap sandbox, which needs Linux"
)]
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

pub(super) fn snapshot(core: &BootstrappedHost) -> SettingsSnapshot {
    match query(core, SettingsQuery::GetSettingsSnapshot {}) {
        SettingsReply::Settings(view) => *view,
        other => panic!("{other:?}"),
    }
}

pub(super) async fn operation(
    core: &BootstrappedHost,
    command: SettingsCommand,
) -> SettingsOperationView {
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

pub(super) async fn boot(options: &BootstrapOptions) -> BootstrappedHost {
    BootstrappedHost::open_with_test_sandbox(
        options.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    )
    .await
    .unwrap()
}

async fn boot_guided(
    options: &BootstrapOptions,
    guide: &Arc<setup_guide_seam::CountingGuide>,
) -> BootstrappedHost {
    setup_guide_seam::scope(guide.clone(), boot(options)).await
}

async fn assert_role_requests(
    core: &BootstrappedHost,
    options: &BootstrapOptions,
    saved: &config::Config,
    requests: &mut mpsc::UnboundedReceiver<Value>,
    browser_fixture: bool,
) -> serde_json::Map<String, Value> {
    let mut sent_tools = serde_json::Map::new();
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
        sent_tools.insert(name.to_owned(), request["tools"].clone());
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
    sent_tools
}

/// What a core offers every role, with the directories of this run made comparable: the
/// build-owned catalog a restart records and the tools each role's first request carries.
fn tool_surface(
    core: &BootstrappedHost,
    sent_tools: serde_json::Map<String, Value>,
    directories: &[&std::path::Path],
) -> Value {
    let mut surface = serde_json::json!({
        "restart_catalog": core.runtime.restart_builtin_tool_catalog(&[]),
        "sent_tools": sent_tools,
    })
    .to_string();
    for directory in directories {
        surface = surface.replace(directory.to_str().unwrap(), "<dir>");
    }
    serde_json::from_str(&surface).unwrap()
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
    let mut unconfigured_surface = None;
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
                    sign_in: None,
                    api_key: None,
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
                        max_concurrent_requests: None,
                        stop_at_quota_used_percent: None,
                        stop_below_balance_usd: None,
                        management_credential: None,
                        supports_fast: false,
                    },
                    management_key: None,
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
        assert!(!preview.started_without_providers);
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
        }
        let sent_tools = assert_role_requests(
            &core,
            &options,
            &saved,
            &mut requests,
            browser_executable.is_some(),
        )
        .await;
        let directories = [
            options.project_root.as_path(),
            options.config_dir.as_path(),
            dir.path(),
        ];
        let surface = tool_surface(&core, sent_tools, &directories);
        if configured {
            // The core that got its provider from a reload offers exactly what a core started
            // with it does, so a restart recovers its runs with the same catalog.
            assert_eq!(unconfigured_surface.as_ref(), Some(&surface));
        } else {
            unconfigured_surface = Some(surface);
        }
        core.shutdown().await.unwrap();
    }
    mock.abort();
    assert!(mock.await.unwrap_err().is_cancelled());
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "agent runs build a bubblewrap sandbox, which needs Linux"
)]
fn setup_conversation_routes_without_writing_until_approved() {
    use std::os::unix::fs::PermissionsExt;
    // The first provider reaches the core by an external edit and reload, then by a save.
    for fixture in ["setup_flow_fixture", "setup_flow_first_provider_fixture"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("bootstrap::initial_routing_tests::{fixture}"),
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
            "{fixture}\n{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    }
}

/// How the first provider reaches the running core in the setup flow.
#[derive(Clone, Copy)]
enum FirstApply {
    /// Another editor writes the file; the core reads it and reloads the models.
    Reload,
    /// The provider is saved through the settings command, which applies it itself (#1750).
    Save,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated fixture credential by the parent test"]
async fn setup_flow_fixture() {
    setup_flow(FirstApply::Reload).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated fixture credential by the parent test"]
async fn setup_flow_first_provider_fixture() {
    setup_flow(FirstApply::Save).await;
}

async fn setup_flow(first: FirstApply) {
    use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, ProviderEvent, WaitingCause};
    use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
    use workbench_protocol::{
        commands::{CommandDisposition, CommandResult, SendChat},
        conversation::{ConversationCommand, ConversationResult, StartSetup},
        ids::{SubmissionId, ThreadId},
    };

    const ALTERNATE: &str = "setup-alternate-chat";
    let guide = Arc::new(setup_guide_seam::CountingGuide::default());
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
    let core = boot_guided(&options, &guide).await;
    let start = |core: &BootstrappedHost, revision: SettingsRevision| {
        core.host.lock().unwrap().handle_command(
            Command::Conversation(ConversationCommand::StartSetup(StartSetup {
                summary_ref: None,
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
    assert!(!reduced.message.contains("Restart"), "{reduced:?}");
    assert!(mock.recorded_requests().is_empty());
    let availability = core
        .host
        .lock()
        .unwrap()
        .handle_query(
            &SessionId::new("initial-routing-test").unwrap(),
            &Query::Conversation(
                workbench_protocol::conversation::ConversationQuery::GetSetupAvailability {},
            ),
            &crate::provenance::local_desktop(),
        )
        .unwrap();
    assert!(
        matches!(
            availability,
            QueryReply::Conversation(
                workbench_protocol::conversation::ConversationReply::SetupAvailability {
                    started_without_providers: false
                }
            )
        ),
        "{availability:?}"
    );
    // Still no provider: the reload applies the file as it is and the core stays usable.
    operation(
        &core,
        SettingsCommand::ReloadModels(ReloadModels {
            operation_id: op("apply-empty"),
        }),
    )
    .await;
    assert!(snapshot(&core).apply_failure.is_none());
    let mut provider_only = format!(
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
    match first {
        FirstApply::Reload => {
            // External edit emulates writing a provider; the reload applies it to this core
            // without a restart (#1750).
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
        }
        FirstApply::Save => {
            // The first provider is saved through the settings command: the save applies it
            // itself, with no external edit and no ReloadModels.
            let model = |id: &str| ModelInput {
                id: id.into(),
                enabled: true,
                kind: None,
                context_override: None,
            };
            let saved = operation(
                &core,
                SettingsCommand::SaveProvider(Box::new(SaveProvider {
                    sign_in: None,
                    api_key: None,
                    operation_id: op("save-first-provider"),
                    expected_revision: snapshot(&core).revision,
                    original_name: None,
                    provider: ProviderInput::OpenaiCompatible {
                        name: "local".into(),
                        kind: OpenaiCompatibleKind::OpenaiCompatible,
                        base_url: mock.base_url(),
                        credential: CredentialRef::Env { var: KEY.into() },
                        models: vec![model(MODEL), model(ALTERNATE)],
                        excluded_models: vec![],
                        default_model: MODEL.into(),
                        supports_fast: false,
                        show_quota: None,
                        max_concurrent_requests: None,
                        stop_at_quota_used_percent: None,
                        stop_below_balance_usd: None,
                        management_credential: None,
                    },
                    management_key: None,
                })),
            )
            .await;
            let after = snapshot(&core);
            assert_eq!(saved.revision.as_ref(), Some(&after.revision));
            assert_eq!(after.applied_revision.as_ref(), Some(&after.revision));
            assert!(!after.pending_apply() && after.apply_failure.is_none());
            provider_only = std::fs::read_to_string(&path).unwrap();
            assert!(
                provider_only.contains("[providers.local]"),
                "{provider_only}"
            );
        }
    }
    assert!(mock.recorded_requests().is_empty());
    assert!(core.config.routing.routes.is_empty());
    let mut events = core.runtime.event_bus().subscribe();
    let revision = snapshot(&core).revision;
    let stale = SettingsRevision::new("0".repeat(64)).unwrap();
    assert!(start(&core, stale).is_err());
    assert!(mock.recorded_requests().is_empty());
    assert_eq!(guide.calls(), 0, "a refused start must not fetch");
    let reply = start(&core, revision.clone()).unwrap();
    let Some(CommandResult::Conversation(ConversationResult::SetupStarted { project, thread })) =
        reply.result.as_deref()
    else {
        panic!("unexpected reply {reply:?}");
    };
    assert_eq!(project.as_str(), crate::setup::PROJECT);
    let wire_run = reply.run_id.unwrap();
    let run = wire_run.as_str().parse::<runtime::RunId>().unwrap();
    // A new conversation is titled with the assistant's current name.
    let titled = workspace_state::SidebarStore::new(options.config_dir.join("sidebar.json"))
        .read_unlocked()
        .unwrap()
        .sidebar
        .threads
        .iter()
        .find(|record| record.id == workspace_state::ThreadId::new(thread.as_str()))
        .map(|record| record.title.clone());
    assert_eq!(titled.as_deref(), Some("Settings assistant"));
    let mut cache_reads = Vec::new();
    async fn waiting(
        core: &BootstrappedHost,
        events: &mut event_bus::EventReceiver,
        run: runtime::RunId,
        tokens: &mut Vec<(u64, u64)>,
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
                    input_tokens,
                    cache_read_tokens,
                    ..
                }) if run_id == id => tokens.push((input_tokens, cache_read_tokens)),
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
    assert_eq!(
        guide.calls(),
        1,
        "one accepted start fetches once; a resend does not"
    );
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
        thread_review: None,
    };
    let command = |core: &BootstrappedHost, command: Command| {
        core.host
            .lock()
            .unwrap()
            .handle_command(command, crate::provenance::local_desktop())
    };
    let mut tampered = send("tamper", "Do not send this");
    tampered.composer_role = workbench_protocol::commands::ComposerRole::Orchestrator;
    let mut moved = send("wrong-project", "Do not send this");
    moved.project = workbench_protocol::ids::ProjectId::new("ordinary-project").unwrap();
    let mut fork = send("fork", "Do not fork this");
    fork.fork_seed = Some(workbench_protocol::commands::ForkSeed {
        source_run_id: wire_run.clone(),
        context_len: workbench_protocol::wire::MessageCount(1),
    });
    let preference = |model| workbench_protocol::commands::ModelPreference {
        profile: "local".into(),
        model,
        speed: Default::default(),
        daybreak: Default::default(),
        reasoning_effort: None,
    };
    let mut changed = send("change", "Do not change the model");
    changed.model_preference = Some(preference(Some(ALTERNATE.into())));
    let mut cleared = send("clear", "Do not clear the model");
    cleared.model_preference = Some(preference(None));
    for invalid in [
        tampered,
        moved,
        fork,
        changed,
        cleared,
        send("goal", "/goal test"),
    ] {
        assert!(
            command(
                &core,
                Command::Conversation(ConversationCommand::SendChat(invalid))
            )
            .is_err()
        );
    }
    assert!(
        command(
            &core,
            Command::Conversation(ConversationCommand::ContinueChat(
                workbench_protocol::commands::ContinueChat {
                    project: project.clone(),
                    thread: thread.clone(),
                    composer_role: Default::default(),
                    model_preference: Some(preference(Some(ALTERNATE.into()))),
                },
            )),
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
    let reference =
        crate::setup::guide::reference_for(Some(&setup_guide_seam::CountingGuide::document(1)));
    let first_user = |request: &Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "user")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        first_user(&requests[0]),
        format!("{reference}\n\n{}", crate::setup::START)
    );
    for request in &requests {
        assert_eq!(first_user(request), first_user(&requests[0]));
        assert_eq!(
            request
                .to_string()
                .matches("Model-routing reference")
                .count(),
            1
        );
        assert_eq!(
            request.to_string().matches("remote guide document").count(),
            1
        );
    }
    let tail = requests[2]["messages"].as_array().unwrap();
    assert!(tail.iter().any(|m| m["role"] == "user" && m["content"] == "Please prioritize speed for Explorer."));
    assert_eq!(guide.calls(), 1, "later turns never ask again");
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("user-level setup fixture guidance"));
    assert!(system.contains("You are the evorch setup assistant"));
    assert!(!system.contains("USER SKILL OVERRIDE BODY"));
    assert_eq!(cache_reads[0].1, 0);
    for pair in cache_reads.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(pair[1].1, pair[0].0);
    }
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
    // Keep a normal Worker with sent tool history alive while setup is approved
    // and applies new routes. A same-name user skill cannot authorize the tool.
    mock.enqueue([
        ScriptedResponse::tool_call(
            "ordinary-forged-setup",
            MODEL,
            0,
            "ordinary-call",
            "setup_propose_routing",
            [r#"{"overrides":[]}"#],
        ),
        ScriptedResponse::text_stream("ordinary-first", MODEL, ["Ordinary conversation."]),
    ]);
    let ordinary_input = "This is an ordinary conversation.";
    let ordinary = core
        .runtime
        .delegate_chat(
            "ordinary-with-setup-skill",
            Role::Worker,
            ordinary_input.into(),
            RunConfig {
                project_root: Some(options.project_root.clone()),
                model_preference: Some(runtime::ModelPreference {
                    profile: "local".into(),
                    model: Some(MODEL.into()),
                    daybreak: Default::default(),
                    speed: Default::default(),
                    reasoning_effort: None,
                }),
                load_skills: vec!["evorch-setup".into()],
                interactive: true,
                keep_alive: true,
                conversation: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut ordinary_cache = Vec::new();
    waiting(&core, &mut events, ordinary, &mut ordinary_cache).await;
    let ordinary_requests = || {
        mock.recorded_requests()
            .into_iter()
            .filter(|r| {
                r.path == "/v1/chat/completions"
                    && r.body["messages"].as_array().is_some_and(|messages| {
                        messages.iter().any(|message| {
                            message["role"] == "user"
                                && message["content"].as_str() == Some(ordinary_input)
                        })
                    })
            })
            .map(|r| r.body)
            .collect::<Vec<_>>()
    };
    let before = ordinary_requests();
    assert_eq!(before.len(), 2);
    let ordinary_system = before[0]["messages"][0]["content"].as_str().unwrap();
    assert!(ordinary_system.contains("USER SKILL OVERRIDE BODY"));
    assert!(!ordinary_system.contains("You are the evorch setup assistant"));
    assert!(
        before[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| { tool["function"]["name"] != "setup_propose_routing" })
    );
    assert!(
        before[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "tool"
                    && message["tool_call_id"] == "ordinary-call"
                    && !message["content"]
                        .to_string()
                        .contains("submitted for review")
            })
    );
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
    mock.enqueue([ScriptedResponse::text_stream(
        "ordinary-after-reload",
        MODEL,
        ["Ordinary follow-up after approval."],
    )]);
    core.runtime
        .send_message(ordinary, "Continue the ordinary conversation.".into())
        .unwrap();
    waiting(&core, &mut events, ordinary, &mut ordinary_cache).await;
    let after = ordinary_requests();
    assert_eq!(after.len(), 3);
    assert!(
        before
            .iter()
            .chain(&after)
            .all(|r| !r.to_string().contains("Model-routing reference"))
    );
    assert_eq!(&after[..2], &before);
    assert_eq!(ordinary_cache.len(), 3);
    for pair in ordinary_cache.windows(2) {
        assert!(pair[0].0 > 0);
        assert_eq!(pair[1].1, pair[0].0);
    }
    for pair in after.windows(2) {
        use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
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
    drop(settings);
    mock.enqueue([ScriptedResponse::text_stream(
        "setup-followup",
        MODEL,
        ["The setup is still here."],
    )]);
    verify_setup_reuse(
        core,
        &options,
        &mock,
        project,
        thread,
        run,
        &provider_only,
        &guide,
    )
    .await;
}

/// Holds the reference until the test releases it, so the test can look at the
/// host while a new setup conversation is waiting for it.
struct GateGuide {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl runtime::setup::SetupGuideSource for GateGuide {
    async fn initial_reference(&self) -> String {
        self.entered.notify_one();
        self.release.notified().await;
        crate::setup::guide::reference_for(None)
    }
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "agent runs build a bubblewrap sandbox, which needs Linux"
)]
fn a_pending_guide_delays_only_the_first_model_request() {
    let dir = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bootstrap::initial_routing_tests::setup_guide_gate_fixture",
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
async fn setup_guide_gate_fixture() {
    use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, WaitingCause};
    use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
    use workbench_protocol::{
        commands::CommandResult,
        conversation::{ConversationCommand, ConversationResult, StartSetup},
        ids::{SubmissionId, ThreadId},
        namespaces::ExecutionCommand,
    };

    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![ScriptedResponse::text_stream("gate", MODEL, ["Ready."])],
        vec![MODEL.into()],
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
    std::fs::write(
        options.config_dir.join("config.toml"),
        format!(
            r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "{KEY}"
models = ["{MODEL}"]
default_model = "{MODEL}"
"#,
            mock.base_url()
        ),
    )
    .unwrap();
    let gate = Arc::new(GateGuide {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let mut core = setup_guide_seam::scope(gate.clone(), boot(&options)).await;
    let mut events = core.runtime.event_bus().subscribe();
    let start = |thread: &str| {
        let revision = snapshot(&core).revision;
        let reply = core
            .host
            .lock()
            .unwrap()
            .handle_command(
                Command::Conversation(ConversationCommand::StartSetup(StartSetup {
                    summary_ref: None,
                    thread: ThreadId::new(thread).unwrap(),
                    submission_id: SubmissionId::new(thread).unwrap(),
                    expected_revision: revision,
                    provider: "local".into(),
                    model: MODEL.into(),
                })),
                crate::provenance::local_desktop(),
            )
            .unwrap();
        let Some(CommandResult::Conversation(ConversationResult::SetupStarted { thread, .. })) =
            reply.result.as_deref()
        else {
            panic!("unexpected reply {reply:?}");
        };
        (
            thread.clone(),
            reply
                .run_id
                .unwrap()
                .as_str()
                .parse::<runtime::RunId>()
                .unwrap(),
        )
    };

    let (_, run) = start("gate-wait");
    gate.entered.notified().await;
    // The start reply is already back. Another host request is answered, the
    // host lock is free, and the model has not been asked yet.
    assert!(core.host.try_lock().is_ok());
    snapshot(&core);
    assert!(
        mock.recorded_requests()
            .iter()
            .all(|r| r.path != "/v1/chat/completions")
    );
    gate.release.notify_one();
    let id = run.to_string();
    loop {
        let event = tokio::select! {
            done = core.runtime.wait(run) => panic!("setup terminated early: {done:?}"),
            event = events.recv() => event.unwrap(),
        };
        if matches!(event.kind, EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to: AgentRunPhase::Waiting, waiting: Some(WaitingCause::TurnCompleted), ..
        }) if run_id == id)
        {
            break;
        }
    }
    let chat: Vec<_> = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .collect();
    assert_eq!(chat.len(), 1);
    let user = chat[0].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert_eq!(
        user,
        format!(
            "{}\n\n{}",
            crate::setup::guide::reference_for(None),
            crate::setup::START
        )
    );

    // Stop while the reference is pending: the run ends stopped and the model
    // is never asked.
    let (stopped_thread, stopped) = start("gate-stop");
    gate.entered.notified().await;
    core.host
        .lock()
        .unwrap()
        .handle_command(
            Command::Execution(ExecutionCommand::StopChat(
                workbench_protocol::commands::StopChat::root_only(
                    stopped_thread,
                    workbench_protocol::ids::RunId::new(stopped.to_string()).unwrap(),
                ),
            )),
            crate::provenance::local_desktop(),
        )
        .unwrap();
    gate.release.notify_one();
    assert_eq!(
        core.runtime.wait(stopped).await.unwrap(),
        AgentRunPhase::Stopped
    );
    assert_eq!(
        mock.recorded_requests()
            .iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .count(),
        1
    );
    core.shutdown().await.unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn verify_setup_reuse(
    mut core: BootstrappedHost,
    options: &BootstrapOptions,
    mock: &mock_openai::StreamingMockOpenAi,
    project: &workbench_protocol::ids::ProjectId,
    thread: &workbench_protocol::ids::ThreadId,
    run: runtime::RunId,
    provider_config: &str,
    guide: &Arc<setup_guide_seam::CountingGuide>,
) {
    use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, WaitingCause};
    use workbench_protocol::{
        commands::{CommandReply, CommandResult, ContinueChat, SendChat},
        conversation::{ConversationCommand as C, ConversationResult, StartSetup},
        errors::{ErrorCode, RetryAdvice},
        ids::{SubmissionId, ThreadId},
        namespaces::{
            ExecutionCommand, WorkspaceCommand,
            workspace::{RegisterProject, WorkspaceRejection, WorkspaceResult},
        },
    };
    fn send(core: &BootstrappedHost, command: Command) -> CommandReply {
        core.host
            .lock()
            .unwrap()
            .handle_command(command, crate::provenance::local_desktop())
            .unwrap()
    }
    /// Waits for the run's turn to finish and returns, per provider request of
    /// that turn, the input tokens and the cache-read tokens the provider reported.
    async fn turn(
        core: &BootstrappedHost,
        reader: &mut event_bus::EventReceiver,
        run: runtime::RunId,
    ) -> Vec<(u64, u64)> {
        let id = run.to_string();
        let mut usage = Vec::new();
        loop {
            tokio::select! {
                done = core.runtime.wait(run) => panic!("setup run terminated: {done:?}"),
                event = reader.recv() => match event.unwrap().kind {
                    EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
                        run_id: Some(run_id), input_tokens, cache_read_tokens, ..
                    }) if run_id == id => usage.push((input_tokens, cache_read_tokens)),
                    EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                        run_id, waiting: Some(WaitingCause::TurnCompleted), ..
                    }) if run_id == id => break,
                    _ => {}
                }
            }
        }
        usage
    }
    /// The requests of the first setup conversation, in the order they were sent.
    fn first_setup_requests(mock: &mock_openai::StreamingMockOpenAi) -> Vec<Value> {
        mock.recorded_requests()
            .into_iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .map(|r| r.body)
            .filter(|body| {
                body["messages"].as_array().unwrap().iter().any(|m| {
                    m["role"] == "user"
                        && m["content"].to_string().contains("remote guide document 1")
                })
            })
            .collect()
    }
    let root = core.runtime.setup_workspace().unwrap().to_path_buf();
    let start = |core: &BootstrappedHost, id: &str| {
        Command::Conversation(C::StartSetup(StartSetup {
            summary_ref: None,
            thread: ThreadId::new(id).unwrap(),
            submission_id: SubmissionId::new(id).unwrap(),
            expected_revision: snapshot(core).revision,
            provider: "local".into(),
            model: MODEL.into(),
        }))
    };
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
            thread_review: None,
        }))
    };
    send(&core, follow_up("with-attachment", vec![upload_id.clone()]));
    let mut setup_usage = turn(&core, &mut events, run).await;
    assert_eq!(setup_usage.len(), 1);
    assert!(root.read_dir().unwrap().next().is_none());
    let stop = Command::Execution(ExecutionCommand::StopChat(
        workbench_protocol::commands::StopChat::root_only(
            thread.clone(),
            workbench_protocol::ids::RunId::new(run.to_string()).unwrap(),
        ),
    ));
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
    assert!(turn(&core, &mut events, run).await.is_empty());
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "continued",
        MODEL,
        ["Continued with restricted setup authority."],
    )]);
    send(&core, follow_up("after-continue", vec![]));
    setup_usage.extend(turn(&core, &mut events, run).await);
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "continued-again",
        MODEL,
        ["Continued once more."],
    )]);
    send(&core, follow_up("after-continue-again", vec![]));
    setup_usage.extend(turn(&core, &mut events, run).await);
    assert!(root.read_dir().unwrap().next().is_none());
    send(&core, stop);
    assert_eq!(
        core.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Stopped
    );
    core.shutdown().await.unwrap();
    drop(core);

    // Moving the config and its existing history changes ConfigIdentity. No
    // command in the relocated core should move the old reservation.
    let moved = BootstrapOptions {
        config_dir: options.config_dir.with_file_name("moved-config"),
        ..options.clone()
    };
    std::fs::rename(&options.config_dir, &moved.config_dir).unwrap();
    let mut relocated = boot_guided(&moved, guide).await;
    let moved_root = relocated.runtime.setup_workspace().unwrap();
    assert_ne!(moved_root, root);
    let request_count = mock.recorded_requests().len();
    let reject = |command| {
        relocated
            .host
            .lock()
            .unwrap()
            .handle_command(command, crate::provenance::local_desktop())
            .unwrap_err()
    };
    let refusal = reject(start(&relocated, "moved-setup"));
    assert_eq!(refusal.code, ErrorCode::Conflict);
    assert_eq!(refusal.retry, RetryAdvice::UserActionRequired);
    for instruction in ["XDG_RUNTIME_DIR", "--config-dir", "Do not copy"] {
        assert!(refusal.message.contains(instruction), "{refusal:?}");
    }
    for path in [&root, moved_root, &options.config_dir, &moved.config_dir] {
        assert!(!refusal.message.contains(path.to_str().unwrap()));
    }
    assert!(!moved_root.try_exists().unwrap());
    reject(resume.clone());
    reject(follow_up("moved-follow-up", vec![]));
    let alias = moved.config_dir.with_file_name("old-setup-alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    for path in [&root, &alias] {
        let reply = send(
            &relocated,
            Command::Workspace(WorkspaceCommand::RegisterProject(RegisterProject {
                path: path.to_str().unwrap().into(),
                name: "Ordinary project".into(),
            })),
        );
        assert!(
            matches!(
                reply.result.as_deref(),
                Some(CommandResult::Workspace(WorkspaceResult::Rejected(
                    WorkspaceRejection::Invalid { .. }
                )))
            ),
            "{reply:?}"
        );
    }
    let sidebar = workspace_state::SidebarStore::new(moved.config_dir.join("sidebar.json"));
    let document = sidebar.read_unlocked().unwrap();
    assert_eq!(
        document
            .sidebar
            .projects
            .iter()
            .find(|record| record.id == workspace_state::ProjectId::new(project.as_str()))
            .unwrap()
            .repo_root,
        root
    );
    assert_eq!(mock.recorded_requests().len(), request_count);
    relocated.shutdown().await.unwrap();
    drop(relocated);
    std::fs::rename(&moved.config_dir, &options.config_dir).unwrap();

    // Restoring the original environment makes setup available again. Only
    // the fixture removes this empty leaf to exercise the existing recreate path.
    std::fs::remove_dir(&root).unwrap();
    let mut cold = boot_guided(options, guide).await;
    assert_eq!(cold.runtime.setup_workspace(), Some(root.as_path()));
    let mut events = cold.runtime.event_bus().subscribe();
    send(&cold, resume.clone());
    assert!(turn(&cold, &mut events, run).await.is_empty());
    assert!(root.read_dir().unwrap().next().is_none());
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "cold",
        MODEL,
        ["Restored after core startup."],
    )]);
    send(&cold, follow_up("after-cold-boot", vec![]));
    setup_usage.extend(turn(&cold, &mut events, run).await);
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "cold-again",
        MODEL,
        ["Still the same conversation."],
    )]);
    send(&cold, follow_up("after-cold-boot-again", vec![]));
    setup_usage.extend(turn(&cold, &mut events, run).await);
    // Both ways back (Stop then Continue, and a cold start) rebuild the run from
    // its saved context. Right after each resumption and on the turn after it,
    // what was already sent is a byte-for-byte prefix of the next request and
    // everything outside the messages is unchanged. The provider's own cache
    // accounting is derived from the input it received: each request reads
    // exactly what the previous one sent.
    let sent = first_setup_requests(mock);
    assert_eq!(
        sent.len(),
        8,
        "3 first-flow, attachment, 2 after Continue, 2 after cold start"
    );
    for (index, pair) in sent.windows(2).enumerate() {
        mock_openai::cache_contract::assert_append_only(
            mock_openai::cache_contract::CacheProtocol::OpenAi,
            &pair[0],
            &pair[1],
        )
        .unwrap_or_else(|error| panic!("request {} to {}: {error:?}", index, index + 1));
        let (before, after) = (
            pair[0]["messages"].as_array().unwrap(),
            pair[1]["messages"].as_array().unwrap(),
        );
        assert!(
            after.starts_with(before),
            "request {index} is not a prefix of the next"
        );
        let without_messages = |request: &Value| {
            let mut request = request.clone();
            request.as_object_mut().unwrap().remove("messages");
            request
        };
        assert_eq!(without_messages(&pair[0]), without_messages(&pair[1]));
    }
    assert_eq!(setup_usage.len(), 5);
    for (index, pair) in setup_usage.windows(2).enumerate() {
        assert!(pair[0].0 > 0);
        assert_eq!(pair[1].1, pair[0].0, "cache read of request {}", index + 1);
    }
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "second",
        MODEL,
        ["Started a second setup conversation."],
    )]);
    assert_eq!(
        guide.calls(),
        1,
        "restore, Stop/Continue and restart never ask again"
    );
    let reply = send(&cold, start(&cold, "second-setup-thread"));
    let second = reply.run_id.unwrap().as_str().parse().unwrap();
    assert_ne!(second, run);
    turn(&cold, &mut events, second).await;
    assert_eq!(guide.calls(), 2, "another new setup conversation asks once");
    let setups = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| {
            r.path == "/v1/chat/completions"
                && r.body["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("You are the evorch setup assistant"))
        })
        .collect::<Vec<_>>();
    assert_eq!(setups.len(), 9);
    for req in setups {
        assert_eq!(
            req.body
                .to_string()
                .matches("Model-routing reference")
                .count(),
            1
        );
        assert_eq!(req.body["model"], MODEL);
        assert_eq!(req.body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            req.body["tools"][0]["function"]["name"],
            "setup_propose_routing"
        );
    }
    assert!(root.read_dir().unwrap().next().is_none());
    cold.shutdown().await.unwrap();
    drop(cold);

    // A checkpoint alone cannot reissue authority on the next boot.
    let sidebar = workspace_state::SidebarStore::new(options.config_dir.join("sidebar.json"));
    let lock = sidebar.lock().unwrap();
    let mut doc = sidebar.read(&lock).unwrap();
    let saved = doc
        .sidebar
        .threads
        .iter_mut()
        .find(|row| row.id == workspace_state::ThreadId::new(thread.as_str()))
        .unwrap();
    assert!(saved.setup.take().is_some());
    sidebar.write(&lock, &doc).unwrap();
    drop(lock);
    let count = mock.recorded_requests().len();
    let mut no_authority = boot_guided(options, guide).await;
    let refused = no_authority
        .host
        .lock()
        .unwrap()
        .handle_command(resume, crate::provenance::local_desktop())
        .unwrap_err();
    assert!(
        refused
            .message
            .contains("Start a new Settings assistant conversation")
    );
    assert!(!no_authority.runtime.list_agents().iter().any(|agent| {
        agent.run_id == run
            && matches!(
                agent.phase,
                AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
            )
    }));
    no_authority.shutdown().await.unwrap();
    assert_eq!(mock.recorded_requests().len(), count);

    // A fresh config has its own setup and DB; it reads no old thread.
    let fresh = BootstrapOptions {
        config_dir: options.config_dir.with_file_name("independent-config"),
        ..options.clone()
    };
    // The product's ConfigIdentity creates the config dir before opening the host.
    core_instance::ConfigIdentity::new(&fresh.config_dir).unwrap();
    let mut independent = boot_guided(&fresh, guide).await;
    std::fs::write(fresh.config_dir.join("config.toml"), provider_config).unwrap();
    independent.shutdown().await.unwrap();
    drop(independent);
    let mut independent = boot_guided(&fresh, guide).await;
    assert!(
        independent
            .runtime
            .with_storage_reader(|db| db.thread(thread.as_str()))
            .unwrap()
            .unwrap()
            .is_none()
    );
    let independent_root = independent.runtime.setup_workspace().unwrap().to_owned();
    assert_ne!(independent_root, root);
    mock.enqueue([mock_openai::ScriptedResponse::text_stream(
        "independent",
        MODEL,
        ["Started setup without importing history."],
    )]);
    let mut events = independent.runtime.event_bus().subscribe();
    let reply = send(&independent, start(&independent, "independent-setup"));
    turn(
        &independent,
        &mut events,
        reply.run_id.unwrap().as_str().parse().unwrap(),
    )
    .await;
    assert_eq!(guide.calls(), 3, "another new setup conversation asks once");
    core_instance::prepare_support_workspace(&independent_root).unwrap();
    independent.shutdown().await.unwrap();
}

/// Runs an ignored fixture of this module in a child process that holds the fixture credential.
fn run_setup_designation_fixture(fixture: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("bootstrap::initial_routing_tests::{fixture}"),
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
        "{fixture}\n{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "agent runs build a bubblewrap sandbox, which needs Linux"
)]
fn start_setup_on_designated_thread_refused_before_registration() {
    run_setup_designation_fixture("designated_setup_refused_fixture");
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "agent runs build a bubblewrap sandbox, which needs Linux"
)]
fn start_setup_duplicate_after_designation_keeps_its_reply() {
    run_setup_designation_fixture("designated_setup_duplicate_fixture");
}

const RESERVED_SETUP: &str = "reserved-setup";
const RESERVED_SETUP_SECTION: &str = r#"
[github.bindings.main]
intake_thread = "reserved-setup"
project_root = "/reserved"
repos = ["owner/name"]
"#;

struct SetupDesignation {
    options: BootstrapOptions,
    mock: mock_openai::StreamingMockOpenAi,
    guide: Arc<setup_guide_seam::CountingGuide>,
    _dir: test_socket_dir::SplitDir,
}

/// A configuration on which `StartSetup` is accepted, with `section` appended to it.
fn setup_designation(section: &str) -> SetupDesignation {
    let mock = mock_openai::StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![mock_openai::ScriptedResponse::text_stream(
            "reserved",
            MODEL,
            ["Ready."],
        )],
        vec![MODEL.into()],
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
    std::fs::write(
        options.config_dir.join("config.toml"),
        format!(
            r#"version = 3
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "{KEY}"
models = ["{MODEL}"]
default_model = "{MODEL}"
{section}"#,
            mock.base_url()
        ),
    )
    .unwrap();
    SetupDesignation {
        options,
        mock,
        guide: Arc::new(setup_guide_seam::CountingGuide::default()),
        _dir: dir,
    }
}

fn start_reserved_setup(
    core: &BootstrappedHost,
    revision: SettingsRevision,
) -> Result<workbench_protocol::commands::CommandReply, workbench_protocol::errors::WorkbenchError>
{
    use workbench_protocol::{
        conversation::{ConversationCommand, StartSetup},
        ids::{SubmissionId, ThreadId},
    };
    core.host.lock().unwrap().handle_command(
        Command::Conversation(ConversationCommand::StartSetup(StartSetup {
            summary_ref: None,
            thread: ThreadId::new(RESERVED_SETUP).unwrap(),
            submission_id: SubmissionId::new("reserved-start").unwrap(),
            expected_revision: revision,
            provider: "local".into(),
            model: MODEL.into(),
        })),
        crate::provenance::local_desktop(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated fixture credential by the parent test"]
async fn designated_setup_refused_fixture() {
    let fixture = setup_designation(RESERVED_SETUP_SECTION);
    let mut core = boot_guided(&fixture.options, &fixture.guide).await;
    let sidebar = fixture.options.config_dir.join("sidebar.json");
    let before = std::fs::read(&sidebar).ok();
    let workspace = core.runtime.setup_workspace().unwrap().to_owned();
    let prepared = workspace.exists();

    let refused = start_reserved_setup(&core, snapshot(&core).revision).unwrap_err();

    assert!(
        refused.message.contains("reserved for a GitHub intake"),
        "{refused:?}"
    );
    assert!(
        crate::setup::binding(&sidebar, RESERVED_SETUP)
            .unwrap()
            .is_none()
    );
    assert_eq!(std::fs::read(&sidebar).ok(), before);
    assert_eq!(workspace.exists(), prepared);
    assert!(core.runtime.list_agents().is_empty());
    assert!(
        core.runtime
            .with_storage_reader(|db| db.thread(RESERVED_SETUP))
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert!(fixture.mock.recorded_requests().is_empty());
    assert_eq!(fixture.guide.calls(), 0);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "invoked with an isolated fixture credential by the parent test"]
async fn designated_setup_duplicate_fixture() {
    use workbench_protocol::commands::CommandDisposition;

    let fixture = setup_designation("");
    let mut core = boot_guided(&fixture.options, &fixture.guide).await;
    let mut events = core.runtime.event_bus().subscribe();
    let revision = snapshot(&core).revision;
    let accepted = start_reserved_setup(&core, revision.clone()).unwrap();
    let run = accepted.run_id.clone().unwrap();
    let id = run.as_str().to_owned();
    loop {
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == id
        {
            assert!(!matches!(
                to,
                event_bus::AgentRunPhase::Done | event_bus::AgentRunPhase::Error
            ));
            if to == event_bus::AgentRunPhase::Waiting {
                break;
            }
        }
    }
    let path = fixture.options.config_dir.join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("{config}{RESERVED_SETUP_SECTION}")).unwrap();

    let duplicate = start_reserved_setup(&core, revision).unwrap();

    assert_eq!(duplicate.disposition, CommandDisposition::AlreadyApplied);
    assert_eq!(duplicate.run_id, Some(run));
    assert_eq!(duplicate.result, accepted.result);
    core.shutdown().await.unwrap();
}
