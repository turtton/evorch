//! #1907 PR1: an ordinary turn of a session with a confirmed SDK position is recorded durably
//! before it is written to the session. A core that stops with such a turn outstanding (a clean
//! retirement while the request is in flight) leaves a record that its successor never resumes
//! and never summarizes: the turn is not sent a second time, and no tool is run again.
//!
//! The transcript copy is put back to the bytes it held at the position the previous turn
//! confirmed, so that nothing about the copy says the turn reached the model (the CLI writes the
//! input to its transcript on receipt, which is what refused such a copy before); only the record
//! of the turn refuses.
use super::*;
use claude_agent_sdk_support::no_boundary::stored_messages;

const NEXT_QUESTION: &str = "the next question";

fn read_call() -> String {
    format!(r#"read it [call-tool:{READ}:{{"path":"a.txt"}}]"#)
}

fn continue_on(
    runtime: &runtime::AgentRuntime,
    run: RunId,
    text: &str,
) -> Result<RunId, runtime::RuntimeError> {
    runtime.continue_goal(run, text.to_owned(), run_config())
}

/// The core's clean retirement with a request in flight, through the product's own steps (the
/// capture missed its deadline, the runs are retired and joined, the SDK sessions are stopped and
/// released), then the wait for the old runs and their sessions to be gone. Expands in the caller so
/// that the guards the steps return live as long as the caller does.
macro_rules! retire_cleanly {
    ($runtime:expr, $rig:expr) => {
        let old = &$runtime;
        let attempt = old.begin_clean_stop().unwrap();
        old.interrupt_clean_stop(&attempt, tokio::time::Instant::now())
            .unwrap();
        let _capture = old.reserve_clean_stop_capture(&attempt).unwrap();
        old.retire_clean_stop(&attempt).unwrap();
        let stopping = sdk::begin_restart_stop();
        old.join_clean_stop_runs().await.unwrap();
        let budget = std::time::Duration::from_secs(24 * 60 * 60);
        let stop = stopping.finish(tokio::time::Instant::now() + budget).await;
        let _unconfirmed = stop
            .release_holders(std::time::Instant::now() + budget)
            .unwrap();
        $rig.settle().await;
    };
}

fn assert_binding_says_turn_in_flight(rig: &Rig, run: RunId) {
    let copy = rig.copy_of(run).expect("the run's record");
    let binding = binding_of(&copy);
    assert!(
        binding["in_flight"]["turn"].is_u64(),
        "the record says a turn was being sent: {binding}"
    );
}

/// What the successor does with the run: it is continued once and ends in an error that names the
/// turn of unknown outcome; nothing is sent, no tool runs, and once the run is collected another
/// message continues it in place from one host summary.
async fn assert_successor_refuses(
    rig: &Rig,
    run: RunId,
    sent_before: usize,
    executed_before: usize,
) {
    rig.restart_sdk_host();
    let next = rig.next_process(false);
    let mut events = next.bus.subscribe();
    let mut reasons = next.bus.subscribe();
    let mut audit = next.bus.subscribe();
    continue_on(&next.runtime, run, "again").expect("the record is held, the run is continued");
    until_phase_error(&mut events, run).await;
    let reason = error_reason(&reasons.drain_pending_snapshot());
    assert!(
        reason.contains("nothing says whether the model received it"),
        "{reason}"
    );
    rig.settle().await;
    assert_eq!(
        rig.mock.requests().len(),
        sent_before,
        "the turn was not sent a second time"
    );
    assert_eq!(rig.executed.count(), executed_before, "no tool ran again");
    let (seen, lag) = audit.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was missed");
    assert_eq!(started_calls(&seen), Vec::<String>::new());
    assert_eq!(sdk::live_sessions(), 0);

    let mut later = next.bus.subscribe();
    let continued = continue_on(&next.runtime, run, "once more");
    assert_continued_in_place(rig, &next, &mut later, run, continued, sent_before).await;
}

// Given: a run with a confirmed position whose next turn reached the upstream and is not answered
// When: the core is retired cleanly, the transcript copy is put back to the position the previous
// turn confirmed, and a core that takes over continues the run
// Then: the run ends in an error naming the turn of unknown outcome, the turn is not sent a
// second time, no tool runs again, and a later message continues the run from one host summary.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_in_flight_at_a_clean_retirement_is_not_sent_again_by_the_next_core() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-in-flight-retired", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn_of(&rig, &mut events, run, &read_call()).await;
    assert_eq!(rig.executed.count(), 1);
    let history = stored_messages(&rig, run);
    let sent_before = rig.mock.requests().len();
    assert_eq!(sent_before, 3);
    let transcript = transcript_of(&rig.copy_of(run).expect("the run's record"));
    let confirmed = std::fs::read(&transcript).unwrap();
    assert!(binding_of(&rig.copy_of(run).unwrap())["in_flight"].is_null());

    let in_flight = sent_before + 1;
    rig.mock.hold_response(in_flight);
    rig.runtime.send_message(run, NEXT_QUESTION.into()).unwrap();
    rig.mock.wait_requests(in_flight).await;
    assert_binding_says_turn_in_flight(&rig, run);
    retire_cleanly!(rig.runtime, rig);
    std::fs::write(&transcript, &confirmed).unwrap();
    assert_eq!(rig.mock.requests().len(), in_flight);

    assert_successor_refuses(&rig, run, in_flight, 1).await;
    assert_eq!(
        stored_messages(&rig, run)[..history.len()],
        history[..],
        "the saved history only grew"
    );
}

// Given: a core that took the run over after a clean stop, whose save of the record right after
// the session was opened fails, and whose next turn reached the upstream unanswered
// When: that core is retired cleanly, the copy is put back, and a third core continues the run
// Then: the turn is still recorded as in flight (it is written in full before the turn is sent,
// whatever the save at open did), so the third core refuses it and sends nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_after_a_failed_save_at_open_is_still_recorded_before_it_is_sent() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-in-flight-open-save", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn_of(&rig, &mut events, run, &read_call()).await;
    assert_eq!(rig.executed.count(), 1);
    let sent_before = rig.mock.requests().len();
    assert_eq!(sent_before, 3);
    let transcript = transcript_of(&rig.copy_of(run).expect("the run's record"));
    let confirmed = std::fs::read(&transcript).unwrap();
    // The first core stops while the run waits: its session is released with a record that names
    // no holder and no turn in flight.
    {
        retire_cleanly!(rig.runtime, rig);
    }
    assert!(binding_of(&rig.copy_of(run).unwrap())["in_flight"].is_null());

    rig.restart_sdk_host();
    let second = rig.next_process(false);
    sdk::fail_session_open_save_for_tests(true);
    let in_flight = sent_before + 1;
    rig.mock.hold_response(in_flight);
    continue_on(&second.runtime, run, NEXT_QUESTION).expect("the second core continues the run");
    rig.mock.wait_requests(in_flight).await;
    sdk::fail_session_open_save_for_tests(false);
    assert_binding_says_turn_in_flight(&rig, run);
    retire_cleanly!(second.runtime, rig);
    std::fs::write(&transcript, &confirmed).unwrap();
    assert_eq!(rig.mock.requests().len(), in_flight);

    assert_successor_refuses(&rig, run, in_flight, 1).await;
}

/// The heading of the notice a run recovered from an unanswered first request is given.
const FIRST_REQUEST_HEADING: &str = "## 最初の要求（結果不明・重複の可能性）";

// Given: a chat whose first request, the first of a fresh SDK session, reached the upstream and
// is not answered, so that the session has no confirmed position
// When: the core is retired cleanly and a core that takes over continues the run
// Then: the run ends in an error naming the turn of unknown outcome, the input is not sent a
// second time and no tool runs; a later message of the user continues the run once, from one host
// summary that carries each input once and marks them as possible duplicates.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_request_in_flight_of_a_fresh_session_is_not_sent_again_by_the_next_core() {
    let rig = Rig::start().await.with_storage();
    rig.mock.hold_response(1);
    let run = rig.chat("sdk-in-flight-first", "first question");
    rig.mock.wait_requests(1).await;
    let binding = binding_of(&rig.copy_of(run).expect("the run's record"));
    //PREMISE assert_eq!(binding["in_flight"]["turn"], 1, "{binding}");
    assert!(binding["sdk"].is_null(), "{binding}");
    retire_cleanly!(rig.runtime, rig);
    assert_eq!(rig.mock.requests().len(), 1);

    assert_successor_refuses(&rig, run, 1, 0).await;
    assert_eq!(rig.executed.count(), 0);
    let requests = rig.mock.requests();
    let text = host_first_input_texts(&requests[1]).join("\n");
    for needle in ["first question", "once more", FIRST_REQUEST_HEADING] {
        assert_eq!(text.matches(needle).count(), 1, "{needle} once: {text}");
    }
}

// Given: a fresh run whose record of the first turn cannot be made
// When: its chat starts
// Then: nothing is sent and the run ends in an error saying so
#[tokio::test(flavor = "multi_thread")]
async fn a_first_turn_that_cannot_be_recorded_is_not_sent() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let mut reasons = rig.bus.subscribe();
    sdk::fail_request_record_for_tests(true);
    let run = rig.chat("sdk-in-flight-first-unrecorded", "first question");
    until_phase_error(&mut events, run).await;
    sdk::fail_request_record_for_tests(false);
    let reason = error_reason(&reasons.drain_pending_snapshot());
    assert!(
        reason.contains("could not record that its turn is about to be sent, so nothing was sent"),
        "{reason}"
    );
    rig.settle().await;
    assert!(rig.mock.requests().is_empty());
}

// Given: a fresh run
// When: its first request is answered
// Then: the record holds the confirmed position and no turn in flight
#[tokio::test(flavor = "multi_thread")]
async fn the_answer_to_a_first_request_clears_the_record_of_its_turn() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-in-flight-first-answered", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let binding = binding_of(&rig.copy_of(run).expect("the run's record"));
    assert!(binding["in_flight"].is_null(), "{binding}");
    assert!(binding["sdk"].is_object(), "{binding}");
    rig.runtime.cancel(run).unwrap();
    rig.runtime.wait(run).await.unwrap();
    rig.settle().await;
}
