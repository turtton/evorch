//! A live direct parent may continue its finished child under the parent's
//! current authority. Saved history alone never renews execution authority.

use super::*;
use crate::restore::{RestoredState, RunRestoreDescriptor};
use crate::{CorruptContextError, RunRestoreFailure};

/// Why a finished run served by the Claude Agent SDK backend cannot be continued. Its SDK
/// session, process group and transcript copy ended with the run (`release_agent_sdk_run`), and
/// the backend cannot yet start a session from saved history.
const SDK_FINISHED_RUN_BLOCKED: &str = "this run was served by the Claude Agent SDK backend and has finished; its SDK session ended with it and cannot be continued in this build (structured reseeding comes later). Start a new run or thread";

/// The same, while the end of the run's session is still being carried out: what the run holds
/// of it is going away and vouches for nothing yet.
const SDK_FINISHED_RUN_RELEASING: &str = "this run was served by the Claude Agent SDK backend and has just finished; its SDK session is still being released and cannot be continued in this build (structured reseeding comes later). Start a new run or thread";

/// Where a continuation of a finished run would run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SdkContinuation {
    /// Under the run's own ID, so the SDK needs the session the run still holds.
    InPlace,
    /// Its history under a new run ID, which never holds a session.
    NewRun,
}

/// Whether the saved, finished run `record` can still be continued, or why not. A run is refused
/// only when the SDK backend is where the continuation would go (the model choice it carries,
/// `preference`, or else the member the run pinned in its own chain; an SDK answer somewhere in
/// the history is not enough) and no session is there to continue: in place, the run's record
/// is gone or its end is still under way; under a new ID, always. A record a stopped core kept
/// (or an unfinished summary boundary) still continues in place, and every other backend is
/// unaffected.
pub(super) fn sdk_continuation_block(
    record: &storage::RunContextRecord,
    descriptor: &RunRestoreDescriptor,
    preference: Option<&crate::ModelPreference>,
    continuation: SdkContinuation,
) -> Result<(), String> {
    use providers::provider::claude_agent_sdk::{holds_session_record, run_end_pending};
    if continuation == SdkContinuation::InPlace
        && !matches!(record.terminal_phase.as_str(), "Done" | "Error" | "Stopped")
    {
        return Ok(());
    }
    if !crate::compose::backend::continues_on_sdk(
        &record.run_id,
        &descriptor.route_pins,
        &descriptor.role,
        descriptor.category.as_deref(),
        preference,
    )
    .map_err(|error| error.to_string())?
    {
        return Ok(());
    }
    if continuation == SdkContinuation::NewRun {
        return Err(SDK_FINISHED_RUN_BLOCKED.into());
    }
    // Before the record is looked at: it is only about to go, or to be kept as the end settles.
    if run_end_pending(&record.run_id) {
        return Err(SDK_FINISHED_RUN_RELEASING.into());
    }
    match holds_session_record(&record.run_id) {
        Ok(true) => Ok(()),
        Ok(false) => Err(SDK_FINISHED_RUN_BLOCKED.into()),
        Err(error) => Err(format!(
            "the Claude Agent SDK session record could not be looked at ({}); {SDK_FINISHED_RUN_BLOCKED}",
            error.kind()
        )),
    }
}

impl AgentRuntime {
    /// [`sdk_continuation_block`] as the refusal of a restore.
    pub(super) fn refuse_finished_sdk_run(
        record: &storage::RunContextRecord,
        descriptor: &RunRestoreDescriptor,
        preference: Option<&crate::ModelPreference>,
        continuation: SdkContinuation,
    ) -> Result<(), RuntimeError> {
        sdk_continuation_block(record, descriptor, preference, continuation).map_err(|reason| {
            RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::UnsupportedConfig(reason),
            }
        })
    }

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
            .is_some_and(|entry| {
                matches!(
                    *entry.execution.cancel_tx.borrow(),
                    crate::state::RunInterrupt::Cancel
                ) || entry.terminal_reason.as_deref() == Some(event_bus::CANCELLED_REASON)
            })
            .then_some(RunRestoreFailure::Cancelled)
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
        Self::refuse_finished_sdk_run(
            record,
            descriptor,
            descriptor.model_preference.as_ref(),
            SdkContinuation::InPlace,
        )?;
        let history = descriptor.conversation_descriptor();
        if !(record.restorable && history.restorable) && !descriptor.renewable_ownership_only() {
            return Err(RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: RunRestoreFailure::UnsupportedConfig(
                    history
                        .non_restorable_reason
                        .unwrap_or_else(|| "実行設定".into()),
                ),
            });
        }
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
        sdk_continuation_block(
            &record,
            &descriptor,
            descriptor.model_preference.as_ref(),
            SdkContinuation::InPlace,
        )?;
        let history = descriptor.conversation_descriptor();
        if (record.restorable && history.restorable) || descriptor.renewable_ownership_only() {
            Ok(())
        } else {
            Err(history
                .non_restorable_reason
                .unwrap_or_else(|| "実行設定".into()))
        }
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
        sdk_continuation_block(
            record,
            &descriptor,
            descriptor.model_preference.as_ref(),
            SdkContinuation::InPlace,
        )?;
        let history = descriptor.conversation_descriptor();
        if !(record.restorable && history.restorable) && !descriptor.renewable_ownership_only() {
            return Err(history
                .non_restorable_reason
                .unwrap_or_else(|| "実行設定".into()));
        }
        RestoredState::for_conversation_bundle(&bundle)
            .map(|_| ())
            .map_err(|_| "保存された子の履歴を復元できません".into())
    }
}
