//! Linux clean stop engine, owned by the lifecycle after accepting a stop.
use super::*;
use runtime::quiesce::CleanStopAttempt;
use std::collections::BTreeSet;
use std::time::Duration;
use std::{future::Future, pin::Pin};
use storage::recovery::restart::{
    RestartMetadata, RestartMutation, RestartPhase as DurablePhase, RestartPurpose,
    RestartTransaction,
    clean_stop::{GenuineSeal, SealCommit},
};
use tokio::time::Instant;
use workbench_host::admin::StopTerminalReader;
use workbench_host::bootstrap::planned_exit::CleanStopExit;
use workbench_protocol::{
    namespaces::lifecycle::{
        AdminId,
        restart::{StopObservation, StopTerminal, StopTerminalReason},
    },
    wire::{InstanceEpoch, Revision},
};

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
    id: AdminId,
    accepted: Instant,
    natural_open: std::sync::Mutex<bool>,
    end_natural: watch::Sender<Option<NaturalInterrupt>>,
    phase: watch::Sender<CleanStopProgress>,
    terminal: watch::Sender<Option<StopTerminal>>,
}

#[derive(Clone, Copy)]
enum NaturalInterrupt {
    Signal,
    Public,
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
                id: AdminId::new(uuid::Uuid::new_v4().to_string()).expect("UUID is an admin ID"),
                accepted,
                natural_open: std::sync::Mutex::new(signal_count <= 1),
                end_natural: watch::channel((signal_count > 1).then_some(NaturalInterrupt::Signal))
                    .0,
                phase: watch::channel(CleanStopProgress::NaturalWait).0,
                terminal: watch::channel(None).0,
            }),
        }
    }

    /// Feed only nonzero actual signalfd reads; observer or internal-operation
    /// wakeups never count. Once this operation exists any real signal ends
    /// natural wait, whether the original request was internal or signal.
    pub fn observe_signals(&self, count: u64) {
        if count > 0 {
            let mut open = self.operation.natural_open.lock().unwrap();
            if *open {
                *open = false;
                self.operation
                    .end_natural
                    .send_replace(Some(NaturalInterrupt::Signal));
            }
        }
    }

    fn end_natural(&self) {
        *self.operation.natural_open.lock().unwrap() = false;
    }

    pub(crate) fn observation(&self, epoch: InstanceEpoch) -> Option<StopObservation> {
        self.with_natural(|| StopObservation {
            stop_id: self.operation.id.clone(),
            connection_epoch: epoch,
        })
    }

    pub(crate) fn with_natural<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let open = self.operation.natural_open.lock().unwrap();
        (*open && Instant::now() < self.operation.accepted + NATURAL_WAIT).then(f)
    }

    pub(crate) fn finish_natural(&self, observed: &StopObservation, epoch: InstanceEpoch) -> bool {
        let mut open = self.operation.natural_open.lock().unwrap();
        if !*open
            || Instant::now() >= self.operation.accepted + NATURAL_WAIT
            || observed.stop_id != self.operation.id
            || observed.connection_epoch != epoch
        {
            return false;
        }
        *open = false;
        self.operation
            .end_natural
            .send_replace(Some(NaturalInterrupt::Public));
        true
    }

    pub(crate) fn terminal(&self) -> StopTerminalReader {
        self.operation.terminal.subscribe()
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
        let terminal = match &progress {
            CleanStopProgress::Sealed { id, revision, .. } => {
                Some(AdminId::new(id.clone()).map_or(
                    StopTerminal::Unconfirmed {
                        reason: StopTerminalReason::SealNotVerified,
                    },
                    |seal_id| StopTerminal::Sealed {
                        seal_id,
                        seal_revision: Revision(*revision),
                    },
                ))
            }
            CleanStopProgress::Unsealed { .. } => Some(StopTerminal::Unsealed {
                reason: StopTerminalReason::SealNotCommitted,
            }),
            CleanStopProgress::Unconfirmed { .. } => Some(StopTerminal::Unconfirmed {
                reason: StopTerminalReason::SealNotVerified,
            }),
            _ => None,
        };
        if let Some(terminal) = terminal {
            self.end_natural();
            self.operation.terminal.send_replace(Some(terminal));
        }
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
    pub(crate) fn clean_stop_status(&self) -> (Option<CleanStop>, bool) {
        let state = self.0.state.lock().unwrap();
        (
            state.clean_stop.clone(),
            state.capture_started
                || matches!(
                    state.phase,
                    RestartPhase::ShuttingDown | RestartPhase::FailedClosed
                ),
        )
    }

    pub(crate) fn with_clean_stop_admission<T>(
        &self,
        f: impl FnOnce(Option<&CleanStop>) -> T,
    ) -> T {
        let state = self.0.state.lock().unwrap();
        f(state.clean_stop.as_ref())
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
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
        let (operation, prior, watchdog) = loop {
            let mut state = self.0.state.lock().unwrap();
            if state.capture_started
                || matches!(
                    state.phase,
                    RestartPhase::ShuttingDown | RestartPhase::FailedClosed
                )
            {
                return Err("planned capture or another shutdown already owns exit".into());
            }
            // An owned cancellation runs outside this mutex (#886). Once runtime
            // has moved its generation, closing admission makes it retire the
            // queued launches it was about to persist. Let the owner settle,
            // then take over as before; otherwise do not wait.
            if state.owned_cancel().is_some() {
                let changed = self.subscribe();
                drop(state);
                #[cfg(test)]
                self.0.hooks.clean_stop_waits_for_owner();
                wait_for_change(changed);
                continue;
            }
            let operation = CleanStop::new(accepted, signals);
            self.0.runtime.close_clean_stop_admission();
            // The Update and restart resolver runs on Linux only until ADR 0054 plan step 5.
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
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
            // Discard a mark an invalidated owner may have left behind.
            state.owned_cancel = None;
            state.clean_stop = Some(operation.clone());
            let watchdog = state.shutdown_watchdog.clone();
            self.publish(&mut state, RestartPhase::ShuttingDown);
            break (operation, prior, watchdog);
        };
        // Exit ownership is settled and the mutex is released (the observer
        // does fd I/O): the ordinary shutdown budget runs from here, before
        // any writer acknowledgement can be awaited. Not reached by a refused
        // stop, so a refusal never starts the clock.
        if let Some(watchdog) = watchdog {
            watchdog.teardown_started();
        }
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
                    owner.end_natural();
                    owner.stage(CleanStopProgress::Reaping);
                    let _ = tokio::join!(
                        exit.reap(),
                        core.0.preparing.evaluations.shutdown(),
                        core.0.gate.drained(),
                        async {
                            // Nothing takes an SDK session once the core stops; the idle ones
                            // are retired so that the reap above can finish. Not captured.
                            let stopping =
                                providers::provider::claude_agent_sdk::begin_restart_stop();
                            drop(
                                stopping
                                    .finish(owner.operation.accepted + SEAL_BUDGET)
                                    .await,
                            );
                        }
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
        loop {
            match *stop.borrow_and_update() {
                Some(NaturalInterrupt::Signal) => return "signal",
                Some(NaturalInterrupt::Public) => return "public_request",
                None => {}
            }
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
        self.owner.end_natural();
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
        // After the runs were retired: nothing takes an SDK session from here on, and the
        // sessions that were idle are retired while the runs are joined (#1763).
        let restart_stopping = providers::provider::claude_agent_sdk::begin_restart_stop();
        self.owner.stage(CleanStopProgress::Reaping);
        let (reaped, (joined, sdk), evaluated, ()) = tokio::join!(
            self.exit.reap(),
            async {
                let joined = runtime.join_clean_stop_runs().await;
                (joined, restart_stopping.finish(deadline).await)
            },
            self.core.0.preparing.evaluations.shutdown(),
            self.core.0.gate.drained()
        );
        let prepared = async {
            // Moved in, so that a failed preparation releases the sessions at once.
            let sdk = sdk;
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
            Ok::<_, String>((capture, recipes, excluded_cli, metadata, sdk))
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
            Ok((capture, recipes, excluded_cli, metadata, sdk)) if Instant::now() < deadline => {
                attempted_create = true;
                let writer = writer.clone();
                tokio::task::spawn_blocking(move || {
                    // Records the sessions' release first, so that nothing of a session stays
                    // held by this core; a run that cannot be released is left out of the capture.
                    let unconfirmed = sdk.release_holders(deadline.into_std())?;
                    if std::time::Instant::now() >= deadline.into_std() {
                        return Err("clean stop capture expired".to_owned());
                    }
                    // An id that is not a run's cannot be a member of the capture: nothing to exclude.
                    let excluded_sdk = unconfirmed
                        .keys()
                        .filter_map(|run| run.parse::<runtime::RunId>().ok())
                        .collect::<BTreeSet<_>>();
                    let created = writer
                        .mutate_restart(
                            metadata.restart_id.clone(),
                            None,
                            RestartMutation::Create(Box::new(metadata)),
                        )
                        .map_err(text)?;
                    runtime
                        .write_clean_stop_capture(
                            &capture,
                            &recipes,
                            &excluded_cli,
                            &excluded_sdk,
                            created,
                        )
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

/// Block this thread until the coordinator publishes again. Clean stop is a
/// synchronous call that may run on an executor thread; parking the thread
/// keeps the wait on the existing `Inner.changed` without another primitive.
/// `unconstrained` keeps an exhausted task budget from turning it into a spin.
fn wait_for_change(mut changed: tokio::sync::watch::Receiver<u64>) {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut change = std::pin::pin!(tokio::task::unconstrained(changed.changed()));
    while change.as_mut().poll(&mut cx).is_pending() {
        std::thread::park();
    }
}

fn text(error: impl ToString) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn natural_cut_refuses_late_audit_submission_even_before_the_owner_is_scheduled() {
        let operation = CleanStop::new(Instant::now(), 0);
        let epoch = InstanceEpoch(10);
        let observed = operation.observation(epoch).unwrap();
        let (writer, mut commands) = tokio::sync::mpsc::unbounded_channel();
        let (ack, received) = tokio::sync::oneshot::channel();
        assert!(
            operation
                .with_natural(|| writer.send(("accept", ack)).unwrap())
                .is_some()
        );
        let (name, held) = commands.recv().await.unwrap();
        assert_eq!(name, "accept");
        assert!(!operation.finish_natural(&observed, InstanceEpoch(11)));
        assert!(operation.observation(epoch).is_some());
        tokio::time::advance(NATURAL_WAIT).await;
        held.send(()).unwrap();
        received.await.unwrap();
        assert!(
            operation
                .with_natural(|| panic!("a late ACK must not enqueue Start"))
                .is_none()
        );
        assert!(!operation.finish_natural(&observed, epoch));
        assert!(operation.observation(epoch).is_none());
        assert!(matches!(
            commands.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn stop_notices_expose_only_typed_terminal_facts_not_storage_errors() {
        let operation = CleanStop::new(Instant::now(), 0);
        let reader = operation.terminal();
        operation.stage(CleanStopProgress::Unconfirmed {
            id: Some("private-storage-id".into()),
            reason: "sensitive error /db/path argv and tool arguments".into(),
        });
        let fact = reader.borrow().clone();
        assert_eq!(
            fact,
            Some(StopTerminal::Unconfirmed {
                reason: StopTerminalReason::SealNotVerified,
            })
        );
        let wire = serde_json::to_string(&fact).unwrap();
        for private in ["private-storage-id", "/db/path", "argv", "tool arguments"] {
            assert!(!wire.contains(private), "{wire}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_real_following_signals_end_natural_wait() {
        let internal = CleanStop::new(Instant::now(), 0);
        let term = CleanStop::new(Instant::now(), 1);
        let pair = CleanStop::new(Instant::now(), 2);
        assert!(matches!(
            *pair.operation.end_natural.borrow(),
            Some(NaturalInterrupt::Signal)
        ));
        for operation in [internal, term] {
            let mut seen = operation.operation.end_natural.subscribe();
            assert!(seen.borrow().is_none());
            operation.observe_signals(0);
            assert!(!seen.has_changed().unwrap());
            operation.observe_signals(1);
            seen.wait_for(|v| matches!(v, Some(NaturalInterrupt::Signal)))
                .await
                .unwrap();
            assert_eq!(
                *operation.subscribe().borrow(),
                CleanStopProgress::NaturalWait
            );
        }
    }
}
