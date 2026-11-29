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
use storage::recovery::restart::RestartPhase;
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_protocol::{
    commands::*,
    events::*,
    handshake::BuildInfo,
    ids::*,
    namespaces::{ConversationCommand, ExecutionEvent, ProjectionEvent},
    views::RunPhase,
};
mod force;
mod mcp;
pub(super) mod natural_graph;
mod skipped_handoff;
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
fn fixture(root: &Path, mock: &StreamingMockOpenAi) {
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
type = "openai-compatible"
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
    // Hashing large debug sections repeatedly can exhaust the runner watchdog.
    // Never mutate the shared Cargo artifact; probe and exec this exact copy.
    assert!(
        OsCommand::new("strip")
            .arg("--strip-debug")
            .arg(destination)
            .status()
            .unwrap()
            .success()
    );
    destination.to_path_buf()
}
fn send(submission: &str, worker: bool) -> Command {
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
    }))
}

async fn unarchive(client: &WorkbenchClient) {
    use workbench_protocol::{
        namespaces::{
            WorkspaceCommand, WorkspaceQuery, WorkspaceReply,
            workspace::{FamilyIdentity, SetFamilyArchived, WorkspaceResult},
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
    assert!(family.archived);
    let reply = client
        .command(Command::Workspace(WorkspaceCommand::SetFamilyArchived(
            SetFamilyArchived {
                thread,
                archived: false,
                expected_family: FamilyIdentity {
                    key: family.key,
                    membership_epoch: family.membership_epoch,
                },
                expected_revision: family.archive_revision,
            },
        )))
        .await
        .unwrap();
    assert!(
        matches!(
            reply.result.as_deref(),
            Some(CommandResult::Workspace(WorkspaceResult::Applied(_)))
        ),
        "{reply:?}"
    );
}
async fn waiting(
    client: &WorkbenchClient,
    subscription: &mut workbench_client::Subscription,
    run: &str,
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
            if subscription
                .started()
                .initial_page
                .as_ref()
                .is_some_and(|page| {
                    page.items.iter().any(|item| {
                        matches!(item, SnapshotItem::Run(summary)
                        if summary.id.as_str() == run
                            && summary.phase == RunPhase::WaitingForUser)
                    })
                })
            {
                return;
            }
            continue;
        }
        if let UiEvent::Execution(ExecutionEvent::RunChanged { run: summary }) = event.event
            && summary.id.as_str() == run
        {
            match summary.phase {
                RunPhase::WaitingForUser => return,
                RunPhase::Failed | RunPhase::Cancelled | RunPhase::Done => {
                    panic!("successor run ended: {:?}", summary.phase)
                }
                _ => (),
            }
        }
    }
    panic!(
        "subscription ended before successor turn completed: {:?}",
        subscription.end()
    );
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
        // A Waiting -> Running -> Waiting turn can otherwise be coalesced to
        // no RunChanged event. Establish the Running baseline before answering.
        let mut sub = client
            .subscribe(Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .await
            .unwrap();
        let page = sub.started().initial_page.as_ref().unwrap();
        assert!(page.items.iter().any(|item| {
            matches!(item, SnapshotItem::Run(summary)
                if summary.id.as_str() == run && summary.phase == RunPhase::Running)
        }));
        self.gate.release();
        waiting(client, &mut sub, run).await;
        sub.unsubscribe().await.unwrap();
    }
}
pub(super) enum Scenario {
    SameCatalog,
    ChangedCatalog,
    DisconnectedMcp,
    ArchivedCatalog,
    ArchivedChild,
}

pub(super) async fn check(scenario: Scenario) {
    let changed_catalog = matches!(
        scenario,
        Scenario::ChangedCatalog | Scenario::DisconnectedMcp | Scenario::ArchivedCatalog
    );
    let disconnected_mcp = matches!(scenario, Scenario::DisconnectedMcp);
    let archived = matches!(
        scenario,
        Scenario::ArchivedCatalog | Scenario::ArchivedChild
    );
    let archived_child = matches!(scenario, Scenario::ArchivedChild);
    let root = tempfile::tempdir().unwrap();
    let sockets = test_socket_dir::SocketDir::new();
    let model = if archived_child {
        "conversation-model"
    } else {
        "mock-model"
    };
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
    let successor = [
        ScriptedResponse::text_stream("boundary", model, ["first successor turn"])
            .with_gate(first_reply.gate.clone()),
        ScriptedResponse::text_stream("reuse", model, ["reused new prefix"])
            .with_gate(next_reply.gate.clone()),
    ];
    struct ReleaseGates<'a>([&'a mock_openai::ResponseGate; 4]);
    impl Drop for ReleaseGates<'_> {
        fn drop(&mut self) {
            for gate in self.0 {
                gate.release();
            }
        }
    }
    let scripts = if archived_child {
        vec![
            read.with_gate(parent_gate.clone()),
            ScriptedResponse::text_stream("child", "mock-model", ["child"])
                .with_gate(child_gate.clone()),
        ]
    } else {
        let [first, next] = successor.clone();
        vec![
            read,
            ScriptedResponse::text_stream("before", "mock-model", ["parked"]),
            first,
            next,
        ]
    };
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        scripts,
        vec!["mock-model".into(), "conversation-model".into()],
    );
    let _gates = ReleaseGates([
        &parent_gate,
        &child_gate,
        &first_reply.gate,
        &next_reply.gate,
    ]);
    fixture(root.path(), &mock);
    let product = stripped_copy(
        Path::new(&std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap()),
        &root.path().join("product"),
    );
    test_support::guard_bundle::bind_copy(&product, "core").unwrap();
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
            .env("EVORCH_EXEC_CACHE_PRODUCT", &product)
            .env(
                "EVORCH_EXEC_CACHE_OLD_CATALOG",
                if changed_catalog { "1" } else { "0" },
            )
            .env("EVORCH_EXEC_CACHE_KEY", "offline-exec-cache-key")
            .env(
                "EVORCH_EXEC_CACHE_MCP",
                u8::from(disconnected_mcp).to_string(),
            )
            .env("EVORCH_EXEC_CACHE_ARCHIVED", u8::from(archived).to_string())
            .env(
                "EVORCH_EXEC_CACHE_ARCHIVED_CHILD",
                u8::from(archived_child).to_string(),
            )
            .env("XDG_RUNTIME_DIR", sockets.path())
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
    let archived_child_id = if archived_child {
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
        mock.enqueue([wait].into_iter().chain(successor));
        parent_gate.release();
        Some(child["run"].as_str().unwrap().to_owned())
    } else {
        None
    };
    let before = checkpoint(&mut output, Some("CACHE-BEFORE "));
    let predecessor = core_instance::handoff::elf_identity(&predecessor_path).unwrap();
    let successor = core_instance::handoff::elf_identity(&product).unwrap();
    assert_ne!(predecessor, successor, "never forge a same-build identity");
    assert_eq!(before["pid"], process.0.id());
    assert_eq!(
        mock.recorded_requests()
            .iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .count(),
        if archived_child { 3 } else { 2 }
    );
    if disconnected_mcp {
        let sent = mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == "/v1/chat/completions")
            .map(|r| r.body)
            .collect::<Vec<_>>();
        mcp::assert_frozen_wire(&sent);
    }
    if archived_child {
        assert!(process.0.wait().unwrap().success());
        process = Process(
            OsCommand::new(&predecessor_path)
                .args(["--ignored", "--exact", "cache_predecessor", "--nocapture"])
                .current_dir(root.path())
                .env("EVORCH_MASKED_TEST_CHILD", "1")
                .env("EVORCH_EXEC_CACHE_ARCHIVED_CHILD_RESTORE", "1")
                .env(
                    "EVORCH_EXEC_CACHE_RESTORED_RUN",
                    before["run"].as_str().unwrap(),
                )
                .env("EVORCH_EXEC_CACHE_ROOT", root.path())
                .env("EVORCH_EXEC_CACHE_MCP", "0")
                .env("EVORCH_EXEC_CACHE_OLD_CATALOG", "0")
                .env("EVORCH_EXEC_CACHE_KEY", "offline-exec-cache-key")
                .env("XDG_RUNTIME_DIR", sockets.path())
                .env("XDG_STATE_HOME", sockets.path().join("state"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        output = BufReader::new(process.0.stdout.take().unwrap());
    } else {
        input.write_all(b"exec\n").unwrap();
        input.flush().unwrap();
    }
    let ready = checkpoint(&mut output, None);
    child_gate.release();
    if archived_child && let Some(run) = before["run"].as_str() {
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
    if !archived_child {
        assert_eq!(
            std::fs::canonicalize(format!("/proc/{}/exe", process.0.id())).unwrap(),
            std::fs::canonicalize(&product).unwrap(),
            "same PID actually exec'd the unmodified production product"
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
    if archived {
        assert_eq!(
            mock.recorded_requests()
                .iter()
                .filter(|r| r.path == "/v1/chat/completions")
                .count(),
            if archived_child { 3 } else { 2 },
            "archived root cannot make a provider request before Workspace unarchive"
        );
        unarchive(&client).await;
        if archived_child {
            first_reply.complete_turn(&client, run).await;
        } else {
            assert_eq!(
                mock.recorded_requests()
                    .iter()
                    .filter(|r| r.path == "/v1/chat/completions")
                    .count(),
                2,
                "idle archived root cannot use the new catalog before a new input"
            );
        }
    }
    for (submission, gate) in [("boundary", &first_reply), ("reuse", &next_reply)]
        .into_iter()
        .skip(usize::from(archived_child))
    {
        let reply = client
            .command(send(submission, archived_child))
            .await
            .unwrap();
        assert_eq!(
            reply.run_id.unwrap().as_str(),
            run,
            "resume the captured run, not a cold conversation"
        );
        gate.complete_turn(&client, run).await;
    }
    drop(client);
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(process.0.id() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    let fixture_usage = archived_child.then(|| checkpoint(&mut output, Some("CACHE-AFTER ")));
    assert!(process.0.wait().unwrap().success());
    assert!(
        !Path::new(&format!("/proc/{}", process.0.id())).exists(),
        "successor reaped"
    );
    let config = storage::StorageConfig {
        db_path: root.path().join("config/evorch-events.db"),
        ..Default::default()
    };
    let db = storage::Database::open(&config).unwrap();
    if !archived_child {
        let tx = db.restart_transaction("exec-cache").unwrap().unwrap();
        assert!(matches!(
            tx.phase,
            RestartPhase::Adopted | RestartPhase::Completed
        ));
        assert!(tx.ready_at_ms.is_some());
        assert_eq!(tx.metadata.old_build, predecessor);
        assert_eq!(tx.metadata.successor_build, successor);
        db.validate_restart_capture_digest("exec-cache").unwrap();
        let member = tx.expected.iter().find(|m| m.run_id == run).unwrap();
        let evidence = db
            .restart_tools_evidence("exec-cache", run, &member.incarnation)
            .unwrap();
        if archived {
            use storage::recovery::restart::RestartDisposition;
            assert!(
                evidence.is_none(),
                "no activation capability for archived root"
            );
            assert_eq!(
                tx.components[0].disposition,
                RestartDisposition::ArchivedWaiting
            );
            assert!(tx.components[0].claim_id.is_none());
            assert!(!db.has_pending_adopted_restart().unwrap());
        } else {
            let (evidence, consumed) = evidence.expect("production must record the comparison");
            assert_eq!(evidence.boundary, changed_catalog);
            assert_eq!(
                consumed, changed_catalog,
                "exactly one tools-only capability"
            );
            assert_eq!(evidence.old_build, predecessor);
            assert_eq!(evidence.new_build, successor);
            assert_eq!(evidence.old.stable_context, evidence.new.stable_context);
            assert_eq!(
                evidence.old_effective_fingerprint != evidence.new_effective_fingerprint,
                changed_catalog
            );
            assert_eq!(
                evidence.old_catalog_fingerprint != evidence.new_catalog_fingerprint,
                changed_catalog
            );
        }
    }
    let mut requests = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/chat/completions")
        .map(|r| r.body)
        .collect::<Vec<_>>();
    if archived_child {
        assert_eq!(
            requests.len(),
            5,
            "exactly one child request; no child re-execution"
        );
        let child = requests.remove(1);
        assert_eq!(child["model"], "mock-model");
        for request in &requests {
            assert_eq!(request["model"], "conversation-model");
            assert_eq!(request["temperature"], json!(0.17));
            assert_eq!(request["max_tokens"], 234);
        }
    }
    assert_eq!(requests.len(), 4);
    if disconnected_mcp {
        mcp::assert_frozen_wire(&requests);
    }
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
    if archived_child {
        let delivered = tool_results(first);
        assert_eq!(delivered.len(), 2);
        assert_eq!(&delivered[..1], tool_results(original));
        assert_eq!(delivered[1]["tool_call_id"], "original-wait");
        let delivery = delivered[1]["content"].as_str().unwrap();
        assert!(
            delivery.contains(archived_child_id.as_deref().unwrap()),
            "{delivery}"
        );
    } else {
        assert_eq!(tool_results(original), tool_results(first));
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
    assert_eq!(original["prompt_cache_key"], first["prompt_cache_key"]);
    assert_eq!(first["prompt_cache_key"], next["prompt_cache_key"]);
    assert_eq!(original["tools"] != first["tools"], changed_catalog);
    if changed_catalog {
        let names = |request: &Value| {
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let old_names = names(original);
        let new_names = names(first);
        assert!(!old_names.iter().any(|n| n == "inspect_artifact"));
        assert_eq!(
            new_names
                .iter()
                .filter(|n| *n == "inspect_artifact")
                .count(),
            1
        );
        assert_eq!(
            new_names
                .into_iter()
                .filter(|n| n != "inspect_artifact")
                .collect::<Vec<_>>(),
            old_names
        );
        assert_eq!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|tool| tool["function"]["name"] != "inspect_artifact")
                .cloned()
                .collect::<Vec<_>>(),
            *original["tools"].as_array().unwrap(),
            "all other schemas and their order remain exact"
        );
        assert!(assert_append_only(CacheProtocol::OpenAi, original, first).is_err());
    }
    // Independent wire check: permit tools alone at this one boundary. Entire
    // history, system instructions, model/settings and affinity must still match.
    let mut as_before = first.clone();
    as_before["tools"] = original["tools"].clone();
    assert_append_only(CacheProtocol::OpenAi, original, &as_before).unwrap();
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
    let successor_usage = if let Some(fixture_usage) = fixture_usage {
        serde_json::from_value(fixture_usage).unwrap()
    } else {
        conn
        .prepare(
            "SELECT input_tokens, cache_read_tokens FROM usage_requests WHERE run_id=?1 AND rowid>?2 ORDER BY at_ns, rowid",
        )
        .unwrap()
        .query_map(rusqlite::params![run, before["usage_watermark"].as_i64().unwrap()], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    assert_eq!(successor_usage.len(), 2);
    let mut usage: Vec<(u64, u64)> = serde_json::from_value(before["usage"].clone()).unwrap();
    usage.extend(successor_usage);
    assert_eq!(usage.len(), 4);
    assert!(usage[1].1 > 0);
    if !changed_catalog {
        assert_eq!(
            usage[2].1, usage[1].0,
            "unchanged tools preserve the complete sent prefix"
        );
    }
    assert_eq!(
        usage[2].1 < usage[1].0,
        changed_catalog,
        "input-derived cache sees only the documented boundary"
    );
    assert_eq!(
        usage[3].1, usage[2].0,
        "the following turn reuses the new prefix"
    );
}
