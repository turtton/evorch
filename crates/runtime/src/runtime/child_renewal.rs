//! A live direct parent may continue its finished child under the parent's
//! current authority. Saved history alone never renews execution authority.

use super::*;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use crate::{CorruptContextError, RunRestoreFailure};

/// Whether a run was cancelled, as far as its signal and published reason say.
pub(super) fn continuation_cancelled(entry: &RunEntry) -> bool {
    matches!(
        *entry.execution.cancel_tx.borrow(),
        crate::state::RunInterrupt::Cancel
    ) || entry.terminal_reason.as_deref() == Some(event_bus::CANCELLED_REASON)
}

/// [`continuation_cancelled`], or a cancellation whose signal a later `Stop` overwrote: the
/// execution's publication flag, which a `Stop` never clears, still says it.
pub(super) fn followup_cancelled(entry: &RunEntry) -> bool {
    continuation_cancelled(entry) || entry.execution.cancelled()
}

/// Whether the saved history of a finished child lets its parent continue it. One rule for
/// the renewal itself, its read-only availability checks and the decision to keep an SDK
/// session's copy for it.
pub(super) fn saved_child_history_restorable(
    record_restorable: bool,
    descriptor: &RunRestoreDescriptor,
) -> Result<(), String> {
    let history = descriptor.conversation_descriptor();
    if (record_restorable && history.restorable) || descriptor.renewable_ownership_only() {
        Ok(())
    } else {
        Err(history
            .non_restorable_reason
            .unwrap_or_else(|| "実行設定".into()))
    }
}

impl AgentRuntime {
    /// Operator stops hold until the thread root is resumed; cancellation discards.
    pub(super) fn continuation_refusal(
        &self,
        run_id: RunId,
        entry: Option<&RunEntry>,
    ) -> Option<RunRestoreFailure> {
        if self.operator_stopped(run_id) {
            return Some(RunRestoreFailure::StoppedByOperator);
        }
        entry
            .is_some_and(continuation_cancelled)
            .then_some(RunRestoreFailure::Cancelled)
    }

    /// Whether `run`, a direct child that has just finished naturally with a terminal
    /// snapshot (`receipt`) saved, can be asked again: the same saved-history conditions
    /// that let its parent continue it (see [`Self::continuation_availability`]). Reads saved
    /// state only and takes no runtime lock.
    pub(crate) fn sdk_followup_eligible(
        &self,
        run: RunId,
        receipt: &storage::RunContextReceipt,
    ) -> bool {
        let Some(store) = self.shared.run_store.get() else {
            return false;
        };
        let Ok(Some(record)) = store.restore_record(run) else {
            return false;
        };
        if !receipt.matches(&record) || record.terminal_phase != "Done" {
            return false;
        }
        let Ok(descriptor) = serde_json::from_str::<RunRestoreDescriptor>(&record.config_json)
        else {
            return false;
        };
        descriptor.parent_run_id.is_some()
            && saved_child_history_restorable(record.restorable, &descriptor).is_ok()
    }

    /// Restore a child's saved history for its live parent. Ownership-only
    /// records are renewed with the parent's current permit, and interrupted
    /// tool calls are reported as outcome-unknown instead of refusing the child.
    pub(super) fn renewed_child_state(
        &self,
        bundle: &storage::thread_index::SnapshotBundle,
        descriptor: &RunRestoreDescriptor,
    ) -> Result<RestoredState, RuntimeError> {
        let record = &bundle.record;
        let run =
            record
                .run_id
                .parse::<RunId>()
                .map_err(|error| RuntimeError::RunRestoreFailed {
                    run_id: record.run_id.clone(),
                    reason: RunRestoreFailure::CorruptContext(CorruptContextError::run_identity(
                        error,
                    )),
                })?;
        self.ensure_replay_allowed(run)?;
        self.deny_deleted_run(&record.run_id).map_err(|deleted| {
            RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::ThreadDeleted(deleted),
            }
        })?;
        saved_child_history_restorable(record.restorable, descriptor).map_err(|reason| {
            RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::UnsupportedConfig(reason),
            }
        })?;
        RestoredState::for_conversation_bundle(bundle)
    }

    /// Whether `parent` could continue its finished `child` with a message now,
    /// or why not. This reads saved state only and changes nothing.
    pub(crate) fn continuation_availability(
        &self,
        parent: RunId,
        child: RunId,
    ) -> Result<(), String> {
        self.deny_deleted_run(&child.to_string())
            .map_err(|deleted| deleted.to_string())?;
        {
            let runs = lock_runs(&self.shared.runs);
            if let Some(reason) = self.continuation_refusal(child, runs.get(&child)) {
                return Err(reason.to_string());
            }
            if runs
                .get(&child)
                .is_some_and(|entry| entry.parent != Some(parent))
            {
                return Err("child belongs to another parent".into());
            }
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| RunRestoreFailure::StorageNotConfigured.to_string())?;
        let record = store
            .restore_record(child)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| RunRestoreFailure::MissingContext.to_string())?;
        let descriptor: RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).map_err(|error| error.to_string())?;
        saved_child_history_restorable(record.restorable, &descriptor)
    }
}

impl AgentRuntime {
    /// Read-only counterpart of individual restore for an observed direct child.
    /// The send itself still revalidates all guards and fences.
    pub(super) fn saved_child_continuation_availability(
        &self,
        parent: RunId,
        child: RunId,
    ) -> Result<(), String> {
        let run = child.to_string();
        self.deny_deleted_run(&run)
            .map_err(|error| error.to_string())?;
        self.ensure_no_saved_compaction(child)
            .map_err(|error| error.to_string())?;
        {
            let intents = self
                .shared
                .spawn_intents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if intents.get(&parent).is_some_and(|i| i.cancelled)
                || intents.get(&child).is_some_and(|i| i.cancelled)
            {
                return Err(RunRestoreFailure::Cancelled.to_string());
            }
            if intents
                .get(&child)
                .is_some_and(|i| i.paused_recovery.is_some())
            {
                return Err("run belongs to a paused recovery component".into());
            }
        }
        let store = self
            .shared
            .run_store
            .get()
            .ok_or_else(|| RunRestoreFailure::StorageNotConfigured.to_string())?;
        let replay_allowed = store
            .with_database(|db| {
                db.resume_intent(&run)?
                    .as_ref()
                    .map(storage::resume_intent::validate_replay)
                    .transpose()
                    .map(|allowed| allowed.unwrap_or(true))
            })
            .map_err(|_| "保存された再開情報を確認できません")?;
        if !replay_allowed {
            return Err(storage::resume_intent::REPLAY_SECRET_REASON.into());
        }
        if let Some(reason) =
            self.continuation_refusal(child, lock_runs(&self.shared.runs).get(&child))
        {
            return Err(reason.to_string());
        }
        let bundle = store
            .restore_bundle(child)
            .map_err(|_| "保存された子の履歴を読み込めません")?
            .ok_or_else(|| RunRestoreFailure::MissingContext.to_string())?;
        let record = &bundle.record;
        let descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
            .map_err(|_| "保存された子の設定を読み込めません")?;
        if record.parent_run_id.as_deref() != Some(parent.to_string().as_str())
            || descriptor.parent_run_id != Some(parent)
            || descriptor.role != record.role
        {
            return Err("child belongs to another parent or its identity changed".into());
        }
        self.reject_nested_orchestrator(record, &descriptor)
            .map_err(|error| error.to_string())?;
        saved_child_history_restorable(record.restorable, &descriptor)?;
        RestoredState::for_conversation_bundle(&bundle)
            .map(|_| ())
            .map_err(|_| "保存された子の履歴を復元できません".into())
    }
}
