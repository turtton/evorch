//! A root run that finished (Done, Error or Stopped) after the Claude Agent SDK backend answered
//! it is continued in place by a message of its user: one host summary starts a new SDK session
//! of the same run. The real routing factory, runtime and agent loop run against the pinned
//! bundle in the product sandbox and the offline loopback mock, whose cache is derived from the
//! input it receives. No test here waits on a clock: each one waits for an event.
use super::*;
use claude_agent_sdk_support::no_boundary::stored;
use runtime::budget_tracker::{BudgetSettings, ResourceLimit};
use runtime::{Role, RuntimeError, StopScope};

fn continue_with(rig: &Rig, run: RunId, text: &str) -> Result<RunId, RuntimeError> {
    rig.runtime.continue_goal(run, text.into(), run_config())
}

/// The root chat run, answered once with a tool call, then stopped and fully released.
async fn stopped_chat() -> (Rig, event_bus::EventReceiver, RunId) {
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

/// A call the fixture's history holds, with what it got back and where the host's records put
/// the result (`history_read` counts the text, call and result blocks of the messages but the
/// System one). Read from the host's own stored history, which names a call by the ID the old
/// session's wire gave it, not from the checkpoint under test.
pub(super) struct WireCall {
    id: String,
    name: String,
    /// The first line of the result the host stored for the call.
    result: Option<String>,
    position: Option<usize>,
}

/// The requests whose input holds `filter`: those of one run, where a rig has more than one.
/// Every request for an empty filter.
pub(super) fn requests_with(rig: &Rig, filter: &str) -> Vec<Recorded> {
    let mut requests = rig.mock.requests();
    requests.retain(|request| request.body["messages"].to_string().contains(filter));
    requests
}

/// What a continuation starts from: the requests the model has had, the checkpoints saved and
/// the calls the fixture's history holds. Taken before the message is sent.
pub(super) struct Start {
    pub(super) before: usize,
    pub(super) checkpoints: usize,
    calls: Vec<WireCall>,
}

impl Start {
    fn of(rig: &Rig, run: RunId) -> Self {
        Self::of_with(rig, run, "")
    }

    pub(super) fn of_with(rig: &Rig, run: RunId, filter: &str) -> Self {
        let requests = requests_with(rig, filter);
        let calls = wire_calls(&stored_messages(rig, run));
        // The wire's own call IDs are the host's: every call a request carried is in the history
        // under the same ID.
        for request in &requests {
            for id in tool_use_ids(request) {
                assert!(
                    calls.iter().any(|call| call.id == id),
                    "{id} is a call of the history"
                );
            }
        }
        Self {
            before: requests.len(),
            checkpoints: stored_checkpoints(rig, run).len(),
            calls,
        }
    }
}

/// The calls of a stored history, each with what it got back.
pub(super) fn wire_calls(raw: &[Value]) -> Vec<WireCall> {
    let mut calls: Vec<WireCall> = Vec::new();
    let mut offset = 0;
    let mut results: Vec<(String, String, usize)> = Vec::new();
    for message in raw.iter().filter(|message| message["role"] != "system") {
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") => calls.push(WireCall {
                    id: block["id"].as_str().unwrap().to_owned(),
                    name: block["name"].as_str().unwrap().to_owned(),
                    result: None,
                    position: None,
                }),
                Some("tool_result") => {
                    let text = match &block["content"] {
                        Value::String(text) => text.clone(),
                        parts => parts
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|part| part["text"].as_str())
                            .collect(),
                    };
                    let first = text.lines().next().unwrap_or_default().to_owned();
                    results.push((
                        block["tool_call_id"].as_str().unwrap().to_owned(),
                        first,
                        offset,
                    ));
                }
                _ => {}
            }
            offset += usize::from(matches!(
                block["type"].as_str(),
                Some("text" | "tool_use" | "tool_result")
            ));
        }
    }
    for call in &mut calls {
        if let Some((_, text, at)) = results.iter().find(|(id, ..)| *id == call.id) {
            call.result = Some(text.clone());
            call.position = Some(*at);
        }
    }
    calls
}

/// The checkpoint text shows each call the fixture made once, by the ID the old session's wire
/// gave it, with the result's class and the original position of the result and the
/// result's own text; a fixture that made no call leaves no record of one.
pub(super) fn assert_calls_recorded(text: &str, calls: &[WireCall]) {
    assert_eq!(
        text.matches("呼出し=\"").count(),
        calls.len(),
        "one record for each call of the fixture: {text}"
    );
    for call in calls {
        let key = format!("呼出し=\"{}\"", call.id);
        assert_eq!(text.matches(&key).count(), 1, "{key} once: {text}");
        let row = text.lines().find(|line| line.contains(&key)).unwrap();
        assert!(row.contains(&format!("名前=\"{}\"", call.name)), "{row}");
        if let (Some(result), Some(position)) = (&call.result, call.position) {
            assert!(row.contains("結果=completed"), "{row}");
            assert!(
                row.contains(&format!(
                    "原本=history_read(source=self, offset={position})"
                )),
                "{row}"
            );
            if row.starts_with("### ") {
                assert!(text.contains(&format!("> {result}")), "{text}");
            }
        }
    }
    if let Some(latest) = calls.iter().rev().find(|call| call.result.is_some()) {
        let key = format!("呼出し=\"{}\"", latest.id);
        let row = text.lines().find(|line| line.contains(&key)).unwrap();
        assert!(
            row.starts_with("### "),
            "the latest batch is drawn with its result: {row}"
        );
    }
}

/// The host's tool specs of the run's last request, as the runtime holds them.
fn host_tools_in(runtime: &runtime::AgentRuntime, run: RunId) -> Vec<providers::ToolSpec> {
    runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .and_then(|intent| intent.provider_input)
        .expect("the run's last provider input is held")
        .request
        .tools
}

/// The first request of the continued run's new session (B) and what is checked of it by every
/// test of a continuation: one user input and nothing else, no tool call or result of the
/// history on the wire, each of the fixture's calls recorded once with its ID, result and
/// position, the tool catalog the host has now (the real MCP listing of the new session and
/// the wire, each against the host's specs), one more checkpoint, one boundary of the finished
/// kind with the finding `unknown` says (and none otherwise), no mark left of the
/// continuation, and the next normal turn keeping what the host owns and reusing B's input.
/// Returns B's host texts.
async fn assert_continued(
    rig: &Rig,
    runtime: &runtime::AgentRuntime,
    events: &mut event_bus::EventReceiver,
    run: RunId,
    start: &Start,
    unknown: bool,
) -> Vec<String> {
    assert_continued_with("", rig, runtime, events, run, start, unknown).await
}

/// [`assert_continued`] over the requests [`requests_with`] `filter` names.
pub(super) async fn assert_continued_with(
    filter: &str,
    rig: &Rig,
    runtime: &runtime::AgentRuntime,
    events: &mut event_bus::EventReceiver,
    run: RunId,
    start: &Start,
    unknown: bool,
) -> Vec<String> {
    let before = start.before;
    let requests = requests_with(rig, filter);
    assert_eq!(requests.len(), before + 1, "B is the only request");
    let b = &requests[before];
    assert_eq!(b.message_count, 1, "{:?}", b.body["messages"]);
    let wire = serde_json::to_string(&b.body["messages"]).unwrap();
    assert!(
        !wire.contains("tool_use") && !wire.contains("tool_result"),
        "no call or result of the history reaches the new session: {wire}"
    );
    assert_eq!(
        wire_catalog(&requests[before - 1]),
        wire_catalog(b),
        "the CLI sends the host's catalog on both sides of the boundary"
    );
    assert_eq!(stored_checkpoints(rig, run).len(), start.checkpoints + 1);
    let texts = host_texts(b);
    assert_calls_recorded(&texts.join("\n"), &start.calls);
    let copy = rig.copy_of(run).unwrap();
    let binding = binding_of(&copy);
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(
        binding["transition"]["reasons"],
        json!(["finished", "compaction"])
    );
    assert_eq!(
        binding["transition"]["finding"],
        if unknown {
            json!("last_request_unknown")
        } else {
            Value::Null
        },
        "the finding says whether the last request is unknown"
    );
    assert_eq!(binding["pending"], json!([]));
    assert!(
        !copy.join("intent.json").exists(),
        "no mark of the continuation is left once the new session took the run over"
    );
    let listed = mcp_tools(&host_tools_in(runtime, run));
    assert!(listed.len() > 4, "the host tools and the runtime's own");
    assert_session_catalog(&copy, binding["session_id"].as_str().unwrap(), &listed, b);
    runtime
        .send_message(run, "the next normal turn".into())
        .unwrap();
    until_phase(events, run, AgentRunPhase::Waiting).await;
    let requests = requests_with(rig, filter);
    let (b, n) = (&requests[before], &requests[before + 1]);
    // The run's own instructions, which a lane root does not share with the fixture's chats.
    let instructions = instruction_blocks(&requests[before - 1]);
    assert_eq!(instructions.len(), 1, "{instructions:?}");
    assert_eq!(
        instruction_blocks(b),
        instructions,
        "the boundary keeps the run's instructions"
    );
    assert_eq!(host_continuity_broken_with(b, n, &instructions), None);
    assert!(
        reuses_previous_input(b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    assert_wire_carries(n, &listed);
    texts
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

fn intent_bytes(rig: &Rig) -> Vec<u8> {
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    std::fs::read(dir.join("intent.json")).expect("the mark is on disk")
}

// Given: a stopped SDK root whose continuation was started (a staged mark) but whose new session
//        never took the run over, so that nothing says whether the host committed the boundary
// When: its user sends a message, presses Continue, or resumes it
// Then: each is refused with a reason, nothing is sent and the mark is the bytes it was; the run
//       is neither started afresh nor summarized again
#[tokio::test(flavor = "multi_thread")]
async fn a_staged_mark_refuses_every_entry_and_stays_as_it_was() {
    let (rig, _, run) = stopped_chat().await;
    let [dir] = rig.run_dirs().try_into().expect("one run dir");
    std::fs::create_dir_all(&dir).unwrap();
    sdk::write_finished_mark_for_tests(
        &run.to_string(),
        Some(("boundary-planted", "ckpt-planted")),
        marked_input(),
    )
    .unwrap();
    let marked = intent_bytes(&rig);
    let before = rig.mock.requests().len();

    let refused = continue_with(&rig, run, "carry on");
    let Err(runtime::RuntimeError::RunRestoreFailed {
        reason: runtime::RunRestoreFailure::UnsupportedConfig(reason),
        ..
    }) = refused
    else {
        panic!("a message must be refused over a staged mark: {refused:?}");
    };
    assert!(reason.contains("was started"), "{reason}");
    assert!(reason.contains("nothing was sent"), "{reason}");
    let pressed = rig.runtime.resume_chat_observed(
        run,
        run_config(),
        rig.runtime.observe_chat_resume(run).confirming_stop(),
    );
    assert!(pressed.is_err(), "Continue is refused too: {pressed:?}");
    let resumed = rig.runtime.resume_chat(run, run_config());
    assert!(resumed.is_err(), "a plain resume is refused: {resumed:?}");
    assert_eq!(rig.mock.requests().len(), before, "nothing was sent");
    assert_eq!(intent_bytes(&rig), marked, "the mark is untouched");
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
// When: the user sends the message there, and then presses Continue with an empty composer
// Then: it is refused with the window as the reason while the mark is still pending: nothing is
//       sent, no checkpoint is made, the accepted input stays in the conversation once, and
//       Continue delivers nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_sdk_root_whose_summary_exceeds_the_window_is_refused_without_a_boundary() {
    let (rig, _, run) = mixed_errored_chat().await;
    let start = Start::of(&rig, run);
    rig.restart_sdk_host();
    let process = rig.next_process_with(false, |runtime| runtime.with_compaction(window_of(64)));
    let mut events = process.bus.subscribe();

    process
        .runtime
        .continue_goal(run, "after the error".into(), run_config())
        .unwrap();
    let reason = served_or_refused(&mut events, run)
        .await
        .expect_err("the summary does not fit the window");
    assert!(reason.contains("context window"), "{reason}");
    assert!(reason.contains("nothing was sent"), "{reason}");
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
    assert_eq!(stored_checkpoints(&rig, run).len(), start.checkpoints);
    assert!(sdk::pending_of(&run.to_string()).unwrap().is_some());
    let saved = serde_json::to_string(&stored_messages(&rig, run)).unwrap();
    assert_eq!(saved.matches("after the error").count(), 1);
    let marked = intent_bytes(&rig);

    let pressed = process.runtime.resume_chat_observed(
        run,
        run_config(),
        process.runtime.observe_chat_resume(run).confirming_stop(),
    );
    assert!(pressed.is_err(), "Continue delivers nothing: {pressed:?}");
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), start.before, "nothing was sent");
    assert_eq!(intent_bytes(&rig), marked, "the mark is untouched");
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
async fn unanswered_root() -> (Rig, event_bus::EventReceiver, RunId) {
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
