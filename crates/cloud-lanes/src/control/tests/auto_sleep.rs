//! Putting unused environments to sleep (T3 to T5, T10, T12 to T14, T17, T19 and T20).
//!
//! The clock moves only when a scenario moves it, and every wait is for an event of the actor
//! or of a double.

use std::pin::pin;
use std::time::Duration;

use cloud::{CloudError, EnvState, Op};
use storage::cloud_ledger::{ProviderTag, StartKindTag, StartOutcomeTag};

use super::support::*;
use crate::control::actor::{ControlRefusal, HaltCause};
use crate::control::gate::{GateRead, HeldState};
use crate::control::{Condition, NoOpCause, OpResult};

const NANO: Duration = Duration::from_nanos(1);
const DAY: i64 = 24 * 60 * 60 * 1_000_000_000;

fn running() -> GateRead {
    held_by("call-1", HeldState::Running)
}

// T3, T15(c)
// Given: an awake environment nothing uses
// When: 120 seconds pass
// Then: nothing happens before, then its gate is read and it is put to sleep once, without the
// clock moving further
#[tokio::test(flavor = "multi_thread")]
async fn an_unused_environment_is_put_to_sleep_once_after_120_seconds() {
    let (fixture, control) = owning(&[1]).await;
    let before = quiet(&control).await;
    fixture.clock.advance_to(secs(120) - NANO);
    let short = quiet(&control).await;
    assert_eq!((short.steps, short.probes), (before.steps + 1, 0));

    fixture.clock.advance_to(secs(120));
    let slept = control.events_when(|events| events.slept == 1).await;
    assert_eq!((slept.probes, slept.auto_sleeps), (1, 1));
    assert_eq!(fixture.gate.reads(1), 1);
    assert_eq!(fixture.environment_state(1).await, Some(EnvState::Asleep));

    fixture.clock.advance(secs(3600));
    quiet(&control).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
    assert_eq!(fixture.gate.reads(1), 1);
}

// T4
// Given: two leases on an environment
// When: they are dropped long after 120 seconds, one after the other
// Then: its gate is not read while one is held, and 120 seconds after the last drop it is
// put to sleep
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_keeps_an_environment_awake_until_120_seconds_after_its_drop() {
    let (fixture, control) = owning(&[1]).await;
    let first = lease(&control, 1).await.unwrap();
    let second = lease(&control, 1).await.unwrap();
    fixture.clock.advance_to(secs(400));
    drop(first);
    fixture.clock.advance_to(secs(500));
    assert_eq!(quiet(&control).await.probes, 0);
    drop(second);

    fixture.clock.advance_to(secs(620) - NANO);
    assert_eq!(quiet(&control).await.probes, 0);
    fixture.clock.advance_to(secs(620));
    assert_eq!(
        control.events_when(|events| events.slept == 1).await.probes,
        1
    );
}

// T5(a)
// Given: a read of a gate in flight
// When: a lease is taken and dropped, or taken and kept, before it answers free
// Then: the answer proves nothing and nothing is sent until the environment was unused again
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_during_a_read_voids_its_clear_answer() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    drop(lease(&control, 1).await.unwrap());
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);

    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(240));
    read.entered.await.unwrap();
    let held = lease(&control, 1).await.unwrap();
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 2).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    drop(held);

    fixture.clock.advance_to(secs(360));
    control.events_when(|events| events.slept == 1).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
}

// T5(b1)
// Given: the actor held at the binding of one lane
// When: the last lease of another is dropped meanwhile
// Then: the book has the time of the drop, and that environment is not looked at before 120
// seconds after it
#[tokio::test(flavor = "multi_thread")]
async fn a_drop_while_the_actor_reads_a_binding_counts_from_the_drop() {
    let (fixture, control) = owning(&[1, 2]).await;
    let held = lease(&control, 1).await.unwrap();
    let (entered, release) = fixture.sync.pause_sleep_binding();
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(2)).await }
    });
    entered.await.unwrap();
    fixture.clock.advance_to(secs(50));
    drop(held);
    let state = fixture.leases.state(&thread(1), 1).unwrap();
    assert_eq!((state.live, state.last_real_use), (0, Some(secs(50))));
    release.send(None).unwrap();
    assert_eq!(sleeping.await.unwrap(), Ok(ASLEEP));

    fixture.clock.advance_to(secs(170) - NANO);
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(1), 0);
    fixture.clock.advance_to(secs(170));
    control.events_when(|events| events.slept == 2).await;
    assert_eq!(fixture.gate.reads(1), 1);
}

// T5(b2)
// Given: a clear answer, and the actor held at the binding before it sends the sleep
// When: a user notes a hold meanwhile
// Then: nothing is sent and the hold is shown
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_noted_before_the_send_stops_it() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    let (entered, release) = fixture.sync.pause_sleep_binding();
    read.answer.send(GateRead::Free).unwrap();
    entered.await.unwrap();
    fixture.leases.note_gate(&thread(1), 1, running());
    release.send(None).unwrap();

    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert!(matches!(
        about(&control, 1).await[..],
        [Condition::GateHeld { .. }]
    ));
}

// T5(c)
// Given: a read in flight
// When: the lane is closed and then the read answers free
// Then: the answer is dropped: the environment is destroyed and not put to sleep
#[tokio::test(flavor = "multi_thread")]
async fn a_close_during_a_read_drops_its_answer() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    fixture.close_lane(1);
    control.reconcile().await.unwrap();
    read.answer.send(GateRead::Free).unwrap();

    control.events_when(|events| events.answers == 1).await;
    control.destroys_settled(1).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert!(fixture.leases.state(&thread(1), 1).is_none());
}

// T5(d)
// Given: a read in flight
// When: a person puts the environment to sleep and then the read answers free
// Then: no second sleep is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_sleep_during_a_read_voids_its_clear_answer() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    read.answer.send(GateRead::Free).unwrap();

    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
}

// T5(e)
// Given: a read in flight
// When: a user notes a hold and then the read answers free
// Then: the hold stays and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_noted_during_a_read_outlives_its_clear_answer() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    fixture.leases.note_gate(&thread(1), 1, running());
    read.answer.send(GateRead::Free).unwrap();

    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    let state = fixture.leases.state(&thread(1), 1).unwrap();
    assert!(state.gate.hold.is_some());
}

// T5(g)
// Given: a read in flight
// When: the actor halts
// Then: the read is given up on and nothing is sent or read any more
#[tokio::test(flavor = "multi_thread")]
async fn a_halt_during_a_read_ends_it() {
    let (mut fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    fixture.close_storage();
    let halted = ControlRefusal::Halted(HaltCause::StorageClosed);
    assert_eq!(control.reconcile().await, Err(halted));
    read.dropped.await.unwrap();

    fixture.clock.advance(secs(3600));
    quiet(&control).await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(fixture.gate.reads(1), 1);
}

// T5(h)
// Given: a held gate that is being read again
// When: a person puts the environment to sleep and wakes it, and then the read answers free
// Then: the answer proves nothing, the hold stays and the next read is 5 minutes after the
// answer, not at once
#[tokio::test(flavor = "multi_thread")]
async fn a_void_answer_of_a_second_read_still_sets_its_next_time() {
    let (fixture, control) = owning(&[1]).await;
    fixture.gate.set(1, running());
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 1).await;

    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(420));
    read.entered.await.unwrap();
    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 2).await;

    let gate = fixture.leases.state(&thread(1), 1).unwrap().gate;
    assert_eq!(gate.hold.unwrap().since, secs(120));
    assert_eq!(gate.reprobe_at, Some(secs(720)));
    fixture.clock.advance_to(secs(720) - NANO);
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(1), 2);
    fixture.clock.advance_to(secs(720));
    control.events_when(|events| events.answers == 3).await;
    assert_eq!(fixture.gate.reads(1), 3);
}

// T5(h)
// Given: the first read of an unused environment in flight, and a hold noted meanwhile
// When: the read answers free
// Then: the time the note set for the next read stays
#[tokio::test(flavor = "multi_thread")]
async fn a_void_answer_of_a_first_read_keeps_the_time_a_note_set() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    fixture.clock.advance_to(secs(130));
    fixture.leases.note_gate(&thread(1), 1, running());
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 1).await;

    let gate = fixture.leases.state(&thread(1), 1).unwrap().gate;
    assert_eq!(gate.reprobe_at, Some(secs(430)));
    assert!(gate.hold.is_some());
}

// T10
// Given: a read in flight
// When: the actor is stopped
// Then: the stop completes, the read is given up on and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_a_read_in_flight() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();

    control.stop().await;

    read.dropped.await.unwrap();
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert!(control.ended_cleanly());
}

// T12
// Given: an actor restarted in the same process 200 seconds after its predecessor's first list
// When: a lease is asked for before the new list, and time passes
// Then: it is not ready, and the 120 seconds count from the restore
#[tokio::test(flavor = "multi_thread")]
async fn unused_time_counts_from_the_restore() {
    let (fixture, control) = owning(&[1]).await;
    fixture.clock.advance_to(secs(100));
    control.stop().await;
    fixture.clock.advance_to(secs(200));
    let list = fixture.provider.hold(Op::List, At::BeforeInner);
    let control = fixture.spawn(8);
    list.entered.await.unwrap();
    assert_eq!(
        lease(&control, 1).await.err(),
        Some(ControlRefusal::NotReady)
    );
    list.release.send(()).unwrap();
    control.reconcile().await.unwrap();

    fixture.clock.advance_to(secs(320) - NANO);
    assert_eq!(quiet(&control).await.probes, 0);
    fixture.clock.advance_to(secs(320));
    control.events_when(|events| events.slept == 1).await;
}

// T12, T17(a)
// Given: a list that shows an owned environment neither awake nor asleep
// When: a lease is asked for and time passes
// Then: it is not known to be awake and nothing is read, until a list shows it awake
#[tokio::test(flavor = "multi_thread")]
async fn a_state_that_is_not_awake_or_asleep_is_unknown() {
    let (fixture, control) = owning(&[1]).await;
    for state in [EnvState::Transitioning, EnvState::Failed, EnvState::Unknown] {
        fixture.provider.list_as(1, Some(state));
        control.reconcile().await.unwrap();
        assert_eq!(
            lease(&control, 1).await.err(),
            Some(ControlRefusal::NotAwake),
            "{state:?}"
        );
        fixture.clock.advance(secs(600));
        assert_eq!(quiet(&control).await.probes, 0, "{state:?}");
    }
    fixture.provider.list_as(1, None);
    control.reconcile().await.unwrap();
    control.events_when(|events| events.slept == 1).await;
}

// T13
// Given: environments the lanes do not own or may not use, and one of no lane
// When: a long time passes
// Then: no gate is read and nothing is put to sleep
#[tokio::test(flavor = "multi_thread")]
async fn only_owned_environments_of_open_lanes_are_looked_at() {
    let fixture = Fixture::new();
    for (lane, outcome) in [(1, None), (2, Some(StartOutcomeTag::NoOp))] {
        fixture.bind(lane, ProviderTag::Local);
        fixture.incarnate(lane);
        fixture.start(lane, StartKindTag::Create, outcome);
        fixture.create_environment(lane).await;
    }
    fixture.own(3).await;
    fixture.close_lane(3);
    fixture.bind(4, ProviderTag::Fly);
    fixture.incarnate(4);
    fixture.start(4, StartKindTag::Create, Some(StartOutcomeTag::Effect));
    fixture.own(5).await;
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (41,'lane','local','BAD','thread-5',1,'lane_close',NULL,NULL,1,1)",
    );
    fixture.create_environment(9).await;
    let control = fixture.open().await;

    fixture.clock.advance(secs(3600));
    assert_eq!(quiet(&control).await.probes, 0);
    for lane in [1, 2, 3, 4, 5, 9] {
        assert_eq!(fixture.gate.reads(lane), 0, "lane {lane}");
    }
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}

// T14
// Given: a read that never answers
// When: 60 seconds pass
// Then: it is given up on and shown, and the gate is read again 5 minutes after that
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_takes_60_seconds_is_retried_5_minutes_later() {
    let (fixture, control) = owning(&[1]).await;
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();
    fixture.clock.advance_to(secs(180) - NANO);
    assert_eq!(quiet(&control).await.answers, 0);
    fixture.clock.advance_to(secs(180));
    control.events_when(|events| events.answers == 1).await;
    read.dropped.await.unwrap();
    assert!(matches!(
        about(&control, 1).await[..],
        [Condition::GateReadRetrying { retrying_for, .. }] if retrying_for.is_zero()
    ));

    fixture.clock.advance_to(secs(480) - NANO);
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(1), 1);
    fixture.clock.advance_to(secs(480));
    control.events_when(|events| events.slept == 1).await;
    assert_eq!(fixture.gate.reads(1), 2);
    assert_eq!(about(&control, 1).await, []);
}

// T17(a), K-3b-10
// Given: an unused environment whose sleep is not sent, or has an unknown outcome
// When: time passes and then a list shows it awake
// Then: nothing is sent, read or leased until that list, which is followed by one sleep
#[tokio::test(flavor = "multi_thread")]
async fn a_sleep_without_an_effect_waits_for_new_evidence() {
    for error in [
        CloudError::Unreachable { op: Op::Sleep },
        CloudError::OutcomeUnknown { op: Op::Sleep },
    ] {
        let (fixture, control) = owning(&[1]).await;
        fixture.provider.inject(Op::Sleep, When::Before, error);
        fixture.clock.advance_to(secs(120));
        control.events_when(|events| events.slept == 1).await;
        assert_eq!(
            lease(&control, 1).await.err(),
            Some(ControlRefusal::NotAwake)
        );
        fixture.clock.advance(secs(3600));
        assert_eq!(quiet(&control).await.probes, 1);
        assert_eq!(fixture.provider.count(Op::Sleep), 1);

        control.reconcile().await.unwrap();
        control.events_when(|events| events.slept == 2).await;
        fixture.clock.advance(secs(3600));
        quiet(&control).await;
        assert_eq!(fixture.provider.count(Op::Sleep), 2);
    }
}

// T17(a), T19
// Given: an environment that is asleep
// When: a wake is not sent, and another takes effect
// Then: it is unknown after the first and awake after the second
#[tokio::test(flavor = "multi_thread")]
async fn only_an_effect_of_a_wake_shows_an_environment_awake() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    assert_eq!(
        lease(&control, 1).await.err(),
        Some(ControlRefusal::NotAwake)
    );
    let unreachable = CloudError::Unreachable { op: Op::Wake };
    fixture.provider.inject(Op::Wake, When::Before, unreachable);
    assert_eq!(
        control.wake(thread(1)).await,
        Ok(OpResult::NoOp(NoOpCause::Unsent))
    );
    assert_eq!(
        lease(&control, 1).await.err(),
        Some(ControlRefusal::NotAwake)
    );
    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    assert!(lease(&control, 1).await.is_ok());
}

// T17(a)
// Given: an awake but unowned environment selected for a create
// When: the create is a NoOp or its outcome is unknown
// Then: the lane is not leased or probed, even after a later list shows it awake
#[tokio::test(flavor = "multi_thread")]
async fn an_uncertain_create_does_not_make_an_awake_environment_owned() {
    let cases = [
        (
            CloudError::AlreadyExists { op: Op::Create },
            OpResult::NoOp(NoOpCause::NoEffect),
            ControlRefusal::NotOpened,
        ),
        (
            CloudError::OutcomeUnknown { op: Op::Create },
            OpResult::Unknown,
            ControlRefusal::OwnershipUnproven,
        ),
    ];

    for (error, expected, refusal) in cases {
        let fixture = Fixture::new();
        fixture.bind(1, ProviderTag::Local);
        fixture.names.push(name(1));
        fixture.create_environment(1).await;
        let control = fixture.open().await;
        fixture.provider.inject(Op::Create, When::Before, error);

        assert_eq!(
            control.open(thread(1)).await,
            opened(Some(expected), crate::control::actor::WakeStep::Skipped)
        );
        assert_eq!(lease(&control, 1).await.err(), Some(refusal));
        fixture.clock.advance(secs(600));
        assert_eq!(quiet(&control).await.probes, 0);

        control.reconcile().await.unwrap();
        assert_eq!(quiet(&control).await.probes, 0);
        assert_eq!(fixture.provider.count(Op::Sleep), 0);
    }
}

// T17(a)
// Given: an awake environment
// When: a wake is a NoOp or its outcome is unknown
// Then: it stays unknown for leases and probes until a fresh list shows it awake
#[tokio::test(flavor = "multi_thread")]
async fn a_non_effectful_wake_from_awake_waits_for_new_evidence() {
    let cases = [
        (
            CloudError::Unreachable { op: Op::Wake },
            OpResult::NoOp(NoOpCause::Unsent),
        ),
        (
            CloudError::OutcomeUnknown { op: Op::Wake },
            OpResult::Unknown,
        ),
    ];

    for (error, expected) in cases {
        let (fixture, control) = owning(&[1]).await;
        fixture.provider.inject(Op::Wake, When::Before, error);
        assert_eq!(control.wake(thread(1)).await, Ok(expected));
        assert_eq!(
            lease(&control, 1).await.err(),
            Some(ControlRefusal::NotAwake)
        );

        fixture.clock.advance(secs(600));
        assert_eq!(quiet(&control).await.probes, 0);
        assert_eq!(fixture.provider.count(Op::Sleep), 0);

        control.reconcile().await.unwrap();
        let events = control.events_when(|events| events.slept == 1).await;
        assert_eq!(events.probes, 1);
        assert_eq!(fixture.gate.reads(1), 1);
    }
}

// T17(b)
// Given: a list that saw an environment awake and has not answered yet
// When: a sleep that is not sent is handled before it does
// Then: the list does not apply to the environment, which stays unknown
#[tokio::test(flavor = "multi_thread")]
async fn a_list_taken_before_a_sleep_shows_nothing_about_it() {
    let (fixture, control) = owning(&[1]).await;
    let list = fixture.provider.hold(Op::List, At::AfterInner);
    let reconciling = tokio::spawn({
        let control = control.clone();
        async move { control.reconcile().await }
    });
    list.entered.await.unwrap();
    let unreachable = CloudError::Unreachable { op: Op::Sleep };
    fixture
        .provider
        .inject(Op::Sleep, When::Before, unreachable);
    assert_eq!(
        control.sleep(thread(1)).await,
        Ok(OpResult::NoOp(NoOpCause::Unsent))
    );
    list.release.send(()).unwrap();
    assert_eq!(reconciling.await.unwrap(), Ok(()));

    assert_eq!(
        lease(&control, 1).await.err(),
        Some(ControlRefusal::NotAwake)
    );
    fixture.clock.advance(secs(3600));
    assert_eq!(quiet(&control).await.probes, 0);
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
}

// T19
// Given: an environment asleep and a lane without one
// When: the first is woken and the second opened long after the restore
// Then: each is put to sleep 120 seconds after that
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_and_a_create_count_as_use() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.bind(2, ProviderTag::Local);
    let control = fixture.open().await;

    fixture.clock.advance_to(secs(500));
    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    fixture.clock.advance_to(secs(620) - NANO);
    assert_eq!(quiet(&control).await.probes, 0);
    fixture.clock.advance_to(secs(620));
    control.events_when(|events| events.slept == 1).await;

    fixture.clock.advance_to(secs(700));
    fixture.names.push(name(2));
    assert_eq!(
        control.open(thread(2)).await,
        opened(Some(AWAKE), crate::control::actor::WakeStep::NotNeeded)
    );
    fixture.clock.advance_to(secs(820) - NANO);
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(2), 0);
    fixture.clock.advance_to(secs(820));
    control.events_when(|events| events.slept == 2).await;
    assert_eq!(fixture.environment_state(2).await, Some(EnvState::Asleep));
}

// T20
// Given: an unused environment and a held one
// When: the wall clock is set 10 days back and forth
// Then: every deadline and duration stays as the monotonic clock has it
#[tokio::test(flavor = "multi_thread")]
async fn the_wall_clock_decides_nothing() {
    let (fixture, control) = owning(&[1, 2]).await;
    fixture.leases.note_gate(&thread(2), 1, running());
    fixture.clock.set_wall(EPOCH_NS - 10 * DAY);
    fixture.clock.advance_to(secs(120) - NANO);
    assert_eq!(quiet(&control).await.probes, 0);
    fixture.clock.set_wall(EPOCH_NS + 10 * DAY);
    assert_eq!(quiet(&control).await.probes, 0);
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.slept == 1).await;
    assert!(matches!(
        about(&control, 2).await[..],
        [Condition::GateHeld { held_for, overdue: false, .. }] if held_for == secs(120)
    ));
}

#[test]
fn a_deadline_too_far_to_count_is_never_reached() {
    use crate::control::lease::after;
    assert_eq!(after(Duration::MAX, secs(1)), None);
    assert_eq!(after(secs(1), secs(1)), Some(secs(2)));
}

#[tokio::test]
async fn the_system_clock_never_completes_a_wait_it_cannot_represent() {
    use crate::control::clock::{Clock as _, SystemClock};
    let clock = SystemClock::new();
    let mut never = clock.wait_until(Duration::MAX);
    let mut request = pin!(&mut never);
    sent(request.as_mut()).await;
}
