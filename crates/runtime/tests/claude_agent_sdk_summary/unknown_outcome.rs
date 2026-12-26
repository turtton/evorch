//! A request of the Claude Agent SDK backend that failed after its first write and that no
//! confirmed refusal explains has an outcome that is unknown (ADR 0048): it is not sent again,
//! and routing does not offer it to another member. Every row has a member that is not the SDK
//! behind the SDK member, so a wrong answer would show as a request that member received, and
//! every row counts what reached the SDK, what started a child, what the bus carried (a fallback,
//! a retry, a tool run, a summary) from a baseline taken before the failure was made.
//!
//! No test here waits on a clock: each one waits for an event. The one wait that cannot is the
//! wait for the processes of a killed tree to be gone, which nothing signals.

use super::*;
use claude_agent_sdk_support::mock::MessagesFailure;
use claude_agent_sdk_support::proc_tree;
use event_bus::ProviderFailureKind;

const SECRET: &str = "secret-body";

fn failure_body() -> String {
    format!(r#"{{"type":"error","error":{{"type":"api_error","message":"{SECRET}"}}}}"#)
}

/// Waits for the run to end as `phase` and returns the reason it gave.
async fn ended_with(
    events: &mut event_bus::EventReceiver,
    run: RunId,
    phase: AgentRunPhase,
) -> String {
    loop {
        let event = events.recv().await.expect("the bus stays open");
        if let EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            reason,
            ..
        }) = &event.kind
            && run_id == &run.to_string()
        {
            if *to == phase {
                return reason.clone().unwrap_or_default();
            }
            assert!(
                !matches!(
                    to,
                    AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
                ),
                "the run ended as {to:?} while waiting for {phase:?}: {event:?}"
            );
        }
    }
}

/// Kills every process of the SDK's sessions and waits until none is left, so that nothing of
/// the session can answer or take a write after this.
pub(super) async fn kill_the_tree(rig: &Rig) {
    let tree = descendants();
    assert!(!tree.is_empty(), "a live session has processes");
    assert!(rig.ledger.stop_all_children() > 0);
    proc_tree::wait_until_gone(&tree).await;
}

/// What a test counts from: taken before the failure is made.
struct Baseline {
    sdk_requests: usize,
    registered: u64,
    executed: usize,
}

struct World {
    rig: Rig,
    other: mock_openai::StreamingMockOpenAi,
    events: event_bus::EventReceiver,
    audit: event_bus::EventReceiver,
    run: RunId,
}

impl World {
    /// A chat on the SDK member then a member that is not the SDK, waiting for its first input.
    async fn start(name: &str) -> Self {
        let mut world = Self::unopened().await;
        world.run = chain_chat(&world.rig, name);
        until_phase(&mut world.events, world.run, AgentRunPhase::Waiting).await;
        world
    }

    /// Starts the same chain against the bridge that records each session's MCP tools/list.
    async fn start_observing_mcp(name: &str) -> Self {
        let mut world = Self::unopened_observing_mcp().await;
        world.run = chain_chat(&world.rig, name);
        until_phase(&mut world.events, world.run, AgentRunPhase::Waiting).await;
        world
    }

    async fn unopened() -> Self {
        let other = another_member();
        let rig = Rig::start_configured(then_a_provider_that_is_not_the_sdk(&other, None))
            .await
            .with_storage();
        Self::before_any_run(rig, other)
    }

    async fn unopened_observing_mcp() -> Self {
        let other = another_member();
        let rig =
            Rig::start_observing_mcp_configured(then_a_provider_that_is_not_the_sdk(&other, None))
                .await
                .with_storage();
        Self::before_any_run(rig, other)
    }

    fn before_any_run(rig: Rig, other: mock_openai::StreamingMockOpenAi) -> Self {
        let events = rig.bus.subscribe();
        let audit = rig.bus.subscribe();
        Self {
            rig,
            other,
            events,
            audit,
            run: RunId::new(0),
        }
    }

    /// One turn that calls a tool, so that the SDK answered the run and its position is saved.
    async fn after_a_turn(&mut self) {
        turn(
            &self.rig,
            &mut self.events,
            self.run,
            &format!(r#"read it [call-tool:{READ}:{{"path":"a.txt"}}]"#),
        )
        .await;
        assert_eq!(self.rig.executed.count(), 1);
        let copy = self.rig.copy_of(self.run).expect("the run's copy");
        assert!(
            !binding_of(&copy)["sdk"].is_null(),
            "the SDK's position is confirmed"
        );
        let descriptor: Value =
            serde_json::from_str(&stored(&self.rig, self.run).config_json).unwrap();
        assert!(
            descriptor["route_pins"]
                .as_array()
                .is_some_and(|pins| pins.iter().any(|pin| pin["chain"] == "@first-sdk-end")),
            "the SDK's first answer is pinned: {descriptor}"
        );
    }

    fn baseline(&mut self) -> Baseline {
        let (_, lag) = self.audit.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0, "no event was missed");
        Baseline {
            sdk_requests: self.rig.mock.requests().len(),
            registered: self.rig.ledger.child_stats().registered,
            executed: self.rig.executed.count(),
        }
    }

    fn other_requests(&self) -> usize {
        self.other
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == "/v1/chat/completions")
            .count()
    }

    /// What the bus carried for the run since the baseline.
    fn seen(&mut self) -> Vec<event_bus::Event> {
        let (seen, lag) = self.audit.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0, "no event was missed");
        seen
    }

    /// Nothing of the request was made again or moved: no request reached the SDK beyond
    /// `arrivals`, no other member was asked, no child was started, nothing was run or
    /// summarized, and routing neither chose a fallback nor retried a stream.
    fn assert_nothing_was_made_again(
        &mut self,
        base: &Baseline,
        arrivals: usize,
    ) -> Vec<event_bus::Event> {
        let run = self.run.to_string();
        assert_eq!(
            self.rig.mock.requests().len(),
            base.sdk_requests + arrivals,
            "what reached the SDK"
        );
        assert_eq!(self.other_requests(), 0, "the other member was not asked");
        assert_eq!(
            self.rig.ledger.child_stats().registered,
            base.registered,
            "no child was started"
        );
        assert_eq!(self.rig.executed.count(), base.executed, "nothing was run");
        let seen = self.seen();
        let of_the_run = |matches: fn(&EventKind) -> bool| {
            seen.iter()
                .filter(|event| {
                    event.primary_run_id() == Some(run.as_str()) && matches(&event.kind)
                })
                .count()
        };
        assert_eq!(
            of_the_run(|kind| matches!(
                kind,
                EventKind::Provider(event_bus::ProviderEvent::FallbackTriggered { .. })
            )),
            0,
            "routing chose no fallback"
        );
        assert_eq!(
            of_the_run(|kind| matches!(
                kind,
                EventKind::Message(event_bus::MessageEvent::StreamRetried { .. })
            )),
            0,
            "nothing was retried"
        );
        assert_eq!(
            of_the_run(|kind| matches!(
                kind,
                EventKind::Compaction(CompactionEvent::Compacted { .. })
            )),
            0,
            "nothing was summarized"
        );
        assert!(
            tool_started(&seen).is_empty(),
            "no tool was dispatched again"
        );
        seen
    }

    /// The run ended with a request failure of unknown outcome of this `kind`, and nothing was
    /// made again or moved; the observer was told the failure as it was (`failure`).
    async fn assert_unknown(
        &mut self,
        base: &Baseline,
        kind: &str,
        arrivals: usize,
        failure: ProviderFailureKind,
    ) -> String {
        let reason = ended_with(&mut self.events, self.run, AgentRunPhase::Error).await;
        self.rig.mock.release();
        self.rig.settle().await;
        assert!(
            reason.contains(&format!("[sdk_outcome_unknown: {kind}]")),
            "{reason}"
        );
        assert_eq!(
            reason.matches("[sdk_outcome_unknown:").count(),
            1,
            "{reason}"
        );
        assert!(!reason.contains(SECRET), "{reason}");
        assert_eq!(reason.matches("profile=").count(), 1, "{reason}");
        assert!(!reason.contains("; fell back to "), "{reason}");
        let seen = self.assert_nothing_was_made_again(base, arrivals);
        let run = self.run.to_string();
        let failed: Vec<_> = seen
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Provider(event_bus::ProviderEvent::RequestFailed {
                    run_id,
                    failure,
                    detail,
                    ..
                }) if run_id.as_deref() == Some(run.as_str()) => Some((*failure, detail.clone())),
                _ => None,
            })
            .collect();
        let [(observed, detail)] = failed.as_slice() else {
            panic!("exactly one request failed: {failed:?}");
        };
        assert_eq!(*observed, failure, "the observer saw the failure as it was");
        assert!(
            !detail.as_deref().unwrap_or_default().contains(SECRET),
            "{detail:?}"
        );
        assert_eq!(sdk::live_sessions(), 0);
        assert!(self.rig.children().is_empty(), "{:?}", self.rig.children());
        reason
    }

    /// A new input to the finished run is refused (at its restore, or by the provider, which
    /// holds the record that a request of the run has an unknown outcome), and nothing is sent
    /// for it, to the SDK or to another member.
    async fn assert_not_continued(&mut self) {
        let sent = (self.rig.mock.requests().len(), self.other_requests());
        let outcome = self.rig.runtime.continue_goal(
            self.run,
            "again".to_owned(),
            runtime::RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        );
        match outcome {
            Err(runtime::RuntimeError::RunRestoreFailed { .. }) => {}
            Ok(continued) => {
                ended_with(&mut self.events, continued, AgentRunPhase::Error).await;
                self.rig.settle().await;
            }
            other => panic!("the run was continued: {other:?}"),
        }
        assert_eq!(
            (self.rig.mock.requests().len(), self.other_requests()),
            sent,
            "nothing was sent for the new input"
        );
    }
}

// Given: a run on the SDK member with a confirmed position and another member behind it, and a
//        turn whose request the model holds
// When: the session's processes die while the turn is at the model, then the user sends new input
// Then: there is no resend before new input; the explicit input continues once, marked as a
//       possible duplicate in a new session from one host-summary boundary
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_outcome_turn_is_not_resent_before_new_input_but_continues_once_marked() {
    let mut world = World::start_observing_mcp("sdk-unknown-turn-died").await;
    world.after_a_turn().await;
    let old_session = binding_of(&world.rig.copy_of(world.run).unwrap())["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    world
        .rig
        .runtime
        .send_message(world.run, "[hold] second question".into())
        .unwrap();
    world.rig.mock.wait_requests(base.sdk_requests + 1).await;
    kill_the_tree(&world.rig).await;
    world
        .assert_unknown(&base, "turn", 1, ProviderFailureKind::Transport)
        .await;
    let executed = world.rig.executed.count();
    let texts = finished_continuation::continue_after_unknown(
        &world.rig,
        &mut world.events,
        world.run,
        "again",
    )
    .await;
    assert_eq!(
        world.rig.executed.count(),
        executed,
        "the recorded tool was not re-executed"
    );
    assert_eq!(world.other_requests(), 0, "no fallback provider was asked");
    assert_eq!(texts.len(), 1, "one host summary carries the new input");
    assert!(
        texts[0].contains("結果不明"),
        "the new session input marks the unknown request as a possible duplicate: {}",
        texts[0]
    );
    assert!(texts[0].ends_with("again"), "{}", texts[0]);
    let new_session = binding_of(&world.rig.copy_of(world.run).unwrap())["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(
        new_session, old_session,
        "the continuation has a new SDK session"
    );
}

// Given: the same run, and a Messages API that answers the turn with a 500
// When: the turn ends
// Then: the observer saw the 500, the run ends with the outcome unknown, and the other member
//       was not asked (a 500 is not a refusal: the model may have worked)
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_turn_answered_with_a_server_error_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-turn-500").await;
    world.after_a_turn().await;
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    world
        .rig
        .mock
        .fail_messages(MessagesFailure::Status(500, failure_body()));
    world
        .rig
        .runtime
        .send_message(world.run, "second question".into())
        .unwrap();
    world
        .assert_unknown(&base, "turn", 1, ProviderFailureKind::Http { status: 500 })
        .await;
}

// Given: the same run, and the write of its turn split in two with the first half out
// When: the session's processes die and the second half of the write fails
// Then: the outcome is unknown, not even the request reached the SDK, and nothing was sent again
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_turn_whose_write_failed_half_way_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-turn-split").await;
    world.after_a_turn().await;
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    let split = sdk::split_next_write_for_tests(&world.run.to_string());
    world
        .rig
        .runtime
        .send_message(world.run, "second question".into())
        .unwrap();
    split.reached().await;
    kill_the_tree(&world.rig).await;
    split.release();
    world
        .assert_unknown(&base, "turn", 0, ProviderFailureKind::Transport)
        .await;
    assert_eq!(split.rest_failed(), Some(true), "the second half failed");
    assert_eq!(split.wrote_result(), Some(false));
}

// Given: the same run, and a Messages API that refuses the turn with a 401 before any output
// When: the turn ends
// Then: the API did not process it, so the other member is asked once (the positive control of
//       the rows above: routing still moves a request that is known not to have been processed)
#[tokio::test(flavor = "multi_thread")]
async fn an_api_refusal_before_any_output_still_moves_to_the_next_member() {
    let mut world = World::start("sdk-unknown-turn-401").await;
    world.after_a_turn().await;
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    world
        .rig
        .mock
        .fail_messages(MessagesFailure::Status(401, failure_body()));
    world
        .rig
        .runtime
        .send_message(world.run, "second question".into())
        .unwrap();
    until_phase(&mut world.events, world.run, AgentRunPhase::Waiting).await;
    let seen = world.seen();
    let run = world.run.to_string();
    let fallbacks = seen
        .iter()
        .filter(|event| {
            event.primary_run_id() == Some(run.as_str())
                && matches!(
                    &event.kind,
                    EventKind::Provider(event_bus::ProviderEvent::FallbackTriggered { .. })
                )
        })
        .count();
    assert_eq!(fallbacks, 1, "routing moved the request");
    assert_eq!(world.other_requests(), 1, "the other member was asked once");
    assert!(
        (1..=3).contains(&(world.rig.mock.requests().len() - base.sdk_requests)),
        "the CLI's own attempts"
    );
    world
        .rig
        .runtime
        .stop(world.run, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut world.events, world.run, AgentRunPhase::Stopped).await;
    world.rig.settle().await;
    assert_eq!(
        world.rig.ledger.child_stats().registered,
        base.registered,
        "no session was started for the other member"
    );
}

/// A tool call whose result the run has to carry back, held inside the host tool.
async fn at_a_held_tool(world: &mut World) -> std::sync::Arc<Hold> {
    let hold = world.rig.executed.hold_at(world.rig.executed.count() + 1);
    world
        .rig
        .runtime
        .send_message(
            world.run,
            format!(r#"again [call-tool:{READ}:{{"path":"b.txt"}}]"#),
        )
        .unwrap();
    hold.reached().await;
    hold
}

// Given: a run waiting for the result of a tool call it made, the write of that result split in
//        two with the first half out
// When: the session's processes die and the second half fails
// Then: the outcome of the request that carries the result is unknown; nothing is sent again,
//       and the tool is not run again
#[tokio::test(flavor = "multi_thread")]
async fn results_whose_write_failed_half_way_are_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-results-split").await;
    world.after_a_turn().await;
    let hold = at_a_held_tool(&mut world).await;
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    let split = sdk::split_next_write_for_tests(&world.run.to_string());
    hold.release();
    split.reached().await;
    assert_eq!(
        split.wrote_result(),
        Some(true),
        "a result was being written"
    );
    kill_the_tree(&world.rig).await;
    split.release();
    world
        .assert_unknown(&base, "results", 0, ProviderFailureKind::Transport)
        .await;
    assert_eq!(split.rest_failed(), Some(true));
}

// Given: the same, with an input of the user queued to ride with the result, whose write is the
//        one that is split
// When: the processes die and the second half fails
// Then: the outcome is unknown for the request, the queued input goes nowhere else, and the result
//       was never written
#[tokio::test(flavor = "multi_thread")]
async fn an_input_queued_with_results_whose_write_failed_half_way_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-queued-split").await;
    world.after_a_turn().await;
    let hold = at_a_held_tool(&mut world).await;
    world
        .rig
        .runtime
        .send_message(world.run, "queued question".into())
        .unwrap();
    world
        .rig
        .runtime
        .deliver_follow_ups_next_turn(world.run)
        .unwrap();
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    let split = sdk::split_next_write_for_tests(&world.run.to_string());
    hold.release();
    split.reached().await;
    assert_eq!(
        split.wrote_result(),
        Some(false),
        "the queued input was being written, before any result"
    );
    kill_the_tree(&world.rig).await;
    split.release();
    world
        .assert_unknown(&base, "results", 0, ProviderFailureKind::Transport)
        .await;
    assert_eq!(split.rest_failed(), Some(true));
}

// Given: a run waiting for the result of a tool call whose session's processes died before
//        anything was written for the result
// When: the result is handed to the request
// Then: the outcome is unknown too (nothing says how far the model got), and nothing is sent
//       elsewhere or run again
#[tokio::test(flavor = "multi_thread")]
async fn results_for_a_session_that_died_idle_are_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-results-idle").await;
    world.after_a_turn().await;
    let hold = at_a_held_tool(&mut world).await;
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    kill_the_tree(&world.rig).await;
    hold.release();
    world
        .assert_unknown(&base, "results", 0, ProviderFailureKind::Transport)
        .await;
}

fn assert_first_request(reason: &str) {
    assert!(
        reason.contains("the first request after checkpoint ckpt-")
            && reason.contains(" has an unknown outcome"),
        "{reason}"
    );
}

// Given: a manual compaction whose first request (B) on the new session is split in two with
//        the first half out
// When: the session's processes die and the second half fails
// Then: B's outcome is unknown, B never reached the SDK, no second summary was made, and nothing
//       was sent to another member
#[tokio::test(flavor = "multi_thread")]
async fn a_first_request_whose_write_failed_half_way_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-b-split").await;
    let spawns = sdk::hold_spawns_for_tests(true).expect("the hold");
    world.after_a_turn().await;
    world.rig.runtime.compact(world.run).unwrap();
    world
        .rig
        .runtime
        .send_message(world.run, "third question".into())
        .unwrap();
    spawns.reached().await;
    let split = sdk::split_next_write_for_tests(&world.run.to_string());
    spawns.release();
    sdk::hold_spawns_for_tests(false);
    split.reached().await;
    let base = world.baseline();
    kill_the_tree(&world.rig).await;
    split.release();
    let reason = world
        .assert_unknown(&base, "first_request", 0, ProviderFailureKind::Transport)
        .await;
    assert_first_request(&reason);
    assert_eq!(split.rest_failed(), Some(true));
    assert_eq!(split.wrote_result(), Some(false));
    assert_eq!(stored_checkpoints(&world.rig, world.run).len(), 1);
    world.assert_not_continued().await;
}

// Given: the same boundary, whose first request is written whole and answered with a 500
// When: B ends
// Then: the observer saw the 500 (not a transport failure), the outcome is unknown, and B was sent
//       once
#[tokio::test(flavor = "multi_thread")]
async fn a_first_request_answered_with_a_server_error_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-b-500").await;
    let spawns = sdk::hold_spawns_for_tests(true).expect("the hold");
    world.after_a_turn().await;
    world.rig.runtime.compact(world.run).unwrap();
    world
        .rig
        .runtime
        .send_message(world.run, "third question".into())
        .unwrap();
    spawns.reached().await;
    let split = sdk::split_next_write_for_tests(&world.run.to_string());
    spawns.release();
    sdk::hold_spawns_for_tests(false);
    split.reached().await;
    let base = world.baseline();
    world
        .rig
        .mock
        .fail_messages(MessagesFailure::Status(500, failure_body()));
    split.release();
    let reason = world
        .assert_unknown(
            &base,
            "first_request",
            1,
            ProviderFailureKind::Http { status: 500 },
        )
        .await;
    assert_first_request(&reason);
    assert_eq!(split.rest_failed(), Some(false), "the write was whole");
    assert_eq!(stored_checkpoints(&world.rig, world.run).len(), 1);
}

// Given: the same boundary, whose first request reached the model and is held there
// When: the session's processes die
// Then: B's outcome is unknown, and it is sent once and never again
#[tokio::test(flavor = "multi_thread")]
async fn a_first_request_whose_session_died_at_the_model_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-b-died").await;
    world.after_a_turn().await;
    let b = world.rig.mock.requests().len() + 1;
    world.rig.mock.hold_response(b);
    world.rig.runtime.compact(world.run).unwrap();
    world
        .rig
        .runtime
        .send_message(world.run, "third question".into())
        .unwrap();
    world.rig.mock.wait_requests(b).await;
    let base = Baseline {
        sdk_requests: b,
        ..world.baseline()
    };
    kill_the_tree(&world.rig).await;
    let reason = world
        .assert_unknown(&base, "first_request", 0, ProviderFailureKind::Transport)
        .await;
    assert_first_request(&reason);
    assert_eq!(stored_checkpoints(&world.rig, world.run).len(), 1);
}

/// The run's request for a batch outside the catalog that the CLI rejects, held at the model:
/// the batch's request is `b`, its release `b + 1`.
async fn at_a_held_batch(world: &mut World) -> usize {
    let b = world.rig.mock.requests().len() + 1;
    world.rig.mock.hold_response(b);
    world
        .rig
        .runtime
        .send_message(world.run, r#"go [call-tool:!GetTask:{"id":"1"}]"#.into())
        .unwrap();
    world.rig.mock.wait_requests(b).await;
    b
}

// Given: a rejected batch held by the host, whose one release request is split in two with the
//        first half out
// When: the session's processes die and the second half fails
// Then: the release's outcome is unknown, it is not sent again or elsewhere, and the run cannot
//       be continued
#[tokio::test(flavor = "multi_thread")]
async fn a_release_whose_write_failed_half_way_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-release-split").await;
    let b = at_a_held_batch(&mut world).await;
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    let split = sdk::split_next_write_for_tests(&world.run.to_string());
    world.rig.mock.release();
    split.reached().await;
    assert_eq!(split.wrote_result(), Some(false));
    kill_the_tree(&world.rig).await;
    split.release();
    world
        .assert_unknown(&base, "release", 0, ProviderFailureKind::Transport)
        .await;
    assert_eq!(split.rest_failed(), Some(true));
    assert_eq!(world.rig.mock.requests().len(), b);
    world.assert_not_continued().await;
}

// Given: a rejected batch whose release the Messages API answers with a 429 before any output
// When: the release ends
// Then: the observer saw the 429, the outcome is unknown (a release is never moved), and the
//       release was sent once
#[tokio::test(flavor = "multi_thread")]
async fn a_release_answered_with_a_429_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-release-429").await;
    let b = world.rig.mock.requests().len() + 1;
    world.rig.mock.rate_limit_response(b + 1);
    let held = at_a_held_batch(&mut world).await;
    assert_eq!(held, b);
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    world.rig.mock.release();
    let reason = world
        .assert_unknown(&base, "release", 1, ProviderFailureKind::RateLimited)
        .await;
    assert!(
        reason.contains("unknown outcome; it is not sent again"),
        "{reason}"
    );
    world.assert_not_continued().await;
}

// Given: a rejected batch whose release the Messages API answers with a 500
// When: the release ends
// Then: the observer saw the 500, nothing says the model did not work, so the outcome is unknown
//       and no routing decision moved it
#[tokio::test(flavor = "multi_thread")]
async fn a_release_answered_with_a_server_error_is_not_sent_elsewhere() {
    let mut world = World::start("sdk-unknown-release-500").await;
    at_a_held_batch(&mut world).await;
    let base = world.baseline();
    assert_eq!(sdk::live_sessions(), 1);
    world
        .rig
        .mock
        .fail_messages(MessagesFailure::Status(500, failure_body()));
    world.rig.mock.release();
    world
        .assert_unknown(
            &base,
            "release",
            1,
            ProviderFailureKind::Http { status: 500 },
        )
        .await;
}

// Given: a run whose first request is held at the model and whose SDK never answered
// When: the session's processes die
// Then: the outcome is unknown, the other member was not asked, the history holds no answer and
//       no position of the SDK is saved
#[tokio::test(flavor = "multi_thread")]
async fn a_first_request_with_an_unknown_outcome_is_not_resent_by_the_provider() {
    let mut world = World::unopened().await;
    world.rig.mock.hold_response(1);
    world.run = chain_chat(&world.rig, "sdk-unknown-first");
    world.rig.mock.wait_requests(1).await;
    let base = Baseline {
        sdk_requests: 1,
        ..world.baseline()
    };
    kill_the_tree(&world.rig).await;
    world
        .assert_unknown(&base, "turn", 0, ProviderFailureKind::Transport)
        .await;
    let saved = stored(&world.rig, world.run);
    let history: Vec<Value> = serde_json::from_str(&saved.messages_json).unwrap();
    assert!(
        history.iter().all(|message| message["role"] != "assistant"),
        "no answer was recorded"
    );
    let descriptor: Value = serde_json::from_str(&saved.config_json).unwrap();
    assert!(
        descriptor["route_pins"]
            .as_array()
            .is_none_or(|pins| pins.iter().all(|pin| pin["chain"] != "@first-sdk-end")),
        "no answer of the SDK is pinned: {descriptor}"
    );
}

// Given: a run on the SDK member with another member behind it, whose first request is held at
//        the model and whose SDK never answered
// When: the session's processes die, then the user sends new input
// Then: nothing is resent before the input; the run is continued once in a new session from one
//       host summary that marks its first input and the new one as possible duplicates, under the
//       full cache gate, and the other member is never asked
#[tokio::test(flavor = "multi_thread")]
async fn a_first_request_with_an_unknown_outcome_continues_once_marked_on_the_sdk_member_only() {
    let mut world = World::unopened_observing_mcp().await;
    world.rig.mock.hold_response(1);
    world.run = chain_chat(&world.rig, "sdk-unknown-first-continued");
    world.rig.mock.wait_requests(1).await;
    let base = Baseline {
        sdk_requests: 1,
        ..world.baseline()
    };
    kill_the_tree(&world.rig).await;
    world
        .assert_unknown(&base, "turn", 0, ProviderFailureKind::Transport)
        .await;
    finished_continuation::assert_no_adopted_answer(&world.rig, world.run);
    let executed = world.rig.executed.count();

    let texts = finished_continuation::continue_after_unknown(
        &world.rig,
        &mut world.events,
        world.run,
        "again",
    )
    .await;

    assert_eq!(world.rig.executed.count(), executed, "nothing was run");
    assert_eq!(world.other_requests(), 0, "no fallback provider was asked");
    let text = texts.join("\n");
    let heading = finished_continuation::FIRST_REQUEST_HEADING;
    assert_eq!(text.matches(GOAL).count(), 1, "{text}");
    assert_eq!(text.matches(heading).count(), 1, "{text}");
    assert!(!text.contains("## 直前の要求"), "{text}");
    assert!(!text.contains("以前の入力"), "{text}");
    let (goal, marked, input) = (
        text.find(GOAL).unwrap(),
        text.find(heading).unwrap(),
        text.rfind("again").unwrap(),
    );
    assert!(goal < marked && marked < input, "{text}");
    assert!(text.ends_with("again"), "{text}");
}

// Given: a run recovered from a first request that got no answer, whose new session's first
//        request (B) reached the model and is held there
// When: the session's processes die
// Then: B's outcome is unknown, it is not sent again, and the run is not recovered a second time
#[tokio::test(flavor = "multi_thread")]
async fn a_recovered_first_request_whose_b_got_no_answer_is_not_recovered_again() {
    let mut world = World::unopened().await;
    world.rig.mock.hold_response(1);
    world.run = chain_chat(&world.rig, "sdk-unknown-first-twice");
    world.rig.mock.wait_requests(1).await;
    let base = Baseline {
        sdk_requests: 1,
        ..world.baseline()
    };
    kill_the_tree(&world.rig).await;
    world
        .assert_unknown(&base, "turn", 0, ProviderFailureKind::Transport)
        .await;

    world.rig.mock.hold_response(2);
    world
        .rig
        .runtime
        .continue_goal(world.run, "again".to_owned(), run_config())
        .expect("the explicit input continues");
    world.rig.mock.wait_requests(2).await;
    let base = Baseline {
        sdk_requests: 2,
        ..world.baseline()
    };
    kill_the_tree(&world.rig).await;
    let reason = world
        .assert_unknown(&base, "first_request", 0, ProviderFailureKind::Transport)
        .await;
    assert_first_request(&reason);
    assert_eq!(stored_checkpoints(&world.rig, world.run).len(), 1);

    world.assert_not_continued().await;

    let marked: Vec<_> = world
        .rig
        .mock
        .requests()
        .iter()
        .map(|request| {
            texts(request)
                .join("\n")
                .matches(finished_continuation::FIRST_REQUEST_HEADING)
                .count()
        })
        .collect();
    assert_eq!(marked, [0, 1], "only B carries the notice, once");
}
