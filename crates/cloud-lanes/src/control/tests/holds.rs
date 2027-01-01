//! What a gate says and how long it holds an environment awake (T6 to T9, T11 and T16).

use std::pin::pin;
use std::time::Duration;

use cloud::Op;
use storage::cloud_ledger::DestroyOutcomeTag;

use super::support::*;
use crate::cap::ThreadKey;
use crate::control::Condition;
use crate::control::actor::ControlRefusal;
use crate::control::gate::{AnomalyKind, CallId, GateFailure, GateRead, HeldState, HoldCause};

const NANO: Duration = Duration::from_nanos(1);
const OVERDUE: Duration = secs(24 * 60 * 60);

fn running() -> GateRead {
    held_by("call-1", HeldState::Running)
}

fn held(lane: u32, call: &str, held_for: Duration, overdue: bool) -> Condition {
    Condition::GateHeld {
        thread: ThreadKey(thread(lane)),
        incarnation: 1,
        env: env(lane),
        call_id: CallId(call.to_owned()),
        held_for,
        overdue,
    }
}

fn anomaly(lane: u32, kind: AnomalyKind, call: Option<&str>, held_for: Duration) -> Condition {
    Condition::ExecutionRecordAnomaly {
        thread: ThreadKey(thread(lane)),
        incarnation: 1,
        env: env(lane),
        kind,
        call_id: call.map(|call| CallId(call.to_owned())),
        held_for,
        overdue: false,
    }
}

fn retrying(lane: u32) -> Condition {
    Condition::GateReadRetrying {
        thread: ThreadKey(thread(lane)),
        incarnation: 1,
        env: env(lane),
        retrying_for: Duration::ZERO,
    }
}

// T6
// Given: environments whose gates answer in each possible way
// When: they are read
// Then: only a free gate and a final holder let them sleep, and each of the others is shown
// about its own environment
#[tokio::test(flavor = "multi_thread")]
async fn each_reading_of_a_gate_clears_holds_or_is_retried() {
    let failed = GateRead::Failed;
    let cases: Vec<(u32, GateRead, Option<Condition>)> = vec![
        (1, GateRead::Free, None),
        (2, held_by("c", HeldState::Final), None),
        (
            3,
            held_by("c", HeldState::Running),
            Some(held(3, "c", Duration::ZERO, false)),
        ),
        (
            4,
            held_by("c", HeldState::Unsettled),
            Some(anomaly(
                4,
                AnomalyKind::Unsettled,
                Some("c"),
                Duration::ZERO,
            )),
        ),
        (
            5,
            held_by("c", HeldState::Unstated),
            Some(anomaly(5, AnomalyKind::Unstated, Some("c"), Duration::ZERO)),
        ),
        (
            6,
            GateRead::Unreadable,
            Some(anomaly(
                6,
                AnomalyKind::GateUnreadable,
                None,
                Duration::ZERO,
            )),
        ),
        (
            7,
            GateRead::Missing,
            Some(anomaly(7, AnomalyKind::GateMissing, None, Duration::ZERO)),
        ),
        (
            8,
            GateRead::InvalidHolder,
            Some(anomaly(8, AnomalyKind::Contradictory, None, Duration::ZERO)),
        ),
        (9, failed(GateFailure::NoSession), Some(retrying(9))),
        (10, failed(GateFailure::Transport), Some(retrying(10))),
        (11, failed(GateFailure::Retired), Some(retrying(11))),
        (12, failed(GateFailure::TimedOut), Some(retrying(12))),
        (13, failed(GateFailure::Other), Some(retrying(13))),
    ];
    let lanes: Vec<u32> = cases.iter().map(|case| case.0).collect();
    let (fixture, control) = owning(&lanes).await;
    for (lane, read, _) in &cases {
        fixture.gate.set(*lane, read.clone());
    }

    fixture.clock.advance_to(secs(120));
    control
        .events_when(|events| events.answers == 13 && events.slept == 2)
        .await;

    assert_eq!(fixture.provider.count(Op::Sleep), 2);
    for (lane, read, shown) in cases {
        let expected: Vec<Condition> = shown.into_iter().collect();
        assert_eq!(about(&control, lane).await, expected, "{read:?}");
    }
}

// T7
// Given: an environment held by a running call
// When: 24 hours pass since the hold
// Then: it is marked overdue at exactly that time, and the reads in between keep the time the
// hold began
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_is_overdue_after_24_hours() {
    let (fixture, control) = owning(&[1]).await;
    fixture.gate.set(1, running());
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 1).await;

    fixture.clock.advance_to(secs(120) + OVERDUE - NANO);
    control.events_when(|events| events.answers == 2).await;
    assert_eq!(
        about(&control, 1).await,
        [held(1, "call-1", OVERDUE - NANO, false)]
    );
    fixture.clock.advance_to(secs(120) + OVERDUE);
    assert_eq!(about(&control, 1).await, [held(1, "call-1", OVERDUE, true)]);
}

// T8
// Given: two environments with the same anomaly
// When: one of them clears, and a person puts the other to sleep and disposes of it
// Then: each is shown and resolved on its own, the sleep keeps the hold and the dispose ends it
#[tokio::test(flavor = "multi_thread")]
async fn environments_are_held_apart_and_a_person_is_not_held() {
    let (fixture, control) = owning(&[1, 2]).await;
    fixture.gate.set(1, GateRead::Unreadable);
    fixture.gate.set(2, GateRead::Unreadable);
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 2).await;
    for lane in [1, 2] {
        assert_eq!(
            about(&control, lane).await,
            [anomaly(
                lane,
                AnomalyKind::GateUnreadable,
                None,
                Duration::ZERO
            )]
        );
    }

    fixture.gate.set(1, GateRead::Free);
    fixture.clock.advance_to(secs(420));
    control.events_when(|events| events.answers == 4).await;
    let second = [anomaly(2, AnomalyKind::GateUnreadable, None, secs(300))];
    assert_eq!(about(&control, 1).await, []);
    assert_eq!(about(&control, 2).await, second);

    assert_eq!(control.sleep(thread(2)).await, Ok(ASLEEP));
    assert_eq!(about(&control, 2).await, second);

    let observation = observe(&control).await;
    let disposed = dispose(&control, picked(&observation, env(2))).await;
    assert_eq!(disposed, Ok(DestroyOutcomeTag::Confirmed));
    assert_eq!(about(&control, 2).await, []);
    assert!(fixture.leases.state(&thread(2), 1).is_none());
}

// T9
// Given: an actor that is held and a full mailbox
// When: users note gates
// Then: holds are kept at once, anything else is ignored, and a hold noted before any read
// puts the first read off by 5 minutes
#[tokio::test(flavor = "multi_thread")]
async fn a_noted_hold_needs_no_mailbox() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    fixture.own_asleep(3).await;
    let control = fixture.spawn(1);
    control.reconcile().await.unwrap();
    let (held_up, release) = fixture.limits.block();
    let waking = waking(&control, 3);
    held_up.await.unwrap();
    let mut queued = pin!(control.snapshot());
    sent(queued.as_mut()).await;
    assert_eq!(control.snapshot().await.err(), Some(ControlRefusal::Busy));

    fixture.leases.note_gate(&thread(1), 1, running());
    fixture.leases.note_gate(&thread(2), 1, GateRead::Missing);
    fixture.leases.note_gate(&thread(1), 1, GateRead::Free);
    fixture
        .leases
        .note_gate(&thread(1), 1, GateRead::Failed(GateFailure::Other));
    fixture.leases.note_gate(&thread(9), 1, running());
    let gate = fixture.leases.state(&thread(1), 1).unwrap().gate;
    assert_eq!(
        gate.hold.unwrap().cause,
        HoldCause::Unfinished(CallId("call-1".to_owned()))
    );
    assert_eq!(gate.retry_since, None);
    assert!(fixture.leases.state(&thread(9), 1).is_none());
    release.send(()).unwrap();
    queued.await.unwrap();
    assert_eq!(waking.await.unwrap(), Ok(AWAKE));

    assert_eq!(
        about(&control, 1).await,
        [held(1, "call-1", Duration::ZERO, false)]
    );
    assert_eq!(
        about(&control, 2).await,
        [anomaly(2, AnomalyKind::GateMissing, None, Duration::ZERO)]
    );
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.slept == 1).await;
    fixture.clock.advance_to(secs(300) - NANO);
    quiet(&control).await;
    assert_eq!((fixture.gate.reads(1), fixture.gate.reads(2)), (0, 0));
    fixture.clock.advance_to(secs(300));
    control.events_when(|events| events.answers == 3).await;
    assert_eq!((fixture.gate.reads(1), fixture.gate.reads(2)), (1, 1));
}

// T11
// Given: a hold since 0 whose read at 300 seconds failed
// When: the actor is replaced at 301 seconds in the same process
// Then: the gate is read again at 600 seconds, and the hold is overdue 24 hours after 0
#[tokio::test(flavor = "multi_thread")]
async fn a_new_actor_takes_up_the_gates_of_the_process() {
    let (fixture, control) = owning(&[1]).await;
    fixture.leases.note_gate(&thread(1), 1, running());
    fixture
        .gate
        .set(1, GateRead::Failed(GateFailure::Transport));
    fixture.clock.advance_to(secs(300));
    control.events_when(|events| events.answers == 1).await;
    fixture.clock.advance_to(secs(301));
    control.stop().await;

    let control = fixture.spawn(8);
    control.reconcile().await.unwrap();
    fixture.gate.set(1, running());
    fixture.clock.advance_to(secs(600) - NANO);
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(1), 1);
    fixture.clock.advance_to(secs(600));
    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.gate.reads(1), 2);

    fixture.clock.advance_to(OVERDUE - NANO);
    control.events_when(|events| events.answers == 2).await;
    assert_eq!(
        about(&control, 1).await,
        [held(1, "call-1", OVERDUE - NANO, false)]
    );
    fixture.clock.advance_to(OVERDUE);
    assert_eq!(about(&control, 1).await, [held(1, "call-1", OVERDUE, true)]);
}

// T11
// Given: a lease that outlives its actor
// When: it is dropped while there is no actor
// Then: the next actors see it held and then dropped, and count unused time from their restore
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_outlives_the_actor_that_granted_it() {
    let (fixture, control) = owning(&[1]).await;
    let granted = lease(&control, 1).await.unwrap();
    control.stop().await;
    assert_eq!(fixture.leases.state(&thread(1), 1).unwrap().live, 1);

    let control = fixture.spawn(8);
    control.reconcile().await.unwrap();
    fixture.clock.advance_to(secs(500));
    assert_eq!(quiet(&control).await.probes, 0);
    control.stop().await;
    drop(granted);
    let state = fixture.leases.state(&thread(1), 1).unwrap();
    assert_eq!((state.live, state.last_real_use), (0, Some(secs(500))));

    fixture.clock.advance_to(secs(510));
    let control = fixture.spawn(8);
    control.reconcile().await.unwrap();
    fixture.clock.advance_to(secs(630) - NANO);
    assert_eq!(quiet(&control).await.probes, 0);
    fixture.clock.advance_to(secs(630));
    control.events_when(|events| events.slept == 1).await;
}

// T16(a)
// Given: a hold that is noted again and again, then changes its cause
// When: a read of it fails and a later one finds the gate free
// Then: a repeat moves neither time, another cause restarts only the time held, a failure
// keeps the hold and the end of the hold counts as a use
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_ends_only_with_a_clear_answer() {
    let (fixture, control) = owning(&[1]).await;
    let gate = || fixture.leases.state(&thread(1), 1).unwrap().gate;
    for at in [0, 100, 200] {
        fixture.clock.advance_to(secs(at));
        fixture.leases.note_gate(&thread(1), 1, running());
    }
    assert_eq!(gate().hold.unwrap().since, Duration::ZERO);
    assert_eq!(gate().reprobe_at, Some(secs(300)));

    fixture.clock.advance_to(secs(250));
    let unsettled = held_by("call-1", HeldState::Unsettled);
    fixture.leases.note_gate(&thread(1), 1, unsettled);
    assert_eq!(gate().hold.unwrap().since, secs(250));
    assert_eq!(gate().reprobe_at, Some(secs(300)));

    fixture
        .gate
        .set(1, GateRead::Failed(GateFailure::Transport));
    fixture.clock.advance_to(secs(300));
    control.events_when(|events| events.answers == 1).await;
    assert_eq!(gate().hold.unwrap().since, secs(250));
    assert_eq!(gate().retry_since, Some(secs(300)));
    assert_eq!(gate().reprobe_at, Some(secs(600)));

    fixture.gate.set(1, GateRead::Free);
    fixture.clock.advance_to(secs(600));
    control.events_when(|events| events.answers == 2).await;
    assert!(gate().hold.is_none());
    assert_eq!((gate().retry_since, gate().reprobe_at), (None, None));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);

    fixture.clock.advance_to(secs(720) - NANO);
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(1), 2);
    fixture.clock.advance_to(secs(720));
    control.events_when(|events| events.slept == 1).await;
}

// T16(b), CA-1
// Given: a held gate that is read again at 300 seconds
// When: the same hold is noted before the read answers free
// Then: the answer proves nothing, no read is due at once and the next is at 600 seconds
#[tokio::test(flavor = "multi_thread")]
async fn a_note_during_a_second_read_does_not_make_it_due_again() {
    let (fixture, control) = owning(&[1]).await;
    fixture.leases.note_gate(&thread(1), 1, running());
    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(300));
    read.entered.await.unwrap();
    fixture.leases.note_gate(&thread(1), 1, running());
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 1).await;

    let state = fixture.leases.state(&thread(1), 1).unwrap();
    assert_eq!(state.gate.hold.unwrap().since, Duration::ZERO);
    assert_eq!(state.gate.reprobe_at, Some(secs(600)));
    assert_eq!(state.last_real_use, None);
    assert_eq!(quiet(&control).await.probes, 1);
    fixture.clock.advance_to(secs(600) - NANO);
    assert_eq!(quiet(&control).await.probes, 1);
    fixture.clock.advance_to(secs(600));
    control.events_when(|events| events.answers == 2).await;
    assert_eq!(fixture.gate.reads(1), 2);
}

// T16(c), CA-1
// Given: a failing read that is tried again
// When: a lease is taken and dropped before the retry answers free
// Then: the answer proves nothing and the next read is 5 minutes after it
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_during_a_retry_does_not_make_it_due_again() {
    let (fixture, control) = owning(&[1]).await;
    fixture.gate.set(1, GateRead::Failed(GateFailure::Other));
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 1).await;

    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(420));
    read.entered.await.unwrap();
    drop(lease(&control, 1).await.unwrap());
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 2).await;

    let gate = fixture.leases.state(&thread(1), 1).unwrap().gate;
    assert_eq!(
        (gate.retry_since, gate.reprobe_at),
        (Some(secs(120)), Some(secs(720)))
    );
    fixture.clock.advance_to(secs(720) - NANO);
    assert_eq!(quiet(&control).await.probes, 2);
    fixture.clock.advance_to(secs(720));
    control.events_when(|events| events.answers == 3).await;
}
