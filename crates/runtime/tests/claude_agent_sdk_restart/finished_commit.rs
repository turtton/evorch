//! A finished SDK root's continuation whose new checkpoint is committed but whose host record of
//! it is not: the one state in which the boundary was started, the host may have committed it,
//! and the new session never took the run over. The real routing factory, runtime and agent loop
//! run against the pinned bundle and the offline loopback mock; the commit is real and only the
//! intent save that follows it is failed, through the runtime's test seam.
use super::*;
use claude_agent_sdk_support::no_boundary::stored_checkpoints as stored_checkpoint_list;

fn intent_json(rig: &Rig) -> Vec<u8> {
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    std::fs::read(dir.join("intent.json")).expect("the mark is on disk")
}

async fn error_reason(events: &mut event_bus::EventReceiver, run: RunId) -> String {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && run_id == &run.to_string()
            && *to == AgentRunPhase::Error
        {
            return reason.clone().unwrap_or_default();
        }
    }
}

fn refused(result: Result<RunId, runtime::RuntimeError>) -> String {
    match result {
        Err(runtime::RuntimeError::RunRestoreFailed {
            reason: runtime::RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) => reason,
        other => panic!("expected a refused restore, got {other:?}"),
    }
}

// Given: a stopped SDK root whose old session is confirmed gone, and a fault armed to fail the
//        host's intent save right after the continuation's new checkpoint is committed
// When: its user sends a message (the checkpoint commits, the save fails, the run ends in
//       Error), the core restarts, and the user then sends a message, presses Continue, resumes
//       the run, and compacts it
// Then: the checkpoint is on disk and the staged mark with it; every entry is refused with the
//       reason that the boundary was started; the mark is byte for byte what it was, no
//       request reached the model, and no second checkpoint or session was made
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_checkpoint_that_never_reached_its_session_keeps_the_run_closed_to_every_entry()
{
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-finished-commit", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn_of(
        &rig,
        &mut events,
        run,
        &format!(r#"read it [call-tool:{READ}:{{"path":"a.txt"}}]"#),
    )
    .await;
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    sdk::wait_retired().await;
    let requests = rig.mock.requests().len();
    let checkpoints = stored_checkpoint_list(&rig, run).len();

    // What a crash right after the commit leaves: the failing save is the only one of the host's
    // own records that did not happen, and the terminal save of the failed run does not either.
    rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_terminal BEFORE UPDATE ON run_contexts \
             WHEN NEW.terminal_phase = 'Error' \
             BEGIN SELECT RAISE(ABORT, 'terminal save rejected'); END;",
        )
        .unwrap();
    rig.runtime
        .arm_save_fault_after_checkpoint_commit_for_tests(run, checkpoints + 1);
    rig.runtime
        .continue_goal(run, "carry on".into(), run_config())
        .unwrap();
    let reason = error_reason(&mut events, run).await;
    assert!(reason.contains("injected"), "the save failed: {reason}");
    rig.settle().await;
    rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db"))
        .unwrap()
        .execute_batch("DROP TRIGGER reject_terminal;")
        .unwrap();
    assert_eq!(
        stored_checkpoint_list(&rig, run).len(),
        checkpoints + 1,
        "the boundary's checkpoint is committed"
    );
    assert_eq!(
        rig.mock.requests().len(),
        requests,
        "the new session was never given a request"
    );
    let staged = intent_json(&rig);
    let mark: Value = serde_json::from_slice(&staged).unwrap();
    assert_eq!(mark["finished"]["stage"], "staged", "{mark}");
    assert!(
        rig.copy_of(run).is_none(),
        "no session took the run over: it holds no session record"
    );

    // The core restarts: nothing in memory is left, the mark and the committed checkpoint are.
    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let reason = refused(
        process
            .runtime
            .continue_goal(run, "again".into(), run_config()),
    );
    assert!(reason.contains("was started"), "{reason}");
    assert!(reason.contains("nothing was sent"), "{reason}");
    // The saved record is the commit's own (the run never reached a terminal save), so Continue
    // and a plain resume may be accepted as a restart of the run: the run then ends at once with
    // the same reason, before any session is started or request sent.
    let mut events = process.bus.subscribe();
    let pressed = process.runtime.resume_chat_observed(
        run,
        run_config(),
        process.runtime.observe_chat_resume(run).confirming_stop(),
    );
    let reason = match pressed {
        Err(_) => refused(pressed),
        Ok(_) => error_reason(&mut events, run).await,
    };
    assert!(reason.contains("was started"), "Continue: {reason}");
    let resumed = process.runtime.resume_chat(run, run_config());
    let reason = match resumed {
        Err(_) => refused(resumed),
        Ok(_) => error_reason(&mut events, run).await,
    };
    assert!(
        reason.contains("nothing was sent"),
        "a plain resume: {reason}"
    );
    let compacted = process
        .runtime
        .compact_saved_chat(run, runtime::RunConfig::default())
        .await;
    assert!(
        compacted.is_err(),
        "a recompaction is refused: {compacted:?}"
    );

    assert_eq!(intent_json(&rig), staged, "the mark is untouched");
    assert_eq!(
        stored_checkpoint_list(&rig, run).len(),
        checkpoints + 1,
        "no second summary was made"
    );
    assert_eq!(rig.mock.requests().len(), requests, "nothing was sent");
    assert!(rig.copy_of(run).is_none(), "no session was started");
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}
