//! #886 at the public leaf: the coordinator's own cancellation waits for the
//! writer ACK while neither the public nor the core guard is held, so status,
//! a resent Cancel and a join are answered inside that window, not after it.
use super::{fixture::*, result};
use evorch_core::restart::{
    RestartCoordinator, RestartPhase as CorePhase, public::PublicRestartCoordinator,
};
use std::sync::{Arc, Mutex, atomic::Ordering, mpsc};
use storage::admin_audit::{AuditOutcome, AuditState::Finished};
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

/// Holds its first call until released, so the run making it is a live
/// restart blocker; later calls answer at once.
#[derive(Default)]
struct HeldFirstCall {
    checkpoint: model::Model,
    calls: std::sync::atomic::AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl runtime::AgentModel for HeldFirstCall {
    fn selected_model(&self, role: runtime::Role, hint: Option<&str>) -> String {
        self.checkpoint.selected_model(role, hint)
    }
    fn requires_admission(&self) -> bool {
        false
    }
    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.checkpoint.checkpoint_provider_input(run)
    }
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.checkpoint
            .complete(invocation, role, messages, tools)
            .await
    }
}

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

/// Phase, restart ID and the (run, kind) of every blocker shown, with the
/// total the status reports.
type Shown = (RestartPhase, Option<String>, Vec<(String, String)>, u64);
fn shown(view: workbench_host::admin::AdminView) -> Shown {
    let LifecycleReply::Restart(RestartReply::Status(status)) = view else {
        panic!("expected a restart status")
    };
    let status = status.status;
    (
        status.phase,
        status.restart_id.map(|id| id.as_str().to_owned()),
        status
            .blockers
            .iter()
            .map(|b| (b.run.as_str().to_owned(), format!("{:?}", b.kind)))
            .collect(),
        status.blocker_total,
    )
}

/// The runtime's blockers as a status shows them.
fn blockers_of(runtime: &runtime::AgentRuntime) -> Vec<(String, String)> {
    runtime
        .restart_blockers()
        .iter()
        .map(|b| (b.run.to_string(), format!("{:?}", b.kind)))
        .collect()
}

/// The restart ID the durable audit row of an operation is bound to.
fn bound(f: &Fixture, operation: &str) -> Option<String> {
    storage::Database::open(&f.host.composition.storage)
        .unwrap()
        .admin_audit_record(operation)
        .unwrap()
        .and_then(|row| row.restart_id)
}

/// The durable audit row of an operation: its state and outcome.
fn audit(
    f: &Fixture,
    operation: &str,
) -> Option<(storage::admin_audit::AuditState, Option<AuditOutcome>)> {
    storage::Database::open(&f.host.composition.storage)
        .unwrap()
        .admin_audit_record(operation)
        .unwrap()
        .map(|row| (row.state, row.outcome))
}

// The held canceller and the controller stay off the executor; inspection
// runs on the blocking thread through the runtime handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_cancel_waits_for_the_ack_without_holding_the_public_guard() {
    let model = Arc::new(HeldFirstCall::default());
    let f = Fixture::with_model(model.clone()).await;
    // A chat inside a model call: a blocker the window must show as it was.
    // Its recipe lets the restart be requested at all.
    let busy = f
        .host
        .runtime
        .delegate_chat(
            "busy",
            runtime::Role::Worker,
            "held inside its model call".into(),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    model.entered.notified().await;
    f.recipes.0.lock().unwrap().insert(
        busy,
        runtime::quiesce::RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: runtime::quiesce::ResumePolicy::CoreOwned,
            goal_id: None,
            team: None,
            lane: None,
            descriptor: None,
        },
    );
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
    // What the cancellation will fix when it starts: the attempt is held at
    // its safe points and nothing else runs.
    let known = blockers_of(&f.host.runtime);
    assert!(
        known.iter().any(|(run, _)| *run == busy.to_string()),
        "{known:?}"
    );
    tokio::task::spawn_blocking(move || {
        let (tried, intents) = mpsc::channel();
        let canceller = {
            let leaf = leaf.clone();
            caller(move || cancel_current(&core, &leaf, "cancel", &tried))
        };
        held.recv().unwrap();
        let cancel = intents.try_iter().last().unwrap();
        let total = known.len() as u64;
        let expected = (
            RestartPhase::Cancelling,
            Some(public.as_str().to_owned()),
            known,
            total,
        );
        assert_eq!(shown(leaf.status(&verified).unwrap()), expected);
        assert_eq!(
            shown(leaf.status_for(&verified, &id("owner")).unwrap()),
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
    model.release.notify_one();
    assert_eq!(f.core.snapshot().phase, CorePhase::Running);
    f.service.wait_operation_inactive("owner").await;
    let owner = f.status_for("owner").await.diagnostic.unwrap();
    assert_eq!(owner.reason, Some(RestartFailureReason::Cancelled));
    // The owner's operation is durably finished as cancelled: it did not
    // return `AwaitRestartRecovery` and stay started. The refused late
    // request was never accepted.
    assert_eq!(
        audit(&f, "owner"),
        Some((Finished, Some(AuditOutcome::Cancelled)))
    );
    assert_eq!(audit(&f, "late"), None);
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
    // Both operations are durably finished: the owner as cancelled, the
    // refused joiner before any effect. Neither stayed started.
    assert_eq!(
        audit(&f, "owner"),
        Some((Finished, Some(AuditOutcome::Cancelled)))
    );
    assert_eq!(
        audit(&f, "joiner"),
        Some((Finished, Some(AuditOutcome::AbortedBeforeEffect)))
    );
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

/// #886 R2, the positive control of the refusals above: while runtime itself
/// cancels the attempt and this coordinator owns no cancellation, a join under
/// the same conditions is inspected, committed and bound as on main.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_while_runtime_itself_cancels_is_committed_and_bound() {
    let mut f = Fixture::new().await;
    let finished = f.host.runtime.delegate_background(
        runtime::Role::Worker,
        "finish before the restart".into(),
        Default::default(),
    );
    assert_eq!(
        f.host.runtime.wait(finished).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    // A public owner reaches finalization; this fixture's finalizer captures
    // nothing, so the attempt stays sealed and cancellable.
    result(&f, f.request("owner").await).await.unwrap();
    f.finalizer.reached.notified().await;
    let attempt = f.core.snapshot().id.unwrap();
    let public = f.core.snapshot().to_dto().restart_id.unwrap();
    // Runtime cancels it itself; its finish waits at the held gate.
    let (entered, held) = mpsc::channel();
    let (open, opened) = mpsc::channel::<()>();
    let gate = {
        let runtime = f.host.runtime.clone();
        std::thread::spawn(move || {
            runtime.with_manual_launch_gate_for_test(|| {
                entered.send(()).unwrap();
                // Returns at once after the sender was dropped.
                let _ = opened.recv();
            })
        })
    };
    tokio::task::spawn_blocking(move || held.recv().unwrap())
        .await
        .unwrap();
    let canceller = {
        let runtime = f.host.runtime.clone();
        caller(move || runtime.cancel(finished))
    };
    core_phase(&f, CorePhase::Cancelling).await;
    assert_eq!(f.core.snapshot().id, Some(attempt));
    // A new operation under the same conditions joins the same attempt.
    let joiner = f.submit(command(f.request("joiner").await)).unwrap();
    joiner.await.unwrap().unwrap();
    f.event(3, "joiner").await;
    assert_eq!(bound(&f, "joiner"), Some(public.as_str().to_owned()));
    assert_eq!(f.core.snapshot().phase, CorePhase::Cancelling);
    drop(open);
    tokio::task::spawn_blocking(move || {
        gate.join().unwrap();
        let _ = canceller.join().unwrap();
    })
    .await
    .unwrap();
    core_phase(&f, CorePhase::Running).await;
    f.shutdown().await;
}
