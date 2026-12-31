//! Cold restore of a foreground delegate and of input queued behind a shell.
//! Use a test ELF to observe the runtime fence directly and the sealed product to restore.
use crate::{
    product_exec::{
        artifact::ProductArtifact,
        env::IsolatedEnv,
        launch::KEY_ENV,
        process::{LaunchSpec, ManagedProcess},
    },
    public_clean_stop::{boot, observe_exit},
    public_restart_product::{ReleaseOnDrop, chat, connect, finish_turn},
};
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use evorch_core::{
    backend::HostBackend,
    lifecycle::{
        LifecycleDriver, OperatorSignals,
        product_exit::{ProductExitContext, ProductOptions},
    },
    recovery_service::CoreGraphRecovery,
};
use mock_openai::{
    ResponseGate, ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use runtime::{
    checkpoint::CheckpointBoundary,
    quiesce::{QuiesceState, ResumeIntent, RunRecoveryRecord},
};
use rustix::process::Signal;
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::Command as OsCommand,
    sync::Arc,
};
use workbench_host::bootstrap::{BootstrapError, BootstrapOptions, BootstrappedHost};
use workbench_protocol::{
    commands::*, handshake::LocalSurface, ids::*, namespaces::ConversationCommand,
};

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

const EFFECT: &str = "shell-effect.log";
const ENTERED: &str = "shell-entered.fifo";
const HELD: &str = "shell-held.fifo";
const CALL: &str = "original-shell";

fn scripts(root: &Path, follow: bool, gate: &ResponseGate) -> Vec<ScriptedResponse> {
    for name in [ENTERED, HELD] {
        assert!(
            OsCommand::new("mkfifo")
                .arg(root.join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    let quote = |name: &str| {
        format!(
            "'{}'",
            root.join(name).to_str().unwrap().replace('\'', "'\\''")
        )
    };
    let args = json!({
        "command": format!("printf 'effect\n' >> {}; printf 'entered\n' > {}; read value < {}; printf 'shell finished normally\n'", quote(EFFECT), quote(ENTERED), quote(HELD)),
        "cwd": root,
    });
    let shell = ScriptedResponse::tool_call(
        "shell-request",
        "mock-model",
        0,
        CALL,
        "shell",
        [args.to_string()],
    );
    if follow {
        std::fs::write(
            root.join("read.txt"),
            "sent tool result must not be rewritten\n".repeat(128),
        )
        .unwrap();
        vec![
            ScriptedResponse::tool_call(
                "before-shell",
                "mock-model",
                1,
                "original-read",
                "read",
                [json!({"path":root.join("read.txt")}).to_string()],
            )
            .with_reasoning(mock_openai::ReasoningItem::new(
                0,
                REASONING_ID,
                REASONING_CIPHERTEXT,
            )),
            shell,
            ScriptedResponse::text_stream("first", "mock-model", ["first successor turn"])
                .with_gate(gate.clone()),
            ScriptedResponse::text_stream("follow-ups", "mock-model", ["received both inputs"]),
        ]
    } else {
        let parent_answer = ScriptedResponse::tool_call(
            "verify-graph",
            "mock-model",
            0,
            "verify-graph",
            "list_agents",
            ["{}"],
        )
        .with_gate(gate.clone());
        let delegate = ScriptedResponse::tool_call(
            "delegate-child",
            "mock-model",
            0,
            DELEGATE,
            "delegate",
            [json!({
                "target": {"role": "worker"},
                "prompt": "Run the shell fixture once and report its result"
            })
            .to_string()],
        );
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
        ]
    }
}

async fn shell_entered(root: &Path) {
    let path = root.join(ENTERED);
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(path).unwrap();
        let mut line = [0; 8];
        file.read_exact(&mut line).unwrap();
        assert_eq!(&line, b"entered\n");
    })
    .await
    .unwrap();
}

async fn release_shell(root: &Path) {
    let path = root.join(HELD);
    tokio::task::spawn_blocking(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .write_all(b"continue\n")
            .unwrap();
    })
    .await
    .unwrap();
}

fn start(env: &IsolatedEnv, follow: bool) -> (ManagedProcess, PathBuf) {
    let mut spec = LaunchSpec::new(std::env::current_exe().unwrap());
    spec.args([
        "--ignored",
        "--exact",
        "cold_graph::predecessor",
        "--nocapture",
    ]);
    let mut extra = vec![
        (KEY_ENV, "f4p-offline-key".into()),
        ("GRAPH_CONFIG", env.config_dir().into_os_string()),
        ("EVORCH_MASKED_TEST_CHILD", "1".into()),
    ];
    if follow {
        extra.push(("GRAPH_FOLLOW", "1".into()));
    }
    if let Some(bundle) = std::env::var_os("EVORCH_PROCESS_GUARD_BUNDLE") {
        extra.push(("EVORCH_PROCESS_GUARD_BUNDLE", bundle));
    }
    env.apply(&mut spec, &extra);
    let mut child = ManagedProcess::spawn(spec).unwrap();
    let (socket, _) = child
        .wait_for_event(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            value["ready_socket"].as_str().map(PathBuf::from)
        })
        .unwrap_or_else(|err| panic!("graph fixture did not reach Ready: {err:?}"));
    (child, socket)
}

#[test]
#[ignore = "role: cold graph predecessor with runtime safe-point observation"]
fn predecessor() -> Result<(), BootstrapError> {
    let mask = crate::product_exec::old_core::signal_entry::mask().clone();
    let config = PathBuf::from(std::env::var_os("GRAPH_CONFIG").unwrap());
    let identity = ConfigIdentity::new(&config)?;
    let launch = LaunchGuard::acquire(&identity)?;
    let instance = Arc::new(Instance::acquire_default(&launch)?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let project = std::env::current_dir()?;
            let mut host = BootstrappedHost::open_for_core(
                BootstrapOptions {
                    config_dir: config.clone(),
                    project_root: project.clone(),
                    ownership_root: PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap())
                        .join("evorch/threads"),
                },
                &CoreGraphRecovery,
            )
            .await?;
            let backend = Arc::new(HostBackend::new(
                host.host.clone(),
                instance.identity.clone(),
            ));
            let listener = instance.bind()?;
            listener.set_nonblocking(true)?;
            let listener = tokio::net::UnixListener::from_std(listener)?;
            backend.publish_endpoint(instance.clone())?;
            let signals = OperatorSignals::from_inbox(mask.inbox()?)?;
            let mut driver = LifecycleDriver::new(&host);
            let exit = ProductExitContext::new(
                instance.clone(),
                mask,
                signals.clone(),
                driver.control_drain(),
                ProductOptions::new(config.clone(), false),
            );
            drop(launch);
            let runtime = host.runtime.clone();
            let writer = host.composition.storage_writer.clone();
            let observer = tokio::spawn(async move {
                shell_entered(&project).await;
                let intents = runtime.resume_intents().unwrap();
                let root = intents
                    .iter()
                    .find(|i| i.parent_run_id.is_none())
                    .unwrap()
                    .run_id;
                let follow = std::env::var_os("GRAPH_FOLLOW").is_some();
                let target = if follow {
                    root
                } else {
                    intents
                        .iter()
                        .find(|i| i.parent_run_id == Some(root))
                        .unwrap()
                        .run_id
                };
                let mut changes = runtime.subscribe_restart_state();
                println!("GRAPH-ENTERED {target}");
                std::io::stdout().flush().unwrap();
                // Signal receipt and host admission closure both precede begin_clean_stop.
                while runtime.quiesce_state() != QuiesceState::WaitingForSafePoints
                    || !runtime.restart_blockers().iter().any(|b| b.run == target)
                {
                    changes.changed().await.unwrap();
                }
                if follow {
                    // Not public ingress: clean stop rejects new client input. Test the runtime queue.
                    for (id, text) in PENDING {
                        runtime
                            .send_user_input(root, text.into(), Some(id.into()))
                            .unwrap();
                    }
                    let receipts = writer
                        .host_input_receipts(&PENDING.map(|(id, _)| id.to_owned()))
                        .unwrap();
                    assert_eq!(receipts.len(), 3);
                    assert!(
                        receipts
                            .iter()
                            .all(|r| r.status == storage::HostInputStatus::Accepted)
                    );
                }
                release_shell(&project).await;
            });
            println!("\n{}", serde_json::json!({"ready_socket": instance.socket}));
            std::io::stdout().flush()?;
            driver
                .run_owned_with_web(&mut host, backend, listener, None, signals, &exit)
                .await?;
            observer.await.unwrap();
            host.shutdown().await
        })
}

#[tokio::test]
async fn cold_stop_delivers_a_foreground_delegate_result_once() {
    drive(false).await;
}

#[tokio::test]
async fn cold_stop_withdraws_or_delivers_runtime_follow_ups_in_order() {
    drive(true).await;
}

async fn drive(follow: bool) {
    let artifact = ProductArtifact::require();
    let env = IsolatedEnv::new();
    let (gate, arrivals) = ResponseGate::new();
    let (reuse, reused) = ResponseGate::new();
    let mut replies = scripts(&env.project_dir(), follow, &gate);
    replies.push(
        ScriptedResponse::text_stream("reuse", "mock-model", ["reused new prefix"])
            .with_gate(reuse.clone()),
    );
    let mock =
        StreamingMockOpenAi::spawn_with_prompt_cache_models(replies, vec!["mock-model".into()]);
    let _release = (ReleaseOnDrop(gate.clone()), ReleaseOnDrop(reuse.clone()));
    env.write_product_config(&mock.base_url(), KEY_ENV);
    let path = env.config_dir().join("config.toml");
    let config = std::fs::read_to_string(&path).unwrap().replace(
        "type = \"openai-compatible\"",
        "type = \"openai\"\napi_protocol = \"openai-responses\"",
    );
    std::fs::write(path, config).unwrap();
    crate::public_restart_lanes::shell::trust(&env);
    let send = |id| {
        let mut cmd = chat(id, id);
        if follow && let Command::Conversation(ConversationCommand::SendChat(chat)) = &mut cmd {
            chat.composer_role = ComposerRole::Worker;
        }
        cmd
    };
    let (mut old, socket) = start(&env, follow);
    let build = crate::product_exec::artifact::running_identity(old.pid()).unwrap();
    let client = connect(&socket, "graph-before", LocalSurface::Desktop).await;
    let epoch = client.server_hello().instance_epoch;
    let run = client
        .command(send("before"))
        .await
        .unwrap()
        .run_id
        .unwrap();
    let run = run.as_str();
    let (target, _) = old
        .wait_for_event(|line| line.strip_prefix("GRAPH-ENTERED ").map(str::to_owned))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(env.project_dir().join(EFFECT)).unwrap(),
        "effect\n"
    );
    assert!(old.signal(Signal::TERM));
    let status = old.wait_exit_event().unwrap();
    let report = old.join();
    assert!(
        status.success() && report.success() && report.orphans.is_empty(),
        "{report:?}"
    );
    drop(client);
    let db =
        || storage::Database::open_read_only(&env.config_dir().join("evorch-events.db")).unwrap();
    let [tx]: [_; 1] = db()
        .restart_transactions()
        .unwrap()
        .try_into()
        .expect("one clean stop");
    let id = &tx.metadata.restart_id;
    assert_eq!(tx.metadata.old_epoch, epoch.0);
    assert_eq!(tx.metadata.old_build, build);
    assert!(tx.adopted_epoch.is_none());
    db().read_clean_stop_seal(id, tx.metadata.storage_version)
        .unwrap();
    assert_eq!(tx.expected.len(), if follow { 1 } else { 2 }, "{tx:?}");
    let captured = tx
        .expected
        .iter()
        .map(|m| {
            assert_eq!(m.root_run_id, run);
            db().restart_tool_snapshot(id, &m.run_id, &m.incarnation)
                .unwrap()
                .expect("old tool snapshot")
        })
        .collect::<Vec<_>>();
    let intent = |r: &str| -> ResumeIntent {
        serde_json::from_str(&db().resume_intent(r).unwrap().unwrap().payload).unwrap()
    };
    let shell = intent(&target);
    assert!(shell.tool_intent.is_empty());
    assert_eq!(
        shell.checkpoint.unwrap().boundary,
        CheckpointBoundary::ToolsApplied
    );
    if follow {
        assert_eq!(target, run);
        assert_eq!(
            tx.expected[0].pending_follow_up_ids,
            PENDING.map(|(id, _)| id)
        );
    } else {
        let parent = intent(run);
        assert_eq!(shell.parent_run_id, Some(parent.run_id));
        assert_eq!(
            parent.checkpoint.unwrap().boundary,
            CheckpointBoundary::ToolsWaiting
        );
        let record = db()
            .recovery_manifests()
            .unwrap()
            .into_iter()
            .find(|m| m.manifest_id == tx.components[0].manifest_id)
            .unwrap()
            .record
            .unwrap()
            .members
            .into_iter()
            .map(|m| serde_json::from_str::<RunRecoveryRecord>(&m.record_json).unwrap())
            .find(|m| m.run_id == parent.run_id)
            .unwrap();
        assert_eq!(record.waits.len(), 1);
        assert_eq!(record.waits[0].tool_call_id, DELEGATE);
        assert_eq!(record.waits[0].targets, [shell.run_id]);
    }
    assert_ne!(build, artifact.manifest.elf_sha256);
    assert_eq!(
        mock.recorded_requests()
            .iter()
            .filter(|r| r.path == "/v1/responses")
            .count(),
        2,
        "the next turn belongs to the successor"
    );
    let (product, ready) = boot(&artifact, &env);
    let client = connect(&ready.socket, "graph-after", LocalSurface::Desktop).await;
    let new = client.server_hello().instance_epoch;
    assert_ne!(new, epoch);
    let adopted = db().restart_transaction(id).unwrap().unwrap();
    assert_eq!(adopted.adopted_epoch, Some(new.0));
    assert_eq!(
        adopted.components[0].disposition,
        storage::recovery::restart::RestartDisposition::Activated,
        "{adopted:?}"
    );
    for (m, snapshot) in tx.expected.iter().zip(captured) {
        let (e, consumed) = db()
            .restart_tools_evidence(id, &m.run_id, &m.incarnation)
            .unwrap()
            .unwrap();
        assert_eq!(e.old, snapshot);
        assert!(!e.boundary && !consumed);
        assert_eq!(e.old_build, build);
        assert_eq!(e.new_build, artifact.manifest.elf_sha256);
    }
    let withdraw = |id| {
        Command::Conversation(ConversationCommand::WithdrawFollowUp(WithdrawFollowUp {
            thread: ThreadId::new("restart-thread").unwrap(),
            run: RunId::new(run).unwrap(),
            submission_id: SubmissionId::new(id).unwrap(),
        }))
    };
    arrivals.recv().unwrap();
    let mut events = crate::product_exec::wire::subscribe_all(&client).await;
    if follow {
        client.command(withdraw(PENDING[0].0)).await.unwrap();
    }
    gate.release();
    crate::public_restart_product::until_waiting(&client, &mut events, run).await;
    if follow {
        assert!(client.command(withdraw(PENDING[1].0)).await.is_err());
    }
    events.unsubscribe().await.unwrap();
    assert_eq!(
        client
            .command(send("reuse"))
            .await
            .unwrap()
            .run_id
            .unwrap()
            .as_str(),
        run
    );
    finish_turn(&client, run, &reuse, &reused).await;
    drop(client);
    assert!(product.process.signal(Signal::TERM));
    observe_exit(product);
    let requests = mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == "/v1/responses")
        .map(|r| r.body)
        .collect::<Vec<_>>();
    assert_eq!(mock.remaining_scripts(), 0);
    assert_eq!(
        std::fs::read_to_string(env.project_dir().join(EFFECT)).unwrap(),
        "effect\n"
    );
    let usage = |r: &str, n| {
        let rows = db().usage_requests_for_runs(&[r.to_owned()]).unwrap();
        assert_eq!(rows.len(), n);
        for pair in rows.windows(2) {
            assert!(pair[0].record.input_tokens > 0);
            assert_eq!(
                pair[1].record.cache_read_tokens,
                pair[0].record.input_tokens
            );
        }
    };
    if follow {
        usage(run, 5);
        assert_follow(&db(), &requests, run);
    } else {
        usage(run, 4);
        usage(&target, 2);
        assert_graph(&requests, run, &target);
    }
}

fn results<'a>(r: &'a Value, id: &str) -> Vec<&'a Value> {
    r["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["type"] == "function_call_output" && m["call_id"] == id)
        .collect()
}

fn assert_graph(requests: &[Value], parent: &str, child: &str) {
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
        assert_append_only(CacheProtocol::Codex, previous, next).unwrap();
    }
    assert!(results(child_before, CALL).is_empty());
    let child_result = results(child_after, CALL);
    assert_eq!(child_result.len(), 1);
    assert!(
        child_result[0]["output"]
            .as_str()
            .unwrap()
            .contains("shell finished normally")
    );
    assert!(results(parent_before, DELEGATE).is_empty());
    let parent_result = results(parent_after, DELEGATE);
    assert_eq!(parent_result.len(), 1);
    let snapshot: Value =
        serde_json::from_str(parent_result[0]["output"].as_str().unwrap()).unwrap();
    assert_eq!(snapshot["run_id"], child);
    assert_eq!(snapshot["phase"], "Done");
    assert_eq!(snapshot["output"], "child finished normally");
    for r in [child_before, child_after] {
        assert_eq!(r["prompt_cache_key"], child);
    }
    for r in [parent_before, parent_after, delivery, next] {
        assert_eq!(r["prompt_cache_key"], parent);
        assert!(
            !r["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "user"
                    && m["content"].to_string().contains(&format!("from={child}")))
        );
    }
    for r in [delivery, next] {
        assert_eq!(results(r, DELEGATE), parent_result);
    }
}

fn assert_follow(db: &storage::Database, requests: &[Value], run: &str) {
    let [initial, old, first, delivered, reuse] = requests else {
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
    assert!(results(old, CALL).is_empty());
    let result = results(first, CALL);
    assert_eq!(result.len(), 1);
    assert_eq!(results(delivered, CALL), result);
    assert_eq!(results(reuse, CALL), result);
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
                .filter(|m| m["role"] == "user")
                .map(|m| m["content"].to_string().matches(text).count())
                .sum::<usize>()
        };
        assert_eq!([count(old), count(first)], [0, 0]);
        assert_eq!([count(delivered), count(reuse)], [usize::from(i != 0); 2]);
    }
    let messages = reuse["input"].as_array().unwrap();
    let locate = |text: &str| {
        messages
            .iter()
            .enumerate()
            .find_map(|(i, m)| {
                m["content"]
                    .to_string()
                    .find(text)
                    .map(|offset| (i, offset))
            })
            .unwrap()
    };
    assert!(locate(PENDING[1].1) < locate(PENDING[2].1));
}
