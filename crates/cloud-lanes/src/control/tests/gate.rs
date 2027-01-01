//! What the actor does before its first list, after a halt and for rows it cannot read (S7,
//! S8, S13 and S15).

use cloud::{CloudProvider as _, Op};
use config::CloudProviderKind;
use storage::cloud_ledger::{ProviderTag, StartKindTag};

use super::support::*;
use crate::cap::{ObligationId, OpId, OpRef, StartKind, ThreadKey};
use crate::control::actor::{ControlRefusal, Gate, HaltCause};
use crate::control::{AutoDestroyScope, Condition, OpResult};
use crate::ledger::{HumanSurface, HumanWaiver};

fn human() -> HumanWaiver {
    HumanWaiver::new(HumanSurface::Cli, "client".into()).unwrap()
}

fn no_obligation() -> ObligationId {
    ObligationId::Start(OpRef {
        thread: ThreadKey(thread(1)),
        incarnation: 1,
        op: OpId(1),
        kind: StartKind::Wake,
    })
}

// S7
// Given: a ledger with a start whose operation ID no build can have written
// When: the actor starts and is asked to sleep, waive and reconcile
// Then: it is halted and the provider is not called at all
#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_ledger_halts_without_sending() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Local);
    fixture.plant(
        "cloud_start_ops",
        "INSERT INTO cloud_start_ops VALUES (0,'thread-1',1,'create','local','env-1','p',1,1)",
    );
    let control = fixture.spawn(8);
    let halted = ControlRefusal::Halted(HaltCause::LedgerCorrupt);

    assert_eq!(control.sleep(thread(1)).await, Err(halted));
    assert_eq!(control.waive(human(), no_obligation()).await, Err(halted));
    assert_eq!(control.reconcile().await, Err(halted));
    assert_eq!(
        control.snapshot().await.unwrap().gate,
        Gate::Halted(HaltCause::LedgerCorrupt)
    );
    assert_eq!(fixture.provider.calls(), []);
}

// S8
// Given: a provider whose list fails
// When: a sleep and a waiver are asked for, and the list is asked again once it works
// Then: they are not ready and nothing is sent until a list was applied
#[tokio::test(flavor = "multi_thread")]
async fn nothing_moves_before_the_first_list() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.provider.fail(Op::List);
    let control = fixture.spawn(8);

    control.reconcile().await.unwrap();
    assert_eq!(
        control.sleep(thread(1)).await,
        Err(ControlRefusal::NotReady)
    );
    assert_eq!(
        control.waive(human(), no_obligation()).await,
        Err(ControlRefusal::NotReady)
    );
    let shut = control.snapshot().await.unwrap();
    assert_eq!(shut.gate, Gate::AwaitingList);
    assert!(shut.conditions.contains(&Condition::ListFailed));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);

    fixture.provider.heal(Op::List);
    control.reconcile().await.unwrap();
    let open = control.snapshot().await.unwrap();
    assert_eq!(open.gate, Gate::Open);
    assert!(!open.conditions.contains(&Condition::ListFailed));
}

// S13, R5
// Given: a lane whose binding, one whose incarnation, one whose destroy name and one whose end
// provider cannot be read, a destroy naming neither thread nor environment and a broken
// destroy outcome, next to an owned lane and a local one
// When: the lanes are asked to sleep and the ledger is reconciled
// Then: only the sound lane is sent anything, every broken row is shown with what it can
// still tell, and no end is recorded for the others
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_row_stops_only_its_lane() {
    let fixture = Fixture::new();
    for lane in [1, 2, 4, 5] {
        fixture.own(lane).await;
    }
    fixture.bind(3, ProviderTag::Local);
    fixture.incarnate(3);
    fixture.create_environment(3).await;
    fixture.plant(
        "cloud_environments",
        "UPDATE cloud_environments SET destroy_reason='bad' WHERE thread_id='thread-1'",
    );
    fixture.plant(
        "cloud_incarnations",
        "UPDATE cloud_incarnations SET env_name='BAD' WHERE thread_id='thread-3'",
    );
    fixture.plant(
        "cloud_destroy_ops",
        "INSERT INTO cloud_destroy_ops(op_id,form,provider,env_name,thread_id,incarnation,\
         origin,surface,client_id,epoch,recorded_at_ns) VALUES \
         (41,'lane','local','BAD','thread-4',1,'lane_close',NULL,NULL,1,1), \
         (42,'lane','local','WORSE',x'00',1,'lane_close',NULL,NULL,1,1)",
    );
    fixture.plant(
        "cloud_env_ends",
        "INSERT INTO cloud_env_ends VALUES ('mars','env-5','thread-5',1,'absent',1,1)",
    );
    fixture.plant(
        "cloud_destroy_outcomes",
        "INSERT INTO cloud_destroy_outcomes VALUES (43,'bad',1)",
    );
    let control = fixture.open().await;

    assert!(matches!(
        control.sleep(thread(2)).await,
        Ok(OpResult::Effect { .. })
    ));
    for lane in [1, 3, 4, 5] {
        assert_eq!(
            control.sleep(thread(lane)).await,
            Err(ControlRefusal::Quarantined),
            "lane {lane}"
        );
    }
    assert_eq!(
        control.sleep(thread(9)).await,
        Err(ControlRefusal::NotCloud)
    );
    for lane in [1, 3, 4, 5] {
        fixture.local.destroy(&id(lane)).await.unwrap();
    }
    control.reconcile().await.unwrap();

    assert_eq!(fixture.provider.count(Op::Sleep), 1);
    assert_eq!(fixture.rows("cloud_env_ends"), 1);
    let conditions = control.snapshot().await.unwrap().conditions;
    let row = |table, thread: Option<u32>, provider, env: Option<u32>, op_id| {
        Condition::UnreadableOwnershipRow {
            table,
            thread_id: thread.map(super::support::thread),
            provider,
            env_name: env.map(name),
            op_id,
        }
    };
    let local = Some(ProviderTag::Local);
    for expected in [
        row("cloud_destroy_ops", Some(4), local, None, Some(41)),
        row("cloud_destroy_ops", None, local, None, Some(42)),
        row("cloud_env_ends", Some(5), None, Some(5), None),
        row("cloud_destroy_outcomes", None, None, None, Some(43)),
        Condition::AutoDestroyHalted(AutoDestroyScope::Thread(ThreadKey(thread(4)))),
        Condition::AutoDestroyHalted(AutoDestroyScope::Install),
    ] {
        assert!(conditions.contains(&expected), "{expected:?}");
    }
}

// S15
// Given: an owned environment that is gone, another with a sleep in flight and a later restore
// of the same database
// When: the end of the first is to be recorded
// Then: the actor halts, ends the call in flight as unknown and sends nothing afterwards
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_restore_halts_at_the_end_write() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    fixture.own(2).await;
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(2)).await }
    });
    held.entered.await.unwrap();
    fixture.store.begin_cloud_restore(9).unwrap().unwrap();
    fixture.local.destroy(&id(1)).await.unwrap();
    let halted = ControlRefusal::Halted(HaltCause::StaleEpoch);

    assert_eq!(control.reconcile().await, Err(halted));
    assert_eq!(sleeping.await.unwrap(), Ok(OpResult::Unknown));
    held.dropped.await.unwrap();
    assert_eq!(control.sleep(thread(2)).await, Err(halted));
    assert_eq!(control.reconcile().await, Err(halted));
    assert_eq!(control.waive(human(), no_obligation()).await, Err(halted));
    assert_eq!(fixture.provider.count(Op::Sleep), 1);
    assert_eq!(fixture.rows("cloud_env_ends"), 0);
    let snapshot = control.snapshot().await.unwrap();
    assert!(snapshot.cap.tickets.is_empty() && snapshot.cap.reservations.is_empty());
}

// Given: an open actor whose storage was closed
// When: it reads the bindings
// Then: it halts
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_storage_halts() {
    let mut fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.close_storage();
    let halted = ControlRefusal::Halted(HaltCause::StorageClosed);

    assert_eq!(control.reconcile().await, Err(halted));
    assert_eq!(control.sleep(thread(1)).await, Err(halted));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}

// R5, D-4
// Given: a lane bound to a provider the actor does not control
// When: it is asked to sleep
// Then: nothing is sent and its sessions are not closed, even after it was closed
#[tokio::test(flavor = "multi_thread")]
async fn another_providers_lane_is_left_alone() {
    let fixture = Fixture::new();
    fixture.bind(1, ProviderTag::Fly);
    fixture.incarnate(1);
    fixture.start(1, StartKindTag::Create, None);
    let control = fixture.open().await;

    assert_eq!(
        control.sleep(thread(1)).await,
        Err(ControlRefusal::OtherProvider)
    );
    fixture.close_lane(1);
    control.reconcile().await.unwrap();

    assert_eq!(fixture.provider.count(Op::Sleep), 0);
    assert_eq!(fixture.provider.count(Op::Destroy), 0);
    assert_eq!(fixture.retired.calls(), []);
    let snapshot = control.snapshot().await.unwrap();
    assert!(
        snapshot
            .owned
            .incarnations
            .values()
            .all(|entry| entry.env.provider == CloudProviderKind::Fly)
    );
}
