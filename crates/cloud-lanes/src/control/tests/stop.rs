//! Stopping the actor, and waivers (S12 and S14).

use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::atomic::Ordering;
use std::task::Poll;

use cloud::{EnvState, Op};
use storage::cloud_ledger::StartKindTag;

use super::support::*;
use crate::cap::{ObligationId, OpId, OpRef, StartKind, StartState, ThreadKey, WaiveError};
use crate::control::actor::ControlRefusal;
use crate::control::{Condition, OpResult};
use crate::ledger::{HumanSurface, HumanWaiver};

/// Runs a request up to its first wait, which is after it was sent to the actor.
async fn sent<T>(request: Pin<&mut impl Future<Output = T>>) {
    let mut request = Some(request);
    std::future::poll_fn(|context| {
        let request = request.take().unwrap();
        assert!(request.poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
}

fn human() -> HumanWaiver {
    HumanWaiver::new(HumanSurface::Cli, "client".into()).unwrap()
}

// S12, R8
// Given: a wake of unknown outcome
// When: it is waived while the ledger cannot record the waiver, and again once it can
// Then: it stays counted until the waiver is committed, and cannot be waived twice
#[tokio::test(flavor = "multi_thread")]
async fn waiver_commits_then_waives() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let wake = fixture.start(1, StartKindTag::Wake, None);
    let control = fixture.open().await;
    let failing = fixture.fail_inserts("cloud_waivers");

    assert_eq!(
        control.waive(human(), wake_of(&wake)).await,
        Err(ControlRefusal::Storage)
    );
    assert_eq!(fixture.rows("cloud_waivers"), 0);
    let unwaived = control.snapshot().await.unwrap();
    assert_eq!(obligation(&unwaived, &wake), StartState::Unknown);

    drop(failing);
    let report = control.waive(human(), wake_of(&wake)).await.unwrap();
    assert!(report.still_counted, "the environment still runs");
    assert_eq!(fixture.rows("cloud_waivers"), 1);
    let waived = control.snapshot().await.unwrap();
    assert!(matches!(obligation(&waived, &wake), StartState::Waived(_)));
    assert_eq!(
        control.waive(human(), wake_of(&wake)).await,
        Err(ControlRefusal::Waive(WaiveError::AlreadyWaived))
    );
}

// Given: an unknown start written after the restore of the actor
// When: it is waived
// Then: the waiver is committed, the cap refuses it and that is shown
#[tokio::test(flavor = "multi_thread")]
async fn a_waiver_the_cap_refuses_is_shown() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    fixture.plant(
        "cloud_start_ops",
        "INSERT INTO cloud_start_ops VALUES (7,'thread-1',1,'wake','local','env-1','p',1,1)",
    );
    let id = ObligationId::Start(OpRef {
        thread: ThreadKey(thread(1)),
        incarnation: 1,
        op: OpId(7),
        kind: StartKind::Wake,
    });

    assert_eq!(
        control.waive(human(), id.clone()).await,
        Err(ControlRefusal::Waive(WaiveError::NotFound))
    );
    assert_eq!(fixture.rows("cloud_waivers"), 1);
    let conditions = control.snapshot().await.unwrap().conditions;
    assert!(conditions.contains(&Condition::WaiverNotApplied { id }));
}

// S14 (i)
// Given: a sleep held before it reaches the provider
// When: the actor is stopped
// Then: the call is dropped before the stop returns, answered as unknown and never sent
#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_every_task() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.open().await;
    let held = fixture.provider.hold(Op::Sleep, At::BeforeInner);
    let sleeping = tokio::spawn({
        let control = control.clone();
        async move { control.sleep(thread(1)).await }
    });
    held.entered.await.unwrap();

    control.stop().await;
    assert!(held.dropped.load(Ordering::SeqCst));
    let _ = held.release.send(());

    assert_eq!(sleeping.await.unwrap(), Ok(OpResult::Unknown));
    assert_eq!(fixture.environment_state(1).await, Some(EnvState::Awake));
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Stopped));
    control.stop().await;
}

// S14 (ii)
// Given: an actor held inside a decision of the cap, with its mailbox of one full
// When: it is stopped
// Then: a further request is refused as busy, the stop arrives all the same and the queued
// request is answered as stopped
#[tokio::test(flavor = "multi_thread")]
async fn stop_arrives_when_the_mailbox_is_full() {
    let fixture = Fixture::new();
    fixture.own(1).await;
    let control = fixture.spawn(1);
    control.reconcile().await.unwrap();
    let (held, release) = fixture.limits.block();
    let reconciling = tokio::spawn({
        let control = control.clone();
        async move { control.reconcile().await }
    });
    held.await.unwrap();

    let mut queued = pin!(control.sleep(thread(1)));
    sent(queued.as_mut()).await;
    assert_eq!(control.sleep(thread(1)).await, Err(ControlRefusal::Busy));
    let mut stopping = pin!(control.stop());
    sent(stopping.as_mut()).await;
    release.send(()).unwrap();

    stopping.await;
    assert_eq!(queued.await, Err(ControlRefusal::Stopped));
    assert_eq!(reconciling.await.unwrap(), Ok(()));
    assert_eq!(fixture.provider.count(Op::Sleep), 0);
}

// Given: an actor whose every handle is dropped while a list is in flight
// When: nothing refers to it any more
// Then: it ends the call
#[tokio::test(flavor = "multi_thread")]
async fn dropping_every_handle_stops_the_actor() {
    let fixture = Fixture::new();
    let control = fixture.open().await;
    let mut held = fixture.provider.hold(Op::List, At::BeforeInner);
    let reconciling = tokio::spawn({
        let control = control.clone();
        async move { control.reconcile().await }
    });
    (&mut held.entered).await.unwrap();

    reconciling.abort();
    drop(control);

    // Resolves when the held call, and with it its end of the channel, is dropped.
    held.release.closed().await;
    assert!(held.dropped.load(Ordering::SeqCst));
}
