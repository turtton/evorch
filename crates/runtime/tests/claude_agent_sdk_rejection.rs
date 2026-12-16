//! A tool batch outside the host catalog that the Claude Code CLI itself rejected (ADR 0048,
//! "Calls outside the catalog"), through the real routing factory, runtime and agent loop, the
//! pinned bundle in the product sandbox and the offline loopback mock whose cache is derived from
//! the bytes it receives. Nothing here talks to a real account.
#![cfg(target_os = "linux")]
mod claude_agent_sdk_support;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::no_boundary::stored_messages;
use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;
use providers::provider::claude_agent_sdk as sdk;
use runtime::RunId;
use serde_json::Value;

/// The counting tolerance of ADR 0048: a follow-up may read this many tokens less than the
/// previous turn's whole input.
const TOLERANCE_TOKENS: usize = 32;

fn continues(previous: &Recorded, next: &Recorded) -> bool {
    next.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= previous.prompt_bytes
}

const PREFIX: &str = "<tool_use_error>Error: No such tool available: ";

fn blocks<'a>(message: &'a Value, kind: &str) -> Vec<&'a Value> {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == kind)
        .collect()
}

/// Why the wire of `request` does not carry the stored pair as it was recorded, if it does not:
/// the call and its result answer each other by the stored ID, the call keeps its input, and the
/// result is an error whose whole text is the stored text. Read from the request body, not from
/// the mock's summary of it.
fn pair_broken(request: &Recorded, id: &str, input: &Value, text: &str) -> Option<String> {
    let mut calls = Vec::new();
    let mut results = Vec::new();
    for message in &continuity::host_messages(request) {
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") if block["id"] == id => calls.push(block.clone()),
                Some("tool_result") if block["tool_use_id"] == id => results.push(block.clone()),
                _ => {}
            }
        }
    }
    let [call] = calls.as_slice() else {
        return Some(format!("{} calls with the stored ID", calls.len()));
    };
    let [result] = results.as_slice() else {
        return Some(format!("{} results with the stored ID", results.len()));
    };
    if call["input"] != *input {
        return Some("the call's input changed".into());
    }
    if result["is_error"] != true {
        return Some("the result is not an error".into());
    }
    let wire = match &result["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<String>(),
        _ => String::new(),
    };
    // The stored text is kept whole and first. Only what Claude Code itself appends after it (its
    // own `system-reminder` elements, which the SDK owns) may follow.
    let kept = wire.strip_prefix(text).is_some_and(|rest| {
        rest.is_empty()
            || (rest.starts_with(&format!("\n\n{}", continuity::REMINDER_OPEN))
                && rest.ends_with(continuity::REMINDER_CLOSE))
    });
    (!kept).then(|| format!("the result's text changed: {wire:?}"))
}

/// The stored pair of the one rejected batch: the call's ID and input, and the result's text.
fn stored_pair(history: &[Value]) -> (String, Value, String) {
    let at = history
        .iter()
        .position(|message| !blocks(message, "tool_use").is_empty())
        .expect("the pair was committed");
    let call = blocks(&history[at], "tool_use")[0];
    let result = blocks(&history[at + 1], "tool_result")[0];
    assert_eq!(result["tool_call_id"], call["id"]);
    assert_eq!(result["is_error"], true);
    (
        call["id"].as_str().unwrap().to_owned(),
        call["input"].clone(),
        result["content"][0]["text"].as_str().unwrap().to_owned(),
    )
}

/// `next` keeps what the host owns of `previous` (instructions, ordered catalog, every earlier
/// message as a prefix), and carries the stored pair intact. Both are read from the wire
/// independently of the mock's cache numbers.
fn assert_wire_continues(previous: &Recorded, next: &Recorded, pair: &(String, Value, String)) {
    assert_eq!(continuity::host_continuity_broken(previous, next), None);
    assert_eq!(pair_broken(next, &pair.0, &pair.1, &pair.2), None);
}

/// The same request with one piece of what the check reads altered.
fn altered(request: &Recorded, from: &str, to: &str) -> Recorded {
    let mut other = request.clone();
    other.body = serde_json::from_str(&request.body.to_string().replace(from, to)).unwrap();
    other
}
const CALL: &str = r#"go [call-tool:!GetTask:{"id":"1"}]"#;

/// Fails the saves of the pair that are checkpoints (the round's own save), and, with
/// `terminal`, the terminal save as well. Nothing else is touched.
fn reject_pair_saves(rig: &Rig, run: RunId, terminal: bool) {
    reject_saves(
        rig,
        run,
        3,
        if terminal {
            "NEW.terminal_phase IN ('Checkpoint', 'Error', 'Stopped')"
        } else {
            "NEW.terminal_phase = 'Checkpoint'"
        },
    );
}

/// Fails the saves of a record of `more` messages beyond the saved history (the new input, the
/// pair and so on) in `phases`.
fn reject_saves(rig: &Rig, run: RunId, more: i64, phases: &str) {
    let connection = rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db")).unwrap();
    // The saved history of the pair is the one of the turn before plus the new input, the
    // response and the one result.
    let before: i64 = connection
        .query_row(
            "SELECT message_count FROM run_contexts WHERE run_id = ?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TRIGGER reject_pair BEFORE UPDATE ON run_contexts \
             WHEN {phases} AND NEW.message_count = {} \
             BEGIN SELECT RAISE(ABORT, 'pair save rejected'); END;",
            before + more
        ))
        .unwrap();
}

/// Waits for the run to end as `phase` and returns the reason it gave.
async fn ended_with(
    events: &mut event_bus::EventReceiver,
    run: RunId,
    phase: AgentRunPhase,
) -> String {
    use event_bus::{EventKind, LifecycleEvent};
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = &event.kind
            && run_id == &run.to_string()
            && *to == phase
        {
            return reason.clone().unwrap_or_default();
        }
    }
}

// Given: the round that committed a pair could not save it
// When: the run ends
// Then: nothing was released (no request after the batch), the terminal save kept the pair, and
// no input to the run is continued afterwards (no request, no new session).
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_cannot_be_saved_is_not_released_and_is_never_continued() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-unsaved", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    reject_pair_saves(&rig, run, false);
    rig.runtime.send_message(run, CALL.into()).unwrap();
    let reason = ended_with(&mut events, run, AgentRunPhase::Error).await;
    assert!(reason.contains("not confirmed saved"), "{reason}");
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 2, "the batch was never released");
    let history = stored_messages(&rig, run);
    assert!(
        history
            .last()
            .is_some_and(|message| !blocks(message, "tool_result").is_empty()),
        "the terminal save kept the pair: {history:?}"
    );

    let outcome = continue_run(&rig, run, "again");
    assert!(is_continuation_refusal(&outcome), "{outcome:?}");
    let sent = rig.runtime.send_message(run, "again, by message".into());
    assert!(
        matches!(sent, Err(runtime::RuntimeError::RunTerminated { .. })),
        "{sent:?}"
    );
    assert_eq!(
        rig.mock.requests().len(),
        2,
        "nothing was sent for the new input"
    );
    assert!(rig.children().is_empty());
}

// Given: a chat that went through a rejected batch and its release, and whose core then stopped
// for a restart
// When: the next input arrives
// Then: the chat resumes from its own copy with the pair intact in the history, nothing is run or
// replayed, and the turn reuses the whole input of the one before.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_that_went_through_a_rejection_resumes_and_reuses_the_prefix() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-resume", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime.send_message(run, CALL.into()).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let before = stored_messages(&rig, run);
    assert_eq!(rig.mock.requests().len(), 3);
    let pair = stored_pair(&before);

    sdk::suspend_all().await;
    rig.settle().await;
    assert_eq!(sdk::live_sessions(), 0);
    assert!(rig.children().is_empty(), "{:?}", rig.children());

    rig.runtime
        .send_message(run, "third question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 4, "one request for the new input");
    assert!(continues(&requests[2], &requests[3]));
    // The resumed session sends the host's earlier input in order, the catalog unchanged and the
    // stored pair intact, and the next normal turn keeps the prefix the resume established.
    assert_wire_continues(&requests[2], &requests[3], &pair);
    let padded = altered(&requests[3], "</tool_use_error>", "</tool_use_error> ");
    assert!(pair_broken(&padded, &pair.0, &pair.1, &pair.2).is_some());
    let after = stored_messages(&rig, run);
    assert_eq!(after[..before.len()], before[..], "the pair is intact");
    assert_eq!(rig.executed.count(), 0, "nothing was run");
    rig.runtime
        .send_message(run, "fourth question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 5, "one request for the next normal turn");
    assert!(continues(&requests[3], &requests[4]));
    assert_wire_continues(&requests[3], &requests[4], &pair);
    assert_eq!(rig.executed.count(), 0, "nothing was run");
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

// Given: a rejected batch whose release request has reached the upstream and is not answered yet
// When: the operator stops the run
// Then: the run ends as stopped, no second request follows, nothing is sent for a later input and
// the history that ends in the committed pair is never continued.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_the_release_is_in_flight_ends_it_without_another_request() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-stop", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.mock.hold_response(3);
    rig.runtime.send_message(run, CALL.into()).unwrap();
    rig.mock.wait_requests(3).await;
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 3, "no request after the release");
    assert!(rig.children().is_empty(), "{:?}", rig.children());
    assert_eq!(sdk::live_sessions(), 0);
    let history = stored_messages(&rig, run);
    assert!(
        history
            .last()
            .is_some_and(|message| !blocks(message, "tool_result").is_empty()),
        "the history ends in the pair: {history:?}"
    );
    let outcome = continue_run(&rig, run, "again");
    assert!(
        matches!(&outcome, Err(runtime::RuntimeError::RunRestoreFailed { reason, .. })
            if format!("{reason:?}").contains("cannot be continued")),
        "{outcome:?}"
    );
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "nothing was sent for the new input"
    );
}

// Given: input that arrives while the release request is in flight
// When: the release is answered
// Then: the release request carried only the committed history (no input, no reminder), and the
// input goes out in the next round as a request of its own.
#[tokio::test(flavor = "multi_thread")]
async fn input_that_arrives_during_the_release_waits_for_the_round_after_it() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-late-input", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.mock.hold_response(3);
    rig.runtime.send_message(run, CALL.into()).unwrap();
    rig.mock.wait_requests(3).await;
    rig.runtime
        .send_message(run, "late-marker-5150".into())
        .unwrap();
    rig.mock.release();
    rig.mock.wait_requests(4).await;
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        !requests[2].body["messages"]
            .to_string()
            .contains("late-marker-5150")
    );
    assert!(
        requests[3].body["messages"]
            .to_string()
            .contains("late-marker-5150")
    );
    assert!(continues(&requests[2], &requests[3]));
}

// Given: a model that calls a tool the session does not have after a host tool's result
// When: the CLI rejects it
// Then: the run ends with the batch unanswered (it is outside the one case the host continues),
// nothing is released, and no tool is dispatched for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_batch_after_a_host_tool_is_not_continued() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-after-host", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(
            run,
            format!(r#"go [then-foreign] [call-tool:{READ}:{{"path":"a.txt"}}]"#),
        )
        .unwrap();
    let reason = ended_with(&mut events, run, AgentRunPhase::Error).await;
    assert!(reason.contains("outside the host catalog"), "{reason}");
    rig.settle().await;
    // The opening, the host batch and the request after its result that called the foreign tool.
    assert_eq!(rig.mock.requests().len(), 3, "the batch was never released");
    assert_eq!(rig.executed.count(), 1, "only the host tool ran");
    let history = serde_json::to_string(&stored_messages(&rig, run)).unwrap();
    assert!(!history.contains("sdk_unavailable_tool"));
    assert!(rig.children().is_empty());
}

// Given: a rejected batch whose one release request is answered with a 429
// When: the run ends
// Then: it is a request failure (no other member, no summary, no resend), the session is gone,
// and the history that ends in the committed pair is never continued.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_fails_is_a_request_failure_and_the_pair_is_never_continued() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-429", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    // The opening was request 1, the batch is 2, its release 3.
    rig.mock.rate_limit_response(3);
    rig.runtime.send_message(run, CALL.into()).unwrap();
    let reason = ended_with(&mut events, run, AgentRunPhase::Error).await;
    assert!(
        reason.contains("unknown outcome; it is not sent again"),
        "{reason}"
    );
    rig.settle().await;
    assert_eq!(rig.executed.count(), 0);
    assert!(rig.children().is_empty());
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "the release was sent once and never again"
    );
    let outcome = continue_run(&rig, run, "again");
    assert!(
        matches!(&outcome, Err(runtime::RuntimeError::RunRestoreFailed { reason, .. })
            if format!("{reason:?}").contains("cannot be continued")),
        "{outcome:?}"
    );
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "nothing was sent for the new input"
    );
}

// Given: a model response that carries a credential in the input of the rejected call
// When: the batch is reported
// Then: the run stops before the pair enters the history, nothing is released and nothing of the
// text reaches the stored history.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_batch_that_holds_a_credential_is_not_committed_or_released() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-secret", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let secret = format!("sk-{}", "Ab3dE5gH7jK9mN1pQ3sT5vX7zB9dF1hJ");
    rig.runtime
        .send_message(run, r#"go [call-tool:!GetTask:{"id":"@@key@@"}]"#.into())
        .unwrap();
    let reason = ended_with(&mut events, run, AgentRunPhase::Error).await;
    assert!(reason.contains("openai-style-key"), "{reason}");
    assert!(!reason.contains(&secret));
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 2, "the batch was never released");
    let history = serde_json::to_string(&stored_messages(&rig, run)).unwrap();
    assert!(
        !history.contains("sdk_unavailable_tool"),
        "no pair in the history"
    );
    assert!(!history.contains(&secret));
}

/// A new input to a finished chat, as the host delivers one to a saved thread.
fn continue_run(rig: &Rig, run: RunId, text: &str) -> Result<RunId, runtime::RuntimeError> {
    continue_run_on(&rig.runtime, run, text)
}

fn continue_run_on(
    runtime: &runtime::AgentRuntime,
    run: RunId,
    text: &str,
) -> Result<RunId, runtime::RuntimeError> {
    runtime.continue_goal(
        run,
        text.to_owned(),
        runtime::RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            model_preference: Some(runtime::ModelPreference {
                profile: PROFILE.into(),
                model: Some(MODEL.into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..Default::default()
        },
    )
}

/// The reason a stopped chat's session, which ended with the run (#1761), is refused for.
fn finished_refusal(outcome: Result<RunId, runtime::RuntimeError>) -> String {
    match outcome {
        Err(runtime::RuntimeError::RunRestoreFailed {
            reason: runtime::RunRestoreFailure::UnsupportedConfig(reason),
            ..
        }) if reason.contains("has finished") => reason,
        other => panic!("expected the refusal of a finished SDK run, got {other:?}"),
    }
}

/// Whether `outcome` is the refusal of a thread that stopped while a rejection was continued.
fn is_continuation_refusal(outcome: &Result<RunId, runtime::RuntimeError>) -> bool {
    matches!(outcome, Err(runtime::RuntimeError::RunRestoreFailed { reason, .. })
        if format!("{reason:?}").contains("cannot be continued"))
}

// Given: a rejected batch whose release request is in flight
// When: a side question (`/btw`) is asked of the run
// Then: whatever it answers or refuses, no request carries the batch, the pair or the rejection
// text, and the run's own release is the only request that does; the run then goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_side_question_during_the_release_never_carries_the_pair() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-btw", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.mock.hold_response(3);
    rig.runtime.send_message(run, CALL.into()).unwrap();
    rig.mock.wait_requests(3).await;
    let snapshot = rig.runtime.btw_snapshot(run).unwrap();
    // Answered from the confirmed position before the batch, as for any busy run.
    snapshot.ask("side question marker-btw-7").await.unwrap();
    rig.mock.release();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    let carrying: Vec<usize> = requests
        .iter()
        .enumerate()
        .filter(|(_, request)| {
            request.body["messages"]
                .to_string()
                .contains("No such tool")
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(carrying, [2], "only the run's own release carries the pair");
    let questions: Vec<_> = requests
        .iter()
        .filter(|request| {
            request.body["messages"]
                .to_string()
                .contains("marker-btw-7")
        })
        .collect();
    assert!(!questions.is_empty());
    for request in questions {
        let wire = request.body["messages"].to_string();
        assert!(
            !wire.contains("sdk_unavailable_tool") && !wire.contains("GetTask"),
            "the question's wire holds the batch: {wire}"
        );
    }
    assert_eq!(rig.executed.count(), 0);
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

// Given: a run whose batch request is in flight when its model selection is moved to another
// model of the same profile
// When: the CLI rejects the batch and the run is about to send the release
// Then: the release goes nowhere else: the run ends in an error with no request after the batch,
// the other model is never asked, and the pair is never continued.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_is_never_sent_to_another_model_than_the_one_that_holds_it() {
    const OTHER: &str = "claude-haiku-4-5";
    let rig = Rig::start_configured(|config| {
        let profile = config.providers.get_mut(PROFILE).unwrap();
        let mut entry = config::ModelEntryConfig::enabled(OTHER);
        entry.preset = Some("output-limit".into());
        profile.models.push(entry);
    })
    .await
    .with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-switch", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.mock.hold_response(2);
    rig.runtime.send_message(run, CALL.into()).unwrap();
    rig.mock.wait_requests(2).await;
    rig.runtime
        .set_model_preference(
            run,
            Some(runtime::ModelPreference {
                profile: PROFILE.into(),
                model: Some(OTHER.into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            }),
        )
        .unwrap();
    rig.mock.release();
    let reason = ended_with(&mut events, run, AgentRunPhase::Error).await;
    assert!(reason.contains("cannot be continued"), "{reason}");
    rig.settle().await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2, "no request after the batch");
    assert!(
        requests
            .iter()
            .all(|request| request.body["model"] != OTHER),
        "the other model was asked"
    );
    assert_eq!(rig.executed.count(), 0);
    assert_eq!(sdk::live_sessions(), 0);
    let outcome = continue_run(&rig, run, "again");
    assert!(is_continuation_refusal(&outcome), "{outcome:?}");
    assert_eq!(rig.mock.requests().len(), 2);
}

// Given: a rejected batch whose release request has reached the upstream and is not answered
// When: the core's clean stop retires the runs through the product's own steps (the capture missed
// its deadline, the runs are retired and joined, the SDK sessions are stopped and released)
// Then: no request follows the one in flight, no process is left and no session is live, the
// saved history ends in the pair, and a core that takes over refuses to continue it and sends
// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_retirement_while_the_release_is_in_flight_sends_nothing_more() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-retire", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.mock.hold_response(3);
    rig.runtime.send_message(run, CALL.into()).unwrap();
    rig.mock.wait_requests(3).await;

    let old = &rig.runtime;
    let attempt = old.begin_clean_stop().unwrap();
    // The stop's budget ran out with the request still in flight: the run is interrupted as it is.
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
    rig.settle().await;
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "no request after the one in flight"
    );
    assert!(rig.children().is_empty(), "{:?}", rig.children());
    assert_eq!(sdk::live_sessions(), 0);
    let history = stored_messages(&rig, run);
    assert!(
        history
            .last()
            .is_some_and(|message| !blocks(message, "tool_result").is_empty()),
        "the saved history ends in the pair: {history:?}"
    );

    // The core that takes over: host services over the same directories, the same storage.
    rig.restart_sdk_host();
    let next = rig.next_process(false);
    let outcome = continue_run_on(&next.runtime, run, "again");
    assert!(is_continuation_refusal(&outcome), "{outcome:?}");
    assert_eq!(
        rig.mock.requests().len(),
        3,
        "nothing was sent for the new input"
    );
    assert_eq!(sdk::live_sessions(), 0);
    assert_eq!(
        stored_messages(&rig, run),
        history,
        "the record is unchanged"
    );
}

// Given: the answer to the release calls a host tool, the run is stopped while that tool runs, and
// the terminal save that would commit the stopped batch fails
// When: the run has ended
// Then: the saved history still ends in the pair (the answer to the release is not committed),
// the request count is the one in flight, and the thread is never continued.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_the_answer_to_the_release_runs_a_tool_leaves_the_pair_unanswered() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-6a1", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let hold = rig.executed.hold_at(1);
    // The answer, its one result and the stopped record: five messages beyond the history before.
    reject_saves(&rig, run, 5, "NEW.terminal_phase = 'Stopped'");
    rig.runtime
        .send_message(run, format!("{CALL} [after-rejection:{READ}]"))
        .unwrap();
    hold.reached().await;
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    hold.release();
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), 3, "no request after the release");
    assert_eq!(rig.executed.count(), 1);
    let history = stored_messages(&rig, run);
    assert!(
        history
            .last()
            .is_some_and(|message| !blocks(message, "tool_result").is_empty())
            && !history.last().unwrap()["content"]
                .to_string()
                .contains("Mock"),
        "the history ends in the pair: {history:?}"
    );
    let outcome = continue_run(&rig, run, "again");
    assert!(is_continuation_refusal(&outcome), "{outcome:?}");
    assert_eq!(rig.mock.requests().len(), 3);
}

// Given: the answer to the release calls two host tools that run in waves of their own, the first
// is held and the second has not started
// When: the run is stopped
// Then: only the first tool was dispatched, the unfinished batch is not committed (the saved
// history ends in the pair), and the thread is never continued.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_between_two_waves_of_the_answer_to_the_release_leaves_the_pair_unanswered() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection-6a2", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.executed.run_alone();
    let hold = rig.executed.hold_at(1);
    rig.runtime
        .send_message(run, format!("{CALL} [after-rejection-two:{READ}]"))
        .unwrap();
    hold.reached().await;
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    hold.release();
    rig.settle().await;
    assert_eq!(
        rig.executed.count(),
        1,
        "the second call never started: {:?}",
        rig.executed.calls()
    );
    assert_eq!(rig.mock.requests().len(), 3);
    let history = stored_messages(&rig, run);
    assert!(
        history
            .last()
            .is_some_and(|message| !blocks(message, "tool_result").is_empty())
            && history
                .iter()
                .filter(|message| message["role"] == "assistant")
                .all(|message| !blocks(message, "tool_use")
                    .iter()
                    .any(|call| call["name"] == READ)),
        "neither call of the answer was committed: {history:?}"
    );
    let outcome = continue_run(&rig, run, "again");
    assert!(is_continuation_refusal(&outcome), "{outcome:?}");
    assert_eq!(rig.mock.requests().len(), 3);
}

// Given: the answer to the release is text and the checkpoint save that ends its round fails
// When: the run ends in an error
// Then: the terminal save commits the answer, the pair is no longer the end of the history, and a
// new input is judged as it is for a stopped chat that never had a rejection: both are refused
// for the ended SDK session (#1761), not for the rejection.
#[tokio::test(flavor = "multi_thread")]
async fn a_committed_answer_to_the_release_ends_the_window_even_when_its_round_save_fails() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    // The control: a stopped chat with no rejection, continued with a new input.
    let plain = rig.chat("sdk-rejection-6b-control", "first question");
    until_phase(&mut events, plain, AgentRunPhase::Waiting).await;
    rig.runtime
        .stop(plain, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, plain, AgentRunPhase::Stopped).await;
    rig.settle().await;
    let control =
        finished_refusal(continue_run(&rig, plain, "again")).replace(&plain.to_string(), "RUN");
    let requests = rig.mock.requests().len();

    let run = rig.chat("sdk-rejection-6b", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    // The new input, the pair, the answer.
    reject_saves(&rig, run, 4, "NEW.terminal_phase = 'Checkpoint'");
    rig.runtime.send_message(run, CALL.into()).unwrap();
    let ended = ended_with(&mut events, run, AgentRunPhase::Error).await;
    assert!(ended.contains("not confirmed saved"), "{ended}");
    rig.settle().await;
    assert_eq!(rig.mock.requests().len(), requests + 3);
    let history = stored_messages(&rig, run);
    assert!(
        history
            .last()
            .is_some_and(|message| message["role"] == "assistant"),
        "the answer is the end of the history: {history:?}"
    );
    let reason =
        finished_refusal(continue_run(&rig, run, "again")).replace(&run.to_string(), "RUN");
    assert_eq!(reason, control, "continued as a chat that had no rejection");
}

// Given: a chat whose first turn makes the model call a tool the session does not have
// When: the CLI rejects it, the run commits the pair, releases it once and the model answers
// Then: the history holds the reserved-name call and the CLI's own text for the same ID, nothing
// was dispatched or sent to MCP, exactly two requests were sent, the release request reuses the
// whole previous input and so does the next normal turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_batch_is_committed_once_released_once_and_the_chat_goes_on() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-rejection", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run, r#"go [call-tool:!GetTask:{"id":"1"}]"#.into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(rig.executed.count(), 0, "nothing is dispatched");
    let requests = rig.mock.requests();
    assert_eq!(
        requests.len(),
        3,
        "the opening, the batch and its one release"
    );
    assert!(continues(&requests[0], &requests[1]));
    assert!(continues(&requests[1], &requests[2]));
    assert_eq!(requests[1].body["tools"], requests[2].body["tools"]);

    let history = stored_messages(&rig, run);
    let at = history
        .iter()
        .position(|message| !blocks(message, "tool_use").is_empty())
        .expect("the pair was committed");
    let call = blocks(&history[at], "tool_use")[0];
    assert_eq!(call["name"], providers::SDK_UNAVAILABLE_TOOL);
    assert_eq!(call["input"], serde_json::json!({"id": "1"}));
    let result = blocks(&history[at + 1], "tool_result")[0];
    assert_eq!(result["tool_call_id"], call["id"]);
    assert_eq!(result["is_error"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(PREFIX),
        "{result}"
    );
    assert!(
        history[at + 2..]
            .iter()
            .any(|message| message["role"] == "assistant"),
        "the release was answered and committed"
    );
    // The wire, independently of the mock's cache numbers: the release carries the host's input
    // and the ordered catalog as a prefix of the batch request, and the stored pair (ID, error
    // flag, whole text) is what the release request answers the call with.
    let pair = stored_pair(&history);
    assert_eq!(
        pair_broken(&requests[1], &pair.0, &pair.1, &pair.2),
        Some("0 calls with the stored ID".into()),
        "the batch request does not carry the pair yet"
    );
    assert_wire_continues(&requests[1], &requests[2], &pair);

    rig.runtime
        .send_message(run, "second question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 4);
    assert!(continues(&requests[2], &requests[3]));
    assert_eq!(requests[2].body["tools"], requests[3].body["tools"]);
    assert_wire_continues(&requests[2], &requests[3], &pair);
    // Negative controls: each of these alterations must be seen.
    let rewritten = altered(
        &requests[3],
        PREFIX,
        "<tool_use_error>Error: No such tool: ",
    );
    assert!(continuity::host_continuity_broken(&requests[2], &rewritten).is_some());
    let padded = altered(&requests[3], "</tool_use_error>", "</tool_use_error> ");
    assert!(pair_broken(&padded, &pair.0, &pair.1, &pair.2).is_some());
    let other_input = serde_json::json!({"id": "2"});
    assert!(pair_broken(&requests[3], &pair.0, &other_input, &pair.2).is_some());
    let mut reordered = requests[3].clone();
    let tools = reordered.body["tools"].as_array_mut().unwrap();
    tools.push(serde_json::json!({"name": "extra"}));
    assert!(continuity::host_continuity_broken(&requests[2], &reordered).is_some());
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}
