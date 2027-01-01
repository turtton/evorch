//! The non-human recovery allowance in the loop (ADR 0048): which summaries use it up, what
//! gives it back and what a saved record says of it. The point that refuses on it is covered
//! beside the restart summaries (`tools_waiting/tests.rs`).

use super::continuity_tests::stored_fixture_in;
use super::*;
use crate::compaction::CompactionError;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use event_bus::CompactionReason;
use providers::{Message, Role as MessageRole};
use serde_json::json;

type Fixture = (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
);

async fn fixture() -> Fixture {
    stored_fixture_in("sdk-budget.db", false).await
}

fn record(runtime: &crate::AgentRuntime, run: RunId) -> storage::RunContextRecord {
    runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(run)
        .unwrap()
        .unwrap()
}

/// Whether the saved record of `run` holds the allowance as used.
fn saved_used(runtime: &crate::AgentRuntime, run: RunId) -> bool {
    let record = record(runtime, run);
    let descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    // A history with an unfinished call is not restored at all.
    if let Ok(restored) = RestoredState::from_record(&record) {
        assert_eq!(
            restored.sdk_unattended_boundary,
            descriptor.sdk_unattended_boundary
        );
    }
    descriptor.sdk_unattended_boundary
}

/// A compaction of the loop, made as the summary of a restarted or finished run when
/// `restart_summary` is set.
async fn summarize(state: &mut LoopState, restart_summary: bool) -> Result<(), CompactionError> {
    state.compaction.restart_summary = restart_summary;
    let result = crate::compaction::compact_now(state, CompactionReason::Manual).await;
    state.compaction.restart_summary = false;
    result.map(|_| ())
}

// Given: a run with its allowance unused or used, and what restored it started by its user or not
// When: its history is replaced by a restart's summary, or by an ordinary compaction
// Then: only a restart summary its user did not start uses the allowance up; none gives it back,
//       and the snapshot that holds the checkpoint says the same
#[tokio::test]
async fn only_a_restart_summary_its_user_did_not_start_uses_the_allowance_up() {
    for (restart_summary, user_origin, before, after) in [
        (true, false, false, true),
        // A second restart activation: nothing is refused here, and it stays used.
        (true, false, true, true),
        (true, true, false, false),
        (true, true, true, true),
        (false, false, false, false),
        (false, false, true, true),
    ] {
        let case = format!("summary {restart_summary}, user {user_origin}, used {before}");
        let (_dir, _storage, runtime, mut state) = fixture().await;
        state.sdk_unattended_boundary = before;
        state.sdk_user_origin = user_origin;

        summarize(&mut state, restart_summary).await.unwrap();

        assert_eq!(state.context.checkpoints().len(), 1, "{case}");
        assert_eq!(state.sdk_unattended_boundary, after, "{case}");
        let run = state.caller_run_id();
        assert_eq!(saved_used(&runtime, run), after, "{case}");
        runtime.cancel(run).unwrap();
    }
}

// Given: a run whose role chain moved to another member
// When: the switch replaces its history
// Then: nothing of the allowance is used
#[tokio::test]
async fn a_member_switch_uses_nothing() {
    let (_dir, _storage, runtime, mut state) = fixture().await;
    crate::compaction::prepare_model_switch(&mut state, "codex/other", true, None)
        .await
        .unwrap();
    let run = state.caller_run_id();
    assert!(!state.sdk_unattended_boundary);
    assert!(!saved_used(&runtime, run));
    runtime.cancel(run).unwrap();
}

// Given: a restart summary whose checkpoint the store refuses to write
// When: it fails
// Then: the allowance is as it was before, used or not, and no snapshot moved
#[tokio::test]
async fn a_summary_that_was_never_committed_gives_the_allowance_back() {
    for before in [false, true] {
        let (dir, _storage, runtime, mut state) = fixture().await;
        state.sdk_unattended_boundary = before;
        let run = state.caller_run_id();
        rusqlite::Connection::open(dir.path().join("sdk-budget.db"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_checkpoint BEFORE INSERT ON run_contexts BEGIN SELECT RAISE(ABORT, 'checkpoint write rejected'); END;
                 CREATE TRIGGER reject_update BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(ABORT, 'checkpoint write rejected'); END;",
            )
            .unwrap();
        let revision = state.context.snapshot_revision.get();

        let error = summarize(&mut state, true).await.unwrap_err();

        assert!(
            matches!(error, CompactionError::PrepareFailed(_)),
            "{error}"
        );
        assert_eq!(state.context.snapshot_revision.get(), revision);
        assert!(state.context.checkpoints().is_empty());
        assert_eq!(state.sdk_unattended_boundary, before);
        runtime.cancel(run).unwrap();
    }
}

// Given: a restart summary whose checkpoint is committed and whose restart intent then cannot be
//        saved
// When: it fails
// Then: the allowance it used stays used, here and in the committed snapshot
#[tokio::test]
async fn a_failure_after_the_commit_keeps_the_allowance_used() {
    let (_dir, _storage, runtime, mut state) = fixture().await;
    let run = state.caller_run_id();
    runtime.shared.quiesce.adopt(
        [crate::quiesce::ResumeIntent {
            version: 1,
            run_id: run,
            incarnation: state.task.publication.incarnation(),
            parent_run_id: None,
            role: "orchestrator".into(),
            wait: crate::quiesce::ResumeWait::SafePoint,
            initial_input: None,
            inputs: Vec::new(),
            active: true,
            replay_secret_detected: false,
            resume_requested: false,
            stop_reason: None,
            checkpoint: None,
            snapshot: None,
            tool_intent: Vec::new(),
            provider_input: None,
            boundary_pending: false,
            responses_replay: Default::default(),
            compactions: Vec::new(),
            route_pins: Vec::new(),
        }],
        false,
    );
    runtime
        .shared
        .quiesce
        .arm_save_fault_after_checkpoint_commit(run, 1);

    let error = summarize(&mut state, true).await.unwrap_err();

    assert!(error.to_string().contains("injected"), "{error}");
    assert!(state.context.checkpoints().is_empty(), "not installed");
    assert!(state.sdk_unattended_boundary);
    assert!(saved_used(&runtime, run));
    runtime.cancel(run).unwrap();
}

// Given: a run whose allowance is used
// When: an internal notice, then a message of its user enters its context
// Then: only the user's message gives the allowance back
#[tokio::test]
async fn only_new_input_of_the_user_gives_the_allowance_back() {
    let (_dir, _storage, runtime, mut state) = fixture().await;
    let run = state.caller_run_id();
    for (what, trusted, prompt_id, used) in [
        ("a notice", false, None, true),
        ("a delivery with an ID", false, Some("notice-1"), true),
        ("a host line with no ID", true, None, true),
        ("a message of the user", true, Some("prompt-1"), false),
    ] {
        state.sdk_unattended_boundary = true;
        assert!(state.take_user_input((
            what.into(),
            trusted,
            prompt_id.map(str::to_owned),
            0,
            crate::ModelPreferenceUpdate::Keep,
        )));
        assert_eq!(state.sdk_unattended_boundary, used, "{what}");
    }
    runtime.cancel(run).unwrap();
}

fn assistant(content: Vec<ContentBlock>) -> Message {
    Message {
        role: MessageRole::Assistant,
        content,
    }
}

fn call(id: &str, name: &str) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: json!({"result": "all done"}),
    }
}

/// A summary's checkpoint over what the fixture's history holds now.
fn checkpoint(state: &mut LoopState) {
    let end = state.context.messages.len();
    state.context.apply_checkpoint(crate::CompactionCheckpoint {
        id: "ckpt-summary".into(),
        summary: Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "summary".into(),
            }],
        },
        range: (0, end),
        protects_history: true,
        sdk_projection: None,
    });
}

/// The batch of a `finish` with `failed` as its outcome, and the final text the host adds.
fn push_finish(state: &mut LoopState, failed: bool) {
    state
        .context
        .push_assistant(assistant(vec![call("finish-1", "finish")]));
    state.context.push_tool_result(
        "finish-1",
        if failed {
            tools::ToolResult::error("not finished")
        } else {
            tools::ToolResult::success("finished")
        },
    );
    state
        .context
        .push_assistant(assistant(vec![ContentBlock::Text {
            text: "all done".into(),
        }]));
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Finished,
    FinishedBeforeTheSummary,
    FinishedWithNoSummary,
    FailedFinish,
    CallAfterTheFinish,
}

// Given: a run whose allowance is used, ending in each way
// When: its terminal snapshot is saved
// Then: only a Done record whose whole history ends in the run's own successful finish, made
//       after its latest checkpoint, gives the allowance back; what is saved proves the same
#[tokio::test]
async fn only_the_runs_own_finish_after_its_summary_gives_the_allowance_back() {
    for (end, phase, used) in [
        (End::Finished, AgentRunPhase::Done, false),
        (End::Finished, AgentRunPhase::Error, true),
        (End::Finished, AgentRunPhase::Stopped, true),
        (End::FinishedBeforeTheSummary, AgentRunPhase::Done, true),
        (End::FinishedWithNoSummary, AgentRunPhase::Done, true),
        (End::FailedFinish, AgentRunPhase::Done, true),
        (End::CallAfterTheFinish, AgentRunPhase::Done, true),
    ] {
        let case = format!("{end:?} {phase:?}");
        let (_dir, _storage, runtime, mut state) = fixture().await;
        let run = state.caller_run_id();
        match end {
            End::FinishedBeforeTheSummary => {
                push_finish(&mut state, false);
                checkpoint(&mut state);
            }
            End::FinishedWithNoSummary => push_finish(&mut state, false),
            _ => {
                checkpoint(&mut state);
                push_finish(&mut state, end == End::FailedFinish);
            }
        }
        if end == End::CallAfterTheFinish {
            state
                .context
                .push_assistant(assistant(vec![call("late", "read")]));
        }
        state.sdk_unattended_boundary = true;
        state.transition(AgentRunPhase::Running, None).unwrap();
        state.transition(phase, None).unwrap();

        crate::restore::persist_terminal_snapshot(&state, &[]).unwrap();

        assert_eq!(saved_used(&runtime, run), used, "{case}");
        if !used {
            let saved: Vec<Message> =
                serde_json::from_str(&record(&runtime, run).messages_json).unwrap();
            assert!(
                crate::sdk_finished::prove_finish_end(&saved, "Done").is_some(),
                "{case}: the saved history proves it too"
            );
        }
        runtime.cancel(run).unwrap();
    }
}

fn saved_mark(runtime: &crate::AgentRuntime, run: RunId) -> Option<Vec<String>> {
    let record = record(runtime, run);
    let descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json).unwrap();
    let restored = RestoredState::from_record(&record).unwrap();
    assert_eq!(
        restored.sdk_batch_return_unknown,
        descriptor.sdk_batch_return_unknown
    );
    descriptor.sdk_batch_return_unknown
}

// Given: a run that holds the mark of a batch continued without proof, with that batch the last
//        step of its history
// When: its history is saved: as it is, with a later input, with a checkpoint of it, after a
//       later reply, and once the mark is gone from memory
// Then: the mark is saved only while the run holds it and that batch is still the last step
#[tokio::test]
async fn an_unproven_batch_mark_is_saved_while_the_batch_is_the_last_step() {
    let (_dir, _storage, runtime, mut state) = fixture().await;
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![providers::ContentBlock::ToolUse {
            id: "call-1".into(),
            name: "read".into(),
            input: json!({}),
        }],
    });
    state
        .context
        .push_tool_result("call-1", tools::ToolResult::success("done"));
    let run = state.caller_run_id();
    let mark = Some(vec!["call-1".to_owned()]);
    state.sdk_batch_return_unknown = mark.clone();

    crate::restore::persist_checkpoint(&state).unwrap();
    assert_eq!(saved_mark(&runtime, run), mark);

    state.context.push_user("the parent's message");
    crate::restore::persist_checkpoint(&state).unwrap();
    assert_eq!(saved_mark(&runtime, run), mark);

    summarize(&mut state, false).await.unwrap();
    assert_eq!(state.context.checkpoints().len(), 1);
    assert_eq!(saved_mark(&runtime, run), mark);

    state.sdk_batch_return_unknown = None;
    crate::restore::persist_checkpoint(&state).unwrap();
    assert_eq!(saved_mark(&runtime, run), None);

    state.sdk_batch_return_unknown = mark;
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![providers::ContentBlock::Text {
            text: "answered".into(),
        }],
    });
    crate::restore::persist_checkpoint(&state).unwrap();
    assert_eq!(saved_mark(&runtime, run), None);
    runtime.cancel(run).unwrap();
}
