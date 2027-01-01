//! Exit resources owned by the clean stop: runtime resources and the SQLite
//! writer. The index owner alone stops at StopRequested, before the storage barrier.
use super::*;
use recorder::storage_bridge::DrainReport;
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExitStage {
    SpawnFenceClosed = 1,
    StopRequested = 2,
    ChildrenReaped = 3,
    WorkersJoined = 4,
}
struct Workers {
    services: services::BackgroundServices,
    reclaim: Option<runtime::thread_retention::ReclaimExecutor>,
    auto_archive: Option<crate::thread_retention::AutoArchiveOwner>,
    index_owner: Option<thread_index::ThreadIndexOwner>,
    tasks: Vec<JoinHandle<()>>,
}
type RestartDrainReports = (DrainReport, DrainReport);

/// Exit resources owned by the clean stop. Owned, non-serializable state.
/// An interrupted join remains in this owner; no abort/detach/discard fallback.
pub struct PlannedExit {
    ledger: sandbox::SpawnLedger,
    runtime: AgentRuntime,
    area_tasks: AreaTasks,
    workers: Option<Workers>,
    joining: Option<JoinHandle<(Workers, Result<(), String>)>>,
    fence: Option<JoinHandle<()>>,
    bridge: Option<OwnedStorageBridge>,
    writer: storage::StorageHandle,
    workers_result: Option<Result<(), String>>,
    scratch_archive: Arc<runtime::scratch::archive::ArchiveService>,
}
impl BootstrappedHost {
    pub fn take_clean_stop_exit(
        &mut self,
        gate: &restart::HostRestartGate,
    ) -> Result<CleanStopExit, String> {
        self.check_clean_stop_exit_owner(gate)?;
        if gate.phase() != restart::HostRestartPhase::ShuttingDown {
            return Err("clean stop does not own host shutdown".into());
        }
        self.graph_collector.invalidate();
        let resources = self.take_exit_resources()?;
        self.clean_exit_owned = true;
        let history = self.history_owner.take();
        if let Some(history) = &history {
            history.request_stop();
        }
        Ok(CleanStopExit(resources, history))
    }

    pub fn check_clean_stop_exit_owner(
        &self,
        gate: &restart::HostRestartGate,
    ) -> Result<(), String> {
        let own = self.host.lock().unwrap().service().restart_gate();
        if gate.same_instance(&own) && self.bridge.is_some() {
            Ok(())
        } else {
            Err("clean stop does not own host shutdown".into())
        }
    }

    fn take_exit_resources(&mut self) -> Result<PlannedExit, String> {
        let bridge = self
            .bridge
            .take()
            .ok_or("planned storage bridge is not owned")?;
        let writer = bridge.handle();
        let tasks = self
            .host
            .lock()
            .unwrap()
            .service_mut()
            .take_background_tasks();
        Ok(PlannedExit {
            scratch_archive: self.scratch_archive.clone(),
            ledger: self.spawn_ledger.clone(),
            runtime: self.runtime.clone(),
            area_tasks: self.area_tasks.clone(),
            workers: Some(Workers {
                services: std::mem::take(&mut self.services),
                reclaim: self.reclaim.take(),
                auto_archive: self.auto_archive.take(),
                index_owner: self.thread_index_owner.take(),
                tasks,
            }),
            joining: None,
            fence: None,
            bridge: Some(bridge),
            writer,
            workers_result: None,
        })
    }
}

pub struct CleanStopExit(PlannedExit, Option<storage::history::background::Owner>);

impl CleanStopExit {
    pub fn writer(&self) -> storage::StorageHandle {
        self.0.writer()
    }
    /// Reaping may unblock an excluded tool wave. Its owner is still joined
    /// by the runtime; process death alone is not proof of a tool result.
    pub async fn reap(&mut self) -> Result<(), String> {
        let mut failure = None;
        for stage in [
            ExitStage::StopRequested,
            ExitStage::SpawnFenceClosed,
            ExitStage::ChildrenReaped,
        ] {
            remember(&mut failure, self.0.run_stage(stage).await);
        }
        failure.map_or(Ok(()), Err)
    }

    /// Only call after run owners are joined; the bridge must see their last
    /// events before it stops. The qualified Barrier is the caller's next step.
    pub async fn drain(&mut self) -> Result<(), String> {
        let workers = self.0.run_stage(ExitStage::WorkersJoined).await;
        let history = if let Some(mut history) = self.1.take() {
            tokio::task::spawn_blocking(move || history.stop())
                .await
                .map_err(|e| e.to_string())
        } else {
            Ok(())
        };
        let archive = self.0.scratch_archive();
        let cleanup = tokio::task::spawn_blocking(move || archive.stop_cleanup())
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
        let mut bridge = self.0.bridge.take().ok_or("clean storage bridge missing")?;
        let subscriber = tokio::task::spawn_blocking(move || {
            let result = drain_restart_bridge(&mut bridge);
            // Keep the owning writer alive until the commit/abandon decision.
            (bridge, result)
        })
        .await
        .map_err(|e| e.to_string())?;
        let (bridge, result) = subscriber;
        self.0.bridge = Some(bridge);
        let (flushed, tail) = workers.and(history).and(cleanup).and(result)?;
        if let Some(sample) = flushed.first_oversize().or_else(|| tail.first_oversize()) {
            let rejected = flushed
                .rejected_oversize()
                .saturating_add(tail.rejected_oversize());
            tracing::warn!(
                target: "clean_stop",
                rejected,
                kind = sample.kind,
                subkind = sample.subkind,
                run_id = sample.run_id.as_deref(),
                actual = sample.actual,
                max = sample.max,
                "clean stop proceeding after oversized stream events were rejected"
            );
        }
        if let Some(sample) = flushed.first_secret().or_else(|| tail.first_secret()) {
            let rejected = flushed
                .rejected_secret()
                .saturating_add(tail.rejected_secret());
            tracing::warn!(
                target: "clean_stop",
                rejected,
                kind = sample.kind,
                subkind = sample.subkind,
                field = sample.field,
                rule = %sample.rule,
                "clean stop proceeding after secret guard rejected stream events"
            );
        }
        Ok(())
    }
}

fn drain_restart_bridge(bridge: &mut OwnedStorageBridge) -> Result<RestartDrainReports, String> {
    // Always join the subscriber, even when the flush report or ACK failed.
    let flushed = bridge.flush_report();
    let tail = bridge.shutdown_report();
    let checked = |report: std::io::Result<DrainReport>| {
        let report = report.map_err(|e| e.to_string())?;
        match report.fatal_error() {
            Some(error) => Err(error.to_owned()),
            None => Ok(report),
        }
    };
    Ok((checked(flushed)?, checked(tail)?))
}

impl PlannedExit {
    fn scratch_archive(&self) -> Arc<runtime::scratch::archive::ArchiveService> {
        self.scratch_archive.clone()
    }
    fn writer(&self) -> storage::StorageHandle {
        self.writer.clone()
    }
    async fn run_stage(&mut self, stage: ExitStage) -> Result<(), String> {
        match stage {
            ExitStage::SpawnFenceClosed => {
                let ledger = self.ledger.clone();
                let task = self.fence.get_or_insert_with(|| {
                    tokio::task::spawn_blocking(move || ledger.close_fence())
                });
                let result = (&mut *task).await;
                self.fence = None;
                result.map_err(|_| "spawn fence worker panicked")?;
            }
            ExitStage::StopRequested => {
                if let Some(owner) = self.workers.as_mut().and_then(|w| w.index_owner.as_mut()) {
                    owner.stop().map_err(|e| e.to_string())?;
                }
                if let Some(workers) = self.workers.as_mut() {
                    workers.services.request_planned_stop();
                    if let Some(owner) = &workers.auto_archive {
                        owner.request_stop();
                    }
                    if let Some(reclaim) = &workers.reclaim {
                        reclaim.request_stop();
                    }
                }
                self.area_tasks.request_stop();
                // Stops the separately owned scheduler; finite cleanup was
                // drained and synchronously sealed before capture.
                self.runtime.learning_gate().close();
                if let Some(pr) = self.runtime.pull_requests() {
                    pr.shutdown();
                }
            }
            ExitStage::ChildrenReaped => {
                self.ledger.stop_all_children();
                self.ledger
                    .reap_all_children()
                    .await
                    .map_err(|_| "owned child reap unconfirmed")?;
            }
            ExitStage::WorkersJoined => {
                if let Some(result) = &self.workers_result {
                    return result.clone();
                }
                if self.joining.is_none() {
                    let mut workers = self.workers.take().ok_or("planned workers missing")?;
                    let area = self.area_tasks.clone();
                    let runtime = self.runtime.clone();
                    let ledger = self.ledger.clone();
                    self.joining = Some(tokio::spawn(async move {
                        let mut failure = None;
                        remember(
                            &mut failure,
                            ledger.join_workers().await.map_err(|e| e.to_string()),
                        );
                        if ledger.worker_stats().panicked != 0 {
                            failure.get_or_insert_with(|| "owned ledger worker panicked".into());
                        }
                        remember(
                            &mut failure,
                            workers.services.shutdown().await.map_err(|e| e.to_string()),
                        );
                        for task in workers.tasks.drain(..) {
                            remember(
                                &mut failure,
                                task.await
                                    .map_err(|_| "host background task panicked".into()),
                            );
                        }
                        remember(
                            &mut failure,
                            area.shutdown().await.map_err(|e| e.to_string()),
                        );
                        remember(&mut failure, runtime.join_learning_for_planned_exit().await);
                        if let Some(mut owner) = workers.auto_archive.take() {
                            remember(
                                &mut failure,
                                tokio::task::spawn_blocking(move || owner.shutdown())
                                    .await
                                    .map_err(|_| "auto archive join panicked".to_owned())
                                    .and_then(|r| r),
                            );
                        }
                        if let Some(reclaim) = workers.reclaim.take() {
                            remember(
                                &mut failure,
                                tokio::task::spawn_blocking(move || reclaim.try_shutdown())
                                    .await
                                    .map_err(|_| "reclaim join worker panicked".into())
                                    .and_then(|r| r.map_err(|_| "reclaim worker panicked".into())),
                            );
                        }
                        (workers, failure.map_or(Ok(()), Err))
                    }));
                }
                let joined = self.joining.as_mut().unwrap().await;
                self.joining = None;
                let result = match joined {
                    Ok((workers, result)) => {
                        self.workers = Some(workers);
                        result
                    }
                    Err(_) => Err("planned join worker panicked".into()),
                };
                self.workers_result = Some(result.clone());
                result?;
            }
        }
        Ok(())
    }
}
fn remember(failure: &mut Option<String>, result: Result<(), String>) {
    if let Err(error) = result {
        failure.get_or_insert(error);
    }
}
