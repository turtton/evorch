//! #886: a cancellation this coordinator runs itself waits for the writer ACK
//! without its state mutex. Every rendezvous is an explicit signal: the
//! writer's Pause arrival, the observed resume-intent send, and the test points
//! below. A regression that holds the state mutex across the ACK makes the
//! controller wait forever, which the runner's slow-timeout reports.
use super::*;
use std::sync::mpsc;

type Hook = Box<dyn FnOnce() + Send>;

/// Test points of the cancellation window. `published` only records; the
/// others run outside the state guard.
#[derive(Default)]
pub(in crate::restart) struct CancelWindowHooks {
    published: Mutex<Vec<RestartPhase>>,
    selects: Mutex<Option<mpsc::Sender<()>>>,
    waits: Mutex<Option<mpsc::Sender<()>>>,
    sealing: Mutex<Option<Hook>>,
    owned: Mutex<Option<Hook>>,
}
impl CancelWindowHooks {
    pub(in crate::restart) fn published(&self, phase: RestartPhase) {
        self.published.lock().unwrap().push(phase);
    }
    /// The preparation worker is about to wait for its next event.
    pub(in crate::restart) fn worker_selects(&self) {
        notify(&self.selects);
    }
    /// The preparation worker found an owned cancellation and waits for it.
    pub(in crate::restart) fn worker_waits_for_owner(&self) {
        notify(&self.waits);
    }
    /// Preparation is about to take the state lock to begin sealing.
    pub(in crate::restart) fn before_sealing(&self) {
        run(&self.sealing);
    }
    /// The owner released the state guard and is about to call runtime.
    pub(in crate::restart) fn before_owned_cancel(&self) {
        run(&self.owned);
    }
}
fn notify(slot: &Mutex<Option<mpsc::Sender<()>>>) {
    if let Some(tx) = &*slot.lock().unwrap() {
        let _ = tx.send(());
    }
}
fn run(slot: &Mutex<Option<Hook>>) {
    let hook = slot.lock().unwrap().take();
    if let Some(hook) = hook {
        hook();
    }
}

fn channel(slot: &Mutex<Option<mpsc::Sender<()>>>) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    *slot.lock().unwrap() = Some(tx);
    rx
}
fn published_since(core: &RestartCoordinator, start: usize) -> Vec<RestartPhase> {
    core.0.hooks.published.lock().unwrap()[start..].to_vec()
}
fn published_len(core: &RestartCoordinator) -> usize {
    core.0.hooks.published.lock().unwrap().len()
}
/// Runs of `SaveResumeIntent` requests sent to this writer, reported after the
/// send and before the sender waits for the ACK.
fn observe_saves(writer: &storage::StorageHandle) -> mpsc::Receiver<String> {
    observe_saves_with(writer).1
}
/// Also returns the sender, so that a test point can mark its place in order.
fn observe_saves_with(
    writer: &storage::StorageHandle,
) -> (mpsc::Sender<String>, mpsc::Receiver<String>) {
    let (tx, rx) = mpsc::channel();
    let sender = tx.clone();
    writer.observe_resume_intent_sent_for_test(Arc::new(move |run: &str| {
        let _ = sender.send(run.to_owned());
    }));
    (tx, rx)
}
/// Hold the first sender of a `SaveResumeIntent` for `run` after its send,
/// before it reads the ACK, until the returned sender drops. The
/// writer itself keeps running. For a composition whose writer requests pass
/// through an admission that the paused writer would also block.
fn hold_save(
    writer: &storage::StorageHandle,
    run: RunId,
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
/// Returns once the writer thread entered the Pause; send to release it.
fn pause(writer: &storage::StorageHandle) -> mpsc::Sender<()> {
    let (entered, held) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    writer.pause_writer_for_test(entered, release).unwrap();
    held.recv().unwrap();
    finish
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
/// A run that already finished. Unlike an idle loop it parks no checkpoint
/// when a restart is requested, so no writer request of its own can be in
/// flight when a test pauses the writer.
async fn finished_run(runtime: &AgentRuntime) -> RunId {
    let run = runtime.delegate_background(
        runtime::Role::Worker,
        "finish before the restart".into(),
        Default::default(),
    );
    assert_eq!(
        runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    run
}
/// From the publication that opened the window (`Cancelling`), nothing but
/// `Cancelling` was published. Before the cancellation takes the state lock,
/// the worker may still republish its earlier phase.
fn assert_only_cancelling(phases: &[RestartPhase]) {
    let window = phases
        .iter()
        .position(|phase| *phase == RestartPhase::Cancelling)
        .map(|start| &phases[start..]);
    assert!(
        window.is_some_and(|window| window.iter().all(|p| *p == RestartPhase::Cancelling)),
        "the window published {phases:?}"
    );
}

// The synchronous writer waits and the controller run off the executor, and
// the worker needs a free executor thread while another one may be blocked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_cancel_waits_for_the_writer_ack_outside_the_coordinator_lock() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let other = finished_run(&host.runtime).await;
    let gate = host.runtime.producer_gate();
    let held = gate.try_enter().unwrap();
    let woken = gate.try_enter().unwrap();
    let selected = channel(&core.0.hooks.selects);
    let waiting = channel(&core.0.hooks.waits);
    let (id, queued) = request_with_queued_run(&core).await;
    let writer = host.storage_writer().clone();
    let saves = observe_saves(&writer);
    let controller = core.clone();
    tokio::task::spawn_blocking(move || {
        // The worker waits for producers before the cancellation starts.
        selected.recv().unwrap();
        let attempt = controller.0.state.lock().unwrap().attempt.clone().unwrap();
        let release = pause(&writer);
        let start = published_len(&controller);
        let owner = controller.clone();
        let cancel = caller(move || owner.cancel(id));
        assert_eq!(saves.recv().unwrap(), queued.to_string());
        // Wake the worker with a producer change while the ACK is withheld.
        drop(woken);
        waiting.recv().unwrap();
        let fixed = controller.snapshot();
        assert_eq!(fixed.id, Some(id));
        assert_eq!(fixed.phase, RestartPhase::Cancelling);
        assert_eq!(fixed.blocker_total, fixed.blockers.len());
        let dto = fixed.to_dto();
        assert_eq!(dto.blocker_total, fixed.blockers.len() as u64);
        // Neither another run's Stop, a second cancellation nor a new request
        // waits for the owner.
        assert!(matches!(
            controller.stop(other, StopScope::SelfOnly),
            Err(RuntimeError::RestartBusy)
        ));
        assert!(matches!(
            controller.cancel(id),
            Err(RuntimeError::RestartBusy)
        ));
        assert!(matches!(
            controller.request(),
            Err(RuntimeError::RestartBusy)
        ));
        // A late deadline or approval neither cancels again nor replaces the reason.
        controller.natural_deadline_reached(id, &attempt);
        controller.cancel_for_approvals(id, 1);
        let late = controller.snapshot();
        assert_eq!(late.revision, fixed.revision);
        assert_eq!(late.cancel_reason, None);
        assert_eq!(
            late.diagnostic.as_ref().and_then(|d| d.reason),
            Some(PreparationFailure::Cancelled)
        );
        assert_only_cancelling(&published_since(&controller, start));
        release.send(()).unwrap();
        cancel.join().unwrap().unwrap();
    })
    .await
    .unwrap();
    let after = core.snapshot();
    assert_eq!(after.phase, RestartPhase::Running);
    assert_eq!(after.cancel_reason, None);
    let diagnostic = after.diagnostic.unwrap();
    assert_eq!(diagnostic.reason, Some(PreparationFailure::Cancelled));
    assert!(diagnostic.reopened);
    assert_eq!(
        host.runtime.wait(queued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    // The owner left no mark: Stop and a new attempt use the ordinary paths.
    assert!(!matches!(
        core.stop(other, StopScope::SelfOnly),
        Err(RuntimeError::RestartBusy)
    ));
    drop(held);
    let next = core.request().unwrap();
    assert_ne!(next, id);
    core.wait_sealed(next).await.unwrap();
    core.cancel(next).unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_before_sealing_cancels_outside_the_coordinator_lock() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let target = idle_run(&host.runtime, runtime::Role::Worker, "Stop target").await;
    let other = finished_run(&host.runtime).await;
    let held = host.runtime.producer_gate().try_enter().unwrap();
    let (id, queued) = request_with_queued_run(&core).await;
    // Unlike the explicit Cancel, this path does not pause the writer: after
    // delivery the stopped run's own teardown may write while holding the
    // checkpoint gate, so a paused writer can stop it before the cancellation
    // reaches its save. Instead the owner itself is held after it sent its
    // first save and before it reads the ACK; the hook below marks its thread
    // once the Stop was delivered and the state guard released.
    let owner = Arc::new(std::sync::OnceLock::new());
    let (sent, saves) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let canceller = owner.clone();
    host.storage_writer()
        .observe_resume_intent_sent_for_test(Arc::new(move |run: &str| {
            if canceller.get() == Some(&std::thread::current().id()) {
                let _ = sent.send(run.to_owned());
                // Returns at once after the release was dropped.
                let _ = wait.lock().unwrap().recv();
            }
        }));
    let controller = core.clone();
    tokio::task::spawn_blocking(move || {
        *controller.0.hooks.owned.lock().unwrap() = Some(Box::new(move || {
            owner.set(std::thread::current().id()).unwrap();
        }));
        let start = published_len(&controller);
        let stopper = controller.clone();
        let stop = caller(move || stopper.stop(target, StopScope::SelfOnly));
        let run = saves.recv().unwrap();
        assert!(
            [queued, target].iter().any(|r| r.to_string() == run),
            "unexpected save for {run}: queued {queued}, target {target}"
        );
        let fixed = controller.snapshot();
        assert_eq!(fixed.id, Some(id));
        assert_eq!(fixed.phase, RestartPhase::Cancelling);
        // The blockers were observed before delivery; the Stop's terminal
        // diagnostic is still recorded only when the attempt reopens.
        assert_eq!(fixed.blocker_total, fixed.blockers.len());
        let waiting = fixed.diagnostic.as_ref().unwrap();
        assert_eq!(waiting.reason, None);
        assert_eq!(waiting.total, fixed.blocker_total);
        assert!(matches!(
            controller.stop(other, StopScope::SelfOnly),
            Err(RuntimeError::RestartBusy)
        ));
        assert!(matches!(
            controller.cancel(id),
            Err(RuntimeError::RestartBusy)
        ));
        assert!(matches!(
            controller.request(),
            Err(RuntimeError::RestartBusy)
        ));
        let again = controller.snapshot();
        assert_eq!(again.revision, fixed.revision);
        assert_eq!(again.blocker_total, fixed.blocker_total);
        assert_only_cancelling(&published_since(&controller, start));
        drop(release);
        stop.join().unwrap().unwrap();
    })
    .await
    .unwrap();
    let after = core.snapshot();
    assert_eq!(after.phase, RestartPhase::Running);
    assert_eq!(
        after.diagnostic.unwrap().reason,
        Some(PreparationFailure::Cancelled)
    );
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    assert_eq!(
        host.runtime.wait(queued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    drop(held);
    host.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparation_reaching_sealing_in_the_window_neither_waits_nor_seals() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let (at_sealing, sealing) = mpsc::channel();
    let (resume, resumed) = mpsc::channel::<()>();
    *core.0.hooks.sealing.lock().unwrap() = Some(Box::new(move || {
        at_sealing.send(()).unwrap();
        resumed.recv().unwrap();
    }));
    let waiting = channel(&core.0.hooks.waits);
    let (id, queued) = request_with_queued_run(&core).await;
    let writer = host.storage_writer().clone();
    let saves = observe_saves(&writer);
    let controller = core.clone();
    let start = published_len(&core);
    tokio::task::spawn_blocking(move || {
        // Preparation drained and fenced, and stopped before the state lock.
        sealing.recv().unwrap();
        let release = pause(&writer);
        let owner = controller.clone();
        let cancel = caller(move || owner.cancel(id));
        assert_eq!(saves.recv().unwrap(), queued.to_string());
        // Let preparation try to seal while the save holds runtime's mutex.
        resume.send(()).unwrap();
        waiting.recv().unwrap();
        let fixed = controller.snapshot();
        assert_eq!(fixed.id, Some(id));
        assert_eq!(fixed.phase, RestartPhase::Cancelling);
        assert!(controller.0.state.lock().unwrap().sealed.is_none());
        release.send(()).unwrap();
        cancel.join().unwrap().unwrap();
    })
    .await
    .unwrap();
    let phases = published_since(&core, start);
    assert!(
        !phases
            .iter()
            .any(|p| matches!(p, RestartPhase::Sealing | RestartPhase::Sealed)),
        "{phases:?}"
    );
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
    assert!(core.wait_sealed(id).await.is_err());
    assert_eq!(
        host.runtime.wait(queued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_fixed_mark_owns_even_when_empty_and_keeps_the_untruncated_total() {
    let (_dir, mut host) = boot().await;
    let core = RestartCoordinator::new(&host);
    let target = idle_run(&host.runtime, runtime::Role::Worker, "Stop target").await;
    let held = host.runtime.producer_gate().try_enter().unwrap();
    let id = core.request().unwrap();
    phase(&core, RestartPhase::WaitingSafePoint).await;
    let set = |blockers: Option<Vec<RestartBlocker>>| {
        let mut state = core.0.state.lock().unwrap();
        state.owned_cancel = blockers.map(|blockers| OwnedCancel::new(id, blockers));
        let phase = state.phase;
        core.publish(&mut state, phase);
    };
    // `Some` with no blockers still owns the cancellation.
    set(Some(Vec::new()));
    let empty = core.snapshot();
    assert_eq!((empty.blockers.len(), empty.blocker_total), (0, 0));
    assert!(matches!(
        core.stop(target, StopScope::SelfOnly),
        Err(RuntimeError::RestartBusy)
    ));
    assert!(matches!(core.cancel(id), Err(RuntimeError::RestartBusy)));
    // A refused second cancellation records no diagnostic of its own.
    assert_eq!(core.snapshot().diagnostic.unwrap().reason, None);
    // The displayed list keeps the protocol bound, the total does not.
    let blockers = (0..70)
        .map(|_| RestartBlocker {
            run: target,
            generation: 1,
            incarnation: "fixed".into(),
            kind: runtime::quiesce::RestartBlockerKind::AwaitingSafePoint,
            uninterruptible_tool: None,
        })
        .collect();
    set(Some(blockers));
    let bounded = core.snapshot();
    assert_eq!(bounded.blockers.len(), 64);
    assert_eq!(bounded.blocker_total, 70);
    let dto = bounded.to_dto();
    dto.validate().unwrap();
    assert_eq!((dto.blocker_total, dto.blocker_omitted), (70, 6));
    let diagnostic = bounded.diagnostic.unwrap();
    assert_eq!(diagnostic.total, 70);
    assert_eq!(diagnostic.omitted, 70 - diagnostic.causes.len());
    // `None` is not ownership: Stop takes the ordinary path and cancels.
    set(None);
    core.stop(target, StopScope::SelfOnly).unwrap();
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
    assert_eq!(
        host.runtime.wait(target).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    drop(held);
    host.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_stop_in_the_window_invalidates_the_owner_without_reopening() {
    use crate::restart::clean_stop::{CleanStopOrigin, CleanStopProgress};
    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let gate = host.runtime.producer_gate();
    let held = gate.try_enter().unwrap();
    let (id, queued) = request_with_queued_run(&core).await;
    let (saved, release) = hold_save(host.storage_writer(), queued);
    let controller = core.clone();
    let (_host, op) = tokio::task::spawn_blocking(move || {
        let owner = controller.clone();
        let cancel = caller(move || owner.cancel(id));
        saved.recv().unwrap();
        let meta = super::clean_stop::metadata(&host);
        let op = controller
            .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
            .unwrap();
        // Read the state directly: with the owner gone, a status would again
        // observe runtime's blockers and wait for the held save, as on main.
        {
            let state = controller.0.state.lock().unwrap();
            assert_eq!(state.phase, RestartPhase::ShuttingDown);
            assert_eq!(state.id, None);
            assert!(state.owned_cancel.is_none());
        }
        drop(release);
        // The runtime's own result is returned; the late owner settles nothing.
        let _ = cancel.join().unwrap();
        (host, op)
    })
    .await
    .unwrap();
    let after = core.snapshot();
    assert_eq!(after.phase, RestartPhase::ShuttingDown);
    assert_eq!(after.id, None);
    assert!(gate.try_enter().is_none());
    assert!(core.0.state.lock().unwrap().owned_cancel.is_none());
    drop(held);
    assert!(!matches!(
        op.finished().await,
        CleanStopProgress::NaturalWait
    ));
}
