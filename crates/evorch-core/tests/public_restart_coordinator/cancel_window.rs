//! #886 at the public leaf: the coordinator's own cancellation waits for the
//! writer ACK while neither the public nor the core guard is held, so status,
//! a resent Cancel and a join are answered inside that window, not after it.
use super::{fixture::*, result};
use evorch_core::restart::{
    RestartCoordinator, RestartPhase as CorePhase, public::PublicRestartCoordinator,
};
use std::sync::{Arc, Mutex, atomic::Ordering, mpsc};
use workbench_host::admin::{AdminFacade, AdminFailure, AdminIntent};
use workbench_protocol::{
    errors::{ErrorCode, ErrorDetails},
    namespaces::lifecycle::{
        AdminOutcome, LifecycleCommand, LifecycleReply, RestartPhase,
        restart::{
            CancelRestart, RestartCommand, RestartFailureReason, RestartRefusalReason, RestartReply,
        },
    },
    wire::Revision,
};

async fn core_phase(f: &Fixture, expected: CorePhase) {
    let mut changes = f.core.subscribe();
    while f.core.snapshot().phase != expected {
        changes.changed().await.unwrap();
    }
}

/// A restart whose cancellation must durably invalidate a queued admission.
async fn owner_with_queued_run(f: &Fixture) -> runtime::RunId {
    result(f, f.request("owner").await).await.unwrap();
    core_phase(f, CorePhase::WaitingSafePoint).await;
    f.host.runtime.delegate_background(
        runtime::Role::Worker,
        "queued behind the restart".into(),
        Default::default(),
    )
}

/// Cancel the current attempt at its current revision. The preparation worker
/// may republish an unchanged phase at any time, which only makes the
/// revision stale: such a conflict changes nothing, so it is retried. Each
/// intent is reported before it is executed.
fn cancel_current(
    core: &RestartCoordinator,
    leaf: &PublicRestartCoordinator,
    op: &str,
    tried: &mpsc::Sender<AdminIntent>,
) -> Result<AdminOutcome, AdminFailure> {
    loop {
        let snapshot = core.snapshot();
        let intent = LifecycleCommand::Restart(RestartCommand::Cancel(CancelRestart {
            restart_id: id(snapshot.to_dto().restart_id.unwrap().as_str()),
            expected_core_epoch: EPOCH,
            expected_revision: Revision(snapshot.revision),
            operation_id: id(op),
        }));
        let _ = tried.send(intent.clone());
        match leaf.cancel(&intent) {
            Err(failure) if failure.code == ErrorCode::Conflict => continue,
            outcome => return outcome,
        }
    }
}

/// A synchronous caller off the executor. Cancellation replays queued work,
/// which spawns onto this runtime.
fn caller<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _entered = runtime.enter();
        call()
    })
}

/// Hold the canceller after it sent the save for `run` and before it reads
/// the ACK, until the returned sender drops. This composition's writer
/// requests pass through an admission that a paused writer would also block,
/// so the writer itself keeps running.
fn hold_save(
    writer: &storage::StorageHandle,
    run: runtime::RunId,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (sent, held) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let run = run.to_string();
    writer.observe_resume_intent_sent_for_test(Arc::new(move |saved: &str| {
        if saved == run {
            let _ = sent.send(());
            // Returns at once after the release was dropped.
            let _ = wait.lock().unwrap().recv();
        }
    }));
    (held, release)
}

fn status_phase(view: workbench_host::admin::AdminView) -> (RestartPhase, Option<String>) {
    let LifecycleReply::Restart(RestartReply::Status(status)) = view else {
        panic!("expected a restart status")
    };
    (
        status.status.phase,
        status.status.restart_id.map(|id| id.as_str().to_owned()),
    )
}

// The held canceller and the controller stay off the executor; inspection
// runs on the blocking thread through the runtime handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_cancel_waits_for_the_ack_without_holding_the_public_guard() {
    let f = Fixture::new().await;
    // Keeps the attempt waiting for safe points after its runtime attempt began.
    let hold = f.host.runtime.producer_gate().try_enter().unwrap();
    let queued = owner_with_queued_run(&f).await;
    let attempt = f.core.snapshot().id.unwrap();
    let public = f.core.snapshot().to_dto().restart_id.unwrap();
    let late = command(f.request("late").await);
    let (held, release) = hold_save(&f.host.composition.storage_writer, queued);
    let leaf = f.leaf.clone();
    let core = f.core.clone();
    let verified = f.connection.verified.clone();
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let (tried, intents) = mpsc::channel();
        let canceller = {
            let leaf = leaf.clone();
            caller(move || cancel_current(&core, &leaf, "cancel", &tried))
        };
        held.recv().unwrap();
        let cancel = intents.try_iter().last().unwrap();
        let expected = (RestartPhase::Cancelling, Some(public.as_str().to_owned()));
        assert_eq!(status_phase(leaf.status(&verified).unwrap()), expected);
        assert_eq!(
            status_phase(leaf.status_for(&verified, &id("owner")).unwrap()),
            expected
        );
        // A resend of the Cancel being executed is a conflict, not a wait.
        assert_eq!(leaf.cancel(&cancel).unwrap_err().code, ErrorCode::Conflict);
        // A new operation cannot join the attempt being cancelled.
        let refusal = handle
            .block_on(leaf.inspect(&late, &verified))
            .err()
            .unwrap();
        assert_eq!(
            refusal.details,
            Some(ErrorDetails::RestartRefusal {
                reason: RestartRefusalReason::ObservationChanged,
            })
        );
        drop(release);
        assert_eq!(canceller.join().unwrap().unwrap(), AdminOutcome::Cancelled);
        // Once recorded, the same Cancel reads back as cancelled.
        assert_eq!(leaf.cancel(&cancel).unwrap(), AdminOutcome::Cancelled);
    })
    .await
    .unwrap();
    assert_eq!(f.core.snapshot().phase, CorePhase::Running);
    f.service.wait_operation_inactive("owner").await;
    let owner = f.status_for("owner").await.diagnostic.unwrap();
    assert_eq!(owner.reason, Some(RestartFailureReason::Cancelled));
    assert!(f.status_for("late").await.diagnostic.is_none());
    assert_eq!(
        f.host.runtime.wait(queued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    // A later generation is independent of the settled one.
    result(&f, f.request("next").await).await.unwrap();
    let next = f.core.snapshot().id.unwrap();
    assert_ne!(next, attempt);
    core_phase(&f, CorePhase::WaitingSafePoint).await;
    let (core, leaf) = (f.core.clone(), f.leaf.clone());
    let cancelled = tokio::task::spawn_blocking(move || {
        cancel_current(&core, &leaf, "cancel-next", &mpsc::channel().0)
    })
    .await
    .unwrap();
    assert_eq!(cancelled.unwrap(), AdminOutcome::Cancelled);
    f.service.wait_operation_inactive("next").await;
    let next = f.status_for("next").await.diagnostic.unwrap();
    assert_eq!(next.reason, Some(RestartFailureReason::Cancelled));
    assert_ne!(next.restart_id, owner.restart_id);
    drop(hold);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_inspected_before_the_cancellation_is_refused_at_commit() {
    let mut f = Fixture::new().await;
    // Keeps the attempt waiting for safe points after its runtime attempt began.
    let hold = f.host.runtime.producer_gate().try_enter().unwrap();
    let queued = owner_with_queued_run(&f).await;
    // The joiner passed inspection; its Start audit holds it before commit.
    f.port.hold.store(2, Ordering::SeqCst);
    let joiner = f.submit(command(f.request("joiner").await)).unwrap();
    f.event(2, "joiner").await;
    // The writer stays free for the joiner's audit.
    let (saved, go) = hold_save(&f.host.composition.storage_writer, queued);
    let canceller = {
        let (core, leaf) = (f.core.clone(), f.leaf.clone());
        caller(move || cancel_current(&core, &leaf, "cancel", &mpsc::channel().0))
    };
    tokio::task::spawn_blocking(move || saved.recv().unwrap())
        .await
        .unwrap();
    f.port.release();
    let refusal = joiner.await.unwrap().unwrap_err();
    assert_eq!(
        refusal.details,
        Some(ErrorDetails::RestartRefusal {
            reason: RestartRefusalReason::ObservationChanged,
        })
    );
    assert_eq!(f.core.snapshot().phase, CorePhase::Cancelling);
    drop(go);
    let cancelled = tokio::task::spawn_blocking(move || canceller.join().unwrap())
        .await
        .unwrap();
    assert_eq!(cancelled.unwrap(), AdminOutcome::Cancelled);
    f.service.wait_operation_inactive("joiner").await;
    f.service.wait_operation_inactive("owner").await;
    // No alias was created for the refused join.
    assert!(f.status_for("joiner").await.diagnostic.is_none());
    let owner = f.status_for("owner").await.diagnostic.unwrap();
    assert_eq!(owner.reason, Some(RestartFailureReason::Cancelled));
    assert_eq!(
        f.host.runtime.wait(queued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    drop(hold);
    f.shutdown().await;
}
