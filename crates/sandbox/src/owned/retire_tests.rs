//! The retirement of an ordinary owned child on macOS (ADR 0054 D2): its ledger entry leaves as
//! reaped only after its killed group was confirmed empty before the launcher was reaped, on
//! every path that retires one; a group not confirmed leaves it as unconfirmed.
//!
//! Each target starts a descendant that stays in its group and outlives it, then exits. The
//! confirmation is observed through the ledger's own records and the kernel's process table;
//! the failing case replaces the group wait with one that refuses.
use std::{
    io::{BufRead as _, BufReader},
    process::Stdio,
};

use tokio::io::AsyncBufReadExt as _;

use crate::{
    SpawnLedger,
    group::{Kernel, Source as _, WaitError},
    ledger::{ChildKind, ChildStats},
    owned::{OwnedChild, OwnedCommand, OwnedSession},
};

/// Starts a descendant that stays in the group, prints its pid, and exits.
fn leaves_a_descendant() -> OwnedCommand {
    let mut command = OwnedCommand::new("/bin/sh");
    command
        .args([
            "-c",
            "/bin/sleep 300 </dev/null >/dev/null 2>&1 & echo $!; exit 0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn refuse(_: u32, _: &[u32], _: std::time::Instant) -> Result<(), WaitError> {
    Err(WaitError::StillRunning(1))
}

fn not_running(pid: u32) -> bool {
    Kernel
        .process(pid)
        .unwrap()
        .is_none_or(|process| process.zombie)
}

fn running(pid: u32) -> bool {
    Kernel
        .process(pid)
        .unwrap()
        .is_some_and(|process| !process.zombie)
}

const REAPED: ChildStats = ChildStats {
    registered: 1,
    reaped: 1,
    unconfirmed: 0,
};
const UNCONFIRMED: ChildStats = ChildStats {
    registered: 1,
    reaped: 0,
    unconfirmed: 1,
};

async fn spawn_child(ledger: &SpawnLedger, refusing: bool) -> (OwnedChild, u32) {
    let admit = SpawnLedger::admit_optional(Some(ledger)).unwrap();
    let mut child =
        OwnedChild::spawn_in(&admit, ChildKind::Other, None, &mut leaves_a_descendant()).unwrap();
    if refusing {
        child.set_group_wait(refuse);
    }
    let mut line = String::new();
    tokio::io::BufReader::new(child.take_stdout().unwrap())
        .read_line(&mut line)
        .await
        .unwrap();
    let descendant = line.trim().parse().unwrap();
    assert!(
        running(descendant),
        "the descendant {descendant} must outlive the target"
    );
    (child, descendant)
}

fn spawn_session(ledger: &SpawnLedger, refusing: bool) -> (OwnedSession, u32) {
    let admit = SpawnLedger::admit_optional(Some(ledger)).unwrap();
    let mut session =
        OwnedSession::spawn_in(&admit, ChildKind::Other, None, &mut leaves_a_descendant()).unwrap();
    if refusing {
        session.set_group_wait(refuse);
    }
    let mut line = String::new();
    BufReader::new(session.take_stdout().unwrap())
        .read_line(&mut line)
        .unwrap();
    let descendant = line.trim().parse().unwrap();
    assert!(
        running(descendant),
        "the descendant {descendant} must outlive the target"
    );
    (session, descendant)
}

// Given: an owned child whose target exited and left a descendant in its group
// When: its owner waits for it
// Then: the descendant is gone and the entry leaves as reaped; with a group wait that refuses,
//       the entry leaves as unconfirmed
#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_a_child_confirms_its_group_before_the_entry_leaves() {
    for (refusing, expected) in [(false, REAPED), (true, UNCONFIRMED)] {
        let ledger = SpawnLedger::new();
        let (mut child, descendant) = spawn_child(&ledger, refusing).await;

        child.wait().await.unwrap();

        assert_eq!(ledger.child_stats(), expected, "refusing: {refusing}");
        if !refusing {
            assert!(not_running(descendant), "{descendant} still runs");
        }
    }
}

// Given: an owned child whose target exited and left a descendant in its group
// When: its owner kills and reaps it synchronously
// Then: as for a wait, the entry leaves as reaped only with the group confirmed empty
#[tokio::test(flavor = "multi_thread")]
async fn a_blocking_kill_and_reap_confirms_the_group_before_the_entry_leaves() {
    for (refusing, expected) in [(false, REAPED), (true, UNCONFIRMED)] {
        let ledger = SpawnLedger::new();
        let (mut child, descendant) = spawn_child(&ledger, refusing).await;

        tokio::task::block_in_place(|| child.kill_and_reap_blocking()).unwrap();

        assert_eq!(ledger.child_stats(), expected, "refusing: {refusing}");
        if !refusing {
            assert!(not_running(descendant), "{descendant} still runs");
        }
    }
}

// Given: an owned child whose target exited and left a descendant in its group
// When: its owner drops it, so the ledger's reaper thread retires it
// Then: the entry leaves as reaped only with the group confirmed empty
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_child_is_retired_by_the_reaper_only_with_its_group_confirmed() {
    for (refusing, expected) in [(false, REAPED), (true, UNCONFIRMED)] {
        let ledger = SpawnLedger::new();
        let mut activity = ledger.watch_children();
        let (child, descendant) = spawn_child(&ledger, refusing).await;

        drop(child);
        activity.wait_for(|now| now.live == 0).await.unwrap();

        assert_eq!(ledger.child_stats(), expected, "refusing: {refusing}");
        if !refusing {
            assert!(not_running(descendant), "{descendant} still runs");
        }
    }
}

// Given: an owned stdio session whose target exited and left a descendant in its group
// When: its owner waits for its status (the launcher's reap)
// Then: the entry leaves as reaped only with the group confirmed empty
#[test]
fn a_session_wait_confirms_the_group_before_the_launcher_is_reaped() {
    for (refusing, expected) in [(false, REAPED), (true, UNCONFIRMED)] {
        let ledger = SpawnLedger::new();
        let (mut session, descendant) = spawn_session(&ledger, refusing);

        session.wait().unwrap();

        assert_eq!(ledger.child_stats(), expected, "refusing: {refusing}");
        if !refusing {
            assert!(not_running(descendant), "{descendant} still runs");
        }
    }
}

// Given: an owned stdio session whose target exited and left a descendant in its group
// When: its owner drops it
// Then: the drop confirms the group before it reaps the launcher, or leaves the entry
//       unconfirmed
#[test]
fn a_dropped_session_confirms_the_group_before_the_launcher_is_reaped() {
    for (refusing, expected) in [(false, REAPED), (true, UNCONFIRMED)] {
        let ledger = SpawnLedger::new();
        let (session, descendant) = spawn_session(&ledger, refusing);

        drop(session);

        assert_eq!(ledger.child_stats(), expected, "refusing: {refusing}");
        if !refusing {
            assert!(not_running(descendant), "{descendant} still runs");
        }
    }
}

static PAUSE_ENTERED: std::sync::Barrier = std::sync::Barrier::new(2);
static PAUSE_RESUME: std::sync::Barrier = std::sync::Barrier::new(2);
static PAUSE_DONE: std::sync::Barrier = std::sync::Barrier::new(2);
static PAUSE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The first confirmation stops at the test's barriers and then refuses; later ones observe the
/// kernel.
fn pausing(pgid: u32, keep: &[u32], deadline: std::time::Instant) -> Result<(), WaitError> {
    if PAUSE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
        PAUSE_ENTERED.wait();
        PAUSE_RESUME.wait();
        PAUSE_DONE.wait();
        return Err(WaitError::StillRunning(1));
    }
    crate::group::wait_until_only(pgid, keep, deadline)
}

fn signals_sent() -> Vec<(u32, std::thread::ThreadId)> {
    crate::process::GROUP_SIGNALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

// Given: a child whose first wait is cancelled while its group confirmation is paused, as a
//        select loop drops the wait when a pipe read wins
// When: a second wait confirms the group, reaps the launcher and retires the child, and only
//       then the paused confirmation resumes and ends
// Then: every signal to the group came from the thread that polled the two waits, never from a
//       blocking task the cancelled wait left behind (which could signal after the retirement),
//       and the entry leaves as reaped
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_confirmation_signals_nothing_after_the_retirement() {
    // The test's future, and with it both waits, is polled on this thread.
    let owner = std::thread::current().id();
    let ledger = SpawnLedger::new();
    let (mut child, descendant) = spawn_child(&ledger, false).await;
    child.set_group_wait(pausing);
    let pgid = child.id().unwrap();

    let paused = tokio::task::spawn_blocking(|| {
        PAUSE_ENTERED.wait();
    });
    tokio::select! {
        biased;
        _ = paused => {}
        _ = child.wait() => panic!("the wait ended before its confirmation paused"),
    }
    child.wait().await.unwrap();
    tokio::task::spawn_blocking(|| {
        PAUSE_RESUME.wait();
        PAUSE_DONE.wait();
    })
    .await
    .unwrap();

    let elsewhere: Vec<_> = signals_sent()
        .into_iter()
        .filter(|(group, sender)| *group == pgid && *sender != owner)
        .collect();
    assert!(
        elsewhere.is_empty(),
        "group {pgid} was signalled from another thread than the waits': {elsewhere:?}"
    );
    assert_eq!(ledger.child_stats(), REAPED);
    assert!(not_running(descendant), "{descendant} still runs");
}

// Given: a launch registered in a ledger whose program does not exist, so the launcher reports
//        the exec error, and a group wait that refuses
// When: the failed launch is cleaned up
// Then: the launcher is reaped, but without the group confirmed the entry leaves as unconfirmed
#[test]
fn a_failed_launch_without_a_confirmed_group_stays_unconfirmed() {
    let ledger = SpawnLedger::new();
    crate::process::NEW_GROUP_WAIT.with(|wait| wait.set(Some(refuse)));
    let error = OwnedSession::spawn_owned(
        Some(&ledger),
        ChildKind::Other,
        None,
        &mut OwnedCommand::new("/nonexistent/program"),
    )
    .unwrap_err();
    crate::process::NEW_GROUP_WAIT.with(|wait| wait.set(None));

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    assert_eq!(ledger.child_stats(), UNCONFIRMED);
}
