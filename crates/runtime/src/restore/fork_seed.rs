//! A fork copies another run's history up to a completed turn. It never
//! inherits the source run's execution, so only identity and authority gates apply.
use serde::{Deserialize, Serialize};
use storage::RunContextRecord;

use super::{RestoredState, RunRestoreDescriptor, conversation_end};
use crate::CorruptContextError;

/// Completed-turn boundary of another chat run, used only while the forked
/// conversation has no saved context of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChatForkSeed {
    pub source_run_id: String,
    /// Non-system message count published by `TurnCompleted`.
    pub context_len: u64,
}

impl RestoredState {
    /// Truncate a saved root chat context at a published turn boundary.
    pub(crate) fn for_fork_seed(
        record: &RunContextRecord,
        context_len: u64,
    ) -> Result<Self, crate::RuntimeError> {
        let corrupt = |cause: CorruptContextError| crate::RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: crate::RunRestoreFailure::CorruptContext(cause),
        };
        let unsupported = |reason: String| crate::RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: crate::RunRestoreFailure::UnsupportedConfig(reason),
        };
        let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
            .map_err(|error| crate::RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: crate::RunRestoreFailure::from_descriptor_decode(error),
            })?;
        if record.parent_run_id.is_some() || descriptor.parent_run_id.is_some() {
            return Err(unsupported(
                "fork_seed: only root chat history can be forked".into(),
            ));
        }
        // A consumed snapshot still holds valid history; the fork never resumes it.
        let history = descriptor.conversation_descriptor();
        let accepted = (record.restorable && history.restorable)
            || descriptor.renewable_ownership_only()
            || history.renewable_root_context()
            || history.non_restorable_reason.as_deref() == Some("snapshot_consumed");
        if !accepted {
            return Err(unsupported(
                history
                    .non_restorable_reason
                    .unwrap_or_else(|| "fork_seed".into()),
            ));
        }
        let messages: Vec<providers::Message> = serde_json::from_str(&record.messages_json)
            .map_err(|error| corrupt(CorruptContextError::messages_json(error)))?;
        let end = usize::try_from(context_len)
            .ok()
            .filter(|len| *len > 0)
            .and_then(|len| conversation_end(&messages, len))
            .ok_or_else(|| corrupt(CorruptContextError::fork_boundary_outside()))?;
        let ends_turn = messages[end - 1].role == providers::Role::Assistant
            && !messages[end - 1]
                .content
                .iter()
                .any(|block| matches!(block, providers::ContentBlock::ToolUse { .. }));
        if !ends_turn {
            return Err(corrupt(CorruptContextError::fork_boundary_not_turn_end()));
        }
        let checkpoints: Vec<crate::CompactionCheckpoint> =
            serde_json::from_str(&record.checkpoints_json)
                .map_err(|error| corrupt(CorruptContextError::checkpoints_json(error)))?;
        descriptor
            .responses_replay
            .clone()
            .unwrap_or_default()
            .validate(&messages, &checkpoints)
            .map_err(|reason| corrupt(CorruptContextError::responses_replay(reason)))?;
        descriptor.responses_replay = Some(crate::ResponsesReplayState::reset(end));
        // Interrupted calls belong to a batch after the boundary.
        descriptor.thread_id = None;
        descriptor.interrupted_tool_calls.clear();
        descriptor.pending_reference_id = None;
        if end != messages.len() {
            descriptor.turn = None;
        }
        let mut truncated = record.clone();
        truncated.messages_json = serde_json::to_string(&messages[..end])
            .map_err(|error| corrupt(CorruptContextError::messages_encode(error)))?;
        truncated.checkpoints_json = serde_json::to_string(
            &checkpoints
                .into_iter()
                .filter(|checkpoint| checkpoint.range.1 <= end)
                .collect::<Vec<_>>(),
        )
        .map_err(|error| corrupt(CorruptContextError::checkpoints_encode(error)))?;
        truncated.config_json = serde_json::to_string(&descriptor)
            .map_err(|error| corrupt(CorruptContextError::descriptor_encode(error)))?;
        // Updates appended after the boundary were cut off with it.
        let mut restored = Self::from_record(&truncated)?;
        if let Some(system) = &mut restored.model_system {
            system.fork();
        }
        // A fork runs under a new run ID: its first snapshot is revision 1.
        restored.snapshot_revision = super::revision::SnapshotRevision::fresh();
        restored.cache_observation = None;
        // The source run's unproven batch is a mark about its own SDK session.
        restored.sdk_batch_return_unknown = None;
        restored.allowed_directories.rewrite_pending = true;
        restored.allowed_instructions.forget_history();
        restored.project_rule_injections.forget_history();
        // The seed keeps old history that may hold retired todo lists.
        restored.plan_notice = crate::conversation_plan::notice::PlanNotice::Pending;
        // A fork has a new plan: nothing of the source's count or starts is its own.
        restored.plan_reminder = Default::default();
        Ok(restored)
    }
}
