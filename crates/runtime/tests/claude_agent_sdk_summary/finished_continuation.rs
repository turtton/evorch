//! A root run that finished (Done, Error or Stopped) after the Claude Agent SDK backend answered
//! it is continued in place by a message of its user: one host summary starts a new SDK session
//! of the same run. The real routing factory, runtime and agent loop run against the pinned
//! bundle in the product sandbox and the offline loopback mock, whose cache is derived from the
//! input it receives. No test here waits on a clock: each one waits for an event.
use super::*;
use claude_agent_sdk_support::finished_continuation::{Start, assert_continued};
use claude_agent_sdk_support::no_boundary::stored;
use runtime::budget_tracker::{BudgetSettings, ResourceLimit};
use runtime::{Role, RuntimeError, StopScope};

pub(super) fn continue_with(rig: &Rig, run: RunId, text: &str) -> Result<RunId, RuntimeError> {
    rig.runtime.continue_goal(run, text.into(), run_config())
}

/// The root chat run, answered once with a tool call, then stopped and fully released.
pub(super) async fn stopped_chat() -> (Rig, event_bus::EventReceiver, RunId) {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-finished", GOAL);
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn(&rig, &mut events, run, &read_a()).await;
    rig.runtime.stop(run, StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    sdk::wait_retired().await;
    (rig, events, run)
}

fn read_a() -> String {
    format!(r#"read it [call-tool:{READ}:{{"path":"a.txt"}}]"#)
}

/// A root chat whose run budget ends it on its second tool call in Error
/// (BudgetExhausted) after the SDK answered it.
fn chat_with_two_calls(rig: &Rig) -> RunId {
    rig.runtime
        .delegate_chat(
            "sdk-finished",
            Role::Worker,
            GOAL.to_owned(),
            runtime::RunConfig {
                budget: BudgetSettings {
                    max_tool_calls: ResourceLimit::Bounded(2),
                    ..Default::default()
                },
                ..run_config()
            },
        )
        .expect("the chat starts")
}

/// Keeps the unknown-outcome case under the shared boundary, MCP-catalog and follow-up cache gate.
pub(super) async fn continue_after_unknown(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    run: RunId,
    input: &str,
) -> Vec<String> {
    let start = Start::of(rig, run);
    continue_with(rig, run, input).expect("the explicit input continues");
    until_phase(events, run, AgentRunPhase::Waiting).await;
    assert_continued(rig, &rig.runtime, events, run, &start, true).await
}

// Given: a root chat the SDK answered, that was stopped and whose old session is gone
// When: its user sends it a message
// Then: the run continues in place: one host summary starts a new session whose first request
//       (B) carries the goal, the checkpoint with the recorded call and the message, as one user
//       input; the host proved the turn complete, so no notice of a possible duplicate rides
//       with it; and the next normal turn reuses B's input
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_sdk_root_continues_in_a_new_session_from_one_host_summary() {
    let (rig, mut events, run) = stopped_chat().await;
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "carry on").unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;

    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, false).await;
    let [text] = texts.as_slice() else {
        panic!("one host text expected: {texts:?}");
    };
    let checkpoint = format!("ckpt-{run}-0");
    assert!(text.starts_with(&format!("{GOAL}\n\n[COMPACTION CHECKPOINT {checkpoint}]\n")));
    assert!(text.contains("結果=completed 対象={\"path\":\"a.txt\"}"));
    assert!(
        text.ends_with("> contents of a.txt\n\n\ncarry on"),
        "{text}"
    );
    assert!(!text.contains("結果不明"), "the last request was settled");
}

// Given: a root run the SDK answered that ended Done
// When: its user sends it a message
// Then: it continues in place from one host summary; the Done end proves the turn complete, so
//       the input carries no notice of a possible duplicate
#[tokio::test(flavor = "multi_thread")]
async fn a_done_sdk_root_continues_from_one_host_summary() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let done = rig.spawn(GOAL);
    rig.finish(done).await;
    rig.settle().await;
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, done);
    rig.runtime
        .continue_goal(done, "after done".into(), goal_config())
        .unwrap();
    until_phase(&mut events, done, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, done, &start, false).await;
    assert_eq!(texts.len(), 1);
    assert!(texts[0].ends_with("after done"), "{}", texts[0]);
    assert!(!texts[0].contains("結果不明"), "Done proved its turn");
}

// Given: a root run that ended in Error (BudgetExhausted) while a tool batch was open
// When: its user sends it a message
// Then: it continues in place from one host summary whose checkpoint carries the earlier inputs
//       as records and marks the new input as a possible duplicate
#[tokio::test(flavor = "multi_thread")]
async fn an_errored_sdk_root_continues_and_marks_its_input_as_a_possible_duplicate() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let errored = chat_with_two_calls(&rig);
    until_phase(&mut events, errored, AgentRunPhase::Waiting).await;
    turn(&rig, &mut events, errored, "an answered input").await;
    turn(&rig, &mut events, errored, &read_a()).await;
    rig.runtime
        .send_message(errored, read_a())
        .expect("accepted");
    until_phase(&mut events, errored, AgentRunPhase::Error).await;
    rig.settle().await;
    let start = Start::of(&rig, errored);
    continue_with(&rig, errored, "after the error").unwrap();
    until_phase(&mut events, errored, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, errored, &start, true).await;
    let text = texts.join("\n");
    assert!(text.contains("結果不明"), "{text}");
    assert!(text.contains("以前の入力"), "{text}");
    assert!(text.ends_with("after the error"), "{text}");
}

/// The authority of a goal root run the rig spawned: its model, and no chat settings.
fn goal_config() -> runtime::RunConfig {
    runtime::RunConfig {
        model_preference: run_config().model_preference,
        ..Default::default()
    }
}

/// What a finished root that has no stop record to show looks like to this build: the old
/// session's stop cannot be confirmed from anything the core holds. A finished run's dir holds
/// nothing but its launch record (the evidence of its last tree's stop), and this rig has one
/// run, so that dir is the only one. `whole_dir` removes the dir itself (a root that has no SDK
/// run dir at all, as the roots of an earlier build), else just the record in it.
fn lose_the_old_sessions_records(rig: &Rig, run: RunId, whole_dir: bool) {
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    let launch = dir.join("launch.json");
    assert!(
        launch.is_file(),
        "{run} keeps its launch record when it ends"
    );
    assert!(
        !dir.join("binding.json").exists(),
        "no session record is left"
    );
    if whole_dir {
        std::fs::remove_dir_all(&dir).unwrap();
    } else {
        std::fs::remove_file(launch).unwrap();
    }
}

/// The reason the run ends in Error with, once it does.
pub(super) async fn error_reason(events: &mut event_bus::EventReceiver, run: RunId) -> String {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            if *to == AgentRunPhase::Error {
                return reason.clone().unwrap_or_default();
            }
            assert!(
                !matches!(to, AgentRunPhase::Done | AgentRunPhase::Stopped),
                "the run ended as {to:?}, not as a refused continuation: {event:?}"
            );
        }
    }
}

/// The user's Continue with an empty composer on the root (ContinueChat) after the refusal they
/// saw: the observation is taken after the refusal and marked as the explicit action.
fn press_continue(rig: &Rig, run: RunId) -> Option<u64> {
    press_continue_on(&rig.runtime, run)
}

pub(super) fn press_continue_on(runtime: &runtime::AgentRuntime, run: RunId) -> Option<u64> {
    let observation = runtime.observe_chat_resume(run).confirming_stop();
    let observed = observation.observed_refusal();
    runtime
        .resume_chat_observed(run, run_config(), observation)
        .unwrap();
    observed
}

fn assert_refused_with_continue_guidance(reason: &str) {
    assert!(reason.contains(sdk::STOP_UNCONFIRMED_TAG), "{reason}");
    assert!(
        reason.contains("press Continue with an empty composer on the root"),
        "{reason}"
    );
    assert!(
        reason.contains("nothing was sent for it"),
        "the message stays in the conversation and nothing reached the model: {reason}"
    );
    assert!(
        !reason.contains("/continue"),
        "the guidance never names the removed command: {reason}"
    );
}

pub(super) fn occurrences(texts: &[String], needle: &str) -> usize {
    texts.iter().map(|text| text.matches(needle).count()).sum()
}

// Given: a stopped SDK root whose old session's stop cannot be confirmed (no launch record)
// When: its user sends it a message, and then presses Continue with an empty composer on the root
// Then: the message is refused with the guidance to press Continue, nothing is sent and the
//       acceptance of the input is kept; the Continue lets the one host summary through, and the
//       refused message reaches the new session once, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_message_to_a_stopped_root_is_delivered_once_after_continue() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "carry on").unwrap();
    let reason = error_reason(&mut events, run).await;
    assert_refused_with_continue_guidance(&reason);
    rig.settle().await;
    assert_eq!(
        rig.mock.requests().len(),
        start.before,
        "nothing reached the model"
    );
    assert!(
        sdk::pending_of(&run.to_string()).unwrap().is_some(),
        "the accepted input is marked"
    );
    let refusal = sdk::current_refusal(&run.to_string()).expect("the refusal is held");

    assert_eq!(press_continue(&rig, run), Some(refusal));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, false).await;
    assert_eq!(occurrences(&texts, "carry on"), 1, "{texts:?}");
}

// Given: the three real targets of the lead: a root that ended in Error, whose first SDK answer
//        ended at position 2 (`@first-sdk-end=2`) and that has no SDK run dir at all
// When: its user sends it a message, sends a second one when that is refused, and then presses
//       Continue with an empty composer on the root
// Then: both messages are refused with the Continue guidance and nothing is sent; the Continue
//       delivers each of them to the new session once, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn an_errored_root_without_an_sdk_run_dir_is_refused_then_continued_after_continue() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = chat_with_two_calls(&rig);
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn(&rig, &mut events, run, &read_a()).await;
    rig.runtime.send_message(run, read_a()).expect("accepted");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;
    let record = stored(&rig, run);
    let pins: Value = serde_json::from_str(&record.config_json).unwrap();
    assert!(
        pins.to_string().contains("@first-sdk-end"),
        "the run's first SDK answer is pinned: {pins}"
    );
    lose_the_old_sessions_records(&rig, run, true);
    assert!(rig.run_dirs().is_empty(), "no SDK run dir is left");
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "first message").unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    let first = sdk::current_refusal(&run.to_string()).expect("the refusal is held");
    continue_with(&rig, run, "second message").unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    let second = sdk::current_refusal(&run.to_string()).expect("the new refusal is held");
    assert_ne!(first, second, "each refusal has its own number");
    rig.settle().await;
    assert_eq!(
        rig.mock.requests().len(),
        start.before,
        "nothing reached the model"
    );

    assert_eq!(press_continue(&rig, run), Some(second));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    assert_eq!(occurrences(&texts, "first message"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "second message"), 1, "{texts:?}");
}

fn marked_input() -> sdk::AcceptedInput {
    sdk::AcceptedInput {
        prompt_id: "prompt-planted".into(),
        position: 3,
        text_digest: sdk::AcceptedInput::digest_of("carry on"),
    }
}

pub(super) fn intent_bytes(rig: &Rig) -> Vec<u8> {
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    std::fs::read(dir.join("intent.json")).expect("the mark is on disk")
}

// Given: a stopped SDK root that accepted a message (a pending mark) and whose core stopped
//        before the message reached its new session
// When: its user presses Continue with an empty composer, then sends another message
// Then: Continue cannot deliver it (no refusal was shown for it in this core) and is refused
//       with the reason, nothing is sent; the next message takes the mark up again and is
//       delivered once, as the only input
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_mark_from_an_earlier_core_is_taken_up_again_by_the_next_message() {
    let (rig, _, run) = stopped_chat().await;
    sdk::write_finished_mark_for_tests(&run.to_string(), None, marked_input()).unwrap();
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);

    let pressed = rig.runtime.resume_chat_observed(
        run,
        run_config(),
        rig.runtime.observe_chat_resume(run).confirming_stop(),
    );
    assert!(
        pressed.is_err(),
        "Continue has nothing to deliver: {pressed:?}"
    );
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");

    continue_with(&rig, run, "a new message").unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    assert_eq!(occurrences(&texts, "a new message"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, "carry on"), 0, "{texts:?}");
}

// Given: a stopped SDK root continued after a refusal and Continue
// When: its user presses Continue again right away
// Then: nothing more is granted, started or sent
#[tokio::test(flavor = "multi_thread")]
async fn a_second_continue_changes_nothing() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);
    continue_with(&rig, run, "carry on").unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;
    press_continue(&rig, run);
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_continued(&rig, &rig.runtime, &mut events, run, &start, false).await;

    let sent = rig.mock.requests().len();
    let observation = rig.runtime.observe_chat_resume(run).confirming_stop();
    let _ = rig
        .runtime
        .resume_chat_observed(run, run_config(), observation);
    assert_eq!(rig.mock.requests().len(), sent, "no request was added");
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints + 1);
}

// Given: a stopped SDK root whose old session's stop cannot be confirmed (no launch record), and
//        whose first turn the host proved complete
// When: its user sends X (refused, but accepted and saved), the core restarts, the user sends Y
//       directly (refused again, the stop is still unconfirmed), and then presses Continue
// Then: the proof of completion the first attempt took is the one the second holds; the new
//       session's first request carries X and then Y once each as the current input, with no
//       earlier input to quote and no mark of a possible duplicate; the full cache gate holds
#[tokio::test(flavor = "multi_thread")]
async fn a_message_refused_before_a_core_restart_and_the_next_one_are_each_delivered_once() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "message X").unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;
    let first = sdk::pending_of(&run.to_string())
        .unwrap()
        .expect("the accepted input is marked");
    assert!(
        first.completed.is_some(),
        "the host proved the first turn complete"
    );
    assert!(!first.unknown);
    let saved = serde_json::to_string(&stored_messages(&rig, run)).unwrap();
    assert_eq!(saved.matches("message X").count(), 1, "X is saved");
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");

    // The core restarts: its holds and grants are gone, the mark and the saved history stay.
    rig.restart_sdk_host();
    assert_eq!(sdk::current_refusal(&run.to_string()), None);
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    process
        .runtime
        .continue_goal(run, "message Y".into(), run_config())
        .unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;
    let second = sdk::pending_of(&run.to_string())
        .unwrap()
        .expect("the new input is marked");
    assert_eq!(
        second.completed, first.completed,
        "the proof of completion is the first attempt's"
    );
    assert_ne!(second.input.prompt_id, first.input.prompt_id);
    assert!(!second.unknown);
    let refusal = sdk::current_refusal(&run.to_string()).expect("the new refusal is held");
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");

    assert_eq!(press_continue_on(&process.runtime, run), Some(refusal));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &process.runtime, &mut events, run, &start, false).await;
    let text = texts.join("\n");
    assert_eq!(occurrences(&texts, "message X"), 1, "{text}");
    assert_eq!(occurrences(&texts, "message Y"), 1, "{text}");
    assert!(
        text.find("message X").unwrap() < text.find("message Y").unwrap(),
        "X comes before Y: {text}"
    );
    let (x_end, y_start) = (
        text.find("message X").unwrap() + "message X".len(),
        text.find("message Y").unwrap(),
    );
    assert!(
        text[x_end..y_start].trim().is_empty() && text[y_start..].trim_end() == "message Y",
        "both are the current input, in the order the history had them: {text}"
    );
    assert!(
        !text.contains("以前の入力"),
        "the proof kept the answered inputs out of the carried part: {text}"
    );
    assert!(!text.contains("結果不明"), "{text}");
}
