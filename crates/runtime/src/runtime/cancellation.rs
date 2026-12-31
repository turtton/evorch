use super::*;

pub(super) struct PendingChatResume {
    pub authority: Option<RunConfig>,
    pub observation: super::ChatResumeObservation,
    pub valid: Arc<AtomicBool>,
}

/// One execution's immutable cancellation channel and monotonic publication fence.
pub(crate) struct ExecutionControl {
    pub(super) pending_resume: Mutex<Option<PendingChatResume>>,
    pub(crate) startup_failure: Mutex<Option<String>>,
    /// Memory-only: this execution was started by an automatic wake (lane delivery, agent
    /// message or reminder), not by the user. Cleared when a Stop completes (#1863).
    automatic_wake: AtomicBool,
    terminal_dispatch: Mutex<TerminalDispatch>,
    publication: PublicationToken,
    pub(super) cancel_tx: watch::Sender<RunInterrupt>,
    pub(crate) approvals: Arc<sandbox::approval::ApprovalOwner>,
    /// The model of the run's project, read once when the run is started: admission, the run's
    /// registration and its loop all use this reference, so a project that selects another
    /// role configuration in between cannot give them different models.
    model: std::sync::OnceLock<Arc<dyn AgentModel>>,
}

#[derive(Default)]
struct TerminalDispatch {
    guard: Option<crate::quiesce::dispatch::DispatchGuard>,
    relayed: bool,
}

#[derive(Clone)]
pub(crate) struct PublicationToken(Arc<PublicationFence>);

struct PublicationFence {
    gate: Mutex<()>,
    incarnation: RunId,
    cancelled: AtomicBool,
    // Each task writes only to its own token. Restoring/replacing an execution
    // installs a fresh token, so a late completion cannot update the new one.
    context_usage: Mutex<Option<crate::RunContextUsage>>,
    // The wall-clock time (Unix milliseconds) at which this execution's idle compaction is
    // reserved to start, for display only. It follows the same rule: a late disarm of an
    // older execution cannot clear what the new one reserved.
    idle_compact_due_ms: Mutex<Option<u64>>,
}

impl ExecutionControl {
    pub(crate) fn new(cancelled: bool) -> Arc<Self> {
        Self::with_incarnation(cancelled, crate::run_ids::RunIds::default().next())
    }

    // Only storage-validated Prepared evidence may select a saved incarnation.
    pub(super) fn for_prepared(
        proof: &storage::recovery::ValidatedPreparedClaim,
        run: RunId,
    ) -> Result<Arc<Self>, RuntimeError> {
        let member = proof
            .claim()
            .members
            .iter()
            .find(|m| m.run_id == run.to_string())
            .ok_or_else(|| RuntimeError::Model {
                reason: "run missing from prepared proof".into(),
            })?;
        let incarnation = member
            .new_incarnation
            .parse()
            .map_err(|_| RuntimeError::Model {
                reason: "invalid prepared incarnation".into(),
            })?;
        Ok(Self::with_incarnation(false, incarnation))
    }

    pub(super) fn with_incarnation(cancelled: bool, incarnation: RunId) -> Arc<Self> {
        let approvals = Arc::new(sandbox::approval::ApprovalOwner::default());
        if cancelled {
            approvals.close();
        }
        Arc::new(Self {
            startup_failure: Mutex::new(None),
            automatic_wake: AtomicBool::new(false),
            terminal_dispatch: Mutex::default(),
            pending_resume: Mutex::new(None),
            approvals,
            model: std::sync::OnceLock::new(),
            publication: PublicationToken(Arc::new(PublicationFence {
                gate: Mutex::new(()),
                incarnation,
                cancelled: AtomicBool::new(cancelled),
                context_usage: Mutex::default(),
                idle_compact_due_ms: Mutex::default(),
            })),
            cancel_tx: watch::channel(if cancelled {
                RunInterrupt::Cancel
            } else {
                RunInterrupt::None
            })
            .0,
        })
    }

    pub(super) fn mark_automatic_wake(&self) {
        self.automatic_wake.store(true, Ordering::SeqCst);
    }

    pub(super) fn clear_automatic_wake(&self) {
        self.automatic_wake.store(false, Ordering::SeqCst);
    }

    pub(crate) fn is_automatic_wake(&self) -> bool {
        self.automatic_wake.load(Ordering::SeqCst)
    }

    /// The model that serves this run's project, fixed by the first read.
    pub(super) fn model_for(&self, shared: &Shared, config: &RunConfig) -> Arc<dyn AgentModel> {
        Arc::clone(self.model.get_or_init(|| shared.model_for(config)))
    }

    pub(crate) fn track_terminal_dispatch(&self, guard: crate::quiesce::dispatch::DispatchGuard) {
        let mut terminal = self
            .terminal_dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Once transferred to the relay, a duplicate Stop must not leave a new
        // lease in ExecutionControl after the run task has already consumed it.
        if !terminal.relayed {
            terminal.guard.get_or_insert(guard);
        }
    }
    pub(crate) fn prepare_terminal_dispatch(
        &self,
        tails: &Arc<crate::quiesce::dispatch::DispatchTails>,
    ) {
        let mut terminal = self
            .terminal_dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !terminal.relayed && terminal.guard.is_none() {
            terminal.guard = tails.register_required_terminal().ok();
        }
    }
    pub(crate) fn take_terminal_dispatch(
        &self,
        tails: &Arc<crate::quiesce::dispatch::DispatchTails>,
    ) -> Option<crate::quiesce::dispatch::DispatchGuard> {
        let mut terminal = self
            .terminal_dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if terminal.relayed {
            return None;
        }
        terminal.relayed = true;
        terminal
            .guard
            .take()
            .or_else(|| tails.register_required_terminal().ok())
    }
    pub(crate) fn publication(&self) -> PublicationToken {
        self.publication.clone()
    }
    pub(super) fn publication_gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publication
            .0
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    #[cfg(test)]
    pub(crate) fn cancelled_for_test(&self) -> bool {
        self.cancelled()
    }

    pub(super) fn cancelled(&self) -> bool {
        self.publication.0.cancelled.load(Ordering::Acquire)
    }

    pub(super) fn has_accepted_resume(&self) -> bool {
        self.pending_resume
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|pending| {
                pending.authority.is_some() && pending.valid.load(Ordering::Acquire)
            })
    }

    pub(super) fn clear_deferred_resume(&self) {
        if let Some(pending) = self
            .pending_resume
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            pending.valid.store(false, Ordering::Release);
        }
    }

    pub(super) fn commit_resume<T>(
        &self,
        run: RunId,
        commit: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let _gate = self
            .publication
            .0
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.cancelled() {
            return Err(RuntimeError::RunTerminated {
                run_id: run.to_string(),
            });
        }
        commit()
    }

    fn forbid_publication(&self, preserve_stop: bool) {
        self.clear_deferred_resume();
        self.publication.0.cancelled.store(true, Ordering::Release);
        if preserve_stop {
            self.signal_lane_drain_cancel();
        } else {
            self.cancel_tx.send_replace(RunInterrupt::Cancel);
        }
        self.approvals.close();
    }

    pub(super) fn signal_lane_drain_cancel(&self) {
        self.cancel_tx.send_if_modified(|signal| {
            if signal.is_interrupted() {
                return false;
            }
            *signal = RunInterrupt::Cancel;
            true
        });
    }

    pub(super) fn cancel_on_lane_drain(&self) {
        // Stop can arrive after drain releases A/R and before it takes the
        // publication gate, so the final signal update must preserve it too.
        self.cancel_with_publication_gate(true);
    }

    fn cancel_with_publication_gate(&self, preserve_stop: bool) {
        let _gate = self
            .publication
            .0
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.forbid_publication(preserve_stop);
    }

    // Only for an unregistered admission, while A prevents registration. No
    // publication can be in flight, so this must not wait for a publication gate.
    pub(super) fn stop_admission(&self) {
        self.publication.0.cancelled.store(true, Ordering::Release);
        self.cancel_tx.send_replace(RunInterrupt::Stop);
        self.approvals.close();
    }
}

impl PublicationToken {
    pub(crate) fn set_context_usage(&self, usage: crate::RunContextUsage) {
        *self.0.context_usage.lock().unwrap() = Some(usage);
    }

    pub(super) fn context_usage(&self) -> Option<crate::RunContextUsage> {
        *self.0.context_usage.lock().unwrap()
    }

    /// Records (or with `None` withdraws) when this execution's idle compaction is
    /// reserved to start, as Unix milliseconds. Display only: the reservation itself lives
    /// in the loop's wait.
    pub(crate) fn set_idle_compact_due(&self, due_unix_ms: Option<u64>) {
        *self
            .0
            .idle_compact_due_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = due_unix_ms;
    }

    pub(super) fn idle_compact_due(&self) -> Option<u64> {
        *self
            .0
            .idle_compact_due_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn incarnation(&self) -> String {
        self.0.incarnation.to_string()
    }

    /// Whether both are the fence of one execution: a replaced execution gets a new one.
    pub(crate) fn same_execution(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn commit<T>(
        &self,
        publish: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let _gate = self
            .0
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.0.cancelled.load(Ordering::Acquire) {
            return Err("image generation interrupted; no files saved".into());
        }
        publish()
    }
}

#[derive(Default)]
pub(super) struct SpawnIntent {
    pub(super) parent: Option<RunId>,
    // A subtree tombstone outlives the execution it cancelled.
    pub(super) cancelled: bool,
    // Rotated under I before subtree notification, including repeated Cancel.
    // An opaque allocation avoids generation wraparound/ABA while tokens exist.
    pub(super) cancellation_generation: Arc<()>,
    pub(super) execution: Option<Arc<ExecutionControl>>,
    pub(super) paused_recovery: Option<super::recovery_activation::PausedRecoveryIndex>,
}

pub(super) fn current_execution(
    run: RunId,
    intents: &HashMap<RunId, SpawnIntent>,
    admissions: &HashMap<RunId, admission::Admission>,
    runs: &HashMap<RunId, RunEntry>,
) -> Option<Arc<ExecutionControl>> {
    intents
        .get(&run)
        .and_then(|i| i.execution.clone())
        .or_else(|| admissions.get(&run).map(|a| Arc::clone(&a.execution)))
        .or_else(|| runs.get(&run).map(|r| Arc::clone(&r.execution)))
}

/// The targets whose `Done` kept an SDK session's copy for a follow-up and whose execution was
/// just cancelled (so the follow-up is refused for good): to be released. Called with the runs
/// lock held after the cancellation, as a publication that took the lock earlier is then
/// already published and one that comes later sees the cancellation (see
/// `publish_terminal_relay`). A run that is still live is not included: its own terminal
/// publication ends its session, and a run of another incarnation is not touched.
pub(super) fn cancelled_done_targets(
    targets: impl IntoIterator<Item = RunId>,
    runs: &HashMap<RunId, RunEntry>,
    executions: &[Arc<ExecutionControl>],
) -> Vec<RunId> {
    targets
        .into_iter()
        .filter(|target| {
            runs.get(target).is_some_and(|entry| {
                *entry.phase_rx.borrow() == AgentRunPhase::Done
                    && executions
                        .iter()
                        .any(|execution| Arc::ptr_eq(execution, &entry.execution))
                    && super::child_renewal::followup_cancelled(entry)
            })
        })
        .collect()
}

impl AgentRuntime {
    pub(crate) fn execution_snapshot(
        &self,
        run: RunId,
    ) -> Result<Arc<ExecutionControl>, RuntimeError> {
        let intents = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let admissions = self
            .shared
            .admissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runs = lock_runs(&self.shared.runs);
        current_execution(run, &intents, &admissions, &runs).ok_or_else(|| unknown_run(run))
    }

    /// Global locks never wait for a gate. Retry drops the old gate before
    /// selecting a new generation; the notification uses only that generation.
    pub fn cancel(&self, run: RunId) -> Result<(), RuntimeError> {
        self.with_terminal_dispatch(|| self.cancel_with_dispatch(run))
    }
    fn cancel_with_dispatch(&self, run: RunId) -> Result<(), RuntimeError> {
        let retained = {
            let runs = lock_runs(&self.shared.runs);
            runs.get(&run)
                .filter(|entry| entry.archived_waiting.is_some())
                .map(|entry| Arc::clone(&entry.execution))
        };
        if let Some(expected) = retained {
            let restore = self.stop_restore_gate(run);
            let _guard = restore
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let phase = lock_runs(&self.shared.runs)
                .get(&run)
                .filter(|entry| Arc::ptr_eq(&entry.execution, &expected))
                .map(|entry| *entry.phase_rx.borrow())
                .ok_or_else(|| RuntimeError::RunTerminated {
                    run_id: run.to_string(),
                })?;
            if phase == AgentRunPhase::Waiting {
                self.retire_archived_waiting(
                    run,
                    &expected,
                    crate::quiesce::StopReason::Cancelled,
                )?;
            }
            return Ok(());
        }
        loop {
            let execution = self.execution_snapshot(run)?;
            #[cfg(test)]
            self.execution_hook(HookPoint::CancelSnapshot, &execution);
            let gate = execution
                .publication
                .0
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            #[cfg(test)]
            self.execution_hook(HookPoint::CancelGate, &execution);
            let intents = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut admissions = self
                .shared
                .admissions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let runs = lock_runs(&self.shared.runs);
            let current = current_execution(run, &intents, &admissions, &runs)
                .ok_or_else(|| unknown_run(run))?;
            if !Arc::ptr_eq(&execution, &current) {
                drop(runs);
                drop(admissions);
                drop(intents);
                drop(gate);
                continue;
            }
            if let Some(paused) = intents.get(&run).and_then(|i| i.paused_recovery.as_ref()) {
                let old = paused.old_incarnation.clone();
                drop(runs);
                drop(admissions);
                drop(intents);
                execution.forbid_publication(false);
                self.fence_paused_stop(run, &old, crate::quiesce::StopReason::Cancelled)?;
                return Ok(());
            }
            if runs
                .get(&run)
                .is_some_and(|entry| entry.completion_relay.may_relay())
            {
                execution.track_terminal_dispatch(self.shared.dispatch_tails.register(true)?);
            }
            if let Some(admission) = admissions.get_mut(&run)
                && Arc::ptr_eq(&admission.execution, &execution)
            {
                admission.cancelled = true;
                let queued = self.note_fenced_intent_stop(
                    run,
                    &execution.publication().incarnation(),
                    crate::quiesce::StopReason::Cancelled,
                    runs.get(&run)
                        .is_some_and(|entry| Arc::ptr_eq(&entry.execution, &execution)),
                );
                if queued {
                    admission.finish_queued(run);
                }
            } else {
                self.note_intent_stop(
                    run,
                    &execution.publication().incarnation(),
                    crate::quiesce::StopReason::Cancelled,
                );
            }
            execution.forbid_publication(false);
            for done in cancelled_done_targets([run], &runs, std::slice::from_ref(&execution)) {
                providers::provider::release_agent_sdk_run(&done.to_string());
            }
            drop(runs);
            drop(admissions);
            drop(intents);
            drop(gate);
            return self
                .persist_lane_start_cancellation(run, "cancelled before root start")
                .map_err(|error| lane_cancellation_error(run, error));
        }
    }

    pub(super) fn cancel_execution(&self, execution: &Arc<ExecutionControl>) {
        execution.cancel_with_publication_gate(false);
    }

    /// Validate before durable snapshot consumption; install only once it
    /// succeeds, while the caller still holds I -> A -> R.
    pub(super) fn prepare_restored_execution(
        run: RunId,
        parent: Option<RunId>,
        intents: &HashMap<RunId, SpawnIntent>,
    ) -> Result<Arc<ExecutionControl>, RuntimeError> {
        if intents
            .get(&run)
            .is_some_and(|i| i.paused_recovery.is_some())
        {
            return Err(RuntimeError::Model {
                reason: "run belongs to a paused recovery component".into(),
            });
        }
        if intents.get(&run).is_some_and(|i| i.cancelled)
            || parent
                .and_then(|p| intents.get(&p))
                .is_some_and(|i| i.cancelled)
        {
            return Err(RuntimeError::RunTerminated {
                run_id: run.to_string(),
            });
        }
        Ok(ExecutionControl::new(false))
    }

    pub(super) fn install_restored_execution(
        run: RunId,
        parent: Option<RunId>,
        intents: &mut HashMap<RunId, SpawnIntent>,
        admissions: &mut HashMap<RunId, admission::Admission>,
        execution: &Arc<ExecutionControl>,
    ) {
        admissions.remove(&run);
        let intent = intents.entry(run).or_default();
        intent.parent = intent.parent.or(parent);
        intent.execution = Some(Arc::clone(execution));
    }

    #[cfg(test)]
    pub(crate) fn seed_spawn_intent(&self, run: RunId, owner: &str) {
        let Ok(parent) = owner.parse::<RunId>() else {
            return;
        };
        let mut intents = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cancelled = intents.get(&parent).is_some_and(|i| i.cancelled);
        intents.insert(
            run,
            SpawnIntent {
                parent: Some(parent),
                cancelled,
                execution: None,
                ..Default::default()
            },
        );
    }

    pub(crate) fn spawn_cancelled(&self, run: RunId) -> bool {
        self.shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run)
            .is_some_and(|i| i.cancelled)
    }
}

pub(super) fn lane_cancellation_error(run: RunId, error: crate::lanes::LaneError) -> RuntimeError {
    RuntimeError::LaneCancellation {
        run_id: run.to_string(),
        reason: format!(
            "live execution is stopped; durable cancellation was not recorded: {error}"
        ),
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookPoint {
    CompletedTurnBeforePublish,
    CompletedTurnPublished,
    CancelSnapshot,
    TerminalRegistered,
    ForegroundCompletionDispatch,
    TerminalRetiring,
    TerminalIntentRetired,
    RunReturning,
    CancelGate,
    SubtreeCollected,
    AdmissionReady,
    AdmissionRegistered,
    LaneAdmissionValidated,
    BeforeLaneActivity,
    LaneActivityFailed,
    AdmissionFailed,
    RootGoalUpdated,
    RootRestoreValidated,
    ResumeRegistered,
    StopGateAcquired,
    StopGateBlocked,
    HandoffBeforeReserve,
    AdmissionCompleted,
    AdmissionGoalCheckpoint,
    HeldMessageTaken,
    RestoreMessagePrepared,
    LiveMessagePrepared,
    ContinuationSnapshotPrepared,
    QuestionMailboxClosing,
    AskBeforeCommit,
    AskAfterCommit,
    QuestionChildPrepared,
    RecoveryBeforeActivation,
    RecoveryActivated,
    RecoveryPublished,
    RecoveryGateOpened,
    SnapshotCommitted,
    UnsavedHostInputsSettled,
    BeforeToolBatchValidation,
    BeforeNextDelegateValidation,
    BeforeLocalToolValidation,
    BeforeDelegateWaveExitValidation,
    BeforeToolWaveExitValidation,
}
#[cfg(test)]
type ExecutionHook = (HookPoint, Weak<ExecutionControl>, Box<dyn FnOnce() + Send>);
#[cfg(test)]
#[derive(Default)]
pub(super) struct TestHooks(Mutex<Vec<ExecutionHook>>);
#[cfg(test)]
impl AgentRuntime {
    pub(super) fn lock_stop_test_gate<'a>(
        &self,
        run: RunId,
        gate: &'a Mutex<()>,
    ) -> std::sync::MutexGuard<'a, ()> {
        let execution = self.execution_snapshot(run).ok();
        match gate.try_lock() {
            Ok(guard) => {
                if let Some(execution) = execution {
                    self.execution_hook(HookPoint::StopGateAcquired, &execution);
                }
                guard
            }
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Some(execution) = execution {
                    self.execution_hook(HookPoint::StopGateBlocked, &execution);
                }
                gate.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }
        }
    }

    pub(crate) fn on_execution(
        &self,
        point: HookPoint,
        execution: &Arc<ExecutionControl>,
        hook: impl FnOnce() + Send + 'static,
    ) {
        self.shared.execution_hooks.0.lock().unwrap().push((
            point,
            Arc::downgrade(execution),
            Box::new(hook),
        ));
    }
    pub(crate) fn execution_hook(&self, point: HookPoint, execution: &Arc<ExecutionControl>) {
        let hook = {
            let mut hooks = self.shared.execution_hooks.0.lock().unwrap();
            hooks
                .iter()
                .position(|(p, e, _)| {
                    *p == point && e.upgrade().is_some_and(|e| Arc::ptr_eq(&e, execution))
                })
                .map(|index| hooks.remove(index).2)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
mod goal_tests;
#[cfg(test)]
mod lane_tests;
#[cfg(test)]
mod tests;
