//! A person's dispose of an environment picked from a list (T17, T33, T34, T36 and T37 of
//! U3b-3c). T27, what the ledger alone says afterwards, is asserted along the way.

use std::pin::pin;

use cloud::{CloudError, CloudProvider as _, CreateSpec, EnvState, EnvironmentName, Op};
use config::CloudProviderKind;
use storage::cloud_ledger::{CloudIncarnationState, DestroyOutcomeTag, EndCause, ProviderTag};
use tokio::task::JoinHandle;

use super::support::*;
use crate::cap::{EnvKey, ThreadKey};
use crate::control::actor::{
    CloudControl, ControlRefusal, ControlSnapshot, Disposal, DisposeOutcome, Gate, HaltCause,
    Observation, SessionRetire as _, WakeStep,
};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{Condition, EnvClass, OpResult};

const DESTROYED: Ownership = Ownership::Ended(EndedBy::DestroyRecorded);
const CONFIRMED: Result<DestroyOutcomeTag, ControlRefusal> = Ok(DestroyOutcomeTag::Confirmed);

/// The environment of this name of the local provider.
fn named(name: &str) -> EnvKey {
    EnvKey {
        provider: CloudProviderKind::Local,
        name: EnvironmentName::new(name).unwrap(),
    }
}

/// An environment made outside the actor.
async fn outside(fixture: &Fixture, name: &str) -> EnvKey {
    let key = named(name);
    let spec = CreateSpec {
        name: key.name.clone(),
    };
    fixture.local.create(&spec).await.unwrap();
    key
}

fn lane_class(lane: u32) -> EnvClass {
    EnvClass::Lane {
        thread: ThreadKey(thread(lane)),
        incarnation: 1,
    }
}

fn disposing(
    control: &CloudControl,
    disposal: Disposal,
) -> JoinHandle<Result<DisposeOutcome, ControlRefusal>> {
    let control = control.clone();
    tokio::spawn(async move { control.dispose(human(), disposal).await })
}

fn shown_closed(snapshot: &ControlSnapshot) -> Vec<String> {
    let conditions = snapshot.conditions.iter();
    conditions
        .filter_map(|condition| match condition {
            Condition::SessionsClosed { env, .. } => Some(env.name.as_str().to_owned()),
            _ => None,
        })
        .collect()
}

fn pending(snapshot: &ControlSnapshot) -> Vec<u64> {
    let conditions = snapshot.conditions.iter();
    conditions
        .filter_map(|condition| match condition {
            Condition::DestroyOutcomePending { op_id, .. } => Some(*op_id),
            _ => None,
        })
        .collect()
}

fn human_rows(fixture: &Fixture) -> u64 {
    fixture.rows("cloud_destroy_ops WHERE origin='human'")
}

fn close_requests(fixture: &Fixture) -> u64 {
    fixture.rows("cloud_environments WHERE destroy_requested_at_ns IS NOT NULL")
}

async fn restarted(fixture: &Fixture, control: CloudControl) -> CloudControl {
    control.stop().await;
    assert!(control.ended_cleanly());
    fixture.open().await
}

// T17a, K-3c-6
// Given: a foreign environment, one only a row names, lanes that never opened theirs, have a
// later generation, an incarnation row or an end row that cannot be read, and picks that are
// not what the current observation shows
// When: a person disposes of each
// Then: each is refused with nothing recorded and nothing sent, and another lane goes on
#[tokio::test(flavor = "multi_thread")]
async fn a_dispose_that_is_not_allowed_sends_nothing() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.bind(2, ProviderTag::Local);
    fixture.incarnate(2);
    fixture.create_environment(2).await;
    fixture.own(3).await;
    fixture.plant(
        "cloud_incarnations",
        "INSERT INTO cloud_incarnations VALUES ('thread-3',2,'local','env-30',1,1)",
    );
    fixture.own(4).await;
    fixture.plant(
        "cloud_env_ends",
        "INSERT INTO cloud_env_ends VALUES ('local','env-4','thread-4',1,'absent',1,1)",
    );
    fixture.plant(
        "cloud_incarnations",
        "INSERT INTO cloud_incarnations VALUES ('thread-4',2,'local','BAD',1,1)",
    );
    fixture.own(6).await;
    fixture.plant(
        "cloud_env_ends",
        "INSERT INTO cloud_env_ends VALUES ('local',x'00','thread-6',1,'absent',1,1)",
    );
    fixture.plant(
        "cloud_env_ends",
        "INSERT INTO cloud_env_ends VALUES ('local','env-7','thread-7',1,'absent',1,1)",
    );
    let row_only = outside(&fixture, "env-7").await;
    let foreign = outside(&fixture, "foreign-1").await;
    let stray = outside(&fixture, "orphan-1").await;
    let control = fixture.open().await;
    let elsewhere_fixture = Fixture::new();
    elsewhere_fixture.own(1).await;
    let other = elsewhere_fixture.open().await;
    let previous = observe(&control).await;
    let observation = observe(&control).await;

    assert_eq!(observation.environments[&foreign].class, EnvClass::Foreign);
    assert_eq!(observation.environments[&row_only].class, EnvClass::RowOnly);
    assert_eq!(
        observation.environments[&stray].class,
        EnvClass::Orphan { ambiguous: true }
    );
    let not_disposable = Err(ControlRefusal::NotDisposable);
    let quarantined = Err(ControlRefusal::Quarantined);
    let cases = [
        (foreign, not_disposable),
        (row_only, not_disposable),
        (env(2), Err(ControlRefusal::NotOpened)),
        // The superseded generation, the unreadable one and the unreadable end.
        (env(3), quarantined),
        (env(4), quarantined),
        (env(6), quarantined),
    ];
    for (picked_env, refused) in cases {
        let disposal = picked(&observation, picked_env.clone());
        assert_eq!(dispose(&control, disposal).await, refused, "{picked_env:?}");
    }

    let stale = Err(ControlRefusal::Stale);
    let mut misclassed = picked(&observation, env(1));
    misclassed.class = EnvClass::Orphan { ambiguous: true };
    let mut unambiguous = picked(&observation, stray.clone());
    unambiguous.class = EnvClass::Orphan { ambiguous: false };
    let mut elsewhere = picked(&observation, env(1));
    elsewhere.observation = current(&other).await.id;
    let mut unlisted = picked(&observation, env(1));
    unlisted.env = env(9);
    for disposal in [
        picked(&previous, env(1)),
        elsewhere,
        misclassed,
        unambiguous,
        unlisted,
    ] {
        assert_eq!(
            dispose(&control, disposal.clone()).await,
            stale,
            "{disposal:?}"
        );
    }

    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.retired.calls(), [(name(3), 1), (name(4), 1)]);
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        CONFIRMED
    );
}

// T17a, K-3c-6
// Given: a lane closed while the actor runs whose automatic destroy cannot be recorded
// When: a person disposes of its environment
// Then: it is busy, as the actor's own destroy is to be tried again
#[tokio::test(flavor = "multi_thread")]
async fn a_close_seen_while_running_is_left_to_the_actor() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let _failing = fixture.fail_inserts("cloud_destroy_ops");
    fixture.close_lane(1);
    let observation = observe(&control).await;

    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Err(ControlRefusal::Busy)
    );
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
}

// §6.3 D4
// Given: a lane closed after the observation, which the actor has not seen yet
// When: a person disposes of its environment
// Then: the close is read first, the dispose is busy and the actor destroys it itself
#[tokio::test(flavor = "multi_thread")]
async fn a_dispose_reads_a_close_not_seen_yet() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    fixture.close_lane(1);

    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Err(ControlRefusal::Busy)
    );

    control.destroys_settled(1).await;
    assert_eq!(state(&control.snapshot().await.unwrap(), 1), DESTROYED);
    assert_eq!(human_rows(&fixture), 0);
    assert_eq!(
        fixture.rows("cloud_destroy_ops WHERE origin='lane_close'"),
        1
    );
}

// T17o, T27, D-3c-12
// Given: an open lane that owns an environment, with a wake waiting for a slot
// When: a person disposes of it
// Then: its sessions are closed once, one human destroy is recorded and confirmed, the wake
// is answered as ended and the lane stays open without an environment
#[tokio::test(flavor = "multi_thread")]
async fn an_open_lane_loses_its_environment_and_stays_open() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.limits.set_user(0);
    let mut wake = pin!(control.wake(thread(1)));
    sent(wake.as_mut()).await;
    assert_eq!(control.snapshot().await.unwrap().cap.tickets.len(), 1);
    let observation = observe(&control).await;
    assert_eq!(observation.environments[&env(1)].class, lane_class(1));
    assert_eq!(observation.environments[&env(1)].state, EnvState::Asleep);

    let outcome = control
        .dispose(human(), picked(&observation, env(1)))
        .await
        .unwrap();

    assert_eq!(outcome.op_id, fixture.destroy_op(1));
    assert_eq!(outcome.result, DestroyOutcomeTag::Confirmed);
    assert_eq!(wake.await, Err(ControlRefusal::Ended));
    let snapshot = control.snapshot().await.unwrap();
    assert!(idle(&snapshot));
    assert_eq!(state(&snapshot, 1), DESTROYED);
    assert!(snapshot.conditions.is_empty());
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    assert_eq!(fixture.environment_state(1).await, None);
    assert_eq!(
        fixture.rows(
            "cloud_destroy_ops WHERE form='lane' AND origin='human' AND surface='cli' \
             AND client_id='client'"
        ),
        1
    );
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
    assert_eq!(close_requests(&fixture), 0);
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyConfirmed
    );
    let ended = ControlRefusal::Ended;
    assert_eq!(control.open(thread(1)).await, Err(ended));
    assert_eq!(control.wake(thread(1)).await, Err(ended));
    assert_eq!(control.sleep(thread(1)).await, Err(ended));
}

/// A dispose of an asleep environment with a wake waiting for it, whose record failed. The
/// failure and the ceiling are lifted again.
async fn an_unrecorded_dispose() -> (Fixture, CloudControl) {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.limits.set_user(0);
    let waker = control.clone();
    let mut wake = pin!(waker.wake(thread(1)));
    sent(wake.as_mut()).await;
    let observation = observe(&control).await;
    let failing = fixture.fail_inserts("cloud_destroy_ops");

    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Err(ControlRefusal::Storage)
    );

    assert_eq!(wake.await, Err(ControlRefusal::SessionsClosed));
    let snapshot = control.snapshot().await.unwrap();
    assert!(idle(&snapshot));
    assert_eq!(state(&snapshot, 1), Ownership::Owned);
    assert_eq!(shown_closed(&snapshot), [name(1)]);
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    assert_eq!(fixture.ledger_state(1), CloudIncarnationState::Live);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    fixture.limits.set_user(u32::MAX);
    drop(failing);
    (fixture, control)
}

// T17oF (a), K-3c-10
// Given: a dispose whose record failed
// When: the same actor is asked to start and to sleep the environment, and a person tries
// again
// Then: nothing is started on it, a sleep is sent and the second dispose is carried out
#[tokio::test(flavor = "multi_thread")]
async fn an_unrecorded_dispose_starts_nothing_and_can_be_repeated() {
    let (fixture, control) = an_unrecorded_dispose().await;
    let closed = ControlRefusal::SessionsClosed;

    assert_eq!(control.wake(thread(1)).await, Err(closed));
    assert_eq!(control.open(thread(1)).await, Err(closed));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(control.sleep(thread(1)).await, Ok(ASLEEP));
    let observation = observe(&control).await;
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        CONFIRMED
    );

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), DESTROYED);
    assert!(shown_closed(&snapshot).is_empty());
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyConfirmed
    );
}

// T17oF (b), K-3c-10
// Given: a dispose whose record failed
// When: the actor is restarted within the process
// Then: nothing is started on the environment, and a person can dispose of it
#[tokio::test(flavor = "multi_thread")]
async fn closed_sessions_stop_a_start_after_a_restart_of_the_actor() {
    let (fixture, control) = an_unrecorded_dispose().await;
    let control = restarted(&fixture, control).await;
    let observation = observe(&control).await;

    assert_eq!(
        control.wake(thread(1)).await,
        Err(ControlRefusal::SessionsClosed)
    );
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(shown_closed(&snapshot), [name(1)]);
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        CONFIRMED
    );
    assert_eq!(fixture.retired.calls(), [(name(1), 1), (name(1), 1)]);
}

// T17oF (c), K-3c-10
// Given: a dispose whose record failed
// When: a new process restores the ledger
// Then: the lane owns its environment as before and wakes it
#[tokio::test(flavor = "multi_thread")]
async fn a_new_process_goes_on_by_the_ledger() {
    let (mut fixture, control) = an_unrecorded_dispose().await;
    control.stop().await;
    fixture.new_process();
    let control = fixture.open().await;

    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    let snapshot = control.snapshot().await.unwrap();
    assert!(shown_closed(&snapshot).is_empty());
    assert_eq!(state(&snapshot, 1), Ownership::Owned);
}

// K-3c-10
// Given: a wake waiting for a slot
// When: its sessions are closed and the slot is then free
// Then: the check before the record refuses it and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_start_is_not_sent_once_its_sessions_are_closed() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.limits.set_user(0);
    let mut wake = pin!(control.wake(thread(1)));
    sent(wake.as_mut()).await;
    assert_eq!(control.snapshot().await.unwrap().cap.tickets.len(), 1);

    fixture.retired.close(&id(1), 1);
    fixture.limits.set_user(u32::MAX);
    control.reconcile().await.unwrap();

    assert_eq!(wake.await, Err(ControlRefusal::SessionsClosed));
    assert!(idle(&control.snapshot().await.unwrap()));
    assert_eq!(fixture.rows("cloud_start_ops WHERE kind='wake'"), 0);
    assert_eq!(fixture.provider.count(Op::Wake), 0);
}

// CA-2, K-3c-10
// Given: a wake waiting for a slot, and a later restore of the same database
// When: a person disposes of the environment
// Then: the refused record halts the actor and the wake learns that the sessions are closed
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_dispose_record_answers_the_lane_before_it_halts() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.limits.set_user(0);
    let mut wake = pin!(control.wake(thread(1)));
    sent(wake.as_mut()).await;
    let observation = observe(&control).await;
    fixture.store.begin_cloud_restore(9).unwrap().unwrap();
    let halted = HaltCause::StaleEpoch;

    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Err(ControlRefusal::Halted(halted))
    );

    assert_eq!(wake.await, Err(ControlRefusal::SessionsClosed));
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(snapshot.gate, Gate::Halted(halted));
    assert_eq!(snapshot.observation, None);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
}

// §6.3, K-3c-9
// Given: a dispose whose record is committed
// When: the actor is stopped before the call is sent
// Then: it is answered as stopped, the row stays and nothing is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_the_record_sends_nothing() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    // The first decision of the cap after the record.
    let (held, release) = fixture.limits.block();
    let dispose = disposing(&control, picked(&observation, env(1)));
    held.await.unwrap();

    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    release.send(()).unwrap();
    stopping.await;

    assert_eq!(dispose.await.unwrap(), Err(ControlRefusal::Stopped));
    assert_eq!(human_rows(&fixture), 1);
    assert_eq!(fixture.destroy_outcomes(1), Vec::<String>::new());
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyRecorded
    );
}

// T17u, D-3c-14
// Given: an observation, and afterwards a sleep in flight or a wake whose outcome is held
// back
// When: a person disposes of the environment by it
// Then: it is busy, and the next observation is accepted once nothing goes on
#[tokio::test(flavor = "multi_thread")]
async fn a_dispose_waits_for_what_goes_on() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    let busy = Err(ControlRefusal::Busy);

    let held = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleep = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(1)).await }
    });
    held.entered.await.unwrap();
    assert_eq!(dispose(&control, picked(&observation, env(1))).await, busy);
    held.release.send(()).unwrap();
    assert_eq!(sleep.await.unwrap(), Ok(ASLEEP));

    let observation = observe(&control).await;
    let failing = fixture.fail_inserts("cloud_start_outcomes");
    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    assert_eq!(dispose(&control, picked(&observation, env(1))).await, busy);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    assert_eq!(fixture.retired.calls(), []);
    drop(failing);

    let observation = observe(&control).await;
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        CONFIRMED
    );
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// T17s, D-3c-14
// Given: an observation after which a wake completed, or which a later list replaced
// When: a person disposes of the environment by it
// Then: it is stale and the lane still owns the environment
#[tokio::test(flavor = "multi_thread")]
async fn an_old_observation_is_stale() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    let stale = Err(ControlRefusal::Stale);

    let observation = observe(&control).await;
    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
    assert_eq!(dispose(&control, picked(&observation, env(1))).await, stale);

    let observation = observe(&control).await;
    let next = observe(&control).await;
    assert_ne!(observation.id, next.id);
    assert_eq!(dispose(&control, picked(&observation, env(1))).await, stale);

    assert_eq!(
        state(&control.snapshot().await.unwrap(), 1),
        Ownership::Owned
    );
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    assert_eq!(fixture.retired.calls(), []);
}

// T17h
// Given: a ledger that cannot record what a destroy did
// When: a person disposes of an environment and the ledger later works again
// Then: the dispose is answered, the lane stays ended while the outcome is held back and a
// reconcile records it
#[tokio::test(flavor = "multi_thread")]
async fn a_held_dispose_outcome_keeps_the_lane_ended() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    let failing = fixture.fail_inserts("cloud_destroy_outcomes");

    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        CONFIRMED
    );

    let held = control.snapshot().await.unwrap();
    assert_eq!(pending(&held), [fixture.destroy_op(1)]);
    assert!(counted(&held, 1));
    let ended = ControlRefusal::Ended;
    assert_eq!(control.open(thread(1)).await, Err(ended));
    assert_eq!(control.wake(thread(1)).await, Err(ended));
    assert_eq!(control.sleep(thread(1)).await, Err(ended));
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Err(ControlRefusal::Busy)
    );

    drop(failing);
    control.reconcile().await.unwrap();
    let recorded = control.snapshot().await.unwrap();
    assert!(pending(&recorded).is_empty());
    assert!(!counted(&recorded, 1));
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// T17h, CA-2
// Given: a dispose in flight and a storage that is then closed
// When: the provider's answer is to be recorded
// Then: the person gets that answer and the actor halts, holding nothing back and sending
// nothing more
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_storage_halts_after_the_dispose_is_answered() {
    let mut fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    let held = fixture.provider.hold(Op::Destroy, At::AfterInner);
    let answer = disposing(&control, picked(&observation, env(1)));
    held.entered.await.unwrap();
    let lists = fixture.provider.count(Op::List);
    fixture.close_storage();
    held.release.send(()).unwrap();

    let outcome = answer.await.unwrap().unwrap();
    assert_eq!(outcome.result, DestroyOutcomeTag::Confirmed);
    control.destroys_settled(1).await;
    let snapshot = control.snapshot().await.unwrap();
    let cause = HaltCause::StorageClosed;
    assert_eq!(snapshot.gate, Gate::Halted(cause));
    assert!(pending(&snapshot).is_empty());
    assert_eq!(snapshot.observation, None);
    let halted = ControlRefusal::Halted(cause);
    assert_eq!(control.reconcile().await, Err(halted));
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Err(halted)
    );
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.provider.count(Op::List), lists);
}

// §6.3, K-3c-9
// Given: an orphan whose destroy the ledger cannot record
// When: a person disposes of it, then once more when the ledger works
// Then: the first is refused without being held back and the second is sent
#[tokio::test(flavor = "multi_thread")]
async fn an_unrecorded_orphan_dispose_is_not_held() {
    let fixture = Fixture::new();
    let stray = outside(&fixture, "orphan-1").await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    let failing = fixture.fail_inserts("cloud_destroy_ops");

    assert_eq!(
        dispose(&control, picked(&observation, stray.clone())).await,
        Err(ControlRefusal::Storage)
    );
    assert!(control.snapshot().await.unwrap().conditions.is_empty());
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    drop(failing);

    assert_eq!(
        dispose(&control, picked(&observation, stray)).await,
        CONFIRMED
    );
}

// T17b (a), T27, CA-1
// Given: an orphan whose destroy was not confirmed
// When: it is listed again, also by a restarted actor, and a person disposes of it again
// Then: it is shown as disposed and each dispose is a new record and a new call
#[tokio::test(flavor = "multi_thread")]
async fn a_disposed_orphan_can_be_disposed_again() {
    let fixture = Fixture::new();
    let stray = outside(&fixture, "orphan-1").await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    assert_eq!(
        observation.environments[&stray].class,
        EnvClass::Orphan { ambiguous: false }
    );
    fixture.provider.inject(
        Op::Destroy,
        When::Before,
        CloudError::NotConfirmed { op: Op::Destroy },
    );
    assert_eq!(
        dispose(&control, picked(&observation, stray.clone())).await,
        Ok(DestroyOutcomeTag::NotConfirmed)
    );
    let observation = observe(&control).await;
    assert_eq!(observation.environments[&stray].class, EnvClass::Disposed);

    let control = restarted(&fixture, control).await;
    let observation = observe(&control).await;
    assert_eq!(observation.environments[&stray].class, EnvClass::Disposed);
    assert_eq!(
        dispose(&control, picked(&observation, stray)).await,
        CONFIRMED
    );

    assert_eq!(
        fixture.rows(
            "cloud_destroy_ops WHERE form='orphan' AND origin='human' AND env_name='orphan-1'"
        ),
        2
    );
    assert_eq!(fixture.rows("cloud_destroy_outcomes"), 2);
    assert_eq!(fixture.provider.count(Op::Destroy), 2);
}

// T17b (b), T27
// Given: an ended lane whose automatic destroy was not confirmed
// When: a person disposes of the environment that is still there
// Then: a second destroy is recorded beside the first and confirmed
#[tokio::test(flavor = "multi_thread")]
async fn an_ended_environment_that_is_still_there_can_be_disposed() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.provider.inject(
        Op::Destroy,
        When::Before,
        CloudError::NotConfirmed { op: Op::Destroy },
    );
    fixture.close_lane(1);
    control.reconcile().await.unwrap();
    control.destroys_settled(1).await;
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyRecorded
    );
    let observation = observe(&control).await;

    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        CONFIRMED
    );

    assert_eq!(
        fixture.rows("cloud_destroy_ops WHERE origin='lane_close'"),
        1
    );
    assert_eq!(human_rows(&fixture), 1);
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyConfirmed
    );
    assert_eq!(fixture.provider.count(Op::Destroy), 2);
}

// T17b (c), K-3c-5
// Given: an observation of an actor that was since restarted
// When: a person disposes of the environment by it
// Then: it is stale
#[tokio::test(flavor = "multi_thread")]
async fn an_observation_does_not_outlive_its_actor() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    let control = restarted(&fixture, control).await;
    observe(&control).await;

    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Err(ControlRefusal::Stale)
    );
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
}

/// An actor, and what its first list shows while a reconcile waits for that list too.
async fn first_observation(fixture: &Fixture) -> (CloudControl, Observation) {
    let held = fixture.provider.hold(Op::List, At::BeforeInner);
    let control = fixture.spawn(8);
    held.entered.await.unwrap();
    {
        let mut reconciling = pin!(control.reconcile());
        sent(reconciling.as_mut()).await;
        // Answered after the reconcile was handled, so it joined the list in flight.
        assert_eq!(control.snapshot().await.unwrap().observation, None);
        held.release.send(()).unwrap();
        reconciling.await.unwrap();
    }
    let observation = current(&control).await;
    (control, observation)
}

// T17b (d), D-3c-7
// Given: two actors whose restores used the same epoch, as after a lost tail of the database
// When: a person disposes by the observation of the first
// Then: it is stale although the number of the list is the same
#[tokio::test(flavor = "multi_thread")]
async fn a_reused_epoch_does_not_revive_an_observation() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let latest = "SELECT MAX(epoch) FROM cloud_restores";
    let epoch = || -> u64 {
        fixture
            .sql()
            .query_row(latest, [], |row| row.get(0))
            .unwrap()
    };
    let (control, first) = first_observation(&fixture).await;
    let used = epoch();
    control.stop().await;
    fixture.plant(
        "cloud_restores",
        &format!("DELETE FROM cloud_restores WHERE epoch={used}"),
    );
    let (control, second) = first_observation(&fixture).await;

    assert_eq!(epoch(), used);
    assert_eq!(first.id.parts().1, 1);
    assert_eq!(second.id.parts().1, 1);
    assert_ne!(first.id.parts().0, second.id.parts().0);
    assert_eq!(
        dispose(&control, picked(&first, env(1))).await,
        Err(ControlRefusal::Stale)
    );
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
}

// T33, K-3c-9
// Given: a dispose held before it reaches the provider, or after it answered
// When: the actor is stopped, or halts over another write
// Then: the person learns that the effect is unknown, and no outcome is recorded nor is it
// sent again
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_dispose_is_unknown() {
    for at in [At::BeforeInner, At::AfterInner] {
        for halt in [false, true] {
            let fixture = Fixture::new();
            fixture.own(1).await;
            fixture.own(2).await;
            let control = fixture.open().await;
            let observation = observe(&control).await;
            let mut held = fixture.provider.hold(Op::Destroy, at);
            let answer = disposing(&control, picked(&observation, env(1)));
            (&mut held.entered).await.unwrap();

            if halt {
                fixture.store.begin_cloud_restore(9).unwrap().unwrap();
                fixture.close_lane(2);
                assert_eq!(
                    control.reconcile().await,
                    Err(ControlRefusal::Halted(HaltCause::StaleEpoch))
                );
            } else {
                control.stop().await;
                assert!(control.ended_cleanly());
            }

            let unknown = DisposeOutcome {
                op_id: fixture.destroy_op(1),
                result: DestroyOutcomeTag::Unknown,
            };
            assert_eq!(answer.await.unwrap(), Ok(unknown), "{at:?} {halt}");
            assert_eq!(held.dropped.try_recv(), Ok(()));
            control.stop().await;
            let next = fixture.open().await;
            next.reconcile().await.unwrap();
            assert_eq!(state(&next.snapshot().await.unwrap(), 1), DESTROYED);
            assert_eq!(fixture.destroy_outcomes(1), Vec::<String>::new());
            assert_eq!(fixture.provider.count(Op::Destroy), 1);
        }
    }
}

// T34, D-3c-7
// Given: an actor before its first list, then with a list in flight around it, a failed list
// and a halt
// When: its observation is read
// Then: it shows the last applied list, without what something was going on with, and none
// before the first list or once halted
#[tokio::test(flavor = "multi_thread")]
async fn an_observation_is_the_last_applied_list() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own_asleep(2).await;
    let held = fixture.provider.hold(Op::List, At::BeforeInner);
    let control = fixture.spawn(8);
    held.entered.await.unwrap();
    assert_eq!(control.snapshot().await.unwrap().observation, None);
    held.release.send(()).unwrap();

    let first = observe(&control).await;
    let shown: Vec<_> = first
        .environments
        .iter()
        .map(|(env, observed)| (env.clone(), observed.class.clone(), observed.state))
        .collect();
    assert_eq!(
        shown,
        [
            (env(1), lane_class(1), EnvState::Awake),
            (env(2), lane_class(2), EnvState::Asleep),
        ]
    );

    fixture.provider.fail(Op::List);
    control.reconcile().await.unwrap();
    assert_eq!(current(&control).await, first);
    fixture.provider.heal(Op::List);

    let held = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleep = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(1)).await }
    });
    held.entered.await.unwrap();
    let around = observe(&control).await;
    assert!(around.id.parts().1 > first.id.parts().1);
    assert_eq!(around.environments.keys().collect::<Vec<_>>(), [&env(2)]);
    let excluded = Disposal {
        observation: around.id,
        env: env(1),
        class: lane_class(1),
    };
    assert_eq!(
        dispose(&control, excluded).await,
        Err(ControlRefusal::Stale)
    );
    held.release.send(()).unwrap();
    assert_eq!(sleep.await.unwrap(), Ok(ASLEEP));

    fixture.store.begin_cloud_restore(9).unwrap().unwrap();
    fixture.close_lane(2);
    assert!(control.reconcile().await.is_err());
    assert_eq!(control.snapshot().await.unwrap().observation, None);
}

/// Loses the person's record and its outcome with the tail of the database, and restores in
/// a new process.
async fn lose_the_dispose(fixture: &mut Fixture, control: CloudControl) -> CloudControl {
    control.stop().await;
    fixture.lose("cloud_destroy_outcomes");
    fixture.lose("cloud_destroy_ops");
    fixture.new_process();
    let next = fixture.open().await;
    next.reconcile().await.unwrap();
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    assert_eq!(close_requests(fixture), 0);
    assert_eq!(fixture.ledger_state(1), CloudIncarnationState::Live);
    next
}

// T37 (a), T27, K-3c-4
// Given: a disposed environment that is still there, whose record is then lost
// When: a new process restores
// Then: the lane owns it as before and nothing is destroyed again
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_dispose_of_an_environment_that_is_there_is_not_resent() {
    let mut fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    fixture.provider.inject(
        Op::Destroy,
        When::Before,
        CloudError::NotConfirmed { op: Op::Destroy },
    );
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Ok(DestroyOutcomeTag::NotConfirmed)
    );

    let control = lose_the_dispose(&mut fixture, control).await;

    assert_eq!(
        state(&control.snapshot().await.unwrap(), 1),
        Ownership::Owned
    );
    assert_eq!(control.wake(thread(1)).await, Ok(AWAKE));
}

// T37 (b), T27, K-3c-4
// Given: a disposed environment that is gone, whose record is then lost
// When: a new process restores
// Then: its absence ends the ownership
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_dispose_of_an_environment_that_is_gone_ends_by_absence() {
    let mut fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let observation = observe(&control).await;
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        CONFIRMED
    );

    let control = lose_the_dispose(&mut fixture, control).await;

    let absent = Ownership::Ended(EndedBy::EndRecorded(EndCause::Absent));
    assert_eq!(state(&control.snapshot().await.unwrap(), 1), absent);
    assert_eq!(control.wake(thread(1)).await, Err(ControlRefusal::Ended));
}

// T36, T37 (c), K-3c-4
// Given: an open lane whose create may have taken effect, disposed of, whose record is then
// lost
// When: a new process restores
// Then: the lane still does not own the environment
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_dispose_does_not_prove_an_unproven_create() {
    let mut fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.names.push(name(1));
    let control = fixture.open().await;
    fixture.provider.inject(
        Op::Create,
        When::After,
        CloudError::OutcomeUnknown { op: Op::Create },
    );
    assert_eq!(
        control.open(thread(1)).await,
        opened(Some(OpResult::Unknown), WakeStep::Skipped)
    );
    let observation = observe(&control).await;
    fixture.provider.inject(
        Op::Destroy,
        When::Before,
        CloudError::NotConfirmed { op: Op::Destroy },
    );
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Ok(DestroyOutcomeTag::NotConfirmed)
    );

    let control = lose_the_dispose(&mut fixture, control).await;

    assert_eq!(
        state(&control.snapshot().await.unwrap(), 1),
        Ownership::Unproven
    );
    assert_eq!(
        control.wake(thread(1)).await,
        Err(ControlRefusal::OwnershipUnproven)
    );
}
