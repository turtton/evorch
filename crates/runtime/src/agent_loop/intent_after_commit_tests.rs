//! A terminal snapshot that commits before its intent write fails has already settled the
//! run's host inputs: finalization does not settle them again (#2086).
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use event_bus::{
    AgentRunPhase, DiagnosticEvent, EventBus, EventKind, EventReceiver, LifecycleEvent,
    event::diagnostic_codes,
};
use storage::HostInputStatus;
use tools::ToolExecutor;

use crate::end_cause::test_support::{CAUSE, fail_terminal_intent, fail_terminal_snapshot};
use crate::runtime::{HookPoint, TerminalSnapshot};
use crate::{
    AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RunId, RuntimeError,
    StopScope,
};

struct DoneModel;

#[async_trait::async_trait]
impl AgentModel for DoneModel {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        Ok(providers::ChatResponse {
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "done".into(),
                }],
            },
            usage: Default::default(),
            usage_reported: true,
            finish_reason: providers::FinishReason::Stop,
        })
    }
}

/// Reads events into `seen` up to the one that puts `run` in `phase`.
async fn until_phase(
    events: &mut EventReceiver,
    seen: &mut Vec<EventKind>,
    run: RunId,
    phase: AgentRunPhase,
) {
    loop {
        let kind = events.recv().await.unwrap().kind;
        let reached = matches!(
            &kind,
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. })
                if *run_id == run.to_string() && *to == phase
        );
        seen.push(kind);
        if reached {
            return;
        }
    }
}

struct Ended {
    /// The second settlement of the inputs, the one for a snapshot that was not committed.
    settled_again: bool,
    saved_phase: String,
    snapshots: Vec<TerminalSnapshot>,
    events: Vec<EventKind>,
}

/// Stops a waiting chat root that accepted an input it never reads, with `fault` installed.
/// The initial input is delivered by then, and the unread one is `Dropped` once, whatever
/// `fault` is.
async fn stop_with_an_unread_input(fault: impl FnOnce(&Path, RunId)) -> Ended {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("intent.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let mut events = bus.subscribe();
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(DoneModel),
    )
    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime
        .delegate_chat(
            "intent",
            Role::Worker,
            "initial".into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                initial_prompt_id: Some("first".into()),
                ..RunConfig::default()
            },
        )
        .unwrap();
    let receipt = |id: &str| {
        let receipt = runtime
            .host_input_receipts(&[id.to_string()])
            .unwrap()
            .pop()
            .unwrap();
        (receipt.status, receipt.reason)
    };
    let mut seen = Vec::new();
    until_phase(&mut events, &mut seen, run, AgentRunPhase::Waiting).await;
    assert_eq!(receipt("first").0, HostInputStatus::Delivered);

    let settled_again = Arc::new(AtomicBool::new(false));
    let execution = runtime.execution_snapshot(run).unwrap();
    let flag = Arc::clone(&settled_again);
    runtime.on_execution(HookPoint::UnsavedHostInputsSettled, &execution, move || {
        flag.store(true, Ordering::SeqCst)
    });
    fault(&config.db_path, run);
    // No await between the two: the run sees the interrupt before its inbox.
    runtime
        .send_user_input(run, "more".into(), Some("extra".into()))
        .unwrap();
    assert_eq!(receipt("extra").0, HostInputStatus::Accepted);
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    until_phase(&mut events, &mut seen, run, AgentRunPhase::Stopped).await;
    seen.extend(
        events
            .drain_pending_snapshot()
            .into_iter()
            .map(|event| event.kind),
    );

    let delivered = seen.iter().filter(|kind| {
        matches!(kind, EventKind::Lifecycle(LifecycleEvent::HostInputDelivered { prompt_id, .. })
            if prompt_id == "first")
    });
    assert_eq!(delivered.count(), 1);
    assert_eq!(
        receipt("extra"),
        (HostInputStatus::Dropped, Some("run_ended".into()))
    );
    let dropped = seen.iter().filter(|kind| {
        matches!(kind, EventKind::Lifecycle(LifecycleEvent::HostInputDropped { prompt_id, .. })
            if prompt_id == "extra")
    });
    assert_eq!(dropped.count(), 1);
    let saved = storage::Database::open_read_only(&config.db_path)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    Ended {
        settled_again: settled_again.load(Ordering::SeqCst),
        saved_phase: saved.terminal_phase,
        snapshots: runtime.terminal_snapshots_of(run),
        events: seen,
    }
}

// Given: a waiting chat root with an unread input, whose intent write after the terminal
//        snapshot hits a full disk
// When: it is stopped
// Then: the committed snapshot settled the inputs and nothing settles them again, the end
//       counts as unsaved, and the diagnostic reads as before
#[tokio::test(flavor = "current_thread")]
async fn a_failed_intent_write_does_not_settle_the_committed_inputs_again() {
    let ended = stop_with_an_unread_input(|db, run| {
        fail_terminal_intent(db, &format!("OLD.run_id = '{run}'"));
    })
    .await;
    assert_eq!(ended.saved_phase, "Stopped");
    assert!(!ended.settled_again);
    assert_eq!(ended.snapshots, [TerminalSnapshot::Unsaved]);
    let expected = format!("durable resume intent cannot be persisted: {CAUSE}");
    assert!(
        ended.events.iter().any(|kind| matches!(
            kind,
            EventKind::Diagnostic(DiagnosticEvent { code, detail, .. })
                if code == diagnostic_codes::CONTEXT_SNAPSHOT_FAILED
                    && detail.ends_with(&expected)
        )),
        "no snapshot diagnostic ending in {expected}"
    );
}

// Given: the same run, whose terminal snapshot itself hits a full disk
// When: it is stopped
// Then: the earlier checkpoint stays and the inputs are settled separately
#[tokio::test(flavor = "current_thread")]
async fn a_failed_terminal_snapshot_still_settles_the_inputs_itself() {
    let ended = stop_with_an_unread_input(|db, run| {
        fail_terminal_snapshot(db, &format!("NEW.run_id = '{run}'"));
    })
    .await;
    assert_eq!(ended.saved_phase, "Checkpoint");
    assert!(ended.settled_again);
    assert_eq!(ended.snapshots, [TerminalSnapshot::Unsaved]);
}

// Given: the same run, with no fault
// When: it is stopped
// Then: the snapshot settles the inputs and the end counts as settled
#[tokio::test(flavor = "current_thread")]
async fn a_saved_end_settles_the_inputs_in_its_snapshot_only() {
    let ended = stop_with_an_unread_input(|_, _| {}).await;
    assert_eq!(ended.saved_phase, "Stopped");
    assert!(!ended.settled_again);
    assert_eq!(ended.snapshots, [TerminalSnapshot::Settled]);
}
