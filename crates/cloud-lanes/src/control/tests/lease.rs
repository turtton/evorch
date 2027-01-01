//! Who is granted a lease, and the times the ledger records (T1, T2, T15(f) and T21).

use cloud::{CloudError, CloudProvider as _, CreateSpec, EnvironmentName, Op};
use config::CloudProviderKind;
use storage::cloud_ledger::{DestroyOutcomeTag, ProviderTag, StartKindTag, StartOutcomeTag};

use super::support::*;
use crate::cap::{EnvKey, RunKey};
use crate::control::actor::{ControlRefusal, HaltCause};
use crate::control::gate::{GateRead, HeldState};
use crate::control::{AutoSleepOffReason, Condition, EnvClass};

fn running() -> GateRead {
    held_by("call-1", HeldState::Running)
}

async fn refused(
    control: &crate::control::actor::CloudControl,
    lane: u32,
) -> Option<ControlRefusal> {
    lease(control, lane).await.err()
}

fn orphan() -> EnvKey {
    EnvKey {
        provider: CloudProviderKind::Local,
        name: EnvironmentName::new("orphan-1").unwrap(),
    }
}

// T1
// Given: a clock whose wall time is set
// When: the actor restores, opens, wakes, disposes, destroys, ends and waives
// Then: every row it wrote has that time
#[tokio::test(flavor = "multi_thread")]
async fn the_ledger_records_the_time_of_the_clock() {
    const NOW: i64 = 123_456_789;
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    for lane in [2, 3, 4] {
        fixture.own(lane).await;
    }
    fixture.bind(5, ProviderTag::Local);
    fixture.incarnate(5);
    let unresolved = fixture.start(5, StartKindTag::Create, None);
    fixture.clock.set_wall(NOW);
    let control = fixture.open().await;

    assert!(control.open(thread(1)).await.is_ok());
    control.sleep(thread(1)).await.unwrap();
    control.wake(thread(1)).await.unwrap();
    let observation = observe(&control).await;
    let env1 = observation
        .environments
        .keys()
        .find(|env| env.name.as_str().starts_with("fresh-"))
        .unwrap()
        .clone();
    let disposed = dispose(&control, picked(&observation, env1)).await;
    assert_eq!(disposed, Ok(DestroyOutcomeTag::Confirmed));
    fixture.close_lane(2);
    control.reconcile().await.unwrap();
    control.destroys_settled(2).await;
    fixture.local.destroy(&id(3)).await.unwrap();
    control.reconcile().await.unwrap();
    let spec = CreateSpec {
        name: orphan().name,
    };
    fixture.local.create(&spec).await.unwrap();
    let observation = observe(&control).await;
    let disposed = dispose(&control, picked(&observation, orphan())).await;
    assert_eq!(disposed, Ok(DestroyOutcomeTag::Confirmed));
    let waived = crate::cap::ObligationId::Start(crate::cap::OpRef {
        thread: crate::cap::ThreadKey(unresolved.thread_id),
        incarnation: 1,
        op: crate::cap::OpId(unresolved.op_id),
        kind: crate::cap::StartKind::Create,
    });
    control.waive(human(), waived).await.unwrap();

    // What the fixture wrote itself has times below 100.
    for (table, column) in [
        ("cloud_restores", "at_ns"),
        ("cloud_incarnations", "created_at_ns"),
        ("cloud_start_ops", "recorded_at_ns"),
        ("cloud_start_outcomes", "at_ns"),
        ("cloud_destroy_ops", "recorded_at_ns"),
        ("cloud_destroy_outcomes", "at_ns"),
        ("cloud_env_ends", "at_ns"),
        ("cloud_waivers", "at_ns"),
    ] {
        let from = |rest: String| fixture.rows(&format!("{table} WHERE {column}{rest}"));
        assert!(
            from(format!("={NOW}")) > 0,
            "{table} has no row of the actor"
        );
        assert_eq!(from(format!(">100 AND {column}<>{NOW}")), 0, "{table}");
    }
    assert_eq!(
        fixture.rows(&format!("cloud_destroy_ops WHERE recorded_at_ns={NOW}")),
        3
    );
}

// T2
// Given: lanes whose environments are awake, asleep or not theirs to use in each way
// When: a lease is asked on each, and on the usable one while something goes on with it
// Then: only an environment known to be awake, owned and left alone by everything is leased
#[tokio::test(flavor = "multi_thread")]
async fn a_lease_is_granted_only_on_an_owned_awake_environment() {
    let mut fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own_asleep(2).await;
    for (lane, outcome) in [(3, None), (4, Some(StartOutcomeTag::NoOp))] {
        fixture.bind(lane, ProviderTag::Local);
        fixture.incarnate(lane);
        fixture.start(lane, StartKindTag::Create, outcome);
    }
    fixture.own(5).await;
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (41,'lane','local','BAD','thread-5',1,'lane_close',NULL,NULL,1,1)",
    );
    fixture.bind(6, ProviderTag::Fly);
    fixture.incarnate(6);
    fixture.own(7).await;
    fixture.close_lane(7);
    for lane in [8, 9, 10] {
        fixture.own(lane).await;
    }
    let control = fixture.open().await;

    let first = lease(&control, 1).await.unwrap();
    for (lane, refusal) in [
        (2, ControlRefusal::NotAwake),
        (3, ControlRefusal::OwnershipUnproven),
        (4, ControlRefusal::NotOpened),
        (5, ControlRefusal::Quarantined),
        (6, ControlRefusal::OtherProvider),
        (7, ControlRefusal::Closed),
        (99, ControlRefusal::NotOpened),
    ] {
        assert_eq!(refused(&control, lane).await, Some(refusal), "lane {lane}");
    }
    assert_eq!(
        control.lease(thread(1), 2).await.err(),
        Some(ControlRefusal::Quarantined)
    );

    fixture.retired.close_for_test(8);
    assert_eq!(
        refused(&control, 8).await,
        Some(ControlRefusal::SessionsClosed)
    );

    let sleep = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(9)).await }
    });
    sleep.entered.await.unwrap();
    assert_eq!(refused(&control, 9).await, Some(ControlRefusal::Busy));
    sleep.release.send(()).unwrap();
    assert_eq!(sleeping.await.unwrap(), Ok(ASLEEP));
    assert_eq!(refused(&control, 9).await, Some(ControlRefusal::NotAwake));

    fixture.local.destroy(&id(10)).await.unwrap();
    control.reconcile().await.unwrap();
    assert_eq!(refused(&control, 10).await, Some(ControlRefusal::Ended));

    assert_eq!(fixture.leases.state(&thread(1), 1).unwrap().live, 1);
    drop(first);
    fixture.close_storage();
    let halted = ControlRefusal::Halted(HaltCause::StorageClosed);
    assert_eq!(control.reconcile().await, Err(halted));
    assert_eq!(refused(&control, 1).await, Some(halted));
    control.stop().await;
    assert_eq!(refused(&control, 1).await, Some(ControlRefusal::Stopped));
}

// T2, T15(f), CA-3
// Given: an owned awake environment whose binding breaks after the restore, next to a sound one
// When: the idle time passes
// Then: the first is left alone, shown so and refused a lease; the sound one is leased
#[tokio::test(flavor = "multi_thread")]
async fn a_binding_found_unreadable_refuses_leases() {
    let (fixture, control) = owning(&[1, 2]).await;
    fixture.gate.set(2, running());
    fixture.plant(
        "cloud_environments",
        "UPDATE cloud_environments SET destroy_reason='bad' WHERE thread_id='thread-1'",
    );
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.answers == 2).await;

    assert!(matches!(
        about(&control, 1).await[..],
        [Condition::AutoSleepOff {
            reason: AutoSleepOffReason::BindingUnreadable,
            ..
        }]
    ));
    assert_eq!(
        refused(&control, 1).await,
        Some(ControlRefusal::Quarantined)
    );
    assert_eq!(fixture.leases.state(&thread(1), 1).unwrap().live, 0);
    let second = lease(&control, 2).await.unwrap();
    fixture.clock.advance(secs(36_000));
    quiet(&control).await;
    assert_eq!(fixture.gate.reads(1), 1);
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    drop(second);
}

// T15(f)
// Given: one environment whose binding cannot be read and a sound one
// When: the idle time passes
// Then: the sound one is put to sleep and the other is never read again
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_binding_does_not_stop_the_other_lane() {
    let (fixture, control) = owning(&[1, 2]).await;
    fixture.plant(
        "cloud_environments",
        "UPDATE cloud_environments SET destroy_reason='bad' WHERE thread_id='thread-1'",
    );
    fixture.clock.advance_to(secs(120));
    control.events_when(|events| events.slept == 1).await;
    fixture.clock.advance(secs(36_000));
    quiet(&control).await;
    assert_eq!((fixture.gate.reads(1), fixture.gate.reads(2)), (1, 1));
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
    assert_eq!(
        fixture.environment_state(2).await,
        Some(cloud::EnvState::Asleep)
    );
}

// T21
// Given: a lease on an environment
// When: a person disposes of it, and the lease is dropped later
// Then: the key takes no more notes and leaves the book with the drop
#[tokio::test(flavor = "multi_thread")]
async fn a_retired_key_leaves_the_book_with_its_last_lease() {
    let (fixture, control) = owning(&[1]).await;
    let held = lease(&control, 1).await.unwrap();
    let observation = observe(&control).await;
    let disposed = dispose(&control, picked(&observation, env(1))).await;
    assert_eq!(disposed, Ok(DestroyOutcomeTag::Confirmed));

    fixture.leases.note_gate(&thread(1), 1, running());
    let state = fixture.leases.state(&thread(1), 1).unwrap();
    assert_eq!((state.live, state.gate.hold.is_none()), (1, true));
    drop(held);
    assert!(fixture.leases.state(&thread(1), 1).is_none());
}

// T21
// Given: an orphan whose destroy by a person is not confirmed
// When: the next list shows it
// Then: a row names it now: it is no longer unattributed
#[tokio::test(flavor = "multi_thread")]
async fn a_disposed_orphan_is_named_without_a_restart() {
    let fixture = Fixture::new();
    let spec = CreateSpec {
        name: orphan().name,
    };
    fixture.local.create(&spec).await.unwrap();
    let control = fixture.open().await;
    let unattributed = RunKey::Env(orphan());
    let before = control.snapshot().await.unwrap();
    assert!(before.unattributed.contains(&unattributed));

    let unconfirmed = CloudError::NotConfirmed { op: Op::Destroy };
    fixture
        .provider
        .inject(Op::Destroy, When::Before, unconfirmed);
    let observation = current(&control).await;
    let disposed = dispose(&control, picked(&observation, orphan())).await;
    assert_eq!(disposed, Ok(DestroyOutcomeTag::NotConfirmed));

    let observation = observe(&control).await;
    assert_eq!(
        observation.environments[&orphan()].class,
        EnvClass::Disposed
    );
    let after = control.snapshot().await.unwrap();
    assert!(!after.unattributed.contains(&unattributed));
}

// T21
// Given: an environment whose sessions were closed and a ceiling of 0
// When: a wake is asked
// Then: it is refused at once and does not wait for a slot
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_session_is_refused_before_the_wait_for_a_slot() {
    let fixture = Fixture::new();
    fixture.own_asleep(1).await;
    let control = fixture.open().await;
    fixture.retired.close_for_test(1);
    fixture.limits.set_user(0);

    assert_eq!(
        control.wake(thread(1)).await,
        Err(ControlRefusal::SessionsClosed)
    );
    assert!(idle(&control.snapshot().await.unwrap()));
}
