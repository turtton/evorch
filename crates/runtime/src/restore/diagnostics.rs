//! Read-only restoration status for CLI, GUI, and task inspection.

use super::{InterruptedToolCall, RestoredState, RunRestoreDescriptor};
use crate::{AgentRuntime, CorruptContextError, RunId, RunRestoreFailure, RuntimeError};
use serde::{Deserialize, Serialize};

/// A saved checkpoint describes available history, never proof of current authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRestoreDiagnostics {
    pub run_id: RunId,
    /// Persisted role identity used by `continue_goal`, not renewed execution authority.
    pub role_name: String,
    pub last_successful_checkpoint_at_ns: i64,
    pub checkpoint_phase: String,
    pub message_count: usize,
    pub compaction_checkpoint_count: usize,
    pub disk_restorable: bool,
    /// Conditional: current root authority and the normal history restore guards are checked at entry.
    pub history_available_with_current_authority: bool,
    pub refusal_reason: Option<String>,
    pub interrupted_tool_calls: Vec<InterruptedToolCall>,
    pub durable_task_id: Option<String>,
    /// The storage failure that ended the run, as saved. Display only.
    #[serde(default)]
    pub end_cause: Option<String>,
}

impl AgentRuntime {
    /// Inspect the last successfully persisted checkpoint without restoring or executing anything.
    /// A missing store or snapshot returns `None`; malformed persisted context returns an error.
    pub fn restore_diagnostics(
        &self,
        run_id: RunId,
    ) -> Result<Option<RunRestoreDiagnostics>, RuntimeError> {
        let fail = |cause: CorruptContextError| RuntimeError::RunRestoreFailed {
            run_id: run_id.to_string(),
            reason: RunRestoreFailure::CorruptContext(cause),
        };
        let Some(store) = self.shared.run_store.get() else {
            return Ok(None);
        };
        let Some(record) = store
            .restore_record(run_id)
            .map_err(|error| fail(CorruptContextError::snapshot_bundle_read(error)))?
        else {
            return Ok(None);
        };
        let descriptor: RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).map_err(|error| {
                RuntimeError::RunRestoreFailed {
                    run_id: run_id.to_string(),
                    reason: RunRestoreFailure::from_descriptor_decode(error),
                }
            })?;
        // Validate complete history even when incomplete tool effects block executing it.
        let mut history_record = record.clone();
        let mut history_descriptor = descriptor.clone();
        history_descriptor.interrupted_tool_calls.clear();
        history_record.config_json = serde_json::to_string(&history_descriptor)
            .map_err(|error| fail(CorruptContextError::descriptor_encode(error)))?;
        // A retired Waiting root still has a ToolsWaiting checkpoint. Its
        // paired calls are not yet in the history; validate the wait records
        // before reporting the role used to renew current chat authority.
        let waits = &descriptor.recovery_waits;
        if !waits.is_empty() {
            super::validate_recovery_waits(&history_record, waits)?;
        }
        let history = RestoredState::from_record_inner(&history_record, !waits.is_empty())?;
        let disk_restorable =
            record.restorable && descriptor.restorable && !descriptor.has_uncertain_effects();
        let renewable = descriptor.conversation_descriptor();
        let history_available_with_current_authority = (record.restorable && renewable.restorable)
            || descriptor.renewable_ownership_only()
            || renewable.renewable_root_context();
        Ok(Some(RunRestoreDiagnostics {
            run_id,
            role_name: descriptor.role,
            last_successful_checkpoint_at_ns: record.updated_at_ns,
            checkpoint_phase: record.terminal_phase,
            message_count: history.messages.len(),
            compaction_checkpoint_count: history.checkpoints.len(),
            disk_restorable,
            history_available_with_current_authority,
            refusal_reason: renewable.non_restorable_reason,
            interrupted_tool_calls: descriptor.interrupted_tool_calls,
            durable_task_id: descriptor.durable_task_id,
            end_cause: descriptor.end_cause.map(|cause| cause.text),
        }))
    }
}
