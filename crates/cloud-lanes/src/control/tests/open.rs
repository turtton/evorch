//! An open keeps what its create did: through a refused or unrecorded wake, a close, a stop
//! and a later restore (S20, S32 and S33).

use std::pin::pin;

use cloud::{Capability, CloudError, Op};
use storage::cloud_ledger::{ProviderTag, StartKindTag};

use super::support::*;
use crate::cap::{StartKind, StartState};
use crate::control::actor::{CloudControl, ControlRefusal, Gate, HaltCause, WakeStep};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{Condition, NoOpCause, OpResult};

/// A bound lane whose first open picks `env-1` and creates it asleep.
fn unopened() -> Fixture {
    let fixture = unopened_awake();
    fixture.provider.create_asleep();
    fixture
}

fn unopened_awake() -> Fixture {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.names.push(name(1));
    fixture
}

/// The create took effect and no wake was sent.
async fn assert_create_kept(fixture: &Fixture, control: &CloudControl) {
    assert_eq!(fixture.outcomes(1, "create"), ["effect"]);
    assert_eq!(fixture.provider.count(Op::Create), 1);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert!(idle(&control.snapshot().await.unwrap()));
}

/// Requests are refused as closed, and the destroy of the environment is recorded.
async fn assert_closed(control: &CloudControl) {
    let closed = ControlRefusal::Closed;
    assert_eq!(control.wake(thread(1)).await, Err(closed));
    assert_eq!(control.sleep(thread(1)).await, Err(closed));
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), DESTROYED);
}

const DESTROYED: Ownership = Ownership::Ended(EndedBy::DestroyRecorded);

/// The one destroy of the closed lane was answered.
async fn assert_destroyed(fixture: &Fixture, control: &CloudControl) {
    control.destroys_settled(1).await;
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
}

async fn stopped(control: &CloudControl) {
    control.stop().await;
    assert!(control.ended_cleanly());
}

/// The actor of the next restart, after its first list.
async fn restarted(fixture: &Fixture) -> CloudControl {
    let control = fixture.open().await;
    control.reconcile().await.unwrap();
    control
}

// S20 (i)
// Given: a lane without an environment
// When: it is opened and the create leaves the environment asleep
// Then: it is woken under the same slot and both results are answered
#[tokio::test(flavor = "multi_thread")]
async fn an_open_creates_and_then_wakes() {
    let fixture = unopened();
    let control = fixture.open().await;

    assert_eq!(
        control.open(thread(1)).await,
        opened(Some(ASLEEP), WakeStep::Sent(AWAKE))
    );

    assert_eq!(fixture.outcomes(1, "create"), ["effect"]);
    assert_eq!(fixture.outcomes(1, "wake"), ["effect"]);
    assert_eq!(fixture.provider.count(Op::Create), 1);
    assert_eq!(fixture.provider.count(Op::Wake), 1);
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), Ownership::Owned);
    assert!(counted(&snapshot, 1));
    assert!(snapshot.cap.obligations.is_empty());
    assert!(idle(&snapshot));
}

// S20 (ii) and (iii)
// Given: a lane without an environment
// When: the wake after its create is refused unsent, or its answer is lost
// Then: the create is answered as effective next to what the wake did
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_wake_keeps_the_create() {
    let cases = [
        (
            When::Before,
            CloudError::Unsupported {
                capability: Capability::Fork,
            },
            OpResult::NoOp(NoOpCause::Unsent),
        ),
        (
            When::After,
            CloudError::OutcomeUnknown { op: Op::Wake },
            OpResult::Unknown,
        ),
    ];
    for (when, error, expected) in cases {
        let fixture = unopened();
        let control = fixture.open().await;
        fixture.provider.inject(Op::Wake, when, error);

        assert_eq!(
            control.open(thread(1)).await,
            opened(Some(ASLEEP), WakeStep::Sent(expected))
        );
        assert_eq!(fixture.outcomes(1, "create"), ["effect"]);
        let snapshot = control.snapshot().await.unwrap();
        assert_eq!(state(&snapshot, 1), Ownership::Owned);
        assert!(idle(&snapshot));
    }
}

// S20 (iv)
// Given: a create whose answer is not delivered yet
// When: the lane is closed before it arrives
// Then: the create is kept and no wake is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_close_after_the_create_stops_the_wake() {
    let fixture = unopened();
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Create, At::AfterInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();

    fixture.close_lane(1);
    held.release.send(()).unwrap();

    assert_eq!(
        open.await.unwrap(),
        opened(Some(ASLEEP), WakeStep::NotSent(ControlRefusal::Closed))
    );
    assert_create_kept(&fixture, &control).await;
    assert_closed(&control).await;
    assert_destroyed(&fixture, &control).await;
}

// S20 (v)
// Given: a ledger that cannot record a wake
// When: a lane is opened
// Then: the create is kept and the wake is not sent
#[tokio::test(flavor = "multi_thread")]
async fn an_unrecorded_wake_is_not_sent() {
    let fixture = unopened();
    let control = fixture.open().await;
    let _failing = fixture.fail_inserts_where("cloud_start_ops", "NEW.kind='wake'");

    assert_eq!(
        control.open(thread(1)).await,
        opened(Some(ASLEEP), WakeStep::NotSent(ControlRefusal::Storage))
    );

    assert_create_kept(&fixture, &control).await;
    assert_eq!(
        state(&control.snapshot().await.unwrap(), 1),
        Ownership::Owned
    );
}

// S20 (vi), M3
// Given: a ledger that cannot record what a create did
// When: a lane is opened, woken while the record is held back and reconciled once it works
// Then: nothing follows the create until it is recorded, which makes the lane the owner
#[tokio::test(flavor = "multi_thread")]
async fn a_held_create_outcome_keeps_the_lane_busy() {
    let fixture = unopened();
    let control = fixture.open().await;
    let failing = fixture.fail_inserts("cloud_start_outcomes");

    assert_eq!(
        control.open(thread(1)).await,
        opened(
            Some(ASLEEP),
            WakeStep::NotSent(ControlRefusal::PendingWrite)
        )
    );
    let held = control.snapshot().await.unwrap();
    assert_eq!(state(&held, 1), Ownership::Unestablished);
    assert_eq!(
        fixture.start_state(&held, 1, StartKind::Create),
        Some(StartState::InFlight)
    );
    assert!(idle(&held));
    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::Busy));
    assert_eq!(control.open(thread(1)).await, Err(ControlRefusal::Busy));

    drop(failing);
    control.reconcile().await.unwrap();

    let recorded = control.snapshot().await.unwrap();
    assert_eq!(state(&recorded, 1), Ownership::Owned);
    assert!(recorded.cap.obligations.is_empty());
    assert!(recorded.conditions.is_empty());
    assert_create_kept(&fixture, &control).await;
}

// §4.6
// Given: an open whose create is in flight, and an outcome of it that cannot be read
// When: the create is answered
// Then: the refused write is not retried, the start stays counted, the lane is quarantined
// and no wake is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_create_outcome_quarantines_the_lane() {
    let fixture = unopened();
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Create, At::AfterInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();
    let op = fixture.start_op(1, "create");
    fixture.plant(
        "cloud_start_outcomes",
        &format!("INSERT INTO cloud_start_outcomes VALUES ({op},'effect','bad')"),
    );
    held.release.send(()).unwrap();

    let quarantined = ControlRefusal::Quarantined;
    assert_eq!(
        open.await.unwrap(),
        opened(Some(ASLEEP), WakeStep::NotSent(quarantined))
    );
    control.reconcile().await.unwrap();
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), Ownership::Quarantined);
    assert_eq!(starts_in(&snapshot, &StartState::InFlight), 1);
    assert!(idle(&snapshot));
    let refused = snapshot
        .conditions
        .iter()
        .filter(|condition| matches!(condition, Condition::WriteRefused { .. }))
        .count();
    assert_eq!(refused, 1);
    assert_eq!(control.wake(thread(1)).await, Err(quarantined));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
}

// S20 (vii)
// Given: a lane that owns a sleeping environment and one whose create may have taken effect
// When: they are opened
// Then: the first is only woken and nothing is sent for the second
#[tokio::test(flavor = "multi_thread")]
async fn an_open_of_an_owned_lane_only_wakes() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.bind(2, ProviderTag::Local);
    fixture.incarnate(2);
    fixture.start(2, StartKindTag::Create, None);
    let control = fixture.open().await;

    assert_eq!(
        control.open(thread(1)).await,
        opened(None, WakeStep::Sent(AWAKE))
    );
    assert_eq!(
        control.open(thread(2)).await,
        Err(ControlRefusal::OwnershipUnproven)
    );
    assert_eq!(fixture.provider.count(Op::Create), 0);
    assert_eq!(fixture.provider.count(Op::Wake), 1);
    assert_eq!(fixture.names.taken(), 0);
}

// S20 (viii), CA-1
// Given: a create in flight whose environment is awake
// When: the lane is closed and reconciled before the create is answered
// Then: the create is recorded and counted, the lane stays closed and the environment is
// destroyed, which frees its slot
#[tokio::test(flavor = "multi_thread")]
async fn a_late_create_does_not_reopen_a_closed_lane() {
    let fixture = unopened_awake();
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Create, At::AfterInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();

    fixture.close_lane(1);
    control.reconcile().await.unwrap();
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    let destroy = fixture.provider.hold(Op::Destroy, At::BeforeInner);
    held.release.send(()).unwrap();

    assert_eq!(
        open.await.unwrap(),
        opened(Some(AWAKE), WakeStep::NotSent(ControlRefusal::Closed))
    );
    destroy.entered.await.unwrap();
    assert!(counted(&control.snapshot().await.unwrap(), 1));
    assert_create_kept(&fixture, &control).await;
    assert_closed(&control).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);

    destroy.release.send(()).unwrap();
    assert_destroyed(&fixture, &control).await;
    let snapshot = control.snapshot().await.unwrap();
    assert!(!counted(&snapshot, 1));
    assert_eq!(state(&snapshot, 1), DESTROYED);
}

// S20 (ix), CA-1
// Given: a create whose outcome is held back
// When: the lane is closed before the outcome can be recorded
// Then: the outcome is recorded and resolves the start, and the lane stays closed
#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_outcome_does_not_reopen_a_closed_lane() {
    let fixture = unopened();
    let control = fixture.open().await;
    let failing = fixture.fail_inserts("cloud_start_outcomes");
    assert_eq!(
        control.open(thread(1)).await,
        opened(
            Some(ASLEEP),
            WakeStep::NotSent(ControlRefusal::PendingWrite)
        )
    );

    fixture.close_lane(1);
    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::Closed));
    drop(failing);
    control.reconcile().await.unwrap();

    let snapshot = control.snapshot().await.unwrap();
    assert!(snapshot.cap.obligations.is_empty());
    assert!(snapshot.conditions.is_empty());
    assert_create_kept(&fixture, &control).await;
    assert_closed(&control).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_destroyed(&fixture, &control).await;
}

// S20 (x), CA-2
// Given: an open that waits for a slot
// When: the actor is stopped
// Then: it is answered as stopped and nothing was recorded or sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_queued_sends_nothing() {
    let fixture = unopened();
    let control = fixture.open().await;
    fixture.limits.set_user(0);
    let mut open = pin!(control.open(thread(1)));
    sent(open.as_mut()).await;
    assert_eq!(control.snapshot().await.unwrap().cap.tickets.len(), 1);

    stopped(&control).await;

    assert_eq!(open.await, Err(ControlRefusal::Stopped));
    assert_eq!(fixture.provider.count(Op::Create), 0);
    assert_eq!(fixture.rows("cloud_incarnations"), 0);
    assert_eq!(fixture.rows("cloud_start_ops"), 0);
}

// S20 (xi) and S32 (ii), M4, CA-2
// Given: an open whose create is held before it reaches the provider
// When: the actor is stopped and started again
// Then: the create is answered as unknown, is not recorded as anything and is never re-sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_create_is_unknown_and_not_resent() {
    let fixture = unopened();
    let control = fixture.open().await;
    let mut held = fixture.provider.hold(Op::Create, At::BeforeInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();

    stopped(&control).await;
    assert_eq!(held.dropped.try_recv(), Ok(()));

    assert_eq!(
        open.await.unwrap(),
        opened(Some(OpResult::Unknown), WakeStep::Skipped)
    );
    assert_eq!(fixture.outcomes(1, "create"), Vec::<String>::new());
    let next = restarted(&fixture).await;
    let snapshot = next.snapshot().await.unwrap();
    assert_eq!(snapshot.gate, Gate::Open);
    assert_eq!(state(&snapshot, 1), Ownership::Unproven);
    assert_eq!(
        fixture.start_state(&snapshot, 1, StartKind::Create),
        Some(StartState::Unknown)
    );
    assert!(idle(&snapshot));
    assert_eq!(fixture.provider.count(Op::Create), 1);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
}

// S20 (xii), CA-2
// Given: an open whose create is recorded and whose wake is not sent yet
// When: the actor is stopped there
// Then: the create is kept and no wake is recorded or sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_before_the_wake_keeps_the_create() {
    let fixture = unopened();
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Create, At::AfterInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();
    // The next decision is the one about the recorded outcome of the create.
    let (blocked, release) = fixture.limits.block();
    held.release.send(()).unwrap();
    blocked.await.unwrap();

    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    release.send(()).unwrap();
    stopping.await;

    assert_eq!(
        open.await.unwrap(),
        opened(Some(ASLEEP), WakeStep::NotSent(ControlRefusal::Stopped))
    );
    assert!(control.ended_cleanly());
    assert_eq!(fixture.outcomes(1, "create"), ["effect"]);
    assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
}

// S20 (xiii) and S32 (iii), M4, CA-2
// Given: an open whose wake is held before it reaches the provider
// When: the actor is stopped and started again
// Then: the create is kept, the wake is unknown, not recorded as anything and never re-sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_wake_of_an_open_is_unknown_and_not_resent() {
    let fixture = unopened();
    let control = fixture.open().await;
    let mut held = fixture.provider.hold(Op::Wake, At::BeforeInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();

    stopped(&control).await;
    assert_eq!(held.dropped.try_recv(), Ok(()));

    assert_eq!(
        open.await.unwrap(),
        opened(Some(ASLEEP), WakeStep::Sent(OpResult::Unknown))
    );
    assert_eq!(fixture.outcomes(1, "wake"), Vec::<String>::new());
    let next = restarted(&fixture).await;
    let snapshot = next.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), Ownership::Owned);
    assert_eq!(
        fixture.start_state(&snapshot, 1, StartKind::Wake),
        Some(StartState::Unknown)
    );
    assert!(idle(&snapshot));
    assert_eq!(fixture.provider.count(Op::Create), 1);
    assert_eq!(fixture.provider.count(Op::Wake), 1);
}

// S32 (i), M4
// Given: a wake held before it reaches the provider
// When: the actor is stopped and started again
// Then: it is answered as unknown, stays unknown in the ledger and is never re-sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_wake_is_not_resent() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Wake, At::BeforeInner);
    let wake = waking(&control, 1);
    held.entered.await.unwrap();

    stopped(&control).await;

    assert_eq!(wake.await.unwrap(), Ok(OpResult::Unknown));
    assert_eq!(fixture.outcomes(1, "wake"), Vec::<String>::new());
    let next = restarted(&fixture).await;
    let snapshot = next.snapshot().await.unwrap();
    assert_eq!(
        fixture.start_state(&snapshot, 1, StartKind::Wake),
        Some(StartState::Unknown)
    );
    assert!(idle(&snapshot));
    assert_eq!(fixture.provider.count(Op::Wake), 1);
}

// S33, M4, CA-2
// Given: an open whose create is in flight, another lane waiting for a slot, a sleep in
// flight and a later restore of the same database
// When: the create is answered and its wake is to be recorded
// Then: the create is recorded and kept, the actor halts and nothing more is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_restore_halts_at_the_start_write() {
    let fixture = unopened();
    fixture.own(2).await;
    fixture.own_asleep(3).await;
    let control = fixture.open().await;
    fixture.limits.set_user(2);
    let mut sleep_held = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(2)).await }
    });
    (&mut sleep_held.entered).await.unwrap();
    let held = fixture.provider.hold(Op::Create, At::AfterInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();
    let mut queued = pin!(control.wake(thread(3)));
    sent(queued.as_mut()).await;
    assert_eq!(control.snapshot().await.unwrap().cap.tickets.len(), 1);

    fixture.store.begin_cloud_restore(9).unwrap().unwrap();
    held.release.send(()).unwrap();

    let halted = ControlRefusal::Halted(HaltCause::StaleEpoch);
    assert_eq!(
        open.await.unwrap(),
        opened(Some(ASLEEP), WakeStep::NotSent(halted))
    );
    assert_eq!(queued.await, Err(halted));
    assert_eq!(sleeping.await.unwrap(), Ok(OpResult::Unknown));
    assert_eq!(sleep_held.dropped.try_recv(), Ok(()));
    assert_eq!(fixture.outcomes(1, "create"), ["effect"]);
    assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(snapshot.gate, Gate::Halted(HaltCause::StaleEpoch));
    assert!(idle(&snapshot));
    assert!(
        !snapshot
            .conditions
            .iter()
            .any(|condition| matches!(condition, Condition::PendingWrite { .. }))
    );
    assert_eq!(control.open(thread(1)).await, Err(halted));
    assert_eq!(control.wake(thread(3)).await, Err(halted));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.provider.count(Op::Create), 1);
}
