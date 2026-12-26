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
#[path = "module_fix_delegate_fixture/swap_model.rs"]
mod swap_model;

use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use event_bus::{AgentRunPhase, Event, EventKind};
use providers::provider::claude_agent_sdk as sdk;
use runtime::RunId;
use sandbox::approval::{ApprovalDecision, ApprovalProvenance};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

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

// A child that finishes naturally keeps its SDK session's copy, so the parent can ask it again.

const FOLLOW_UP_READ_B: &str = r#"follow-up [call-tool:read:{"path":"b.txt"}]"#;

fn child_config() -> runtime::RunConfig {
    runtime::RunConfig {
        model_preference: Some(runtime::ModelPreference {
            profile: PROFILE.into(),
            model: Some(MODEL.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    }
}

/// The requests of the run whose opening carries `identifier`, oldest first.
fn requests_of(rig: &Rig, identifier: &str) -> Vec<Recorded> {
    rig.mock
        .requests()
        .into_iter()
        .filter(|request| request.body["messages"].to_string().contains(identifier))
        .collect()
}

/// A parent chat and its child, which read `a.txt` and finished naturally.
async fn finished_child(
    rig: &Rig,
    events: &mut event_bus::EventReceiver,
    tag: &str,
    identifier: &str,
) -> (RunId, RunId) {
    let parent = rig.chat(
        &format!("sdk-follow-{tag}"),
        &opening(&format!("PPPP-{tag}")),
    );
    until_phase(events, parent, AgentRunPhase::Waiting).await;
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            child_prompt(identifier),
            child_config(),
        )
        .unwrap();
    assert_eq!(rig.finish(child).await, AgentRunPhase::Done);
    sdk::wait_retired().await;
    (parent, child)
}

/// Asks `child` again as its parent and waits for it to finish the new turn.
async fn ask_again(rig: &Rig, parent: RunId, child: RunId, text: &str) {
    let mut later = rig.bus.subscribe();
    rig.runtime
        .send_agent_message(parent, child, event_bus::AgentMessageKind::Send, text, None)
        .unwrap();
    until_phase(&mut later, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;
}

/// One tool call of a request and the result that answers it: the call's ID, the path it read,
/// the ID the result names and the result's text.
#[derive(Debug, PartialEq, Eq)]
struct CallPair {
    call_id: String,
    path: String,
    result_id: String,
    result: String,
}

/// Every tool call of the request in order, each with the result that names its ID (the pairs
/// are made by ID, so a swapped answer shows as a mismatch of content).
fn call_pairs(request: &Recorded) -> Vec<CallPair> {
    let mut calls = Vec::new();
    let mut results = Vec::new();
    for message in request.body["messages"].as_array().unwrap() {
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") => calls.push((
                    block["id"].as_str().unwrap().to_owned(),
                    block["input"]["path"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )),
                Some("tool_result") => {
                    let text = match &block["content"] {
                        Value::String(text) => text.clone(),
                        other => other
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|part| part["text"].as_str())
                            .collect(),
                    };
                    results.push((block["tool_use_id"].as_str().unwrap().to_owned(), text));
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        calls.len(),
        results.len(),
        "every call has exactly one result"
    );
    calls
        .into_iter()
        .map(|(call_id, path)| {
            let mut answers = results.iter().filter(|(id, _)| *id == call_id);
            let (result_id, text) = answers.next().expect("the call is answered").clone();
            // The CLI appends its own reminder to a result; only the tool's text is the host's.
            let result = text.split("\n<").next().unwrap_or_default().to_owned();
            assert!(answers.next().is_none(), "{call_id} is answered once");
            CallPair {
                call_id,
                path,
                result_id,
                result,
            }
        })
        .collect()
}

fn read_paths(rig: &Rig) -> Vec<String> {
    rig.executed
        .calls()
        .iter()
        .map(|(name, input)| format!("{name}:{}", input["path"].as_str().unwrap_or_default()))
        .collect()
}

// Given: a child that read a.txt and finished naturally, whose parent is alive
// When: the finished child is asked again (and reads b.txt)
// Then: its copy was kept with no process, resident slot or scratch directory and a record that
//       releases it; the ask resumes the same SDK session (the earlier turns come from the SDK's
//       own transcript) with the host's instructions, catalog and earlier messages as the same
//       prefix; the next normal request, which carries the tool result, reuses the whole input
//       before it, with every tool call answered once; the MCP catalog the session lists after the
//       resume is the one it listed before, and nothing was run again.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_child_asked_again_resumes_its_session_and_the_next_turn_reuses_the_prefix() {
    use claude_agent_sdk_support::continuity::{host_continuity_broken_with, instruction_blocks};
    const CHILD: &str = "CCCC-7001";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child(&rig, &mut events, "7001", CHILD).await;

    let copy = rig.copy_of(child).expect("a finished child keeps its copy");
    let before = binding_of(&copy);
    assert_eq!(before["holder"], 0, "no core owns it while it is finished");
    assert_eq!(sdk::live_sessions(), 1, "only the parent has a session");
    assert_eq!(sdk::resident_trees(), 1);
    assert_eq!(rig.copy_dirs().len(), 2);
    assert_eq!(
        rig.session_dirs().len(),
        1,
        "only the parent's scratch directory: {:?}",
        rig.session_dir_files()
    );
    let first_life = requests_of(&rig, CHILD);
    assert_eq!(first_life.len(), 2, "the call and the tool result");
    let question = first_life.last().unwrap().clone();
    let listed_before = mcp_lists(&copy);

    ask_again(&rig, parent, child, FOLLOW_UP_READ_B).await;

    let all = requests_of(&rig, CHILD);
    assert_eq!(all.len(), 4, "the follow-up and its tool result");
    let (resume, next) = (&all[2], &all[3]);
    let after = binding_of(&copy);
    assert_eq!(
        after["session_id"], before["session_id"],
        "the same SDK session"
    );
    assert_eq!(after["holder"], 0, "finished again");
    assert!(resume.body["messages"].to_string().contains(CHILD));
    assert_eq!(
        resume.message_count,
        question.message_count + 2,
        "the same conversation grew by the answer and the follow-up: nothing was flattened"
    );
    let instructions = instruction_blocks(&question);
    assert!(
        !instructions.is_empty(),
        "the host's instructions are in the request"
    );
    assert_eq!(
        host_continuity_broken_with(&question, resume, &instructions),
        None
    );
    assert!(next.last_is_tool_result);
    assert!(
        reuses_previous_input(resume, next),
        "the next request reused {} of {} input bytes",
        next.cached_bytes,
        resume.prompt_bytes
    );
    assert_eq!(
        host_continuity_broken_with(resume, next, &instructions),
        None
    );
    let old_pairs = call_pairs(&question);
    assert_eq!(old_pairs.len(), 1);
    assert_eq!(old_pairs[0].path, "a.txt");
    assert_eq!(old_pairs[0].result_id, old_pairs[0].call_id);
    assert_eq!(old_pairs[0].result, "contents of a.txt");
    let new_pairs = call_pairs(next);
    assert_eq!(new_pairs.len(), 2, "a.txt once and b.txt once, in order");
    assert_eq!(
        new_pairs[0], old_pairs[0],
        "the earlier call keeps its ID and its own result"
    );
    assert_ne!(new_pairs[1].call_id, new_pairs[0].call_id);
    assert_eq!(new_pairs[1].path, "b.txt");
    assert_eq!(new_pairs[1].result_id, new_pairs[1].call_id);
    assert_eq!(new_pairs[1].result, "contents of b.txt");
    assert_eq!(question.body["tools"], resume.body["tools"]);
    assert_eq!(resume.body["tools"], next.body["tools"]);
    assert!(
        question
            .tools
            .iter()
            .all(|name| name.starts_with("mcp__evorch__")),
        "{:?}",
        question.tools
    );
    let listed_after = mcp_lists(&copy);
    assert_eq!(
        listed_after.len(),
        listed_before.len() + 1,
        "the resumed session listed once"
    );
    assert_eq!(
        listed_after.last(),
        listed_before.last(),
        "the same names, descriptions, schemas and order after the resume"
    );
    let mut listed_names: Vec<String> = listed_after
        .last()
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| format!("mcp__evorch__{}", tool["name"].as_str().unwrap()))
        .collect();
    // The CLI sorts the names of the catalog it sends; the listing keeps the host's order.
    listed_names.sort();
    let mut wire_names = next.tools.clone();
    wire_names.sort();
    assert_eq!(
        listed_names, wire_names,
        "and the same tools as the wire's catalog"
    );
    assert_eq!(
        read_paths(&rig),
        ["read:a.txt", "read:b.txt"],
        "nothing was run again"
    );

    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    sdk::forget_run(&child.to_string());
    sdk::wait_retired().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert!(rig.children().is_empty(), "{:?}", rig.children());
}

/// A kept-alive chat parent for a test that gives its children the `read` tool without storage.
fn parent_without_storage(rig: &Rig, identifier: &str) -> RunId {
    rig.runtime.delegate_background(
        runtime::Role::Worker,
        opening(identifier),
        runtime::RunConfig {
            interactive: true,
            keep_alive: true,
            ..child_config()
        },
    )
}

fn child_prompt(identifier: &str) -> String {
    format!(
        r#"{} [call-tool:read:{{"path":"a.txt"}}]"#,
        opening(identifier)
    )
}

/// How many processes the ledger has registered: a request that starts a session raises it.
fn launched(rig: &Rig) -> u64 {
    rig.ledger.child_stats().registered
}

fn assert_copy_released(copy: &std::path::Path, session: &Value) {
    let record = binding_of(copy);
    assert_eq!(record["holder"], 0, "no core owns it while it is finished");
    assert_eq!(&record["session_id"], session);
}

// Given: a finished child whose record is then lost
// When: it is asked again
// Then: the ask is refused before anything is registered, with the reason and a way out (#1761:
//       no session is left to continue), nothing reached the model and no process was started
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_child_whose_record_is_lost_is_refused_before_it_is_asked() {
    const CHILD: &str = "CCCC-7002";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child(&rig, &mut events, "7002", CHILD).await;
    let copy = rig.copy_of(child).expect("a finished child keeps its copy");
    std::fs::remove_file(copy.join("binding.json")).unwrap();
    let sent = requests_of(&rig, CHILD).len();
    let launched_before = launched(&rig);

    let result = rig.runtime.send_agent_message(
        parent,
        child,
        event_bus::AgentMessageKind::Send,
        FOLLOW_UP_READ_B,
        None,
    );
    let Err(runtime::RuntimeError::RunRestoreFailed {
        reason: runtime::RunRestoreFailure::UnsupportedConfig(refusal),
        ..
    }) = result
    else {
        panic!("the ask is refused before it is registered: {result:?}");
    };
    assert!(
        refusal.contains("has finished") && refusal.contains("new run or thread"),
        "{refusal:?}"
    );
    assert_eq!(
        rig.runtime.inspect_agent(child).unwrap().phase,
        AgentRunPhase::Done,
        "the child was not restarted"
    );
    assert_eq!(
        requests_of(&rig, CHILD).len(),
        sent,
        "nothing reached the model"
    );
    assert_eq!(launched(&rig), launched_before, "no process was started");
    assert_eq!(rig.executed.count(), 1);

    stop(&rig, &mut events, parent).await;
    rig.settle().await;
}

// Given: runs that end naturally but cannot be asked again: a root run, and a child without a
//        run store
// When: they finish
// Then: nothing of their copy stays
#[tokio::test(flavor = "multi_thread")]
async fn a_root_run_and_a_child_without_a_store_keep_no_copy() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let root = rig.spawn("a root run");
    assert_eq!(rig.finish(root).await, AgentRunPhase::Done);
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());

    let rig = Rig::start_observing_mcp().await;
    let mut events = rig.bus.subscribe();
    let parent = parent_without_storage(&rig, "PPPP-7003");
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            child_prompt("CCCC-7003"),
            child_config(),
        )
        .unwrap();
    assert_eq!(rig.finish(child).await, AgentRunPhase::Done);
    sdk::wait_retired().await;
    assert!(rig.copy_of(child).is_none());
    assert_eq!(
        rig.copy_dirs().len(),
        1,
        "only the parent's copy: {:?}",
        rig.copy_dirs()
    );
    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

// Given: a child whose tool call waits for an approval
// When: it is stopped there
// Then: it ends as stopped, which no follow-up outlives: nothing of its copy stays
#[tokio::test(flavor = "multi_thread")]
async fn a_child_stopped_before_it_finishes_keeps_no_copy() {
    let mut registry = None;
    let rig = Rig::start_observing_mcp_with(gate_on_read(&mut registry))
        .await
        .with_storage();
    let mut events = rig.bus.subscribe();
    let parent = rig.chat("sdk-follow-7004", &opening("PPPP-7004"));
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            child_prompt("CCCC-7004"),
            child_config(),
        )
        .unwrap();
    until_approval(&mut events).await;
    stop(&rig, &mut events, child).await;
    sdk::wait_retired().await;
    assert!(rig.copy_of(child).is_none());
    assert_eq!(
        rig.copy_dirs().len(),
        1,
        "only the parent's copy: {:?}",
        rig.copy_dirs()
    );
    assert_eq!(rig.executed.count(), 0);
    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

// Given: a finished child that its operator then stopped
// When: it is asked again
// Then: the ask is refused as stopped by the operator; nothing reached the model and nothing was
//       started, and the copy it kept stays, with no process
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_child_that_was_stopped_is_not_asked_but_keeps_its_copy() {
    const CHILD: &str = "CCCC-7005";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child(&rig, &mut events, "7005", CHILD).await;
    let copy = rig.copy_of(child).expect("a finished child keeps its copy");
    let session = binding_of(&copy)["session_id"].clone();
    let sent = requests_of(&rig, CHILD).len();
    let launched_before = launched(&rig);

    rig.runtime
        .stop(child, runtime::StopScope::SelfOnly)
        .unwrap();
    let refused = rig
        .runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            FOLLOW_UP_READ_B,
            None,
        )
        .expect_err("a stopped child is not asked again");
    assert!(
        refused.to_string().contains("ユーザーが停止した"),
        "{refused}"
    );
    sdk::wait_retired().await;
    assert_eq!(requests_of(&rig, CHILD).len(), sent);
    assert_eq!(launched(&rig), launched_before);
    assert_copy_released(&copy, &session);
    assert_eq!(
        rig.session_dirs().len(),
        1,
        "only the parent's scratch directory: {:?}",
        rig.session_dir_files()
    );
    assert_eq!(sdk::live_sessions(), 1);

    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    sdk::forget_run(&child.to_string());
    sdk::wait_retired().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

/// A parent chat and its finished child, whose retirement is held until `release` is dropped
/// (the end of the child's run is pending until then).
struct HeldChild {
    rig: Rig,
    events: event_bus::EventReceiver,
    parent: RunId,
    child: RunId,
    release: std::sync::mpsc::Sender<()>,
}

async fn child_finished_while_retiring(identifier: &str, tag: &str) -> HeldChild {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let parent = rig.chat(
        &format!("sdk-follow-{tag}"),
        &opening(&format!("PPPP-{tag}")),
    );
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let hold = rig.executed.hold_at(1);
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            child_prompt(identifier),
            child_config(),
        )
        .unwrap();
    hold.reached().await;
    let (held, reached, release) = claude_agent_sdk_support::held::Held::new();
    sdk::retire_with_proc_source_for_tests(Some((child.to_string(), held)));
    hold.release();
    assert_eq!(rig.finish(child).await, AgentRunPhase::Done);
    reached.notified().await;
    assert!(
        sdk::end_pending_for_tests(&child.to_string()),
        "the keep decision of the finished child is a pending end of its run"
    );
    HeldChild {
        rig,
        events,
        parent,
        child,
        release,
    }
}

// Given: a finished child whose retirement is held (its copy is not yet kept)
// When: it is asked again, and the retirement is let go
// Then: the ask is accepted and waits; it is served by a session that resumes the same SDK
//       session once the end is done, and the child finishes again with its copy kept
#[tokio::test(flavor = "multi_thread")]
async fn a_child_asked_while_its_end_is_pending_is_served_after_it() {
    const CHILD: &str = "CCCC-7006";
    let HeldChild {
        rig,
        mut events,
        parent,
        child,
        release,
    } = child_finished_while_retiring(CHILD, "7006").await;
    let first_life = requests_of(&rig, CHILD).len();
    let mut later = rig.bus.subscribe();
    rig.runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            FOLLOW_UP_READ_B,
            None,
        )
        .expect("the ask is accepted");
    assert_eq!(
        requests_of(&rig, CHILD).len(),
        first_life,
        "nothing is sent before the end"
    );
    drop(release);
    until_phase(&mut later, child, AgentRunPhase::Done).await;
    sdk::wait_retired().await;
    sdk::retire_with_proc_source_for_tests(None);

    let all = requests_of(&rig, CHILD);
    assert_eq!(all.len(), first_life + 2);
    let copy = rig.copy_of(child).expect("kept again");
    assert_eq!(binding_of(&copy)["holder"], 0);
    assert_eq!(read_paths(&rig), ["read:a.txt", "read:b.txt"]);
    assert_eq!(
        all[first_life].message_count,
        all[first_life - 1].message_count + 2,
        "the same session continued the conversation"
    );
    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    sdk::forget_run(&child.to_string());
    sdk::wait_retired().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

// Given: a finished child whose retirement is held and whose SDK session record is gone, so
//        that only a host summary could continue it
// When: its parent sends it a message with its `send` tool while the end is pending
// Then: it is refused as still being released, and no mark is written that the end's reclaim of
//       the directory would race; nothing is sent to the child
#[tokio::test(flavor = "multi_thread")]
async fn finished_child_being_retired_takes_no_continuation_mark() {
    const CHILD: &str = "CCCC-7012";
    let HeldChild {
        rig,
        mut events,
        parent,
        child,
        release,
    } = child_finished_while_retiring(CHILD, "7012").await;
    let dir = sdk::run_copy_dir(&child.to_string()).expect("the run dir");
    std::fs::remove_file(dir.join("binding.json")).expect("the session record was written");
    let sent = requests_of(&rig, CHILD).len();

    let output = parent_tool_send(&rig, &mut events, parent, child, "continue").await;
    assert!(output.contains("still being released"), "{output}");
    assert!(!dir.join("intent.json").exists(), "no mark");
    assert_eq!(requests_of(&rig, CHILD).len(), sent);

    drop(release);
    sdk::wait_retired().await;
    sdk::retire_with_proc_source_for_tests(None);
    assert!(
        !dir.join("intent.json").exists(),
        "no mark after the reclaim"
    );
    assert_eq!(requests_of(&rig, CHILD).len(), sent);
    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    sdk::forget_run(&child.to_string());
    sdk::wait_retired().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

// Given: a finished child that keeps its copy, whose parent then ends
// When: the parent's subtree is cancelled
// Then: the parent's ending alone left the copy (no process, no slot); the cancellation ends it, and
//       the child is not asked again
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_copy_survives_its_parents_end_and_goes_with_the_cancellation() {
    const CHILD: &str = "CCCC-7007";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let (parent, child) = finished_child(&rig, &mut events, "7007", CHILD).await;
    let copy = rig.copy_of(child).expect("a finished child keeps its copy");
    let session = binding_of(&copy)["session_id"].clone();

    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    assert_copy_released(&copy, &session);
    assert!(rig.children().is_empty(), "{:?}", rig.children());
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    assert_eq!(sdk::live_sessions(), 0);

    let sent = requests_of(&rig, CHILD).len();
    let launched_before = launched(&rig);
    rig.runtime.cancel_subtree(parent).unwrap();
    sdk::wait_retired().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
    assert!(
        rig.runtime
            .send_agent_message(
                parent,
                child,
                event_bus::AgentMessageKind::Send,
                FOLLOW_UP_READ_B,
                None,
            )
            .is_err(),
        "a cancelled child is not asked again"
    );
    assert_eq!(requests_of(&rig, CHILD).len(), sent);
    assert_eq!(launched(&rig), launched_before);
    rig.settle().await;
}

// Given: a finished child whose retirement is held
// When: it is cancelled, and the retirement is let go
// Then: nothing of its copy or scratch is left, whichever of the keep decision and the cancellation
//       came first, and only the parent still holds a resident tree
#[tokio::test(flavor = "multi_thread")]
async fn a_child_cancelled_while_its_end_is_pending_leaves_nothing() {
    const CHILD: &str = "CCCC-7008";
    let HeldChild {
        rig,
        mut events,
        parent,
        child,
        release,
    } = child_finished_while_retiring(CHILD, "7008").await;
    rig.runtime.cancel(child).unwrap();
    drop(release);
    sdk::wait_retired().await;
    sdk::retire_with_proc_source_for_tests(None);
    assert!(rig.copy_of(child).is_none());
    assert_eq!(
        rig.copy_dirs().len(),
        1,
        "only the parent's copy: {:?}",
        rig.copy_dirs()
    );
    assert_eq!(rig.session_dirs().len(), 1, "{:?}", rig.session_dir_files());
    assert_eq!(sdk::resident_trees(), 1, "only the parent's");
    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

// Given: a finished child that keeps its copy, asked again with a tool call that waits for an
//        approval
// When: the child is stopped there
// Then: the run ends and its copy goes with it (a stopped child is not asked again); the parent
//       keeps its session and answers its next turn
#[tokio::test(flavor = "multi_thread")]
async fn a_child_stopped_during_a_follow_up_ends_its_copy_and_spares_its_parent() {
    const CHILD: &str = "CCCC-7009";
    let mut registry = None;
    let rig = Rig::start_observing_mcp_with(gate_on_read(&mut registry))
        .await
        .with_storage();
    let registry = registry.unwrap();
    let mut events = rig.bus.subscribe();
    let parent = rig.chat("sdk-follow-7009", &opening("PPPP-7009"));
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            child_prompt(CHILD),
            child_config(),
        )
        .unwrap();
    until_approval(&mut events).await;
    let pending = registry.list_pending(None, 1).pop().unwrap();
    registry
        .resolve(
            &pending.id,
            pending.revision,
            ApprovalDecision::Approve,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    assert_eq!(rig.finish(child).await, AgentRunPhase::Done);
    sdk::wait_retired().await;
    assert!(
        rig.copy_of(child).is_some(),
        "a finished child keeps its copy"
    );

    let mut later = rig.bus.subscribe();
    rig.runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            FOLLOW_UP_READ_B,
            None,
        )
        .unwrap();
    until_approval(&mut later).await;
    stop(&rig, &mut later, child).await;
    sdk::wait_retired().await;
    assert!(rig.copy_of(child).is_none());
    assert_eq!(
        rig.copy_dirs().len(),
        1,
        "only the parent's copy: {:?}",
        rig.copy_dirs()
    );
    assert_eq!(sdk::live_sessions(), 1, "the parent keeps its session");

    turn(&rig, &mut events, parent, "still here").await;
    assert_eq!(sdk::live_sessions(), 1);
    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

/// A credential-shaped value, assembled here and never a real one.
fn dummy_credential() -> String {
    format!("{}_{}", "ghp", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8")
}

// Given: a child whose SDK transcript copy comes to hold a credential-shaped value while it runs
//        (the host stops a run whose response shows one, so the value is planted in the copy: what
//        a copy that outlives the host's redaction of its own saved history would hold)
// When: the child finishes naturally, everything else being as for a child that is kept
// Then: its copy is not kept (the host's redacted history and the copy no longer agree): nothing of
//       the child stays on disk and it cannot be asked again; the parent's own copy is untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_child_whose_copy_holds_a_credential_keeps_no_copy() {
    const CHILD: &str = "CCCC-7011";
    let rig = Rig::start_observing_mcp().await.with_storage();
    let mut events = rig.bus.subscribe();
    let parent = rig.chat("sdk-follow-7011", &opening("PPPP-7011"));
    until_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let hold = rig.executed.hold_at(1);
    let child = rig
        .runtime
        .delegate_background_as_child(
            parent,
            runtime::Role::Worker,
            child_prompt(CHILD),
            child_config(),
        )
        .unwrap();
    hold.reached().await;
    let copy = sdk::run_copy_dir(&child.to_string()).unwrap();
    std::fs::write(
        copy.join("config/planted.txt"),
        format!("the key is {}", dummy_credential()),
    )
    .unwrap();
    hold.release();
    assert_eq!(rig.finish(child).await, AgentRunPhase::Done);
    sdk::wait_retired().await;

    assert!(rig.copy_of(child).is_none(), "the SDK's copy was not kept");
    assert!(
        !copy.join("binding.json").exists() && !copy.join("config").exists(),
        "nothing of the child stays but its launch record: {copy:?}"
    );
    assert_eq!(
        rig.copy_dirs().len(),
        1,
        "only the parent's copy: {:?}",
        rig.copy_dirs()
    );
    stop(&rig, &mut events, parent).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

/// The disk has no room for a terminal snapshot; the checkpoints before it were saved.
fn refuse_terminal_snapshots(rig: &Rig) {
    snapshot_db(rig)
        .execute_batch(
            "CREATE TRIGGER full_disk_insert BEFORE INSERT ON run_contexts \
               WHEN NEW.terminal_phase <> 'Checkpoint' \
               BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END; \
             CREATE TRIGGER full_disk_update BEFORE UPDATE ON run_contexts \
               WHEN NEW.terminal_phase <> 'Checkpoint' \
               BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;",
        )
        .unwrap();
}

fn free_the_disk(rig: &Rig) {
    snapshot_db(rig)
        .execute_batch("DROP TRIGGER full_disk_insert; DROP TRIGGER full_disk_update;")
        .unwrap();
}

fn snapshot_db(rig: &Rig) -> rusqlite::Connection {
    rusqlite::Connection::open(rig.dir.path().join("sdk-e2e.db")).unwrap()
}

/// The SDK's transcript files of a run's copy, with their contents.
fn transcripts(copy: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut dirs = vec![copy.join("config")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                found.push((path.clone(), std::fs::read(path).unwrap()));
            }
        }
    }
    found.sort();
    found
}

fn snapshot_failed(events: &[Event], run: RunId) -> bool {
    events.iter().any(|event| {
        matches!(
            &event.kind,
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code == event_bus::event::diagnostic_codes::CONTEXT_SNAPSHOT_FAILED
                    && diagnostic.run_id.as_deref() == Some(run.to_string().as_str())
        )
    })
}

/// The run's processes and resident slot are gone, its record and transcript copy are not.
fn assert_record_kept(rig: &Rig, run: RunId) -> std::path::PathBuf {
    assert_eq!(sdk::live_sessions(), 0);
    assert!(rig.children().is_empty(), "{:?}", rig.children());
    assert!(rig.session_dirs().is_empty(), "{:?}", rig.session_dirs());
    let copy = rig.copy_of(run).expect("the session record is kept");
    assert!(
        !transcripts(&copy).is_empty(),
        "the transcript copy is kept"
    );
    copy
}

/// The configuration the chat was started with, as the host passes it to continue the run.
fn chat_config() -> runtime::RunConfig {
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
    }
}

async fn an_unsaved_run_continues_from_its_record(restart: bool) {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    let prompt = format!(
        "{} [call-tool:{READ}:{{\"path\":\"a.txt\"}}]",
        opening("AAAA-1111")
    );
    let run = rig.chat("sdk-unsaved", &prompt);
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    assert_eq!(rig.executed.count(), 1);
    let session = binding_of(&rig.copy_of(run).expect("a copy exists"))["session_id"].clone();
    let sent = rig.mock.requests();

    refuse_terminal_snapshots(&rig);
    let mut stopping = rig.bus.subscribe();
    stop(&rig, &mut events, run).await;
    rig.settle().await;
    assert!(snapshot_failed(
        &stopping.drain_pending_snapshot_counting_lag().0,
        run
    ));
    let copy = assert_record_kept(&rig, run);
    assert_eq!(binding_of(&copy)["session_id"], session);
    free_the_disk(&rig);

    let (runtime, bus) = if restart {
        rig.restart_sdk_host();
        let next = rig.next_process(false);
        (next.runtime, next.bus)
    } else {
        (rig.runtime.clone(), rig.bus.clone())
    };
    let mut later = bus.subscribe();
    runtime
        .continue_goal(run, "second question".into(), chat_config())
        .unwrap();
    until_phase(&mut later, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), sent.len() + 1, "one request for the turn");
    let (before, next) = (&sent[sent.len() - 1], &requests[sent.len()]);
    assert_eq!(
        claude_agent_sdk_support::continuity::host_continuity_broken(before, next),
        None
    );
    assert!(
        reuses_previous_input(before, next),
        "the kept session reused {} of {} input bytes",
        next.cached_bytes,
        before.prompt_bytes
    );
    assert_eq!(binding_of(&copy)["session_id"], session, "the same session");
    assert_eq!(
        rig.executed.count(),
        1,
        "the finished call was not run again"
    );

    // With the snapshot saved the end reclaims the record as it always did.
    runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut later, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}

// Given: a chat the SDK answered with a finished tool call, and a disk that cannot take the
//        run's terminal snapshot
// When: the run ends, and its user sends it a message
// Then: its processes are gone but its session record and transcript copy are kept; the message
//       resumes the same SDK session, reusing its input, and the call is not run again; the next
//       end, whose snapshot is saved, removes the record
#[tokio::test(flavor = "multi_thread")]
async fn an_unsaved_terminal_snapshot_keeps_the_session_record_for_the_next_message() {
    an_unsaved_run_continues_from_its_record(false).await;
}

// Given: the same run
// When: the core restarts and the message arrives in the new process
// Then: as above: the run is not refused for a missing session record
#[tokio::test(flavor = "multi_thread")]
async fn an_unsaved_terminal_snapshot_keeps_the_session_record_across_a_restart() {
    an_unsaved_run_continues_from_its_record(true).await;
}

// Given: a chat the SDK answered in, whose run task panics at its next request: nothing of the
//        run is saved on that path
// When: the run ends in error
// Then: its processes are gone and its session record and transcript copy are kept; deleting
//       its thread removes them
#[tokio::test(flavor = "multi_thread")]
async fn a_panicked_run_keeps_its_session_record_until_its_thread_is_deleted() {
    let armed = Arc::new(AtomicBool::new(false));
    let swap: swap_model::Swap = {
        let armed = armed.clone();
        Arc::new(move |tools| {
            assert!(!armed.load(Ordering::SeqCst), "injected model panic");
            tools.to_vec()
        })
    };
    let rig = Rig::start_observing_mcp_wrapped(
        move |inner| swap_model::DelegateSwapModel::wrap(inner, Some(swap)),
        prompts(),
    )
    .await
    .with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-panic", &opening("AAAA-1111"));
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let before = transcripts(&rig.copy_of(run).expect("a copy exists"));

    armed.store(true, Ordering::SeqCst);
    rig.runtime
        .send_message(run, "second question".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Error).await;
    rig.settle().await;
    let copy = assert_record_kept(&rig, run);
    assert_eq!(transcripts(&copy), before);

    sdk::forget_run(&run.to_string());
    rig.settle().await;
    assert!(rig.copy_dirs().is_empty(), "{:?}", rig.copy_dirs());
}
