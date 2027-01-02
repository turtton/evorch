//! Safe-point capture, not operator stop and not a restore authority (ADR 0045 §8).
//! Restarting/restoring are subsequent transactions owned by the core host.
use crate::{RunId, RunStore};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};
use storage::{StorageError, resume_intent::ResumeIntentWriteOutcome};
use tokio::sync::watch;

mod blockers;
pub use blockers::{RestartBlocker, RestartBlockerKind, UninterruptibleTool};
mod deferred;
mod force;
pub(crate) use force::ForceRequest;
pub use force::LifecycleInterrupt;
#[cfg(all(
    test,
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
mod cold_restart_tests;
#[cfg(test)]
mod fixture;
mod host_restart;
#[cfg(test)]
mod recovery_06a_tests;
#[cfg(test)]
mod recovery_06b_tests;
#[cfg(test)]
mod recovery_cache_tests;
#[cfg(test)]
mod recovery_startup_plan_tests;
#[cfg(test)]
mod refusal_tests;
mod restart;
mod stop_boundary;
pub use host_restart::{
    CommandAccess, HostCommandPermit, HostInvocationLease, HostRestartGate, HostRestartPhase,
    InvocationBlock, SealedRestart,
};
pub use stop_boundary::{StopBoundary, StopDelivery};
mod clean_stop;
pub(crate) mod runtime;
mod safe_point;
pub(crate) use safe_point::SafePointOutcome;
mod shell;
pub use clean_stop::{CleanStopAttempt, CleanStopCapture};
pub use restart::{RestartAttempt, RestartAttemptState, ResumeReceipt};
pub use shell::RestartShellJob;
#[cfg(test)]
mod accepted_resume_tests;
#[cfg(test)]
mod initial_quota_tests;
#[cfg(test)]
mod queued_tests;
#[cfg(test)]
mod resident_wait_tests;
#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod restart_transaction_tests;
#[cfg(test)]
mod stop_evidence_tests;
#[cfg(test)]
mod tests;

mod schema;
pub use schema::*;
pub(crate) mod dispatch;
pub use dispatch::DispatchDrainFence;
mod recovery;
pub use recovery::*;
mod continuity;
pub use continuity::*;

enum InactiveCompactions {
    Release,
    RetainForPreparedRecovery,
}

pub(crate) struct Coordinator {
    inner: Mutex<Inner>,
    version: watch::Sender<u64>,
    // Set at clean stop acceptance, before waiting for accepted manual writers.
    clean_admission_closed: std::sync::atomic::AtomicBool,
    // A Stop intent can be updated before its cancellation is delivered.
    // General quiesce updates must not wake unrelated stream/admission owners.
    clean_retirement: watch::Sender<bool>,
    pub(crate) checkpoint_gate: Mutex<()>,
    pub(crate) manual_launch_gate: Mutex<()>,
    #[cfg(any(test, feature = "recovery-test-support"))]
    fault: Mutex<Option<StorageStep>>,
    // A fault the snapshot commit of one run arms once its history holds this many checkpoints.
    #[cfg(any(test, feature = "recovery-test-support"))]
    fault_after_commit: Mutex<Option<(RunId, usize)>>,
}
#[derive(Default)]
struct Inner {
    phase: QuiesceState,
    failure: Option<crate::RuntimeError>,
    // Storage health is sticky, but only an explicit request gates normal turns.
    requested: bool,
    planned: bool,
    clean_stop: bool,
    clean_dispatch_closed: bool,
    clean_approvals_fenced: bool,
    clean_capture: bool,
    clean_retire: bool,
    clean_running_shells: BTreeSet<RunId>,
    clean_settle_approvals: BTreeSet<RunId>,
    clean_initial_active: BTreeSet<RunId>,
    clean_stops_in_flight: usize,
    shell_scope: Option<(u64, String, String)>,
    force: Option<ForceRequest>,
    generation: u64,
    resumed_through: u64,
    cancellation_finished_through: u64,
    cancelling: bool,
    shutting_down: bool,
    sealing: bool,
    revisions: BTreeMap<RunId, u64>,
    acks: BTreeMap<RunId, (u64, String, u64)>,
    // Prepared recovery has no running turn; its activation start gate is closed.
    unstarted: BTreeSet<RunId>,
    deferred_wakes: BTreeMap<RunId, String>,
    blockers: BTreeMap<RunId, RestartBlocker>,
    intents: BTreeMap<RunId, ResumeIntent>,
    persisted: BTreeSet<RunId>,
    pending_retirements: BTreeMap<RunId, PendingRetirement>,
    snapshot_commits: SnapshotCommits,
}
struct PendingRetirement {
    incarnation: String,
    reason: StopReason,
    last_error: String,
}

impl Inner {
    fn pending_active_retirement(
        &self,
        run: RunId,
        incarnation: &str,
    ) -> Option<&PendingRetirement> {
        self.pending_retirements.get(&run).filter(|pending| {
            pending.incarnation == incarnation
                && self
                    .intents
                    .get(&run)
                    .is_some_and(|intent| intent.incarnation == incarnation && intent.active)
        })
    }

    fn clear_pending_retirement(&mut self, run: RunId, incarnation: &str) {
        if self
            .pending_retirements
            .get(&run)
            .is_some_and(|pending| pending.incarnation == incarnation)
        {
            self.pending_retirements.remove(&run);
        }
    }

    fn clear_superseded_retirement(&mut self, intent: &ResumeIntent) {
        if self
            .pending_retirements
            .get(&intent.run_id)
            .is_some_and(|pending| pending.incarnation != intent.incarnation)
        {
            self.pending_retirements.remove(&intent.run_id);
        }
    }

    fn set_failure(&mut self, error: crate::RuntimeError) {
        if !matches!(self.phase, QuiesceState::Failed { .. }) {
            let reason = match &error {
                crate::RuntimeError::Model { reason }
                | crate::RuntimeError::RestartStorage { reason } => reason.clone(),
                other => other.to_string(),
            };
            self.phase = QuiesceState::Failed { reason };
            self.failure = Some(error);
        }
    }

    fn set_storage_failure(&mut self, reason: impl ToString) {
        self.set_failure(crate::RuntimeError::RestartStorage {
            reason: reason.to_string(),
        });
    }
}
/// A run commits a snapshot first and names it in its live intent after. In
/// between, the stored snapshot and the intent disagree. Restart observation
/// reads these counts to tell that passing state from a missing or replaced
/// snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SnapshotCommits {
    started: u64,
    finished: u64,
}
impl SnapshotCommits {
    /// No commit is between its write and its intent now, and none began after `earlier`.
    pub(crate) fn settled_since(self, earlier: Self) -> bool {
        self.started == earlier.started && self.finished == self.started
    }
}
/// Held from before a snapshot is committed until its intent names it.
pub(crate) struct SnapshotCommit<'a>(&'a Coordinator);
impl Drop for SnapshotCommit<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        inner.snapshot_commits.finished = inner.snapshot_commits.finished.wrapping_add(1);
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageStep {
    Snapshot,
    Save,
    Barrier,
}

/// Keep storage failure classes intact for recovery and admission callers.
#[derive(Debug)]
pub(crate) enum AdmissionError {
    Storage(storage::StorageError),
    Snapshot(storage::thread_index::SnapshotApiError),
    Invalid(String),
}

pub(crate) struct SnapshotAdmission<'a> {
    pub(crate) write: &'a storage::thread_index::SnapshotWrite,
    /// When a continuation is tied to a registered predecessor, do not adopt
    /// the incarnation found by the coordinator's fallback durable read.
    pub(crate) predecessor: Option<String>,
    /// #2358: what the durable intent this admission replaces proves for a restored record.
    pub(crate) stop_proof: Option<StopProof<'a>>,
}

#[derive(Clone, Copy)]
pub(crate) struct StopProof<'a> {
    /// The saved record as the restore read it, before its own edits; `write` pins its revision.
    pub(crate) record: &'a storage::RunContextRecord,
    /// Set once the admission committed: whether the replaced intent proved `ToolsApplied`.
    pub(crate) tools_applied: &'a std::cell::Cell<bool>,
}

impl<'a> From<&'a storage::thread_index::SnapshotWrite> for SnapshotAdmission<'a> {
    fn from(write: &'a storage::thread_index::SnapshotWrite) -> Self {
        Self {
            write,
            predecessor: None,
            stop_proof: None,
        }
    }
}

const STALE_INCARNATION: &str = "stale resume intent incarnation";

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(error) => write!(f, "{error}"),
            Self::Snapshot(error) => {
                f.write_str(&crate::restore::provenance::save_failure_reason(error))
            }
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}
impl From<&str> for AdmissionError {
    fn from(reason: &str) -> Self {
        Self::Invalid(reason.into())
    }
}
impl From<String> for AdmissionError {
    fn from(reason: String) -> Self {
        Self::Invalid(reason)
    }
}
impl From<storage::StorageError> for AdmissionError {
    fn from(error: storage::StorageError) -> Self {
        Self::Storage(error)
    }
}
impl Default for Coordinator {
    fn default() -> Self {
        Self {
            inner: Mutex::default(),
            version: watch::channel(0).0,
            clean_admission_closed: std::sync::atomic::AtomicBool::new(false),
            clean_retirement: watch::channel(false).0,
            checkpoint_gate: Mutex::new(()),
            manual_launch_gate: Mutex::new(()),
            #[cfg(any(test, feature = "recovery-test-support"))]
            fault: Mutex::default(),
            #[cfg(any(test, feature = "recovery-test-support"))]
            fault_after_commit: Mutex::default(),
        }
    }
}
impl Coordinator {
    /// Test seam: the next intent save after a snapshot commit of `run` whose history holds at
    /// least `checkpoints` checkpoints fails, so that the run's committed record is on disk and
    /// the host's state for it (the quiesce intent) is not.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub(crate) fn arm_save_fault_after_checkpoint_commit(&self, run: RunId, checkpoints: usize) {
        *self.fault_after_commit.lock().unwrap() = Some((run, checkpoints));
    }
    /// Called by a snapshot write right after its commit, before the intent save.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub(crate) fn snapshot_committed(&self, run: RunId, checkpoints: usize) {
        let mut armed = self.fault_after_commit.lock().unwrap();
        if armed.is_some_and(|(target, least)| target == run && checkpoints >= least) {
            *armed = None;
            *self.fault.lock().unwrap() = Some(StorageStep::Save);
        }
    }
    pub(crate) fn replay_revoked(&self, run: RunId, incarnation: &str) -> bool {
        self.lock().intents.get(&run).is_some_and(|intent| {
            intent.incarnation == incarnation && intent.replay_secret_detected
        })
    }
    pub(crate) fn storage_step(&self, step: StorageStep) -> Result<(), String> {
        #[cfg(any(test, feature = "recovery-test-support"))]
        {
            let mut fault = self.fault.lock().unwrap();
            if *fault == Some(step) {
                *fault = None;
                return Err(format!("injected {step:?} failure"));
            }
        }
        let _ = step;
        Ok(())
    }
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn changed(&self) {
        self.version.send_modify(|n| *n = n.wrapping_add(1));
    }
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }
    pub(crate) fn begin_snapshot_commit(&self) -> SnapshotCommit<'_> {
        let mut inner = self.lock();
        inner.snapshot_commits.started = inner.snapshot_commits.started.wrapping_add(1);
        SnapshotCommit(self)
    }
    pub(crate) fn snapshot_commits(&self) -> SnapshotCommits {
        self.lock().snapshot_commits
    }
    pub(crate) fn state(&self) -> QuiesceState {
        self.lock().phase.clone()
    }
    pub(crate) fn queued(&self, run: RunId, incarnation: &str) -> bool {
        self.lock().intents.get(&run).is_some_and(|intent| {
            intent.incarnation == incarnation && intent.wait == ResumeWait::AdmissionQueued
        })
    }
    pub(crate) fn provider_input(&self, run: RunId) -> Option<ProviderInput> {
        self.lock()
            .intents
            .get(&run)
            .and_then(|intent| intent.provider_input.clone())
    }
    pub(crate) fn active(&self, run: RunId) -> bool {
        self.lock()
            .intents
            .get(&run)
            .is_some_and(|intent| intent.active)
    }
    pub(crate) fn running(&self) -> bool {
        !self.lock().requested
    }
    /// The generation a run acknowledges, while a quiesce is requested and can still complete: not
    /// cancelling, not shutting down, not failed.
    pub(crate) fn ack_generation(&self) -> Option<u64> {
        let inner = self.lock();
        (inner.requested
            && !inner.cancelling
            && !inner.shutting_down
            && !matches!(inner.phase, QuiesceState::Failed { .. }))
        .then_some(inner.generation)
    }
    /// Whether the quiesce wants an acknowledgement from this run now (the safe point's own
    /// condition for acknowledging).
    pub(crate) fn wants_ack(&self, run: RunId, incarnation: &str) -> bool {
        self.ack_generation().is_some() && !self.acknowledged(run, incarnation)
    }
    /// Resolves once [`Self::wants_ack`] holds for the run, woken by the coordinator's changes (not
    /// by a clock). Holds no strong reference to the runtime while it waits, and never resolves
    /// when the runtime is gone.
    pub(crate) async fn ack_wanted(
        runtime: std::sync::Weak<crate::runtime::Shared>,
        run: RunId,
        incarnation: String,
    ) {
        // Subscribed before the check, so that a change in between wakes this wait.
        let Some(mut changes) = runtime.upgrade().map(|shared| shared.quiesce.subscribe()) else {
            return std::future::pending().await;
        };
        loop {
            let Some(shared) = runtime.upgrade() else {
                return std::future::pending().await;
            };
            if shared.quiesce.wants_ack(run, &incarnation) {
                return;
            }
            drop(shared);
            if changes.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }
    pub(crate) fn fail(&self, reason: impl ToString) {
        self.fail_with(crate::RuntimeError::Model {
            reason: reason.to_string(),
        });
    }

    pub(crate) fn fail_with(&self, error: crate::RuntimeError) {
        let mut inner = self.lock();
        inner.set_failure(error);
        drop(inner);
        self.changed();
    }
    fn save(
        &self,
        store: Option<&RunStore>,
        intent: &ResumeIntent,
        expected: Option<String>,
        snapshot: Option<SnapshotAdmission<'_>>,
    ) -> Result<Option<storage::thread_index::SnapshotReceipt>, AdmissionError> {
        let Some(store) = store else {
            return if snapshot.is_some() {
                Err("restore storage is unavailable".into())
            } else {
                Ok(None)
            };
        };
        let step = |step| {
            self.storage_step(step)
                .map_err(|reason| AdmissionError::Storage(storage::StorageError::Io(reason)))
        };
        step(StorageStep::Save)?;
        let record = storage::resume_intent::ResumeIntentRecord {
            run_id: intent.run_id.to_string(),
            incarnation: intent.incarnation.clone(),
            payload: serde_json::to_string(intent)
                .map_err(|e| AdmissionError::Invalid(e.to_string()))?,
        };
        if let Some(snapshot) = snapshot {
            use storage::{
                StorageError, resume_intent::IntentCommitError, thread_index::SnapshotApiError,
            };
            step(StorageStep::Snapshot)?;
            let fenced = snapshot.predecessor.is_some();
            let result = match snapshot.predecessor {
                Some(predecessor) => store.handle.save_snapshot_bundle_replacing_resume_intent(
                    snapshot.write,
                    record,
                    predecessor,
                ),
                None => store.handle.save_snapshot_bundle_with_resume_intent(
                    snapshot.write,
                    record,
                    expected,
                ),
            };
            return result.map(Some).map_err(|error| match error {
                IntentCommitError::NotSent => AdmissionError::Storage(StorageError::WriterClosed),
                IntentCommitError::FlushUsage(error) => AdmissionError::Storage(error),
                IntentCommitError::Write(SnapshotApiError::Storage(
                    StorageError::StaleMutation,
                )) if fenced => STALE_INCARNATION.into(),
                IntentCommitError::Write(error) => AdmissionError::Snapshot(error),
            });
        }
        store.handle.save_resume_intent(record, expected)?;
        Ok(None)
    }
    /// The intent a restore reads its stop evidence from, looked up as [`Self::admit`] looks up
    /// the one it replaces: the one held in memory, else the durable row. Read-only, and `admit`'s
    /// expectation does not depend on it: the caller holds the gates that keep another restore
    /// or stop of the run out from this read until its admission.
    pub(crate) fn stop_evidence(
        &self,
        run: RunId,
        store: &RunStore,
    ) -> Result<Option<ResumeIntent>, String> {
        let inner = self.lock();
        if let Some(intent) = inner.intents.get(&run) {
            return Ok(Some(intent.clone()));
        }
        let Some(row) = store
            .with_database(|db| db.resume_intent(&run.to_string()))
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        if !storage::resume_intent::validate_replay(&row).map_err(|error| error.to_string())? {
            return Ok(None);
        }
        ResumeIntent::decode(row).map(Some)
    }
    /// Serialized with quiesce. Same incarnation or another live incarnation is
    /// never admitted twice. New input during quiesce remains a durable intent.
    pub(crate) fn admit(
        &self,
        mut intent: ResumeIntent,
        store: Option<&RunStore>,
        defer_registration: bool,
        snapshot: Option<SnapshotAdmission<'_>>,
    ) -> Result<(bool, Option<storage::thread_index::SnapshotReceipt>), AdmissionError> {
        let mut inner = self.lock();
        if inner
            .intents
            .get(&intent.run_id)
            .is_some_and(|old| old.active)
        {
            return Err("run incarnation already admitted".into());
        }
        let start = !inner.requested;
        if !start && defer_registration {
            intent.wait = ResumeWait::AdmissionQueued;
        }
        let previous = if let Some(old) = inner.intents.get(&intent.run_id) {
            Some(old.clone())
        } else if let Some(store) = store {
            // Using the DB generation as the CAS expectation assumes all replacements go through
            // this coordinator. Outside writers would need replaced-generation fencing (#1090).
            let read = store
                .with_database(|db| {
                    let row = db.resume_intent(&intent.run_id.to_string())?;
                    let allowed = row
                        .as_ref()
                        .map(storage::resume_intent::validate_replay)
                        .transpose()?
                        .unwrap_or(true);
                    Ok((row, allowed))
                })
                .map_err(AdmissionError::Storage)
                .and_then(|(row, allowed)| {
                    if !allowed {
                        return Ok((None, false));
                    }
                    row.map(ResumeIntent::decode)
                        .transpose()
                        .map_err(AdmissionError::Invalid)
                        .map(|row| (row, allowed))
                });
            match read {
                Ok((_, false)) => return Err(storage::resume_intent::REPLAY_SECRET_REASON.into()),
                Ok((previous, true)) => previous,
                Err(reason) => {
                    inner.set_storage_failure(&reason);
                    self.changed();
                    return Err(reason);
                }
            }
        } else {
            None
        };
        let persisted =
            !inner.intents.contains_key(&intent.run_id) || inner.persisted.contains(&intent.run_id);
        if let Some(old) = &previous
            && !old.validate_replay()?
        {
            return Err(storage::resume_intent::REPLAY_SECRET_REASON.into());
        }
        let expected = previous
            .as_ref()
            .filter(|_| persisted)
            .map(|old| old.incarnation.clone());
        let fenced = snapshot.as_ref().and_then(|s| s.predecessor.as_deref());
        if let Some(predecessor) = fenced
            && expected.as_deref() != Some(predecessor)
        {
            return Err(STALE_INCARNATION.into());
        }
        let fenced = fenced.is_some();
        // #2358: judged under this lock against the intent this admission replaces; the save below
        // pins the record (snapshot revision) and the predecessor (incarnation, revocation) judged.
        let proof = snapshot.as_ref().and_then(|snapshot| snapshot.stop_proof);
        let tools_applied = proof
            .zip(previous.as_ref().filter(|_| expected.is_some()))
            .is_some_and(|(proof, old)| {
                crate::sdk_entry::settlement(old, proof.record, false)
                    == crate::sdk_entry::Settlement::Settled(
                        crate::checkpoint::CheckpointBoundary::ToolsApplied,
                    )
            });
        if let Some(old) = previous {
            // Re-registration changes authority/incarnation, never the already
            // sent prefix or an input no committed snapshot consumed. PR 06
            // decides which pending inputs to replay; admission cannot delete them.
            intent.inputs = old.inputs;
            if let Some(initial) = old.initial_input
                && intent.initial_input.as_ref() != Some(&initial)
                && !intent.inputs.iter().any(|input| input == &initial)
            {
                // A history-only registration did not consume this initial input.
                // Keep it queued until PR 06 actually delivers it to the context.
                intent.inputs.insert(0, initial);
            }
            intent.provider_input = old.provider_input;
            intent.snapshot = old.snapshot;
            intent.tool_intent = old.tool_intent;
            intent.boundary_pending = old.boundary_pending;
            intent.responses_replay = old.responses_replay;
            intent.compactions = old.compactions;
            intent.route_pins = old.route_pins;
        }
        let receipt = match self.save(store, &intent, expected, snapshot) {
            Ok(receipt) => receipt,
            Err(error @ AdmissionError::Invalid(_)) if fenced => return Err(error),
            Err(error) => {
                inner.set_storage_failure(&error);
                self.changed();
                return Err(error);
            }
        };
        if let Some(proof) = proof {
            proof.tools_applied.set(tools_applied);
        }
        if store.is_some() {
            inner.persisted.insert(intent.run_id);
        }
        inner.clear_superseded_retirement(&intent);
        inner.intents.insert(intent.run_id, intent);
        self.changed();
        Ok((start, receipt))
    }
    /// Caller has fenced the entire component and has either retained its old
    /// durable intents or received the atomic activation ACK. Never write again.
    pub(crate) fn adopt(&self, intents: impl IntoIterator<Item = ResumeIntent>, persisted: bool) {
        self.adopt_kind(intents, persisted, false);
    }
    pub(crate) fn adopt_unstarted(&self, intents: impl IntoIterator<Item = ResumeIntent>) {
        self.adopt_kind(intents, true, true);
    }
    fn adopt_kind(
        &self,
        intents: impl IntoIterator<Item = ResumeIntent>,
        persisted: bool,
        unstarted: bool,
    ) {
        let mut inner = self.lock();
        for intent in intents {
            if persisted {
                inner.persisted.insert(intent.run_id);
            }
            if unstarted {
                inner.unstarted.insert(intent.run_id);
            } else {
                inner.unstarted.remove(&intent.run_id);
            }
            inner.acks.remove(&intent.run_id);
            inner.clear_superseded_retirement(&intent);
            inner.intents.insert(intent.run_id, intent);
            if inner.requested && inner.phase == QuiesceState::Checkpointed {
                inner.phase = QuiesceState::WaitingForSafePoints;
            }
        }
        self.changed();
    }
    /// Forget only the indexed old incarnation after a durable release ACK.
    pub(crate) fn forget_released(&self, run: RunId, incarnation: &str) {
        let mut inner = self.lock();
        if inner
            .intents
            .get(&run)
            .is_some_and(|intent| intent.incarnation == incarnation)
        {
            inner.intents.remove(&run);
            inner.persisted.remove(&run);
            inner.clear_pending_retirement(run, incarnation);
            self.changed();
        }
    }
    pub(crate) fn update(
        &self,
        run: RunId,
        incarnation: &str,
        store: Option<&RunStore>,
        change: impl FnOnce(&mut ResumeIntent),
    ) -> Result<(), String> {
        self.update_typed(run, incarnation, store, change)
            .map_err(|error| error.to_string())
    }
    /// [`Self::update`] for a caller that keeps the class of a storage failure.
    pub(crate) fn update_typed(
        &self,
        run: RunId,
        incarnation: &str,
        store: Option<&RunStore>,
        change: impl FnOnce(&mut ResumeIntent),
    ) -> Result<(), AdmissionError> {
        self.update_with_retention(
            run,
            incarnation,
            store,
            InactiveCompactions::Release,
            change,
        )
    }
    pub(crate) fn stop_paused_recovery(
        &self,
        run: RunId,
        incarnation: &str,
        store: &RunStore,
        reason: StopReason,
    ) -> Result<(), String> {
        // Stop advances the revision but does not release the prepared claim.
        // The bulk sweep can trim the compaction copy once its fence is gone.
        self.update_with_retention(
            run,
            incarnation,
            Some(store),
            InactiveCompactions::RetainForPreparedRecovery,
            |intent| {
                intent.active = false;
                intent.resume_requested = false;
                intent.stop_reason = Some(reason);
            },
        )
        .map_err(|error| error.to_string())
    }
    fn update_with_retention(
        &self,
        run: RunId,
        incarnation: &str,
        store: Option<&RunStore>,
        compactions: InactiveCompactions,
        change: impl FnOnce(&mut ResumeIntent),
    ) -> Result<(), AdmissionError> {
        let mut inner = self.lock();
        let Some(old) = inner
            .intents
            .get(&run)
            .filter(|old| old.incarnation == incarnation)
        else {
            return Ok(());
        };
        let mut intent = old.clone();
        change(&mut intent);
        if old.replay_secret_detected {
            intent.revoke_replay();
        }
        if old.active {
            intent.release_inactive_payloads(compactions);
        }
        if *old == intent {
            return Ok(());
        }
        let expected = inner
            .persisted
            .contains(&run)
            .then(|| incarnation.to_string());
        let saved = if let (Some(store), Some(_)) = (store, &expected) {
            (|| -> Result<(), AdmissionError> {
                self.storage_step(StorageStep::Save)
                    .map_err(StorageError::Io)?;
                let result = store.handle.save_live_resume_intent(
                    storage::resume_intent::ResumeIntentRecord {
                        run_id: run.to_string(),
                        incarnation: incarnation.into(),
                        payload: serde_json::to_string(&intent).map_err(|_| {
                            StorageError::Serialization("invalid resume intent".into())
                        })?,
                    },
                    None,
                )?;
                if result.replay_secret_detected {
                    intent.revoke_replay();
                }
                Ok(())
            })()
        } else {
            self.save(store, &intent, expected, None).map(|_| ())
        };
        if let Err(error) = saved {
            inner.set_storage_failure(&error);
            self.changed();
            return Err(error);
        }
        if store.is_some() {
            inner.persisted.insert(run);
        }
        *inner.revisions.entry(run).or_default() += 1;
        inner.intents.insert(run, intent);
        if inner.requested && inner.phase == QuiesceState::Checkpointed {
            inner.phase = QuiesceState::WaitingForSafePoints;
        }
        self.changed();
        Ok(())
    }
    pub(crate) fn retire(
        &self,
        run: RunId,
        incarnation: &str,
        store: Option<&RunStore>,
        reason: StopReason,
    ) -> Result<(), String> {
        self.finish_intent_update(&mut self.lock(), run, incarnation, store, reason, true)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    /// Record only failed end_intent writes, before terminal phase publication.
    pub(crate) fn retire_terminal(
        &self,
        run: RunId,
        incarnation: &str,
        store: Option<&RunStore>,
        reason: StopReason,
    ) -> Result<(), String> {
        let mut inner = self.lock();
        self.finish_intent_update(&mut inner, run, incarnation, store, reason, true)
            .map(|_| ())
            .map_err(|error| {
                let last_error = error.to_string();
                inner.pending_retirements.insert(
                    run,
                    PendingRetirement {
                        incarnation: incarnation.into(),
                        reason,
                        last_error: last_error.clone(),
                    },
                );
                last_error
            })
    }

    pub(crate) fn has_pending_active_retirement(&self, run: RunId, incarnation: &str) -> bool {
        self.lock()
            .pending_active_retirement(run, incarnation)
            .is_some()
    }

    /// The caller must prove either terminal publication or a finalized,
    /// unregistered provider refusal for this exact execution.
    /// A replacement ACK retires our local ownership, not the current DB row.
    pub(crate) fn retry_terminal_retirement(
        &self,
        run: RunId,
        incarnation: &str,
        store: &RunStore,
    ) -> Result<(), AdmissionError> {
        let mut inner = self.lock();
        let Some(pending) = inner.pending_active_retirement(run, incarnation) else {
            return Ok(());
        };
        tracing::debug!(run = %run, incarnation, last_error = %pending.last_error, "retrying terminal resume intent retirement");
        let reason = pending.reason;
        match self.finish_intent_update(&mut inner, run, incarnation, Some(store), reason, true) {
            Ok(ResumeIntentWriteOutcome::Saved) => Ok(()),
            Ok(ResumeIntentWriteOutcome::Replaced { .. }) => {
                Err("stale resume intent incarnation".into())
            }
            Err(error) => {
                if let Some(pending) = inner.pending_retirements.get_mut(&run) {
                    pending.last_error = error.to_string();
                }
                Err(error)
            }
        }
    }
    pub(crate) fn stop_unregistered(
        &self,
        run: RunId,
        incarnation: &str,
        store: Option<&RunStore>,
        reason: StopReason,
    ) -> Result<(), String> {
        self.finish_intent_update(&mut self.lock(), run, incarnation, store, reason, false)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    fn finish_intent_update(
        &self,
        inner: &mut Inner,
        run: RunId,
        incarnation: &str,
        store: Option<&RunStore>,
        reason: StopReason,
        completed: bool,
    ) -> Result<ResumeIntentWriteOutcome, AdmissionError> {
        let Some(old) = inner
            .intents
            .get(&run)
            .filter(|old| old.incarnation == incarnation)
        else {
            return Ok(ResumeIntentWriteOutcome::Saved);
        };
        let mut intent = old.clone();
        if old.replay_secret_detected {
            intent.revoke_replay();
        }
        if completed {
            intent.active = false;
            if reason == StopReason::Cancelled {
                intent.resume_requested = false;
            }
            if intent.stop_reason.is_none() || reason == StopReason::Cancelled {
                intent.stop_reason = Some(reason);
            }
        } else {
            if intent.stop_reason != Some(StopReason::CliDisconnected)
                || reason == StopReason::Cancelled
            {
                intent.stop_reason = Some(reason);
            }
            intent.resume_requested = false;
            if intent.wait == ResumeWait::AdmissionQueued {
                intent.active = false;
            }
        }
        if old.active {
            intent.release_inactive_payloads(InactiveCompactions::Release);
        }
        if *old == intent {
            return Ok(ResumeIntentWriteOutcome::Saved);
        }
        let saved = (|| -> Result<_, AdmissionError> {
            // A failed retirement can only be retried as a conditional update,
            // even if the store was first attached during the original write.
            let retry = completed
                && inner
                    .pending_retirements
                    .get(&run)
                    .is_some_and(|pending| pending.incarnation == incarnation);
            if let Some(store) = store
                && (inner.persisted.contains(&run) || retry)
            {
                self.storage_step(StorageStep::Save)
                    .map_err(storage::StorageError::Io)?;
                let record = storage::resume_intent::ResumeIntentRecord {
                    run_id: run.to_string(),
                    incarnation: incarnation.into(),
                    payload: serde_json::to_string(&intent)
                        .map_err(|error| storage::StorageError::Serialization(error.to_string()))?,
                };
                let result = store
                    .handle
                    .save_live_resume_intent(record, Some(completed))?;
                if result.replay_secret_detected {
                    intent.revoke_replay();
                }
                Ok(result.outcome)
            } else {
                // With no run store this is local-only. A newly attached store
                // still uses the strict initial-insert CAS until first persisted.
                self.save(store, &intent, None, None)
                    .map(|_| ResumeIntentWriteOutcome::Saved)
            }
        })();
        match &saved {
            Ok(ResumeIntentWriteOutcome::Replaced { current }) => {
                tracing::debug!(run = %run, old = incarnation, current = %current, "resume intent superseded by another owner");
                // A successor already owns the durable row. Remove only this
                // obsolete local copy so later cleanup cannot update it again.
                // All product replacements go through this coordinator; an outside writer
                // would require recording Replaced for (run, obsolete incarnation) (#1090).
                inner.intents.remove(&run);
                inner.persisted.remove(&run);
                inner.clear_pending_retirement(run, incarnation);
            }
            Ok(ResumeIntentWriteOutcome::Saved) => {
                if store.is_some() {
                    inner.persisted.insert(run);
                }
                if !intent.active {
                    inner.clear_pending_retirement(run, incarnation);
                }
                inner.intents.insert(run, intent);
            }
            Err(error) => {
                inner.set_storage_failure(error);
            }
        }
        self.changed();
        saved
    }

    pub(crate) fn begin(&self) -> Result<u64, crate::RuntimeError> {
        self.begin_mode(false)
    }
    pub(crate) fn begin_mode(&self, planned: bool) -> Result<u64, crate::RuntimeError> {
        // Manual restoration is synchronous. Finish or reject it before the
        // attempt can close admission, rather than retaining it as queued work.
        let _manual = self
            .manual_launch_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.begin_mode_guarded(planned, &_manual, None)
    }
    /// The caller retains this coordinator's manual_launch_gate across its
    /// final observation comparison and admission close. Never reacquire it.
    pub(crate) fn begin_mode_guarded(
        &self,
        planned: bool,
        _manual: &std::sync::MutexGuard<'_, ()>,
        ledger: Option<&storage::ThreadLedgerObservation>,
    ) -> Result<u64, crate::RuntimeError> {
        let mut inner = self.lock();
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        if inner.shutting_down
            || inner.cancelling
            || self.clean_admission_closed()
            || inner.clean_stop
        {
            return Err(crate::RuntimeError::RestartBusy);
        }
        // Acquire the ledger last. Its check never holds the ledger while
        // acquiring this mutex, which other callers hold across writer ACKs.
        if ledger.is_some_and(|ledger| !ledger.is_current()) {
            return Err(crate::RuntimeError::RestartLedgerChanged);
        }
        if !inner.requested {
            inner.generation = inner
                .generation
                .checked_add(1)
                .ok_or_else(|| runtime::error("restart generation exhausted"))?;
            inner.acks.clear();
            inner.blockers.clear();
            inner.requested = true;
            inner.planned = planned;
            inner.phase = QuiesceState::WaitingForSafePoints;
            self.changed();
        }
        Ok(inner.generation)
    }
    pub(crate) fn complete(
        &self,
        store: Option<&RunStore>,
        unstarted: &BTreeSet<RunId>,
        accepted_resume_pending: bool,
    ) -> Result<bool, crate::RuntimeError> {
        let mut inner = self.lock();
        match &inner.phase {
            QuiesceState::Failed { .. } => {
                return Err(inner.failure.clone().expect("quiesce failure has a cause"));
            }
            QuiesceState::Checkpointed if !accepted_resume_pending => return Ok(true),
            QuiesceState::Checkpointed => {}
            QuiesceState::WaitingForSafePoints => {}
            _ => return Ok(false),
        }
        // No successor serialization exists for accepted resume authority yet.
        if accepted_resume_pending {
            return Ok(false);
        }
        if inner.intents.values().any(|intent| {
            intent.active
                && !unstarted.contains(&intent.run_id)
                && intent.wait != ResumeWait::AdmissionQueued
                && !inner.acks.get(&intent.run_id).is_some_and(
                    |(generation, incarnation, revision)| {
                        *generation == inner.generation
                            && *incarnation == intent.incarnation
                            && *revision == *inner.revisions.get(&intent.run_id).unwrap_or(&0)
                    },
                )
        }) {
            return Ok(false);
        }
        let barrier = self.storage_step(StorageStep::Barrier).and_then(|()| {
            store
                .ok_or_else(|| "safe-point quiesce requires a run store".to_string())
                .and_then(|store| store.handle.barrier().map_err(|e| e.to_string()))
        });
        if let Err(error) = barrier {
            let error = crate::RuntimeError::RestartStorage { reason: error };
            inner.set_failure(error.clone());
            self.changed();
            return Err(error);
        }
        inner.phase = QuiesceState::Checkpointed;
        self.changed();
        Ok(true)
    }
}
