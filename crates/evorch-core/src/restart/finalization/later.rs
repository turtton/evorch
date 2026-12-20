use super::*;
use core_launcher::handoff::{CurrentImage, targets::CaptureCheckedTarget};
use sha2::{Digest, Sha256};
use storage::recovery::restart::RestartMetadata;
use workbench_host::bootstrap::planned_exit::RestartTransactionGuard;

/// Consumes only the result of the reversible pre-capture child reprobe.
/// No transaction, target or exec capability is returned to a waiter.
pub struct FinalizationTarget {
    current: Arc<CurrentImage>,
    environment: Option<FinalizationEnvironment>,
    checked: CaptureCheckedTarget,
    #[cfg(test)]
    pub(crate) observe: Option<Arc<dyn Fn(ExitStage) + Send + Sync>>,
    #[cfg(test)]
    pub(crate) after: Option<Arc<dyn Fn(ExitStage) + Send + Sync>>,
}
impl FinalizationTarget {
    pub fn new(current: Arc<CurrentImage>, checked: CaptureCheckedTarget) -> Self {
        Self {
            current,
            checked,
            environment: None,
            #[cfg(test)]
            observe: None,
            #[cfg(test)]
            after: None,
        }
    }
    pub fn with_environment(mut self, environment: FinalizationEnvironment) -> Self {
        self.environment = Some(environment);
        self
    }
    fn check(&self, metadata: &RestartMetadata) -> Result<(), String> {
        let target = self
            .checked
            .before_exec(&self.current)
            .map_err(|e| e.to_string())?;
        let request = self.checked.request();
        let description = target.description();
        let planned = metadata.planned_target().ok_or("not a planned exec")?;
        if planned.target_identity != request.id()
            || planned.successor_build != description.build_identity
            || description.restart_format != storage::recovery::restart::RESTART_FORMAT_VERSION
            || metadata.handoff_version != description.handoff_format
            || metadata.snapshot_version != description.snapshot_format
            || metadata.storage_version < description.schema.minimum
            || metadata.storage_version > description.schema.maximum
        {
            return Err("checked target differs from captured transaction".into());
        }
        Ok(())
    }
    fn observe(&self, stage: ExitStage) {
        #[cfg(test)]
        if let Some(observe) = &self.observe {
            observe(stage);
        }
        #[cfg(not(test))]
        let _ = stage;
    }
}
impl RestartCoordinator {
    pub(super) fn six_to_eight(
        &self,
        id: RestartId,
        target: Option<FinalizationTarget>,
        transaction: Arc<RestartTransactionGuard>,
        metadata: RestartMetadata,
    ) -> Result<ArmedFinalization, String> {
        let target = target.ok_or("capture-checked target is not owned; exec prohibited")?;
        target.observe(ExitStage::TargetChecked);
        self.finalization_checkpoint(id, Some(ExitStage::StorageDrained))?;
        target.check(&metadata)?;
        #[cfg(test)]
        if let Some(after) = &target.after {
            after(ExitStage::TargetChecked);
        }
        self.finalization_checkpoint(id, Some(ExitStage::TargetChecked))?;

        target.observe(ExitStage::TransactionChecked);
        self.finalization_checkpoint(id, Some(ExitStage::TargetChecked))?;
        let committed = transaction.read_transaction(&metadata)?;
        #[cfg(test)]
        if let Some(after) = &target.after {
            after(ExitStage::TransactionChecked);
        }
        self.finalization_checkpoint(id, Some(ExitStage::TransactionChecked))?;

        target.observe(ExitStage::Armed);
        self.finalization_checkpoint(id, Some(ExitStage::TransactionChecked))?;
        let nonce_hash = format!(
            "sha256:{:x}",
            Sha256::digest(uuid::Uuid::new_v4().as_bytes())
        );
        let armed = transaction.arm_and_read_back(&committed, nonce_hash)?;
        #[cfg(test)]
        if let Some(after) = &target.after {
            after(ExitStage::Armed);
        }
        self.finalization_checkpoint(id, Some(ExitStage::Armed))?;
        Ok(ArmedFinalization { target, armed })
    }
}

/// Wiring owned by the product entries: `admin_composition` registers the coordinator that uses it.
/// Instance, entry mask, sole signal reader and actual control-drain owner are
/// retained, never replaced by serializable booleans.
pub struct FinalizationEnvironment {
    instance: Arc<core_instance::Instance>,
    mask: Arc<core_instance::handoff::BlockedShutdownSignals>,
    signals: crate::lifecycle::OperatorSignals,
    control: crate::lifecycle::control::ControlDrainHandle,
    args: Vec<std::ffi::OsString>,
}
impl FinalizationEnvironment {
    pub fn new(
        instance: Arc<core_instance::Instance>,
        mask: Arc<core_instance::handoff::BlockedShutdownSignals>,
        signals: crate::lifecycle::OperatorSignals,
        control: crate::lifecycle::control::ControlDrainHandle,
        args: Vec<std::ffi::OsString>,
    ) -> Self {
        Self {
            instance,
            mask,
            signals,
            control,
            args,
        }
    }
}
pub(super) struct ArmedFinalization {
    target: FinalizationTarget,
    armed: RestartTransaction,
}

struct ExecWorkers {
    archive: Arc<runtime::scratch::archive::ArchiveService>,
}

impl RestartCoordinator {
    pub(super) async fn nine_to_eleven(
        &self,
        id: RestartId,
        armed: ArmedFinalization,
        archive: Arc<runtime::scratch::archive::ArchiveService>,
        writer: storage::StorageHandle,
    ) -> Result<(), String> {
        use core_instance::handoff::boot::{BOOT_TIMEOUT_SECS, BootDeadline};
        self.finalization_checkpoint(id, Some(ExitStage::Armed))?;
        // Restarting starts exactly once. Neither control waits nor heavy
        // preparation can mint a second deadline.
        let origin = tokio::time::Instant::now();
        let deadline = BootDeadline::start().map_err(text)?;
        let core = self.clone();
        let armed = tokio::task::spawn_blocking(move || {
            use core_instance::handoff::receipt::RestartBootReceipt;
            let environment = armed
                .target
                .environment
                .as_ref()
                .ok_or("exec environment not owned")?;
            armed.target.observe(ExitStage::ExecPrepared);
            core.finalization_checkpoint(id, Some(ExitStage::Armed))?;
            let tx = &armed.armed;
            if environment.instance.identity != tx.metadata.config_identity {
                return Err("instance differs from armed transaction".into());
            }
            let receipt = RestartBootReceipt::restarting(
                environment.instance.config_identity(),
                tx.metadata.restart_id.clone(),
                tx.metadata.old_epoch,
                tx.metadata
                    .planned_target()
                    .ok_or("not a planned exec")?
                    .successor_epoch,
            )
            .map_err(text)?;
            environment
                .instance
                .config_identity()
                .write_restart_receipt(&receipt)
                .map_err(text)?;

            check_deadline(deadline)?;
            Ok::<_, String>(armed)
        })
        .await
        .map_err(|_| "Restarting receipt worker panicked")??;
        let environment = armed
            .target
            .environment
            .as_ref()
            .ok_or("exec environment missing")?;
        let control_deadline = origin + std::time::Duration::from_secs(BOOT_TIMEOUT_SECS);
        let control = tokio::time::timeout_at(
            control_deadline,
            environment.control.drain_for_restart(
                control_deadline,
                &armed.armed.metadata.config_identity,
                armed.armed.metadata.old_epoch,
            ),
        )
        .await
        .map_err(|_| "control drain exceeded fixed boot deadline")?
        .map_err(text)?;
        control
            .validate(
                &armed.armed.metadata.config_identity,
                armed.armed.metadata.old_epoch,
            )
            .map_err(text)?;
        let core = self.clone();
        tokio::task::spawn_blocking(move || {
            core.prepare_and_stop_workers(
                id,
                armed,
                ExecWorkers { archive },
                control,
                deadline,
                writer,
            )
        })
        .await
        .map_err(|_| "exec preparation worker panicked".to_owned())?
    }
    fn prepare_and_stop_workers(
        &self,
        id: RestartId,
        armed: ArmedFinalization,
        workers: ExecWorkers,
        _control: crate::lifecycle::control::ControlDrained,
        deadline: core_instance::handoff::boot::BootDeadline,
        writer: storage::StorageHandle,
    ) -> Result<(), String> {
        use core_instance::handoff::HandoffRecord;
        let ExecWorkers { archive } = workers;
        let target = &armed.target;
        let environment = target
            .environment
            .as_ref()
            .ok_or("exec environment missing")?;
        let tx = &armed.armed;
        let planned = tx.metadata.planned_target().ok_or("not a planned exec")?;
        self.finalization_checkpoint(id, Some(ExitStage::Armed))?;
        let checked = target.checked.before_exec(&target.current).map_err(text)?;
        // This object borrows Instance (the lifetime lock), while ArmedFinalization
        // owns the checked target and the exact read-back tx/revision/nonce.
        // CString backing, pointer arrays, ticket and FD rollback data are owned
        // by PreparedExec. No preparation is repeated after worker stop.
        tracing::debug!(target: "restart_drain", phase = "fd_prepare_begin");
        let mut prepared = environment
            .instance
            .prepare_exec_handoff(
                &environment.mask,
                checked.canonical_entrypoint(),
                &environment.args,
                HandoffRecord {
                    restart_id: tx.metadata.restart_id.clone(),
                    config_identity: tx.metadata.config_identity.clone(),
                    predecessor_epoch: tx.metadata.old_epoch,
                    successor_epoch: planned.successor_epoch,
                    nonce_hash: tx.ticket_nonce_hash.clone().ok_or("armed nonce missing")?,
                    successor_build: planned.successor_build.clone(),
                    boot_deadline: deadline,
                },
            )
            .map_err(text)?;
        tracing::debug!(target: "restart_drain", phase = "fd_prepare_end");
        writer.barrier().map_err(text)?;
        check_deadline(deadline)?;
        #[cfg(test)]
        if let Some(after) = &target.after {
            after(ExitStage::ExecPrepared);
        }
        self.finalization_checkpoint(id, Some(ExitStage::ExecPrepared))?;

        target.observe(ExitStage::SignalsStopped);
        tracing::debug!(target: "restart_drain", phase = "signal_transfer_begin");
        let stopped = environment.signals.stop().map_err(text)?;
        tracing::debug!(target: "restart_drain", phase = "signal_transfer_end");
        stopped.check_pending().map_err(text)?;
        #[cfg(test)]
        if let Some(after) = &target.after {
            after(ExitStage::SignalsStopped);
        }
        self.finalization_checkpoint(id, Some(ExitStage::SignalsStopped))?;
        check_deadline(deadline)?;
        stopped.check_pending().map_err(text)?;
        target.observe(ExitStage::WorkersStopped);
        self.finalization_checkpoint(id, Some(ExitStage::SignalsStopped))?;
        stopped.check_pending().map_err(text)?;
        // Even a partial cleanup stop or unwind must restore the collector;
        // business admission remains failed closed on every returning path.
        let recovery = FailedClosedCleanup { core: self };
        tracing::debug!(target: "restart_drain", phase = "worker_stop_begin");
        crate::logging::flush();
        let stopped_archive = archive.stop().map_err(text);
        let stopped_cleanup = sandbox::scratch::stop_scratch_cleanup().map_err(text);
        let stopped_workers = stopped_archive.and(stopped_cleanup);
        #[cfg(test)]
        if stopped_workers.is_ok()
            && let Some(after) = &target.after
        {
            after(ExitStage::WorkersStopped);
        }
        // The successful stage-11 tail is only latch/pending checks plus the
        // prebuilt raw boundary. No notifications, allocation, logging or DB.
        let completed = stopped_workers.is_ok().then_some(ExitStage::WorkersStopped);
        let raw = if stopped_workers.is_ok() {
            self.with_exec_latches(id, || {
                match stopped.exec_pending() {
                    Ok(false) => {
                        // SAFETY: first_five closed/reaped the spawn ledger;
                        // control and signal readers stopped, workers joined;
                        // Instance, target, ticket and inventoried FDs stay owned.
                        Ok(unsafe { prepared.raw_exec_under_latch() })
                    }
                    _ => Err("pending shutdown signal or unreadable inbox"),
                }
            })
        } else {
            None
        };
        // Only failures return. Release both latches BEFORE rollback, diagnostic
        // cleanup recovery, logging and the same-TX invalidation in the driver.
        let result = match (stopped_workers, raw) {
            (Err(error), _) => Err(error),
            (Ok(()), None) => Err("raw exec prohibited by lifecycle/runtime latch".into()),
            (Ok(()), Some(Err(reason))) => Err(reason.into()),
            (Ok(()), Some(Ok(error))) => match prepared.restore_failed_exec() {
                Ok(()) => Err(format!("raw exec failed: {error}")),
                Err(restore) => Err(format!(
                    "raw exec failed: {error}; FD restore failed: {restore}"
                )),
            },
        };
        tracing::debug!(target: "restart_drain", phase = "worker_stop_end", ok = completed.is_some());
        self.fail_finalization_closed(completed);
        drop(recovery); // scratch cleanup restoration, never business
        drop(stopped); // same AsyncFd restored; pending signals were not consumed
        result
    }
    /// One synchronous linearization window against lifecycle and runtime Stop.
    /// The callback may only check pending signals and enter the raw syscall.
    pub(in crate::restart) fn with_exec_latches<T>(
        &self,
        id: RestartId,
        raw: impl FnOnce() -> T,
    ) -> Option<T> {
        let state = self.0.state.lock().unwrap();
        if state.id != Some(id) || state.phase != RestartPhase::Finalizing || state.force.expired()
        {
            return None;
        }
        let attempt = state.attempt.as_ref()?;
        let result = self.0.runtime.with_active_restart_attempt(attempt, raw);
        drop(state);
        result
    }

    fn fail_finalization_closed(&self, completed: Option<ExitStage>) {
        let mut state = self.0.state.lock().unwrap();
        if let Some(completed) = completed {
            state.completed_stage = Some(completed);
        }
        if let Some(attempt) = &state.attempt {
            let _ = self
                .0
                .runtime
                .fail_restart_attempt(attempt, "raw exec failed or prohibited");
        }
        if state.phase != RestartPhase::ShuttingDown {
            self.0
                .gate
                .transition(state.generation, HostRestartPhase::FailedClosed);
            self.publish(&mut state, RestartPhase::FailedClosed);
        }
    }
}
struct FailedClosedCleanup<'a> {
    core: &'a RestartCoordinator,
}
impl Drop for FailedClosedCleanup<'_> {
    fn drop(&mut self) {
        self.core.fail_finalization_closed(None);
        if let Err(error) = sandbox::scratch::resume_scratch_cleanup() {
            tracing::error!(%error, "scratch cleanup recovery unconfirmed; business remains closed");
        }
    }
}
fn check_deadline(deadline: core_instance::handoff::boot::BootDeadline) -> Result<(), String> {
    if deadline.elapsed().map_err(text)?
        >= std::time::Duration::from_secs(core_instance::handoff::boot::BOOT_TIMEOUT_SECS)
    {
        Err("fixed boot deadline expired".into())
    } else {
        Ok(())
    }
}
fn text(e: impl ToString) -> String {
    e.to_string()
}
