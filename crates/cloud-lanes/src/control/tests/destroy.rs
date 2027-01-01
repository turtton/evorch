//! The destroy of the environments of closed lanes (T11 to T16, T28 to T30, T33b and T36 of
//! U3b-3c), and what a person may do where the actor destroys nothing. T27, what the ledger
//! alone says afterwards, is asserted along the way.

use std::pin::pin;

use cloud::{CloudError, CloudProvider as _, EnvState, Op};
use storage::cloud_ledger::{CloudIncarnationState, DestroyOutcomeTag, EndCause, ProviderTag};
use tokio::task::JoinHandle;

use super::support::*;
use crate::cap::{StartKind, StartState};
use crate::control::actor::{
    CloudControl, ControlRefusal, ControlSnapshot, Gate, HaltCause, WakeStep,
};
use crate::control::ownership::{EndedBy, Ownership};
use crate::control::{Condition, NoOpCause, OpResult, Unrecorded};

const DESTROYED: Ownership = Ownership::Ended(EndedBy::DestroyRecorded);
const ENDED_ABSENT: Ownership = Ownership::Ended(EndedBy::EndRecorded(EndCause::Absent));
const ENDED_NOT_FOUND: Ownership = Ownership::Ended(EndedBy::EndRecorded(EndCause::NotFound));

/// The environments shown as closed with no destroy recorded.
fn unrecorded(snapshot: &ControlSnapshot) -> Vec<(String, Unrecorded)> {
    let conditions = snapshot.conditions.iter();
    conditions
        .filter_map(|condition| match condition {
            Condition::DestroyUnrecorded { env, cause, .. } => {
                Some((env.name.as_str().to_owned(), *cause))
            }
            _ => None,
        })
        .collect()
}

/// The destroy outcomes shown as not recorded yet.
fn pending(snapshot: &ControlSnapshot) -> Vec<(u64, String)> {
    let conditions = snapshot.conditions.iter();
    conditions
        .filter_map(|condition| match condition {
            Condition::DestroyOutcomePending { op_id, env } => {
                Some((*op_id, env.name.as_str().to_owned()))
            }
            _ => None,
        })
        .collect()
}

async fn close_and_reconcile(fixture: &Fixture, control: &CloudControl, lane: u32) {
    fixture.close_lane(lane);
    control.reconcile().await.unwrap();
}

fn sleeping(control: &CloudControl, lane: u32) -> JoinHandle<Result<OpResult, ControlRefusal>> {
    let control = control.clone();
    tokio::spawn(async move { control.sleep(thread(lane)).await })
}

// T11, T27
// Given: a lane that owns an environment
// When: it is closed and reconciled
// Then: one destroy is recorded and sent, confirmed and no longer counted, and no later
// reconcile or restart sends another
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_lane_has_its_environment_destroyed() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    assert!(counted(&control.snapshot().await.unwrap(), 1));

    close_and_reconcile(&fixture, &control, 1).await;
    control.destroys_settled(1).await;

    let snapshot = control.snapshot().await.unwrap();
    assert!(!counted(&snapshot, 1));
    assert_eq!(state(&snapshot, 1), DESTROYED);
    assert!(snapshot.conditions.is_empty());
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 1);
    assert_eq!(
        fixture.rows("cloud_destroy_ops WHERE form='lane' AND origin='lane_close'"),
        1
    );
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyConfirmed
    );
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    assert_eq!(fixture.environment_state(1).await, None);

    control.reconcile().await.unwrap();
    control.stop().await;
    let next = fixture.open().await;
    next.reconcile().await.unwrap();
    assert!(next.snapshot().await.unwrap().conditions.is_empty());
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// T12a and T12b', K-3c-9
// Given: a destroy held before it reaches the provider, or after it answered
// When: the actor is stopped and started again
// Then: nothing is recorded about what it did and it is not sent again
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_destroy_is_not_resent() {
    for at in [At::BeforeInner, At::AfterInner] {
        let fixture = Fixture::new();
        fixture.own(1).await;
        let control = fixture.open().await;
        let mut held = fixture.provider.hold(Op::Destroy, at);
        close_and_reconcile(&fixture, &control, 1).await;
        (&mut held.entered).await.unwrap();

        control.stop().await;
        assert!(control.ended_cleanly());
        assert_eq!(held.dropped.try_recv(), Ok(()));
        let next = fixture.open().await;
        next.reconcile().await.unwrap();

        let snapshot = next.snapshot().await.unwrap();
        assert_eq!(state(&snapshot, 1), DESTROYED, "{at:?}");
        assert_eq!(fixture.provider.count(Op::Destroy), 1);
        assert_eq!(fixture.rows("cloud_destroy_ops"), 1);
        assert_eq!(fixture.destroy_outcomes(1), Vec::<String>::new());
        assert_eq!(
            fixture.ledger_state(1),
            CloudIncarnationState::DestroyRecorded
        );
    }
}

// T12c to T12f, T27, K-3c-1
// Given: destroys that are not confirmed, lose their answer, are not sent or find nothing
// When: each is recorded and the environment is then gone
// Then: each has its own outcome, the slot is held until a list frees it and nothing is
// sent again
#[tokio::test(flavor = "multi_thread")]
async fn only_a_list_frees_the_slot_of_an_unconfirmed_destroy() {
    let op = Op::Destroy;
    let cases = [
        (
            Some((When::Before, CloudError::NotConfirmed { op })),
            "not_confirmed",
        ),
        (
            Some((When::After, CloudError::OutcomeUnknown { op })),
            "unknown",
        ),
        (
            Some((When::Before, CloudError::Unreachable { op })),
            "not_sent",
        ),
        // Destroyed outside before the destroy of the actor.
        (None, "not_found"),
    ];
    for (injected, outcome) in cases {
        let fixture = Fixture::new();
        fixture.own(1).await;
        let control = fixture.open().await;
        match injected {
            Some((when, error)) => fixture.provider.inject(Op::Destroy, when, error),
            None => fixture.local.destroy(&id(1)).await.unwrap(),
        }

        close_and_reconcile(&fixture, &control, 1).await;
        control.destroys_settled(1).await;

        let snapshot = control.snapshot().await.unwrap();
        assert_eq!(fixture.destroy_outcomes(1), [outcome]);
        assert!(counted(&snapshot, 1), "{outcome}");
        assert_eq!(state(&snapshot, 1), DESTROYED);
        assert_eq!(
            fixture.ledger_state(1),
            CloudIncarnationState::DestroyRecorded
        );

        control.reconcile().await.unwrap();
        let listed = control.snapshot().await.unwrap();
        let there = fixture.environment_state(1).await.is_some();
        assert_eq!(counted(&listed, 1), there, "{outcome}");
        if there {
            fixture.local.destroy(&id(1)).await.unwrap();
            control.reconcile().await.unwrap();
            assert!(!counted(&control.snapshot().await.unwrap(), 1));
        }
        assert_eq!(fixture.provider.count(Op::Destroy), 1);
        assert_eq!(fixture.rows("cloud_destroy_ops"), 1);
        assert_eq!(fixture.rows("cloud_env_ends"), 0);
    }
}

// T12g, K-3c-3
// Given: a ledger that cannot record a destroy
// When: a lane is closed and reconciled, and the ledger then works again
// Then: its sessions are closed and nothing is sent until a reconcile records the destroy
#[tokio::test(flavor = "multi_thread")]
async fn an_unrecorded_destroy_is_not_sent() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let failing = fixture.fail_inserts("cloud_destroy_ops");

    close_and_reconcile(&fixture, &control, 1).await;

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);
    assert_eq!(unrecorded(&snapshot), [(name(1), Unrecorded::RecordFailed)]);
    assert_eq!(state(&snapshot, 1), Ownership::Closed);
    assert!(counted(&snapshot, 1));
    assert!(pending(&snapshot).is_empty());
    assert_eq!(fixture.provider.count(Op::Destroy), 0);

    drop(failing);
    // Only a reconcile tries again.
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Closed));
    control.snapshot().await.unwrap();
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);

    control.reconcile().await.unwrap();
    control.destroys_settled(1).await;
    assert!(unrecorded(&control.snapshot().await.unwrap()).is_empty());
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// T12h (i)
// Given: a ledger that cannot record what a destroy did
// When: the destroy is answered and the ledger later works again
// Then: the outcome is held back with its slot until a reconcile records it
#[tokio::test(flavor = "multi_thread")]
async fn a_held_destroy_outcome_waits_with_its_slot() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let failing = fixture.fail_inserts("cloud_destroy_outcomes");

    close_and_reconcile(&fixture, &control, 1).await;
    control.destroys_settled(1).await;
    control.reconcile().await.unwrap();

    let held = control.snapshot().await.unwrap();
    assert_eq!(pending(&held), [(fixture.destroy_op(1), name(1))]);
    assert!(counted(&held, 1));
    assert_eq!(fixture.destroy_outcomes(1), Vec::<String>::new());

    drop(failing);
    control.reconcile().await.unwrap();
    let recorded = control.snapshot().await.unwrap();
    assert!(pending(&recorded).is_empty());
    assert!(!counted(&recorded, 1));
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// T12h (ii), CA-2
// Given: a destroy in flight, or an outcome held back, and a storage that is then closed
// When: the outcome is to be recorded
// Then: the actor halts at once, holds nothing back and asks the provider nothing more
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_storage_halts_at_the_destroy_outcome() {
    let halted = Gate::Halted(HaltCause::StorageClosed);
    let refused = Err(ControlRefusal::Halted(HaltCause::StorageClosed));

    let mut fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Destroy, At::AfterInner);
    close_and_reconcile(&fixture, &control, 1).await;
    held.entered.await.unwrap();
    let lists = fixture.provider.count(Op::List);
    fixture.close_storage();
    held.release.send(()).unwrap();
    control.destroys_settled(1).await;

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(snapshot.gate, halted);
    assert!(pending(&snapshot).is_empty());
    assert_eq!(control.reconcile().await, refused);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.provider.count(Op::List), lists);

    // The retry of a held outcome.
    let mut fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let _failing = fixture.fail_inserts("cloud_destroy_outcomes");
    close_and_reconcile(&fixture, &control, 1).await;
    control.destroys_settled(1).await;
    assert_eq!(pending(&control.snapshot().await.unwrap()).len(), 1);
    let lists = fixture.provider.count(Op::List);
    fixture.close_storage();

    assert_eq!(control.reconcile().await, refused);
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(snapshot.gate, halted);
    assert!(pending(&snapshot).is_empty());
    assert_eq!(fixture.provider.count(Op::List), lists);
}

// T12i
// Given: a destroy in flight and another outcome of it written meanwhile
// When: the destroy is answered
// Then: the refused record is shown and not retried, and other lanes go on
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_destroy_outcome_is_shown_and_not_retried() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Destroy, At::BeforeInner);
    close_and_reconcile(&fixture, &control, 1).await;
    held.entered.await.unwrap();
    let op_id = fixture.destroy_op(1);
    fixture.plant(
        "cloud_destroy_outcomes",
        &format!("INSERT INTO cloud_destroy_outcomes VALUES ({op_id},'unknown',1)"),
    );
    held.release.send(()).unwrap();
    control.destroys_settled(1).await;

    assert_eq!(control.sleep(thread(2)).await, Ok(ASLEEP));
    let before = control.snapshot().await.unwrap();
    assert!(counted(&before, 1));
    control.reconcile().await.unwrap();
    let snapshot = control.snapshot().await.unwrap();
    let refused: Vec<_> = snapshot
        .conditions
        .iter()
        .filter(|condition| matches!(condition, Condition::DestroyOutcomeRefused { .. }))
        .collect();
    assert_eq!(
        refused,
        [&Condition::DestroyOutcomeRefused { op_id, env: env(1) }]
    );
    assert!(pending(&snapshot).is_empty());
    assert_eq!(fixture.destroy_outcomes(1), ["unknown"]);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
}

// T12b, T27, K-3c-4
// Given: a closed lane whose destroy record was lost with the tail of the database
// When: the actor is started again and a person then disposes of the environment
// Then: nothing is sent by the actor itself, the environment is shown as closed before the
// restore and stays counted, and the person's destroy is confirmed
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_destroy_record_is_not_replaced() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.provider.inject(
        Op::Destroy,
        When::Before,
        CloudError::NotConfirmed { op: Op::Destroy },
    );
    close_and_reconcile(&fixture, &control, 1).await;
    control.destroys_settled(1).await;
    control.stop().await;
    fixture.lose("cloud_destroy_outcomes");
    fixture.lose("cloud_destroy_ops");

    let next = fixture.open().await;
    next.reconcile().await.unwrap();

    let snapshot = next.snapshot().await.unwrap();
    assert_eq!(
        unrecorded(&snapshot),
        [(name(1), Unrecorded::ClosedBeforeRestore)]
    );
    assert!(counted(&snapshot, 1));
    assert_eq!(state(&snapshot, 1), Ownership::Closed);
    assert_eq!(fixture.ledger_state(1), CloudIncarnationState::Closing);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);

    let observation = observe(&next).await;
    assert_eq!(
        dispose(&next, picked(&observation, env(1))).await,
        Ok(DestroyOutcomeTag::Confirmed)
    );

    let disposed = next.snapshot().await.unwrap();
    assert!(unrecorded(&disposed).is_empty());
    assert!(!counted(&disposed, 1));
    assert_eq!(
        fixture.ledger_state(1),
        CloudIncarnationState::DestroyConfirmed
    );
    assert_eq!(fixture.provider.count(Op::Destroy), 2);
}

// T13, D-3c-2
// Given: a create in flight whose environment is asleep
// When: the lane is closed and reconciled before the create is answered
// Then: nothing is destroyed until the create took effect, no wake is sent and one destroy
// follows
#[tokio::test(flavor = "multi_thread")]
async fn a_late_create_is_destroyed() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.names.push(name(1));
    fixture.provider.create_asleep();
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Create, At::AfterInner);
    let open = opening(&control, 1);
    held.entered.await.unwrap();

    close_and_reconcile(&fixture, &control, 1).await;
    let waiting = control.snapshot().await.unwrap();
    assert!(unrecorded(&waiting).is_empty());
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    held.release.send(()).unwrap();

    assert_eq!(
        open.await.unwrap(),
        opened(Some(ASLEEP), WakeStep::NotSent(ControlRefusal::Closed))
    );
    control.destroys_settled(1).await;
    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), DESTROYED);
    assert!(idle(&snapshot));
    assert_eq!(fixture.provider.count(Op::Wake), 0);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
    assert_eq!(fixture.environment_state(1).await, None);
}

// T14, R6
// Given: a wake of unknown outcome of an environment that is counted as running
// When: the lane is closed, the destroy is not confirmed and the environment is then gone
// Then: the list frees the slot and the unknown wake stays counted
#[tokio::test(flavor = "multi_thread")]
async fn a_destroy_resolves_no_start() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.provider.inject(
        Op::Wake,
        When::After,
        CloudError::OutcomeUnknown { op: Op::Wake },
    );
    assert_eq!(control.wake(thread(1)).await, Ok(OpResult::Unknown));
    control.reconcile().await.unwrap();
    assert!(counted(&control.snapshot().await.unwrap(), 1));
    fixture.provider.inject(
        Op::Destroy,
        When::Before,
        CloudError::NotConfirmed { op: Op::Destroy },
    );

    close_and_reconcile(&fixture, &control, 1).await;
    control.destroys_settled(1).await;
    assert!(counted(&control.snapshot().await.unwrap(), 1));
    fixture.local.destroy(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();

    let snapshot = control.snapshot().await.unwrap();
    assert!(!counted(&snapshot, 1));
    assert_eq!(
        fixture.start_state(&snapshot, 1, StartKind::Wake),
        Some(StartState::Unknown)
    );
}

// T16a, Q3
// Given: a destroy record without a name that names thread-4
// When: the lanes 2 and 4 are closed and a person then disposes of the one left
// Then: only the environment of lane 2 is destroyed by the actor, and the person's destroy
// of lane 4 is carried out
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_destroy_of_a_thread_stops_only_its_lane() {
    let fixture = Fixture::new();
    fixture.own(2).await;
    fixture.own(4).await;
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (41,'lane','local','BAD','thread-4',1,'lane_close',NULL,NULL,1,1)",
    );
    let control = fixture.open().await;

    fixture.close_lane(2);
    close_and_reconcile(&fixture, &control, 4).await;
    control.destroys_settled(1).await;

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 2), DESTROYED);
    assert_eq!(state(&snapshot, 4), Ownership::Quarantined);
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.environment_state(2).await, None);
    assert_eq!(fixture.environment_state(4).await, Some(EnvState::Awake));

    let observation = observe(&control).await;
    assert_eq!(
        dispose(&control, picked(&observation, env(4))).await,
        Ok(DestroyOutcomeTag::Confirmed)
    );
    let disposed = control.snapshot().await.unwrap();
    assert_eq!(state(&disposed, 4), DESTROYED);
    assert_eq!(fixture.environment_state(4).await, None);
}

// T16b, Q3
// Given: a destroy record that names neither an environment nor a thread
// When: lanes are closed and a person then disposes of one
// Then: no environment of this install is destroyed automatically, each is shown and the
// person's destroy is carried out
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_destroy_of_no_thread_stops_every_automatic_destroy() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (42,'lane','local','WORSE',x'00',1,'lane_close',NULL,NULL,1,1)",
    );
    let control = fixture.open().await;

    fixture.close_lane(1);
    close_and_reconcile(&fixture, &control, 2).await;
    control.reconcile().await.unwrap();

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(
        unrecorded(&snapshot),
        [
            (name(1), Unrecorded::AutoDestroyHalted),
            (name(2), Unrecorded::AutoDestroyHalted),
        ]
    );
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 1);

    let observation = observe(&control).await;
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Ok(DestroyOutcomeTag::Confirmed)
    );
    let disposed = control.snapshot().await.unwrap();
    assert_eq!(
        unrecorded(&disposed),
        [(name(2), Unrecorded::AutoDestroyHalted)]
    );
}

// §5.2, K-3c-2
// Given: a closed lane whose destroy is recorded already, and one whose own destroy record
// cannot be read, both written after the restore
// When: the closes are seen
// Then: nothing is sent for either, and the second is quarantined and shown
#[tokio::test(flavor = "multi_thread")]
async fn a_destroy_the_ledger_refuses_is_not_sent() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (44,'lane','local','env-1','thread-1',1,'lane_close',NULL,NULL,1,1), \
         (45,'lane','local','env-2','thread-2',1,'lane_close',NULL,NULL,1,'bad')",
    );

    fixture.close_lane(1);
    close_and_reconcile(&fixture, &control, 2).await;

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(state(&snapshot, 1), DESTROYED);
    assert_eq!(state(&snapshot, 2), Ownership::Quarantined);
    assert!(snapshot.conditions.contains(&Condition::WriteRefused {
        thread: crate::cap::ThreadKey(thread(2)),
        incarnation: 1,
        env: env(2),
    }));
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 2);
}

// T28, D-3c-4
// Given: a lane that was closed before the actor restored
// When: the actor runs and the environment is later destroyed outside
// Then: nothing is sent, the environment is shown, and its absence ends the ownership
#[tokio::test(flavor = "multi_thread")]
async fn a_close_of_before_the_restore_is_only_shown() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.close_lane(1);
    let control = fixture.open().await;

    let shown = control.snapshot().await.unwrap();
    assert_eq!(
        unrecorded(&shown),
        [(name(1), Unrecorded::ClosedBeforeRestore)]
    );
    assert!(counted(&shown, 1));
    assert_eq!(fixture.retired.calls(), [(name(1), 1)]);

    fixture.local.destroy(&id(1)).await.unwrap();
    control.reconcile().await.unwrap();

    let snapshot = control.snapshot().await.unwrap();
    assert!(unrecorded(&snapshot).is_empty());
    assert!(!counted(&snapshot, 1));
    assert_eq!(state(&snapshot, 1), ENDED_ABSENT);
    assert_eq!(fixture.rows("cloud_env_ends"), 1);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
}

// T29
// Given: a lane closed while the first list is still in flight
// When: the close is seen before that list is applied
// Then: the destroy waits for the list and is sent once
#[tokio::test(flavor = "multi_thread")]
async fn a_destroy_waits_for_the_first_list() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let held = fixture.provider.hold(Op::List, At::BeforeInner);
    let control = fixture.spawn(8);
    held.entered.await.unwrap();
    fixture.close_lane(1);
    let mut reconciling = pin!(control.reconcile());
    sent(reconciling.as_mut()).await;

    let waiting = control.snapshot().await.unwrap();
    assert_eq!(waiting.gate, Gate::AwaitingList);
    assert_eq!(state(&waiting, 1), Ownership::Closed);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
    held.release.send(()).unwrap();

    assert_eq!(reconciling.await, Ok(()));
    control.destroys_settled(1).await;
    assert_eq!(fixture.provider.count(Op::Destroy), 1);
    assert_eq!(fixture.destroy_outcomes(1), ["confirmed"]);
}

// T30a and T30b, R2
// Given: a sleep in flight, of an environment that is there or gone
// When: the lane is closed and reconciled before the sleep is answered
// Then: nothing is destroyed meanwhile; afterwards only the environment that is there is
#[tokio::test(flavor = "multi_thread")]
async fn a_destroy_waits_for_the_call_in_flight() {
    for gone in [true, false] {
        let fixture = Fixture::new();
        fixture.own(1).await;
        let control = fixture.open().await;
        if gone {
            fixture.local.destroy(&id(1)).await.unwrap();
        }
        let held = fixture.provider.hold(Op::Sleep, At::AfterInner);
        let sleep = sleeping(&control, 1);
        held.entered.await.unwrap();

        close_and_reconcile(&fixture, &control, 1).await;
        assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
        held.release.send(()).unwrap();

        if gone {
            assert_eq!(sleep.await.unwrap(), Ok(OpResult::NoOp(NoOpCause::Absent)));
            let snapshot = control.snapshot().await.unwrap();
            assert_eq!(state(&snapshot, 1), ENDED_NOT_FOUND);
            assert_eq!(fixture.provider.count(Op::Destroy), 0);
            assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
        } else {
            assert_eq!(sleep.await.unwrap(), Ok(ASLEEP));
            control.destroys_settled(1).await;
            let snapshot = control.snapshot().await.unwrap();
            assert_eq!(state(&snapshot, 1), DESTROYED);
            assert_eq!(fixture.provider.count(Op::Destroy), 1);
        }
    }
}

// T30c, R2
// Given: a destroy whose record failed, of an environment that is then destroyed outside
// When: a list shows the absence before the record can be written
// Then: the ownership ends and no destroy is recorded or sent afterwards
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_drops_an_environment_that_is_gone() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let failing = fixture.fail_inserts("cloud_destroy_ops");
    close_and_reconcile(&fixture, &control, 1).await;
    fixture.local.destroy(&id(1)).await.unwrap();

    control.reconcile().await.unwrap();
    assert_eq!(state(&control.snapshot().await.unwrap(), 1), ENDED_ABSENT);
    drop(failing);
    control.reconcile().await.unwrap();

    assert!(unrecorded(&control.snapshot().await.unwrap()).is_empty());
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
}

// T33b, K-3c-9
// Given: a lane closed after a later restore of the same database
// When: it is reconciled
// Then: the refused record halts the actor and neither a destroy nor a list is sent
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_restore_halts_at_the_destroy_record() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.close_lane(1);
    fixture.store.begin_cloud_restore(9).unwrap().unwrap();
    let lists = fixture.provider.count(Op::List);
    let halted = Err(ControlRefusal::Halted(HaltCause::StaleEpoch));

    assert_eq!(control.reconcile().await, halted);

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(snapshot.gate, Gate::Halted(HaltCause::StaleEpoch));
    assert_eq!(control.reconcile().await, halted);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.provider.count(Op::List), lists);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);
}

// T36
// Given: a create that may have taken effect
// When: the lane is closed and a person then disposes of the environment
// Then: nothing is destroyed automatically, the environment is shown as unproven and the
// person's destroy is carried out
#[tokio::test(flavor = "multi_thread")]
async fn an_unproven_create_is_not_destroyed() {
    let fixture = Fixture::new();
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

    close_and_reconcile(&fixture, &control, 1).await;
    control.reconcile().await.unwrap();

    let snapshot = control.snapshot().await.unwrap();
    assert_eq!(
        unrecorded(&snapshot),
        [(name(1), Unrecorded::CreateUnproven)]
    );
    assert_eq!(state(&snapshot, 1), Ownership::Closed);
    assert_eq!(fixture.environment_state(1).await, Some(EnvState::Awake));
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.rows("cloud_destroy_ops"), 0);

    let observation = observe(&control).await;
    assert_eq!(
        dispose(&control, picked(&observation, env(1))).await,
        Ok(DestroyOutcomeTag::Confirmed)
    );
    let disposed = control.snapshot().await.unwrap();
    assert_eq!(state(&disposed, 1), DESTROYED);
    assert!(unrecorded(&disposed).is_empty());
    assert_eq!(fixture.environment_state(1).await, None);
}
