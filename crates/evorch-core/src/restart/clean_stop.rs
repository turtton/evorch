//! Linux clean stop engine, owned by the lifecycle after accepting a stop.
use super::*;
use runtime::quiesce::CleanStopAttempt;
use std::time::Duration;
use std::{future::Future, pin::Pin};
use storage::recovery::restart::{
    RestartMetadata, RestartMutation, RestartPhase as DurablePhase, RestartPurpose,
    RestartTransaction,
    clean_stop::{GenuineSeal, SealCommit},
};
use tokio::time::Instant;
use workbench_host::bootstrap::planned_exit::CleanStopExit;

const NATURAL_WAIT: Duration = Duration::from_secs(45);
const SEAL_BUDGET: Duration = Duration::from_secs(75);
pub(crate) type CleanStopRecipes =
    Pin<Box<dyn Future<Output = Result<public::Recipes, String>> + Send>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanStopOrigin {
    Internal,
    Signal,
    SignalReaderFailed,
}

#[derive(Clone)]
pub struct CleanStop {
    operation: Arc<Operation>,
}

struct Operation {
    accepted: Instant,
    end_natural: watch::Sender<bool>,
    phase: watch::Sender<CleanStopProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanStopProgress {
    NaturalWait,
    Interrupted,
    Reaping,
    Storage,
    Sealed {
        id: String,
        revision: u64,
        digest: String,
    },
    Unsealed {
        id: Option<String>,
        reason: String,
    },
    Unconfirmed {
        id: Option<String>,
        reason: String,
    },
}

impl CleanStop {
    fn new(accepted: Instant, signal_count: u64) -> Self {
        Self {
            operation: Arc::new(Operation {
                accepted,
                end_natural: watch::channel(signal_count > 1).0,
                phase: watch::channel(CleanStopProgress::NaturalWait).0,
            }),
        }
    }

    /// Feed only nonzero actual signalfd reads; observer or internal-operation
    /// wakeups never count. Once this operation exists any real signal ends
    /// natural wait, whether the original request was internal or signal.
    pub fn observe_signals(&self, count: u64) {
        if count > 0 {
            self.operation.end_natural.send_replace(true);
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<CleanStopProgress> {
        self.operation.phase.subscribe()
    }

    pub async fn finished(&self) -> CleanStopProgress {
        let mut phase = self.subscribe();
        phase
            .wait_for(|p| {
                matches!(
                    p,
                    CleanStopProgress::Sealed { .. }
                        | CleanStopProgress::Unsealed { .. }
                        | CleanStopProgress::Unconfirmed { .. }
                )
            })
            .await
            .expect("operation owns progress sender")
            .clone()
    }

    fn stage(&self, progress: CleanStopProgress) {
        let stage = match progress {
            CleanStopProgress::NaturalWait => "natural",
            CleanStopProgress::Interrupted => "interrupt",
            CleanStopProgress::Reaping => "reap",
            CleanStopProgress::Storage => "storage",
            CleanStopProgress::Sealed { .. } => "sealed",
            CleanStopProgress::Unsealed { .. } => "unsealed",
            CleanStopProgress::Unconfirmed { .. } => "unconfirmed",
        };
        tracing::info!(target: "clean_stop", stage, elapsed_ms = self.operation.accepted.elapsed().as_millis() as u64);
        self.operation.phase.send_replace(progress);
    }
}

impl RestartCoordinator {
    pub(crate) fn host_restart_gate(&self) -> runtime::quiesce::HostRestartGate {
        self.0.gate.clone()
    }

    /// `metadata` comes from the owning core (no ticket/successor). Take host
    /// resources synchronously before starting the detached finalizer.
    pub(crate) fn request_clean_stop_with_recipes(
        &self,
        host: &mut BootstrappedHost,
        origin: CleanStopOrigin,
        signals: u64,
        metadata: Result<RestartMetadata, String>,
        source: CleanStopRecipes,
    ) -> Result<CleanStop, String> {
        let accepted = Instant::now();
        if (origin == CleanStopOrigin::Signal) != (signals > 0) {
            return Err("clean stop origin did not match actual signal receipt".into());
        }
        if metadata
            .as_ref()
            .is_ok_and(|m| m.purpose != RestartPurpose::CleanStop)
        {
            return Err("clean stop cannot use planned restart metadata".into());
        }
        if let Some(operation) = &self.0.state.lock().unwrap().clean_stop {
            operation.observe_signals(signals);
            return Ok(operation.clone());
        }
        host.check_clean_stop_exit_owner(&self.0.gate)?;
        let storage = host.storage_config().clone();
        let invocations = host
            .host
            .lock()
            .map_err(text)?
            .service()
            .invocations()
            .clone();
        let (operation, prior) = {
            let mut state = self.0.state.lock().unwrap();
            if state.capture_started
                || matches!(
                    state.phase,
                    RestartPhase::ShuttingDown | RestartPhase::FailedClosed
                )
            {
                return Err("planned capture or another shutdown already owns exit".into());
            }
            let operation = CleanStop::new(accepted, signals);
            self.0.runtime.close_clean_stop_admission();
            state.cancel_resolution();
            for producer in &self.0.producers {
                producer.close();
            }
            self.0.runtime.learning_gate().close();
            self.0.preparing.evaluations.producers.close();
            self.0
                .gate
                .transition(state.generation, HostRestartPhase::ShuttingDown);
            Self::abort_worker(&mut state);
            state.sealed = None;
            state.attempt = None;
            let prior = state.id.take();
            state.clean_stop = Some(operation.clone());
            self.publish(&mut state, RestartPhase::ShuttingDown);
            (operation, prior)
        };
        operation.stage(CleanStopProgress::NaturalWait);
        let mut exit = host.take_clean_stop_exit(&self.0.gate)?;
        let core = self.clone();
        let owner = operation.clone();
        let worker = tokio::spawn(async move {
            // The runtime's manual-launch gate spans accepted writer ACKs.
            // The owner and admission fence above must be visible while this waits.
            let runtime = core.0.runtime.clone();
            let attempt = match tokio::task::spawn_blocking(move || runtime.begin_clean_stop())
                .await
                .map_err(text)
                .and_then(|result| result.map_err(text))
            {
                Ok(attempt) => attempt,
                Err(reason) => {
                    owner.stage(CleanStopProgress::Reaping);
                    let _ = tokio::join!(
                        exit.reap(),
                        core.0.preparing.evaluations.shutdown(),
                        core.0.gate.drained()
                    );
                    let _ = exit.drain().await;
                    drop(exit);
                    owner.stage(CleanStopProgress::Unconfirmed { id: None, reason });
                    return;
                }
            };
            let exit = Finalizer {
                core,
                owner,
                attempt,
                metadata,
                source,
                storage,
                exit,
                invocations,
                prior,
            };
            exit.run().await;
        });
        let owner = operation.clone();
        tokio::spawn(async move {
            if let Err(error) = worker.await {
                owner.stage(CleanStopProgress::Unconfirmed {
                    id: None,
                    reason: format!("clean stop owner did not reach its exit receipt: {error}"),
                });
            }
        });
        Ok(operation)
    }
}

struct Finalizer {
    core: RestartCoordinator,
    owner: CleanStop,
    attempt: CleanStopAttempt,
    metadata: Result<RestartMetadata, String>,
    source: CleanStopRecipes,
    storage: storage::StorageConfig,
    exit: CleanStopExit,
    invocations: Arc<workbench_host::invocations::InvocationRegistry>,
    prior: Option<RestartId>,
}

impl Finalizer {
    async fn natural_wait(&mut self) -> &'static str {
        let mut stop = self.owner.operation.end_natural.subscribe();
        let mut runtime = self.core.0.runtime.subscribe_restart_state();
        let natural = tokio::time::sleep_until(self.owner.operation.accepted + NATURAL_WAIT);
        tokio::pin!(natural);
        while !*stop.borrow_and_update() {
            if !matches!(
                self.core.0.runtime.clean_stop_safe_points(&self.attempt),
                Ok(false)
            ) {
                return "checkpoint";
            }
            tokio::select! {
                _ = &mut natural => return "deadline",
                _ = stop.changed() => {},
                _ = runtime.changed() => {},
            }
        }
        "signal"
    }

    async fn run(mut self) {
        let deadline = self.owner.operation.accepted + SEAL_BUDGET;
        let commit = SealCommit::new(deadline.into_std());
        let expiration = tokio::spawn({
            let commit = commit.clone();
            async move {
                tokio::time::sleep_until(deadline).await;
                commit.abandon();
            }
        });
        let trigger = if self.metadata.is_ok() {
            self.natural_wait().await
        } else {
            "unavailable"
        };
        tracing::info!(target: "clean_stop", trigger, "clean stop natural wait ended");
        let runtime = self.core.0.runtime.clone();
        let interrupted = runtime
            .interrupt_clean_stop(&self.attempt, deadline)
            .map_err(text);
        self.owner.stage(CleanStopProgress::Interrupted);
        let mut attempted_create = false;
        let drain = tokio::time::timeout_at(deadline, async {
            self.core.0.gate.drained().await;
            for producer in &self.core.0.producers {
                producer.drained().await;
            }
        })
        .await
        .map_err(|_| "clean stop business drain expired".to_string());
        let prepared = async {
            interrupted?;
            drain?;
            let metadata = self.metadata.clone()?;
            let invocations = self.invocations.clone();
            let excluded_cli =
                tokio::task::spawn_blocking(move || invocations.settle_for_clean_stop())
                    .await
                    .map_err(text)?
                    .map_err(text)?;
            let capture = tokio::time::timeout_at(deadline, async {
                let mut changed = runtime.subscribe_restart_state();
                // First real boundary after approval shutdown is eligible.
                // Components with an active shell at the natural cut remain
                // excluded even if reaping makes them reach a boundary.
                loop {
                    if runtime
                        .clean_stop_capture_ready(&self.attempt)
                        .map_err(text)?
                    {
                        break;
                    }
                    changed.changed().await.map_err(text)?;
                }
                runtime
                    .reserve_clean_stop_capture(&self.attempt)
                    .map_err(text)
            })
            .await
            .map_err(|_| "clean stop preparation expired".to_string())??;
            self.core.0.gate.close_clean_capture_ingress();
            self.core.0.gate.drained().await;
            Ok::<_, String>((capture, excluded_cli, metadata))
        }
        .await;
        self.core.0.gate.close_clean_capture_ingress();
        let retired = runtime.retire_clean_stop(&self.attempt).map_err(text);
        self.owner.stage(CleanStopProgress::Reaping);
        let (reaped, joined, evaluated, ()) = tokio::join!(
            self.exit.reap(),
            runtime.join_clean_stop_runs(),
            self.core.0.preparing.evaluations.shutdown(),
            self.core.0.gate.drained()
        );
        let prepared = async {
            let (capture, excluded_cli, metadata) = prepared?;
            retired?;
            reaped?;
            joined.map_err(text)?;
            evaluated.map_err(text)?;
            // An interrupted model can still be finalizing a snapshot at the
            // cut. The frozen acknowledgement decides eligibility; only read
            // authoritative recipes after those last dispatch tails have joined.
            if Instant::now() >= deadline {
                return Err("clean stop recipe observation expired".into());
            }
            let recipes = (&mut self.source).await?;
            Ok::<_, String>((capture, recipes, excluded_cli, metadata))
        }
        .await;

        let writer = self.exit.writer();
        let prior_aborted = if let Some(prior) = self.prior {
            let storage = self.storage.clone();
            let writer = writer.clone();
            tokio::task::spawn_blocking(move || abort_planned(&writer, &storage, prior))
                .await
                .map_err(text)
                .and_then(|result| result)
        } else {
            Ok(())
        };
        let captured = match prepared.and_then(|capture| prior_aborted.map(|()| capture)) {
            Ok((capture, recipes, excluded_cli, metadata)) if Instant::now() < deadline => {
                attempted_create = true;
                let writer = writer.clone();
                tokio::task::spawn_blocking(move || {
                    let created = writer
                        .mutate_restart(
                            metadata.restart_id.clone(),
                            None,
                            RestartMutation::Create(Box::new(metadata)),
                        )
                        .map_err(text)?;
                    runtime
                        .write_clean_stop_capture(&capture, &recipes, &excluded_cli, created)
                        .map_err(text)
                })
                .await
                .map_err(text)
                .and_then(|r| r)
            }
            Ok(_) => Err("clean stop capture expired".into()),
            Err(reason) => Err(reason),
        };
        self.owner.stage(CleanStopProgress::Storage);
        let drained = self.exit.drain().await;
        let mut outcome = match captured.and_then(|tx| drained.map(|()| tx)) {
            Ok(tx) if Instant::now() < deadline => {
                let storage = self.storage.clone();
                let permit = commit.clone();
                let id = tx.metadata.restart_id.clone();
                match tokio::task::spawn_blocking(move || seal(&writer, &storage, permit, tx)).await
                {
                    Ok(Ok(sealed)) => CleanStopProgress::Sealed {
                        id: sealed.id().into(),
                        revision: sealed.revision(),
                        digest: sealed.digest().into(),
                    },
                    Ok(Err(progress)) => progress,
                    Err(error) => CleanStopProgress::Unconfirmed {
                        id: Some(id),
                        reason: text(error),
                    },
                }
            }
            Ok(_) => CleanStopProgress::Unsealed {
                id: None,
                reason: "clean stop seal expired".into(),
            },
            Err(reason) => CleanStopProgress::Unsealed { id: None, reason },
        };
        expiration.abort();
        let _ = expiration.await;
        if attempted_create
            && let Ok(pending_metadata) = self.metadata.clone()
            && let CleanStopProgress::Unsealed { id, reason } = &mut outcome
        {
            commit.abandon();
            let writer = self.exit.writer();
            let storage = self.storage.clone();
            let diagnostic = reason.clone();
            let found = tokio::task::spawn_blocking(move || {
                let db = storage::Database::open_read_only(&storage.db_path).map_err(text)?;
                let row = db
                    .restart_transaction(&pending_metadata.restart_id)
                    .map_err(text)?;
                let Some(row) = row.filter(|row| row.metadata == pending_metadata) else {
                    return Ok(None);
                };
                if matches!(
                    row.phase,
                    DurablePhase::Preparing | DurablePhase::Capturing | DurablePhase::Committed
                ) {
                    writer
                        .invalidate_restart(
                            row.metadata.restart_id.clone(),
                            row.revision,
                            diagnostic,
                        )
                        .map_err(text)?;
                }
                Ok::<_, String>(Some(row.metadata.restart_id))
            })
            .await;
            if let Ok(Ok(Some(found))) = found {
                *id = Some(found);
            }
        }
        let owner = self.owner.clone();
        drop(self);
        owner.stage(outcome);
    }
}

fn abort_planned(
    writer: &storage::StorageHandle,
    storage: &storage::StorageConfig,
    prior: RestartId,
) -> Result<(), String> {
    let id = prior.public_id().as_str().to_string();
    let db = storage::Database::open_read_only(&storage.db_path).map_err(text)?;
    let Some(tx) = db.restart_transaction(&id).map_err(text)? else {
        return Ok(());
    };
    if !matches!(tx.metadata.purpose, RestartPurpose::PlannedExec(_)) {
        return Err("clean stop cannot repurpose the previous restart transaction".into());
    }
    if matches!(tx.phase, DurablePhase::Aborted | DurablePhase::Invalidated) {
        return Ok(());
    }
    let reason = "planned preparation interrupted by clean stop".to_string();
    let mutation = match tx.phase {
        DurablePhase::Preparing => RestartMutation::Abort { reason },
        DurablePhase::Capturing | DurablePhase::Committed => RestartMutation::Invalidate { reason },
        _ => return Err("prior planned restart may already own execution".into()),
    };
    let _ack = writer.mutate_restart(id.clone(), Some(tx.revision), mutation);
    let readback = db.restart_transaction(&id).map_err(text)?;
    if !readback.is_some_and(|row| {
        row.metadata == tx.metadata
            && row.revision == tx.revision + 1
            && matches!(row.phase, DurablePhase::Aborted | DurablePhase::Invalidated)
    }) {
        return Err("planned preparation disposition unconfirmed".into());
    }
    Ok(())
}

fn seal(
    writer: &storage::StorageHandle,
    storage: &storage::StorageConfig,
    commit: SealCommit,
    tx: RestartTransaction,
) -> Result<GenuineSeal, CleanStopProgress> {
    let id = tx.metadata.restart_id.clone();
    let unsealed = |reason: String| CleanStopProgress::Unsealed {
        id: Some(id.clone()),
        reason,
    };
    let unknown = |reason: String| CleanStopProgress::Unconfirmed {
        id: Some(id.clone()),
        reason,
    };
    let digest = tx
        .manifest_digest
        .clone()
        .ok_or_else(|| unsealed("missing capture digest".into()))?;
    let revision = tx
        .revision
        .checked_add(1)
        .ok_or_else(|| unsealed("seal revision exhausted".into()))?;
    writer
        .barrier_for_clean_stop(&commit)
        .map_err(|e| unsealed(text(e)))?;
    let ack = writer.mutate_restart(
        id.clone(),
        Some(tx.revision),
        RestartMutation::SealCleanStop {
            capture_digest: digest.clone(),
            commit: commit.clone(),
        },
    );
    let db = storage::Database::open_read_only(&storage.db_path).map_err(|e| unknown(text(e)))?;
    let row = db
        .restart_transaction(&id)
        .map_err(|e| unknown(text(e)))?
        .ok_or_else(|| unknown("seal transaction disappeared".into()))?;
    if row == tx
        && let Err(error) = ack
    {
        return Err(unsealed(text(error)));
    }
    if row.phase != DurablePhase::Sealed
        || row.revision != revision
        || row.metadata != tx.metadata
        || row.manifest_digest.as_deref() != Some(digest.as_str())
    {
        return Err(unknown("seal readback did not match capture".into()));
    }
    db.read_clean_stop_seal(&id, tx.metadata.storage_version)
        .map_err(|e| unknown(text(e)))
}

fn text(error: impl ToString) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_real_following_signals_end_natural_wait() {
        let internal = CleanStop::new(Instant::now(), 0);
        let term = CleanStop::new(Instant::now(), 1);
        let pair = CleanStop::new(Instant::now(), 2);
        assert!(*pair.operation.end_natural.borrow());
        for operation in [internal, term] {
            let mut seen = operation.operation.end_natural.subscribe();
            assert!(!*seen.borrow());
            operation.observe_signals(0);
            assert!(!seen.has_changed().unwrap());
            operation.observe_signals(1);
            seen.wait_for(|v| *v).await.unwrap();
            assert_eq!(
                *operation.subscribe().borrow(),
                CleanStopProgress::NaturalWait
            );
        }
    }
}
