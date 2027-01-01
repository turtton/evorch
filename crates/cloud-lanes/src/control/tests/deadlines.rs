//! The one timer of the actor, and what happens to an unused environment that is not put to
//! sleep (T15 and T18).

use std::pin::pin;
use std::time::Duration;

use cloud::Op;
use storage::StorageError;

use super::support::*;
use crate::cap::ThreadKey;
use crate::control::actor::{ControlRefusal, Gate, HaltCause};
use crate::control::gate::{GateRead, HeldState};
use crate::control::{AutoSleepOffReason, Condition};

const NANO: Duration = Duration::from_nanos(1);

fn running() -> GateRead {
    held_by("call-1", HeldState::Running)
}

// T15(a)
// Given: requests that keep coming and another environment that keeps being used
// When: 120 seconds pass one by one
// Then: the unused environment is put to sleep on time
#[tokio::test(flavor = "multi_thread")]
async fn traffic_does_not_put_a_deadline_off() {
    let (fixture, control) = owning(&[1, 2]).await;
    for _ in 1..120 {
        fixture.clock.advance(secs(1));
        control.snapshot().await.unwrap();
        drop(lease(&control, 2).await.unwrap());
    }
    assert_eq!(fixture.gate.reads(1), 0);
    fixture.clock.advance(secs(1));
    control.events_when(|events| events.slept == 1).await;
    assert_eq!((fixture.gate.reads(1), fixture.gate.reads(2)), (1, 0));
}

// T15(a)
// Given: a due deadline, a full mailbox and a pending lease-drop notice
// When: the actor is released
// Then: it starts the due probe before taking the queued request
#[tokio::test(flavor = "multi_thread")]
async fn a_due_probe_precedes_a_full_mailbox_and_pending_lease_drop() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    let control = fixture.spawn(1);
    control.reconcile().await.unwrap();
    let held_lease = lease(&control, 1).await.unwrap();
    let probe = fixture.gate.hold(1);

    let (first_entered, first_release) = fixture.sync.pause_sleep_binding();
    let first = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(2)).await }
    });
    first_entered.await.unwrap();

    let (queued_entered, queued_release) = fixture.sync.pause_sleep_binding();
    let mut queued = Box::pin(control.sleep(thread(2)));
    sent(queued.as_mut()).await;
    assert!(matches!(
        control.snapshot().await,
        Err(ControlRefusal::Busy)
    ));

    drop(held_lease);
    fixture.clock.advance_to(secs(120));
    first_release.send(None).unwrap();

    queued_entered.await.unwrap();
    assert_eq!(control.events().probes, 1);
    assert_eq!(fixture.gate.reads(1), 1);

    queued_release.send(None).unwrap();
    assert_eq!(first.await.unwrap(), Ok(ASLEEP));
    let _ = queued.await;
    control.stop().await;
    drop(probe);
}

// T15(b)
// Given: environments that are asleep, one of them with a hold
// When: hours pass
// Then: the actor does nothing at all
#[tokio::test(flavor = "multi_thread")]
async fn sleeping_environments_need_no_timer() {
    let (fixture, control) = owning(&[1, 2]).await;
    fixture.leases.note_gate(&thread(2), 1, running());
    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    assert_eq!(control.sleep(thread(2)).await, Ok(ASLEEP));

    let before = quiet(&control).await;
    fixture.clock.advance(secs(36_000));
    let after = quiet(&control).await;
    assert_eq!((after.steps, after.probes), (before.steps + 1, 0));
}

// T15(d)
// Given: environments with a read in flight, with a sleep in flight and with a hold
// When: their idle time has passed and time goes on
// Then: the actor does not spin
#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_read_yet_does_not_wake_the_actor() {
    let (fixture, control) = owning(&[1, 2, 3]).await;
    let sleep = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(2)).await }
    });
    sleep.entered.await.unwrap();
    fixture.leases.note_gate(&thread(3), 1, running());
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();

    let before = quiet(&control).await;
    fixture.clock.advance_to(secs(150));
    let after = quiet(&control).await;
    assert_eq!((after.steps, after.probes), (before.steps + 1, 1));
    sleep.release.send(()).unwrap();
    assert_eq!(sleeping.await.unwrap(), Ok(ASLEEP));
}

// T15(e), T18
// Given: a binding that cannot be read this once before the sleep
// When: the idle time passes and passes again
// Then: nothing is sent or read until 120 seconds later, then the environment is put to sleep
#[tokio::test(flavor = "multi_thread")]
async fn a_storage_failure_is_tried_again_120_seconds_later() {
    let (fixture, control) = owning(&[1]).await;
    let (entered, release) = fixture.sync.pause_sleep_binding();
    fixture.clock.advance_to(secs(120));
    entered.await.unwrap();
    let failed = StorageError::Serialization("injected".to_owned());
    release.send(Some(failed)).unwrap();
    control.events_when(|events| events.answers == 1).await;

    let before = quiet(&control).await;
    let after = quiet(&control).await;
    assert_eq!((after.steps, after.probes), (before.steps + 1, 1));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(about(&control, 1).await, []);
    fixture.clock.advance_to(secs(240) - NANO);
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(1), 1);
    fixture.clock.advance_to(secs(240));
    control.events_when(|events| events.slept == 1).await;
    assert_eq!(fixture.gate.reads(1), 2);
}

// T15(g), CA-2
// Given: one environment unused since 0 and one since 60 seconds
// When: the second becomes due while the actor reads the binding of the first
// Then: it is read as soon as the first is done, without the clock moving
#[tokio::test(flavor = "multi_thread")]
async fn a_deadline_that_passes_during_an_answer_is_taken_up_next() {
    let (fixture, control) = owning(&[1, 2]).await;
    fixture.clock.advance_to(secs(60));
    drop(lease(&control, 2).await.unwrap());
    let (entered, release) = fixture.sync.pause_sleep_binding();
    fixture.clock.advance_to(secs(120));
    entered.await.unwrap();
    assert_eq!(fixture.gate.reads(2), 0);
    fixture.clock.advance_to(secs(180));
    release.send(None).unwrap();

    let events = control.events_when(|events| events.slept == 2).await;
    assert_eq!(events.probes, 2);
    assert_eq!(fixture.gate.reads(2), 1);
}

// T14
// Given: a gate read whose answer is held at its 60-second deadline
// When: the answer and timeout become ready in the same poll
// Then: the timeout wins and the read is retried later
#[tokio::test]
async fn a_probe_timeout_wins_over_an_answer_ready_at_its_deadline() {
    let (fixture, control) = owning(&[1]).await;
    let mut read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(120));
    read.entered.await.unwrap();

    // On the current-thread test runtime, these synchronous readiness changes cannot poll the
    // probe task between them. The gate's entered signal proves its answer future was registered.
    fixture.clock.advance(secs(60));
    read.answer.send(GateRead::Free).unwrap();

    let events = control.events_when(|events| events.answers == 1).await;
    assert_eq!(events.probes, 1);
    assert!(matches!(
        about(&control, 1).await[..],
        [Condition::GateReadRetrying { retrying_for, .. }] if retrying_for.is_zero()
    ));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert!(read.dropped.try_recv().is_ok());
}

// T18
// Given: a binding that changed in a way that lets nothing be sent, for good
// When: the idle time passes
// Then: nothing is sent, the environment is left alone and shown so, and a lease is refused
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_that_may_not_be_slept_is_left_alone() {
    let cases = [
        (
            "DELETE FROM cloud_environments WHERE thread_id='thread-1'",
            AutoSleepOffReason::NotCloud,
            ControlRefusal::NotCloud,
        ),
        (
            "UPDATE cloud_environments SET provider='fly' WHERE thread_id='thread-1'",
            AutoSleepOffReason::OtherProvider,
            ControlRefusal::OtherProvider,
        ),
        (
            "UPDATE cloud_environments SET destroy_reason='bad' WHERE thread_id='thread-1'",
            AutoSleepOffReason::BindingUnreadable,
            ControlRefusal::Quarantined,
        ),
    ];
    for (tamper, reason, refusal) in cases {
        let (fixture, control) = owning(&[1]).await;
        fixture.plant("cloud_environments", tamper);
        fixture.clock.advance_to(secs(120));
        control.events_when(|events| events.answers == 1).await;

        let off = Condition::AutoSleepOff {
            thread: ThreadKey(thread(1)),
            incarnation: 1,
            env: env(1),
            reason,
        };
        assert_eq!(about(&control, 1).await, [off], "{reason:?}");
        assert_eq!(lease(&control, 1).await.err(), Some(refusal));
        fixture.clock.advance(secs(36_000));
        assert_eq!(quiet(&control).await.probes, 1, "{reason:?}");
        assert_eq!(fixture.provider.count(Op::Sleep), 0);
    }
}

// T18
// Given: a lane closed without the actor knowing yet
// When: the idle time passes
// Then: the binding shows the close: the environment is forgotten and destroyed, not slept
#[tokio::test(flavor = "multi_thread")]
async fn a_close_found_before_the_send_forgets_the_environment() {
    let (fixture, control) = owning(&[1]).await;
    fixture.close_lane(1);
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 1).await;
    control.destroys_settled(1).await;

    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert!(fixture.leases.state(&thread(1), 1).is_none());
    assert_eq!(about(&control, 1).await, []);
}

// T18
// Given: a wake of an unused environment waiting for a slot
// When: the idle time passes, and then the wake is given up on
// Then: nothing is read while it waits, and the environment is put to sleep afterwards
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_start_keeps_its_environment_out() {
    let (fixture, control) = owning(&[1]).await;
    fixture.limits.set_user(0);
    let mut waking = Box::pin(control.wake(thread(1)));
    sent(waking.as_mut()).await;
    assert_eq!(lease(&control, 1).await.err(), Some(ControlRefusal::Busy));
    fixture.clock.advance(secs(3600));
    assert_eq!(quiet(&control).await.probes, 0);

    drop(waking);
    control.snapshot().await.unwrap();
    control.events_when(|events| events.slept == 1).await;
}

// T18, K-4a-i-10
// Given: the actor about to send a sleep of its own
// When: it is stopped, or the binding read shows the storage closed
// Then: nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_or_a_halt_before_the_send_sends_nothing() {
    let (fixture, control) = owning(&[1]).await;
    let (entered, release) = fixture.sync.pause_sleep_binding();
    fixture.clock.advance_to(secs(120));
    entered.await.unwrap();
    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    release.send(None).unwrap();
    stopping.await;
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert!(control.ended_cleanly());

    let (fixture, control) = owning(&[1]).await;
    let (entered, release) = fixture.sync.pause_sleep_binding();
    fixture.clock.advance_to(secs(120));
    entered.await.unwrap();
    release.send(Some(StorageError::WriterClosed)).unwrap();
    control.events_when(|events| events.answers == 1).await;
    let gate = control.snapshot().await.unwrap().gate;
    assert_eq!(gate, Gate::Halted(HaltCause::StorageClosed));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}
