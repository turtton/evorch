#![cfg(target_os = "linux")]
//! Persistence, resume and reclamation of the `agent-sdk` backend (ADR 0048, PR 1B-b1),
//! through the real routing factory, runtime and agent loop, the pinned bundle in the
//! product sandbox, and a loopback mock whose cache is derived from the bytes it receives.
//!
//! A core restart is stood in for by `suspend_all`: every session's processes end and
//! every run's copy and binding stay, which is exactly what a stopped core leaves on
//! disk. The runtime keeps its conversation, so the next request of a run arrives with
//! history and no live session, as it does after a restart.
//!
//! No test here waits on a clock: each one waits for an event (a phase, an approval
//! request, the ledger accounting for its children).
mod claude_agent_sdk_support;

use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use event_bus::{AgentRunPhase, Event, EventKind};
use providers::provider::claude_agent_sdk as sdk;
use runtime::RunId;
use sandbox::approval::{ApprovalDecision, ApprovalProvenance};
use serde_json::Value;

/// The counting tolerance of ADR 0048, in the mock's unit (see the cache suite).
const TOLERANCE_TOKENS: usize = 32;

fn reuses_previous_input(previous: &Recorded, next: &Recorded) -> bool {
    next.cached_bytes + TOLERANCE_TOKENS * BYTES_PER_TOKEN >= previous.prompt_bytes
}

fn opening(identifier: &str) -> String {
    format!(
        "{identifier} opening. {}",
        "A harmless shared paragraph. ".repeat(100)
    )
}

fn binding_of(dir: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("binding.json")).unwrap()).unwrap()
}

fn rewrite_binding(dir: &std::path::Path, edit: impl FnOnce(&mut Value)) {
    let mut binding = binding_of(dir);
    edit(&mut binding);
    std::fs::write(
        dir.join("binding.json"),
        serde_json::to_vec_pretty(&binding).unwrap(),
    )
    .unwrap();
}

fn error_reason(events: &[Event]) -> String {
    events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                to: AgentRunPhase::Error,
                reason,
                ..
            }) => reason.clone(),
            _ => None,
        })
        .expect("the run ended in the error phase")
}

async fn turn(rig: &Rig, events: &mut event_bus::EventReceiver, run: RunId, text: &str) {
    rig.runtime.send_message(run, text.into()).unwrap();
    until_phase(events, run, AgentRunPhase::Waiting).await;
}

async fn stop(rig: &Rig, events: &mut event_bus::EventReceiver, run: RunId) {
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(events, run, AgentRunPhase::Stopped).await;
}

// Given: a chat that has run two turns and whose core stopped for a restart
// When: the next turn arrives, and then one more
// Then: the run resumes from its own copy (same SDK session, the earlier turns come from
// the SDK's transcript and not from a re-seed), nothing is re-run, and the turn after
// the boundary reuses the whole input the boundary established.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_chat_resumes_from_its_own_copy_and_the_next_turn_reuses_the_new_prefix() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-restart", &opening("AAAA-1111"));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn(&rig, &mut events, run, "second question").await;
    let session_before =
        binding_of(&rig.copy_of(run).expect("a copy exists"))["session_id"].clone();

    sdk::suspend_all().await;
    rig.settle().await;
    assert_eq!(sdk::live_sessions(), 0);
    assert!(rig.children().is_empty(), "{:?}", rig.children());
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    let copy = rig.copy_of(run).expect("a planned stop keeps the copy");
    let released = binding_of(&copy);
    assert_eq!(released["holder"], 0, "no core owns it while stopped");
    assert_eq!(released["pending"], serde_json::json!([]));
    assert_eq!(
        released["sdk"]["last_assistant_id"], "msg_mock_2",
        "the position was confirmed at the end of the turn, at the response the host confirmed"
    );
    assert_eq!(released["sdk"]["assistant_messages"], 2);
    assert_eq!(rig.mock.requests().len(), 2);

    turn(&rig, &mut events, run, "third question").await;
    let resumed = rig.mock.requests();
    assert_eq!(resumed.len(), 3);
    let body = resumed[2].body["messages"].to_string();
    assert!(
        body.contains("AAAA-1111") && body.contains("second question"),
        "the SDK's own transcript carried the earlier turns"
    );
    assert_eq!(
        resumed[2].message_count,
        resumed[1].message_count + 2,
        "the same conversation grew by one turn: nothing was flattened or re-seeded"
    );
    let after = binding_of(&copy);
    assert_eq!(after["session_id"], session_before, "the same SDK session");
    assert_eq!(after["holder"], std::process::id());
    assert_eq!(rig.executed.count(), 0, "nothing was run again");

    turn(&rig, &mut events, run, "fourth question").await;
    let all = rig.mock.requests();
    assert_eq!(all.len(), 4);
    assert!(
        reuses_previous_input(&all[2], &all[3]),
        "the turn after the resume reused {} of {} input bytes",
        all[3].cached_bytes,
        all[2].prompt_bytes
    );
    assert_eq!(all[2].body["tools"], all[3].body["tools"]);
    for pair in all.windows(2) {
        assert_eq!(
            claude_agent_sdk_support::continuity::host_continuity_broken(&pair[0], &pair[1]),
            None
        );
    }

    stop(&rig, &mut events, run).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

// Given: a chat whose binding was written under the previous frame protocol (the core
// and the bundle have both been updated since)
// When: the run continues after a restart
// Then: it resumes the same SDK session from its own copy (no refusal, nothing re-run, the
// SDK's transcript carries the earlier turns), and the binding it saves names the current
// protocol.
#[tokio::test(flavor = "multi_thread")]
async fn a_binding_of_the_previous_frame_protocol_resumes_the_same_session() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-protocol", &opening("PPPP-3333"));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let session_before =
        binding_of(&rig.copy_of(run).expect("a copy exists"))["session_id"].clone();
    sdk::suspend_all().await;
    rig.settle().await;
    let copy = rig.copy_of(run).expect("a planned stop keeps the copy");
    assert_eq!(
        binding_of(&copy)["versions"]["protocol"],
        sdk::PROTOCOL_VERSION
    );
    rewrite_binding(&copy, |binding| {
        binding["versions"]["protocol"] = Value::from(sdk::PROTOCOL_VERSION - 1);
    });

    turn(&rig, &mut events, run, "after the update").await;
    let sent = rig.mock.requests();
    assert_eq!(sent.len(), 2);
    let body = sent[1].body["messages"].to_string();
    assert!(
        body.contains("PPPP-3333") && body.contains("after the update"),
        "the SDK's own transcript carried the earlier turn"
    );
    let after = binding_of(&copy);
    assert_eq!(after["session_id"], session_before, "the same SDK session");
    assert_eq!(
        after["versions"]["protocol"],
        sdk::PROTOCOL_VERSION,
        "the saved record now names the current protocol"
    );
    assert_eq!(rig.executed.count(), 0, "nothing was run again");

    stop(&rig, &mut events, run).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

// Given: a chat whose core stopped for a restart (its copy is on disk, no process)
// When: the run ends (it is stopped)
// Then: the copy is removed with it, though no session was alive to remove it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ends_after_a_restart_leaves_no_copy_and_no_process() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-end", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    sdk::suspend_all().await;
    assert!(rig.copy_of(run).is_some());

    stop(&rig, &mut events, run).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.session_dirs().is_empty());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

// Given: four chats of which two (A stopped for a restart, D with a live session) belong
// to a deleted thread, and two (B stopped for a restart, C live) do not
// When: the deleted threads' runs are released the way a confirmed deletion releases them
// Then: A's and D's copies and D's processes are gone; B's copy and C's session and
// conversation are untouched, and C goes on. (The real confirmation path is exercised
// by `online_retention_bootstrap_terminal_family` in workbench-host.)
#[tokio::test(flavor = "multi_thread")]
async fn releasing_deleted_runs_ends_their_sessions_and_copies_and_spares_the_others() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let a = rig.chat("sdk-del-a", &opening("AAAA-1111"));
    until_phase(&mut events, a, AgentRunPhase::Waiting).await;
    let b = rig.chat("sdk-del-b", &opening("BBBB-2222"));
    until_phase(&mut events, b, AgentRunPhase::Waiting).await;
    sdk::suspend_all().await;
    let c = rig.chat("sdk-del-c", &opening("CCCC-3333"));
    until_phase(&mut events, c, AgentRunPhase::Waiting).await;
    let d = rig.chat("sdk-del-d", &opening("DDDD-4444"));
    until_phase(&mut events, d, AgentRunPhase::Waiting).await;
    assert_eq!(rig.copy_dirs().len(), 4);
    assert_eq!(sdk::live_sessions(), 2);

    for deleted in [a, d] {
        sdk::forget_run(&deleted.to_string());
    }
    // The other sessions are still alive, so only the ended ones can be waited for.
    sdk::wait_retired().await;
    assert!(rig.copy_of(a).is_none() && rig.copy_of(d).is_none());
    assert!(rig.copy_of(b).is_some(), "a spared run's copy is untouched");
    assert!(rig.copy_of(c).is_some());
    assert_eq!(sdk::live_sessions(), 1, "only C keeps a session");

    turn(&rig, &mut events, c, "still here").await;
    assert_eq!(sdk::live_sessions(), 1);
    for kept in [b, c] {
        stop(&rig, &mut events, kept).await;
    }
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

// Given: two chats stopped for a restart, and a copy of one that cannot be matched
// (missing, another account's, or older than the host's history)
// When: both receive their next turn
// Then: the one run ends with the reason and a way out, nothing was sent to the model for it,
// no process was started for it, and the neighbouring run resumes and answers.
async fn one_unmatched_copy_stops_only_its_own_run(
    prepare: impl FnOnce(&std::path::Path, &std::path::Path),
    expect: &[&str],
) {
    one_unmatched_copy_stops_only_its_own_run_keeping(prepare, expect, false).await;
}

// `unreadable`: the damaged record cannot be read, so ending the run removes nothing of it (it
// cannot be told whether a first request of a boundary had started on it); only the deletion of
// the thread removes it.
async fn one_unmatched_copy_stops_only_its_own_run_keeping(
    prepare: impl FnOnce(&std::path::Path, &std::path::Path),
    expect: &[&str],
    unreadable: bool,
) {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let broken = rig.chat("sdk-broken", &opening("AAAA-1111"));
    until_phase(&mut events, broken, AgentRunPhase::Waiting).await;
    let neighbour = rig.chat("sdk-neighbour", &opening("BBBB-2222"));
    until_phase(&mut events, neighbour, AgentRunPhase::Waiting).await;
    let previous = tempfile::tempdir().unwrap();
    sdk::suspend_all().await;
    rig.settle().await;
    copy_tree(
        &rig.copy_of(broken).expect("the broken run has a copy"),
        previous.path(),
    );
    turn(&rig, &mut events, broken, "second question").await;
    sdk::suspend_all().await;
    rig.settle().await;
    let requests_before = rig.mock.requests().len();
    prepare(
        &rig.copy_of(broken).expect("the broken run has a copy"),
        previous.path(),
    );

    let mut reasons = rig.bus.subscribe();
    rig.runtime
        .send_message(broken, "after the restart".into())
        .unwrap();
    rig.runtime
        .send_message(neighbour, "after the restart".into())
        .unwrap();
    until_phase(&mut events, neighbour, AgentRunPhase::Waiting).await;
    assert_eq!(rig.finish(broken).await, AgentRunPhase::Error);

    let reason = error_reason(&reasons.drain_pending_snapshot());
    for needle in expect.iter().chain(&["Recovery:", "cannot be resumed"]) {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
    let requests = rig.mock.requests();
    assert_eq!(
        requests.len(),
        requests_before + 1,
        "only the neighbour reached the model"
    );
    assert!(
        requests[requests_before]
            .body
            .to_string()
            .contains("BBBB-2222"),
        "and that request is the neighbour's"
    );
    assert_eq!(rig.executed.count(), 0);
    assert_eq!(sdk::live_sessions(), 1, "only the neighbour has a session");
    assert!(rig.copy_of(neighbour).is_some());

    stop(&rig, &mut events, neighbour).await;
    rig.settle().await;
    if unreadable {
        assert_eq!(
            rig.copy_dirs().len(),
            1,
            "the unreadable record is not removed: {:?}",
            rig.copy_dirs()
        );
        sdk::forget_run(&broken.to_string());
        sdk::wait_retired().await;
    }
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_transcript_copy_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, _| std::fs::remove_dir_all(dir.join("config")).unwrap(),
        &["transcript copy", "missing"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_another_account_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, _| {
            rewrite_binding(dir, |binding| {
                binding["account"] = Value::from("someone-else");
            });
        },
        &["another account"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_binding_and_copy_of_the_previous_confirmed_step_are_refused_for_that_run_alone() {
    // Exactly what the previous step left on disk (binding and copy together, consistent
    // with each other), restored over a host that has since gone two messages further.
    one_unmatched_copy_stops_only_its_own_run(
        |dir, previous| {
            std::fs::remove_dir_all(dir).unwrap();
            copy_tree(previous, dir);
        },
        &["older than the host's conversation"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_previous_binding_over_a_copy_that_went_further_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, previous| {
            std::fs::copy(previous.join("binding.json"), dir.join("binding.json")).unwrap();
        },
        &["is not the one the host confirmed"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_current_binding_over_the_previous_copy_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, previous| {
            std::fs::remove_dir_all(dir.join("config")).unwrap();
            copy_tree(&previous.join("config"), &dir.join("config"));
        },
        &["is not the one the host confirmed"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_with_an_altered_entry_but_the_same_ids_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, _| {
            edit_transcript(dir, |text| {
                assert!(text.contains("Mock"), "the mock's reply is in the copy");
                text.replacen("Mock", "Fake", 1)
            });
        },
        &["is not the one the host confirmed"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_lost_an_entry_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, _| {
            edit_transcript(dir, |text| {
                let mut lines: Vec<&str> = text.lines().collect();
                let at = lines
                    .iter()
                    .rposition(|line| line.contains("\"type\":\"assistant\""))
                    .expect("an assistant entry");
                lines.remove(at);
                lines.join("\n") + "\n"
            });
        },
        &["is not the one the host confirmed"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_with_an_unconfirmed_entry_appended_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, _| {
            edit_transcript(dir, |text| {
                text.to_owned()
                    + r#"{"type":"user","uuid":"unconfirmed","message":{"role":"user","content":"a prompt the host never confirmed"}}"#
                    + "\n"
            });
        },
        &["is not the one the host confirmed"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_cut_in_the_middle_of_a_line_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run(
        |dir, _| {
            edit_transcript(dir, |text| {
                let cut = text.trim_end().len() - 20;
                text[..cut].to_owned()
            });
        },
        &["cannot be read", "not valid JSON"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_binding_that_cannot_be_read_is_refused_for_that_run_alone() {
    one_unmatched_copy_stops_only_its_own_run_keeping(
        |dir, _| std::fs::write(dir.join("binding.json"), b"{ not json").unwrap(),
        &["cannot be parsed"],
        true,
    )
    .await;
}

// A chat run whose last step called `calls` host tools that are held for approval, next to a
// chat that is idle, when the core stopped. `damage` may change the held run's record before the
// approvals are answered after the restart. Returns the reason the held run ended with.
//
// Nothing is launched, sent or dispatched for the held run, and the neighbouring run resumes and
// answers. The approved calls are the only dispatches there are: each ran once, before the held
// run's refusal and never after it.
async fn a_held_batch_stopped_by_a_restart(
    calls: usize,
    damage: impl FnOnce(&std::path::Path),
) -> String {
    let mut registry = None;
    let rig = Rig::start_with(gate_on_read(&mut registry))
        .await
        .with_storage();
    let registry = registry.unwrap();
    let mut events = rig.bus.subscribe();
    let neighbour = rig.chat("sdk-neighbour", &opening("BBBB-2222"));
    until_phase(&mut events, neighbour, AgentRunPhase::Waiting).await;
    let marker = if calls == 1 { "call-tool" } else { "call-two" };
    let held = rig.chat(
        "sdk-held",
        &format!(r#"go [{marker}:{READ}:{{"path":"a.txt"}}]"#),
    );
    until_approval(&mut events).await;
    let mut tools = rig.bus.subscribe();
    let requests_before = rig.mock.requests().len();
    assert_eq!(requests_before, 2, "one request of each run");
    sdk::suspend_all().await;
    rig.settle().await;
    let copy = rig.copy_of(held).expect("the held step was recorded");
    let stored: Vec<String> = binding_of(&copy)["pending"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(stored.len(), calls);
    assert_eq!(
        binding_of(&copy)["sdk"],
        Value::Null,
        "an open tool batch confirms no SDK position, so the record is never resumed in place"
    );
    damage(&copy);
    let launched_before = rig.ledger.child_stats().registered;

    let mut reasons = rig.bus.subscribe();
    for answered in 0..calls {
        if answered > 0 {
            until_approval(&mut events).await;
        }
        let pending = registry.list_pending(None, 1).pop().unwrap();
        registry
            .resolve(
                &pending.id,
                pending.revision,
                ApprovalDecision::Approve,
                ApprovalProvenance::DESKTOP,
            )
            .unwrap();
    }
    assert_eq!(rig.finish(held).await, AgentRunPhase::Error);
    let seen = reasons.drain_pending_snapshot();
    let reason = error_reason(&seen);
    assert_eq!(
        rig.executed.count(),
        calls,
        "each approved call ran once, not twice"
    );
    assert_eq!(
        rig.mock.requests().len(),
        requests_before,
        "no result was delivered and nothing more was inferred"
    );
    assert_eq!(
        rig.ledger.child_stats().registered,
        launched_before,
        "no process was launched for the refused run, not even one that was reaped at once"
    );

    // The host's own dispatches: every stored call ID started exactly once, all before the run
    // ended, and none after the refusal. The bus was followed from before the stop, with no lag.
    let (observed, lag) = tools.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0, "no event was lost");
    let started: Vec<(usize, String)> = observed
        .iter()
        .enumerate()
        .filter_map(|(at, event)| match &event.kind {
            EventKind::Tool(event_bus::ToolEvent::ToolStarted {
                call_id, run_id, ..
            }) if run_id.as_deref() == Some(&held.to_string()) => Some((at, call_id.clone())),
            _ => None,
        })
        .collect();
    for id in &stored {
        assert_eq!(
            started.iter().filter(|(_, started)| started == id).count(),
            1,
            "{id} was dispatched once"
        );
    }
    assert_eq!(started.len(), calls, "and nothing else was dispatched");
    let ended = observed
        .iter()
        .position(|event| {
            matches!(
                &event.kind,
                EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Error,
                    ..
                }) if run_id == &held.to_string()
            )
        })
        .expect("the held run's end was observed");
    assert!(
        started.iter().all(|(at, _)| *at < ended),
        "nothing was dispatched after the refusal"
    );
    // Without a restart boundary there is nothing to report a finding against, and the
    // reason, which a parent's model may read, carries no diagnostic.
    assert!(
        !seen.iter().any(|event| matches!(
            &event.kind,
            EventKind::Diagnostic(d) if d.source == "providers.claude_agent_sdk"
        )),
        "no diagnostic without a boundary"
    );
    assert!(!reason.contains("boundary"), "{reason}");

    turn(&rig, &mut events, neighbour, "still answering").await;
    let sent = rig.mock.requests();
    assert_eq!(
        sent.len(),
        requests_before + 1,
        "only the neighbour was served"
    );
    assert!(sent[requests_before].body.to_string().contains("BBBB-2222"));
    assert_eq!(
        rig.executed.count(),
        calls,
        "and nothing was dispatched for it"
    );
    assert_eq!(sdk::live_sessions(), 1, "only the neighbour has a session");

    stop(&rig, &mut events, neighbour).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.session_dirs().is_empty());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
    reason
}

// What a parent's model and the user read of a refusal: the runtime cuts the reason at 500
// characters, so what to do must come early enough to survive the cut.
fn assert_completed_batch_reason(reason: &str) {
    for needle in [
        "Start a new run or thread to continue",
        "no tool runs again",
        "finished on the host",
        "Recovery:",
        "cannot be resumed",
    ] {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
    assert!(
        !reason.contains("unanswered"),
        "it is not an outcome the host does not know: {reason}"
    );
}

// Given: a run whose last step called a host tool, held for approval, when its core stopped
// (the approved call then completes on the host, which now holds every result of the batch
// while its SDK session never received them)
// When: the run's next request arrives
// Then: it is the completed-batch case (not an unknown outcome): the run ends with that reason,
// whose concrete next step is in the terminal reason as the runtime cuts it, and a way out; the call
// ran once and is never dispatched again, nothing was launched or sent for it, the neighbouring
// run goes on, and nothing is left behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_completed_batch_the_session_never_received_ends_only_its_own_run_with_a_reason() {
    assert_completed_batch_reason(&a_held_batch_stopped_by_a_restart(1, |_| {}).await);
}

// Given: the same with a batch of two calls, which the runtime records as two result messages
// When: the run's next request arrives
// Then: both calls are answered in the batch's order across those messages, so it is the same
// completed-batch case, with the same guarantees for both stored call IDs
#[tokio::test(flavor = "multi_thread")]
async fn a_multi_call_completed_batch_recorded_as_separate_results_is_the_same_case() {
    assert_completed_batch_reason(&a_held_batch_stopped_by_a_restart(2, |_| {}).await);
}

// Given: the same held run whose record names a call that is not the batch it ended at
// When: the run's next request arrives
// Then: it is refused as a batch the host's results do not answer, with the reason and a way
// out, and the same guarantees hold
#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_names_another_batch_than_the_hosts_results_answer_is_refused() {
    let reason = a_held_batch_stopped_by_a_restart(1, |copy| {
        rewrite_binding(copy, |binding| {
            binding["pending"] = serde_json::json!(["toolu_not_in_the_batch"]);
        });
    })
    .await;
    for needle in [
        "Start a new run or thread to continue",
        "not answered by the host as that batch",
        "not the calls of the step the record ends at",
        "Recovery:",
    ] {
        assert!(reason.contains(needle), "{needle:?} not in {reason:?}");
    }
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn transcript_path(dir: &std::path::Path) -> std::path::PathBuf {
    fn find(dir: &std::path::Path) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = find(&path) {
                    return Some(found);
                }
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                return Some(path);
            }
        }
        None
    }
    find(&dir.join("config")).expect("the copy holds a transcript")
}

fn edit_transcript(dir: &std::path::Path, edit: impl FnOnce(&str) -> String) {
    let path = transcript_path(dir);
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, edit(&text)).unwrap();
}
