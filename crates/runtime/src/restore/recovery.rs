//! Conversation recovery is not tool replay. Keep the saved provider prefix intact
//! and append an outcome-unknown error for calls whose results could not be saved.
use super::{InterruptedToolCall, RestoredState, RunRestoreDescriptor};
use crate::cloud_exec::recovery::CloudNotice;
use providers::{ContentBlock, Message, Role};
use storage::RunContextRecord;
use storage::thread_index::SnapshotBundle;

pub(super) const UNRESOLVED_TOOL_CALLS_REASON: &str =
    "unresolved_tool_calls: inspect actual effects before starting a new run";

const OUTCOME_UNKNOWN_NOTICE: &str = "The execution result was not retained in the recoverable history, or execution was interrupted. \
    The operation may have partially or fully executed; neither success nor absence of effects is established. \
    Conversation history has been retained. The runtime has not replayed this operation or resumed its old shell jobs. \
    Continue responding to the user. If further work depends on this outcome, inspect the current state before deciding whether to retry; do not blindly repeat the operation.";

impl RestoredState {
    /// Only an explicit human Continue may abandon validated waits. Append
    /// results after the immutable sent prefix, without observing child output,
    /// consuming mailboxes, or redispatching any original tool.
    pub(crate) fn for_human_recovery_bundle(
        bundle: &SnapshotBundle,
    ) -> Result<Self, crate::RuntimeError> {
        let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&bundle.record.config_json)
            .map_err(|e| crate::quiesce::runtime::error(e.to_string()))?;
        if descriptor.recovery_waits.is_empty() {
            return Self::for_conversation_bundle(bundle);
        }
        super::validate_recovery_waits(&bundle.record, &descriptor.recovery_waits)?;
        let mut messages: Vec<Message> = serde_json::from_str(&bundle.record.messages_json)
            .map_err(|e| crate::quiesce::runtime::error(e.to_string()))?;
        let saved_len = messages.len();
        for wait in &descriptor.recovery_waits {
            messages.push(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: wait.tool_call_id.clone(),
                    content: vec![providers::ToolResultContent::Text {
                        text: if wait.continuation.payload.as_ref().is_some_and(|p| matches!(p.kind, crate::quiesce::WaitKind::Reply { .. })) { crate::meta::RETIRED_REPLY_WAIT.into() } else { "Wait aborted by explicit human Continue. The tool was not replayed and child output was not observed; unread messages and notices remain unread.".into() },
                    }],
                    is_error: true,
                }],
            });
        }
        descriptor.recovery_waits.clear();
        descriptor.recovery_boundary = None;
        let mut record = bundle.record.clone();
        record.messages_json =
            serde_json::to_string(&messages).expect("validated messages serialize");
        record.config_json =
            serde_json::to_string(&descriptor).expect("validated descriptor serializes");
        let mut restored = Self::for_conversation(&record)?;
        restored.attach_bundle(bundle);
        restored
            .provenance
            .generated_since(&restored.messages, saved_len);
        Ok(restored)
    }

    /// The bundle's body, provenance and revision all come from one read, so a
    /// later save is conditioned on exactly the snapshot this state was built from.
    pub(crate) fn from_bundle(bundle: &SnapshotBundle) -> Result<Self, crate::RuntimeError> {
        Self::from_recovery_bundle(bundle, &[])
    }

    /// [`Self::for_conversation`] over one bundle read; see [`Self::from_bundle`].
    pub(crate) fn for_conversation_bundle(
        bundle: &SnapshotBundle,
    ) -> Result<Self, crate::RuntimeError> {
        let mut restored = Self::for_conversation(&bundle.record)?;
        restored.attach_bundle(bundle);
        let saved_messages: Vec<serde_json::Value> =
            serde_json::from_str(&bundle.record.messages_json)
                .expect("conversation restore validated JSON");
        restored
            .provenance
            .generated_since(&restored.messages, saved_messages.len());
        Ok(restored)
    }

    pub(super) fn attach_bundle(&mut self, bundle: &SnapshotBundle) {
        let lifecycle_receipts = std::mem::take(&mut self.provenance.lifecycle_receipts);
        let joins = std::mem::take(&mut self.provenance.shutdown_dispatch_joins);
        self.provenance = super::provenance::ConversationProvenance::from_bundle(bundle);
        self.provenance.lifecycle_receipts = lifecycle_receipts;
        self.provenance.shutdown_dispatch_joins = joins;
        self.snapshot_revision = super::revision::SnapshotRevision::known(bundle.snapshot_revision);
    }

    /// Only chat entrances with freshly validated authority may use this path.
    /// Missing batches were omitted at checkpoint time: do not fabricate ToolUse
    /// arguments or orphan ToolResult blocks for them. Existing results (including
    /// cancellation errors) are immutable; report the uncertainty as new context.
    pub(crate) fn for_conversation(record: &RunContextRecord) -> Result<Self, crate::RuntimeError> {
        let descriptor: RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).map_err(|error| {
                crate::RuntimeError::RunRestoreFailed {
                    run_id: record.run_id.clone(),
                    reason: crate::RunRestoreFailure::from_descriptor_decode(error),
                }
            })?;
        let mut history_record = record.clone();
        let mut history_descriptor = descriptor.clone();
        history_descriptor.interrupted_tool_calls.clear();
        history_record.config_json =
            serde_json::to_string(&history_descriptor).expect("restore descriptor is serializable");
        let mut restored = Self::from_record(&history_record)?;
        for call in &descriptor.interrupted_tool_calls {
            if !descriptor.outcome_notices_persisted
                && (call.call_id == "unobserved-shell-jobs"
                    || !has_outcome_notice(&restored.messages, call))
            {
                restored.turn_completed = false;
                restored.saved_turn_completed = false;
                restored.messages.push(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: outcome_notice(call),
                    }],
                });
            }
        }
        Ok(restored)
    }

    /// Appends the recovery notices of interrupted cloud tool calls after everything already
    /// sent, each with its own provenance. The model is told before anything else happens.
    pub(crate) fn adopt_cloud_notices(&mut self, notices: &[CloudNotice]) {
        if notices.is_empty() {
            return;
        }
        let mut adopted = Vec::with_capacity(notices.len());
        for notice in notices {
            adopted.push((self.messages.len(), notice.notice_id.clone()));
            self.messages.push(Message {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: notice.text.clone(),
                }],
            });
        }
        self.provenance
            .cloud_recovery_notices(&self.messages, &adopted);
        self.turn_completed = false;
        self.saved_turn_completed = false;
    }
}

fn outcome_notice(call: &InterruptedToolCall) -> String {
    let identity = serde_json::json!({"call_id": call.call_id, "tool_name": call.tool_name});
    format!(
        "[Runtime tool error: ToolExecutionOutcomeUnknown]\n{identity}\n{OUTCOME_UNKNOWN_NOTICE}"
    )
}

fn has_outcome_notice(messages: &[Message], call: &InterruptedToolCall) -> bool {
    let notice = outcome_notice(call);
    messages.iter().any(|message| {
        message.role == Role::User
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text } if text == &notice))
    })
}

impl RunRestoreDescriptor {
    /// Records written before outcome recovery gave uncertainty precedence over
    /// authority-renewal reasons. Only current-authority, root chat restoration
    /// may reinterpret that marker. It must never revive disk execution authority
    /// or bypass consumed/unsupported records.
    pub(crate) fn conversation_descriptor(&self) -> Self {
        let mut descriptor = self.clone();
        if !self.interrupted_tool_calls.is_empty()
            && self.parent_run_id.is_none()
            && self.non_restorable_reason.as_deref() == Some(UNRESOLVED_TOOL_CALLS_REASON)
        {
            descriptor.restorable = false;
            descriptor.non_restorable_reason =
                Some(super::ROOT_CONTEXT_RENEWAL_REQUIRED_REASON.into());
        }
        descriptor.interrupted_tool_calls.clear();
        descriptor
    }
}
