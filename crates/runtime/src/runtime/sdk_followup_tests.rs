//! Which finished children keep their Claude Agent SDK session's copy for a follow-up (ADR 0048):
//! the decision at the terminal publication and the release that a later cancellation makes.
use super::child_renewal::{
    continuation_cancelled, followup_cancelled, saved_child_history_restorable,
};
use super::completion_relay::{SdkRunEnd, sdk_run_end};
use super::*;
use crate::end_cause::test_support::{fail_terminal_intent, fail_terminal_snapshot};
use crate::restore::{OWNERSHIP_ONLY_UNRESTORABLE_REASON, RunRestoreDescriptor};
use crate::state::RunInterrupt;
use crate::{AgentInvocationContext, AgentModel};
use sha2::{Digest, Sha256};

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

fn runtime_with(store: Option<crate::RunStore>) -> AgentRuntime {
    let bus = Arc::new(EventBus::new(128));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(DoneModel),
    );
    match store {
        Some(store) => runtime.with_run_store(store),
        None => runtime,
    }
}

/// A kept-alive parent and a child of it that finished naturally.
async fn finished_child(runtime: &AgentRuntime) -> (RunId, RunId) {
    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "parent".into(),
        RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    (parent, child)
}

fn execution_of(runtime: &AgentRuntime, run: RunId) -> Arc<ExecutionControl> {
    Arc::clone(&lock_runs(&runtime.shared.runs).get(&run).unwrap().execution)
}

/// The run's saved record and the receipt that names it.
fn saved_receipt(
    store: &crate::RunStore,
    run: RunId,
) -> (storage::RunContextRecord, storage::RunContextReceipt) {
    let record = store.restore_record(run).unwrap().unwrap();
    let messages: Vec<serde_json::Value> = serde_json::from_str(&record.messages_json).unwrap();
    let receipt = storage::RunContextReceipt {
        updated_at_ns: record.updated_at_ns,
        messages_end: messages.len(),
        sha256: format!("{:x}", Sha256::digest(record.messages_json.as_bytes())),
    };
    assert!(
        receipt.matches(&record),
        "the receipt names the saved snapshot"
    );
    (record, receipt)
}

// Given: the terminal phase and reason, whether the saved snapshot lets the parent ask again, and
//        whether the run was cancelled
// When: the end of the run's SDK session is decided
// Then: only a natural Done of such a child that was not cancelled keeps the session's copy
#[test]
fn only_a_natural_uncancelled_done_of_a_followup_child_keeps_its_copy() {
    assert_eq!(
        sdk_run_end(AgentRunPhase::Done, None, true, false),
        SdkRunEnd::Finish
    );
    for (to, reason, followup, cancelled) in [
        (AgentRunPhase::Done, None, false, false),
        (AgentRunPhase::Done, None, true, true),
        (AgentRunPhase::Done, Some("escalated"), true, false),
        (AgentRunPhase::Error, None, true, false),
        (
            AgentRunPhase::Error,
            Some(event_bus::CANCELLED_REASON),
            true,
            false,
        ),
        (AgentRunPhase::Stopped, None, true, false),
    ] {
        assert_eq!(
            sdk_run_end(to, reason, followup, cancelled),
            SdkRunEnd::Release,
            "{to:?} {reason:?} followup={followup} cancelled={cancelled}"
        );
    }
}

// Given: a child that finished naturally, and then a Stop, a Cancel, or a Cancel that a later Stop
//        overwrote in the run's signal (the publication flag is the only trace left of it)
// When: the end is decided for the already published Done, and the cancelled Done runs are listed
// Then: a Stop alone keeps the copy and lists nothing; a cancellation, whichever signal is left,
//       releases it and lists the child, but only for the execution that was cancelled
#[tokio::test]
async fn a_cancellation_a_stop_overwrote_still_ends_the_kept_copy() {
    for (cancel, stop) in [(false, true), (true, false), (true, true)] {
        let runtime = runtime_with(None);
        let (parent, child) = finished_child(&runtime).await;
        let execution = execution_of(&runtime, child);
        if cancel {
            runtime.cancel(child).unwrap();
        }
        if stop {
            runtime.stop(child, crate::StopScope::SelfOnly).unwrap();
        }
        let cancelled = cancel;
        let signal_cancel = cancel && !stop;
        assert_eq!(
            matches!(*execution.cancel_tx.borrow(), RunInterrupt::Cancel),
            signal_cancel,
            "cancel={cancel} stop={stop}"
        );

        let runs = lock_runs(&runtime.shared.runs);
        let entry = runs.get(&child).unwrap();
        assert_eq!(*entry.phase_rx.borrow(), AgentRunPhase::Done);
        assert_eq!(continuation_cancelled(entry), signal_cancel);
        assert_eq!(
            followup_cancelled(entry),
            cancelled,
            "cancel={cancel} stop={stop}"
        );
        assert_eq!(
            sdk_run_end(AgentRunPhase::Done, None, true, followup_cancelled(entry)),
            if cancelled {
                SdkRunEnd::Release
            } else {
                SdkRunEnd::Finish
            }
        );
        let listed =
            cancellation::cancelled_done_targets([child], &runs, std::slice::from_ref(&execution));
        assert_eq!(listed, if cancelled { vec![child] } else { Vec::new() });
        // Another incarnation's execution is never the one that was cancelled.
        assert!(
            cancellation::cancelled_done_targets([child], &runs, &[ExecutionControl::new(true)])
                .is_empty()
        );
        // A run that is still live ends its own session when it ends.
        let parent_execution = Arc::clone(&runs.get(&parent).unwrap().execution);
        assert_ne!(
            *runs.get(&parent).unwrap().phase_rx.borrow(),
            AgentRunPhase::Done
        );
        assert!(
            cancellation::cancelled_done_targets([parent], &runs, &[parent_execution]).is_empty()
        );
    }
}

// Given: children that finished naturally with their terminal snapshot saved
// When: the follow-up eligibility is asked with the snapshot's receipt
// Then: a direct child's matching receipt is eligible; another snapshot's receipt, a root run and
//       a run with no store are not; the saved-history rule accepts a restorable record and an
//       ownership-only one and refuses the rest
#[tokio::test]
async fn a_child_is_eligible_only_with_its_own_saved_snapshot_and_a_restorable_history() {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("followup.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let store = crate::RunStore::open(&config, storage.handle()).unwrap();
    let runtime = runtime_with(Some(store));
    let store = runtime.shared.run_store.get().unwrap();
    let (_parent, child) = finished_child(&runtime).await;
    let root = runtime.delegate_background(Role::Worker, "root".into(), RunConfig::default());
    assert_eq!(runtime.wait(root).await.unwrap(), AgentRunPhase::Done);

    let (record, receipt) = saved_receipt(store, child);
    assert!(runtime.sdk_followup_eligible(child, &receipt));
    let mut replaced = receipt.clone();
    replaced.sha256 = "0".repeat(64);
    assert!(!runtime.sdk_followup_eligible(child, &replaced));
    let (_, root_receipt) = saved_receipt(store, root);
    assert!(
        !runtime.sdk_followup_eligible(root, &root_receipt),
        "a root run has no parent to ask it again"
    );
    assert!(!runtime_with(None).sdk_followup_eligible(child, &receipt));

    let descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    assert_eq!(saved_child_history_restorable(true, &descriptor), Ok(()));
    let mut unrestorable = descriptor.clone();
    unrestorable.restorable = false;
    unrestorable.non_restorable_reason = Some("no".into());
    assert_eq!(
        saved_child_history_restorable(true, &unrestorable),
        Err("no".to_owned())
    );
    assert_eq!(
        saved_child_history_restorable(false, &descriptor),
        Err("実行設定".to_owned()),
        "a record that is not restorable"
    );
    unrestorable.non_restorable_reason = Some(OWNERSHIP_ONLY_UNRESTORABLE_REASON.into());
    assert_eq!(saved_child_history_restorable(false, &unrestorable), Ok(()));
}

// Given: a child that finishes naturally: with nothing failing, with only the intent write after
//        its terminal snapshot hitting a full disk, and with the snapshot itself hitting one
// When: its end is published
// Then: only the fully saved end is a follow-up; after the failed intent write the saved
//       snapshot is eligible for one, and the end still counts as unsaved
#[tokio::test]
async fn only_a_fully_saved_child_end_is_published_as_a_follow_up() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        None,
        Intent,
        Snapshot,
    }
    for (fault, published) in [
        (Fault::None, TerminalSnapshot::Followup),
        (Fault::Intent, TerminalSnapshot::Unsaved),
        (Fault::Snapshot, TerminalSnapshot::Unsaved),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("followup.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let store = crate::RunStore::open(&config, storage.handle()).unwrap();
        // Installed before the child exists, so matched by being a child.
        match fault {
            Fault::None => {}
            Fault::Intent => fail_terminal_intent(
                &config.db_path,
                "json_extract(NEW.payload, '$.parent_run_id') IS NOT NULL",
            ),
            Fault::Snapshot => {
                fail_terminal_snapshot(&config.db_path, "NEW.parent_run_id IS NOT NULL")
            }
        }
        let runtime = runtime_with(Some(store));
        let (_parent, child) = finished_child(&runtime).await;

        assert_eq!(
            runtime.terminal_snapshots_of(child),
            [published],
            "{fault:?}"
        );
        if fault == Fault::Intent {
            let store = runtime.shared.run_store.get().unwrap();
            let (record, receipt) = saved_receipt(store, child);
            assert_eq!(record.terminal_phase, "Done");
            assert!(runtime.sdk_followup_eligible(child, &receipt));
        }
    }
}

// Given: a conversation that holds a credential-shaped value (assembled here, never a real one)
//        and one that does not
// When: the saved history is asked whether saving it redacts anything
// Then: the first is, anywhere in a message, and the second is not
#[test]
fn a_history_that_saving_would_redact_does_not_match_its_sdk_copy() {
    let message = |text: &str| providers::Message {
        role: providers::Role::Assistant,
        content: vec![providers::ContentBlock::Text { text: text.into() }],
    };
    let credential = format!("{}_{}", "ghp", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    assert!(!crate::restore::saved_history_is_redacted(&[message(
        "an ordinary answer"
    )]));
    assert!(crate::restore::saved_history_is_redacted(&[
        message("an ordinary answer"),
        message(&format!("the key is {credential}")),
    ]));
}
