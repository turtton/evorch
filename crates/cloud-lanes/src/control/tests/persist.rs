//! The use records: when they are written, what a restart keeps of them and what waits for
//! them (T30, T31, T41, T44 and T46 to T48).
//!
//! The clock moves only when a scenario moves it, and every wait is for an event of the actor
//! or of a double.

use std::pin::pin;

use cloud::{EnvState, Op};
use storage::cloud_ledger::{EnvUse, HoldKind, SavedHold, UseBasis};

use super::support::*;
use crate::cap::ThreadKey;
use crate::control::Condition;
use crate::control::actor::{CloudControl, ControlRefusal, Gate, HaltCause, WakeStep};
use crate::control::clock::Clock as _;
use crate::control::gate::{GateFailure, GateRead, HeldState};

const NANO: std::time::Duration = std::time::Duration::from_nanos(1);
const STORAGE: ControlRefusal = ControlRefusal::Storage;

fn running() -> GateRead {
    held_by("call-1", HeldState::Running)
}

fn hold(call: &str, since_ns: i64) -> SavedHold {
    SavedHold {
        kind: HoldKind::Unfinished,
        call_id: Some(call.to_owned()),
        since_ns,
    }
}

fn row(fixture: &Fixture, lane: u32) -> EnvUse {
    fixture.saved(lane).expect("no readable use record")
}

fn used_at(fixture: &Fixture, lane: u32) -> i64 {
    row(fixture, lane).last_used_at_ns
}

/// An actor whose environments stay awake: their gates cannot be read, which holds nothing
/// that is saved.
async fn awake(lanes: &[u32]) -> (Fixture, CloudControl) {
    let fixture = Fixture::new();
    for lane in lanes {
        fixture.own(*lane).await;
        fixture
            .gate
            .set(*lane, GateRead::Failed(GateFailure::Other));
    }
    let control = fixture.open().await;
    (fixture, control)
}

/// No destroy of the lane up to just before `at`, and one from then on.
async fn destroyed_exactly_at(
    fixture: &Fixture,
    control: &CloudControl,
    lane: u32,
    at: std::time::Duration,
) {
    fixture.clock.advance_to(at - NANO);
    answered(control).await;
    assert_eq!(fixture.destroys_of(lane), 0, "destroyed early");
    fixture.clock.advance_to(at);
    control.destroys_settled(1).await;
    assert_eq!(fixture.destroys_of(lane), 1);
}

// T30(a)
// Given: a lease that outlives its actor
// When: it is dropped while there is no actor
// Then: the next actor saves the time of the drop at its restore
#[tokio::test(flavor = "multi_thread")]
async fn a_drop_without_an_actor_is_saved_at_the_restore() {
    let (fixture, control) = owning(&[1]).await;
    let held = lease(&control, 1).await.unwrap();
    control.stop().await;
    fixture.clock.advance_to(secs(100));
    drop(held);
    fixture.clock.advance_to(secs(200));

    let control = fixture.open().await;

    assert_eq!(used_at(&fixture, 1), wall(secs(100)));
    assert_eq!(control.events().saves_at_first_list, Some(1));
}

// T30(b)
// Given: a lease held while the actor is replaced every 9 minutes
// When: it is dropped after 90 minutes and the process ends
// Then: each actor wrote as it stopped and started, and the record has the time of the drop
#[tokio::test(flavor = "multi_thread")]
async fn a_held_lease_is_saved_by_every_actor() {
    let (mut fixture, mut control) = owning(&[1]).await;
    let held = lease(&control, 1).await.unwrap();
    for swap in 1..=3 {
        let now = secs(540 * swap);
        fixture.clock.advance_to(now);
        control.stop().await;
        assert_eq!(used_at(&fixture, 1), wall(now), "at the stop");
        control = fixture.open().await;
        assert_eq!(control.events().saves, 1, "at the restore");
    }
    fixture.clock.advance_to(secs(5400));
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(5400)));
    fixture.clock.advance_to(secs(5460));
    drop(held);
    control.stop().await;
    assert_eq!(used_at(&fixture, 1), wall(secs(5460)));

    fixture.new_process();
    let _control = fixture.open().await;
    assert_eq!(used_at(&fixture, 1), wall(secs(5460)));
}

// T30(c)
// Given: a hold noted while there is no actor
// When: the next actor restores
// Then: it saves the hold and leaves the time of the use and its basis
#[tokio::test(flavor = "multi_thread")]
async fn a_note_without_an_actor_is_saved_at_the_restore() {
    let (fixture, control) = owning(&[1]).await;
    control.stop().await;
    fixture.clock.advance_to(secs(100));
    fixture.leases.note_gate(&thread(1), 1, running());
    fixture.clock.advance_to(secs(200));

    let _control = fixture.open().await;

    let row = row(&fixture, 1);
    assert_eq!(row.hold, Some(hold("call-1", wall(secs(100)))));
    assert_eq!(
        (row.last_used_at_ns, row.basis),
        (wall(secs(0)), UseBasis::Restore)
    );
}

// T30(d)
// Given: a hold on an environment with no use and no record
// When: the next actor restores
// Then: the record is written with the time of the restore, as such, and the hold
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_record_with_a_hold_has_the_time_of_the_restore() {
    let (fixture, control) = owning(&[1]).await;
    control.stop().await;
    fixture.lose("cloud_env_uses");
    fixture.clock.advance_to(secs(100));
    fixture.leases.note_gate(&thread(1), 1, running());
    fixture.clock.advance_to(secs(200));

    let _control = fixture.open().await;

    let row = row(&fixture, 1);
    assert_eq!(row.hold, Some(hold("call-1", wall(secs(100)))));
    assert_eq!(
        (row.last_used_at_ns, row.basis),
        (wall(secs(200)), UseBasis::Restore)
    );
}

// T30(e)
// Given: an environment without a record and a lane without an environment
// When: the first is restored, the second created, and a lease on the first held and dropped
// Then: the restore and the create write at once, and a use 10 minutes after the record
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_a_create_and_a_use_that_goes_on_are_saved() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.bind(2, storage::cloud_ledger::ProviderTag::Local);
    fixture.names.push(name(2));
    for lane in [1, 2] {
        fixture.gate.set(lane, GateRead::Failed(GateFailure::Other));
    }
    let control = fixture.open().await;
    assert_eq!(used_at(&fixture, 1), wall(secs(0)));
    assert_eq!(row(&fixture, 1).basis, UseBasis::Restore);

    fixture.clock.advance_to(secs(50));
    assert_eq!(
        control.open(thread(2)).await,
        opened(Some(AWAKE), WakeStep::NotNeeded)
    );
    settled(&control).await;
    let created = row(&fixture, 2);
    assert_eq!(
        (created.last_used_at_ns, created.basis),
        (wall(secs(50)), UseBasis::Use)
    );

    fixture.clock.advance_to(secs(100));
    let held = lease(&control, 1).await.unwrap();
    fixture.clock.advance_to(secs(600) - NANO);
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(0)));
    fixture.clock.advance_to(secs(600));
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(600)));

    fixture.clock.advance_to(secs(650));
    drop(held);
    fixture.clock.advance_to(secs(1200) - NANO);
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(600)));
    fixture.clock.advance_to(secs(1200));
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(650)));
}

// T30(f1)
// Given: a record saved 9 minutes before the actor is replaced without a lease
// When: the first lease of the new actor is granted and dropped
// Then: it writes nothing, and the drop is saved 10 minutes after the record
#[tokio::test(flavor = "multi_thread")]
async fn a_new_actor_saves_within_10_minutes_of_the_record() {
    let (fixture, control) = awake(&[1]).await;
    fixture.clock.advance_to(secs(700));
    drop(lease(&control, 1).await.unwrap());
    assert_eq!(used_at(&fixture, 1), wall(secs(700)));
    fixture.clock.advance_to(secs(1240));
    control.stop().await;

    let control = fixture.open().await;
    let held = lease(&control, 1).await.unwrap();
    assert_eq!(control.events().saves, 0);
    drop(held);

    fixture.clock.advance_to(secs(1300) - NANO);
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(700)));
    fixture.clock.advance_to(secs(1300));
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(1240)));
}

// T30(f2)
// Given: a lease held across a new actor whose first list is held
// When: 10 minutes pass after the record of its restore
// Then: it saves the use while it still waits for the list
#[tokio::test(flavor = "multi_thread")]
async fn a_use_is_saved_before_the_first_list() {
    let (fixture, control) = owning(&[1]).await;
    let held = lease(&control, 1).await.unwrap();
    fixture.clock.advance_to(secs(100));
    control.stop().await;
    let list = fixture.provider.hold(Op::List, At::BeforeInner);
    let control = fixture.spawn(8);
    list.entered.await.unwrap();
    assert_eq!(
        lease(&control, 1).await.err(),
        Some(ControlRefusal::NotReady)
    );
    assert_eq!(used_at(&fixture, 1), wall(secs(100)));

    fixture.clock.advance_to(secs(700) - NANO);
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(100)));
    fixture.clock.advance_to(secs(700));
    settled(&control).await;
    assert_eq!(used_at(&fixture, 1), wall(secs(700)));
    assert_eq!(control.snapshot().await.unwrap().gate, Gate::AwaitingList);
    list.release.send(()).unwrap();
    drop(held);
}

// T31(a)
// Given: a running actor and a wall clock set 10 days ahead or back
// When: the environment is used long after its record, and the process ends
// Then: the next process destroys it no earlier than 7 days and the margin after that use
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_wall_clock_never_destroys_early() {
    for ahead in [true, false] {
        let (mut fixture, control) = awake(&[1]).await;
        let jump = i64::try_from((10 * DAY).as_nanos()).unwrap();
        let set = if ahead { jump } else { -jump };
        fixture.clock.set_wall(EPOCH_NS + set);
        fixture.clock.advance_to(secs(660));
        drop(lease(&control, 1).await.unwrap());
        // A time saved is the later of the wall clock and what the process counted.
        assert_eq!(used_at(&fixture, 1), wall(secs(660)) + set.max(0));
        control.stop().await;

        fixture.new_process();
        let control = fixture.open().await;
        fixture.clock.advance_to(secs(660) + THRESHOLD - NANO);
        answered(&control).await;
        assert_eq!(fixture.destroys_of(1), 0, "ahead: {ahead}");
    }
}

// T31(b)
// Given: a record of a minute ago and a wall clock then set 10 days ahead
// When: the environment is used and the process ends
// Then: the record has the jump, and the next process counts from it
#[tokio::test(flavor = "multi_thread")]
async fn a_jump_after_a_save_is_saved_by_the_next_lease() {
    let (mut fixture, control) = awake(&[1]).await;
    fixture.clock.advance_to(secs(660));
    drop(lease(&control, 1).await.unwrap());
    fixture.clock.advance_to(secs(720));
    let jump = i64::try_from((10 * DAY).as_nanos()).unwrap();
    fixture.clock.set_wall(wall(secs(720)) + jump);
    drop(lease(&control, 1).await.unwrap());
    assert_eq!(used_at(&fixture, 1), wall(secs(720)) + jump);
    control.stop().await;

    fixture.new_process();
    let control = fixture.open().await;
    destroyed_exactly_at(&fixture, &control, 1, secs(720) + THRESHOLD).await;
}

// T31(c)
// Given: an unused environment and a wall clock set 10 days back
// When: time passes
// Then: it is destroyed 7 days and the margin after its record all the same
#[tokio::test(flavor = "multi_thread")]
async fn a_wall_clock_set_back_does_not_move_the_deadline_of_the_process() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.clock.set_wall(before_start(10 * DAY));
    destroyed_exactly_at(&fixture, &control, 1, THRESHOLD).await;
}

// T31(e), N1
// Given: a saved use, then a use across a wall clock set 10 days ahead
// When: the actor is stopped before the periodic save, after the drop or while the lease is held
// Then: the stop saves the use with the jump
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_saves_a_use_across_a_jump() {
    for drop_first in [true, false] {
        let (mut fixture, control) = awake(&[1]).await;
        fixture.clock.advance_to(secs(660));
        let held = lease(&control, 1).await.unwrap();
        assert_eq!(used_at(&fixture, 1), wall(secs(660)));
        fixture.clock.advance_to(secs(720));
        let jump = i64::try_from((10 * DAY).as_nanos()).unwrap();
        fixture.clock.set_wall(wall(secs(720)) + jump);
        fixture.clock.advance_to(secs(780));
        let mut held = Some(held);
        if drop_first {
            held = None;
        }
        control.stop().await;
        assert_eq!(
            used_at(&fixture, 1),
            wall(secs(780)) + jump,
            "dropped first: {drop_first}"
        );
        drop(held);

        fixture.new_process();
        let control = fixture.open().await;
        destroyed_exactly_at(&fixture, &control, 1, secs(780) + THRESHOLD).await;
    }
}

// T41
// Given: an old record whose updates the storage fails
// When: leases are asked for again and again, and a gate is noted
// Then: one write, each lease refused, the next write 60 seconds later, and all is well once
// the storage is
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_write_is_retried_after_60_seconds_and_refuses_leases() {
    let (fixture, control) = awake(&[1]).await;
    fixture.clock.advance_to(secs(700));
    let saves = settled(&control).await.saves;
    let failing = fixture.fail_updates("cloud_env_uses");
    for turn in 0..5 {
        fixture.clock.advance_to(secs(700 + 5 * turn));
        assert_eq!(lease(&control, 1).await.err(), Some(STORAGE), "{turn}");
    }
    assert_eq!(settled(&control).await.saves, saves + 1);
    let pending = |pending_for| Condition::UseRecordPending {
        thread: ThreadKey(thread(1)),
        incarnation: 1,
        env: env(1),
        pending_for,
    };
    assert_eq!(kept(&control, 1).await, [pending(secs(20))]);
    // Neither a hold nor a use is written while the retry waits.
    fixture.leases.note_gate(&thread(1), 1, running());
    assert_eq!(settled(&control).await.saves, saves + 1);

    fixture.clock.advance_to(secs(760) - NANO);
    assert_eq!(settled(&control).await.saves, saves + 1);
    fixture.clock.advance_to(secs(760));
    assert_eq!(settled(&control).await.saves, saves + 2);
    assert_eq!(kept(&control, 1).await, [pending(secs(60))]);

    drop(failing);
    fixture.clock.advance_to(secs(820));
    assert_eq!(settled(&control).await.saves, saves + 3);
    assert_eq!(kept(&control, 1).await, []);
    assert!(lease(&control, 1).await.is_ok());
    assert_eq!(control.events().saves, saves + 4);
}

// T41
// Given: a fresh record, and a hold whose write the storage fails
// When: a lease is asked for
// Then: it is granted without another write
#[tokio::test(flavor = "multi_thread")]
async fn a_pending_write_does_not_refuse_a_lease_on_a_fresh_record() {
    let (fixture, control) = owning(&[1]).await;
    let _failing = fixture.fail_updates("cloud_env_uses");
    fixture.leases.note_gate(&thread(1), 1, running());
    let saves = settled(&control).await.saves;
    assert!(matches!(
        kept(&control, 1).await[..],
        [Condition::UseRecordPending { .. }]
    ));

    assert!(lease(&control, 1).await.is_ok());
    assert_eq!(control.events().saves, saves);
}

// T44(a), T44(b)
// Given: an awake environment and its record
// When: a lease is asked for just under 10 minutes after it, and then 10 minutes after it
// Then: the first writes nothing, the second saves under the epoch of the actor and then grants
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_saves_a_record_of_10_minutes_ago_first() {
    let (fixture, control) = awake(&[1]).await;
    let saves = settled(&control).await.saves;
    fixture.clock.advance_to(secs(600) - NANO);
    drop(lease(&control, 1).await.unwrap());
    assert_eq!(control.events().saves, saves);

    let (fixture, control) = awake(&[2]).await;
    let saves = settled(&control).await.saves;
    let restored = row(&fixture, 2).epoch;
    fixture.clock.advance_to(secs(600));
    let held = lease(&control, 2).await.unwrap();
    assert_eq!(control.events().saves, saves + 1);
    let saved = row(&fixture, 2);
    assert_eq!(
        (saved.last_used_at_ns, saved.basis),
        (wall(secs(600)), UseBasis::Use)
    );
    assert_eq!(saved.epoch, restored);
    assert!(saved.epoch > fixture.epoch());
    drop(held);
}

// T44(d)
// Given: an old record and a closed storage
// When: a lease is asked for
// Then: the actor halts and grants nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_storage_before_a_lease_halts() {
    let (mut fixture, control) = awake(&[1]).await;
    fixture.clock.advance_to(secs(600));
    answered(&control).await;
    fixture.close_storage();
    let halted = ControlRefusal::Halted(HaltCause::StorageClosed);
    assert_eq!(lease(&control, 1).await.err(), Some(halted));
    assert_eq!(fixture.leases.state(&thread(1), 1).unwrap().live, 0);
}

// T44(e)
// Given: a record that cannot be read
// When: a lease is asked for
// Then: it is granted and nothing is written
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_record_does_not_refuse_a_lease() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.save_use(1, before_start(8 * DAY), None);
    let unreadable = "UPDATE cloud_env_uses SET basis='bad'";
    fixture.plant("cloud_env_uses", unreadable);
    let control = fixture.open().await;

    assert!(lease(&control, 1).await.is_ok());
    assert_eq!(control.events().saves, 0);
}

// T44(f), V3-2
// Given: a record of 6 days ago and a write that is held
// When: a lease is asked for
// Then: it is not answered until the write is released, and the next process counts from it
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_waits_for_the_commit() {
    let mut fixture = Fixture::new();
    fixture.own(1).await;
    fixture.save_use(1, before_start(6 * DAY), None);
    let control = fixture.open().await;
    let (entered, release) = fixture.sync.pause_use_record();
    let leasing = tokio::spawn({
        let control = control.clone();
        async move { control.lease(thread(1), 1).await }
    });
    entered.await.unwrap();
    assert!(!leasing.is_finished());
    assert_eq!(used_at(&fixture, 1), before_start(6 * DAY));
    release.send(()).unwrap();
    drop(leasing.await.unwrap().unwrap());
    control.stop().await;

    fixture.new_process();
    let control = fixture.open().await;
    fixture.clock.advance_to(THRESHOLD - NANO);
    answered(&control).await;
    assert_eq!(fixture.destroys_of(1), 0);
}

// T44(g)
// Given: a lease waiting for its write
// When: the actor is stopped meanwhile
// Then: nothing is granted
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_the_write_grants_no_lease() {
    let (fixture, control) = awake(&[1]).await;
    fixture.clock.advance_to(secs(600));
    answered(&control).await;
    let (entered, release) = fixture.sync.pause_use_record();
    let leasing = tokio::spawn({
        let control = control.clone();
        async move { control.lease(thread(1), 1).await }
    });
    entered.await.unwrap();
    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    release.send(()).unwrap();

    stopping.await;
    assert_eq!(leasing.await.unwrap().err(), Some(ControlRefusal::Stopped));
    assert_eq!(fixture.leases.state(&thread(1), 1).unwrap().live, 0);
}

// T44(h)
// Given: an asleep environment with a record of 6 days ago
// When: it is woken and leased, and the process ends
// Then: the wake saves at once, the lease writes nothing and the next process counts from it
#[tokio::test(flavor = "multi_thread")]
async fn a_wake_is_saved_at_once() {
    let mut fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.save_use(1, before_start(6 * DAY), None);
    let control = fixture.open().await;
    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    let saves = settled(&control).await.saves;
    assert_eq!(used_at(&fixture, 1), wall(secs(0)));
    drop(lease(&control, 1).await.unwrap());
    assert_eq!(control.events().saves, saves);
    control.stop().await;

    fixture.new_process();
    let control = fixture.open().await;
    fixture.clock.advance_to(THRESHOLD - NANO);
    answered(&control).await;
    assert_eq!(fixture.destroys_of(1), 0);
}

// T44(h2), N2
// Given: a wake that took effect, its write held
// When: the actor is stopped
// Then: the wake is answered, the stop waits for the write, which was made in the step that
// took the wake, and the record has its time
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_does_not_overtake_the_write_of_a_wake() {
    let mut fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.save_use(1, before_start(6 * DAY), None);
    let control = fixture.open().await;
    fixture.clock.advance_to(secs(1000));
    let (entered, release) = fixture.sync.pause_use_record();

    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    entered.await.unwrap();
    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    assert_eq!(used_at(&fixture, 1), before_start(6 * DAY));
    release.send(()).unwrap();
    stopping.await;

    let events = control.events();
    assert!(events.adopted_at_step.is_some());
    assert_eq!(events.saved_at_step, events.adopted_at_step);
    assert_eq!(used_at(&fixture, 1), wall(secs(1000)));
    fixture.new_process();
    let control = fixture.open().await;
    destroyed_exactly_at_after_sleep(&fixture, &control, secs(1000) + THRESHOLD).await;
}

/// As [`destroyed_exactly_at`] for an environment that was left awake: it is put to sleep on
/// the way.
async fn destroyed_exactly_at_after_sleep(
    fixture: &Fixture,
    control: &CloudControl,
    at: std::time::Duration,
) {
    let restored = fixture.clock.instant();
    fixture.clock.advance_to(restored + secs(120));
    control.events_when(|events| events.slept == 1).await;
    destroyed_exactly_at(fixture, control, 1, at).await;
}

// T44(j1), R4
// Given: an environment without a record, the write of its restore held
// When: it is released
// Then: the record is written before the first list is applied, and a lease writes nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_record_is_written_within_the_restore() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let (entered, release) = fixture.sync.pause_use_record();
    let control = fixture.spawn(8);
    entered.await.unwrap();
    assert_eq!(fixture.saved(1), None);
    release.send(()).unwrap();
    control.reconcile().await.unwrap();

    assert_eq!(control.events().saves_at_first_list, Some(1));
    assert_eq!(row(&fixture, 1).basis, UseBasis::Restore);
    assert!(lease(&control, 1).await.is_ok());
    assert_eq!(control.events().saves, 1);
}

// T44(j1), R4
// Given: an environment whose first record the storage fails
// When: leases are asked for before and after the storage is well again
// Then: they are refused until the retry wrote the record, and then write nothing
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_first_record_refuses_leases_until_retried() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.gate.set(1, GateRead::Failed(GateFailure::Other));
    let failing = fixture.fail_inserts("cloud_env_uses");
    let control = fixture.open().await;
    assert_eq!(lease(&control, 1).await.err(), Some(STORAGE));
    assert_eq!(control.events().saves, 1);

    drop(failing);
    fixture.clock.advance_to(secs(60) - NANO);
    assert_eq!(lease(&control, 1).await.err(), Some(STORAGE));
    fixture.clock.advance_to(secs(60));
    assert_eq!(settled(&control).await.saves, 2);
    assert!(lease(&control, 1).await.is_ok());
    assert_eq!(control.events().saves, 2);
}

// T44(j2), R4
// Given: a key without a record and nothing pending
// When: a lease is asked for
// Then: it inserts the record and grants after the commit, or refuses when the insert fails
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_inserts_a_missing_record_before_it_is_granted() {
    let (fixture, control) = owning(&[1]).await;
    fixture.lose("cloud_env_uses");
    fixture.sync.forget_saved_at_next_lease();
    let (entered, release) = fixture.sync.pause_use_record();
    let leasing = tokio::spawn({
        let control = control.clone();
        async move { control.lease(thread(1), 1).await }
    });
    entered.await.unwrap();
    assert!(!leasing.is_finished());
    assert_eq!(fixture.saved(1), None);
    release.send(()).unwrap();
    assert!(leasing.await.unwrap().is_ok());
    assert_eq!(row(&fixture, 1).basis, UseBasis::Use);

    let (fixture, control) = owning(&[1]).await;
    fixture.lose("cloud_env_uses");
    fixture.sync.forget_saved_at_next_lease();
    let _failing = fixture.fail_inserts("cloud_env_uses");
    assert_eq!(lease(&control, 1).await.err(), Some(STORAGE));
    assert_eq!(fixture.saved(1), None);
}

// T46
// Given: two environments, and the incarnation row of one broken after the restore
// When: both are leased, and then the ledger loses its restores
// Then: the first is quarantined and shown, the second is saved and then waits for the storage
#[tokio::test(flavor = "multi_thread")]
async fn a_key_without_proof_of_ownership_is_quarantined() {
    let (fixture, control) = awake(&[1, 2]).await;
    fixture.plant(
        "cloud_incarnations",
        "UPDATE cloud_incarnations SET created_at_ns='bad' WHERE thread_id='thread-1'",
    );
    fixture.clock.advance_to(secs(600));
    answered(&control).await;
    let quarantined = Some(ControlRefusal::Quarantined);
    assert_eq!(lease(&control, 1).await.err(), quarantined);
    assert_eq!(lease(&control, 1).await.err(), quarantined);
    assert!(
        control
            .snapshot()
            .await
            .unwrap()
            .conditions
            .contains(&Condition::WriteRefused {
                thread: ThreadKey(thread(1)),
                incarnation: 1,
                env: env(1),
            })
    );
    drop(lease(&control, 2).await.unwrap());
    assert_eq!(used_at(&fixture, 2), wall(secs(600)));

    fixture.lose("cloud_restores");
    fixture.clock.advance_to(secs(1200));
    assert_eq!(lease(&control, 2).await.err(), Some(STORAGE));
    assert!(matches!(
        kept(&control, 2).await[..],
        [Condition::UseRecordPending { .. }]
    ));
    assert_eq!(control.snapshot().await.unwrap().gate, Gate::Open);

    fixture.clock.advance(THRESHOLD);
    answered(&control).await;
    assert_eq!(fixture.destroys_of(1), 0);
}

// T47
// Given: a process whose monotonic clock starts at zero and records from before it
// When: the first list is applied
// Then: one that is past its time is destroyed at once, one a second short of it a second later
#[tokio::test(flavor = "multi_thread")]
async fn a_deadline_before_the_start_of_the_process_is_due_at_once() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own_asleep(2).await;
    fixture.expired(1);
    fixture.save_use(2, before_start(THRESHOLD - secs(1)), None);
    let control = fixture.open().await;
    control.destroys_settled(1).await;
    assert_eq!((fixture.destroys_of(1), fixture.destroys_of(2)), (1, 0));

    fixture.clock.advance_to(secs(1) - NANO);
    settled(&control).await;
    assert_eq!(fixture.destroys_of(2), 0);
    fixture.clock.advance_to(secs(1));
    control.destroys_settled(2).await;
    assert_eq!(fixture.destroys_of(2), 1);
}

// T48, R1
// Given: an asleep environment, and the actor held at the binding of another
// When: a hold is noted on the first and the actor is stopped
// Then: the stop saves the hold, and the next process does not destroy it
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_noted_before_a_stop_outlives_the_process() {
    let mut fixture = Fixture::new();
    fixture.own_asleep(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;
    let (entered, release) = fixture.sync.pause_sleep_binding();
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(2)).await }
    });
    entered.await.unwrap();
    fixture.leases.note_gate(&thread(1), 1, running());
    assert_eq!(row(&fixture, 1).hold, None);
    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    release.send(None).unwrap();
    stopping.await;
    assert_eq!(sleeping.await.unwrap(), Err(ControlRefusal::Stopped));
    assert_eq!(row(&fixture, 1).hold, Some(hold("call-1", wall(secs(0)))));

    fixture.new_process();
    let control = fixture.open().await;
    fixture.clock.advance_to(2 * THRESHOLD);
    answered(&control).await;
    assert_eq!(fixture.destroys_of(1), 0);
    assert_eq!(fixture.environment_state(1).await, Some(EnvState::Asleep));
}

// T48
// Given: an actor halted by a later restore, and a hold noted afterwards
// When: it is stopped
// Then: it writes nothing more
#[tokio::test(flavor = "multi_thread")]
async fn a_halted_actor_saves_nothing_as_it_stops() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.store.begin_cloud_restore(1).unwrap().unwrap();
    assert_eq!(
        control.wake(thread(1)).await,
        Err(ControlRefusal::Halted(HaltCause::StaleEpoch))
    );
    let saves = settled(&control).await.saves;
    fixture.leases.note_gate(&thread(1), 1, running());
    control.stop().await;

    assert_eq!(control.events().saves, saves);
    assert_eq!(row(&fixture, 1).hold, None);
}

// K-4a-ii-3
// Given: a gate whose holder is no ID that a record can keep
// When: it is noted
// Then: it holds the environment as a contradiction and is saved, not tried again and again
#[tokio::test(flavor = "multi_thread")]
async fn a_holder_that_cannot_be_recorded_is_saved_as_a_contradiction() {
    for call in [String::new(), "x".repeat(257), "\0call".to_owned()] {
        let (fixture, control) = owning(&[1]).await;
        fixture
            .leases
            .note_gate(&thread(1), 1, held_by(&call, HeldState::Running));
        settled(&control).await;

        let saved = row(&fixture, 1).hold.unwrap();
        assert_eq!(
            (saved.kind, saved.call_id),
            (HoldKind::Contradictory, None),
            "{call:?}"
        );
        assert_eq!(kept(&control, 1).await, []);
    }
}
