//! The part of a cold start that already answers clients: the core accepts
//! connections from `bind` on and tells them what it is doing, until the
//! activation is over and the lifecycle loop takes the connections.
//!
//! * [`Progress`] is the one phase every held connection watches.
//! * [`EarlyAccept`] accepts and owns those connections. [`EarlyAccept::finish`]
//!   hands them to the loop; [`EarlyAccept::abort`] ends them after a failed
//!   start. A `JoinSet` owns the tasks; a `TaskTracker` only confirms that every
//!   connection future is gone, also when the accept task itself panicked.

use crate::{backend::HostBackend, lifecycle::loop_host::Listener, startup_timing::ServeClock};
use std::{
    io,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    net::UnixListener,
    sync::{oneshot, watch},
    task::{JoinError, JoinHandle, JoinSet},
};
use tokio_util::task::TaskTracker;
use workbench_protocol::handshake::StartupStep;

/// Under the saved `evorch_core::lifecycle` target: fixed words and counts only.
const LOG_TARGET: &str = "evorch_core::lifecycle::startup_gate";
/// The connections of a starting core, as many as the lifecycle loop takes.
const CONNECTION_LIMIT: usize = 64;
const FIRST_BACKOFF: Duration = Duration::from_millis(10);
const LAST_BACKOFF: Duration = Duration::from_secs(1);

/// Where the start stands. `Ready` and `Failed` are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Step(StartupStep),
    Ready,
    Failed,
}

/// The fixed code of a phase in a timing line.
pub(crate) fn code(phase: Phase) -> String {
    match phase {
        Phase::Step(StartupStep::PreparingRecovery) => "preparing_recovery".into(),
        Phase::Step(StartupStep::RestoringWork { current, total }) => {
            format!("restoring_work {current}/{total}")
        }
        Phase::Step(StartupStep::StartingServices) => "starting_services".into(),
        Phase::Ready => "ready".into(),
        Phase::Failed => "failed".into(),
    }
}

/// What a held connection watches, and the clock its timing lines count from.
#[derive(Clone)]
pub struct Gate {
    pub(crate) phase: watch::Receiver<Phase>,
    pub(crate) clock: ServeClock,
    #[cfg(test)]
    pub(crate) probes: Arc<testing::Probes>,
}

/// The progress of one cold start, shared by everything that reports it.
#[derive(Clone)]
pub struct Progress(Arc<State>);

struct State {
    phase: watch::Sender<Phase>,
    clock: ServeClock,
    /// When the current phase began.
    since: Mutex<Instant>,
    #[cfg(test)]
    probes: Arc<testing::Probes>,
}

impl Progress {
    pub fn new(clock: ServeClock, first: StartupStep) -> Self {
        Self(Arc::new(State {
            phase: watch::Sender::new(Phase::Step(first)),
            clock,
            since: Mutex::new(Instant::now()),
            #[cfg(test)]
            probes: Arc::new(testing::Probes::starting_with(first)),
        }))
    }

    pub fn set(&self, step: StartupStep) {
        self.enter(Phase::Step(step));
    }

    /// The core serves: the held handshakes go on to their final answer.
    pub fn ready(&self) {
        self.enter(Phase::Ready);
    }

    /// The start failed: the held connections close without an answer.
    pub fn fail(&self) {
        self.enter(Phase::Failed);
    }

    pub fn subscribe(&self) -> Gate {
        Gate {
            phase: self.0.phase.subscribe(),
            clock: self.0.clock,
            #[cfg(test)]
            probes: self.0.probes.clone(),
        }
    }

    /// A final or repeated phase is neither sent nor logged.
    fn enter(&self, next: Phase) {
        let mut previous = None;
        self.0.phase.send_if_modified(|current| {
            if !matches!(current, Phase::Step(_)) || *current == next {
                return false;
            }
            previous = Some(std::mem::replace(current, next));
            true
        });
        let Some(previous) = previous else { return };
        #[cfg(test)]
        if let Phase::Step(step) = next {
            self.0.probes.record(step);
        }
        let now = Instant::now();
        let since = std::mem::replace(
            &mut *self.0.since.lock().unwrap_or_else(PoisonError::into_inner),
            now,
        );
        tracing::info!(
            target: storage::STARTUP_TIMING_LOG_TARGET,
            site = "progress.step",
            from = code(previous).as_str(),
            to = code(next).as_str(),
            step_ms = now.duration_since(since).as_millis() as u64,
            since_serve_ms = self.0.clock.since_serve_ms(),
        );
    }
}

/// Run synchronous recovery work off the async workers, on the same thread and
/// in the same order, so that a starting core still accepts and answers when the
/// runtime has a single worker. A current-thread runtime runs it in place.
pub(crate) fn off_executor<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

/// The connections a finished start hands to the lifecycle loop.
pub struct AdoptedConnections {
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) clients: JoinSet<io::Result<()>>,
    /// A connection that panicked while starting; the control drain reports it.
    pub(crate) failure: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartupAcceptError {
    Panicked,
}
impl std::fmt::Display for StartupAcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the startup accept task panicked")
    }
}
impl std::error::Error for StartupAcceptError {}

struct Accepted<L> {
    listener: L,
    clients: JoinSet<io::Result<()>>,
    failure: Option<String>,
}

/// The accept task of a starting core. Exactly one of [`Self::finish`] and
/// [`Self::abort`] ends it.
pub struct EarlyAccept<L = UnixListener> {
    stop: oneshot::Sender<()>,
    accepting: JoinHandle<Accepted<L>>,
    shutdown: watch::Sender<bool>,
    tracker: TaskTracker,
}

impl EarlyAccept {
    pub fn start(listener: UnixListener, backend: Arc<HostBackend>, gate: Gate) -> Self {
        start_on(listener, backend, gate)
    }
}

impl<L> EarlyAccept<L> {
    /// Stop accepting and hand over the listener and the connections.
    ///
    /// # Errors
    /// [`StartupAcceptError::Panicked`]: every connection has ended by then.
    pub async fn finish(self) -> Result<(L, AdoptedConnections), StartupAcceptError> {
        let _ = self.stop.send(());
        match self.accepting.await {
            Ok(accepted) => Ok((
                accepted.listener,
                AdoptedConnections {
                    shutdown: self.shutdown,
                    clients: accepted.clients,
                    failure: accepted.failure,
                },
            )),
            Err(error) => {
                tracing::error!(
                    target: LOG_TARGET,
                    panicked = error.is_panic(),
                    "the startup accept task was lost"
                );
                self.shutdown.send_replace(true);
                self.tracker.close();
                self.tracker.wait().await;
                Err(StartupAcceptError::Panicked)
            }
        }
    }

    /// End every connection and close the listener; returns once all are gone.
    pub async fn abort(self) {
        self.shutdown.send_replace(true);
        let _ = self.stop.send(());
        if let Ok(mut accepted) = self.accepting.await {
            accepted.clients.shutdown().await;
            drop(accepted.listener);
        }
        self.tracker.close();
        self.tracker.wait().await;
    }
}

/// [`EarlyAccept::start`] over any listener; tests inject accept failures.
pub(crate) fn start_on<L: Listener + Send + Sync + 'static>(
    listener: L,
    backend: Arc<HostBackend>,
    gate: Gate,
) -> EarlyAccept<L> {
    let (stop, stopped) = oneshot::channel();
    let (shutdown, connections) = watch::channel(false);
    let tracker = TaskTracker::new();
    let accepting = tokio::spawn(accept_until_stopped(
        listener,
        backend,
        gate,
        connections,
        tracker.clone(),
        stopped,
    ));
    EarlyAccept {
        stop,
        accepting,
        shutdown,
        tracker,
    }
}

async fn accept_until_stopped<L: Listener>(
    listener: L,
    backend: Arc<HostBackend>,
    gate: Gate,
    shutdown: watch::Receiver<bool>,
    tracker: TaskTracker,
    mut stop: oneshot::Receiver<()>,
) -> Accepted<L> {
    let mut clients = JoinSet::new();
    let mut failure = None;
    let mut phase = gate.phase.clone();
    let mut accepting = true;
    let mut errors = 0_u32;
    let mut retry_at = None;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            changed = phase.changed(), if accepting => {
                // After a failure the listener only waits to be dropped.
                if changed.is_err() || *phase.borrow_and_update() == Phase::Failed {
                    accepting = false;
                }
            }
            Some(joined) = clients.join_next(), if !clients.is_empty() => record(&mut failure, joined),
            () = tokio::time::sleep_until(retry_at.unwrap_or_else(tokio::time::Instant::now)),
                if retry_at.is_some() => retry_at = None,
            accepted = listener.accept(), if accepting && retry_at.is_none() => match accepted {
                Ok((stream, _)) => {
                    errors = 0;
                    // Before the limit: a client that left frees its place.
                    while let Some(joined) = clients.try_join_next() {
                        record(&mut failure, joined);
                    }
                    if clients.len() < CONNECTION_LIMIT {
                        clients.spawn(tracker.track_future(crate::unix::connection_during_startup(
                            stream,
                            backend.clone(),
                            shutdown.clone(),
                            gate.clone(),
                        )));
                    } else {
                        tracing::warn!(target: LOG_TARGET, open = clients.len(), "connection limit reached; the new connection is dropped");
                    }
                }
                // Unlike the lifecycle loop, a starting core keeps accepting.
                Err(error) => {
                    errors = errors.saturating_add(1);
                    tracing::warn!(target: LOG_TARGET, kind = ?error.kind(), consecutive = errors, "accepting a connection failed while starting; retrying");
                    retry_at = Some(tokio::time::Instant::now() + backoff(errors));
                }
            },
        }
    }
    Accepted {
        listener,
        clients,
        failure,
    }
}

fn record(failure: &mut Option<String>, joined: Result<io::Result<()>, JoinError>) {
    if let Err(error) = joined {
        tracing::error!(
            target: LOG_TARGET,
            panicked = error.is_panic(),
            cancelled = error.is_cancelled(),
            "a connection handler panicked or was lost"
        );
        failure.get_or_insert_with(|| error.to_string());
    }
}

fn backoff(errors: u32) -> Duration {
    FIRST_BACKOFF
        .saturating_mul(1 << errors.saturating_sub(1).min(10))
        .min(LAST_BACKOFF)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    type ScanHold = (oneshot::Sender<()>, std::sync::mpsc::Receiver<()>);

    /// Observation and injection points of one [`Progress`].
    #[derive(Default)]
    pub(crate) struct Probes {
        steps: Mutex<Vec<StartupStep>>,
        before_scan: Mutex<Option<ScanHold>>,
        panic_next_held: AtomicBool,
    }
    impl Probes {
        pub(super) fn starting_with(step: StartupStep) -> Self {
            Self {
                steps: Mutex::new(vec![step]),
                ..Self::default()
            }
        }
        pub(super) fn record(&self, step: StartupStep) {
            self.steps.lock().unwrap().push(step);
        }
        pub(crate) fn held(&self) {
            assert!(
                !self.panic_next_held.swap(false, Ordering::SeqCst),
                "injected held connection panic"
            );
        }
    }
    impl Progress {
        /// Every step so far, the first one included.
        pub(crate) fn recorded(&self) -> Vec<StartupStep> {
            self.0.probes.steps.lock().unwrap().clone()
        }
        /// Block the recovery synchronously just before its scan: the first
        /// value resolves when it is there, the second lets it go on.
        pub(crate) fn hold_before_scan(
            &self,
        ) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (entered, at_scan) = oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            *self.0.probes.before_scan.lock().unwrap() = Some((entered, released));
            (at_scan, release)
        }
        pub(crate) fn before_scan(&self) {
            let hold = self.0.probes.before_scan.lock().unwrap().take();
            if let Some((entered, released)) = hold {
                let _ = entered.send(());
                // A failed test drops the sender, so it cannot strand the runtime.
                let _ = released.recv();
            }
        }
        pub(crate) fn panic_next_held_connection(&self) {
            self.0.probes.panic_next_held.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
