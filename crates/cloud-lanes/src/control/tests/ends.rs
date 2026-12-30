//! How ownership ends and what stays counted (S9 to S11 and S16).

use cloud::{CloudProvider as _, EnvState, Op};
use storage::cloud_ledger::{EndCause, StartKindTag, StartOutcomeTag};

use super::support::*;
use crate::cap::StartState;
use crate::control::actor::{ControlRefusal, ControlSnapshot};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{Condition, NoOpCause, OpResult};

const ASLEEP: OpResult = OpResult::Effect {
    state: EnvState::Asleep,
};
const ABSENT: OpResult = OpResult::NoOp(NoOpCause::Absent);
const ENDED_ABSENT: Ownership = Ownership::Ended(EndedBy::EndRecorded(EndCause::Absent));
const ENDED_NOT_FOUND: Ownership = Ownership::Ended(EndedBy::EndRecorded(EndCause::NotFound));

fn pending(snapshot: &ControlSnapshot) -> bool {
    snapshot
        .conditions
        .iter()
        .any(|condition| matches!(condition, Condition::PendingWrite { .. }))
}

// S9, R6
// Given: a list that read an environment awake and is not delivered yet
// When: the environment is put to sleep before it arrives
// Then: the old list does not count it again
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_list_changes_nothing_it_raced() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    assert!(counted(&control.snapshot().await.unwrap(), 1));
    let held = fixture.provider.hold(Op::List, At::AfterInner);
    let reconciling = tokio::spawn({
        let control = control.clone();
        async move { control.reconcile().await }
    });
    held.entered.await.unwrap();

    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    assert!(!counted(&control.snapshot().await.unwrap(), 1));
    held.release.send(()).unwrap();
    assert_eq!(reconciling.await.unwrap(), Ok(()));
    assert!(!counted(&control.snapshot().await.unwrap(), 1));
}

// S10, R6
// Given: an owned environment with a wake of unknown outcome
// When: it is listed asleep, put to sleep by the actor, and then no longer listed
// Then: sleeping only frees its slot, absence ends the ownership once, and the wake stays
// counted throughout
#[tokio::test(flavor = "multi_thread")]
async fn asleep_and_absent_release_the_slot_only() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let wake = fixture.start(1, StartKindTag::Wake, None);
    let control = fixture.open().await;

    fixture.local.sleep(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();
    let asleep = control.snapshot().await.unwrap();
    assert!(!counted(&asleep, 1));
    assert_eq!(state(&asleep, 1), Ownership::Owned);
    assert_eq!(obligation(&asleep, &wake), StartState::Unknown);

    fixture.local.wake(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();
    assert!(counted(&control.snapshot().await.unwrap(), 1));
    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    let slept = control.snapshot().await.unwrap();
    assert!(!counted(&slept, 1));
    assert_eq!(state(&slept, 1), Ownership::Owned);
    assert_eq!(obligation(&slept, &wake), StartState::Unknown);
    assert_eq!(fixture.retired.calls(), []);

    fixture.local.destroy(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();
    control.reconcile().await.unwrap();
    let gone = control.snapshot().await.unwrap();
    assert!(!counted(&gone, 1));
    assert_eq!(state(&gone, 1), ENDED_ABSENT);
    assert_eq!(obligation(&gone, &wake), StartState::Unknown);
    assert_eq!(fixture.rows("cloud_env_ends WHERE cause='absent'"), 1);
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
}

// S11, R2
// Given: an owned environment that was destroyed outside
// When: it is put to sleep
// Then: the ownership ends as not found, its slot is freed and its sessions are closed
#[tokio::test(flavor = "multi_thread")]
async fn a_sleep_that_finds_nothing_ends_ownership() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.local.destroy(&id(1)).await.unwrap();

    assert_eq!(control.sleep(thread(1)).await, Ok(ABSENT));
    let snapshot = control.snapshot().await.unwrap();
    assert!(!counted(&snapshot, 1));
    assert_eq!(state(&snapshot, 1), ENDED_NOT_FOUND);
    assert_eq!(fixture.rows("cloud_env_ends WHERE cause='not_found'"), 1);
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
}

// S16, R6
// Given: an owned environment with a wake of unknown outcome, gone while the ledger cannot
// record its end
// When: it appears again under the same name, and the end is recorded later
// Then: until then the absence frees no slot and no newer list applies to it; once recorded
// it stays ended and is counted again only as running
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_end_holds_back_newer_lists() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let wake = fixture.start(1, StartKindTag::Wake, None);
    let control = fixture.open().await;
    fixture.local.destroy(&id(1)).await.unwrap();
    let failing = fixture.fail_inserts("cloud_env_ends");

    control.reconcile().await.unwrap();
    let held_back = control.snapshot().await.unwrap();
    assert!(counted(&held_back, 1), "the not-running waits with the end");
    assert!(pending(&held_back));
    assert_eq!(state(&held_back, 1), Ownership::Owned);

    fixture.create_environment(1).await;
    fixture.local.sleep(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();
    let excluded = control.snapshot().await.unwrap();
    assert!(counted(&excluded, 1), "an asleep listing does not apply");
    assert!(pending(&excluded));
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Busy));
    assert_eq!(fixture.retired.calls(), []);
    assert_eq!(fixture.rows("cloud_env_ends"), 0);

    drop(failing);
    fixture.local.wake(&id(1)).await.unwrap();
    let held = fixture.provider.hold(Op::List, At::AfterInner);
    let reconciling = tokio::spawn({
        let control = control.clone();
        async move { control.reconcile().await }
    });
    held.entered.await.unwrap();
    let committed = control.snapshot().await.unwrap();
    assert!(!counted(&committed, 1));
    assert!(!pending(&committed));
    assert_eq!(state(&committed, 1), ENDED_ABSENT);
    assert_eq!(obligation(&committed, &wake), StartState::Unknown);
    assert_eq!(fixture.rows("cloud_env_ends"), 1);
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);

    held.release.send(()).unwrap();
    assert_eq!(reconciling.await.unwrap(), Ok(()));
    let again = control.snapshot().await.unwrap();
    assert!(counted(&again, 1));
    assert_eq!(state(&again, 1), ENDED_ABSENT);
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}

// Given: a sleep that finds nothing while the ledger cannot record the end
// When: the ledger works again
// Then: the environment stays counted and busy until the end is recorded
#[tokio::test(flavor = "multi_thread")]
async fn an_end_of_a_sleep_waits_with_its_slot() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.local.destroy(&id(1)).await.unwrap();
    let failing = fixture.fail_inserts("cloud_env_ends");

    assert_eq!(control.sleep(thread(1)).await, Ok(ABSENT));
    let held_back = control.snapshot().await.unwrap();
    assert!(counted(&held_back, 1));
    assert!(pending(&held_back));
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Busy));

    drop(failing);
    control.reconcile().await.unwrap();
    let recorded = control.snapshot().await.unwrap();
    assert!(!counted(&recorded, 1));
    assert!(!pending(&recorded));
    assert_eq!(state(&recorded, 1), ENDED_NOT_FOUND);
    assert_eq!(fixture.rows("cloud_env_ends"), 1);
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
}

// Given: an end record of the environment that cannot be read, written after the restore
// When: the environment is gone
// Then: the refused write is not retried, the environment is quarantined and its slot freed
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_end_write_quarantines_and_is_not_retried() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.plant(
        "cloud_env_ends",
        "INSERT INTO cloud_env_ends VALUES ('local','env-1','thread-1',1,'bad',1,1)",
    );
    fixture.local.destroy(&id(1)).await.unwrap();

    control.reconcile().await.unwrap();
    control.reconcile().await.unwrap();

    let snapshot = control.snapshot().await.unwrap();
    let refused = snapshot
        .conditions
        .iter()
        .filter(|condition| matches!(condition, Condition::WriteRefused { .. }))
        .count();
    assert_eq!(refused, 1);
    assert!(!pending(&snapshot));
    assert!(!counted(&snapshot, 1));
    assert_eq!(state(&snapshot, 1), Ownership::Quarantined);
    assert_eq!(
        control.sleep(thread(1)).await,
        Err(ControlRefusal::Quarantined)
    );
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}

// R2
// Given: two owned lanes, one closed before a reconcile and one before a sleep
// When: the closes are seen, and seen again after a restart
// Then: each lane is closed to requests, its sessions are closed once per actor, its
// environment is destroyed once and no end is recorded for it
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_lane_is_retired_once() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;

    fixture.close_lane(1);
    control.reconcile().await.unwrap();
    control.reconcile().await.unwrap();
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    fixture.close_lane(2);
    assert_eq!(control.sleep(thread(2)).await, Err(ControlRefusal::Closed));
    control.reconcile().await.unwrap();
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Closed));
    assert_eq!(fixture.retired.calls(), [(name(1), 1), (name(2), 1)]);
    control.destroys_settled(2).await;
    let snapshot = control.snapshot().await.unwrap();
    let destroyed = Ownership::Ended(EndedBy::DestroyRecorded);
    assert_eq!(state(&snapshot, 1), destroyed);
    assert_eq!(state(&snapshot, 2), destroyed);
    control.stop().await;

    let next = fixture.open().await;
    next.reconcile().await.unwrap();
    assert_eq!(
        fixture.retired.calls(),
        [(name(1), 1), (name(2), 1), (name(1), 1), (name(2), 1)]
    );
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(fixture.provider.count(Op::Destroy), 2);
    assert_eq!(fixture.rows("cloud_env_ends"), 0);
}

// Given: a lane whose create may have taken effect and one whose create did nothing
// When: they are asked to sleep
// Then: nothing is sent for either
#[tokio::test(flavor = "multi_thread")]
async fn only_an_owned_environment_is_put_to_sleep() {
    let fixture = Fixture::new();
    for (lane, outcome) in [(1, None), (2, Some(StartOutcomeTag::NoOp))] {
        fixture.bind(lane, storage::cloud_ledger::ProviderTag::Local);
        fixture.incarnate(lane);
        fixture.start(lane, StartKindTag::Create, outcome);
        fixture.create_environment(lane).await;
    }
    let control = fixture.open().await;

    assert_eq!(
        control.sleep(thread(1)).await,
        Err(ControlRefusal::OwnershipUnproven)
    );
    assert_eq!(
        control.sleep(thread(2)).await,
        Err(ControlRefusal::NotOpened)
    );
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}
