//! A tool batch outside the host catalog that the Claude Code CLI itself rejected (ADR 0048,
//! "Calls outside the catalog"), through the real routing factory, runtime and agent loop, the
//! pinned bundle in the product sandbox and the offline loopback mock whose cache is derived from
//! the bytes it receives. Nothing here talks to a real account.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod claude_agent_sdk_support;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use claude_agent_sdk_support::mock::Recorded;
use claude_agent_sdk_support::no_boundary::owner_of;
use claude_agent_sdk_support::no_boundary::stored_messages;
use claude_agent_sdk_support::outside_catalog::{
    assert_continues, assert_continues_with, assert_identity, assert_mcp_listings,
    assert_no_diag_in_wire, assert_pairs_kept, assert_reason_shape, assert_resumes,
    assert_resumes_with, blocks, continues, details, host_affinity, host_mcp_listing, observed,
    outside, outside_diagnostics, pair_broken, reserved_pairs, run_diagnostics, run_mcp_listing,
};
use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;
use providers::provider::claude_agent_sdk as sdk;
use runtime::RunId;
use serde_json::Value;

const PREFIX: &str = "<tool_use_error>Error: No such tool available: ";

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

/// The user's message continues a finished SDK root in place: one host summary starts its new
/// session. Returns the host's text of that one request.
async fn continued_by_a_summary(rig: &Rig, run: RunId) -> String {
    let before = rig.mock.requests().len();
    let mut events = rig.bus.subscribe();
    continue_run(rig, run, "again")
        .expect("a finished SDK root is continued by its user's message");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(
        requests.len(),
        before + 1,
        "one request starts the new session"
    );
    let first = serde_json::to_string(&requests[before].body["messages"]).unwrap();
    rig.runtime
        .send_message(run, "the next normal turn".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), before + 2, "one request for the next turn");
    continuity::assert_next_turn_reuses(&requests[before], &requests[before + 1]);
    first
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
#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
    ignore = "a clean stop needs Linux or aarch64-darwin"
)]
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
// new input is judged as it is for a stopped chat that never had a rejection: both are continued
// in place by one host summary of the ended SDK session, not refused for the rejection.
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
    let control = continued_by_a_summary(&rig, plain).await;
    let mut after_control = rig.bus.subscribe();
    rig.runtime
        .stop(plain, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut after_control, plain, AgentRunPhase::Stopped).await;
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
    let continued = continued_by_a_summary(&rig, run).await;
    for text in [&control, &continued] {
        assert!(text.contains("[COMPACTION CHECKPOINT "), "{text}");
        assert!(text.contains("again"), "{text}");
    }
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

// ---------------------------------------------------------------------------------------------
// A batch outside the catalog is held wherever the design says (ADR 0048, "Calls outside the
// catalog"): the host records the CLI's own rejection, releases it once, and the chat goes on.
// ---------------------------------------------------------------------------------------------

/// A run on the rig whose bundle records what the MCP server saw, with a second subscriber that
/// keeps every event for the diagnostics of the batch.
struct Scenario {
    rig: Rig,
    events: event_bus::EventReceiver,
    diagnostics: event_bus::EventReceiver,
}

impl Scenario {
    async fn start() -> Self {
        let rig = Rig::start_observing_mcp().await.with_storage();
        let (events, diagnostics) = (rig.bus.subscribe(), rig.bus.subscribe());
        Self {
            rig,
            events,
            diagnostics,
        }
    }

    async fn waiting(&mut self, run: RunId) {
        until_phase(&mut self.events, run, AgentRunPhase::Waiting).await;
    }

    fn history(&self, run: RunId) -> Vec<Value> {
        stored_messages(&self.rig, run)
    }

    fn copy(&self, run: RunId) -> std::path::PathBuf {
        self.rig.copy_of(run).expect("the run's copy")
    }

    /// The run's binding record, as the SDK client keeps it with the run's copy.
    fn binding(&self, run: RunId) -> Value {
        serde_json::from_slice(&std::fs::read(self.copy(run).join("binding.json")).unwrap())
            .unwrap()
    }

    /// The MCP server saw nothing of a batch outside the catalog: of the calls it received and
    /// the ones it handled, only `host_calls` (by tool name) were host calls, and it was told to
    /// let go `released` times.
    fn assert_mcp(&self, run: RunId, host_calls: &[&str], released: usize) {
        self.assert_mcp_calls(run, host_calls, released);
        assert_mcp_listings(
            &mcp_lists(&self.copy(run)),
            &host_mcp_listing(&self.rig, run),
        );
    }

    /// [`Self::assert_mcp`] without the catalog, for the roles that lack some test tools.
    fn assert_mcp_calls(&self, run: RunId, host_calls: &[&str], released: usize) {
        let copy = self.copy(run);
        for file in ["mcp-received.jsonl", "mcp-calls.jsonl"] {
            let seen = observed(&copy, file);
            let names: Vec<&str> = seen
                .iter()
                .filter_map(|line| line["name"].as_str())
                .collect();
            assert_eq!(names, host_calls, "{file}: {seen:?}");
        }
        assert_eq!(observed(&copy, "mcp-released.jsonl").len(), released);
    }

    /// The MCP server lists the run's own tool specs, `delegate` among them.
    fn assert_delegate_catalog(&self, run: RunId) {
        let listing = run_mcp_listing(&self.rig, run);
        let tools = listing.as_array().expect("a catalog");
        assert!(tools.iter().any(|tool| tool["name"] == "delegate"));
        assert_mcp_listings(&mcp_lists(&self.copy(run)), &listing);
    }

    /// The diagnostics of the batch so far, as their details.
    fn diagnostic_details(&mut self, run: RunId) -> Vec<String> {
        let diagnostics = outside_diagnostics(&mut self.diagnostics, run);
        details(&diagnostics)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    async fn stop(&mut self, run: RunId) {
        self.rig
            .runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        until_phase(&mut self.events, run, AgentRunPhase::Stopped).await;
        self.rig.settle().await;
    }
}

// Given: a new session whose first request makes the model call a tool the session does not have
// When: the CLI rejects it
// Then: the host records the pair, releases it once, and the chat goes on: nothing is run or sent
// to MCP, the wire keeps every earlier input (and the stored pair) as a prefix and reads it back
// from the cache, the identity is the run's, and the chat resumes from its own copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_on_a_new_session_is_held_and_released_once() {
    let mut t = Scenario::start().await;
    let run = t.rig.chat("sdk-outside-fresh", CALL);
    t.waiting(run).await;
    assert_eq!(t.rig.executed.count(), 0, "nothing is dispatched");
    let pairs = reserved_pairs(&t.history(run));
    assert_eq!(pairs.len(), 1, "one pair, from the CLI's own text");
    assert!(pairs[0].2.starts_with(PREFIX), "{pairs:?}");
    t.assert_mcp(run, &[], 1);
    t.rig
        .runtime
        .send_message(run, "second question".into())
        .unwrap();
    t.waiting(run).await;
    let wire = t.rig.mock.requests();
    assert_eq!(wire.len(), 3, "the batch, its release, the next turn");
    assert_continues(&wire[0], &wire[1], &pairs);
    assert_continues(&wire[1], &wire[2], &pairs);
    assert!(pair_broken(&wire[0], &pairs[0].0, &pairs[0].1, &pairs[0].2).is_some());
    assert_eq!(wire[0].body["tools"], wire[1].body["tools"]);
    assert_eq!(wire[1].body["tools"], wire[2].body["tools"]);
    assert_identity(&wire, &host_affinity(&t.rig, run), run);
    assert_no_diag_in_wire(&wire);
    let seen = t.diagnostic_details(run);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=fresh input=turn position=empty streak=1 "
        ) && seen[0].ends_with(" call1=bare:GetTask"),
        "{seen:?}"
    );
    assert_resumes(&t.rig, &mut t.events, run, &pairs).await;
    t.stop(run).await;
}

// Given: a model that calls a tool the session does not have after a host tool's result
// When: the CLI rejects the batch
// Then: the host tool ran once, the batch is held and released once, the chat goes on, and both
// the host call and the stored pair are in every later request exactly once, with the wire
// continuing from request to request.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_after_a_host_result_is_held_and_released_once() {
    let mut t = Scenario::start().await;
    let run = t.rig.chat("sdk-outside-results", "first question");
    t.waiting(run).await;
    t.rig
        .runtime
        .send_message(
            run,
            format!(r#"go [then-foreign] [call-tool:{READ}:{{"path":"a.txt"}}]"#),
        )
        .unwrap();
    t.waiting(run).await;
    assert_eq!(t.rig.executed.count(), 1, "only the host tool ran");
    let history = t.history(run);
    let pairs = reserved_pairs(&history);
    assert_eq!(pairs.len(), 1);
    t.assert_mcp(run, &[READ], 1);
    t.rig
        .runtime
        .send_message(run, "second question".into())
        .unwrap();
    t.waiting(run).await;
    let wire = t.rig.mock.requests();
    assert_eq!(
        wire.len(),
        5,
        "first, the host call, the batch, its release, next"
    );
    let host_call = history
        .iter()
        .flat_map(|message| blocks(message, "tool_use"))
        .find(|call| call["name"] == READ)
        .expect("the host call is stored");
    let host_call = host_call["id"].as_str().unwrap();
    for request in &wire[2..=4] {
        let messages = continuity::host_messages(request);
        let count = |kind: &str, key: &str| {
            messages
                .iter()
                .flat_map(|message| blocks(message, kind))
                .filter(|block| block[key] == host_call)
                .count()
        };
        assert_eq!(count("tool_use", "id"), 1, "the host call, once");
        assert_eq!(count("tool_result", "tool_use_id"), 1, "its result, once");
        assert!(request.body.to_string().contains("contents of a.txt"));
    }
    assert_continues(&wire[1], &wire[2], &[]);
    assert_continues(&wire[2], &wire[3], &pairs);
    assert_continues(&wire[3], &wire[4], &pairs);
    assert_identity(&wire, &host_affinity(&t.rig, run), run);
    assert_no_diag_in_wire(&wire);
    let seen = t.diagnostic_details(run);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=live input=results position=none streak=1 "
        ),
        "{seen:?}"
    );
    assert_resumes(&t.rig, &mut t.events, run, &pairs).await;
    t.stop(run).await;
}

// Given: a model that answers every release with a batch outside the catalog again
// When: the third such batch in a row arrives
// Then: the first two are held and released (nothing run or sent to MCP), the third ends the run
// with the fixed text, the reason code and the names within the bounds of the design, no request
// follows it, and the history that ends in the committed pair is never continued.
#[tokio::test(flavor = "multi_thread")]
async fn the_third_batch_outside_the_catalog_in_a_row_ends_the_run_naming_the_limit() {
    let mut t = Scenario::start().await;
    let run = t.rig.chat("sdk-outside-limit", "first question");
    t.waiting(run).await;
    let names: Vec<String> = (1..=8).map(|n| format!("T{n}{}", "x".repeat(62))).collect();
    let many = names
        .iter()
        .map(|name| format!("!{name}"))
        .collect::<Vec<_>>()
        .join(",");
    // The first question was request 1; the third batch's answer is the fourth request.
    t.rig.mock.hold_response(4);
    t.rig
        .runtime
        .send_message(
            run,
            format!(r#"go [after-rejection-many:{many}] [call-tool:!GetTask:{{"id":"1"}}]"#),
        )
        .unwrap();
    t.rig.mock.wait_requests(4).await;
    t.assert_mcp(run, &[], 2);
    let pairs = reserved_pairs(&t.history(run));
    assert_eq!(
        pairs.len(),
        9,
        "the one call and the eight of the second batch"
    );
    t.rig.mock.release();
    let reason = ended_with(&mut t.events, run, AgentRunPhase::Error).await;
    let first = format!("T1{}~", "x".repeat(21));
    assert_reason_shape(&reason, "consecutive_limit", &first, false);
    assert!(reason.contains("more"), "{reason}");
    t.rig.settle().await;
    let wire = t.rig.mock.requests();
    assert_eq!(wire.len(), 4, "no request after the third batch");
    assert_eq!(t.rig.executed.count(), 0);
    assert_continues(&wire[1], &wire[2], &pairs[..1]);
    assert_continues(&wire[2], &wire[3], &pairs);
    assert_no_diag_in_wire(&wire);
    let seen = t.diagnostic_details(run);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=live input=turn position=confirmed streak=1 "
        ),
        "{seen:?}"
    );
    assert!(
        seen[1].starts_with(
            "outcome=held reason=none origin=live input=release position=none streak=2 "
        ),
        "{seen:?}"
    );
    assert!(
        seen[2].starts_with("outcome=refused reason=consecutive_limit origin=live input=release position=none streak=2 "),
        "{seen:?}"
    );
    assert!(seen[2].contains(" calls=8 "), "{seen:?}");
    for (index, name) in names.iter().enumerate() {
        assert!(
            seen[2].contains(&format!(" call{}=bare:{name}", index + 1)),
            "the whole name is in the diagnostic: {seen:?}"
        );
    }
    let outcome = continue_run(&t.rig, run, "again");
    assert!(is_continuation_refusal(&outcome), "{outcome:?}");
    assert_eq!(t.rig.mock.requests().len(), 4);
}

// Given: a model that repeats the ID and input of a host call it already made, in the answer to
// a call that followed a released batch
// When: the host reads the answer
// Then: nothing of it runs or is recorded, the run ends, and only the two host calls before it
// ran (the MCP server saw nothing of the repeat before the answer was withheld).
#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_call_id_after_a_release_is_not_run() {
    let mut t = Scenario::start().await;
    let run = t.rig.chat("sdk-outside-reuse", "first question");
    t.waiting(run).await;
    // Request 5 is the one whose answer repeats the first host call.
    t.rig.mock.hold_response(5);
    t.rig
        .runtime
        .send_message(
            run,
            format!(
                r#"go [reuse-first-call] [then-foreign] [after-rejection:{READ}] [call-tool:{READ}:{{"path":"a.txt"}}]"#
            ),
        )
        .unwrap();
    t.rig.mock.wait_requests(5).await;
    let calls = t.rig.executed.calls();
    assert_eq!(
        calls
            .iter()
            .map(|(name, input)| (name.as_str(), input["path"].as_str().unwrap()))
            .collect::<Vec<_>>(),
        [(READ, "a.txt"), (READ, "a")]
    );
    t.assert_mcp(run, &[READ, READ], 1);
    t.rig.mock.release();
    let reason = ended_with(&mut t.events, run, AgentRunPhase::Error).await;
    assert_eq!(
        reason, "The SDK response repeats a tool call ID the run already used; it is not run",
        "the host's own check ended the run"
    );
    t.rig.settle().await;
    assert_eq!(t.rig.executed.calls(), calls, "the repeat ran nothing");
    // Whatever the CLI itself asks for after the repeat (the bridge turns its MCP call away and
    // the CLI goes on until the session is stopped) is not the host's request: it is not counted.
    let history = t.history(run);
    let last = history.last().expect("a history");
    assert!(
        !blocks(last, "tool_result").is_empty() && blocks(last, "tool_use").is_empty(),
        "the history ends in the last host result: {last}"
    );
    let ids: Vec<&str> = history
        .iter()
        .flat_map(|message| blocks(message, "tool_use"))
        .filter_map(|call| call["id"].as_str())
        .collect();
    let distinct: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(
        ids.len(),
        distinct.len(),
        "no call ID is in the history twice"
    );
}

// Given: a chat that was suspended and is resumed from its own copy
// When: its next input makes the model call a tool the session does not have
// Then: the batch is held on the resumed session (the same SDK session, its position confirmed)
// and released once, and the wire continues across the resume, the batch and the next turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_on_a_resumed_session_is_held_and_released_once() {
    let mut t = Scenario::start().await;
    let run = t.rig.chat("sdk-outside-resumed", "first question");
    t.waiting(run).await;
    let first = t.rig.mock.requests();
    let session = owner_of(&first[0]);
    sdk::suspend_all().await;
    t.rig.settle().await;
    t.rig.runtime.send_message(run, CALL.into()).unwrap();
    t.waiting(run).await;
    assert_eq!(t.rig.executed.count(), 0);
    let pairs = reserved_pairs(&t.history(run));
    assert_eq!(pairs.len(), 1);
    t.assert_mcp(run, &[], 1);
    t.rig
        .runtime
        .send_message(run, "second question".into())
        .unwrap();
    t.waiting(run).await;
    let wire = t.rig.mock.requests();
    assert_eq!(wire.len(), 4, "first, the batch, its release, next");
    for request in &wire {
        assert_eq!(owner_of(request), session, "the same SDK session");
    }
    assert_continues(&wire[0], &wire[1], &[]);
    assert_continues(&wire[1], &wire[2], &pairs);
    assert_continues(&wire[2], &wire[3], &pairs);
    assert_identity(&wire, &host_affinity(&t.rig, run), run);
    assert_no_diag_in_wire(&wire);
    let seen = t.diagnostic_details(run);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=resumed input=turn position=confirmed streak=1 "
        ),
        "{seen:?}"
    );
    t.stop(run).await;
}

/// The model of the second member of the worker chain.
const OTHER: &str = "claude-opus-5-5";

// Given: a run on the first member of its worker chain, whose chain is then reconfigured so that
// the member it is pinned to is gone, and a first input after that which makes the model call a
// tool the session does not have
// When: the session resumes in place for the next member and the CLI rejects the batch
// Then: the batch is held on the moved session (its position confirmed), released once to that
// same member, and the next turn keeps the whole input of the release (the member's first request
// restarts the cache, so only the turn after the release is held to the prefix).
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_on_a_moved_session_is_held_and_released_once() {
    use runtime::compose::SwitchableModel;
    fn chain(config: &mut config::Config, members: &[&str]) {
        config
            .providers
            .get_mut(PROFILE)
            .unwrap()
            .models
            .push(config::ModelEntryConfig::enabled(OTHER));
        let mut second = config.routing.routes["worker"][0].clone();
        second.model = Some(OTHER.into());
        config.routing.routes.insert("opus".into(), vec![second]);
        config.agents.worker.base.models = members
            .iter()
            .map(|route| config::ChainEntryConfig::route(*route))
            .collect();
    }
    let mock = mock::Mock::start().await;
    let dir = test_socket_dir::SplitDir::new();
    let ca = dir.sockets().join("mock-ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = sandbox::SpawnLedger::new();
    let work_base = dir.sockets().join("sdk");
    sdk::install_host_services(ledger.clone(), &work_base).unwrap();
    let bus = std::sync::Arc::new(event_bus::EventBus::new(2048));
    let mut started = config_with(sdk_profile_on(&mock, ca.clone(), observed_bundle_dir()));
    chain(&mut started, &["worker", "opus"]);
    let mut reconfigured = config_with(sdk_profile_on(&mock, ca, observed_bundle_dir()));
    chain(&mut reconfigured, &["opus"]);
    let live = std::sync::Arc::new(SwitchableModel::new(
        compose_model(&started, &bus).expect("the SDK profile composes"),
    ));
    let executed = std::sync::Arc::new(Executed::default());
    let mut executor = tools::ToolExecutor::new(bus.clone());
    for tool in host_tools(&executed) {
        executor.register(tool).unwrap();
    }
    let runtime =
        runtime::AgentRuntime::new(bus.clone(), std::sync::Arc::new(executor), live.clone())
            .with_system_prompts(prompts());
    let rig = Rig {
        runtime,
        bus: bus.clone(),
        mock,
        ledger,
        executed,
        dir,
        work_base,
        db: None,
        reader: None,
        bundle: observed_bundle_dir(),
    }
    .with_storage();
    let (events, diagnostics) = (rig.bus.subscribe(), rig.bus.subscribe());
    let mut t = Scenario {
        rig,
        events,
        diagnostics,
    };
    let run = t
        .rig
        .runtime
        .delegate_chat(
            "sdk-outside-moved",
            runtime::Role::Worker,
            "first question".into(),
            runtime::RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    t.waiting(run).await;
    let session = owner_of(&t.rig.mock.requests()[0]);
    live.replace(compose_model(&reconfigured, &t.rig.bus).expect("the SDK profile composes"));
    t.rig.runtime.send_message(run, CALL.into()).unwrap();
    t.waiting(run).await;
    assert_eq!(t.rig.executed.count(), 0);
    let pairs = reserved_pairs(&t.history(run));
    assert_eq!(pairs.len(), 1);
    t.assert_mcp(run, &[], 1);
    t.rig
        .runtime
        .send_message(run, "second question".into())
        .unwrap();
    t.waiting(run).await;
    let wire = t.rig.mock.requests();
    assert_eq!(wire.len(), 4, "first, the batch, its release, next");
    assert_eq!(wire[0].body["model"], MODEL);
    for request in &wire[1..] {
        assert_eq!(request.body["model"], OTHER, "the member's own model");
        assert_eq!(owner_of(request), session, "the same SDK session");
    }
    // B to F, on the host's own input and independent of what the cache read: the instructions,
    // the ordered catalog and every earlier message are carried into the release unchanged.
    assert_eq!(continuity::host_continuity_broken(&wire[1], &wire[2]), None);
    assert_pairs_kept(&wire[2], &pairs);
    assert_continues(&wire[2], &wire[3], &pairs);
    assert_no_diag_in_wire(&wire);
    assert_eq!(
        host_affinity(&t.rig, run),
        run.to_string(),
        "the logical affinity is the run's"
    );
    let all = run_diagnostics(&mut t.diagnostics, run);
    let moved = all
        .iter()
        .filter(|diagnostic| diagnostic.detail.contains("resumed in place for member"))
        .count();
    assert_eq!(moved, 1, "{all:?}");
    let seen: Vec<String> = details(&outside(all))
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=moved input=turn position=confirmed streak=1 "
        ),
        "{seen:?}"
    );
    t.stop(run).await;
}

// ---------------------------------------------------------------------------------------------
// The first request of a new session after an allowed compaction (B) is held like any other
// first request, and released only after its answer is saved and acknowledged.
// ---------------------------------------------------------------------------------------------

/// A run on the observing rig with manual compaction on, after four turns, and a second
/// subscriber that keeps every event for the diagnostics: the next input is the one that
/// compacts and opens the new session with B.
async fn before_compaction(role: runtime::Role) -> (Scenario, RunId) {
    let mut rig = Rig::start_observing_mcp().await.with_storage();
    rig.runtime = rig.runtime.with_compaction(config::CompactionConfig {
        keep_recent_tokens: 128,
        summarizer: config::SummarizerKind::Structural,
        ..Default::default()
    });
    let (events, diagnostics) = (rig.bus.subscribe(), rig.bus.subscribe());
    let mut t = Scenario {
        rig,
        events,
        diagnostics,
    };
    let opening = "HOST-old-cut-".to_owned() + &"old session context. ".repeat(120);
    let run = t.rig.chat_as(role, "sdk-outside-boundary", &opening);
    t.waiting(run).await;
    for n in 0..3 {
        let text = format!("HOST-tail-{n} {}", "retained turn content. ".repeat(80));
        t.rig.runtime.send_message(run, text).unwrap();
        t.waiting(run).await;
    }
    t.rig.runtime.compact(run).unwrap();
    (t, run)
}

/// No request of the wire is the CLI's own compaction or command work.
fn assert_no_cli_command(wire: &[Recorded]) {
    for request in wire {
        let body = request.body.to_string();
        for marker in [
            "CRITICAL: Respond with TEXT ONLY",
            "<command-name>",
            "<local-command-",
            "This session is being continued",
        ] {
            assert!(!body.contains(marker), "{marker} in a request: {body}");
        }
    }
}

const AFTER_COMPACT: &str = r#"HOST-after-compact go [call-tool:!GetTask:{"id":"1"}]"#;

// Given: a run whose manual compaction opens a new session with B, and a model that answers B
// with a call of a tool the session does not have
// When: the CLI rejects it
// Then: B is sent once and its answer is saved and acknowledged before anything else is sent;
// the release (held at the mock until checked) goes to the same session; nothing is run or sent
// to MCP; and the wire keeps B, the pair and the release as a prefix, reading them from the cache.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_outside_the_catalog_on_the_first_request_of_a_compacted_session_is_held() {
    let (mut t, run) = before_compaction(runtime::Role::Worker).await;
    // The four turns are requests 1 to 4, B is the fifth and its release the sixth.
    t.rig.mock.hold_response(6);
    t.rig
        .runtime
        .send_message(run, AFTER_COMPACT.into())
        .unwrap();
    t.rig.mock.wait_requests(6).await;
    assert!(
        t.binding(run)["awaiting"].is_null(),
        "B's answer is acknowledged before the release: {}",
        t.binding(run)
    );
    // The release was sent (its answer is what the mock holds), after the pair was saved.
    t.assert_mcp(run, &[], 1);
    let pairs = reserved_pairs(&t.history(run));
    assert_eq!(pairs.len(), 1, "the pair is saved before the release");
    t.rig.mock.release();
    t.waiting(run).await;
    t.assert_mcp(run, &[], 1);
    t.rig
        .runtime
        .send_message(run, "a question after the batch".into())
        .unwrap();
    t.waiting(run).await;
    let wire = t.rig.mock.requests();
    assert_eq!(wire.len(), 7, "B, its release, the next turn");
    assert_eq!(wire[4].message_count, 1, "B opens the new session alone");
    let session = owner_of(&wire[4]);
    for request in &wire[4..] {
        assert_eq!(owner_of(request), session, "the same new session");
    }
    let instructions = continuity::instruction_blocks(&wire[0]);
    assert_eq!(
        instructions.len(),
        1,
        "the host's instructions are in the first request"
    );
    assert!(
        instructions[0].contains("Use tools and preserve context"),
        "{instructions:?}"
    );
    assert_eq!(instructions, continuity::instruction_blocks(&wire[4]));
    assert_continues_with(&wire[4], &wire[5], &pairs, &instructions);
    assert_continues_with(&wire[5], &wire[6], &pairs, &instructions);
    assert_eq!(wire[4].body["tools"], wire[5].body["tools"]);
    assert_eq!(wire[5].body["tools"], wire[6].body["tools"]);
    assert_no_diag_in_wire(&wire);
    assert_no_cli_command(&wire);
    assert_eq!(t.rig.executed.count(), 0);
    let record = t.binding(run);
    assert!(record["awaiting"].is_null() && !record["sdk"].is_null());
    let all = run_diagnostics(&mut t.diagnostics, run);
    assert!(
        all.iter()
            .all(|diagnostic| !diagnostic.detail.contains("unknown outcome")),
        "{all:?}"
    );
    let seen: Vec<String> = details(&outside(all))
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=boundary input=turn position=empty streak=1 "
        ),
        "{seen:?}"
    );
    assert_resumes_with(&t.rig, &mut t.events, run, &pairs, &instructions).await;
    t.stop(run).await;
}

// Given: the same run, whose pair of B's answer cannot be saved
// When: B's answer is a call outside the catalog
// Then: nothing is released and B is not sent again: the run ends with the reason that the pair
// is not saved (not that B's outcome is unknown), and no later input is continued.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_of_a_compacted_sessions_first_answer_that_cannot_be_saved_is_not_released() {
    let (mut t, run) = before_compaction(runtime::Role::Worker).await;
    // B's own answer is held so that the trigger can be set once the compaction was saved.
    t.rig.mock.hold_response(5);
    t.rig
        .runtime
        .send_message(run, AFTER_COMPACT.into())
        .unwrap();
    t.rig.mock.wait_requests(5).await;
    let connection = rusqlite::Connection::open(t.rig.dir.path().join("sdk-e2e.db")).unwrap();
    let before: i64 = connection
        .query_row(
            "SELECT message_count FROM run_contexts WHERE run_id = ?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    // The pair adds the response and its result to the saved history (and the input, if B's
    // input is not saved yet), and the saves that precede it add less.
    connection
        .execute_batch(&format!(
            "CREATE TRIGGER reject_pair BEFORE UPDATE ON run_contexts \
             WHEN NEW.terminal_phase = 'Checkpoint' AND NEW.message_count >= {} \
             BEGIN SELECT RAISE(ABORT, 'pair save rejected'); END;",
            before + 2
        ))
        .unwrap();
    t.rig.mock.release();
    let reason = ended_with(&mut t.events, run, AgentRunPhase::Error).await;
    assert!(reason.contains("not confirmed saved"), "{reason}");
    assert!(!reason.contains("unknown outcome"), "{reason}");
    t.rig.settle().await;
    assert_eq!(
        t.rig.mock.requests().len(),
        5,
        "neither a release nor a second B"
    );
    assert_eq!(t.rig.executed.count(), 0);
    let outcome = continue_run(&t.rig, run, "again");
    assert!(is_continuation_refusal(&outcome), "{outcome:?}");
    assert_eq!(t.rig.mock.requests().len(), 5);
}

// ---------------------------------------------------------------------------------------------
// A catalog tool called by its bare name: the release tells the model the exact name, and only
// the call it then makes under that name runs.
// ---------------------------------------------------------------------------------------------

const BARE_DELEGATE: &str =
    r#"go [call-tool:!delegate:{"target":{"role":"worker"},"prompt":"say ready"}]"#;
const HINT: &str = "Call the exact name: `mcp__evorch__delegate` (not `delegate`).";

/// How many of the CLI's own system entries of `request` carry the hint.
fn hints(request: &Recorded) -> usize {
    request
        .cli_system_entries
        .iter()
        .filter(|entry| entry.to_string().contains(HINT))
        .count()
}

fn delegate_results(history: &[Value]) -> Vec<bool> {
    let ids: Vec<&str> = history
        .iter()
        .flat_map(|message| blocks(message, "tool_use"))
        .filter(|call| call["name"] == "delegate")
        .filter_map(|call| call["id"].as_str())
        .collect();
    history
        .iter()
        .flat_map(|message| blocks(message, "tool_result"))
        .filter(|result| ids.iter().any(|id| result["tool_call_id"] == *id))
        .map(|result| result["is_error"] == true)
        .collect()
}

// Given: a new session opened by a compaction, whose first answer calls `delegate` by its bare
// name, and a model that then calls exactly the name it is told
// When: the CLI rejects the bare call and the host releases the batch
// Then: the release carries the exact name, the bare call runs nothing and is recorded with the
// CLI's own text only, the call under the exact name runs once, and every later request (and the
// one after a resume from the run's copy) reuses the whole input before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_bare_catalog_name_is_answered_with_the_exact_name_and_the_retry_runs() {
    let (mut t, run) = before_compaction(runtime::Role::Orchestrator).await;
    // The four turns are requests 1 to 4; then B, its release, the child and the result.
    t.rig.mock.hold_response(8);
    t.rig
        .runtime
        .send_message(run, format!("{BARE_DELEGATE} [obey-name-hint]"))
        .unwrap();
    t.rig.mock.wait_requests(6).await;
    assert_eq!(
        hints(&t.rig.mock.requests()[5]),
        1,
        "the release names the tool"
    );
    t.rig.mock.wait_requests(8).await;
    // The compaction may have left a `Waiting` behind: listen anew while the answer is held.
    t.events = t.rig.bus.subscribe();
    t.rig.mock.release();
    t.waiting(run).await;
    let history = t.history(run);
    let pairs = reserved_pairs(&history);
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    assert_eq!(pairs[0].2, format!("{PREFIX}delegate</tool_use_error>"));
    assert!(!Value::from(history.clone()).to_string().contains(HINT));
    assert_eq!(delegate_results(&history), [false], "it ran, once");
    t.assert_mcp_calls(run, &["delegate"], 1);
    t.assert_delegate_catalog(run);
    t.rig
        .runtime
        .send_message(run, "a question after the call".into())
        .unwrap();
    t.waiting(run).await;

    let all = t.rig.mock.requests();
    // The child has its own session.
    let session = owner_of(&all[4]);
    let wire: Vec<Recorded> = all[4..]
        .iter()
        .filter(|request| owner_of(request) == session)
        .cloned()
        .collect();
    assert_eq!(
        wire.len(),
        4,
        "B, its release, the delegate's result, the next turn"
    );
    assert_eq!(all.len(), 9, "and one request of the child");
    assert_eq!(wire.iter().map(hints).collect::<Vec<_>>(), [0, 1, 1, 1]);
    let instructions = continuity::instruction_blocks(&wire[0]);
    for pair in wire.windows(2) {
        assert_continues_with(&pair[0], &pair[1], &[], &instructions);
        assert_eq!(pair[0].body["tools"], pair[1].body["tools"]);
    }
    for request in &wire[1..] {
        assert_pairs_kept(request, &pairs);
    }
    assert_identity(&wire, &host_affinity(&t.rig, run), run);
    assert_no_diag_in_wire(&all);
    let seen = t.diagnostic_details(run);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with(
            "outcome=held reason=none origin=boundary input=turn position=empty streak=1 "
        ) && seen[0].ends_with(" call1=bare_catalog:delegate"),
        "{seen:?}"
    );
    assert_resumes_with(&t.rig, &mut t.events, run, &pairs, &instructions).await;
    let resumed = t.rig.mock.requests();
    assert_eq!(hints(resumed.last().unwrap()), 1, "the copy kept the hint");
    t.stop(run).await;
}

// Given: a model that keeps calling `delegate` by its bare name although it is told the exact one
// When: the third such batch in a row arrives
// Then: the first two releases carry the exact name, the third batch ends the run, and nothing of
// the three was run or sent to MCP.
#[tokio::test(flavor = "multi_thread")]
async fn a_third_bare_catalog_name_in_a_row_is_refused_and_nothing_runs() {
    let mut t = Scenario::start().await;
    // The third batch is the third answer: the MCP server's record is read while it is held.
    t.rig.mock.hold_response(3);
    let run = t.rig.chat_as(
        runtime::Role::Orchestrator,
        "sdk-outside-bare-limit",
        &format!("{BARE_DELEGATE} [ignore-name-hint]"),
    );
    t.rig.mock.wait_requests(2).await;
    assert_eq!(
        hints(&t.rig.mock.requests()[1]),
        1,
        "the release names the tool"
    );
    t.rig.mock.wait_requests(3).await;
    t.assert_mcp_calls(run, &[], 2);
    t.assert_delegate_catalog(run);
    t.rig.mock.release();
    let reason = ended_with(&mut t.events, run, AgentRunPhase::Error).await;
    assert_reason_shape(&reason, "consecutive_limit", "delegate", false);
    t.rig.settle().await;
    let wire = t.rig.mock.requests();
    assert_eq!(
        wire.len(),
        3,
        "no child and no request after the third batch"
    );
    assert_eq!(wire.iter().map(hints).collect::<Vec<_>>(), [0, 1, 2]);
    let history = t.history(run);
    let pairs = reserved_pairs(&history);
    assert_eq!(pairs.len(), 2);
    assert_eq!(delegate_results(&history), Vec::<bool>::new());
    assert_eq!(t.rig.executed.count(), 0);
    let instructions = continuity::instruction_blocks(&wire[0]);
    assert_continues_with(&wire[0], &wire[1], &pairs[..1], &instructions);
    assert_continues_with(&wire[1], &wire[2], &pairs, &instructions);
    let seen = t.diagnostic_details(run);
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(
        seen[2].starts_with("outcome=refused reason=consecutive_limit ")
            && seen[2].ends_with(" call1=bare_catalog:delegate"),
        "{seen:?}"
    );
}

// Given: a chat whose model answers with a host call and a call of its own in one batch
// When: the batch arrives
// Then: the run ends with the refusal, nothing is run, released or recorded as a pair, and the
// stored diagnostic names the call outside the catalog and no input.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_mixed_batch_leaves_its_outside_name_in_the_stored_diagnostic() {
    let mut t = Scenario::start().await;
    let config = storage::StorageConfig {
        db_path: t.rig.dir.path().join("sdk-diagnostics.db"),
        ..Default::default()
    };
    let mut recording = recorder::storage_bridge::OwnedStorageBridge::spawn(
        t.rig.bus.clone(),
        storage::Storage::open(config.clone()).unwrap(),
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "sdk-outside-mixed"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    let run = t.rig.chat("sdk-outside-mixed", "first question");
    t.waiting(run).await;
    t.rig
        .runtime
        .send_message(
            run,
            format!(
                r#"go [call-many:[{{"name":"{READ}","input":{{"path":"a.txt"}}}},{{"name":"!Bash","input":{{"command":"ls"}}}}]]"#
            ),
        )
        .unwrap();
    let reason = ended_with(&mut t.events, run, AgentRunPhase::Error).await;
    assert!(
        reason.contains("a tool batch mixes calls of the host catalog with calls outside it"),
        "{reason}"
    );
    t.rig.settle().await;
    let wire = t.rig.mock.requests();
    assert_eq!(wire.len(), 2, "nothing follows the refused batch");
    assert_no_diag_in_wire(&wire);
    assert_eq!(t.rig.executed.count(), 0, "nothing was run");
    assert!(reserved_pairs(&t.history(run)).is_empty());
    let seen = t.diagnostic_details(run);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with("outcome=refused reason=mixed_batch origin=live input=turn ")
            && seen[0].ends_with(" calls=1 call1=builtin:Bash"),
        "{seen:?}"
    );

    recording.flush().unwrap();
    let inspected = storage::Database::open(&config)
        .unwrap()
        .inspect_run(&run.to_string(), false)
        .unwrap();
    let stored: Vec<&str> = inspected["diagnostics"]
        .as_array()
        .expect("the run's diagnostics")
        .iter()
        .filter(|event| event["payload"]["payload"]["code"] == "ProviderToolOutsideCatalog")
        .filter_map(|event| event["payload"]["payload"]["detail"].as_str())
        .collect();
    assert_eq!(stored, seen, "{inspected}");
}
