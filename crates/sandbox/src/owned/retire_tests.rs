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
