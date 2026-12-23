//! The stop of the resident SDK sessions for a clean stop of the core (#1763): the latch, the
//! retirement of the idle sessions, the release of their records, and what a session that is
//! busy, late, held or past the deadline leaves unconfirmed. The product client, sandbox and
//! bridge run for real against the loopback stand-in (no real account); like the SDK E2E they
//! need the pinned bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail, never skip, without it.
//!
//! The hub is process-wide state: run each test in its own process (nextest does).
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/live_rig.rs"]
mod live_rig;
#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::sync::{Arc, Mutex, mpsc};

use live_rig::{LiveRig, RigSpec};
use providers::{
    Message, Role,
    provider::claude_agent_sdk::{
        HostProc, ProcSource, ProcStat, begin_restart_stop, live_sessions, release_run,
        retire_with_proc_source_for_tests, run_copy_dir, wait_retired,
    },
};
use serde_json::Value;

const FAR: std::time::Duration = std::time::Duration::from_secs(3600);

fn far() -> tokio::time::Instant {
    tokio::time::Instant::now() + FAR
}

async fn rig() -> Arc<LiveRig> {
    Arc::new(
        LiveRig::with(RigSpec {
            offline: true,
            ..RigSpec::default()
        })
        .await,
    )
}

fn user(text: &str) -> Message {
    LiveRig::text(Role::User, text)
}

/// The run answers one input and its session waits for the next; returns the conversation so far.
async fn idle(rig: &LiveRig, run: &str) -> Vec<Message> {
    let mut conversation = vec![user("hello")];
    let answer = rig.send(run, &conversation).await.unwrap().message;
    conversation.push(answer);
    conversation
}

/// The run's next input, whose answer the stand-in holds until `release`; resolves once the
/// request has arrived, with the task that finishes when it was answered.
async fn held_follow_up(
    rig: &Arc<LiveRig>,
    run: &str,
    mut conversation: Vec<Message>,
) -> tokio::task::JoinHandle<()> {
    let ordinal = rig.mock.requests().len() + 1;
    rig.mock.hold_response(ordinal);
    conversation.push(user("again"));
    let rig_for_task = Arc::clone(rig);
    let request = LiveRig::request(run, &conversation);
    let task = tokio::spawn(async move {
        use providers::ProviderClient;
        rig_for_task
            .client
            .send(&rig_for_task.auth, &request)
            .await
            .unwrap();
    });
    rig.mock.wait_requests(ordinal).await;
    task
}

fn record_path(run: &str) -> std::path::PathBuf {
    run_copy_dir(run).unwrap().join("binding.json")
}

fn record_of(run: &str) -> Value {
    serde_json::from_slice(&std::fs::read(record_path(run)).unwrap()).unwrap()
}

fn holder_of(run: &str) -> u64 {
    record_of(run)["holder"].as_u64().unwrap()
}

fn own() -> u64 {
    u64::from(std::process::id())
}

/// Every session is gone, every child accounted for, nothing left in the table.
async fn assert_all_reaped(rig: &LiveRig) {
    wait_retired().await;
    rig.ledger.reap_all_children().await.unwrap();
    let stats = rig.ledger.child_stats();
    assert_eq!(stats.unconfirmed, 0);
    assert_eq!(stats.registered, stats.reaped);
    assert_eq!(live_sessions(), 0);
}

// Given: one idle session and one in flight when the stop begins
// When: a third run asks for a session, the one in flight is answered (so that it is idle again
//       before the stop takes the sessions), and the stop finishes and releases the records
// Then: the third is refused; both sessions are confirmed stopped; each holds its marker until
//       its record is released, and every record then says that no core holds it
#[tokio::test(flavor = "multi_thread")]
async fn a_session_returned_late_is_confirmed_with_the_idle_one_and_both_records_are_released() {
    let rig = rig().await;
    idle(&rig, "stop-e1-a").await;
    let b = idle(&rig, "stop-e1-b").await;
    let b_task = held_follow_up(&rig, "stop-e1-b", b).await;

    let stopping = begin_restart_stop();
    let refused = rig.send("stop-e1-c", &[user("hello")]).await;
    assert!(refused.is_err(), "a stopping core starts no session");
    rig.mock.release();
    b_task.await.unwrap();

    let stop = stopping.finish(far()).await;
    assert!(stop.unconfirmed().is_empty(), "{:?}", stop.unconfirmed());
    let mut confirmed = stop.confirmed_runs();
    confirmed.sort();
    assert_eq!(confirmed, ["stop-e1-a", "stop-e1-b"]);
    assert_eq!(live_sessions(), 2, "the markers stay until the release");
    assert_eq!(holder_of("stop-e1-a"), own());

    let unconfirmed = stop
        .release_holders(std::time::Instant::now() + FAR)
        .unwrap();
    assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
    assert_eq!(holder_of("stop-e1-a"), 0);
    assert_eq!(holder_of("stop-e1-b"), 0);
    assert_all_reaped(&rig).await;
}

// Given: one idle session and one still in flight when the stop finishes
// When: the run in flight is ended (terminal) and then answered
// Then: it is unconfirmed and keeps its record and its marker through the end; its answer does
//       not turn the marker back into a session; the owner's release ends the run after the
//       session was retired; the idle one is confirmed
#[tokio::test(flavor = "multi_thread")]
async fn a_session_still_in_flight_is_unconfirmed_and_its_end_waits_for_its_owner() {
    let rig = rig().await;
    idle(&rig, "stop-e2-a").await;
    let b = idle(&rig, "stop-e2-b").await;
    let b_task = held_follow_up(&rig, "stop-e2-b", b).await;

    let stop = begin_restart_stop().finish(far()).await;
    assert_eq!(stop.confirmed_runs(), ["stop-e2-a"]);
    assert_eq!(stop.unconfirmed().len(), 1);
    assert!(stop.unconfirmed().contains_key("stop-e2-b"));
    assert_eq!(holder_of("stop-e2-b"), own());

    release_run("stop-e2-b");
    assert_eq!(live_sessions(), 2, "the marker of B stays through its end");
    assert!(record_path("stop-e2-b").exists(), "so does its record");

    rig.mock.release();
    b_task.await.unwrap();
    assert_eq!(live_sessions(), 1, "B's owner released its marker");
    let unconfirmed = stop
        .release_holders(std::time::Instant::now() + FAR)
        .unwrap();
    assert_eq!(unconfirmed.keys().collect::<Vec<_>>(), ["stop-e2-b"]);
    assert_eq!(holder_of("stop-e2-a"), 0);
    assert_all_reaped(&rig).await;
    assert!(
        !record_path("stop-e2-b").exists(),
        "the end of B was carried out after its session was retired"
    );
}

/// A process table that stops the first time it is read, until the gate is dropped.
struct Held {
    reached: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    gate: Mutex<mpsc::Receiver<()>>,
}

impl Held {
    fn wait(&self) {
        if let Some(reached) = self.reached.lock().unwrap().take() {
            let _ = reached.send(());
            // Returns when the sender of the gate is dropped.
            let _ = self.gate.lock().unwrap().recv();
        }
    }
}

impl ProcSource for Held {
    fn pids(&self) -> Result<Vec<u32>, String> {
        self.wait();
        HostProc.pids()
    }
    fn stat(&self, pid: u32) -> Result<Option<ProcStat>, String> {
        HostProc.stat(pid)
    }
    fn ns_pids(&self, pid: u32) -> Result<Option<Vec<u32>>, String> {
        HostProc.ns_pids(pid)
    }
}

// Given: an idle session whose retirement is held in the middle of looking at its process tree
// When: the run is ended (terminal) while the stop is still retiring it, then the retirement
//       completes, and the records are released
// Then: the stop does not finish before the retirement; the marker and the record stay through
//       the end and through the finish; the release finds the record and writes it (which it
//       could not if the end of the run had been carried out first), and the run is ended only
//       after that
#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_overlaps_the_retirement_is_carried_out_after_the_record_was_released() {
    let rig = rig().await;
    idle(&rig, "stop-e3-a").await;
    let (reached, arrived) = tokio::sync::oneshot::channel();
    let (open, gate) = mpsc::channel::<()>();
    retire_with_proc_source_for_tests(Some((
        "stop-e3-a".into(),
        Arc::new(Held {
            reached: Mutex::new(Some(reached)),
            gate: Mutex::new(gate),
        }),
    )));

    let stopping = begin_restart_stop();
    let finishing = tokio::spawn(stopping.finish(far()));
    arrived.await.unwrap();
    assert!(!finishing.is_finished(), "the retirement is not done");
    release_run("stop-e3-a");
    assert_eq!(live_sessions(), 1);
    assert!(record_path("stop-e3-a").exists());

    drop(open);
    let stop = finishing.await.unwrap();
    assert_eq!(stop.confirmed_runs(), ["stop-e3-a"]);
    assert_eq!(live_sessions(), 1, "the marker stays until the release");
    assert!(
        record_path("stop-e3-a").exists(),
        "nothing ended the run before its record was released"
    );

    let unconfirmed = stop
        .release_holders(std::time::Instant::now() + FAR)
        .unwrap();
    assert!(unconfirmed.is_empty(), "{unconfirmed:?}");
    retire_with_proc_source_for_tests(None);
    assert_all_reaped(&rig).await;
    assert!(
        !record_path("stop-e3-a").exists(),
        "the run was ended once its record was released"
    );
}

// Given: an idle session and a deadline that has passed when the stop finishes
// When: the stop finishes
// Then: the session is not retired by the stop: it is unconfirmed, nothing is left to release,
//       the marker is gone, and the session's own drop stopped and reaped it
#[tokio::test(flavor = "multi_thread")]
async fn a_deadline_that_passed_leaves_the_session_unconfirmed_and_to_its_drop() {
    let rig = rig().await;
    idle(&rig, "stop-e4-a").await;

    let stop = begin_restart_stop()
        .finish(tokio::time::Instant::now())
        .await;
    assert!(stop.confirmed_runs().is_empty());
    assert_eq!(stop.unconfirmed().keys().collect::<Vec<_>>(), ["stop-e4-a"]);
    assert_eq!(live_sessions(), 0);
    assert_eq!(holder_of("stop-e4-a"), own());
    drop(stop);
    assert_all_reaped(&rig).await;
}

// Given: a session confirmed stopped, and a deadline for the release that has passed
// When: the records are released
// Then: nothing is written (the record is byte for byte as it was), the error says so, and the
//       session and its marker are released to their drop
#[tokio::test(flavor = "multi_thread")]
async fn a_record_is_not_written_once_the_deadline_passed() {
    let rig = rig().await;
    idle(&rig, "stop-e5-a").await;
    let stop = begin_restart_stop().finish(far()).await;
    assert_eq!(stop.confirmed_runs(), ["stop-e5-a"]);
    let before = std::fs::read(record_path("stop-e5-a")).unwrap();

    let error = stop.release_holders(std::time::Instant::now()).unwrap_err();
    assert!(error.contains("deadline"), "{error}");
    assert_eq!(std::fs::read(record_path("stop-e5-a")).unwrap(), before);
    assert_all_reaped(&rig).await;
}
