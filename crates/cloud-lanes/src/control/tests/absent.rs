//! A wake that finds no environment is recorded as one: no effect, and an ended ownership
//! (S28).

use cloud::{CloudError, CloudProvider as _, Op};
use storage::cloud_ledger::{EndCause, StartKindTag, StartRecord};

use super::support::*;
use crate::cap::StartState;
use crate::control::actor::{CloudControl, ControlRefusal, ControlSnapshot, Gate, HaltCause};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{Condition, NoOpCause, OpResult};

const ABSENT: OpResult = OpResult::NoOp(NoOpCause::Absent);
const ENDED: Ownership = Ownership::Ended(EndedBy::EndRecorded(EndCause::NotFound));

/// A lane that owns an awake environment and has an older wake of unknown outcome, and an
/// actor whose next wake finds nothing.
async fn lane() -> (Fixture, StartRecord, CloudControl) {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let older = fixture.start(1, StartKindTag::Wake, None);
    let control = fixture.open().await;
    fixture.provider.inject(
        Op::Wake,
        When::Before,
        CloudError::NotFound { op: Op::Wake },
    );
    (fixture, older, control)
}

/// The recorded outcomes of the wakes and the recorded ends.
fn records(fixture: &Fixture) -> (u64, u64) {
    (
        fixture.rows("cloud_start_outcomes JOIN cloud_start_ops USING (op_id) WHERE kind='wake'"),
        fixture.rows("cloud_env_ends WHERE cause='not_found'"),
    )
}

fn pending(snapshot: &ControlSnapshot) -> bool {
    snapshot
        .conditions
        .iter()
        .any(|condition| matches!(condition, Condition::PendingWrite { .. }))
}

/// Both records are in: only the older wake is left counted and the lane is done.
fn assert_recorded(
    fixture: &Fixture,
    older: &StartRecord,
    snapshot: &ControlSnapshot,
    name: String,
) {
    assert_eq!(records(fixture), (1, 1));
    assert_eq!(snapshot.cap.obligations.len(), 1);
    assert_eq!(obligation(snapshot, older), StartState::Unknown);
    assert!(!counted(snapshot, 1));
    assert_eq!(state(snapshot, 1), ENDED);
    assert!(!pending(snapshot));
    assert!(idle(snapshot));
    assert_eq!(fixture.retired.calls(), [(name, 1)]);
}

// S28 (a) and (d), R3
// Given: a wake that finds no environment
// When: it is answered, and an environment of the same name is made outside after a restart
// Then: both records are written at once, and the lane stays ended while the new one is counted
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_absence_is_one_record() {
    let (fixture, older, control) = lane().await;

    assert_eq!(control.wake(thread(1)).await, Ok(ABSENT));

    let snapshot = control.snapshot().await.unwrap();
    assert_recorded(&fixture, &older, &snapshot, name(1));
    control.stop().await;
    fixture.local.destroy(&id(1)).await.unwrap();
    fixture.create_environment(1).await;
    let next = fixture.open().await;
    next.reconcile().await.unwrap();
    let restarted = next.snapshot().await.unwrap();
    assert!(counted(&restarted, 1));
    assert_eq!(state(&restarted, 1), ENDED);
    assert_eq!(next.wake(thread(1)).await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Wake), 1);
}

// R3, §4.6
// Given: a wake in flight that finds no environment, and a later restore of the same database
// When: the absence is to be recorded
// Then: the answer is delivered, neither record is written and the actor halts
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_restore_halts_at_the_wake_absence() {
    let (fixture, _older, control) = lane().await;
    let held = fixture.provider.hold(Op::Wake, At::AfterInner);
    let wake = waking(&control, 1);
    held.entered.await.unwrap();
    fixture.store.begin_cloud_restore(9).unwrap().unwrap();
    held.release.send(()).unwrap();

    assert_eq!(wake.await.unwrap(), Ok(ABSENT));
    assert_eq!(records(&fixture), (0, 0));
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(snapshot.gate, Gate::Halted(HaltCause::StaleEpoch));
    assert!(idle(&snapshot));
    assert_eq!(state(&snapshot, 1), Ownership::Owned);
}

// S28 (b) and (e), R3, M3
// Given: a wake that finds no environment while the ledger cannot record the end
// When: the environment is listed gone and then back, and the ledger works again
// Then: until then neither record exists and nothing changes what is counted; the records
// then appear together before a newer list counts the environment again
#[tokio::test(flavor = "multi_thread")]
async fn a_held_wake_absence_waits_as_one() {
    let (fixture, older, control) = lane().await;
    let failing = fixture.fail_inserts("cloud_env_ends");

    assert_eq!(control.wake(thread(1)).await, Ok(ABSENT));
    assert_eq!(records(&fixture), (0, 0));

    fixture.local.destroy(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();
    fixture.create_environment(1).await;
    fixture.local.sleep(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();
    let held_back = control.snapshot().await.unwrap();
    assert_eq!(records(&fixture), (0, 0));
    assert!(pending(&held_back));
    assert!(counted(&held_back, 1));
    assert_eq!(state(&held_back, 1), Ownership::Owned);
    assert_eq!(starts_in(&held_back, &StartState::InFlight), 1);
    assert!(idle(&held_back));
    assert_eq!(fixture.retired.calls(), []);
    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::Busy));

    drop(failing);
    fixture.local.wake(&id(1)).await.unwrap();
    let held = fixture.provider.hold(Op::List, At::AfterInner);
    let reconciling = tokio::spawn({
        let control = control.clone();
        async move { control.reconcile().await }
    });
    held.entered.await.unwrap();
    let committed = control.snapshot().await.unwrap();
    assert_recorded(&fixture, &older, &committed, name(1));

    held.release.send(()).unwrap();
    assert_eq!(reconciling.await.unwrap(), Ok(()));
    let again = control.snapshot().await.unwrap();
    assert!(counted(&again, 1));
    assert_eq!(state(&again, 1), ENDED);
    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Wake), 1);
}

// S28 (c), R3, M3
// Given: a wake absence that is held back
// When: the actor is stopped and started again
// Then: no record says it had no effect: the wake is unknown and is not sent again
#[tokio::test(flavor = "multi_thread")]
async fn a_held_wake_absence_is_lost_as_a_whole() {
    let (fixture, _older, control) = lane().await;
    let failing = fixture.fail_inserts("cloud_env_ends");
    assert_eq!(control.wake(thread(1)).await, Ok(ABSENT));

    control.stop().await;
    drop(failing);
    let next = fixture.open().await;
    next.reconcile().await.unwrap();

    assert_eq!(records(&fixture), (0, 0));
    let snapshot = next.snapshot().await.unwrap();
    assert_eq!(starts_in(&snapshot, &StartState::Unknown), 2);
    assert_eq!(fixture.provider.count(Op::Wake), 1);
}
