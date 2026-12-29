//! The one explicit redo of a finished SDK root's continuation that was started (a staged mark)
//! and whose new session never took the run over: the user's Continue with an empty composer on
//! the root redoes it once from the host's own record. The interruptions are made by rejecting
//! the host's own writes in its database.
use super::finished_continuation::{
    CONTINUE_TEXT, FIRST_REQUEST_HEADING, continue_with, error_reason, intent_bytes, occurrences,
    press_continue_on, saved_blocks, stopped_chat, unanswered_root,
};
use super::*;
use claude_agent_sdk_support::finished_continuation::{Start, assert_continued};
use claude_agent_sdk_support::no_boundary::stored;
use std::sync::{Arc, Barrier};

fn sql(rig: &Rig, statements: &str) {
    rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db"))
        .unwrap()
        .execute_batch(statements)
        .unwrap();
}

/// The host cannot commit a checkpoint.
fn reject_commit(rig: &Rig) {
    sql(
        rig,
        "CREATE TRIGGER reject_commit_insert BEFORE INSERT ON run_contexts \
         WHEN NEW.checkpoints_json <> '[]' \
         BEGIN SELECT RAISE(ABORT, 'commit rejected'); END; \
         CREATE TRIGGER reject_commit_update BEFORE UPDATE ON run_contexts \
         WHEN NEW.checkpoints_json <> '[]' \
         BEGIN SELECT RAISE(ABORT, 'commit rejected'); END;",
    );
}

/// The host cannot save the end of a run that failed: what a crash leaves.
fn reject_terminal(rig: &Rig) {
    sql(
        rig,
        "CREATE TRIGGER reject_terminal BEFORE UPDATE ON run_contexts \
         WHEN OLD.terminal_phase = 'Checkpoint' AND NEW.terminal_phase = 'Error' \
         BEGIN SELECT RAISE(ABORT, 'terminal save rejected'); END;",
    );
}

fn accept_writes(rig: &Rig) {
    sql(
        rig,
        "DROP TRIGGER IF EXISTS reject_commit_insert; \
         DROP TRIGGER IF EXISTS reject_commit_update; \
         DROP TRIGGER IF EXISTS reject_terminal;",
    );
}

fn mark(rig: &Rig) -> Value {
    serde_json::from_slice(&intent_bytes(rig)).unwrap()
}

/// What a redo must not have changed while it is refused: the mark's bytes, the requests the
/// model got, the sessions launched and the saved checkpoints.
#[derive(Debug, PartialEq)]
struct Untouched {
    mark: Vec<u8>,
    requests: usize,
    launched: u64,
    checkpoints: usize,
}

impl Untouched {
    fn of(rig: &Rig, run: RunId) -> Self {
        Self {
            mark: intent_bytes(rig),
            requests: rig.mock.requests().len(),
            launched: rig.ledger.child_stats().registered,
            checkpoints: stored_checkpoints(rig, run).len(),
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

fn press(runtime: &runtime::AgentRuntime, run: RunId) -> Result<RunId, runtime::RuntimeError> {
    let observation = runtime.observe_chat_resume(run).confirming_stop();
    runtime.resume_chat_observed(run, run_config(), observation)
}

/// A stopped root whose continuation was started and interrupted before the commit, with the
/// end of the failed run saved (record "Error"), in the same core.
async fn interrupted_before_commit() -> (Rig, event_bus::EventReceiver, RunId, Start) {
    let (rig, _, run) = stopped_chat().await;
    let start = Start::of(&rig, run);
    let mut events = rig.bus.subscribe();
    reject_commit(&rig);
    continue_with(&rig, run, "carry on").unwrap();
    error_reason(&mut events, run).await;
    rig.settle().await;
    accept_writes(&rig);
    assert_eq!(stored(&rig, run).terminal_phase, "Error");
    assert_eq!(mark(&rig)["finished"]["stage"], "staged");
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints);
    assert_eq!(rig.mock.requests().len(), start.before);
    (rig, events, run, start)
}

/// B carries the input once and the mark of a possible duplicate once, and the full cache gate
/// of a continuation holds.
async fn assert_redone(
    rig: &Rig,
    runtime: &runtime::AgentRuntime,
    events: &mut event_bus::EventReceiver,
    run: RunId,
    start: &Start,
) {
    until_phase(events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(rig, runtime, events, run, start, true).await;
    assert_eq!(occurrences(&texts, "carry on"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "結果不明"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "again"), 0, "{texts:?}");
}

// Given: a stopped SDK root whose continuation is interrupted before its checkpoint is committed,
//        and whose failed end cannot be saved either (the record stays "Checkpoint", as after a
//        crash)
// When: the core restarts, its user sends a message, and then presses Continue twice
// Then: the message is refused; the first Continue ends in Error saying that nothing was done
//       and that one more Continue redoes it, having started and sent nothing and changed
//       nothing; the second redoes the continuation once, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_before_the_commit_takes_two_continues_and_is_redone_once() {
    let (rig, _, run) = stopped_chat().await;
    let start = Start::of(&rig, run);
    let mut events = rig.bus.subscribe();
    reject_commit(&rig);
    reject_terminal(&rig);
    continue_with(&rig, run, "carry on").unwrap();
    error_reason(&mut events, run).await;
    rig.settle().await;
    assert_eq!(stored(&rig, run).terminal_phase, "Checkpoint");
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints);
    assert_eq!(mark(&rig)["finished"]["stage"], "staged");
    assert!(rig.copy_of(run).is_none(), "no session holds the run");
    assert_eq!(rig.mock.requests().len(), start.before);
    accept_writes(&rig);

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    let untouched = Untouched::of(&rig, run);
    let reason = refused(
        process
            .runtime
            .continue_goal(run, "again".into(), run_config()),
    );
    assert!(reason.contains("nothing was sent"), "{reason}");
    assert_eq!(Untouched::of(&rig, run), untouched);

    press(&process.runtime, run).expect("the first Continue is taken");
    let reason = error_reason(&mut events, run).await;
    assert!(reason.contains("Nothing was done"), "{reason}");
    assert!(reason.contains("once more"), "{reason}");
    assert!(!reason.contains("cannot be read"), "{reason}");
    rig.settle().await;
    assert!(rig.copy_of(run).is_none());
    assert_eq!(Untouched::of(&rig, run), untouched);

    press_continue_on(&process.runtime, run);
    assert_redone(&rig, &process.runtime, &mut events, run, &start).await;
}

// Given: the same interruption, with the end of the failed run saved (record "Error")
// When: its user presses Continue once, in the same core
// Then: the continuation is redone once
#[tokio::test(flavor = "multi_thread")]
async fn an_in_core_failure_before_the_commit_is_redone_by_one_continue() {
    let (rig, mut events, run, start) = interrupted_before_commit().await;

    press_continue_on(&rig.runtime, run);

    assert_redone(&rig, &rig.runtime, &mut events, run, &start).await;
}

// Given: a root whose first SDK request got no answer, and whose continuation is interrupted
//        before its checkpoint is committed
// When: its user presses Continue
// Then: the continuation is redone once as the one of an unanswered first request: the goal and
//       the input once each after that one notice and no other, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn an_unanswered_first_request_interrupted_before_the_commit_is_redone_once() {
    let (rig, _, run) = unanswered_root().await;
    let start = Start::of(&rig, run);
    let mut events = rig.bus.subscribe();
    reject_commit(&rig);
    continue_with(&rig, run, "carry on").unwrap();
    error_reason(&mut events, run).await;
    rig.settle().await;
    accept_writes(&rig);
    assert_eq!(mark(&rig)["finished"]["stage"], "staged");
    assert_eq!(stored_checkpoints(&rig, run).len(), 0);
    assert_eq!(rig.mock.requests().len(), start.before);

    press_continue_on(&rig.runtime, run);

    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    assert_eq!(occurrences(&texts, GOAL), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "carry on"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, FIRST_REQUEST_HEADING), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "## 直前の要求"), 0, "{texts:?}");
}

/// Every recorded process of the old session still runs.
struct Alive(std::collections::HashMap<u32, u64>);

impl Alive {
    fn of(rig: &Rig) -> Self {
        let [dir] = rig.run_dirs().try_into().expect("one run dir");
        let launch: Value =
            serde_json::from_slice(&std::fs::read(dir.join("launch.json")).unwrap()).unwrap();
        let mut recorded = std::collections::HashMap::new();
        fn walk(value: &Value, out: &mut std::collections::HashMap<u32, u64>) {
            match value {
                Value::Object(map) => {
                    if let (Some(pid), Some(start)) = (
                        map.get("pid").and_then(Value::as_u64),
                        map.get("start").and_then(Value::as_u64),
                    ) {
                        out.insert(u32::try_from(pid).unwrap(), start);
                    }
                    map.values().for_each(|inner| walk(inner, out));
                }
                Value::Array(items) => items.iter().for_each(|inner| walk(inner, out)),
                _ => {}
            }
        }
        walk(&launch, &mut recorded);
        assert!(!recorded.is_empty(), "{launch}");
        Self(recorded)
    }
}

impl sdk::ProcSource for Alive {
    fn pids(&self) -> Result<Vec<u32>, String> {
        Ok(self.0.keys().copied().collect())
    }

    fn stat(&self, pid: u32) -> Result<Option<sdk::ProcStat>, String> {
        Ok(self.0.get(&pid).map(|start| sdk::ProcStat {
            state: 'S',
            ppid: 1,
            pgid: pid,
            sid: pid,
            start: *start,
        }))
    }

    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        Ok(self.0.get(&pid).map(|_| vec![pid]))
    }
}

// Given: an interrupted continuation, and a process table that shows the old session running
// When: its user presses Continue, sends a message, restarts the core, and sends another
// Then: the redo is refused for the unconfirmed stop, with guidance that says the record is
//       unchanged and to press Continue (not to send a message); the mark is byte for byte what
//       it was and no message redoes it; once the old processes are gone a Continue redoes it
#[tokio::test(flavor = "multi_thread")]
async fn a_redo_refused_for_a_running_old_tree_keeps_the_mark_and_no_message_redoes_it() {
    let (rig, mut events, run, start) = interrupted_before_commit().await;
    let marked = intent_bytes(&rig);
    sdk::observe_stages_with_proc_source_for_tests(Some((
        run.to_string(),
        Arc::new(Alive::of(&rig)),
    )));

    press(&rig.runtime, run).expect("the Continue is taken");
    let reason = error_reason(&mut events, run).await;
    assert!(reason.contains(sdk::STOP_UNCONFIRMED_TAG), "{reason}");
    assert!(reason.contains("unchanged"), "{reason}");
    assert!(
        reason.contains("press Continue with an empty composer on the root"),
        "{reason}"
    );
    assert!(!reason.contains("send a message again"), "{reason}");
    rig.settle().await;
    assert_eq!(intent_bytes(&rig), marked);
    let reason = refused(continue_with(&rig, run, "again"));
    assert!(reason.contains("nothing was sent"), "{reason}");

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    let reason = refused(
        process
            .runtime
            .continue_goal(run, "again".into(), run_config()),
    );
    assert!(reason.contains("nothing was sent"), "{reason}");
    assert_eq!(intent_bytes(&rig), marked);
    assert_eq!(rig.mock.requests().len(), start.before);

    sdk::observe_stages_with_proc_source_for_tests(None);
    press_continue_on(&process.runtime, run);
    assert_redone(&rig, &process.runtime, &mut events, run, &start).await;
}

// Given: an interrupted continuation
// When: four Continues are pressed at once
// Then: exactly one session is launched for it (as many as one redo alone launches), and one
//       request and one checkpoint are added
#[tokio::test(flavor = "multi_thread")]
async fn racing_continues_launch_exactly_one_session() {
    let one = {
        let (rig, mut events, run, _) = interrupted_before_commit().await;
        let launched = rig.ledger.child_stats().registered;
        press_continue_on(&rig.runtime, run);
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
        let one = rig.ledger.child_stats().registered - launched;
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut events, run, AgentRunPhase::Stopped).await;
        rig.settle().await;
        sdk::wait_retired().await;
        one
    };
    let (rig, mut events, run, start) = interrupted_before_commit().await;
    let launched = rig.ledger.child_stats().registered;
    let barrier = Barrier::new(4);
    let handle = tokio::runtime::Handle::current();

    let accepted = std::thread::scope(|scope| {
        let presses: Vec<_> = (0..4)
            .map(|_| {
                let observation = rig.runtime.observe_chat_resume(run).confirming_stop();
                let (barrier, handle, rig) = (&barrier, handle.clone(), &rig);
                scope.spawn(move || {
                    let _entered = handle.enter();
                    barrier.wait();
                    rig.runtime
                        .resume_chat_observed(run, run_config(), observation)
                        .is_ok()
                })
            })
            .collect();
        presses
            .into_iter()
            .map(|press| press.join().unwrap())
            .filter(|accepted| *accepted)
            .count()
    });
    assert!(accepted >= 1, "one Continue is taken");

    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(rig.ledger.child_stats().registered - launched, one);
    assert_eq!(rig.mock.requests().len(), start.before + 1);
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints + 1);
}

// Given: an interrupted continuation whose redo is interrupted too
// When: the core restarts and its user sends a message and presses Continue twice
// Then: the redo is never redone: every entry is refused, nothing is started or sent and the
//       mark is byte for byte what the redo left
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_redo_is_never_redone_again() {
    let (rig, mut events, run, start) = interrupted_before_commit().await;
    reject_commit(&rig);
    reject_terminal(&rig);
    press(&rig.runtime, run).expect("the Continue is taken");
    error_reason(&mut events, run).await;
    rig.settle().await;
    assert_eq!(mark(&rig)["finished"]["stage"], "staged");
    assert!(
        mark(&rig)["finished"]["redo_of"].is_string(),
        "{}",
        mark(&rig)
    );
    assert_eq!(stored(&rig, run).terminal_phase, "Checkpoint");
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints);
    assert_eq!(rig.mock.requests().len(), start.before);
    accept_writes(&rig);

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    let untouched = Untouched::of(&rig, run);
    let spent = |reason: &str| {
        assert!(reason.contains("already started again once"), "{reason}");
        assert!(reason.contains("nothing was sent"), "{reason}");
        assert!(
            !reason.to_lowercase().contains("press continue"),
            "{reason}"
        );
    };
    spent(&refused(process.runtime.continue_goal(
        run,
        "again".into(),
        run_config(),
    )));
    press(&process.runtime, run).expect("the record is not finished: the Continue is taken");
    spent(&error_reason(&mut events, run).await);
    rig.settle().await;
    spent(&refused(press(&process.runtime, run)));
    assert_eq!(Untouched::of(&rig, run), untouched);
}

// Given: a stopped SDK root holding a staged mark whose input its history does not hold
// When: its user presses Continue
// Then: the redo is refused and the mark is left as it was
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_mark_that_does_not_match_the_history_is_refused_and_left_as_it_was() {
    let (rig, _, run) = stopped_chat().await;
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    std::fs::create_dir_all(&dir).unwrap();
    sdk::write_finished_mark_for_tests(
        &run.to_string(),
        Some(("boundary-planted", "ckpt-planted")),
        sdk::AcceptedInput {
            prompt_id: "prompt-planted".into(),
            position: 3,
            text_digest: sdk::AcceptedInput::digest_of("carry on"),
        },
    )
    .unwrap();
    let untouched = Untouched::of(&rig, run);

    let reason = refused(continue_with(&rig, run, "carry on"));
    assert!(reason.contains("was started"), "{reason}");
    assert!(reason.contains("nothing was sent"), "{reason}");
    let reason = refused(press(&rig.runtime, run));
    assert!(reason.contains("nothing was sent"), "{reason}");
    let reason = refused(rig.runtime.resume_chat(run, run_config()));
    assert!(reason.contains("was started"), "a plain resume: {reason}");
    assert_eq!(Untouched::of(&rig, run), untouched);
}

// Given: an interrupted continuation whose boundary record names another history than the one
//        the host holds
// When: its user presses Continue
// Then: the redo is refused by that proof, before anything is launched or written
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_mark_whose_boundary_proof_fails_is_refused_and_left_as_it_was() {
    let (rig, mut events, run, _) = interrupted_before_commit().await;
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    let mut forged = mark(&rig);
    forged["key"]["before_digest"] = json!("0".repeat(64));
    std::fs::write(
        dir.join("intent.json"),
        serde_json::to_vec_pretty(&forged).unwrap(),
    )
    .unwrap();
    let untouched = Untouched::of(&rig, run);

    press(&rig.runtime, run).expect("the Continue is taken");
    let reason = error_reason(&mut events, run).await;
    assert!(reason.contains("does not match the history"), "{reason}");
    rig.settle().await;
    assert_eq!(Untouched::of(&rig, run), untouched);
}

// Given: a stopped SDK root whose continuation a Continue started, interrupted before its
//        checkpoint is committed
// When: its user presses Continue again
// Then: it is redone once from the same fixed input, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_boundary_a_continue_started_is_redone_once_by_a_continue() {
    let (rig, _, run) = stopped_chat().await;
    let start = Start::of(&rig, run);
    let mut events = rig.bus.subscribe();
    reject_commit(&rig);
    press(&rig.runtime, run).expect("the Continue is taken");
    error_reason(&mut events, run).await;
    rig.settle().await;
    accept_writes(&rig);
    assert_eq!(mark(&rig)["finished"]["stage"], "staged");
    let prompt = mark(&rig)["finished"]["input"]["prompt_id"].clone();
    assert!(
        prompt.as_str().unwrap().starts_with("continue-input:"),
        "{prompt}"
    );
    assert_eq!(rig.mock.requests().len(), start.before);

    press_continue_on(&rig.runtime, run);

    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "結果不明"), 1, "{texts:?}");
}
