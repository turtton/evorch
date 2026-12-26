//! Admission and child supervision share one lock, so shutdown cannot miss a
//! child created by an in-flight tool. The host must quiesce runtime ingress first.
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::{sync::watch, task::JoinHandle};

use crate::pins::PinnedRun;

#[derive(Default)]
pub(super) struct State {
    pub closed: bool,
    pub tasks: Vec<JoinHandle<()>>,
    drain_failure: Option<tokio::task::JoinError>,
}

impl Drop for State {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

enum Pending {
    Available(Box<PinnedRun>),
    /// A job took it; the name stays held while the evaluation's process runs.
    Consumed,
}

/// The pinned configurations of evaluations this core started and whose job has
/// not taken them yet, by output directory name. In memory only: a restart
/// drops them with the processes they belong to.
#[derive(Clone, Default)]
pub struct PendingRuns(Arc<Mutex<HashMap<String, Pending>>>);

impl PendingRuns {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Pending>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold `name` for `run` until the returned reservation drops.
    ///
    /// # Errors
    /// The name is held already; `run` is returned and nothing changes.
    pub fn reserve(&self, name: &str, run: Box<PinnedRun>) -> Result<Reservation, Box<PinnedRun>> {
        match self.lock().entry(name.to_owned()) {
            Entry::Occupied(_) => return Err(run),
            Entry::Vacant(entry) => entry.insert(Pending::Available(run)),
        };
        Ok(Reservation {
            runs: self.clone(),
            name: name.to_owned(),
        })
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// A copy of what is held for `name` and not yet taken.
    #[cfg(test)]
    pub(crate) fn peek(&self, name: &str) -> Option<PinnedRun> {
        match self.lock().get(name) {
            Some(Pending::Available(run)) => Some((**run).clone()),
            _ => None,
        }
    }

    /// The configurations held for the output directory `name`, once, and only
    /// for the thread and the approval they were pinned for.
    pub fn take(&self, name: &str, thread: &str, digest: &str) -> Option<Box<PinnedRun>> {
        let mut runs = self.lock();
        let entry = runs.get_mut(name)?;
        match entry {
            Pending::Available(run) if run.thread_id == thread && run.digest == digest => {
                match std::mem::replace(entry, Pending::Consumed) {
                    Pending::Available(run) => Some(run),
                    Pending::Consumed => None,
                }
            }
            _ => None,
        }
    }
}

/// The one hold on an output directory name; dropping it releases the name and
/// whatever no job took.
#[must_use]
pub struct Reservation {
    runs: PendingRuns,
    name: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.runs.lock().remove(&self.name);
    }
}

#[derive(Clone)]
pub struct EvaluationService {
    pub(super) state: Arc<Mutex<State>>,
    pub(super) stop: watch::Sender<bool>,
    pub producers: runtime::producer::ProducerGate,
    drained: watch::Sender<bool>,
    shutdown_lock: Arc<tokio::sync::Mutex<()>>,
    ledger: Arc<Mutex<Option<sandbox::SpawnLedger>>>,
    pending: PendingRuns,
}

impl Default for EvaluationService {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            stop: watch::channel(false).0,
            producers: runtime::producer::ProducerGate::default(),
            drained: watch::channel(false).0,
            shutdown_lock: Arc::default(),
            ledger: Arc::default(),
            pending: PendingRuns::default(),
        }
    }
}

impl EvaluationService {
    /// Admission must already be paused and drained. Cancellation drops only the
    /// observer: unfinished JoinHandles remain owned by the service.
    pub async fn drain_accepted(&self) -> Result<(), String> {
        use std::{future::Future, pin::Pin, task::Poll};
        let _shutdown = self.shutdown_lock.lock().await;
        std::future::poll_fn(|cx| {
            let mut state = self.state.lock().unwrap();
            let mut index = 0;
            while index < state.tasks.len() {
                match Pin::new(&mut state.tasks[index]).poll(cx) {
                    Poll::Pending => index += 1,
                    Poll::Ready(result) => {
                        drop(state.tasks.swap_remove(index));
                        if let Err(error) = result {
                            state.drain_failure.get_or_insert(error);
                        }
                    }
                }
            }
            if let Some(error) = &state.drain_failure {
                Poll::Ready(Err(error.to_string()))
            } else if state.tasks.is_empty() {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await
    }

    /// Register every evaluation child this service starts in the core's
    /// ledger. Call it before the first evaluation starts; once the ledger's
    /// spawn fence is closed no evaluation starts.
    #[must_use]
    pub fn with_spawn_ledger(self, ledger: sandbox::SpawnLedger) -> Self {
        *self
            .ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ledger);
        self
    }

    /// The table the core's evaluation jobs take their pinned configurations from.
    pub fn pending_runs(&self) -> PendingRuns {
        self.pending.clone()
    }

    pub(super) fn spawn_ledger(&self) -> Option<sandbox::SpawnLedger> {
        self.ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Register host work while admission is open; shutdown owns its completion.
    pub fn spawn(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(), &'static str> {
        let _producer = self
            .producers
            .try_enter()
            .ok_or("evaluation host is busy or stopping")?;
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err("evaluation host is stopping");
        }
        state.tasks.push(tokio::spawn(work));
        Ok(())
    }

    /// Child execution and its completion/report/notice future are all work.
    pub fn is_busy(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.tasks.iter().any(|task| !task.is_finished())
            || (state.closed && !*self.drained.borrow())
    }

    pub fn request_stop(&self) {
        self.producers.close();
        self.state.lock().unwrap().closed = true;
        self.stop.send_replace(true);
    }

    /// One lifecycle owner calls this; all child waits and notice writes finish.
    pub async fn shutdown(&self) -> Result<(), tokio::task::JoinError> {
        let _shutdown = self.shutdown_lock.lock().await;
        self.request_stop();
        let (tasks, mut failure) = {
            let mut state = self.state.lock().unwrap();
            (std::mem::take(&mut state.tasks), state.drain_failure.take())
        };
        for task in tasks {
            if let Err(error) = task.await {
                failure.get_or_insert(error);
            }
        }
        self.drained.send_replace(true);
        failure.map_or(Ok(()), Err)
    }

    pub async fn wait_drained(&self) {
        let mut drained = self.drained.subscribe();
        while !*drained.borrow_and_update() {
            if drained.changed().await.is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod pending_tests {
    use super::*;

    fn run(thread: &str) -> Box<PinnedRun> {
        let inputs =
            crate::pins::collect_from(None, None, None, None, &config::Config::default(), None)
                .unwrap();
        Box::new(
            PinnedRun::new(
                thread.into(),
                inputs,
                config::Config::default(),
                config::Config::default(),
                None,
            )
            .unwrap(),
        )
    }

    #[test]
    fn a_failed_reservation_never_removes_the_one_that_holds_the_name() {
        let pending = PendingRuns::default();
        let first = pending.reserve("out", run("thread-a")).ok().unwrap();
        let digest = run("thread-a").digest;

        // A second holder is refused and leaves the first one usable.
        assert!(pending.reserve("out", run("thread-b")).is_err());
        assert!(pending.take("other", "thread-a", &digest).is_none());
        assert!(pending.take("out", "thread-b", &digest).is_none());
        assert!(pending.take("out", "thread-a", "another").is_none());
        assert!(pending.take("out", "thread-a", &digest).is_some());

        // Taken once; the name stays held while its holder lives.
        assert!(pending.take("out", "thread-a", &digest).is_none());
        assert!(pending.reserve("out", run("thread-b")).is_err());

        drop(first);
        let _second = pending.reserve("out", run("thread-b")).ok().unwrap();
        assert!(pending.take("out", "thread-b", &digest).is_some());
    }
}

#[cfg(test)]
mod restart_drain_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_observer_retains_running_evaluation_without_stop() {
        let service = EvaluationService::default();
        let (release, returned) = tokio::sync::oneshot::channel();
        service.spawn(async { returned.await.unwrap() }).unwrap();
        let pause = service.producers.pause();
        let mut observer = Box::pin(service.drain_accepted());
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(
                    std::future::Future::poll(observer.as_mut(), cx).is_pending(),
                )
            })
            .await
        );
        drop(observer);
        assert!(service.is_busy());
        assert!(!*service.stop.borrow());
        release.send(()).unwrap();
        service.drain_accepted().await.unwrap();
        assert!(!service.is_busy());
        assert!(service.producers.resume(pause));
        service.spawn(async {}).unwrap();
        service.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn natural_drain_failure_is_still_reported_by_shutdown() {
        let service = EvaluationService::default();
        let mut stopped = service.stop.subscribe();
        service
            .spawn(async move { stopped.changed().await.unwrap() })
            .unwrap();
        service.spawn(async { panic!("evaluation fault") }).unwrap();
        service.producers.pause();
        assert!(service.drain_accepted().await.is_err());
        assert!(service.is_busy());
        assert!(!*service.stop.borrow());
        assert!(service.shutdown().await.is_err());
    }
}
