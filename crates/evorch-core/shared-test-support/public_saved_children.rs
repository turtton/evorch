//! Observe and explicitly continue the direct Worker of an excluded graph
//! across a real core exit; an unrelated graph can still use the seal.
use super::product_exec::{
    artifact::ProductArtifact, env::IsolatedEnv, launch::KEY_ENV, wire::MockProvider,
};
use super::public_clean_stop::{boot, interrupt_natural_wait, observe_exit};
use super::public_restart_archive::set_family_archived;
use super::public_restart_product::{ReleaseOnDrop, chat, connect, until_waiting};
use mock_openai::{
    ResponseGate, ScriptedResponse,
    cache_contract::{CacheProtocol, assert_append_only},
};
use serde_json::{Value, json};
use std::{io::Read, path::Path};
use storage::recovery::restart::{RestartPhase, clean_stop::Inventory};
use workbench_protocol::{
    commands::{Command, ContinueChat},
    events::UiEvent,
    handshake::LocalSurface,
    ids::{ProjectId, ThreadId},
    namespaces::{ConversationCommand, ExecutionEvent},
    views::RunPhase,
};

fn call(id: &str, name: &str, args: Value) -> ScriptedResponse {
    ScriptedResponse::tool_call(id, "mock-model", 0, id, name, [args.to_string()])
}
fn text(id: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream(id, "mock-model", [id])
}
fn starts_with(request: &Value, prompt: &str) -> bool {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "user")
        .is_some_and(|m| {
            m["content"]
                .as_str()
                .is_some_and(|body| body.starts_with(prompt))
        })
}

fn inventory_diagnostic(path: &Path, restart: &str) -> Result<String, Box<dyn std::error::Error>> {
    let sql =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let inventory: String = sql.query_row(
        "SELECT inventory_json FROM restart_transactions WHERE restart_id=?1",
        [restart],
        |row| row.get(0),
    )?;
    let inventory: Inventory = serde_json::from_str(&inventory)?;
    let excluded: Vec<_> = inventory
        .excluded
        .into_iter()
        .map(|member| (member.run_id, member.reason))
        .collect();
    Ok(format!(
        "members={:?}, excluded={excluded:?}",
        inventory.members
    ))
}

pub(super) fn drive(artifact: &ProductArtifact, adopt: bool) {
    let env = IsolatedEnv::new();
    let path = env.config_dir().join("evorch-events.db");
    let project = env.project_dir();
    let effect = project.join("effect");
    let entered = project.join("entered");
    let held = project.join("held");
    assert!(
        std::process::Command::new("mkfifo")
            .args([&entered, &held])
            .status()
            .unwrap()
            .success()
    );
    let (gate, arrivals) = ResponseGate::new();
    let _release = ReleaseOnDrop(gate.clone());
    let lead = MockProvider::scripted(vec![
        text("Independent conversation is idle"),
        call(
            "delegate-held",
            "delegate",
            json!({"target":{"role":"worker"}, "prompt":"Run the held shell", "background":true}),
        ),
        call(
            "end-parent",
            "finish",
            json!({"result":"Parent finished without waiting for its background worker"}),
        ),
    ]);
    let worker = MockProvider::scripted(vec![
        call(
            "shell-held",
            "shell",
            json!({"command": format!(
            "printf 'launch\\n' >> '{}'; printf 'entered\\n' > '{}'; read value < '{}'",
            effect.display(), entered.display(), held.display()), "yield_ms": 0}),
        ),
        text("Uncommitted worker turn").with_gate(gate.clone()),
    ]);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let router = rt.block_on(super::public_restart_lanes::Router::start(
        lead.base_url(),
        lead.base_url(),
        worker.base_url(),
    ));
    env.write_product_config(&router.base, KEY_ENV);
    super::public_restart_lanes::shell::trust(&env);
    let (old, ready) = boot(artifact, &env);
    let (parent, independent, desktop) = rt.block_on(async {
        let desktop = connect(
            &ready.socket,
            "saved-child-predecessor",
            LocalSurface::Desktop,
        )
        .await;
        let mut events = super::product_exec::wire::subscribe_all(&desktop).await;
        let Command::Conversation(ConversationCommand::SendChat(mut independent)) =
            chat("independent", "Independent conversation")
        else {
            unreachable!()
        };
        let independent_thread = ThreadId::new("independent-thread").unwrap();
        independent.thread = independent_thread.clone();
        let independent = desktop
            .command(Command::Conversation(ConversationCommand::SendChat(
                independent,
            )))
            .await
            .unwrap()
            .run_id
            .unwrap();
        until_waiting(&desktop, &mut events, independent.as_str()).await;
        // The explicit cut may precede a live run's clean-stop ACK. This unrelated
        // component only needs to be adoptable, not to execute after adoption.
        set_family_archived(&desktop, independent_thread.clone(), true).await;
        let db = storage::Database::open_read_only(&path).unwrap();
        assert!(
            db.archived_waiting_thread(independent_thread.as_str(), independent.as_str())
                .unwrap()
                .is_some(),
            "the independent Waiting root must have a durable archive identity before the cut"
        );
        let parent = desktop
            .command(chat("parent-before-cut", "Parent delegates a shell"))
            .await
            .unwrap()
            .run_id
            .unwrap();
        // Terminal before the cut: the parent cannot race the Worker for the
        // component's first missing-safe-point diagnosis.
        until_done(&mut events, parent.as_str()).await;
        (parent, independent, desktop)
    });
    arrivals.recv().unwrap();
    let mut marker = String::new();
    std::fs::File::open(entered)
        .unwrap()
        .read_to_string(&mut marker)
        .unwrap();
    assert_eq!(marker, "entered\n");
    let seal = rt.block_on(async {
        let cli = connect(&ready.socket, "saved-child-stop", LocalSurface::Cli).await;
        interrupt_natural_wait(&ready.socket, &cli, &desktop).await
    });
    observe_exit(old);
    gate.release();
    drop(desktop);

    let db = storage::Database::open_read_only(&path).unwrap();
    let tx = db.restart_transaction(seal.id.as_str()).unwrap().unwrap();
    assert_eq!(tx.phase, RestartPhase::Sealed);
    assert!(
        tx.expected
            .iter()
            .any(|member| member.run_id == independent.as_str()),
        "independent run {independent} missing from expected capture; inventory: {:?}",
        inventory_diagnostic(&path, seal.id.as_str())
    );
    let children = db
        .direct_child_snapshot_ids(parent.as_str())
        .unwrap()
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let [child] = children.as_slice() else {
        panic!("expected only the held child: {children:?}")
    };
    assert!(db.restart_excluded_run_ids().unwrap().contains(child));
    assert!(!tx.expected.iter().any(|member| member.run_id == *child));
    let before = db
        .child_snapshot_metadata(child, parent.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(before.phase, "Checkpoint");
    assert!(before.restorable);
    if !adopt {
        // Refuse the whole seal without making the inventory/exclusions ambiguous.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE restart_transactions SET seal_digest=?2 WHERE restart_id=?1",
                rusqlite::params![seal.id.as_str(), "0".repeat(64)],
            )
            .unwrap();
    }
    let (successor, ready) = boot(artifact, &env);
    let phase = db
        .restart_transaction(seal.id.as_str())
        .unwrap()
        .unwrap()
        .phase;
    assert_eq!(
        matches!(phase, RestartPhase::Adopted | RestartPhase::Completed),
        adopt
    );
    let parent_requests = || {
        lead.chat_requests()
            .into_iter()
            .map(|r| r.body)
            .filter(|r| starts_with(r, "Parent delegates a shell"))
            .collect::<Vec<_>>()
    };
    let child_requests = || {
        worker
            .chat_requests()
            .into_iter()
            .map(|r| r.body)
            .collect::<Vec<_>>()
    };
    let old_requests = child_requests();
    assert_eq!(old_requests.len(), 2);
    lead.0.enqueue([
        call("inspect-saved", "run_output", json!({"run_id":child})),
        text("Read saved-child status"),
    ]);
    rt.block_on(async {
        let desktop = connect(
            &ready.socket,
            "saved-child-successor",
            LocalSurface::Desktop,
        )
        .await;
        let mut events = super::product_exec::wire::subscribe_all(&desktop).await;
        let resumed = desktop
            .command(Command::Conversation(ConversationCommand::ContinueChat(
                ContinueChat {
                    project: ProjectId::new("p").unwrap(),
                    thread: ThreadId::new("restart-thread").unwrap(),
                    composer_role: Default::default(),
                    model_preference: None,
                },
            )))
            .await
            .unwrap()
            .run_id
            .unwrap();
        assert_eq!(resumed, parent);
        until_waiting(&desktop, &mut events, parent.as_str()).await;
        let restored = desktop
            .command(chat(
                "restore-only-parent",
                "Check the Worker without starting it",
            ))
            .await
            .unwrap()
            .run_id
            .unwrap();
        assert_eq!(restored, parent);
        until_waiting(&desktop, &mut events, parent.as_str()).await;
        assert_eq!(child_requests().len(), old_requests.len());
        let first = parent_requests();
        let tool = first.last().unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == "inspect-saved")
            .unwrap();
        let output: Value = serde_json::from_str(tool["content"].as_str().unwrap()).unwrap();
        assert_eq!(output["status"], "saved_not_restored");
        assert_eq!(output["continuable"], true);
        assert!(
            output["reason"]
                .as_str()
                .unwrap()
                .starts_with("shell active at end of natural wait"),
            "{output}"
        );
        let observed = db
            .child_snapshot_metadata(child, parent.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(observed.identity, before.identity);
        assert_eq!(observed.intent, before.intent);
        assert_eq!(observed.intent_revision, before.intent_revision);
        assert_eq!(std::fs::read_to_string(&effect).unwrap(), "launch\n");

        lead.0.enqueue([
            call(
                "continue-saved",
                "send",
                json!({"run_id":child,"message":"Continue without replaying the old shell"}),
            ),
            text("Continued without replay"),
            text("Seen completion"),
        ]);
        worker.0.enqueue([text("Continued without replay")]);
        desktop
            .command(chat("send-to-saved-child", "Continue the Worker"))
            .await
            .unwrap();
        until_done(&mut events, child).await;
    });
    let child_requests = child_requests();
    assert_eq!(child_requests.len(), 3);
    assert_append_only(
        CacheProtocol::OpenAi,
        &child_requests[1],
        &child_requests[2],
    )
    .unwrap();
    for pair in parent_requests().windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    assert_eq!(std::fs::read_to_string(effect).unwrap(), "launch\n");
    assert!(successor.process.signal(rustix::process::Signal::TERM));
    observe_exit(successor);
}

async fn until_done(events: &mut super::public_restart_product::Subscription, id: &str) {
    loop {
        let event = events.next().await.expect("core event stream");
        if let UiEvent::Execution(ExecutionEvent::RunChanged { run }) = event.event
            && run.id.as_str() == id
        {
            assert_ne!(run.phase, RunPhase::Failed, "{run:?}");
            if run.phase == RunPhase::Done {
                return;
            }
        }
    }
}
