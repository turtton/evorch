//! Who is granted a slot, and what happens to a request that waits for one (S23 to S27).

use std::pin::pin;

use cloud::{CloudError, CloudProvider as _, CreateSpec, EnvironmentName, Op};
use storage::cloud_ledger::EndCause;

use super::support::*;
use crate::cap::{ObligationId, StartKind, StartState};
use crate::control::actor::{CloudControl, ControlRefusal};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{Condition, NoOpCause, OpResult};
use crate::ledger::{HumanSurface, HumanWaiver};

const ENDED_ABSENT: Ownership = Ownership::Ended(EndedBy::EndRecorded(EndCause::Absent));
const NO_EFFECT: OpResult = OpResult::NoOp(NoOpCause::NoEffect);

fn rate_limited() -> CloudError {
    CloudError::RateLimited {
        op: Op::Wake,
        retry_after: None,
    }
}

async fn tickets(control: &CloudControl) -> usize {
    control.snapshot().await.unwrap().cap.tickets.len()
}

async fn create_outside(fixture: &Fixture, name: &str) {
    let spec = CreateSpec {
        name: EnvironmentName::new(name).unwrap(),
    };
    fixture.local.create(&spec).await.unwrap();
}

// S23, R8
// Given: a ceiling of one, held by a wake of unknown outcome of an environment that is gone
// When: another lane asks to be woken and the unknown start is then waived
// Then: the start stays counted until the waiver, which lets the waiting wake be sent
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_start_stays_until_waived() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own_asleep(2).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    fixture.provider.inject(
        Op::Wake,
        When::After,
        CloudError::OutcomeUnknown { op: Op::Wake },
    );
    assert_eq!(control.wake(thread(1)).await, Ok(OpResult::Unknown));
    fixture.local.destroy(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();
    let mut queued = pin!(control.wake(thread(2)));
    sent(queued.as_mut()).await;
    let waiting = control.snapshot().await.unwrap();
    assert_eq!(waiting.cap.tickets.len(), 1);
    assert_eq!(
        fixture.start_state(&waiting, 1, StartKind::Wake),
        Some(StartState::Unknown)
    );

    let unknown = waiting.cap.obligations.keys().next().unwrap().clone();
    assert!(matches!(unknown, ObligationId::Start(_)));
    let human = HumanWaiver::new(HumanSurface::Cli, "client".into()).unwrap();
    control.waive(human, unknown).await.unwrap();

    assert_eq!(queued.await, Ok(AWAKE));
    assert_eq!(fixture.provider.count(Op::Wake), 2);
}

// S24 (i), R2
// Given: a closed lane
// When: it is opened
// Then: no start is sent and its environment is destroyed
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_lane_never_starts() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.close_lane(1);

    assert_eq!(control.open(thread(1)).await, Err(ControlRefusal::Closed));

    assert_eq!(fixture.provider.count(Op::Create), 0);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert!(idle(&control.snapshot().await.unwrap()));
    control.destroys_settled(1).await;
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// S24 (ii), R2
// Given: a lane that waits for a slot
// When: it is closed and a slot then frees up, or a reconcile reads the close
// Then: it is answered as closed, holds nothing and its environment is destroyed, also when
// the close was found while a grant was delivered and no further message arrives
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_closed_while_waiting_is_withdrawn() {
    for reconciled in [false, true] {
        let fixture = Fixture::new();
        fixture.own(1).await;
        fixture.own_asleep(2).await;
        let control = fixture.open().await;
        fixture.limits.set_user(1);
        let mut queued = pin!(control.wake(thread(2)));
        sent(queued.as_mut()).await;
        assert_eq!(tickets(&control).await, 1);

        fixture.close_lane(2);
        if reconciled {
            control.reconcile().await.unwrap();
        } else {
            assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
        }

        assert_eq!(queued.await, Err(ControlRefusal::Closed));
        control.destroys_settled(1).await;
        assert!(idle(&control.snapshot().await.unwrap()));
        assert_eq!(fixture.provider.count(Op::Destroy), 1);
        assert_eq!(fixture.provider.count(Op::Wake), 0);
        assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    }
}

// S25, R2
// Given: a ceiling of one, a waiting wake of a sleeping lane whose environment is then
// destroyed outside, while the lane that holds the slot is put to sleep outside
// When: one list shows both
// Then: the waiting lane ends without ever being granted
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_lost_while_queued_is_never_woken() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    let mut queued = pin!(control.wake(thread(1)));
    sent(queued.as_mut()).await;
    assert_eq!(tickets(&control).await, 1);
    let starts = fixture.rows("cloud_start_ops");

    fixture.local.destroy(&id(1)).await.unwrap();
    fixture.local.sleep(&id(2)).await.unwrap();
    control.reconcile().await.unwrap();

    assert_eq!(queued.await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.rows("cloud_start_ops"), starts);
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), ENDED_ABSENT);
    assert!(idle(&snapshot));
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
}

// PR-B review (b), §4.3
// Given: a ceiling of one and a waiting wake
// When: one list shows that the running environment is gone and that another one runs
// Then: the waiting wake is not granted on the end alone
#[tokio::test(flavor = "multi_thread")]
async fn a_list_frees_no_slot_before_it_is_read_whole() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own_asleep(2).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    let mut queued = pin!(control.wake(thread(2)));
    sent(queued.as_mut()).await;
    assert_eq!(tickets(&control).await, 1);

    fixture.local.destroy(&id(1)).await.unwrap();
    create_outside(&fixture, "stray").await;
    control.reconcile().await.unwrap();

    assert_eq!(tickets(&control).await, 1);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    fixture
        .local
        .destroy(&cloud::EnvironmentId::new("stray"))
        .await
        .unwrap();
    control.reconcile().await.unwrap();
    assert_eq!(queued.await, Ok(AWAKE));
}

// S26 (i), R2
// Given: a lane whose environment ended
// When: it is woken
// Then: nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_lane_is_not_woken() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.local.destroy(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();

    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::Ended));
    assert_eq!(control.open(thread(1)).await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.provider.count(Op::Create), 0);
}

// S26 (ii), R2
// Given: a wake that passed the admission and is being given its slot at once
// When: the lane is closed before the grant is used
// Then: the grant is checked again, released and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn an_immediate_grant_is_rechecked() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    let (held, release) = fixture.limits.block();
    let wake = waking(&control, 1);
    held.await.unwrap();

    fixture.close_lane(1);
    release.send(()).unwrap();

    assert_eq!(wake.await.unwrap(), Err(ControlRefusal::Closed));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    let snapshot = control.snapshot().await.unwrap();
    assert!(idle(&snapshot));
    assert_eq!(
        state(&snapshot, 1),
        Ownership::Ended(EndedBy::DestroyRecorded)
    );
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    control.destroys_settled(1).await;
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// S27 (i), M2
// Given: a waiting wake and a ceiling that was raised without a pass over the queue
// When: another lane asks to be woken
// Then: the decision about the first one is delivered too
#[tokio::test(flavor = "multi_thread")]
async fn a_grant_made_by_another_request_is_delivered() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own(2).await;
    fixture.own_asleep(3).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    let mut first = pin!(control.wake(thread(1)));
    sent(first.as_mut()).await;
    assert_eq!(tickets(&control).await, 1);

    fixture.limits.set_user(2);
    let mut second = pin!(control.wake(thread(3)));
    sent(second.as_mut()).await;

    assert_eq!(first.await, Ok(AWAKE));
    assert_eq!(tickets(&control).await, 1);
    assert_eq!(fixture.provider.count(Op::Wake), 1);
    control.stop().await;
    assert_eq!(second.await, Err(ControlRefusal::Stopped));
    assert!(control.ended_cleanly());
}

// S27 (ii), M2
// Given: a ceiling of one, a wake in flight and a waiting one
// When: the first wake turns out to have done nothing
// Then: its slot goes to the waiting wake, which is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_released_slot_goes_to_the_waiting_wake() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own_asleep(2).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    fixture
        .provider
        .inject(Op::Wake, When::Before, rate_limited());
    let held = fixture.provider.hold(Op::Wake, At::BeforeInner);
    let holder = waking(&control, 2);
    held.entered.await.unwrap();
    let mut queued = pin!(control.wake(thread(1)));
    sent(queued.as_mut()).await;
    assert_eq!(tickets(&control).await, 1);

    held.release.send(()).unwrap();

    assert_eq!(holder.await.unwrap(), Ok(NO_EFFECT));
    assert_eq!(queued.await, Ok(AWAKE));
    assert_eq!(fixture.provider.count(Op::Wake), 2);
    assert!(idle(&control.snapshot().await.unwrap()));
}

// S27 (iii), M2
// Given: a lane with a waiting wake, and one with a sleep in flight
// When: the first is put to sleep and the second is woken
// Then: both are busy and each operation is sent once
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_has_one_operation_at_a_time() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    let mut queued = pin!(control.wake(thread(1)));
    sent(queued.as_mut()).await;

    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Busy));
    let held = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(2)).await }
    });
    held.entered.await.unwrap();
    assert_eq!(control.wake(thread(2)).await, Err(ControlRefusal::Busy));
    assert_eq!(control.open(thread(2)).await, Err(ControlRefusal::Busy));
    held.release.send(()).unwrap();

    assert_eq!(sleeping.await.unwrap(), Ok(ASLEEP));
    assert_eq!(queued.await, Ok(AWAKE));
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
    assert_eq!(fixture.provider.count(Op::Wake), 1);
}

// R2, §4.4
// Given: a ceiling of one that stays reached, and a waiting wake
// When: the waiting lane's environment is gone
// Then: it is answered as ended at once, without a slot having freed up
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_lane_stops_waiting() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    let mut queued = pin!(control.wake(thread(1)));
    sent(queued.as_mut()).await;
    assert_eq!(tickets(&control).await, 1);

    fixture.local.destroy(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();

    assert_eq!(tickets(&control).await, 0);
    assert_eq!(queued.await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
}

// R6, M2
// Given: a wake in flight whose environment a list does not have
// When: the lane is listed, put to sleep, woken and opened again before the wake is answered
// Then: the list ends nothing and every request is busy
#[tokio::test(flavor = "multi_thread")]
async fn a_start_in_flight_keeps_its_environment_busy() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Wake, At::BeforeInner);
    let wake = waking(&control, 1);
    held.entered.await.unwrap();
    fixture.local.destroy(&id(1)).await.unwrap();

    control.reconcile().await.unwrap();
    let busy = ControlRefusal::Busy;
    assert_eq!(control.sleep(thread(1)).await, Err(busy));
    assert_eq!(control.wake(thread(1)).await, Err(busy));
    assert_eq!(control.open(thread(1)).await, Err(busy));
    assert_eq!(fixture.rows("cloud_env_ends"), 0);
    held.release.send(()).unwrap();

    assert_eq!(wake.await.unwrap(), Ok(OpResult::NoOp(NoOpCause::Absent)));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(fixture.provider.count(Op::Wake), 1);
}

// K-3b-6, §4.4
// Given: a lane with a waiting wake whose environment is gone while its end cannot be
// recorded, and a held back outcome of another lane that will free a slot
// When: both are recorded by one reconcile, the outcome first
// Then: the slot granted to the ended lane is taken back and nothing is sent for it
#[tokio::test(flavor = "multi_thread")]
async fn a_slot_granted_to_a_lane_that_ends_is_taken_back() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own_asleep(2).await;
    let control = fixture.open().await;
    fixture.limits.set_user(1);
    let failing_outcomes = fixture.fail_inserts("cloud_start_outcomes");
    fixture
        .provider
        .inject(Op::Wake, When::Before, rate_limited());
    assert_eq!(control.wake(thread(2)).await, Ok(NO_EFFECT));
    let mut queued = pin!(control.wake(thread(1)));
    sent(queued.as_mut()).await;
    assert_eq!(tickets(&control).await, 1);
    fixture.local.destroy(&id(1)).await.unwrap();
    let failing_ends = fixture.fail_inserts("cloud_env_ends");
    control.reconcile().await.unwrap();
    let held = control.snapshot().await.unwrap();
    assert_eq!(held.cap.tickets.len(), 1);
    let pending = held
        .conditions
        .iter()
        .filter(|condition| matches!(condition, Condition::PendingWrite { .. }))
        .count();
    assert_eq!(pending, 2);

    drop(failing_outcomes);
    drop(failing_ends);
    control.reconcile().await.unwrap();

    assert_eq!(queued.await, Err(ControlRefusal::Ended));
    assert_eq!(fixture.provider.count(Op::Wake), 1);
    assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 1);
    let snapshot = control.snapshot().await.unwrap();
    assert!(idle(&snapshot));
    assert_eq!(state(&snapshot, 1), ENDED_ABSENT);
}
