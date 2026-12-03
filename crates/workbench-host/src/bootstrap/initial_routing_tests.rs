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
