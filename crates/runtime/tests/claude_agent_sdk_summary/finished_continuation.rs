//! A root run that finished (Done, Error or Stopped) after the Claude Agent SDK backend answered
//! it is continued in place by a message of its user: one host summary starts a new SDK session
//! of the same run. The real routing factory, runtime and agent loop run against the pinned
//! bundle in the product sandbox and the offline loopback mock, whose cache is derived from the
//! input it receives. No test here waits on a clock: each one waits for an event.
use super::*;
use claude_agent_sdk_support::finished_continuation::{Start, assert_continued};
use claude_agent_sdk_support::no_boundary::{resave_with_batch_mark, stored};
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
        text.ends_with(&format!(
            "> contents of a.txt\n\n\n{}\n\ncarry on",
            claude_agent_sdk_support::finished_continuation::NOT_FROM_USER_NOTICE
        )),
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

// Given: a stopped SDK root whose pending mark names a message its history does not hold (the
//        earlier core stopped before saving it), with the evidence of the old session's stop
// When: its user presses Continue with an empty composer
// Then: the fixed input takes the mark over and is sent once; the absent message is not restored
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_takes_up_a_pending_mark_from_an_earlier_core() {
    let (rig, mut events, run) = stopped_chat().await;
    sdk::write_finished_mark_for_tests(&run.to_string(), None, marked_input()).unwrap();

    let texts = assert_continue_continues(&rig, &mut events, run, run_config(), true).await;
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

/// The turns of the mixed history: each is one input of the user (two calls) and one host
/// notice (one call), so the carried input and the calls pass the limits one summary once had.
const CARRY_TURNS: usize = 13;
const HUMAN_BYTES: usize = 1_200;
const NOTICE_BYTES: usize = 12_000;
/// The one summary limit and the calls it recorded before this change.
const OLD_CARRY_BYTES: usize = 16_384;
const OLD_RECORDED_CALLS: usize = 24;

/// `tag` and then numbered words up to `bytes`, on one line (a quoted record keeps it whole).
fn filler(tag: String, bytes: usize) -> String {
    let mut text = tag;
    let mut word = 0;
    while text.len() < bytes {
        word += 1;
        text.push_str(&format!(" item{word}"));
    }
    text
}

fn human_input(turn: usize) -> String {
    format!(
        r#"{} [call-two:{READ}:{{"path":"human-{turn}.txt"}}]"#,
        filler(format!("HUMAN-{turn:02}"), HUMAN_BYTES)
    )
}

fn host_notice(turn: usize) -> String {
    format!(
        r#"{} [call-tool:{READ}:{{"path":"notice-{turn}.txt"}}]"#,
        filler(format!("NOTICE-{turn:02}"), NOTICE_BYTES)
    )
}

/// A root chat that ends in Error (BudgetExhausted) while a tool batch is open, after turns that
/// alternate an input of the user and a notice of the host.
async fn mixed_errored_chat() -> (Rig, event_bus::EventReceiver, RunId) {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            "sdk-finished",
            Role::Worker,
            GOAL.to_owned(),
            runtime::RunConfig {
                budget: BudgetSettings {
                    max_tool_calls: ResourceLimit::Bounded((CARRY_TURNS * 3 + 1) as u32),
                    ..Default::default()
                },
                ..run_config()
            },
        )
        .expect("the chat starts");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    for index in 0..CARRY_TURNS {
        turn(&rig, &mut events, run, &human_input(index)).await;
        rig.runtime
            .deliver_notice(run, &host_notice(index))
            .expect("the notice is delivered");
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    }
    rig.runtime.send_message(run, read_a()).expect("accepted");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;
    (rig, events, run)
}

fn non_system_messages(rig: &Rig, run: RunId) -> Vec<Value> {
    stored_messages(rig, run)
        .into_iter()
        .filter(|message| message["role"] != "system")
        .collect()
}

/// The history the fixture saved passes both of the old limits.
fn assert_exceeds_the_old_limits(rig: &Rig, run: RunId) {
    let messages = non_system_messages(rig, run);
    let blocks = |message: &Value| message["content"].as_array().cloned().unwrap_or_default();
    let plain_user_bytes: usize = messages
        .iter()
        .skip(1)
        .filter(|message| {
            message["role"] == "user"
                && blocks(message)
                    .iter()
                    .all(|block| block["type"] != "tool_result")
        })
        .flat_map(&blocks)
        .filter_map(|block| block["text"].as_str().map(str::len))
        .sum();
    assert!(plain_user_bytes > OLD_CARRY_BYTES, "{plain_user_bytes}");
    let calls: Vec<usize> = messages
        .iter()
        .map(|message| {
            blocks(message)
                .iter()
                .filter(|block| block["type"] == "tool_use")
                .count()
        })
        .filter(|count| *count > 0)
        .collect();
    let before_latest_batch: usize = calls[..calls.len() - 1].iter().sum();
    assert!(
        before_latest_batch > OLD_RECORDED_CALLS,
        "{before_latest_batch}"
    );
}

/// The place among the host's records (as `history_read` counts them) and the bytes of each
/// stored text that starts with `prefix`, in order.
fn stored_texts(rig: &Rig, run: RunId, prefix: &str) -> Vec<(usize, String)> {
    let mut offset = 0;
    let mut found = Vec::new();
    for message in non_system_messages(rig, run) {
        for block in message["content"].as_array().into_iter().flatten() {
            if let Some(text) = block["text"].as_str()
                && text.starts_with(prefix)
            {
                found.push((offset, text.to_owned()));
            }
            offset += usize::from(matches!(
                block["type"].as_str(),
                Some("text" | "tool_use" | "tool_result")
            ));
        }
    }
    found
}

/// Waits for the continued run to be served (Waiting) or refused (the Error's reason).
async fn served_or_refused(
    events: &mut event_bus::EventReceiver,
    run: RunId,
) -> Result<(), String> {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            match to {
                AgentRunPhase::Waiting => return Ok(()),
                AgentRunPhase::Error => return Err(reason.clone().unwrap_or_default()),
                AgentRunPhase::Done | AgentRunPhase::Stopped => panic!("ended as {to:?}"),
                _ => {}
            }
        }
    }
}

/// The settings of a window of `window` tokens for the rig's model.
fn window_of(window: u64) -> config::CompactionConfig {
    let mut settings = config::CompactionConfig {
        context_window_tokens: window,
        ..Default::default()
    };
    settings
        .model_overrides
        .insert(format!("{PROFILE}/{MODEL}"), window);
    settings
}

const NOTICE_REFERENCE: &str = "## 以前の通知（記録・本文省略）";

// Given: a root chat that ended in Error with more carried input than one summary's byte limit
//        and more calls than it once recorded, mixing inputs of the user and host notices
// When: its user sends it a message, with a window the first request fits well inside
// Then: it continues in place from one host summary that quotes every earlier input, notice
//       included, records every call, and the next normal turn reuses the new session's input
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_sdk_root_with_more_input_and_calls_than_one_summary_held_continues() {
    let (rig, mut events, run) = mixed_errored_chat().await;
    assert_exceeds_the_old_limits(&rig, run);
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "after the error").unwrap();
    served_or_refused(&mut events, run)
        .await
        .expect("the run is continued, not refused");
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    let text = texts.join("\n");
    for index in 0..CARRY_TURNS {
        assert_eq!(occurrences(&texts, &human_input(index)), 1, "HUMAN {index}");
        assert_eq!(
            occurrences(&texts, &host_notice(index)),
            1,
            "NOTICE {index}"
        );
    }
    assert!(!text.contains(NOTICE_REFERENCE), "{text}");
    assert!(text.contains("結果不明"), "{text}");
}

// Given: the same history, and a next core whose window the whole summary would not stay below
//        the compaction threshold of
// When: the user sends the message there
// Then: the host notices, and only they, are given by reference to their records (offset and
//       size), the user's inputs stay quoted whole, and the boundary is the same one
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_sdk_root_near_the_window_threshold_gives_host_notices_by_reference() {
    let (rig, _, run) = mixed_errored_chat().await;
    let start = Start::of(&rig, run);
    let notices = stored_texts(&rig, run, "NOTICE-");
    assert_eq!(notices.len(), CARRY_TURNS);
    let tool_bytes = serde_json::to_string(&catalog(rig.mock.requests().last().unwrap()))
        .unwrap()
        .len();
    let notice_bytes: usize = notices.iter().map(|(_, text)| text.len()).sum();
    let window = ((tool_bytes + notice_bytes) / BYTES_PER_TOKEN) as u64;
    rig.restart_sdk_host();
    let process =
        rig.next_process_with(false, |runtime| runtime.with_compaction(window_of(window)));
    let mut events = process.bus.subscribe();

    process
        .runtime
        .continue_goal(run, "after the error".into(), run_config())
        .unwrap();
    served_or_refused(&mut events, run)
        .await
        .expect("the run is continued, not refused");
    let texts = assert_continued(&rig, &process.runtime, &mut events, run, &start, true).await;
    let text = texts.join("\n");
    for index in 0..CARRY_TURNS {
        assert_eq!(occurrences(&texts, &human_input(index)), 1, "HUMAN {index}");
    }
    assert!(!text.contains("NOTICE-"), "{text}");
    assert_eq!(
        text.matches(NOTICE_REFERENCE).count(),
        CARRY_TURNS,
        "{text}"
    );
    for (offset, notice) in &notices {
        let line = format!(
            " 原本=history_read(source=self, offset={offset}) 長さ={} bytes",
            notice.len()
        );
        assert_eq!(text.matches(&line).count(), 1, "{line}: {text}");
    }
    assert!(text.contains("結果不明"), "{text}");
}

// Given: the same history, and a next core whose window even the referenced summary does not fit
// When: the user sends the message there, and then presses Continue with an empty composer twice
// Then: each is refused with the window as the reason while the mark is still pending: nothing is
//       sent and no checkpoint is made; the message and the fixed input of the first Continue
//       each stay in the conversation once, and the second Continue takes that input up again
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_sdk_root_whose_summary_exceeds_the_window_is_refused_without_a_boundary() {
    let (rig, _, run) = mixed_errored_chat().await;
    let start = Start::of(&rig, run);
    rig.restart_sdk_host();
    let process = rig.next_process_with(false, |runtime| runtime.with_compaction(window_of(64)));
    let mut events = process.bus.subscribe();
    let refused_for_the_window = |reason: String| {
        assert!(reason.contains("context window"), "{reason}");
        assert!(reason.contains("nothing was sent"), "{reason}");
    };

    process
        .runtime
        .continue_goal(run, "after the error".into(), run_config())
        .unwrap();
    refused_for_the_window(
        served_or_refused(&mut events, run)
            .await
            .expect_err("the summary does not fit the window"),
    );
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints);
    assert!(sdk::pending_of(&run.to_string()).unwrap().is_some());
    assert_eq!(saved_blocks(&rig, run, "after the error"), 1);

    let mut taken = None;
    for press_number in 1..=2 {
        press(&process.runtime, run).expect("the Continue is accepted");
        refused_for_the_window(
            served_or_refused(&mut events, run)
                .await
                .expect_err("the summary still does not fit the window"),
        );
        rig.settle().await;
        assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
        assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints);
        assert_eq!(saved_blocks(&rig, run, "after the error"), 1);
        assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1, "{press_number}");
        let held = sdk::pending_of(&run.to_string()).unwrap().unwrap().input;
        assert!(held.prompt_id.starts_with("continue-input:"), "{held:?}");
        assert_eq!(taken.get_or_insert_with(|| held.clone()), &held);
    }
}

/// The heading of the notice a run recovered from an unanswered first request is given.
pub(super) const FIRST_REQUEST_HEADING: &str = "## 最初の要求（結果不明・重複の可能性）";

/// The run adopted no answer of the SDK into its saved history (no assistant message, no pin) and
/// holds no session record.
pub(super) fn assert_no_adopted_answer(rig: &Rig, run: RunId) {
    let history = stored_messages(rig, run);
    assert!(
        history.iter().all(|message| message["role"] != "assistant"),
        "no answer was recorded: {history:?}"
    );
    let descriptor: Value = serde_json::from_str(&stored(rig, run).config_json).unwrap();
    assert!(
        descriptor["route_pins"]
            .as_array()
            .is_none_or(|pins| pins.iter().all(|pin| pin["chain"] != "@first-sdk-end")),
        "no answer of the SDK is pinned: {descriptor}"
    );
    assert!(
        matches!(sdk::holds_session_record(&run.to_string()), Ok(false)),
        "no session record is left"
    );
}

/// A root chat whose first SDK request was sent and got no answer: its processes died while the
/// model held the request, and the run ended in Error.
pub(super) async fn unanswered_root() -> (Rig, event_bus::EventReceiver, RunId) {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    rig.mock.hold_response(1);
    let run = rig.chat("sdk-unanswered", GOAL);
    rig.mock.wait_requests(1).await;
    super::unknown_outcome::kill_the_tree(&rig).await;
    error_reason(&mut events, run).await;
    rig.mock.release();
    rig.settle().await;
    assert_no_adopted_answer(&rig, run);
    (rig, events, run)
}

// Given: a root whose first SDK request got no answer and whose old session's stop cannot be
//        confirmed (no launch record)
// When: its user sends it a message, and then presses Continue with an empty composer on the root
// Then: the message is refused with the Continue guidance, nothing is sent and its acceptance is
//       kept as of unknown outcome; the Continue delivers it once to the new session, marked
//       with the goal as possible duplicates, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_root_whose_first_request_got_no_answer_is_continued_after_continue() {
    let (rig, _, run) = unanswered_root().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "carry on").unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
    let held = sdk::pending_of(&run.to_string())
        .unwrap()
        .expect("the accepted input is marked");
    assert!(held.unknown, "the first request may have been processed");
    assert_eq!(held.completed, None, "no turn was proved complete");
    let refusal = sdk::current_refusal(&run.to_string()).expect("the refusal is held");

    assert_eq!(press_continue(&rig, run), Some(refusal));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    assert_eq!(occurrences(&texts, "carry on"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, GOAL), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, FIRST_REQUEST_HEADING), 1, "{texts:?}");
}

// Given: the same root
// When: its user sends X (refused, accepted and saved), the core restarts, the user sends Y
//       (refused again), and then presses Continue
// Then: the new session's first request carries X and then Y once each, after the one notice
//       that marks them as possible duplicates, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_root_whose_first_request_got_no_answer_is_continued_once_across_a_core_restart() {
    let (rig, _, run) = unanswered_root().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "message X").unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    process
        .runtime
        .continue_goal(run, "message Y".into(), run_config())
        .unwrap();
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;
    let refusal = sdk::current_refusal(&run.to_string()).expect("the new refusal is held");
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");

    assert_eq!(press_continue_on(&process.runtime, run), Some(refusal));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &process.runtime, &mut events, run, &start, true).await;
    let text = texts.join("\n");
    assert_eq!(occurrences(&texts, "message X"), 1, "{text}");
    assert_eq!(occurrences(&texts, "message Y"), 1, "{text}");
    assert_eq!(occurrences(&texts, GOAL), 1, "{text}");
    assert_eq!(occurrences(&texts, FIRST_REQUEST_HEADING), 1, "{text}");
    let marked = text.find(FIRST_REQUEST_HEADING).unwrap();
    let (x, y) = (
        text.find("message X").unwrap(),
        text.find("message Y").unwrap(),
    );
    assert!(marked < x && x < y, "{text}");
}

// Given: an Error root the SDK answered, whose saved first-answer pin names a user message
// When: its user sends it a message
// Then: it is refused: an adopted first answer that is not in the saved history is not an
//       unanswered first request; nothing is sent and no input is accepted
#[tokio::test(flavor = "multi_thread")]
async fn a_root_whose_first_sdk_answer_is_not_saved_stays_refused() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = chat_with_two_calls(&rig);
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn(&rig, &mut events, run, &read_a()).await;
    rig.runtime.send_message(run, read_a()).expect("accepted");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;
    let mut record = stored(&rig, run);
    let mut config: Value = serde_json::from_str(&record.config_json).unwrap();
    let pin = config["route_pins"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|pin| pin["chain"] == "@first-sdk-end")
        .expect("the first answer is pinned");
    pin["position"] = json!(1);
    record.config_json = serde_json::to_string(&config).unwrap();
    rig.db
        .as_ref()
        .unwrap()
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    let before = rig.mock.requests().len();

    let refused = continue_with(&rig, run, "carry on").expect_err("refused");

    assert!(
        refused
            .to_string()
            .contains("not provably in its saved history"),
        "{refused}"
    );
    assert_eq!(rig.mock.requests().len(), before, "nothing was sent");
    assert!(matches!(sdk::pending_of(&run.to_string()), Ok(None)));
}

// Given: a root whose first answer arrived and was discarded before it joined the history (the
//        run's token budget ran out on its usage)
// When: its user sends it a message
// Then: it continues once from one host summary that marks its inputs as possible duplicates,
//       under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_first_answer_discarded_before_adoption_is_continued_once_marked() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            "sdk-unadopted",
            Role::Worker,
            GOAL.to_owned(),
            runtime::RunConfig {
                budget: BudgetSettings {
                    max_tokens: ResourceLimit::Bounded(1),
                    ..Default::default()
                },
                ..run_config()
            },
        )
        .expect("the chat starts");
    let reason = error_reason(&mut events, run).await;
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 1, "the answer arrived");
    assert!(reason.contains("max_tokens"), "{reason}");
    assert_no_adopted_answer(&rig, run);
    let start = Start::of(&rig, run);

    continue_with(&rig, run, "after the budget").unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;

    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    let text = texts.join("\n");
    assert_eq!(occurrences(&texts, GOAL), 1, "{text}");
    assert_eq!(occurrences(&texts, FIRST_REQUEST_HEADING), 1, "{text}");
    assert_eq!(occurrences(&texts, "after the budget"), 1, "{text}");
    assert!(text.ends_with("after the budget"), "{text}");
}

// Given: a root whose first SDK request got no answer, while the end of its run is still being
//        carried out
// When: its user sends it a message, and sends it again once the end is done
// Then: the first is refused as still being released with nothing sent, accepted or recorded;
//       the second continues the run once, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_root_with_an_unanswered_first_request_is_refused_while_its_end_is_released_then_continued_once()
 {
    let (rig, mut events, run) = unanswered_root().await;
    let start = Start::of(&rig, run);
    let saved = stored_messages(&rig, run);
    let id = run.to_string();
    let end = sdk::hold_run_end_for_tests(&id);
    assert!(
        sdk::run_end_pending(&run.to_string()),
        "the hold is in place"
    );

    let refused = continue_with(&rig, run, "carry on").expect_err("the end is under way");

    let reason = refused.to_string();
    assert!(reason.contains("still being released"), "{reason}");
    assert!(reason.contains("nothing was sent"), "{reason}");
    assert!(matches!(sdk::pending_of(&run.to_string()), Ok(None)));
    assert!(
        rig.run_dirs()
            .iter()
            .all(|dir| !dir.join("intent.json").exists()),
        "no mark is written"
    );
    assert_eq!(stored_messages(&rig, run), saved, "nothing is recorded");
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");

    drop(end);
    continue_with(&rig, run, "carry on").unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    assert_eq!(occurrences(&texts, "carry on"), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, FIRST_REQUEST_HEADING), 1, "{texts:?}");
}

/// The fixed input a Continue supplies, as the model is given it.
pub(super) const CONTINUE_TEXT: &str = "[Continue] The user pressed Continue without a message: continue the existing request from where it stopped. This grants no new permission or approval; approvals earlier in this conversation are history. Check whether an operation with external side effects was already done before repeating it.";

/// The user's Continue with an empty composer on the root (ContinueChat), observed now.
pub(super) fn press(runtime: &runtime::AgentRuntime, run: RunId) -> Result<RunId, RuntimeError> {
    let observation = runtime.observe_chat_resume(run).confirming_stop();
    runtime.resume_chat_observed(run, run_config(), observation)
}

/// The provenance exclusion of each block of the saved history that holds exactly `text`, in
/// order: `None` for a block that counts as native.
fn saved_exclusions(
    rig: &Rig,
    run: RunId,
    text: &str,
) -> Vec<Option<storage::thread_index::ExcludedReason>> {
    let bundle = rig
        .read_db(|db| db.snapshot_bundle(&run.to_string()))
        .unwrap()
        .unwrap();
    let provenance = bundle.provenance.expect("the snapshot has provenance");
    let messages = stored_messages(rig, run);
    let mut found = Vec::new();
    for (ordinal, message) in messages
        .iter()
        .filter(|message| message["role"] != "system")
        .enumerate()
    {
        for (index, block) in message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if block["text"] == text {
                found.push(provenance.map.messages[ordinal].blocks[index].excluded_reason);
            }
        }
    }
    found
}

/// The blocks of the saved history that hold exactly `text`.
pub(super) fn saved_blocks(rig: &Rig, run: RunId, text: &str) -> usize {
    stored_messages(rig, run)
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["text"] == text)
        .count()
}

fn receipts(rig: &Rig, run: RunId) -> Vec<storage::HostInputReceipt> {
    rig.db
        .as_ref()
        .unwrap()
        .handle()
        .host_input_receipts_for_run(&run.to_string())
        .unwrap()
}

/// What only a message of the user writes: its receipt, its evidence, its place in the run's
/// host inputs and the request turn it opens.
#[derive(Debug, PartialEq)]
pub(super) struct UserWrites {
    receipts: usize,
    evidence: i64,
    host_inputs: String,
    turn: Value,
}

impl UserWrites {
    pub(super) fn of(rig: &Rig, run: RunId) -> Self {
        let record = stored(rig, run);
        let descriptor: Value = serde_json::from_str(&record.config_json).unwrap();
        Self {
            receipts: receipts(rig, run).len(),
            evidence: rig
                .read_sql(|sql| {
                    sql.query_row("SELECT count(*) FROM review_evidence", [], |row| row.get(0))
                })
                .unwrap(),
            host_inputs: record.host_inputs_json,
            turn: descriptor["turn"].clone(),
        }
    }
}

/// Presses Continue on the finished `run` and checks the one continuation it makes under the
/// full cache gate: the fixed input once, sent without waiting for another input first (B is
/// there at the first Waiting), and written as no input of the user.
async fn assert_continue_continues(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    run: RunId,
    authority: runtime::RunConfig,
    unknown: bool,
) -> Vec<String> {
    let start = Start::of(rig, run);
    let user = UserWrites::of(rig, run);
    let observation = rig.runtime.observe_chat_resume(run).confirming_stop();
    rig.runtime
        .resume_chat_observed(run, authority, observation)
        .expect("the Continue is accepted");
    until_phase(events, run, AgentRunPhase::Waiting).await;
    assert_eq!(UserWrites::of(rig, run), user);
    assert_eq!(
        saved_exclusions(rig, run, CONTINUE_TEXT),
        [Some(
            storage::thread_index::ExcludedReason::GeneratedBoundary
        )]
    );
    let texts = assert_continued(rig, &rig.runtime, events, run, &start, unknown).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    assert!(texts.last().unwrap().ends_with(CONTINUE_TEXT), "{texts:?}");
    texts
}

/// The words the host adds to an input it cannot prove was not processed already.
const POSSIBLE_DUPLICATE: &str = "直前の要求（結果不明";

/// Ends a continued root, so that the next rig of the test starts with no session.
async fn release(rig: &Rig, events: &mut event_bus::EventReceiver, run: RunId) {
    rig.runtime.stop(run, StopScope::SelfOnly).unwrap();
    until_phase(events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    sdk::wait_retired().await;
}

// Given: a stopped SDK root whose record marks a batch restored without proof, and the same
//        record saved again unchanged
// When: its user sends it a message
// Then: it continues in place from one host summary either way; only the marked one says once
//       that the request may have been processed, and no call is run again
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_sdk_root_with_an_unproven_batch_mark_continues_as_a_possible_duplicate() {
    for marked in [false, true] {
        let (rig, mut events, run) = stopped_chat().await;
        resave_with_batch_mark(&rig, run, marked);
        let start = Start::of(&rig, run);
        let executed = rig.executed.count();

        continue_with(&rig, run, "carry on").unwrap();
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;

        let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, marked).await;
        assert_eq!(
            occurrences(&texts, POSSIBLE_DUPLICATE),
            usize::from(marked),
            "{texts:?}"
        );
        assert!(texts.last().unwrap().ends_with("carry on"), "{texts:?}");
        assert_eq!(rig.executed.count(), executed, "no call ran again");
        release(&rig, &mut events, run).await;
    }
}

// Given: the same two records
// When: its user presses Continue
// Then: the same, with the fixed input as the current one
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_on_a_stopped_sdk_root_with_an_unproven_batch_mark_marks_a_possible_duplicate() {
    for marked in [false, true] {
        let (rig, mut events, run) = stopped_chat().await;
        resave_with_batch_mark(&rig, run, marked);

        let texts = assert_continue_continues(&rig, &mut events, run, run_config(), marked).await;

        assert_eq!(
            occurrences(&texts, POSSIBLE_DUPLICATE),
            usize::from(marked),
            "{texts:?}"
        );
        release(&rig, &mut events, run).await;
    }
}

// Given: a root run the SDK answered that ended Done
// When: its user presses Continue with an empty composer
// Then: it continues in place from one host summary whose current input is the fixed one, with
//       no notice of a possible duplicate
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_on_a_done_sdk_root_sends_the_fixed_input_once() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let done = rig.spawn(GOAL);
    rig.finish(done).await;
    rig.settle().await;
    let mut events = rig.bus.subscribe();

    let texts = assert_continue_continues(&rig, &mut events, done, goal_config(), false).await;
    assert_eq!(occurrences(&texts, "結果不明"), 0, "{texts:?}");
}

// Given: a root chat the SDK answered, that was stopped and whose old session is gone
// When: its user presses Continue
// Then: the same
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_on_a_stopped_sdk_root_sends_the_fixed_input_once() {
    let (rig, mut events, run) = stopped_chat().await;

    let texts = assert_continue_continues(&rig, &mut events, run, run_config(), false).await;
    assert_eq!(occurrences(&texts, "結果不明"), 0, "{texts:?}");
}

// Given: a root run that ended in Error while a tool batch was open
// When: its user presses Continue
// Then: the same, with the request marked as a possible duplicate
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_on_an_errored_sdk_root_sends_the_fixed_input_once() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = chat_with_two_calls(&rig);
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn(&rig, &mut events, run, &read_a()).await;
    rig.runtime.send_message(run, read_a()).expect("accepted");
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;

    let texts = assert_continue_continues(&rig, &mut events, run, run_config(), true).await;
    assert!(texts.join("\n").contains("結果不明"), "{texts:?}");
}

// Given: a stopped SDK root whose old session's stop cannot be confirmed (no launch record)
// When: its user presses Continue, and then presses Continue on the refusal they saw
// Then: the first accepts the fixed input and sends nothing, with the guidance to press
//       Continue; the second confirms the stop and sends that input once, under the full cache
//       gate, with no second input
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_whose_stop_is_not_confirmed_sends_only_after_the_refusal_is_confirmed() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);

    press(&rig.runtime, run).expect("the Continue is accepted");
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
    let held = sdk::pending_of(&run.to_string()).unwrap().unwrap().input;
    assert!(held.prompt_id.starts_with("continue-input:"), "{held:?}");
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    let refusal = sdk::current_refusal(&run.to_string()).expect("the refusal is held");

    assert_eq!(press_continue(&rig, run), Some(refusal));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, false).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
}

// Given: a refused Continue whose refusal was observed, and a message that is refused after it
// When: the Continue of that observation reaches the run
// Then: it confirms nothing: it is refused and neither the mark, the history nor the model is
//       touched
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_over_a_refusal_that_is_no_longer_held_changes_nothing() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);
    press(&rig.runtime, run).expect("the Continue is accepted");
    error_reason(&mut events, run).await;
    rig.settle().await;
    // A runtime that holds no execution of the run, so that its observation stays current.
    let observer = rig.next_process(false);
    let stale = observer.runtime.observe_chat_resume(run).confirming_stop();
    continue_with(&rig, run, "carry on").unwrap();
    error_reason(&mut events, run).await;
    rig.settle().await;
    assert!(stale.observed_refusal().is_some());
    assert_ne!(
        stale.observed_refusal(),
        sdk::current_refusal(&run.to_string())
    );
    let marked = intent_bytes(&rig);
    let saved = stored_messages(&rig, run);

    let refused = observer
        .runtime
        .resume_chat_observed(run, run_config(), stale)
        .expect_err("the observed refusal is not the one held");

    let reason = refused.to_string();
    assert!(
        reason.contains("no longer the one the root holds"),
        "{reason}"
    );
    assert_eq!(intent_bytes(&rig), marked);
    assert_eq!(stored_messages(&rig, run), saved);
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
}

// Given: a refused Continue whose core then restarts: the Pending input is resumable
// When: its user presses Continue, and then confirms the refusal that one shows
// Then: the input is taken up again, not added a second time, and is sent once, under the full
//       cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_continue_input_is_taken_up_again_after_a_core_restart() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);
    press(&rig.runtime, run).expect("the Continue is accepted");
    error_reason(&mut events, run).await;
    rig.settle().await;
    let first = sdk::pending_of(&run.to_string()).unwrap().unwrap().input;

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    assert_eq!(press_continue_on(&process.runtime, run), None);
    assert_refused_with_continue_guidance(&error_reason(&mut events, run).await);
    rig.settle().await;
    assert_eq!(
        sdk::pending_of(&run.to_string()).unwrap().unwrap().input,
        first
    );
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
    let refusal = sdk::current_refusal(&run.to_string()).expect("the new refusal is held");

    assert_eq!(press_continue_on(&process.runtime, run), Some(refusal));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    let texts = assert_continued(&rig, &process.runtime, &mut events, run, &start, false).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
}

// Given: a Continue whose admission snapshot stays consumed: the host cannot save the run as
//        restorable again after the stage refuses it
// When: its user presses Continue or sends a message, before and after a core restart
// Then: each is refused for the consumed snapshot: the mark, the history and the checkpoints
//       stay as they are and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_consumed_snapshot_after_a_continue_is_refused_as_before() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);
    rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_restorable BEFORE UPDATE ON run_contexts \
             WHEN NEW.restorable = 1 BEGIN SELECT RAISE(ABORT, 'snapshot failure'); END;",
        )
        .unwrap();
    press(&rig.runtime, run).expect("the Continue is accepted");
    error_reason(&mut events, run).await;
    rig.settle().await;
    assert!(!stored(&rig, run).restorable);
    let marked = intent_bytes(&rig);
    let saved = stored_messages(&rig, run);
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    let consumed = |result: Result<RunId, RuntimeError>| match result {
        Err(RuntimeError::RunRestoreFailed {
            reason: runtime::RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) => assert_eq!(reason, "snapshot_consumed"),
        other => panic!("expected the consumed snapshot, got {other:?}"),
    };

    consumed(press(&rig.runtime, run));
    consumed(continue_with(&rig, run, "carry on"));
    rig.restart_sdk_host();
    let process = rig.next_process(false);
    consumed(press(&process.runtime, run));
    consumed(
        process
            .runtime
            .continue_goal(run, "carry on".into(), run_config()),
    );

    rig.settle().await;
    assert_eq!(intent_bytes(&rig), marked);
    assert_eq!(stored_messages(&rig, run), saved);
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints);
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
}

// Given: a stopped SDK root
// When: its user presses Continue twice in a row
// Then: one fixed input is recorded and one request is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_double_continue_records_one_input() {
    let (rig, mut events, run) = stopped_chat().await;
    let start = Start::of(&rig, run);

    press(&rig.runtime, run).expect("the Continue is accepted");
    let _ = press(&rig.runtime, run);

    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, false).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
}

// Given: a stopped SDK root
// When: four Continues observed together are pressed at once
// Then: one fixed input is recorded and one request is sent
#[tokio::test(flavor = "multi_thread")]
async fn racing_continues_on_a_finished_sdk_root_record_one_input() {
    let (rig, mut events, run) = stopped_chat().await;
    let start = Start::of(&rig, run);
    let barrier = std::sync::Barrier::new(4);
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
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 1);
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, false).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
}

// Given: a Done root and a stopped root the SDK answered, with no input of a lane for them
// When: a wake and an internal resume reach them
// Then: nothing is recorded, accepted or sent
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_or_an_internal_resume_supplies_no_continue_input() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let done = rig.spawn(GOAL);
    rig.finish(done).await;
    rig.settle().await;
    let saved = stored_messages(&rig, done);
    let user = UserWrites::of(&rig, done);
    let sent = rig.mock.requests().len();

    let woken = rig
        .runtime
        .wake_chat(done, run_config())
        .expect_err("a wake continues nothing");
    assert!(woken.to_string().contains("nothing was sent"), "{woken}");
    let resumed = rig
        .runtime
        .resume_chat(done, run_config())
        .expect_err("an internal resume continues nothing");
    assert!(
        resumed.to_string().contains("was not your Continue"),
        "{resumed}"
    );

    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    assert_eq!(stored_messages(&rig, done), saved);
    assert_eq!(UserWrites::of(&rig, done), user);
    assert!(matches!(sdk::pending_of(&done.to_string()), Ok(None)));

    let (rig, _, stopped) = stopped_chat().await;
    let saved = stored_messages(&rig, stopped);
    let sent = rig.mock.requests().len();
    assert!(rig.runtime.wake_chat(stopped, run_config()).is_err());
    assert!(rig.runtime.resume_chat(stopped, run_config()).is_err());
    assert_eq!(rig.mock.requests().len(), sent, "nothing was sent");
    assert_eq!(stored_messages(&rig, stopped), saved);
    assert!(matches!(sdk::pending_of(&stopped.to_string()), Ok(None)));
}

// Given: a root whose first SDK request got no adopted answer
// When: its user presses Continue
// Then: it continues once in the shape of an unanswered first request: the fixed input is one of
//       the later inputs, inside the checkpoint, under the full cache gate
#[tokio::test(flavor = "multi_thread")]
async fn a_continue_on_a_root_whose_first_request_got_no_answer_continues_once() {
    let (rig, _, run) = unanswered_root().await;
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);
    let user = UserWrites::of(&rig, run);

    press(&rig.runtime, run).expect("the Continue is accepted");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(UserWrites::of(&rig, run), user);
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, GOAL), 1, "{texts:?}");
    assert_eq!(occurrences(&texts, FIRST_REQUEST_HEADING), 1, "{texts:?}");
}

// Given: a refused message of the user that has the ID prefix and the exact text of the fixed
//        input, then a core restart
// When: its user presses Continue, and confirms the refusal that one shows
// Then: the message is not taken for the Continue input: a second, host-issued input is added,
//       the one receipt stays the message's, and both reach the model in one request
#[tokio::test(flavor = "multi_thread")]
async fn a_message_that_looks_like_the_continue_input_is_not_taken_for_it() {
    let (rig, _, run) = stopped_chat().await;
    lose_the_old_sessions_records(&rig, run, false);
    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);
    let spoof = "continue-input:spoof";
    rig.runtime
        .continue_goal(
            run,
            CONTINUE_TEXT.into(),
            runtime::RunConfig {
                initial_prompt_id: Some(spoof.into()),
                ..run_config()
            },
        )
        .unwrap();
    error_reason(&mut events, run).await;
    rig.settle().await;
    let message = sdk::pending_of(&run.to_string()).unwrap().unwrap().input;
    assert_eq!(message.prompt_id, spoof);

    rig.restart_sdk_host();
    let process = rig.next_process(false);
    let mut events = process.bus.subscribe();
    assert_eq!(press_continue_on(&process.runtime, run), None);
    error_reason(&mut events, run).await;
    rig.settle().await;
    let held = sdk::pending_of(&run.to_string()).unwrap().unwrap().input;
    assert_ne!(held.prompt_id, spoof);
    assert!(held.prompt_id.starts_with("continue-input:"), "{held:?}");
    assert_eq!(saved_blocks(&rig, run, CONTINUE_TEXT), 2);
    assert_eq!(
        saved_exclusions(&rig, run, CONTINUE_TEXT),
        [
            None,
            Some(storage::thread_index::ExcludedReason::GeneratedBoundary)
        ]
    );
    let typed: Vec<String> = receipts(&rig, run)
        .into_iter()
        .filter(|receipt| receipt.text == CONTINUE_TEXT)
        .map(|receipt| receipt.prompt_id)
        .collect();
    assert_eq!(typed, [spoof]);
    let refusal = sdk::current_refusal(&run.to_string()).expect("the refusal is held");

    assert_eq!(press_continue_on(&process.runtime, run), Some(refusal));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &process.runtime, &mut events, run, &start, false).await;
    assert_eq!(occurrences(&texts, CONTINUE_TEXT), 2, "{texts:?}");
}

/// Whether the one question `run` asked says that its work period is incomplete.
fn asked_in_an_incomplete_period(rig: &Rig, run: RunId) -> bool {
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: rig.dir.path().join("sdk-e2e.db"),
        ..Default::default()
    })
    .unwrap();
    let questions = db.user_questions_for_run(&run.to_string()).unwrap();
    let [question] = questions.as_slice() else {
        panic!("one question: {questions:?}");
    };
    let summary = db.question_wake_summary(&question.group_id).unwrap();
    assert_eq!(summary.skipped, 0);
    summary.value.is_some_and(|summary| summary.incomplete)
}

// Given: an SDK root chat that ended Done at a completed turn
// When: its user's message continues it and it asks in the first turn of the new session
// Then: the question says nothing is missing: the saved turn was complete
#[tokio::test(flavor = "multi_thread")]
async fn a_root_continued_after_a_completed_turn_asks_in_a_complete_period() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let done = rig
        .runtime
        .delegate_chat(
            "sdk-finished",
            Role::Worker,
            GOAL.to_owned(),
            runtime::RunConfig {
                interactive: false,
                keep_alive: false,
                ..run_config()
            },
        )
        .expect("the chat starts");
    rig.finish(done).await;
    rig.settle().await;
    let mut events = rig.bus.subscribe();

    continue_with(&rig, done, "carry on [ask-one-question]").unwrap();
    until_phase(&mut events, done, AgentRunPhase::Waiting).await;

    assert!(!asked_in_an_incomplete_period(&rig, done));
}

// Given: an SDK root chat that ended in Error with a tool batch open
// When: its user's message continues it and it asks in the first turn of the new session
// Then: the question says that sources from before may be missing
#[tokio::test(flavor = "multi_thread")]
async fn a_root_continued_after_an_open_turn_asks_in_an_incomplete_period() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let errored = chat_with_two_calls(&rig);
    until_phase(&mut events, errored, AgentRunPhase::Waiting).await;
    turn(&rig, &mut events, errored, &read_a()).await;
    rig.runtime
        .send_message(errored, read_a())
        .expect("accepted");
    until_phase(&mut events, errored, AgentRunPhase::Error).await;
    rig.settle().await;

    continue_with(&rig, errored, "after the error [ask-one-question]").unwrap();
    until_phase(&mut events, errored, AgentRunPhase::Waiting).await;

    assert!(asked_in_an_incomplete_period(&rig, errored));
}
