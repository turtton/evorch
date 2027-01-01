//! Destroying environments that were unused for 7 days (T32 to T34, T37 to T40, T43 and
//! T45).
//!
//! The clock moves only when a scenario moves it, and every wait is for an event of the actor
//! or of a double.

use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use cloud::{CloudError, CloudProvider as _, EnvState, Op};
use storage::cloud_ledger::{
    CloudIncarnationState, DestroyOutcomeTag, HoldKind, ProviderTag, SavedHold, StartKindTag,
    UseBasis,
};

use super::probe::Probe;
use super::support::*;
use crate::cap::ThreadKey;
use crate::control::actor::{CloudControl, ControlRefusal, Gate, HaltCause};
use crate::control::clock::Clock as _;
use crate::control::gate::{CallId, GateFailure, GateRead, HeldState, HoldCause};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{Condition, NoOpCause, OpResult, Withheld};

const NANO: Duration = Duration::from_nanos(1);
const DESTROYED: Ownership = Ownership::Ended(EndedBy::DestroyRecorded);

fn running() -> GateRead {
    held_by("call-1", HeldState::Running)
}

fn hold(since_ns: i64) -> SavedHold {
    SavedHold {
        kind: HoldKind::Unfinished,
        call_id: Some("call-1".to_owned()),
        since_ns,
    }
}

/// An owned environment whose record is 8 days old, asleep or awake.
async fn expired(fixture: &Fixture, lane: u32, asleep: bool) {
    if asleep {
        fixture.own_asleep(lane).await;
    } else {
        fixture.own(lane).await;
    }
    fixture.expired(lane);
}

/// An owned environment whose record makes its destroy due `at` after the start.
async fn due_at(fixture: &Fixture, lane: u32, at: Duration) {
    fixture.own(lane).await;
    fixture.save_use(lane, before_start(THRESHOLD - at), None);
}

/// As `Fixture::open`, with every destroy the actor sends matched with the record committed
/// for that very call, read from another connection before the provider is reached.
async fn open_checked(fixture: &Fixture) -> (Arc<Probe>, CloudControl) {
    let probe = Probe::new(fixture);
    let control = fixture.spawn_with(probe.clone(), 8);
    control.reconcile().await.unwrap();
    (probe, control)
}

/// Nothing is recorded or sent for the lane, however long it takes.
async fn never_destroyed(fixture: &Fixture, control: &CloudControl, lane: u32) {
    fixture.clock.advance(2 * THRESHOLD);
    answered(control).await;
    fixture.clock.advance(2 * THRESHOLD);
    answered(control).await;
    assert_eq!(fixture.destroys_of(lane), 0, "lane {lane}");
}

// T32
// Given: an asleep environment
// When: 7 days, an hour and 10 minutes pass since its record
// Then: not a nanosecond before, and then the destroy is recorded, its sessions are closed
// and only then it is sent, once, under that committed record, and the lane is ended
#[tokio::test(flavor = "multi_thread")]
async fn an_unused_environment_is_destroyed_once_at_its_deadline() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let (probe, control) = open_checked(&fixture).await;
    fixture.clock.advance_to(THRESHOLD - NANO);
    answered(&control).await;
    assert_eq!(fixture.destroys_of(1), 0);

    let (recorded, record) = fixture.sync.pause_host_destroy_record();
    let mut destroy = fixture.provider.hold(Op::Destroy, At::BeforeInner);
    fixture.clock.advance_to(THRESHOLD);
    recorded.await.unwrap();
    assert_eq!(
        fixture.rows("cloud_destroy_ops WHERE origin='lane_close' AND host_cause='idle'"),
        1
    );
    assert_eq!(fixture.retired.calls(), []);
    record.send(()).unwrap();
    (&mut destroy.entered).await.unwrap();
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    destroy.release.send(()).unwrap();
    control.destroys_settled(1).await;

    assert_eq!(probe.checked(), (1, vec![]));
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
    assert_eq!(fixture.environment_state(1).await, None);
    let snapshot = control.snapshot().await.unwrap();
    assert!(!counted(&snapshot, 1));
    assert_eq!(state(&snapshot, 1), DESTROYED);
    assert_eq!(lease(&control, 1).await.err(), Some(ControlRefusal::Ended));
    assert_eq!(control.open(thread(1)).await, Err(ControlRefusal::Ended));

    fixture.close_lane(1);
    control.reconcile().await.unwrap();
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.destroys_of(1), 1);
}

// T33
// Given: an environment with an old record, and one thing that keeps it
// When: a long time passes
// Then: no destroy is recorded
#[tokio::test(flavor = "multi_thread")]
async fn each_thing_that_goes_on_keeps_an_environment() {
    // A lease.
    let (fixture, control) = owning(&[1]).await;
    let held = lease(&control, 1).await.unwrap();
    never_destroyed(&fixture, &control, 1).await;
    drop(held);

    // A hold noted while it ran.
    let (fixture, control) = owning(&[1]).await;
    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    fixture.leases.note_gate(&thread(1), 1, running());
    never_destroyed(&fixture, &control, 1).await;

    // A hold of the record.
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.save_use(1, before_start(8 * DAY), Some(hold(before_start(8 * DAY))));
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;

    // A record that cannot be read.
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    fixture.plant("cloud_env_uses", "UPDATE cloud_env_uses SET basis='bad'");
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;

    // Closed sessions.
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    fixture.retired.close_for_test(1);
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;

    // A start waiting for a slot.
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.limits.set_user(0);
    let mut waiting = Box::pin(control.wake(thread(1)));
    sent(waiting.as_mut()).await;
    // The timer goes before requests: the wake is to wait before any time passes.
    control.snapshot().await.unwrap();
    never_destroyed(&fixture, &control, 1).await;
    drop(waiting);

    // A call in flight.
    let (fixture, control) = owning(&[1]).await;
    let sleep = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(1)).await }
    });
    sleep.entered.await.unwrap();
    never_destroyed(&fixture, &control, 1).await;
    sleep.release.send(()).unwrap();
    assert_eq!(sleeping.await.unwrap(), Ok(ASLEEP));

    // A destroy row that halts the automatic destroys of the install.
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (41,'lane','local','BAD',x'00',1,'lane_close',NULL,NULL,1,1)",
    );
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;

    // A quarantined lane: a destroy row of it whose name cannot be read.
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (41,'lane','local','BAD','thread-1',1,'lane_close',NULL,NULL,1,1)",
    );
    let control = fixture.open().await;
    fixture.clock.advance(2 * THRESHOLD);
    answered(&control).await;
    // The planted row is the only one.
    assert_eq!(fixture.destroys_of(1), 1);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);

    // A create that may have taken effect.
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.incarnate(1);
    fixture.start(1, StartKindTag::Create, None);
    fixture.create_environment(1).await;
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;

    // A binding that cannot be read, found when the environment was to be put to sleep.
    let (fixture, control) = owning(&[1]).await;
    fixture.plant(
        "cloud_environments",
        "UPDATE cloud_environments SET destroy_reason='bad' WHERE thread_id='thread-1'",
    );
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 1).await;
    never_destroyed(&fixture, &control, 1).await;

    // A state that is neither awake nor asleep.
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    fixture.provider.list_as(1, Some(EnvState::Unknown));
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;
    fixture.provider.list_as(1, None);
    control.reconcile().await.unwrap();
    control.destroys_settled(1).await;
}

// T33
// Given: a record whose periodic save failed and an environment long unused
// When: the storage keeps failing, and then is well again
// Then: nothing is destroyed while the write waits, and the destroy follows it
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_waits_keeps_its_environment() {
    let (fixture, control) = owning(&[1]).await;
    drop(lease(&control, 1).await.unwrap());
    fixture.clock.advance_to(secs(10));
    drop(lease(&control, 1).await.unwrap());
    let failing = fixture.fail_updates("cloud_env_uses");
    fixture.clock.advance_to(secs(600));
    control.events_when(|events| events.slept == 1).await;
    never_destroyed(&fixture, &control, 1).await;

    drop(failing);
    fixture.clock.advance(secs(60));
    control.destroys_settled(1).await;
    assert_eq!(fixture.destroys_of(1), 1);
}

#[derive(Clone, Copy, Debug)]
enum End {
    Stop,
    Halt,
    DropHandles,
}

// T34, K-4a-ii-6
// Given: an environment that is not used
// When: the actor or the process is replaced on day 3 and day 6, however the last one ended
// Then: it is destroyed 7 days and the margin after its record all the same
#[tokio::test(flavor = "multi_thread")]
async fn restarts_do_not_move_the_deadline() {
    for end in [End::Stop, End::Halt, End::DropHandles] {
        for new_process in [false, true] {
            let mut fixture = Fixture::new();
            fixture.own_asleep(1).await;
            let mut control = fixture.open().await;
            for day in [3, 6] {
                fixture.clock.advance_to(day * DAY);
                answered(&control).await;
                match end {
                    End::Stop => control.stop().await,
                    End::Halt => {
                        fixture.store.begin_cloud_restore(1).unwrap().unwrap();
                        assert_eq!(
                            control.wake(thread(1)).await,
                            Err(ControlRefusal::Halted(HaltCause::StaleEpoch))
                        );
                        control.stop().await;
                    }
                    End::DropHandles => {
                        let mut ended = control.ending();
                        drop(control);
                        ended.wait_for(|ended| *ended).await.unwrap();
                    }
                }
                if new_process {
                    fixture.new_process();
                }
                control = fixture.open().await;
            }
            assert_eq!(fixture.destroys_of(1), 0, "{end:?} {new_process}");
            fixture.clock.advance_to(THRESHOLD - NANO);
            answered(&control).await;
            assert_eq!(fixture.destroys_of(1), 0, "{end:?} {new_process}");
            fixture.clock.advance_to(THRESHOLD);
            control.destroys_settled(1).await;
            assert_eq!(fixture.destroys_of(1), 1, "{end:?} {new_process}");
        }
    }
}

// T34
// Given: an awake environment with an old enough record to be kept
// When: a new process restores it
// Then: its gate is read for being unused 120 seconds after the restore
#[tokio::test(flavor = "multi_thread")]
async fn a_new_process_counts_120_seconds_from_its_restore() {
    let (mut fixture, control) = owning(&[1]).await;
    control.stop().await;
    fixture.clock.advance_to(3 * DAY);
    fixture.new_process();
    let control = fixture.open().await;
    fixture.clock.advance_to(3 * DAY + secs(120) - NANO);
    assert_eq!(quiet(&control).await.probes, 0);
    fixture.clock.advance_to(3 * DAY + secs(120));
    control.events_when(|events| events.slept == 1).await;
}

// T37
// Given: a hold that was saved
// When: the process is replaced, and later a person puts the environment to sleep and the
// process is replaced again
// Then: the hold and its age stay, nothing is woken, read or destroyed, and a person may
// dispose of the environment
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_hold_outlives_the_process() {
    let (mut fixture, control) = owning(&[1]).await;
    fixture.gate.set(1, running());
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 1).await;
    settled(&control).await;
    assert_eq!(fixture.saved(1).unwrap().hold, Some(hold(wall(secs(120)))));
    fixture.clock.advance_to(secs(200));
    control.stop().await;

    fixture.new_process();
    let control = fixture.open().await;
    let held = fixture.leases.state(&thread(1), 1).unwrap().gate.hold;
    assert_eq!(
        held.map(|held| held.cause),
        Some(HoldCause::Unfinished(CallId("call-1".to_owned())))
    );
    let overdue_at = secs(120) + DAY;
    let shown = |held_for, overdue| Condition::GateHeld {
        thread: ThreadKey(thread(1)),
        incarnation: 1,
        env: env(1),
        call_id: CallId("call-1".to_owned()),
        held_for,
        overdue,
    };
    fixture.clock.advance_to(overdue_at - NANO);
    answered(&control).await;
    assert_eq!(about(&control, 1).await, [shown(DAY - NANO, false)]);
    fixture.clock.advance_to(overdue_at);
    assert_eq!(about(&control, 1).await, [shown(DAY, true)]);

    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    control.stop().await;
    fixture.new_process();
    let control = fixture.open().await;
    let reads = fixture.gate.reads(1);
    never_destroyed(&fixture, &control, 1).await;
    assert_eq!(fixture.gate.reads(1), reads);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert!(matches!(
        about(&control, 1).await[..],
        [Condition::GateHeld { overdue: true, .. }]
    ));

    let observation = observe(&control).await;
    let disposed = dispose(&control, picked(&observation, env(1))).await;
    assert_eq!(disposed, Ok(DestroyOutcomeTag::Confirmed));
}

// T38(a), T38(c), T38(e), T38(p)
// Given: long unused environments: awake with a clear gate, awake with a gate that cannot be
// read, and asleep
// When: the first list is applied
// Then: the awake ones have their gate read once and are destroyed, the asleep one without
// a read, and none is put to sleep
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_environment_is_destroyed_after_a_read_when_it_is_awake() {
    let fixture = Fixture::new();
    expired(&fixture, 1, false).await;
    expired(&fixture, 2, false).await;
    expired(&fixture, 3, true).await;
    fixture
        .gate
        .set(2, GateRead::Failed(GateFailure::Transport));
    let control = fixture.open().await;

    control.destroys_settled(3).await;

    for lane in [1, 2, 3] {
        assert_eq!(fixture.destroy_outcomes(lane), ["confirmed"], "lane {lane}");
    }
    assert_eq!([1, 2, 3].map(|lane| fixture.gate.reads(lane)), [1, 1, 0]);
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
}

// T38(b)
// Given: a long unused awake environment whose gate holds in one of each way
// When: the first list is applied
// Then: its gate is read and nothing is destroyed
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_read_before_the_destroy_keeps_the_environment() {
    let holds = [
        running(),
        held_by("c", HeldState::Unsettled),
        held_by("c", HeldState::Unstated),
        GateRead::Unreadable,
        GateRead::Missing,
        GateRead::InvalidHolder,
    ];
    for read in holds {
        let fixture = Fixture::new();
        expired(&fixture, 1, false).await;
        fixture.gate.set(1, read.clone());
        let control = fixture.open().await;
        control.events_when(|events| events.answers == 1).await;

        never_destroyed(&fixture, &control, 1).await;
        assert_eq!(about(&control, 1).await.len(), 1, "{read:?}");
    }
}

// T38(d)
// Given: a long unused asleep environment with a saved hold
// When: a long time passes
// Then: nothing is read, woken or destroyed
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_hold_of_an_asleep_environment_is_left_alone() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.save_use(1, before_start(8 * DAY), Some(hold(before_start(9 * DAY))));
    let control = fixture.open().await;

    never_destroyed(&fixture, &control, 1).await;
    assert_eq!(fixture.gate.reads(1), 0);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
}

// T38(f), T38(g)
// Given: a long unused environment that is gone, and one whose list fails
// When: the actor reconciles
// Then: the first is ended as absent, and nothing is sent for either
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_destroyed_without_a_list_that_shows_it() {
    let fixture = Fixture::new();
    expired(&fixture, 1, false).await;
    fixture.local.destroy(&id(1)).await.unwrap();
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;
    assert_eq!(fixture.rows("cloud_env_ends"), 1);

    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    fixture.provider.fail(Op::List);
    let control = fixture.open().await;
    never_destroyed(&fixture, &control, 1).await;
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
}

// T38(s)
// Given: the read before a destroy in flight
// When: a lease is taken and dropped, and the read times out only once the environment is due
// again, counted from the drop
// Then: nothing is recorded
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_from_before_a_use_records_no_destroy() {
    let fixture = Fixture::new();
    expired(&fixture, 1, false).await;
    let read = fixture.gate.hold(1);
    let control = fixture.open().await;
    read.entered.await.unwrap();
    drop(lease(&control, 1).await.unwrap());
    // Neither a hold nor the time keeps the destroy: only the fence of the read tells the use.
    fixture.clock.advance(THRESHOLD);
    control.events_when(|events| events.answers == 1).await;

    assert_eq!(fixture.destroys_of(1), 0);
}

// T38(h)
// Given: the read before a destroy in flight
// When: a lease is taken and dropped before it answers free, or a hold is noted before it
// fails
// Then: nothing is recorded
#[tokio::test(flavor = "multi_thread")]
async fn a_change_during_the_read_stops_the_destroy() {
    let fixture = Fixture::new();
    expired(&fixture, 1, false).await;
    let read = fixture.gate.hold(1);
    let control = fixture.open().await;
    read.entered.await.unwrap();
    drop(lease(&control, 1).await.unwrap());
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.destroys_of(1), 0);

    let fixture = Fixture::new();
    expired(&fixture, 1, false).await;
    let read = fixture.gate.hold(1);
    let control = fixture.open().await;
    read.entered.await.unwrap();
    fixture.leases.note_gate(&thread(1), 1, running());
    read.answer
        .send(GateRead::Failed(GateFailure::Transport))
        .unwrap();
    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.destroys_of(1), 0);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
}

// T38(i)
// Given: long unused environments that a list shows neither awake nor asleep
// When: a later list shows one awake and one asleep
// Then: nothing happens before, then the first is read and destroyed and the second destroyed
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_state_is_waited_out() {
    for unknown in [EnvState::Transitioning, EnvState::Failed, EnvState::Unknown] {
        let fixture = Fixture::new();
        expired(&fixture, 1, false).await;
        expired(&fixture, 2, true).await;
        fixture.provider.list_as(1, Some(unknown));
        fixture.provider.list_as(2, Some(unknown));
        let control = fixture.open().await;
        fixture.clock.advance(secs(3600));
        assert_eq!(answered(&control).await.probes, 0, "{unknown:?}");
        assert_eq!(fixture.rows("cloud_destroy_ops"), 0, "{unknown:?}");

        fixture.provider.list_as(1, None);
        fixture.provider.list_as(2, None);
        control.reconcile().await.unwrap();
        control.destroys_settled(2).await;
        assert_eq!(
            (fixture.gate.reads(1), fixture.gate.reads(2)),
            (1, 0),
            "{unknown:?}"
        );
    }
}

// T38(j)
// Given: an environment a second before its deadline
// When: a person's sleep of it is not sent or has an unknown outcome
// Then: nothing is destroyed while it is not known whether it is awake
#[tokio::test(flavor = "multi_thread")]
async fn a_sleep_without_an_effect_holds_the_destroy() {
    for error in [
        CloudError::Unreachable { op: Op::Sleep },
        CloudError::OutcomeUnknown { op: Op::Sleep },
    ] {
        let fixture = Fixture::new();
        fixture.own(1).await;
        fixture.gate.set(1, GateRead::Failed(GateFailure::Other));
        let control = fixture.open().await;
        fixture.clock.advance_to(THRESHOLD - secs(1));
        answered(&control).await;
        fixture.provider.inject(Op::Sleep, When::Before, error);
        assert!(matches!(
            control.sleep(thread(1)).await,
            Ok(OpResult::NoOp(NoOpCause::Unsent) | OpResult::Unknown)
        ));

        never_destroyed(&fixture, &control, 1).await;
    }
}

// T38(k)
// Given: an environment that was put to sleep for being unused
// When: its deadline passes
// Then: it is destroyed without another list
#[tokio::test(flavor = "multi_thread")]
async fn an_environment_put_to_sleep_is_destroyed_without_another_list() {
    let (fixture, control) = owning(&[1]).await;
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.slept == 1).await;
    let lists = fixture.provider.count(Op::List);

    fixture.clock.advance_to(THRESHOLD);
    control.destroys_settled(1).await;

    assert_eq!(fixture.provider.count(Op::List), lists);
    assert_eq!(fixture.destroys_of(1), 1);
}

// T38(l)
// Given: the read before a destroy in flight
// When: the environment leaves and reaches the awake state again before it answers free
// Then: nothing is read or destroyed for 120 seconds, and then it is
#[tokio::test(flavor = "multi_thread")]
async fn a_void_answer_before_a_destroy_waits_120_seconds() {
    let fixture = Fixture::new();
    expired(&fixture, 1, false).await;
    let read = fixture.gate.hold(1);
    let control = fixture.open().await;
    read.entered.await.unwrap();
    fixture.provider.list_as(1, Some(EnvState::Transitioning));
    control.reconcile().await.unwrap();
    fixture.provider.list_as(1, None);
    control.reconcile().await.unwrap();
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 1).await;
    assert_eq!(fixture.destroys_of(1), 0);

    fixture.clock.advance_to(secs(120) - NANO);
    assert_eq!(answered(&control).await.probes, 1);
    assert_eq!(fixture.destroys_of(1), 0);
    // Nothing is due meanwhile: only the requests take the actor up.
    let before = quiet(&control).await;
    let after = quiet(&control).await;
    assert_eq!(after.steps, before.steps + 1);
    fixture.clock.advance_to(secs(120));
    control.destroys_settled(1).await;
    assert_eq!(fixture.gate.reads(1), 2);
}

// T38(m)
// Given: a destroy that was just recorded
// When: a hold is noted before it is sent
// Then: it is not sent, the lane is ended all the same and that is shown
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_noted_during_the_record_withholds_the_destroy() {
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    let (recorded, release) = fixture.sync.pause_host_destroy_record();
    // Not `open`: the actor is held at the record, maybe before it takes up any request.
    let control = fixture.spawn(8);
    recorded.await.unwrap();
    fixture.leases.note_gate(&thread(1), 1, running());
    release.send(()).unwrap();
    control
        .events_when(|events| events.idle_destroys == 1)
        .await;

    assert_eq!(fixture.destroys_of(1), 1);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(
        kept(&control, 1).await,
        [Condition::IdleDestroyWithheld {
            thread: ThreadKey(thread(1)),
            incarnation: 1,
            env: env(1),
            op_id: fixture.destroy_op(1),
            cause: Withheld::Hold,
        }]
    );
    assert_eq!(lease(&control, 1).await.err(), Some(ControlRefusal::Ended));
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
}

// T38(n)
// Given: a destroy that was just recorded
// When: the actor is stopped before it is sent
// Then: it is not sent, now or by a new process, and a person may dispose of the environment
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_the_record_sends_nothing_ever() {
    let mut fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    let (recorded, release) = fixture.sync.pause_host_destroy_record();
    // Not `open`, as above.
    let control = fixture.spawn(8);
    recorded.await.unwrap();
    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    release.send(()).unwrap();
    stopping.await;
    assert_eq!(fixture.provider.count(Op::Destroy), 0);

    fixture.new_process();
    let control = fixture.open().await;
    fixture.clock.advance(2 * THRESHOLD);
    answered(&control).await;
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyRecorded
    );
    assert_eq!(lease(&control, 1).await.err(), Some(ControlRefusal::Ended));
    let observation = observe(&control).await;
    let disposed = dispose(&control, picked(&observation, env(1))).await;
    assert_eq!(disposed, Ok(DestroyOutcomeTag::Confirmed));
}

// T38(q)
// Given: an awake environment due to be put to sleep and destroyed at the same time
// When: that time comes
// Then: its gate is read once and it is destroyed, not put to sleep
#[tokio::test(flavor = "multi_thread")]
async fn a_destroy_goes_before_a_sleep_due_at_the_same_time() {
    let fixture = Fixture::new();
    due_at(&fixture, 1, secs(120)).await;
    let control = fixture.open().await;

    fixture.clock.advance_to(secs(120));
    control.destroys_settled(1).await;

    assert_eq!(fixture.gate.reads(1), 1);
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}

// T38(r), R3
// Given: a gate that cannot be read, due again at the same time as the destroy
// When: a hold is noted while it is read before the destroy, and it answers free
// Then: neither is due again at once, nor 120 seconds later; the gate is read 5 minutes later
#[tokio::test(flavor = "multi_thread")]
async fn a_void_answer_before_a_destroy_uses_up_the_retry_of_its_gate() {
    let fixture = Fixture::new();
    due_at(&fixture, 1, secs(420)).await;
    fixture.gate.set(1, GateRead::Failed(GateFailure::Other));
    let control = fixture.open().await;
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 1).await;

    let read = fixture.gate.hold(1);
    fixture.clock.advance_to(secs(420));
    read.entered.await.unwrap();
    fixture.leases.note_gate(&thread(1), 1, running());
    read.answer.send(GateRead::Free).unwrap();
    control.events_when(|events| events.answers == 2).await;
    let gate = fixture.leases.state(&thread(1), 1).unwrap().gate;
    assert_eq!(gate.reprobe_at, Some(secs(720)));

    for at in [secs(420), secs(540), secs(720) - NANO] {
        fixture.clock.advance_to(at);
        assert_eq!(answered(&control).await.probes, 2, "at {at:?}");
    }
    fixture.gate.set(1, running());
    fixture.clock.advance_to(secs(720));
    control.events_when(|events| events.answers == 3).await;
    assert_eq!(fixture.destroys_of(1), 0);
}

// T39, L-6
// Given: a destroy that was sent and whose record is then lost
// When: a new process sees an old listing of the environment
// Then: a second destroy is recorded under its own ID and finds nothing, each is committed
// before it is sent, and neither is sent again after a restart with its record
#[tokio::test(flavor = "multi_thread")]
async fn a_destroy_sent_again_after_a_lost_record_finds_nothing() {
    let mut fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    let (probe, control) = open_checked(&fixture).await;
    control.destroys_settled(1).await;
    assert_eq!(probe.checked(), (1, vec![]));
    let first = fixture.destroy_op(1);
    control.stop().await;

    fixture.new_process();
    let control = fixture.open().await;
    never_destroyed_again(&fixture, &control, 1).await;
    control.stop().await;
    fixture.lose("cloud_destroy_outcomes");
    fixture.lose("cloud_destroy_ops");

    fixture.new_process();
    fixture.provider.ghost_next_list(1, EnvState::Asleep);
    let (probe, control) = open_checked(&fixture).await;
    control.destroys_settled(1).await;
    assert_eq!(probe.checked(), (1, vec![]));
    assert_eq!(fixture.destroy_outcomes(1), ["not_found"]);
    assert_ne!(fixture.destroy_op(1), first);
    assert_eq!(fixture.provider.count(Op::Destroy), 2);
    control.stop().await;

    fixture.new_process();
    let control = fixture.open().await;
    never_destroyed_again(&fixture, &control, 2).await;
}

/// No call beyond the `sent` ones is made, however long it takes.
async fn never_destroyed_again(fixture: &Fixture, control: &CloudControl, sent: usize) {
    fixture.clock.advance(2 * THRESHOLD);
    answered(control).await;
    control.reconcile().await.unwrap();
    assert_eq!(fixture.provider.count(Op::Destroy), sent);
}

// T40(a)
// Given: long unused environments, asleep and awake, whose destroy the storage cannot record
// When: the storage is well again and the actor reconciles, well before a sleep is due
// Then: nothing is sent or changed before, and then each is recorded and sent once
#[tokio::test(flavor = "multi_thread")]
async fn a_destroy_that_cannot_be_recorded_waits_for_a_reconcile() {
    for asleep in [true, false] {
        let fixture = Fixture::new();
        expired(&fixture, 1, asleep).await;
        let failing = fixture.fail_inserts("cloud_destroy_ops");
        // Not `open`: a reconcile taken up after the failed record would try it again.
        let control = fixture.spawn(8);
        control
            .events_when(|events| events.idle_destroys == 1)
            .await;

        assert_eq!(fixture.provider.count(Op::Destroy), 0);
        assert_eq!(
            kept(&control, 1).await,
            [Condition::IdleDestroyUnrecorded {
                thread: ThreadKey(thread(1)),
                incarnation: 1,
                env: env(1),
            }]
        );
        let snapshot = control.snapshot().await.unwrap();
        assert_eq!(state(&snapshot, 1), Ownership::Owned);
        assert_eq!(fixture.retired.calls(), []);
        if asleep {
            assert_eq!(
                lease(&control, 1).await.err(),
                Some(ControlRefusal::NotAwake)
            );
            fixture.clock.advance(secs(36_000));
            assert_eq!(answered(&control).await.idle_destroys, 1);
        }

        drop(failing);
        // The read of an awake environment answers after the reconcile that started it.
        let read = (!asleep).then(|| fixture.gate.hold(1));
        control.reconcile().await.unwrap();
        if let Some(read) = read {
            assert_eq!(fixture.destroys_of(1), 0);
            read.entered.await.unwrap();
            read.answer.send(GateRead::Free).unwrap();
        }
        control.destroys_settled(1).await;
        assert_eq!(fixture.destroys_of(1), 1, "asleep: {asleep}");
        assert_eq!(fixture.provider.count(Op::Destroy), 1);
        assert_eq!(fixture.provider.count(Op::Sleep), 0);
        assert_eq!(kept(&control, 1).await, []);
    }
}

// T40(b)
// Given: an awake environment whose destroy the storage cannot record
// When: it is used again and the storage is well
// Then: no destroy waits any more, and it is put to sleep 120 seconds after the use
#[tokio::test(flavor = "multi_thread")]
async fn a_use_ends_the_wait_for_a_destroy() {
    let fixture = Fixture::new();
    expired(&fixture, 1, false).await;
    let failing = fixture.fail_inserts("cloud_destroy_ops");
    // Not `open`, as above.
    let control = fixture.spawn(8);
    control
        .events_when(|events| events.idle_destroys == 1)
        .await;

    let held = lease(&control, 1).await.unwrap();
    assert_eq!(kept(&control, 1).await, []);
    drop(held);
    drop(failing);
    control.reconcile().await.unwrap();
    assert_eq!(fixture.destroys_of(1), 0);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);

    fixture.clock.advance_to(secs(120) - NANO);
    assert_eq!(answered(&control).await.probes, 1);
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.slept == 1).await;
}

// T40(c)
// Given: an environment whose deadline comes while the ledger cannot or will not record it
// When: a later restore exists, the storage is closed or the binding is gone
// Then: the actor halts for the first two and quarantines the environment for the third
#[tokio::test(flavor = "multi_thread")]
async fn a_record_the_ledger_refuses_sends_no_destroy() {
    for cause in [HaltCause::StaleEpoch, HaltCause::StorageClosed] {
        let mut fixture = Fixture::new();
        due_at(&fixture, 1, secs(10)).await;
        let control = fixture.open().await;
        if cause == HaltCause::StaleEpoch {
            fixture.store.begin_cloud_restore(1).unwrap().unwrap();
        } else {
            fixture.close_storage();
        }
        fixture.clock.advance_to(secs(10));
        control.events_when(|events| events.answers == 1).await;

        let gate = control.snapshot().await.unwrap().gate;
        assert_eq!(gate, Gate::Halted(cause));
        assert_eq!(fixture.provider.count(Op::Destroy), 0);
    }

    let fixture = Fixture::new();
    due_at(&fixture, 1, secs(10)).await;
    let control = fixture.open().await;
    fixture.plant("cloud_environments", "DELETE FROM cloud_environments");
    fixture.clock.advance_to(secs(10));
    control
        .events_when(|events| events.idle_destroys == 1)
        .await;

    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), Ownership::Quarantined);
    assert!(snapshot.conditions.contains(&Condition::WriteRefused {
        thread: ThreadKey(thread(1)),
        incarnation: 1,
        env: env(1),
    }));
}

// T43
// Given: a record that cannot be read but names its lane, a sound one, a lane without a
// record and a record that names nothing
// When: the actor restores them and time passes
// Then: the first is never saved or destroyed, the others are destroyed at their own times,
// and what cannot be read is shown
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_record_keeps_only_its_own_environment() {
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    expired(&fixture, 2, true).await;
    fixture.own_asleep(3).await;
    fixture.plant(
        "cloud_env_uses",
        "UPDATE cloud_env_uses SET basis='bad' WHERE thread_id='thread-1'",
    );
    fixture.plant(
        "cloud_env_uses",
        "INSERT INTO cloud_env_uses(thread_id,incarnation,provider,env_name,last_used_at_ns,\
         basis,epoch) VALUES (x'00',1,'nope','BAD',1,'use',1)",
    );
    let control = fixture.open().await;
    control.destroys_settled(1).await;
    assert_eq!([1, 2, 3].map(|lane| fixture.destroys_of(lane)), [0, 1, 0]);
    assert_eq!(fixture.saved(3).unwrap().basis, UseBasis::Restore);

    let unreadable = |thread_id: Option<String>, provider, env_name: Option<String>| {
        Condition::UnreadableOwnershipRow {
            table: "cloud_env_uses",
            thread_id,
            provider,
            env_name,
            op_id: None,
        }
    };
    let conditions = control.snapshot().await.unwrap().conditions;
    for shown in [
        unreadable(Some(thread(1)), Some(ProviderTag::Local), Some(name(1))),
        unreadable(None, None, None),
    ] {
        assert!(conditions.contains(&shown), "{shown:?}");
    }
    assert_eq!(
        kept(&control, 1).await,
        [Condition::UseRecordUnreadable {
            thread: ThreadKey(thread(1)),
            incarnation: 1,
            env: env(1),
        }]
    );
    assert_eq!(kept(&control, 3).await, []);

    fixture.clock.advance_to(THRESHOLD - NANO);
    answered(&control).await;
    assert_eq!(fixture.destroys_of(3), 0);
    fixture.clock.advance_to(THRESHOLD);
    control.destroys_settled(2).await;
    assert_eq!(fixture.destroys_of(3), 1);
    never_destroyed(&fixture, &control, 1).await;
    assert_eq!(
        fixture.rows("cloud_env_uses WHERE thread_id='thread-1' AND basis='bad'"),
        1
    );
}

// K-4a-ii-8
// Given: a long unused environment whose readable record names another environment
// When: the actor restores it and time passes
// Then: it is shown, never destroyed, and the record is left as it is
#[tokio::test(flavor = "multi_thread")]
async fn a_record_of_another_environment_keeps_its_environment() {
    let fixture = Fixture::new();
    expired(&fixture, 1, true).await;
    let other = name(2);
    fixture.plant(
        "cloud_env_uses",
        &format!("UPDATE cloud_env_uses SET env_name='{other}'"),
    );
    let control = fixture.open().await;

    never_destroyed(&fixture, &control, 1).await;
    assert_eq!(
        kept(&control, 1).await,
        [Condition::UseRecordUnreadable {
            thread: ThreadKey(thread(1)),
            incarnation: 1,
            env: env(1),
        }]
    );
    let record = fixture.saved(1).unwrap();
    assert_eq!(
        (record.env_name, record.last_used_at_ns),
        (other, before_start(8 * DAY))
    );
}

// T45
// Given: a hold of 30 days ago and a process whose clock just started
// When: it restores it, and the gate of the environment is then read before its destroy
// Then: the hold is as old as the record says and is not written again, and the actor does
// not spin
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_hold_older_than_the_process_keeps_its_age() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let since = before_start(30 * DAY);
    fixture.save_use(1, before_start(30 * DAY), Some(hold(since)));
    let control = fixture.open().await;
    assert_eq!(fixture.clock.instant(), Duration::ZERO);

    assert!(matches!(
        about(&control, 1).await[..],
        [Condition::GateHeld { held_for, overdue: true, .. }] if held_for == 30 * DAY
    ));
    assert_eq!(control.events().saves, 0);
    assert_eq!(fixture.saved(1).unwrap().hold, Some(hold(since)));

    let before = quiet(&control).await;
    let after = quiet(&control).await;
    assert_eq!((after.steps, after.probes), (before.steps + 1, 0));
}
