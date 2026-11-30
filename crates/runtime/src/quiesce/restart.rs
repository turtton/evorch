//! In-process restart preparation. No restore, provider replay or wire entry point.
use super::*;
use crate::{AgentRuntime, RuntimeError};
use std::sync::Arc;

/// Process-local authority. Dropping a waiter or this token is not cancellation.
#[derive(Clone)]
pub struct RestartAttempt {
    pub(super) owner: Arc<dispatch::DispatchTails>,
    generation: u64,
}

impl RestartAttempt {
    pub(super) fn for_clean_stop(owner: Arc<dispatch::DispatchTails>, generation: u64) -> Self {
        Self { owner, generation }
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Read-only, attempt-bound lifecycle observation. No callback or authority is issued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartAttemptState {
    Active,
    Cancelling,
    Cancelled,
    Failed,
    Superseded,
    ShuttingDown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeReceipt {
    generation: u64,
}

impl Coordinator {
    pub(crate) fn planned_admission_closed(&self) -> bool {
        let i = self.lock();
        i.planned && i.requested && !i.cancelling
    }
    pub(crate) fn live_capture_intents(&self) -> std::collections::BTreeMap<RunId, ResumeIntent> {
        let i = self.lock();
        let mut wanted: std::collections::BTreeSet<_> = i
            .intents
            .values()
            .filter(|i| i.active)
            .map(|i| i.run_id)
            .collect();
        wanted.extend(i.clean_initial_active.iter().copied());
        loop {
            let before = wanted.len();
            for intent in i.intents.values() {
                if wanted.contains(&intent.run_id)
                    && let Some(p) = intent.parent_run_id
                {
                    wanted.insert(p);
                }
                if intent.parent_run_id.is_some_and(|p| wanted.contains(&p)) {
                    wanted.insert(intent.run_id);
                }
            }
            if before == wanted.len() {
                break;
            }
        }
        i.intents
            .iter()
            .filter(|(id, _)| wanted.contains(id))
            .map(|(id, intent)| (*id, intent.clone()))
            .collect()
    }
    pub(crate) fn strict_restart_accounting(&self) -> bool {
        let inner = self.lock();
        inner.requested
            && !inner.cancelling
            && !inner.shutting_down
            && !matches!(inner.phase, QuiesceState::Failed { .. })
    }

    pub(crate) fn acknowledge(&self, run: RunId, incarnation: &str, generation: u64) {
        let mut inner = self.lock();
        if !inner.requested || inner.generation != generation || inner.cancelling {
            return;
        }
        let revision = *inner.revisions.get(&run).unwrap_or(&0);
        inner
            .acks
            .insert(run, (generation, incarnation.into(), revision));
        self.changed();
    }

    pub(crate) fn acknowledged(&self, run: RunId, incarnation: &str) -> bool {
        let inner = self.lock();
        inner
            .acks
            .get(&run)
            .is_some_and(|(generation, identity, revision)| {
                *generation == inner.generation
                    && identity == incarnation
                    && *revision == *inner.revisions.get(&run).unwrap_or(&0)
            })
    }

    pub(crate) fn resume_permitted(&self, generation: u64) -> bool {
        let inner = self.lock();
        !self.clean_admission_closed()
            && !inner.requested
            && !inner.shutting_down
            && inner.resumed_through >= generation
    }
}

impl AgentRuntime {
    /// Read-only preflight before pausing learning/evaluation; begin repeats this
    /// check after their drain, without treating this reservation as a safe point.
    pub fn check_restart_preparation(&self) -> Result<(), RuntimeError> {
        self.shared.dispatch_tails.result()?;
        let inner = self.shared.quiesce.lock();
        if self.shared.quiesce.clean_admission_closed()
            || inner.requested
            || inner.cancelling
            || inner.shutting_down
        {
            return Err(RuntimeError::RestartBusy);
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        Ok(())
    }

    pub(crate) fn require_manual_resume_open(&self) -> Result<(), RuntimeError> {
        if self.shared.quiesce.clean_admission_closed() || !self.shared.quiesce.running() {
            return Err(RuntimeError::RestartBusy);
        }
        Ok(())
    }
    pub fn begin_restart_quiesce(&self) -> Result<RestartAttempt, RuntimeError> {
        self.begin_restart_quiesce_mode(false)
    }
    pub(crate) fn begin_restart_quiesce_mode(
        &self,
        planned: bool,
    ) -> Result<RestartAttempt, RuntimeError> {
        self.shared.dispatch_tails.result()?;
        let generation = self.shared.quiesce.begin_mode(planned)?;
        Ok(RestartAttempt {
            owner: self.shared.dispatch_tails.clone(),
            generation,
        })
    }

    /// Same close boundary, with the registration lock already retained by
    /// final preflight validation. The ordinary wrapper keeps its old ordering.
    pub(crate) fn begin_restart_quiesce_guarded(
        &self,
        planned: bool,
        manual: &std::sync::MutexGuard<'_, ()>,
        ledger: Option<&storage::ThreadLedgerObservation>,
    ) -> Result<RestartAttempt, RuntimeError> {
        self.shared.dispatch_tails.result()?;
        let generation = self
            .shared
            .quiesce
            .begin_mode_guarded(planned, manual, ledger)?;
        Ok(RestartAttempt {
            owner: self.shared.dispatch_tails.clone(),
            generation,
        })
    }

    pub(crate) fn validate_restart_attempt(
        &self,
        attempt: &RestartAttempt,
    ) -> Result<(), RuntimeError> {
        let inner = self.shared.quiesce.lock();
        if !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails)
            || attempt.generation != inner.generation
            || !inner.requested
            || inner.cancelling
            || inner.shutting_down
        {
            return Err(runtime::error("stale restart attempt"));
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        Ok(())
    }
    /// Close the host input boundary before waiting for accepted host permits.
    /// This is the same marker the first dispatch-drain poll sets, not a drain.
    pub fn begin_restart_sealing(&self, attempt: &RestartAttempt) -> Result<(), RuntimeError> {
        let mut inner = self.shared.quiesce.lock();
        if !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails)
            || attempt.generation != inner.generation
            || !inner.requested
            || inner.cancelling
            || inner.shutting_down
        {
            return Err(runtime::error("stale restart sealer"));
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        if !inner.sealing {
            inner.sealing = true;
            self.shared.quiesce.changed();
        }
        Ok(())
    }
    /// Fail this attempt closed after a host-side sealing/drain error. Stale callers
    /// cannot affect a replacement attempt; an existing failure is never overwritten.
    pub fn fail_restart_attempt(
        &self,
        attempt: &RestartAttempt,
        reason: impl ToString,
    ) -> Result<(), RuntimeError> {
        self.fail_restart_attempt_with(
            attempt,
            RuntimeError::Model {
                reason: reason.to_string(),
            },
        )
    }

    pub fn fail_restart_attempt_with(
        &self,
        attempt: &RestartAttempt,
        reason: RuntimeError,
    ) -> Result<(), RuntimeError> {
        let mut inner = self.shared.quiesce.lock();
        if !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails)
            || attempt.generation != inner.generation
            || !inner.requested
            || inner.cancelling
            || inner.shutting_down
        {
            return Err(runtime::error("stale restart failure"));
        }
        inner.set_failure(reason);
        drop(inner);
        self.shared.quiesce.changed();
        Ok(())
    }
    /// Combine with subscribe_restart_state; stale watch notifications cannot reopen a newer attempt.
    /// Cancelled is published only after durable invalidation and accepted resume/wake replay.
    pub fn restart_attempt_state(&self, attempt: &RestartAttempt) -> RestartAttemptState {
        let inner = self.shared.quiesce.lock();
        if !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails) {
            return RestartAttemptState::Superseded;
        }
        if inner.generation == attempt.generation {
            return if matches!(inner.phase, QuiesceState::Failed { .. }) {
                RestartAttemptState::Failed
            } else if inner.requested {
                RestartAttemptState::Active
            } else {
                RestartAttemptState::Superseded
            };
        }
        if attempt.generation.checked_add(1) != Some(inner.generation) {
            return RestartAttemptState::Superseded;
        }
        if inner.shutting_down {
            return RestartAttemptState::ShuttingDown;
        }
        if inner.cancellation_finished_through == attempt.generation
            && !inner.requested
            && !inner.cancelling
        {
            return RestartAttemptState::Cancelled;
        }
        if matches!(inner.phase, QuiesceState::Failed { .. }) {
            return RestartAttemptState::Failed;
        }
        if inner.cancelling || inner.resumed_through == attempt.generation {
            return RestartAttemptState::Cancelling;
        }
        RestartAttemptState::Superseded
    }

    /// Hold the read-only execution prohibition latch across a minimal synchronous
    /// raw boundary. Never await, allocate, log, perform DB I/O or re-enter this
    /// runtime from the callback. Returning (including a failed exec) releases it.
    pub fn with_active_restart_attempt<T>(
        &self,
        attempt: &RestartAttempt,
        raw: impl FnOnce() -> T,
    ) -> Option<T> {
        let inner = self.shared.quiesce.lock();
        if !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails)
            || attempt.generation != inner.generation
            || !inner.requested
            || inner.cancelling
            || inner.shutting_down
            || matches!(inner.phase, QuiesceState::Failed { .. })
        {
            return None;
        }
        let result = raw();
        drop(inner);
        Some(result)
    }

    pub fn restart_failure(&self) -> Option<RuntimeError> {
        self.shared.quiesce.lock().failure.clone()
    }

    pub fn subscribe_restart_state(&self) -> watch::Receiver<u64> {
        self.shared.quiesce.subscribe()
    }

    /// Invalidates park checkpoints durably before releasing any live future.
    /// Snapshot receipts, queued input and the existing completion channels stay intact.
    pub fn cancel_restart_quiesce(
        &self,
        attempt: &RestartAttempt,
    ) -> Result<ResumeReceipt, RuntimeError> {
        let _checkpoint = self
            .shared
            .quiesce
            .checkpoint_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut inner = self.shared.quiesce.lock();
        if !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails)
            || attempt.generation != inner.generation
            || !inner.requested
            || inner.shutting_down
            || self.shared.quiesce.clean_admission_closed()
        {
            return Err(runtime::error("stale restart attempt"));
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        self.shared.dispatch_tails.result()?;
        self.shared.dispatch_tails.reopen()?;
        inner.cancelling = true;
        inner.generation = inner
            .generation
            .checked_add(1)
            .ok_or_else(|| runtime::error("restart generation exhausted"))?;
        drop(inner);
        self.finish_restart_cancellation(attempt.generation)
    }

    fn finish_restart_cancellation(&self, generation: u64) -> Result<ResumeReceipt, RuntimeError> {
        // A new attempt must not close the gate between durable claim and
        // scheduling the claimed launch under I.
        let _manual = self
            .shared
            .quiesce
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let receipt =
            self.with_restart_launch_fence(|| self.invalidate_parked_intents(generation))?;
        self.replay_restart_wakes();
        self.replay_accepted_chat_resumes();
        let mut inner = self.shared.quiesce.lock();
        if inner.generation == generation.saturating_add(1)
            && !inner.requested
            && !inner.cancelling
            && inner.phase == QuiesceState::Running
        {
            inner.cancellation_finished_through = generation;
            self.shared.quiesce.changed();
        }
        Ok(receipt)
    }

    fn invalidate_parked_intents(&self, generation: u64) -> Result<ResumeReceipt, RuntimeError> {
        let coordinator = &self.shared.quiesce;
        // This operation is synchronous with checkpoint capture. No await may
        // occur while holding these locks.
        let mut inner = coordinator.lock();
        if !inner.cancelling
            || inner.shutting_down
            || coordinator.clean_admission_closed()
            || inner.generation != generation.saturating_add(1)
        {
            return Err(runtime::error("restart cancellation was superseded"));
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        for (run, old) in inner.intents.clone() {
            let queued = old.wait == ResumeWait::AdmissionQueued;
            if !old.active
                || (!queued && old.checkpoint.is_none())
                || inner.unstarted.contains(&run)
            {
                continue;
            }
            let mut intent = old.clone();
            if intent.snapshot.is_none() {
                intent.snapshot = old
                    .checkpoint
                    .as_ref()
                    .map(|checkpoint| checkpoint.snapshot.clone());
            }
            intent.checkpoint = None;
            if queued {
                intent.wait = ResumeWait::Admission;
            }
            let expected = inner
                .persisted
                .contains(&run)
                .then(|| intent.incarnation.clone());
            if let Err(error) =
                coordinator.save(self.shared.run_store.get(), &intent, expected, None)
            {
                inner.set_storage_failure(&error);
                coordinator.changed();
                return Err(runtime::error(error));
            }
            inner.intents.insert(run, intent);
        }
        inner.acks.clear();
        inner.blockers.clear();
        inner.resumed_through = generation;
        inner.cancelling = false;
        inner.sealing = false;
        inner.requested = false;
        inner.phase = QuiesceState::Running;
        coordinator.changed();
        Ok(ResumeReceipt { generation })
    }

    /// Runtime's delivery boundary, also used by direct Stop/Cancel callers.
    /// The guard prevents the next drain from passing before terminal registration.
    pub(crate) fn with_terminal_dispatch<T>(
        &self,
        call: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let mut call = Some(call);
        let _checkpoint = self
            .shared
            .quiesce
            .checkpoint_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut inner = self.shared.quiesce.lock();
        if inner.clean_stop {
            return self.with_clean_stop_delivery(inner, _checkpoint, || {
                let guard = self.shared.dispatch_tails.register_terminal()?;
                guard.enter(call.take().expect("single Stop delivery"))
            });
        }
        if self.shared.dispatch_tails.capture_started()
            && !inner.shutting_down
            && !matches!(inner.phase, QuiesceState::Failed { .. })
        {
            return Err(RuntimeError::RestartBusy);
        }
        let terminal_only = self.shared.dispatch_tails.capture_started()
            || self.shared.quiesce.clean_admission_closed()
            || (inner.requested
                && (inner.shutting_down || matches!(inner.phase, QuiesceState::Failed { .. })))
            || self.shared.dispatch_tails.result().is_err();
        let cancel_generation = if !terminal_only
            && inner.requested
            && inner.sealing
            && !inner.cancelling
            && !inner.shutting_down
            && !matches!(inner.phase, QuiesceState::Failed { .. })
        {
            let generation = inner.generation;
            self.shared.dispatch_tails.reopen()?;
            inner.generation = inner
                .generation
                .checked_add(1)
                .ok_or_else(|| runtime::error("restart generation exhausted"))?;
            inner.cancelling = true;
            self.shared.quiesce.changed();
            Some(generation)
        } else {
            if terminal_only {
                self.shared.dispatch_tails.terminal_handoff()?;
            } else {
                self.shared.dispatch_tails.reopen()?;
            }
            None
        };
        let guard = self.shared.dispatch_tails.register_terminal()?;
        drop(inner);
        // Do not hold the checkpoint gate under I/A/R: snapshots may need R.
        drop(_checkpoint);
        let result = guard.enter(call.take().expect("single Stop delivery"));
        self.discard_cancelled_restart_launches();
        if let Some(generation) = cancel_generation {
            let _checkpoint = self
                .shared
                .quiesce
                .checkpoint_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.finish_restart_cancellation(generation)?;
        }
        result
    }

    pub(crate) fn begin_dispatch_shutdown(&self) -> Result<(), RuntimeError> {
        let _checkpoint = self
            .shared
            .quiesce
            .checkpoint_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut inner = self.shared.quiesce.lock();
        if inner.clean_stop {
            return Err(RuntimeError::RestartBusy);
        }
        if inner.shutting_down {
            return Ok(());
        }
        self.shared.dispatch_tails.terminal_handoff()?;
        inner.generation = inner
            .generation
            .checked_add(1)
            .ok_or_else(|| runtime::error("restart generation exhausted"))?;
        inner.requested = true;
        inner.shutting_down = true;
        inner.cancelling = false;
        self.shared.quiesce.changed();
        Ok(())
    }
}
