use super::*;
use evorch_core::restart::{
    PreparationFailure, PreparationPolicy, PreparationStage, RestartCoordinator, RestartId,
};
use runtime::checkpoint::CheckpointBoundary;
use runtime::quiesce::{RecoveryRecipe, ResumeIntent, ResumePolicy, RunRecoveryRecord};
use std::collections::BTreeMap;

const ENV: &str = "EVORCH_TEST_CACHE_NATURAL_GRAPH";
const FOLLOW_UP: &str = "EVORCH_TEST_CACHE_NATURAL_GRAPH_FOLLOW_UP";
const REASONING_ID: &str = "rs-follows-exec";
const REASONING_CIPHERTEXT: &str = "opaque+/=follow-up-fixture";
const DELEGATE: &str = "original-delegate";
const PENDING: [(&str, &str); 3] = [
    (
        "f0000000-0000-4000-8000-000000000001",
        "pending follow-up: withdrawn",
    ),
    (
        "f0000000-0000-4000-8000-000000000002",
        "pending follow-up: first",
    ),
    (
        "f0000000-0000-4000-8000-000000000003",
        "pending follow-up: second",
    ),
];

pub(super) fn selected() -> bool {
    std::env::var_os(ENV).is_some_and(|v| v == "1")
}

fn follow_ups_selected() -> bool {
    std::env::var_os(FOLLOW_UP).is_some_and(|v| v == "1")
}

pub(super) fn configure(command: &mut OsCommand) -> &mut OsCommand {
    command.env(ENV, "1")
}

pub(super) fn scripts(root: &Path) -> (Vec<ScriptedResponse>, force::Release) {
    let (shell, _, release) = force::scripts(root);
    let parent_answer = ScriptedResponse::tool_call(
        "verify-graph",
        "mock-model",
        0,
        "verify-graph",
        "list_agents",
        ["{}"],
    )
    .with_gate(release.0.clone());
    let delegate = ScriptedResponse::tool_call("delegate-child", "mock-model", 0, DELEGATE, "delegate", [json!({"target":{"role":"worker"}, "prompt":"Run the shell fixture once and report its result"}).to_string()]);
    (
        vec![
            delegate,
            shell,
            ScriptedResponse::text_stream(
                "child-finish",
                "mock-model",
                ["child finished normally"],
            ),
            parent_answer,
            ScriptedResponse::text_stream(
                "child-delivered",
                "mock-model",
                ["child outcome received"],
            ),
        ],
        release,
    )
}

pub(super) fn predecessor_runtime() -> tokio::runtime::Builder {
    if selected() || skipped_handoff::selected() {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    }
}

pub(super) async fn prepare(
    root: &Path,
    host: &workbench_host::bootstrap::BootstrappedHost,
    core: &RestartCoordinator,
    mut provider_events: event_bus::EventReceiver,
) -> (runtime::RunId, Vec<(u64, u64)>, RestartId) {
    let follow_ups = follow_ups_selected();
    let role = if follow_ups {
        runtime::Role::Worker
    } else {
        runtime::Role::Orchestrator
    };
    let run = host
        .runtime
        .delegate_chat(
            "cache-thread",
            role,
            "Preserve this exact prefix and the tool result".into(),
            runtime::RunConfig {
                project_root: Some(root.to_path_buf()),
                memory: workbench_host::lane::memory_boundary(
                    &host.runtime,
                    Some(&host.composition.storage),
                    Some(root),
                ),
                interactive: true,
                conversation: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    host.composition
        .storage_writer
        .upsert_thread_runtime(&storage::threads::ThreadUpsert {
            thread_id: "cache-thread".into(),
            project_root: Some(root.to_string_lossy().into_owned()),
            root_run_id: Some(run.to_string()),
            chat_role: Some(role.name().into()),
            ..Default::default()
        })
        .unwrap();
    force::shell_entered(root).await;
    let mut usage = Vec::new();
    while usage.len() < 2 {
        if let event_bus::EventKind::Provider(event_bus::ProviderEvent::RequestCompleted {
            input_tokens,
            cache_read_tokens,
            ..
        }) = provider_events.recv().await.unwrap().kind
        {
            usage.push((input_tokens, cache_read_tokens));
        }
    }
    let child = host
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.parent_run_id == Some(run))
        .map(|intent| intent.run_id);
    assert_eq!(child.is_none(), follow_ups);
    let recipes = std::iter::once(run)
        .chain(child)
        .map(|run| {
            (
                run,
                RecoveryRecipe {
                    settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwned,
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    if let Some(child) = child {
        let _clock = force::pause_for_predecessor();
        let id = core
            .request_planned_with_policy(
                recipes.clone(),
                PreparationPolicy {
                    interrupt_on_timeout: false,
                    ..force::policy()
                },
            )
            .unwrap();
        force::elapse_natural_wait(core).await;
        assert!(core.wait_sealed(id).await.is_err());
        let mut changes = core.subscribe();
        while core.snapshot().phase != evorch_core::restart::RestartPhase::Running {
            changes.changed().await.unwrap();
        }
        let diagnostic = core.preparation_diagnostic(id).unwrap();
        assert_eq!(diagnostic.reason, PreparationFailure::Deadline);
        assert!(diagnostic.retryable);
        assert!(diagnostic.causes.iter().any(|cause| cause.run == child));
        tokio::time::resume();
    }
    force::assert_effect_once(root);
    let id = core.request_planned(recipes).unwrap();
    let mut changes = core.subscribe();
    while core.current_preparation_stage() != PreparationStage::SafePoints {
        changes.changed().await.unwrap();
    }
    assert!(
        core.snapshot()
            .blockers
            .iter()
            .any(|b| b.run == child.unwrap_or(run))
    );
    if follow_ups {
        for (id, text) in PENDING {
            host.runtime
                .send_user_input(run, text.into(), Some(id.into()))
                .unwrap();
        }
        let ids = PENDING.map(|(id, _)| id.to_owned());
        let receipts = host
            .composition
            .storage_writer
            .host_input_receipts(&ids)
            .unwrap();
        assert_eq!(receipts.len(), ids.len());
        assert!(
            receipts
                .iter()
                .all(|r| r.status == storage::HostInputStatus::Accepted)
        );
    }
    // The original shell exits and drains under its original call ID.
    force::release_shell(root).await;
    core.wait_sealed(id).await.unwrap();
    let intent = host
        .runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap();
    if let Some(child) = child {
        assert_checkpoints(&host.runtime, &intent, child);
    } else {
        assert_eq!(
            intent.checkpoint.unwrap().boundary,
            CheckpointBoundary::ToolsApplied
        );
    }
    (run, usage, id)
}

pub(super) fn assert_checkpoints(
    runtime: &runtime::AgentRuntime,
    parent: &ResumeIntent,
    child: runtime::RunId,
) {
    assert_eq!(
        parent.checkpoint.as_ref().unwrap().boundary,
        CheckpointBoundary::ToolsWaiting
    );
    let child_intent = runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == child)
        .unwrap();
    assert_eq!(child_intent.parent_run_id, Some(parent.run_id));
    assert!(child_intent.tool_intent.is_empty());
    assert_eq!(
        child_intent.checkpoint.unwrap().boundary,
        CheckpointBoundary::ToolsApplied
    );
}

pub(super) fn results<'a>(request: &'a Value, call_id: &'a str) -> Vec<&'a Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
        .collect()
}

pub(super) fn assert_graph(
    db: &storage::Database,
    tx: &storage::recovery::restart::RestartTransaction,
    requests: &[Value],
    before: &Value,
    root: &Path,
) {
    let parent = before["run"].as_str().unwrap();
    let child = tx
        .expected
        .iter()
        .find(|member| member.run_id != parent)
        .unwrap()
        .run_id
        .as_str();
    assert_eq!(tx.expected.len(), 2);
    let member = tx
        .expected
        .iter()
        .find(|member| member.run_id == child)
        .unwrap();
    assert_eq!(member.root_run_id, parent);
    let (evidence, consumed) = db
        .restart_tools_evidence("exec-cache", child, &member.incarnation)
        .unwrap()
        .unwrap();
    assert!(!evidence.boundary && !consumed);
    // The successor's own clean stop captures its graph again; this is the restart's capture.
    let record: RunRecoveryRecord = db
        .recovery_manifests()
        .unwrap()
        .into_iter()
        .filter(|loaded| {
            tx.components
                .iter()
                .any(|component| component.manifest_id == loaded.manifest_id)
        })
        .filter_map(|loaded| loaded.record.ok())
        .flat_map(|record| record.members)
        .find_map(|member| {
            let record: RunRecoveryRecord = serde_json::from_str(&member.record_json).unwrap();
            (record.run_id.to_string() == parent).then_some(record)
        })
        .expect("captured parent's durable wait");
    let [wait] = &record.waits[..] else {
        panic!("one durable wait: {:?}", record.waits)
    };
    assert_eq!(wait.tool_call_id, DELEGATE);
    assert_eq!(wait.targets.len(), 1);
    assert_eq!(wait.targets[0].to_string(), child);

    let [
        parent_before,
        child_before,
        child_after,
        parent_after,
        delivery,
        next,
    ] = requests
    else {
        panic!("one request per turn: {}", requests.len())
    };
    for (previous, next) in [
        (child_before, child_after),
        (parent_before, parent_after),
        (parent_after, delivery),
        (delivery, next),
    ] {
        assert_append_only(CacheProtocol::OpenAi, previous, next).unwrap();
    }
    assert!(results(child_before, force::CALL).is_empty());
    let child_result = results(child_after, force::CALL);
    assert_eq!(child_result.len(), 1);
    assert!(
        child_result[0]["content"]
            .as_str()
            .unwrap()
            .contains("shell finished normally")
    );
    assert!(results(parent_before, DELEGATE).is_empty());
    let parent_result = results(parent_after, DELEGATE);
    assert_eq!(parent_result.len(), 1);
    let snapshot: Value =
        serde_json::from_str(parent_result[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(snapshot["run_id"], child);
    assert_eq!(snapshot["phase"], "Done");
    assert_eq!(snapshot["output"], "child finished normally");
    for request in [parent_after, delivery, next] {
        assert!(
            !request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains(&format!("from={child}")))
                })
        );
        assert_eq!(results(request, DELEGATE), parent_result);
    }
    force::assert_effect_once(root);

    let usage: Vec<(u64, u64)> = serde_json::from_value(before["usage"].clone()).unwrap();
    let parent_usage = usage_after(root, before, parent);
    let child_usage = usage_after(root, before, child);
    assert!(usage[0].0 > 0 && usage[1].0 > 0);
    assert_eq!(parent_usage.len(), 3);
    assert_eq!(child_usage.len(), 1);
    assert_eq!(parent_usage[0].1, usage[0].0);
    assert_eq!(child_usage[0].1, usage[1].0);
    assert_eq!(parent_usage[1].1, parent_usage[0].0);
    assert_eq!(parent_usage[2].1, parent_usage[1].0);
}

pub(super) fn usage_after(root: &Path, before: &Value, run: &str) -> Vec<(u64, u64)> {
    let conn = rusqlite::Connection::open(root.join("config/evorch-events.db")).unwrap();
    let mut statement = conn.prepare("SELECT input_tokens, cache_read_tokens FROM usage_requests WHERE run_id=?1 AND rowid>?2 ORDER BY at_ns, rowid").unwrap();
    statement
        .query_map(
            rusqlite::params![run, before["usage_watermark"].as_i64().unwrap()],
            |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

pub(crate) async fn check() {
    check_case(false, false).await;
}

pub(crate) async fn check_skipped() {
    check_case(true, false).await;
}

pub(crate) async fn check_follow_ups() {
    check_case(false, true).await;
}

async fn check_case(skip_call: bool, follow_ups: bool) {
    // Under the canonical temporary directory: on macOS it is reached through a symbolic link,
    // and the trusted project root is compared as a canonical path.
    let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let sockets = test_socket_dir::SocketDir::new();
    let (mut scripts, held_call, release) = if skip_call {
        let (scripts, call, release) = skipped_handoff::scripts(root.path());
        (scripts, Some(call), release)
    } else if follow_ups {
        let (shell, held, release) = force::scripts(root.path());
        (
            vec![
                ScriptedResponse::tool_call(
                    "before-shell",
                    "conversation-model",
                    1,
                    "original-read",
                    "read",
                    [json!({"path":root.path().join("read.txt")}).to_string()],
                )
                .with_reasoning(mock_openai::ReasoningItem::new(
                    0,
                    REASONING_ID,
                    REASONING_CIPHERTEXT,
                )),
                shell,
                held,
                ScriptedResponse::text_stream("follow-ups", "mock-model", ["received both inputs"]),
            ],
            None,
            release,
        )
    } else {
        let (scripts, release) = scripts(root.path());
        (scripts, None, release)
    };
    let reuse = ReplyGate::new();
    scripts.push(
        ScriptedResponse::text_stream("reuse", "mock-model", ["reused new prefix"])
            .with_gate(reuse.gate.clone()),
    );
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache(scripts);
    let _reuse_release = force::Release(reuse.gate.clone());
    fixture(
        root.path(),
        &mock,
        if follow_ups {
            "openai"
        } else {
            "openai-compatible"
        },
    );
    let product = stripped_copy(
        Path::new(&std::env::var_os("CARGO_BIN_EXE_evorch-core").unwrap()),
        &root.path().join("product"),
    );
    #[cfg(target_os = "linux")]
    test_support::guard_bundle::bind_copy(&product, "core").unwrap();
    let predecessor_path = stripped_copy(
        &std::env::current_exe().unwrap(),
        &root.path().join("predecessor"),
    );
    let mut command = OsCommand::new(&predecessor_path);
    let command = if skip_call {
        skipped_handoff::configure(&mut command)
    } else {
        configure(&mut command)
    };
    let mut process = Process(
        command
            .args(["--ignored", "--exact", "cache_predecessor", "--nocapture"])
            .current_dir(root.path())
            .env("EVORCH_MASKED_TEST_CHILD", "1")
            .env("EVORCH_EXEC_CACHE_ROOT", root.path())
            .env("EVORCH_EXEC_CACHE_PRODUCT", &product)
            .env("EVORCH_EXEC_CACHE_OLD_CATALOG", "0")
            .env("EVORCH_EXEC_CACHE_KEY", "offline-exec-cache-key")
            .env("EVORCH_EXEC_CACHE_MCP", "0")
            .env(FOLLOW_UP, if follow_ups { "1" } else { "0" })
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
    // Drop/release before the mock joins its server, including on assertion failure.
    let release = release;
    let held_call = held_call;
    let mut input = process.0.stdin.take().unwrap();
    let mut output = BufReader::new(process.0.stdout.take().unwrap());
    if let Some(gate) = held_call {
        assert_eq!(checkpoint(&mut output, Some("CACHE-FORCED ")), true);
        gate.release();
    }
    let before = checkpoint(&mut output, Some("CACHE-BEFORE "));
    let predecessor = crate::exec_process::target_identity(&predecessor_path);
    let successor = crate::exec_process::target_identity(&product);
    assert_ne!(predecessor, successor, "never forge a same-build identity");
    assert_eq!(before["pid"], process.0.id());
    input.write_all(b"exec\n").unwrap();
    input.flush().unwrap();
    let ready = checkpoint(&mut output, None);
    assert_eq!(
        std::fs::canonicalize(crate::exec_process::process_image(process.0.id())).unwrap(),
        std::fs::canonicalize(&product).unwrap(),
        "same PID actually exec'd the unmodified production product"
    );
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
    let mut subscription = client
        .subscribe(Subscribe {
            scope: SubscriptionScope::All,
            after: None,
        })
        .await
        .unwrap();
    let run = before["run"].as_str().unwrap();
    let withdraw = |id| {
        Command::Conversation(ConversationCommand::WithdrawFollowUp(WithdrawFollowUp {
            thread: ThreadId::new("cache-thread").unwrap(),
            run: RunId::new(run).unwrap(),
            submission_id: SubmissionId::new(id).unwrap(),
        }))
    };
    if follow_ups {
        client.command(withdraw(PENDING[0].0)).await.unwrap();
    }
    release.release();
    waiting(&client, &mut subscription, run).await;
    if follow_ups {
        assert!(client.command(withdraw(PENDING[1].0)).await.is_err());
    }
    subscription.unsubscribe().await.unwrap();
    let reply = client.command(send_as("reuse", follow_ups)).await.unwrap();
    assert_eq!(reply.run_id.unwrap().as_str(), run);
    reuse.complete_turn(&client, run).await;
    drop(client);
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(process.0.id() as i32).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    assert!(process.0.wait().unwrap().success());
    assert!(
        !crate::exec_process::process_exists(process.0.id()),
        "successor reaped"
    );
    let config = storage::StorageConfig {
        db_path: root.path().join("config/evorch-events.db"),
        ..Default::default()
    };
    let db = storage::Database::open(&config).unwrap();
    let tx = db.restart_transaction("exec-cache").unwrap().unwrap();
    assert!(matches!(
        tx.phase,
        RestartPhase::Adopted | RestartPhase::Completed
    ));
    assert!(tx.ready_at_ms.is_some());
    assert_eq!(tx.metadata.old_build, predecessor);
    assert_eq!(
        tx.metadata.planned_target().unwrap().successor_build,
        successor
    );
    db.validate_restart_capture_digest("exec-cache").unwrap();
    let member = tx.expected.iter().find(|m| m.run_id == run).unwrap();
    let (evidence, consumed) = db
        .restart_tools_evidence("exec-cache", run, &member.incarnation)
        .unwrap()
        .expect("production must record the comparison");
    assert!(!evidence.boundary && !consumed);
    assert_eq!(evidence.old_build, predecessor);
    assert_eq!(evidence.new_build, successor);
    let requests = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| {
            request.path
                == if follow_ups {
                    "/v1/responses"
                } else {
                    "/v1/chat/completions"
                }
        })
        .map(|request| request.body)
        .collect::<Vec<_>>();
    assert_eq!(mock.remaining_scripts(), 0);
    if skip_call {
        skipped_handoff::assert_preserved(&requests, &before, root.path());
    } else if follow_ups {
        let [initial, old, first, delivered, reuse] = &requests[..] else {
            panic!("expected two source requests and three successor requests");
        };
        for (previous, next) in [
            (initial, old),
            (old, first),
            (first, delivered),
            (delivered, reuse),
        ] {
            assert_append_only(CacheProtocol::Codex, previous, next).unwrap();
        }
        let shell_results = |request: &Value| {
            request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == force::CALL
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        assert!(shell_results(old).is_empty());
        let result = shell_results(first);
        assert_eq!(result.len(), 1);
        assert_eq!(shell_results(delivered), result);
        assert_eq!(shell_results(reuse), result);
        let expected_reasoning = json!({"id": REASONING_ID, "type": "reasoning", "summary": [], "encrypted_content": REASONING_CIPHERTEXT});
        for request in [old, first, delivered, reuse] {
            assert_eq!(request["prompt_cache_key"], run);
            assert_eq!(request["include"], json!(["reasoning.encrypted_content"]));
            let reasoning = request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "reasoning")
                .collect::<Vec<_>>();
            assert_eq!(reasoning, vec![&expected_reasoning]);
        }
        force::assert_effect_once(root.path());
        let usage: Vec<(u64, u64)> = serde_json::from_value(before["usage"].clone()).unwrap();
        let after = usage_after(root.path(), &before, run);
        assert_eq!(after.len(), 3);
        assert!(usage[1].0 > 0);
        assert_eq!(
            [after[0].1, after[1].1, after[2].1],
            [usage[1].0, after[0].0, after[1].0]
        );
        assert_eq!(member.pending_follow_up_ids, PENDING.map(|(id, _)| id));
        let ids = PENDING.map(|(id, _)| id.to_owned());
        let receipts = db.host_input_receipts(&ids).unwrap();
        assert_eq!(receipts.len(), ids.len());
        for (i, (id, text)) in PENDING.into_iter().enumerate() {
            let receipt = receipts
                .iter()
                .find(|receipt| receipt.prompt_id == id)
                .unwrap();
            let expected = if i == 0 {
                storage::HostInputStatus::Withdrawn
            } else {
                storage::HostInputStatus::Delivered
            };
            assert_eq!(receipt.status, expected);
            let count = |request: &Value| {
                request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["role"] == "user" && m["content"].to_string().contains(text))
                    .count()
            };
            assert_eq!([count(old), count(first)], [0, 0]);
            assert_eq!([count(delivered), count(reuse)], [usize::from(i != 0); 2]);
        }
        let messages = reuse["input"].as_array().unwrap();
        let find = |i: usize| {
            messages
                .iter()
                .position(|m| m["content"].to_string().contains(PENDING[i].1))
                .unwrap()
        };
        assert!(find(1) <= find(2));
        if find(1) == find(2) {
            let content = messages[find(1)]["content"].to_string();
            assert!(content.find(PENDING[1].1).unwrap() < content.find(PENDING[2].1).unwrap());
        }
    } else {
        assert_graph(&db, &tx, &requests, &before, root.path());
    }
}
