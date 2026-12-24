//! A root run that finished (Done, Error or Stopped) after the Claude Agent SDK backend answered
//! it is continued in place by a message of its user: one host summary starts a new SDK session
//! of the same run. The real routing factory, runtime and agent loop run against the pinned
//! bundle in the product sandbox and the offline loopback mock, whose cache is derived from the
//! input it receives. No test here waits on a clock: each one waits for an event.
use super::*;
use runtime::budget_tracker::{BudgetSettings, ResourceLimit};
use runtime::{Role, RuntimeError, StopScope};

fn continue_with(rig: &Rig, run: RunId, text: &str) -> Result<RunId, RuntimeError> {
    rig.runtime.continue_goal(run, text.into(), run_config())
}

/// The root chat run, answered once with a tool call, then stopped and fully released.
async fn stopped_chat() -> (Rig, event_bus::EventReceiver, RunId) {
    let rig = Rig::start().await.with_storage();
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

/// The first request of the continued run's new session (B) and what is checked of it by every
/// test of a continuation: one user input and nothing else, no tool call or result of the
/// history on the wire, the tool catalog the host has now, one more checkpoint, one boundary of
/// the finished kind, no mark left of the continuation, and the next normal turn reusing B's
/// input. Returns B's host texts.
async fn assert_continued(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    run: RunId,
    before: usize,
    checkpoints: usize,
) -> Vec<String> {
    let requests = rig.mock.requests();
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
    assert_eq!(stored_checkpoints(rig, run).len(), checkpoints + 1);
    let texts = host_texts(b);
    let copy = rig.copy_of(run).unwrap();
    let binding = binding_of(&copy);
    assert_eq!(binding["transition"]["method"], "host_summary");
    assert_eq!(
        binding["transition"]["reasons"],
        json!(["finished", "compaction"])
    );
    assert_eq!(binding["pending"], json!([]));
    assert!(
        !copy.join("intent.json").exists(),
        "no mark of the continuation is left once the new session took the run over"
    );
    turn(rig, events, run, "the next normal turn").await;
    let requests = rig.mock.requests();
    let (b, n) = (&requests[before], &requests[before + 1]);
    assert_eq!(host_continuity_broken(b, n), None);
    assert!(
        reuses_previous_input(b, n),
        "N reused {} of {} bytes",
        n.cached_bytes,
        b.prompt_bytes
    );
    texts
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
    let before = rig.mock.requests().len();
    let checkpoints = stored_checkpoints(&rig, run).len();

    continue_with(&rig, run, "carry on").unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;

    let texts = assert_continued(&rig, &mut events, run, before, checkpoints).await;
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
    let rig = Rig::start().await.with_storage();
    let done = rig.spawn(GOAL);
    rig.finish(done).await;
    rig.settle().await;
    let mut events = rig.bus.subscribe();
    let before = rig.mock.requests().len();
    let checkpoints = stored_checkpoints(&rig, done).len();
    rig.runtime
        .continue_goal(done, "after done".into(), goal_config())
        .unwrap();
    until_phase(&mut events, done, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &mut events, done, before, checkpoints).await;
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
    let rig = Rig::start().await.with_storage();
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
    let before = rig.mock.requests().len();
    let checkpoints = stored_checkpoints(&rig, errored).len();
    continue_with(&rig, errored, "after the error").unwrap();
    until_phase(&mut events, errored, AgentRunPhase::Waiting).await;
    let texts = assert_continued(&rig, &mut events, errored, before, checkpoints).await;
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
