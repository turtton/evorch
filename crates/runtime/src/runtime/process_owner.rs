//! One offline operation owns a fresh process ledger. Keep retirement
//! independent of the caller, including when it is dropped during a wait.
use super::{AgentRuntime, lock_runs};
use event_bus::AgentRunPhase;
use sandbox::SpawnLedger;
use std::{io, time::Duration};
use tokio::{sync::oneshot, task::JoinHandle};

pub struct ProcessOwner {
    done: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl ProcessOwner {
    /// For a single fresh benchmark or evaluation phase. Never pass the
    /// resident host's ledger or its shared production runtime.
    pub fn new(ledger: SpawnLedger, runtime: Option<AgentRuntime>) -> Self {
        Self::with_cleanup(ledger, runtime, |_| Ok(()))
    }

    /// The blocking callback owns the workspace lease and, for recorded
    /// replays, the database bridge. It receives the retirement proof before
    /// it may release those resources. It runs even on abandonment.
    pub fn with_cleanup(
        ledger: SpawnLedger,
        runtime: Option<AgentRuntime>,
        cleanup: impl FnOnce(bool) -> io::Result<()> + Send + 'static,
    ) -> Self {
        let (done, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = stopped.await;
            let retired = retire(ledger, runtime).await;
            let confirmed = retired.is_ok();
            let cleaned = tokio::task::spawn_blocking(move || cleanup(confirmed))
                .await
                .map_err(io::Error::other)?;
            retired.and(cleaned)
        });
        Self { done, task }
    }

    /// The deadline bounds the caller's wait. A slow owner retains the
    /// lease and continues joining even when the wait is abandoned.
    pub async fn finish(self) -> io::Result<()> {
        let _ = self.done.send(());
        tokio::time::timeout(Duration::from_secs(30), self.task)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process teardown could not be confirmed",
                )
            })?
            .map_err(io::Error::other)?
    }
}

async fn retire(ledger: SpawnLedger, runtime: Option<AgentRuntime>) -> io::Result<()> {
    if let Some(runtime) = &runtime {
        // A dropped driver may have orphaned a whole delegation subtree.
        // Also settle runs left active after a driver's own bounded wait.
        for run in runtime.dispatch_pending_admissions() {
            let _ = runtime.cancel_subtree(run);
        }
        for agent in runtime.list_agents() {
            if matches!(
                agent.phase,
                AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting
            ) {
                let _ = runtime.cancel_subtree(agent.run_id);
            }
        }
    }
    let ledger = tokio::task::spawn_blocking(move || {
        ledger.close_fence();
        ledger.stop_all_children();
        ledger
    })
    .await
    .map_err(io::Error::other)?;
    let (children, workers, runs) =
        tokio::join!(ledger.reap_all_children(), ledger.join_workers(), async {
            if let Some(runtime) = runtime {
                runtime
                    .drain_lane_admissions()
                    .await
                    .map_err(io::Error::other)?;
                runtime
                    .join_dispatch_admissions()
                    .await
                    .map_err(io::Error::other)?;
                // Only the offline owner can take the joins of these retired runs.
                // Never await a run with the registry locked.
                let handles: Vec<_> = lock_runs(&runtime.shared.runs)
                    .values_mut()
                    .filter_map(|entry| entry._join.take())
                    .collect();
                let mut failure = None;
                for handle in handles {
                    if let Err(error) = handle.await {
                        failure.get_or_insert(error);
                    }
                }
                if let Some(error) = failure {
                    return Err(io::Error::other(error));
                }
                if !runtime.dispatch_pending_admissions().is_empty()
                    || runtime.list_agents().iter().any(|a| {
                        matches!(
                            a.phase,
                            AgentRunPhase::Pending
                                | AgentRunPhase::Running
                                | AgentRunPhase::Waiting
                        )
                    })
                {
                    return Err(io::Error::other("an offline agent is still active"));
                }
            }
            Ok(())
        });
    children.map_err(io::Error::other)?;
    workers.map_err(io::Error::other)?;
    if ledger.worker_stats().panicked != 0 {
        return Err(io::Error::other("offline supervisor panicked"));
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropped_owner_holds_the_lease_through_worker_join() {
        let ledger = SpawnLedger::new();
        let (release, worker) = oneshot::channel();
        ledger
            .admit()
            .unwrap()
            .spawn_worker("offline-test", async move {
                let _ = worker.await;
            });
        let (cleaned, mut proof) = oneshot::channel();
        let mut fence = ledger.watch_fence();
        let owner = ProcessOwner::with_cleanup(ledger.clone(), None, move |confirmed| {
            let _ = cleaned.send(confirmed);
            Ok(())
        });
        drop(owner);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ledger.is_fenced() {
                fence.changed().await.unwrap();
            }
            assert!(matches!(
                proof.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            release.send(()).unwrap();
            assert!(proof.await.unwrap());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unconfirmed_retirement_is_reported_before_release() {
        let ledger = SpawnLedger::new();
        ledger
            .admit()
            .unwrap()
            .spawn_worker("failing-supervisor", async {
                panic!("intentional supervisor failure");
            });
        let (cleaned, proof) = oneshot::channel();
        let owner = ProcessOwner::with_cleanup(ledger, None, move |confirmed| {
            cleaned.send(confirmed).unwrap();
            Ok(())
        });
        assert!(owner.finish().await.is_err());
        assert!(!proof.await.unwrap());
    }
}
