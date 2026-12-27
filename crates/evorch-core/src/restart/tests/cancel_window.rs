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
    clean_stop_waits: Mutex<Option<mpsc::Sender<()>>>,
    delivers: Mutex<Option<mpsc::Sender<()>>>,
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
    /// Clean stop found an owned cancellation and waits for it to settle.
    #[cfg_attr(
        not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
        allow(dead_code)
    )]
    pub(in crate::restart) fn clean_stop_waits_for_owner(&self) {
        notify(&self.clean_stop_waits);
    }
    /// A Stop passed the coordinator's checks and is about to be delivered.
    pub(in crate::restart) fn stop_delivers(&self) {
        notify(&self.delivers);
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
/// Reports each time a clean stop starts waiting for an owned cancellation.
#[cfg(all(target_os = "linux", feature = "bootstrap-test-support"))]
pub(super) fn clean_stop_wait_events(core: &RestartCoordinator) -> mpsc::Receiver<()> {
    channel(&core.0.hooks.clean_stop_waits)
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
#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub(super) fn hold_save(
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
pub(super) fn caller<T: Send + 'static>(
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
        // The worker may republish the unchanged phase, which moves the
        // revision; the fixed blockers and the published phases do not move.
        let again = controller.snapshot();
        assert_eq!(again.id, Some(id));
        assert_eq!(again.phase, RestartPhase::Cancelling);
        assert_eq!(again.blockers, fixed.blockers);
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

/// Where the owner of a cancellation is when a clean stop is requested.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum OwnerAt {
    /// Runtime moved its generation and waits for the manual-launch gate,
    /// before the save of the queued intent.
    BeforeSave,
    /// The owner sent that save and has not read its ACK.
    AfterSave,
}

/// Hold runtime's manual-launch gate until the returned sender drops.
fn hold_manual_gate(runtime: &AgentRuntime) -> (std::thread::JoinHandle<()>, mpsc::Sender<()>) {
    let (entered, held) = mpsc::channel();
    let (open, opened) = mpsc::channel::<()>();
    let runtime = runtime.clone();
    let gate = std::thread::spawn(move || {
        runtime.with_manual_launch_gate_for_test(|| {
            entered.send(()).unwrap();
            // Returns at once after the sender was dropped.
            let _ = opened.recv();
        })
    });
    held.recv().unwrap();
    (gate, open)
}

/// Exception to the event-only rule (test-policy): runtime moves the
/// generation and marks the cancellation without notifying anyone, and the
/// owner then blocks on the held manual-launch gate, which signals nothing
/// either. Runtime code is out of scope here, so the transition is polled.
/// Both writes happen under runtime's quiesce mutex, which this read takes,
/// and nothing but the held gate can stop the owner in between.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
fn owner_moved_the_generation(runtime: &AgentRuntime, attempt: &RestartAttempt) {
    use runtime::quiesce::RestartAttemptState as Status;
    loop {
        match runtime.restart_attempt_state(attempt) {
            Status::Active => std::thread::yield_now(),
            Status::Cancelling => return,
            other => panic!(
                "the owner left Active as {other:?} instead of stopping at the manual-launch gate"
            ),
        }
    }
}

/// #886 review: closing admission after runtime moved the generation but
/// before it saved the queued intent made runtime retire the queued launch.
/// A clean stop now waits for the owner and then takes over as before.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
async fn clean_stop_waits_for_the_owner(at: OwnerAt) {
    use crate::restart::clean_stop::{CleanStopOrigin, CleanStopProgress};
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_composition(model.clone(), true).await;
    let core = RestartCoordinator::new(&host);
    let held = host.runtime.producer_gate().try_enter().unwrap();
    let (id, queued) = request_with_queued_run(&core).await;
    // The clean stop's caller also reports its return here, so a clean stop
    // that does not wait is observed rather than awaited forever.
    let (arrived, events) = mpsc::channel();
    *core.0.hooks.clean_stop_waits.lock().unwrap() = Some(arrived.clone());
    let writer = host.storage_writer().clone();
    let controller = core.clone();
    let (host, op) = tokio::task::spawn_blocking(move || {
        let runtime = host.runtime.clone();
        let attempt = controller.0.state.lock().unwrap().attempt.clone().unwrap();
        let owner = controller.clone();
        let (saves, gate, held_save, release) = match at {
            OwnerAt::BeforeSave => {
                let saves = observe_saves(&writer);
                let (gate, open) = hold_manual_gate(&runtime);
                (Some(saves), Some(gate), None, open)
            }
            OwnerAt::AfterSave => {
                let (saved, release) = hold_save(&writer, queued);
                (None, None, Some(saved), release)
            }
        };
        let cancel = caller(move || owner.cancel(id));
        match held_save {
            None => owner_moved_the_generation(&runtime, &attempt),
            Some(saved) => saved.recv().unwrap(),
        }
        let stopper = controller.clone();
        let meta = super::clean_stop::metadata(&host);
        let clean = caller(move || {
            let op = stopper.request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta);
            let _ = arrived.send(());
            (host, op)
        });
        events.recv().unwrap();
        // Read the state directly: a waiting clean stop changed nothing yet.
        let waited = {
            let state = controller.0.state.lock().unwrap();
            (
                state.phase,
                state.id,
                state.owned_cancel().is_some(),
                state.clean_stop.is_none(),
            )
        };
        let unsaved = saves.as_ref().map(|saves| saves.try_recv().is_err());
        drop(release);
        if let Some(gate) = gate {
            gate.join().unwrap();
        }
        let cancelled = cancel.join().unwrap();
        let (host, op) = clean.join().unwrap();
        if let Some(saves) = saves {
            assert_eq!(unsaved, Some(true), "the queued intent was saved too early");
            assert_eq!(
                saves.try_recv().ok(),
                Some(queued.to_string()),
                "the owner never persisted the queued intent"
            );
        }
        assert!(cancelled.is_ok(), "the owner failed: {cancelled:?}");
        assert_eq!(
            waited,
            (RestartPhase::Cancelling, Some(id), true, true),
            "the clean stop did not wait for the owner"
        );
        (host, op.unwrap())
    })
    .await
    .unwrap();
    let after = core.snapshot();
    assert_eq!(after.phase, RestartPhase::ShuttingDown);
    assert_eq!(after.id, None);
    assert!(core.0.state.lock().unwrap().owned_cancel.is_none());
    drop(held);
    let finished = op.finished().await;
    assert!(
        matches!(finished, CleanStopProgress::Sealed { .. }),
        "{finished:?}"
    );
    // The queued launch the owner persisted was not retired. Either it ran
    // to a normal end before the clean stop took over (the queued run is the
    // only one calling the model here), or the clean stop captured it as a
    // resumable run. A retired launch ends its intent as terminal and fails
    // the run; an unexecuted one neither ran nor was captured.
    let phase = host.runtime.inspect_agent(queued).unwrap().phase;
    let calls = model.0.load(std::sync::atomic::Ordering::SeqCst);
    let db = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    let row = db.resume_intent(&queued.to_string()).unwrap().unwrap();
    let payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
    let ran = phase == event_bus::AgentRunPhase::Done && calls > 0;
    let captured = phase != event_bus::AgentRunPhase::Error
        && payload["active"] == true
        && payload["stop_reason"].is_null()
        && !payload["checkpoint"].is_null();
    assert!(
        ran || captured,
        "the queued launch neither ran nor was captured: {phase:?}, {calls} model calls, {payload}"
    );
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_stop_waits_for_an_owner_that_moved_the_generation_before_its_save() {
    clean_stop_waits_for_the_owner(OwnerAt::BeforeSave).await;
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_stop_waits_for_an_owner_holding_its_save_ack() {
    clean_stop_waits_for_the_owner(OwnerAt::AfterSave).await;
}

/// A save that fails still settles the owner: the mark is gone and the
/// failed attempt answers as it does on main.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_save_settles_the_owner_and_clears_the_mark() {
    let model = Arc::new(Model::default());
    let (_dir, mut host) = boot_with_model(model.clone()).await;
    let core = RestartCoordinator::new(&host);
    let other = finished_run(&host.runtime).await;
    let held = host.runtime.producer_gate().try_enter().unwrap();
    let (id, queued) = request_with_queued_run(&core).await;
    let db = rusqlite::Connection::open(&host.composition.storage.db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_cancel_update BEFORE UPDATE ON resume_intents BEGIN SELECT RAISE(ABORT, 'cancel failed'); END;
         CREATE TRIGGER reject_cancel_insert BEFORE INSERT ON resume_intents BEGIN SELECT RAISE(ABORT, 'cancel failed'); END;",
    )
    .unwrap();
    let owner = core.clone();
    let cancelled = tokio::task::spawn_blocking(move || owner.cancel(id))
        .await
        .unwrap();
    // FailedClosed answers the explicit Cancel with Busy, as on main.
    assert!(matches!(cancelled, Err(RuntimeError::RestartBusy)));
    let failed = core.snapshot();
    assert_eq!(failed.phase, RestartPhase::FailedClosed);
    assert!(core.0.state.lock().unwrap().owned_cancel.is_none());
    // No mark answers for the failed owner: Stop is delivered terminal-only.
    let delivers = channel(&core.0.hooks.delivers);
    assert!(!matches!(
        core.stop(other, StopScope::SelfOnly),
        Err(RuntimeError::RestartBusy)
    ));
    delivers.try_recv().unwrap();
    // A new request is refused by FailedClosed itself, as on main.
    assert!(matches!(core.request(), Err(RuntimeError::RestartBusy)));
    assert!(matches!(
        host.runtime.wait(queued).await,
        Err(RuntimeError::Model { reason }) if reason.contains("cancel failed")
    ));
    db.execute_batch("DROP TRIGGER reject_cancel_update; DROP TRIGGER reject_cancel_insert;")
        .unwrap();
    drop(held);
    let _ = host.shutdown().await;
}

/// Runtime cancels the sealed attempt itself (a direct runtime cancel), and
/// its finish waits for the held manual-launch gate: the coordinator observes
/// `Cancelling` without owning it.
async fn unowned_cancelling(
    core: &RestartCoordinator,
    runtime: &AgentRuntime,
    finished: RunId,
) -> (
    RestartId,
    std::thread::JoinHandle<()>,
    mpsc::Sender<()>,
    std::thread::JoinHandle<Result<(), RuntimeError>>,
) {
    let id = core.request().unwrap();
    core.wait_sealed(id).await.unwrap();
    let (gate, open) = hold_manual_gate(runtime);
    let canceller = {
        let runtime = runtime.clone();
        caller(move || runtime.cancel(finished))
    };
    phase(core, RestartPhase::Cancelling).await;
    assert!(core.0.state.lock().unwrap().owned_cancel.is_none());
    (id, gate, open, canceller)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unowned_cancelling_attempt_keeps_the_paths_of_main() {
    let (_dir, mut host) = boot_with_model(Arc::new(Model::default())).await;
    let core = RestartCoordinator::new(&host);
    let finished = finished_run(&host.runtime).await;
    let target = finished_run(&host.runtime).await;
    let runtime = host.runtime.clone();
    // Status, a new request and Stop.
    let (id, gate, open, canceller) = unowned_cancelling(&core, &runtime, finished).await;
    let delivers = channel(&core.0.hooks.delivers);
    let controller = core.clone();
    tokio::task::spawn_blocking(move || {
        let status = controller.snapshot();
        assert_eq!(status.id, Some(id));
        assert_eq!(status.phase, RestartPhase::Cancelling);
        assert_eq!(status.blockers, controller.0.runtime.restart_blockers());
        assert!(matches!(
            controller.request(),
            Err(RuntimeError::RestartBusy)
        ));
        // Stop is not refused: it reaches delivery, which then waits for
        // runtime's own cancellation as on main.
        let stopper = controller.clone();
        let stop = caller(move || stopper.stop(target, StopScope::SelfOnly));
        delivers.recv().unwrap();
        drop(open);
        gate.join().unwrap();
        assert!(!matches!(
            stop.join().unwrap(),
            Err(RuntimeError::RestartBusy)
        ));
        let _ = canceller.join().unwrap();
    })
    .await
    .unwrap();
    phase(&core, RestartPhase::Running).await;
    // An explicit Cancel of such an attempt owns the cancellation it calls.
    // Runtime answers it as stale once its own cancellation finished; the
    // mark is gone afterwards and the attempt reopens as on main.
    let (next, gate, open, canceller) = unowned_cancelling(&core, &runtime, finished).await;
    // The owner stops after placing its mark and before calling runtime, until
    // released: the mark is certainly in place while Stop is asked.
    let (arrived, owning) = mpsc::channel();
    let (proceed, waits) = mpsc::channel::<()>();
    *core.0.hooks.owned.lock().unwrap() = Some(Box::new(move || {
        arrived.send(()).unwrap();
        // Returns at once after the release was dropped.
        let _ = waits.recv();
    }));
    let controller = core.clone();
    tokio::task::spawn_blocking(move || {
        let owner = controller.clone();
        let cancel = caller(move || owner.cancel(next));
        owning.recv().unwrap();
        // While it owns the cancellation, the explicit Cancel is an owner like
        // any other: Stop answers Busy and is never delivered. A delivered Stop
        // would wait for the runtime cancellation this test still holds, so
        // its return and its delivery share one channel.
        let (event, events) = mpsc::channel();
        *controller.0.hooks.delivers.lock().unwrap() = Some(event.clone());
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = {
            let (stopper, returned) = (controller.clone(), returned.clone());
            caller(move || {
                let result = stopper.stop(target, StopScope::SelfOnly);
                returned.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = event.send(());
                result
            })
        };
        events.recv().unwrap();
        assert!(
            returned.load(std::sync::atomic::Ordering::SeqCst),
            "Stop was delivered while the explicit Cancel owned the cancellation"
        );
        assert!(matches!(
            stop.join().unwrap(),
            Err(RuntimeError::RestartBusy)
        ));
        drop(proceed);
        drop(open);
        gate.join().unwrap();
        assert!(cancel.join().unwrap().is_err());
        let _ = canceller.join().unwrap();
    })
    .await
    .unwrap();
    phase(&core, RestartPhase::Running).await;
    assert!(core.0.state.lock().unwrap().owned_cancel.is_none());
    assert!(!matches!(
        core.stop(target, StopScope::SelfOnly),
        Err(RuntimeError::RestartBusy)
    ));
    host.shutdown().await.unwrap();
}

/// #886 R2: an owner whose runtime call failed while runtime itself still
/// cancels the attempt clears its mark, keeps the attempt and its phase, and
/// notifies waiters, before the runtime cancellation ends.
#[tokio::test]
async fn an_err_while_runtime_still_cancels_clears_the_mark_and_notifies() {
    let (_dir, mut host) = boot_with_model(Arc::new(Model::default())).await;
    let core = RestartCoordinator::new(&host);
    let finished = finished_run(&host.runtime).await;
    let runtime = host.runtime.clone();
    let (id, gate, open, canceller) = unowned_cancelling(&core, &runtime, finished).await;
    // Own the cancellation as an explicit Cancel would, then report the
    // owner's runtime result directly at the boundary that reflects it.
    let attempt = {
        let mut state = core.0.state.lock().unwrap();
        let attempt = state.attempt.clone().unwrap();
        core.begin_owned_cancel(&mut state, id, Vec::new());
        attempt
    };
    // No await from here to the checks: on this current-thread runtime the
    // preparation worker, the only other publisher, cannot republish.
    let changed = core.subscribe();
    let settled = core.settle_owned_cancel(id, &attempt, &Err(RuntimeError::RestartBusy));
    assert_eq!(settled, Some(RestartPhase::Cancelling));
    assert!(changed.has_changed().unwrap(), "settling did not notify");
    {
        let state = core.0.state.lock().unwrap();
        assert_eq!(state.id, Some(id));
        assert_eq!(state.phase, RestartPhase::Cancelling);
        assert!(state.owned_cancel.is_none());
    }
    // Runtime's own cancellation is still held at the manual-launch gate.
    assert_eq!(
        runtime.restart_attempt_state(&attempt),
        runtime::quiesce::RestartAttemptState::Cancelling
    );
    drop(open);
    tokio::task::spawn_blocking(move || {
        gate.join().unwrap();
        let _ = canceller.join().unwrap();
    })
    .await
    .unwrap();
    phase(&core, RestartPhase::Running).await;
    host.shutdown().await.unwrap();
}
