use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command as OsCommand, Stdio},
};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_protocol::{
    commands::*,
    events::*,
    handshake::BuildInfo,
    ids::*,
    namespaces::{ConversationCommand, ExecutionEvent, ProjectionEvent},
    views::RunPhase,
};
mod retained;
use retained::{continue_chat, fixture_database, provider_requests, stop_chat};
pub(super) mod worker;

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn checkpoint(output: &mut impl BufRead, marker: Option<&str>) -> Value {
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "process exited before {marker:?}"
        );
        if let Some(marker) = marker {
            if let Some((_, value)) = line.split_once(marker) {
                return serde_json::from_str(value).unwrap();
            }
        } else if let Ok(value) = serde_json::from_str::<Value>(&line)
            && value["status"] == "ready"
        {
            return value;
        }
    }
}
fn fixture(root: &Path, mock: &StreamingMockOpenAi, provider_type: &str) {
    let config = root.join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        root.join("read.txt"),
        "sent tool result must not be rewritten\n".repeat(128),
    )
    .unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            r#"
[providers.local]
type = "{provider_type}"
base_url = "{}"
api_key_env = "EVORCH_EXEC_CACHE_KEY"
models = ["mock-model", "conversation-model"]
default_model = "mock-model"
[[routing.routes.orchestrator]]
profile = "local"
[[routing.routes.worker]]
profile = "local"
[[routing.routes.conversation]]
profile = "local"
model = "conversation-model"
[agents.worker.categories.conversation]
models = [{{ route = "conversation" }}]
[agents.worker.categories.conversation.generation]
temperature = 0.17
max_tokens = 234
[agents.orchestrator.generation]
temperature = 0.25
max_tokens = 321
[compaction]
context_window_tokens = 1000000
# The retained-binding scenarios pin the archive's own attachment removal.
[storage.thread_retention]
archived_temp_file_delete_after_days = 0
"#,
            mock.base_url()
        ),
    )
    .unwrap();
    let cache = root.join("cache/evorch");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::copy(
        test_support::model_catalog_dir().join("models-dev.json"),
        cache.join("models-dev.json"),
    )
    .unwrap();
    // The shared resolver uses XDG for the startup/default project and
    // config/catalog for other registered projects; provision both local caches.
    let recovery_catalog = config.join("catalog");
    std::fs::create_dir(&recovery_catalog).unwrap();
    std::fs::copy(
        test_support::model_catalog_dir().join("models-dev.json"),
        recovery_catalog.join("models-dev.json"),
    )
    .unwrap();
    let mut sidebar = workspace_state::SidebarState::default();
    sidebar
        .add_project(workspace_state::ProjectId::new("p"), "cache fixture", root)
        .unwrap();
    sidebar.projects[0].trust = workspace_state::TrustState::Approved;
    std::fs::write(
        config.join("sidebar.json"),
        serde_json::to_vec(&sidebar).unwrap(),
    )
    .unwrap();
}
fn stripped_copy(source: &Path, destination: &Path) -> PathBuf {
    std::fs::copy(source, destination).unwrap();
    // Even without debuginfo, dev ELFs have large static symbol tables that
    // every build-identity hash would read. Strip those too and run the private
    // copy, not the shared Cargo artifact.
    assert!(
        OsCommand::new("strip")
            .args(["--strip-debug", "--strip-unneeded"])
            .arg(destination)
            .status()
            .unwrap()
            .success()
    );
    destination.to_path_buf()
}
fn send(submission: &str) -> Command {
    send_as(submission, false)
}

fn send_as(submission: &str, worker: bool) -> Command {
    Command::Conversation(ConversationCommand::SendChat(SendChat {
        project: ProjectId::new("p").unwrap(),
        thread: ThreadId::new("cache-thread").unwrap(),
        submission_id: SubmissionId::new(submission).unwrap(),
        composer_role: if worker {
            ComposerRole::Worker
        } else {
            ComposerRole::Orchestrator
        },
        text: format!("Continue {submission}"),
        skills: vec![],
        attachments: vec![],
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    }))
}

async fn archive_request(
    client: &WorkbenchClient,
    archived: bool,
    stale: bool,
) -> workbench_protocol::namespaces::workspace::WorkspaceResult {
    use workbench_protocol::{
        namespaces::{
            WorkspaceCommand, WorkspaceQuery, WorkspaceReply,
            workspace::{FamilyIdentity, SetFamilyArchived},
        },
        queries::{PageRequest, Query, QueryReply},
    };
    let QueryReply::Workspace(WorkspaceReply::Families(families)) = client
        .query(Query::Workspace(WorkspaceQuery::ListFamilies(
            PageRequest::default(),
        )))
        .await
        .unwrap()
    else {
        panic!("expected workspace families");
    };
    let thread = ThreadId::new("cache-thread").unwrap();
    let family = families
        .items
        .into_iter()
        .find(|f| f.key == thread)
        .unwrap();
    assert_ne!(family.archived, archived);
    let mut revision = family.archive_revision;
    if stale {
        revision.0 += 1;
    }
    let reply = client
        .command(Command::Workspace(WorkspaceCommand::SetFamilyArchived(
            SetFamilyArchived {
                thread,
                archived,
                expected_family: FamilyIdentity {
                    key: family.key,
                    membership_epoch: family.membership_epoch,
                },
                expected_revision: revision,
            },
        )))
        .await
        .unwrap();
    let Some(CommandResult::Workspace(result)) = reply.result.map(|result| *result) else {
        panic!("expected Workspace result");
    };
    result
}

async fn unarchive(client: &WorkbenchClient) {
    let result = archive_request(client, false, false).await;
    assert!(
        matches!(
            result,
            workbench_protocol::namespaces::workspace::WorkspaceResult::Applied(_)
        ),
        "{result:?}"
    );
}
fn snapshot_has_phase(
    subscription: &workbench_client::Subscription,
    run: &str,
    phase: RunPhase,
) -> bool {
    subscription
        .started()
        .initial_page
        .as_ref()
        .is_some_and(|page| {
            page.items.iter().any(|item| {
                matches!(item, SnapshotItem::Run(summary)
                    if summary.id.as_str() == run && summary.phase == phase)
            })
        })
}

async fn wait_for_phase(
    client: &WorkbenchClient,
    subscription: &mut workbench_client::Subscription,
    run: &str,
    phase: RunPhase,
) {
    let mut resyncs = 0;
    while let Some(event) = subscription.next().await {
        if let UiEvent::Projection(ProjectionEvent::ResyncRequired { reason }) = &event.event {
            resyncs += 1;
            assert!(resyncs <= 3, "too many successor resyncs: {reason:?}");
            // An explicit protocol invalidation requires a fresh snapshot, not
            // a timer, an unconditional polling loop, or a re-sent command.
            // A late Delivered receipt is projected at its acceptance time,
            // potentially before an already-published assistant message:
            // queries/history.rs detects that rewrite and invalidates the epoch.
            // This is not permission to replace the provider's sent history.
            *subscription = client
                .subscribe(Subscribe {
                    scope: SubscriptionScope::All,
                    after: None,
                })
                .await
                .unwrap();
            if snapshot_has_phase(subscription, run, phase) {
                return;
            }
            continue;
        }
        if let UiEvent::Execution(ExecutionEvent::RunChanged { run: summary }) = event.event
            && summary.id.as_str() == run
        {
            if summary.phase == phase {
                return;
            }
            assert!(
                !matches!(
                    summary.phase,
                    RunPhase::Failed | RunPhase::Cancelled | RunPhase::Done
                ),
                "successor run ended: {summary:?}"
            );
        }
    }
    panic!(
        "subscription ended before successor reached {phase:?}: {:?}",
        subscription.end()
    );
}

async fn waiting(
    client: &WorkbenchClient,
    subscription: &mut workbench_client::Subscription,
    run: &str,
) {
    wait_for_phase(client, subscription, run, RunPhase::WaitingForUser).await;
}

struct ReplyGate {
    gate: mock_openai::ResponseGate,
    arrived: std::sync::mpsc::Receiver<()>,
}

impl ReplyGate {
    fn new() -> Self {
        let (gate, arrived) = mock_openai::ResponseGate::new();
        Self { gate, arrived }
    }

    async fn complete_turn(&self, client: &WorkbenchClient, run: &str) {
        self.arrived.recv().expect("successor request");
        // Wait for the projection's Running baseline before answering. The
        // wire request can arrive before that transition is published.
        let mut sub = client
            .subscribe(Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .await
            .unwrap();
        if !snapshot_has_phase(&sub, run, RunPhase::Running) {
            wait_for_phase(client, &mut sub, run, RunPhase::Running).await;
        }
        self.gate.release();
        waiting(client, &mut sub, run).await;
        sub.unsubscribe().await.unwrap();
    }
}
/// Logical restores of a parent waiting on a child, archived before the restore.
pub(super) enum Scenario {
    ArchivedChild,
    RetainedWakeCompetition,
    ExplicitRetained { send: bool, missing_binding: bool },
    Retired { unarchive: bool, send: bool },
}

pub(super) async fn check(scenario: Scenario) {
    let explicit = matches!(scenario, Scenario::ExplicitRetained { .. });
    let retired = matches!(scenario, Scenario::Retired { .. });
    let competing = matches!(scenario, Scenario::RetainedWakeCompetition);
    let root = tempfile::tempdir().unwrap();
    let sockets = test_socket_dir::SocketDir::new();
    let model = "conversation-model";
    let read = ScriptedResponse::tool_call(
        "read-request",
        model,
        0,
        "original-read",
        "read",
        [json!({"path":root.path().join("read.txt")}).to_string()],
    );
    let (parent_gate, parent_arrived) = mock_openai::ResponseGate::new();
    let (child_gate, child_arrived) = mock_openai::ResponseGate::new();
    let (first_reply, next_reply) = (ReplyGate::new(), ReplyGate::new());
    let side_reply = ReplyGate::new();
    let successor = [
        ScriptedResponse::text_stream("boundary", model, ["first successor turn"])
            .with_gate(first_reply.gate.clone()),
        ScriptedResponse::text_stream("reuse", model, ["reused new prefix"])
            .with_gate(next_reply.gate.clone()),
    ];
    struct ReleaseGates<'a>([&'a mock_openai::ResponseGate; 5]);
    impl Drop for ReleaseGates<'_> {
        fn drop(&mut self) {
            for gate in self.0 {
                gate.release();
            }
        }
    }
    let scripts = vec![
        read.with_gate(parent_gate.clone()),
        ScriptedResponse::text_stream("child", "mock-model", ["child"])
            .with_gate(child_gate.clone()),
    ];
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        scripts,
        vec!["mock-model".into(), "conversation-model".into()],
    );
    let _gates = ReleaseGates([
        &parent_gate,
        &child_gate,
        &first_reply.gate,
        &next_reply.gate,
        &side_reply.gate,
    ]);
    fixture(root.path(), &mock, "openai-compatible");
    let predecessor_path = stripped_copy(
        &std::env::current_exe().unwrap(),
        &root.path().join("predecessor"),
    );
    let mut process = Process(
        OsCommand::new(&predecessor_path)
            .args(["--ignored", "--exact", "cache_predecessor", "--nocapture"])
            .current_dir(root.path())
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .env("EVORCH_EXEC_CACHE_ROOT", root.path())
            .env("EVORCH_EXEC_CACHE_KEY", "offline-exec-cache-key")
            .env("XDG_RUNTIME_DIR", sockets.path())
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                test_support::absent_user_bus(sockets.path()),
            )
            .env("XDG_STATE_HOME", sockets.path().join("state"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut input = process.0.stdin.take().unwrap();
    let mut output = BufReader::new(process.0.stdout.take().unwrap());
    parent_arrived.recv().unwrap();
    input.write_all(b"child\n").unwrap();
    input.flush().unwrap();
    let child = checkpoint(&mut output, Some("CACHE-CHILD "));
    child_arrived.recv().unwrap();
    let wait = ScriptedResponse::tool_call(
        "wait-request",
        model,
        0,
        "original-wait",
        "wait",
        [json!({"run_ids": [child["run"]], "mode":"all"}).to_string()],
    );
    mock.enqueue([wait]);
    if competing {
        mock.enqueue([ScriptedResponse::text_stream(
            "side-first",
            "mock-model",
            ["ordinary history"],
        )
        .with_gate(side_reply.gate.clone())]);
    }
    mock.enqueue(successor);
    parent_gate.release();
    let child = child["run"].as_str().unwrap().to_owned();
    let before = checkpoint(&mut output, Some("CACHE-BEFORE "));
    assert_eq!(before["pid"], process.0.id());
    assert_eq!(provider_requests(&mock).len(), 3);
    assert!(process.0.wait().unwrap().success());
    let fixture_stdin = if competing {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    process = Process(
        OsCommand::new(&predecessor_path)
            .args(["--ignored", "--exact", "cache_predecessor", "--nocapture"])
            .current_dir(root.path())
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .env("EVORCH_EXEC_CACHE_ARCHIVED_CHILD_RESTORE", "1")
            .env(
                "EVORCH_EXEC_CACHE_RETAINED_COMPETITION",
                u8::from(competing).to_string(),
            )
            .env(
                "EVORCH_EXEC_CACHE_RESTORED_RUN",
                before["run"].as_str().unwrap(),
            )
            .env("EVORCH_EXEC_CACHE_ROOT", root.path())
            .env("EVORCH_EXEC_CACHE_KEY", "offline-exec-cache-key")
            .env("XDG_RUNTIME_DIR", sockets.path())
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                test_support::absent_user_bus(sockets.path()),
            )
            .env("XDG_STATE_HOME", sockets.path().join("state"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .stdin(fixture_stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    output = BufReader::new(process.0.stdout.take().unwrap());
    let ready = checkpoint(&mut output, None);
    child_gate.release();
    if let Some(run) = before["run"].as_str() {
        let cfg = storage::StorageConfig {
            db_path: root.path().join("config/evorch-events.db"),
            ..Default::default()
        };
        let db = storage::Database::open(&cfg).unwrap();
        let headers = db.restart_headers().unwrap();
        let current = db
            .restart_transaction(&headers.last().unwrap().restart_id)
            .unwrap()
            .unwrap();
        assert!(current.expected.iter().any(|member| member.run_id == run));
        assert_eq!(
            current.components[0].disposition,
            storage::recovery::restart::RestartDisposition::ArchivedWaiting,
            "{current:?}"
        );
    }
    let client = WorkbenchClient::connect(
        UnixTransport::connect(Path::new(ready["socket"].as_str().unwrap()))
            .await
            .unwrap(),
        ClientConfig::new(
            ClientId::new("cache-proof").unwrap(),
            BuildInfo {
                name: "cache-proof".into(),
                version: "1".into(),
                revision: None,
            },
        ),
    )
    .await
    .unwrap();
    let run = before["run"].as_str().unwrap();
    assert_eq!(
        provider_requests(&mock).len(),
        3,
        "archived root cannot make a provider request before Workspace unarchive"
    );
    if competing {
        let mut input = process.0.stdin.take().unwrap();
        retained::competing_commands(
            &client,
            Path::new(ready["socket"].as_str().unwrap()),
            &mut output,
            &mut input,
            &side_reply,
            run,
        )
        .await;
    } else if explicit {
        // This fixture rejects only the new incarnation's CAS, after the
        // Workspace save and binding publication. No real DB readers are pinned.
        let conn = fixture_database(root.path());
        conn.execute_batch("CREATE TRIGGER reject_wake BEFORE UPDATE OF incarnation ON resume_intents
            WHEN NEW.incarnation != OLD.incarnation BEGIN SELECT RAISE(ABORT, 'fixture refuses wake before commit'); END;").unwrap();
        unarchive(&client).await;
        assert_eq!(provider_requests(&mock).len(), 3);
        if matches!(
            scenario,
            Scenario::ExplicitRetained {
                missing_binding: true,
                ..
            }
        ) {
            let attachments = ready["attachments"].as_str().unwrap();
            retained::retained_binding_follows_saved_archive_not_cleanup_reply(
                &client,
                Path::new(attachments),
                matches!(scenario, Scenario::ExplicitRetained { send: true, .. }),
            )
            .await;
            retained::save_unarchived_without_publication(root.path());
        }
        conn.execute_batch("DROP TRIGGER reject_wake").unwrap();
        if matches!(
            scenario,
            Scenario::ExplicitRetained {
                send: true,
                missing_binding: true,
            }
        ) {
            retained::reject_invalid_fork_seed(&client, &mock, &conn, run).await;
        }
    } else if let Scenario::Retired {
        unarchive: restore, ..
    } = scenario
    {
        stop_chat(&client, run).await;
        assert_eq!(provider_requests(&mock).len(), 3);
        if restore {
            unarchive(&client).await;
            assert_eq!(provider_requests(&mock).len(), 3);
        }
    } else {
        unarchive(&client).await;
    }
    if let Scenario::ExplicitRetained {
        send: send_first, ..
    }
    | Scenario::Retired {
        send: send_first, ..
    } = scenario
    {
        let command = if send_first {
            send_as("explicit-boundary", true)
        } else {
            continue_chat()
        };
        let reply = client.command(command.clone()).await.unwrap();
        assert_eq!(reply.run_id.unwrap().as_str(), run);
        first_reply.complete_turn(&client, run).await;
        if send_first {
            let duplicate = client.command(command).await.unwrap();
            assert_eq!(duplicate.disposition, CommandDisposition::AlreadyApplied);
        } else {
            client.command(command).await.unwrap_err();
        }
        assert_eq!(provider_requests(&mock).len(), 4);
    } else {
        first_reply.complete_turn(&client, run).await;
    }
    let reply = client.command(send_as("reuse", true)).await.unwrap();
    assert_eq!(
        reply.run_id.unwrap().as_str(),
        run,
        "resume the captured run, not a cold conversation"
    );
    next_reply.complete_turn(&client, run).await;
    drop(client);
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(process.0.id() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    let fixture_usage = checkpoint(&mut output, Some("CACHE-AFTER "));
    assert!(process.0.wait().unwrap().success());
    assert!(
        !Path::new(&format!("/proc/{}", process.0.id())).exists(),
        "successor reaped"
    );
    let config = storage::StorageConfig {
        db_path: root.path().join("config/evorch-events.db"),
        ..Default::default()
    };
    let mut requests = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.body)
        .collect::<Vec<_>>();
    if competing {
        let (other, original): (Vec<_>, Vec<_>) = requests.into_iter().partition(|request| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user" && message["content"] == "Continue unrelated-history"
                })
        });
        assert_eq!(other.len(), 1);
        requests = original;
    }
    assert_eq!(
        requests.len(),
        5,
        "exactly one child request; no child re-execution"
    );
    let child_request = requests.remove(1);
    assert_eq!(child_request["model"], "mock-model");
    for request in &requests {
        assert_eq!(request["model"], "conversation-model");
        assert_eq!(request["temperature"], json!(0.17));
        assert_eq!(request["max_tokens"], 234);
    }
    assert_eq!(requests.len(), 4);
    assert_eq!(mock.remaining_scripts(), 0);
    let original = &requests[1];
    let first = &requests[2];
    let next = &requests[3];
    assert_append_only(CacheProtocol::OpenAi, &requests[0], original).unwrap();
    let tool_results = |request: &Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        tool_results(original).len(),
        1,
        "a real sent ToolResult is present"
    );
    let delivered = tool_results(first);
    assert_eq!(delivered.len(), 2);
    assert_eq!(&delivered[..1], tool_results(original));
    assert_eq!(delivered[1]["tool_call_id"], "original-wait");
    let delivery = delivered[1]["content"].as_str().unwrap();
    let child = child.as_str();
    if retired {
        assert!(
            delivery.contains("Wait aborted by explicit human Continue"),
            "{delivery}"
        );
        assert!(
            !delivery.contains(child),
            "abort must not observe the completion: {delivery}"
        );
        let notice = |request: &Value| {
            let sender = format!(" from={child} ");
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| {
                    message["role"] != "tool" && message["content"].to_string().contains(&sender)
                })
                .count()
        };
        assert_eq!(
            notice(first),
            notice(original) + 1,
            "the first explicit request includes the previously held notice"
        );
        assert_eq!(
            notice(next),
            notice(first),
            "the next request preserves the notice without adding another"
        );
        let history = first["messages"].as_array().unwrap();
        let abort = history
            .iter()
            .position(|message| message["tool_call_id"] == "original-wait")
            .unwrap();
        let notice = history
            .iter()
            .position(|message| {
                message["role"] == "user"
                    && message["content"]
                        .to_string()
                        .contains(&format!(" from={child} "))
            })
            .unwrap();
        assert!(
            abort < notice,
            "the completion is appended after the aborted wait's ToolResult"
        );
    } else {
        assert!(delivery.contains(child), "{delivery}");
    }
    let has_send = matches!(
        scenario,
        Scenario::ExplicitRetained { send: true, .. } | Scenario::Retired { send: true, .. }
    );
    for request in [first, next] {
        assert_eq!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .to_string()
                            .contains("Continue explicit-boundary")
                })
                .count(),
            usize::from(has_send),
            "human input must be in the first request, once"
        );
    }
    assert_eq!(tool_results(first), tool_results(next));
    assert!(
        tool_results(original)[0]["content"]
            .as_str()
            .unwrap()
            .contains("sent tool result must not be rewritten")
    );
    // ChatCompletions deliberately omits wire affinity. Verify it in the DB
    // and pre-adapter ProviderInput instead; Responses wire affinity is covered
    // by codex_compaction_keeps_the_run_identity_include_and_cache_affinity and
    // codex_catalog_refresh_keeps_the_established_wire_prefix_and_cache_affinity.
    assert!(
        requests
            .iter()
            .all(|request| request.get("prompt_cache_key").is_none())
    );
    if original["tools"] != first["tools"] {
        let changed = |a: &Value, b: &Value| -> Vec<Value> {
            a["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| !b["tools"].as_array().unwrap().contains(tool))
                .map(|tool| tool["function"]["name"].clone())
                .collect()
        };
        panic!(
            "unexpected tool change: removed {:?}; added {:?}",
            changed(original, first),
            changed(first, original)
        );
    }
    // Independent wire check: entire history, system instructions, tools,
    // model/settings and affinity must match across the restore.
    assert_append_only(CacheProtocol::OpenAi, original, first).unwrap();
    assert_append_only(CacheProtocol::OpenAi, first, next).unwrap();
    let conn = rusqlite::Connection::open(&config.db_path).unwrap();
    // stable_context is a digest; inspect affinity_key in resume_intents instead.
    let current_affinity: String = conn
        .query_row(
            "SELECT json_extract(payload,'$.provider_input.affinity_key') FROM resume_intents WHERE run_id=?1",
            [run],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(current_affinity, run);
    let successor_usage: Vec<(u64, u64)> = serde_json::from_value(fixture_usage).unwrap();
    assert_eq!(successor_usage.len(), 2);
    let mut usage: Vec<(u64, u64)> = serde_json::from_value(before["usage"].clone()).unwrap();
    usage.extend(successor_usage);
    assert_eq!(usage.len(), 4);
    assert!(usage[1].1 > 0);
    assert_eq!(
        usage[2].1, usage[1].0,
        "unchanged tools preserve the complete sent prefix"
    );
    assert_eq!(
        usage[3].1, usage[2].0,
        "the following turn reuses the new prefix"
    );
}
