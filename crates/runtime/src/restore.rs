//! 終端コンテキストの保存形式と保存境界。

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use event_bus::AgentRunPhase;
use serde::{Deserialize, Serialize};
use storage::{RunContextRecord, StorageError};

use crate::agent_loop::LoopState;
use crate::{ModelPreference, RunId};

pub(crate) mod waiting;
pub(crate) use waiting::validate_recovery_waits;
mod diagnostics;
mod escalation;
mod fork_seed;
mod image_targets;
mod legacy_team;
pub(crate) mod lifecycle;
pub(crate) mod provenance;
mod recovery;
pub(crate) mod revision;
mod sdk_unsent;
pub use diagnostics::RunRestoreDiagnostics;
pub use escalation::PendingEscalation;
pub(crate) use escalation::persist_escalation_seed;
pub use fork_seed::ChatForkSeed;
pub use image_targets::SavedImageTargetMarker;
pub(crate) use image_targets::SavedImageTargets;
pub use sdk_unsent::SdkUnsentFirst;
pub(crate) use sdk_unsent::holds_no_answer;

/// Proof that an adopted selection has not yet produced a provider input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputSelectionTransition {
    pub previous_preference: Option<ModelPreference>,
    pub prepared: bool,
}

pub(crate) struct RestoredState {
    pub(crate) saved_children: crate::runtime::saved_children::PreparedSavedChildren,
    pub(crate) model_system: Option<crate::FrozenModelSystem>,
    pub(crate) archive_cache_diagnostic: Option<crate::quiesce::ArchiveCacheDiagnostic>,
    pub(crate) input_selection_transition: Option<InputSelectionTransition>,
    pub(crate) recovery_waits: Vec<crate::quiesce::DurableWait>,
    pub(crate) mcp_snapshot: Option<tools::mcp::types::FrozenMcpSnapshot>,
    pub(crate) harness_notice_pending: bool,
    pub(crate) provenance: provenance::ConversationProvenance,
    /// Revision of the snapshot this state was read from, or last saved. A
    /// state built from a bare record has none and cannot be saved.
    pub(crate) snapshot_revision: revision::SnapshotRevision,
    /// Admission owns this reservation until registration commits consumption.
    pub(crate) admission_reservation: Option<crate::runtime::SnapshotReservation>,
    pub(crate) turn: Option<providers::RequestTurnContext>,
    pub(crate) messages: Vec<providers::Message>,
    pub(crate) continuity: crate::continuity::Continuity,
    pub(crate) pending_reference_id: Option<String>,
    pub(crate) boundary_pending: bool,
    pub(crate) checkpoints: Vec<crate::CompactionCheckpoint>,
    pub(crate) responses_replay: crate::ResponsesReplayState,
    pub(crate) trigger: Option<crate::mailbox::QueuedMessage>,
    pub(crate) turn_completed: bool,
    /// Whether the saved record proved its last turn complete. Unlike `turn_completed`, no
    /// scheduling override changes it.
    pub(crate) saved_turn_completed: bool,
    /// The run the saved record belongs to; a restore under another ID is a new run.
    pub(crate) saved_run_id: Option<String>,
    /// Only graph recovery can attest that the parent already saw this idle turn.
    pub(crate) idle_turn_observed: bool,
    /// Set for a finished SDK root run continued in place by a message of its user: what its
    /// loop takes to the host summary that starts the run's new SDK session.
    pub(crate) sdk_finished: Option<crate::sdk_finished::FinishedPlan>,
    /// Boxed so the restore continuations stay small.
    pub(crate) allowed_directories: Box<crate::allowed_directories::ToldDirectories>,
    pub(crate) allowed_instructions: Box<crate::allowed_instructions::AllowedInstructions>,
    pub(crate) project_rule_injections: crate::rules::ProjectRuleInjections,
    pub(crate) plan_notice: crate::conversation_plan::notice::PlanNotice,
    pub(crate) plan_reminder: crate::conversation_plan::reminder::PlanReminderState,
    /// Skills the run had handed its escalation reviewer; read again on restore.
    pub(crate) loaded_skills: Vec<crate::escalation_review::LoadedSkillRef>,
    pub(crate) tool_descriptions: Option<crate::tool_descriptions::FrozenToolDescriptions>,
    /// Prompt IDs of host inputs the saved messages hold. Unreadable lists
    /// restore as empty: they only drive delivery receipts.
    pub(crate) host_inputs: Vec<String>,
    /// The saved prompt-cache observation of this same run; none for a fork or a new run.
    pub(crate) cache_observation: Option<providers::cache_observation::CacheObservationSnapshot>,
    /// The run's saved reasoning pin, exactly as saved: only the pin store reads it.
    pub(crate) reasoning_pin: Option<providers::reasoning_pin::SavedReasoningPin>,
    /// The delegation targets the run is not offered, exactly as saved.
    pub(crate) image_targets: SavedImageTargets,
    /// This run's SDK session was never written to by anything before this restore: set only
    /// when the continuation gate proved the run's saved record of a refused first SDK request
    /// (see [`SdkUnsentFirst`]) and admission consumed it. Never saved, never carried by a fork,
    /// a new run or a restore at start.
    pub(crate) sdk_unsent_basis: bool,
    /// The saved cloud ledger; a loop takes it over only for the run it belongs to.
    pub(crate) cloud_interruptions: Option<crate::cloud_exec::CloudInterruptionLedger>,
    /// Who woke this restore, and the safe point its consumed restart intent proves for it, when
    /// both let a completed tool batch be summarized ([`crate::sdk_entry`]). Never saved.
    pub(crate) sdk_wake: crate::sdk_entry::Wake,
    pub(crate) sdk_safe_stop: Option<providers::sdk_boundary::StopPoint>,
    /// The saved mark of a batch summarized or restored without proof
    /// ([`RunRestoreDescriptor::sdk_batch_return_unknown`]).
    pub(crate) sdk_batch_return_unknown: Option<Vec<String>>,
    /// Whether the restart intent this restore consumed proves `ToolsApplied` for the snapshot
    /// restored (#2358). Without that proof a completed batch is marked. Never saved.
    pub(crate) sdk_stop_proven: bool,
    /// The saved non-human recovery allowance, used up (see
    /// [`RunRestoreDescriptor::sdk_unattended_boundary`]).
    pub(crate) sdk_unattended_boundary: bool,
    /// Whether what restores the run now was started by its user, so that a summary it brings
    /// neither needs nor uses the allowance. Never saved.
    pub(crate) sdk_user_origin: bool,
    /// The saved cause of the record's Error end, or of an earlier one its checkpoints carry.
    /// Only the run that owns the record takes it over ([`crate::end_cause::inherited`]).
    pub(crate) previous_end_cause: Option<crate::end_cause::SavedEndCause>,
}

/// What the saved raw history of a restored run says about offering it video reading. A run
/// that has no saved history yet is eligible.
pub(crate) fn video_history_of(
    state: Option<&RestoredState>,
) -> providers::message::video::HistoryVideo {
    state.map_or(providers::message::video::HistoryVideo::Eligible, |state| {
        providers::message::video::classify_history(&state.messages)
    })
}

impl RestoredState {
    pub(crate) fn attach_to(
        self,
        mut task: crate::agent_loop::RunTask,
    ) -> crate::agent_loop::RunTask {
        task.restored = Some(self);
        task
    }

    /// The saved markers of the delegation targets the run is not offered.
    pub(crate) fn saved_image_targets(&self) -> SavedImageTargets {
        self.image_targets.clone()
    }

    /// The run's saved reasoning pin record, as saved (see [`RestoredState::reasoning_pin`]).
    pub(crate) fn saved_reasoning_pin(
        &self,
    ) -> Option<providers::reasoning_pin::SavedReasoningPin> {
        self.reasoning_pin.clone()
    }

    pub(crate) fn from_record(record: &RunContextRecord) -> Result<Self, crate::RuntimeError> {
        Self::from_record_inner(record, false)
    }

    fn from_record_inner(
        record: &RunContextRecord,
        tools_waiting: bool,
    ) -> Result<Self, crate::RuntimeError> {
        let fail = |cause: crate::CorruptContextError| crate::RuntimeError::RunRestoreFailed {
            run_id: record.run_id.clone(),
            reason: crate::RunRestoreFailure::CorruptContext(cause),
        };
        let messages: Vec<providers::Message> = serde_json::from_str(&record.messages_json)
            .map_err(|error| fail(crate::CorruptContextError::messages_json(error)))?;
        let checkpoints: Vec<crate::CompactionCheckpoint> =
            serde_json::from_str(&record.checkpoints_json)
                .map_err(|error| fail(crate::CorruptContextError::checkpoints_json(error)))?;
        if messages.is_empty()
            || (!tools_waiting && safe_context_end(&messages) != messages.len())
            || checkpoints.iter().any(|checkpoint| {
                checkpoint.range.0 >= checkpoint.range.1 || checkpoint.range.1 > messages.len()
            })
        {
            return Err(fail(crate::CorruptContextError::context_range()));
        }
        let descriptor: RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).map_err(|error| {
                crate::RuntimeError::RunRestoreFailed {
                    run_id: record.run_id.clone(),
                    reason: crate::RunRestoreFailure::from_descriptor_decode(error),
                }
            })?;
        if let Some(snapshot) = &descriptor.model_system {
            snapshot
                .validate(&messages)
                .map_err(|reason| fail(crate::CorruptContextError::model_system(reason)))?;
        }
        if let Some(snapshot) = &descriptor.tool_descriptions {
            snapshot
                .validate()
                .map_err(|_| fail(crate::CorruptContextError::tool_descriptions()))?;
        }
        if !tools_waiting && !descriptor.recovery_waits.is_empty() {
            return Err(fail(crate::CorruptContextError::wait_loader_required()));
        }
        let responses_replay = descriptor.responses_replay.clone().unwrap_or_default();
        responses_replay
            .validate(&messages, &checkpoints)
            .map_err(|reason| fail(crate::CorruptContextError::responses_replay(reason)))?;
        if descriptor.has_uncertain_effects() {
            return Err(crate::RuntimeError::RunRestoreFailed {
                run_id: record.run_id.clone(),
                reason: crate::RunRestoreFailure::UnsupportedConfig(
                    recovery::UNRESOLVED_TOOL_CALLS_REASON.into(),
                ),
            });
        }
        let turn_completed = (descriptor.completed_turn_end == Some(messages.len())
            || record.terminal_phase == "Done")
            && messages.last().is_some_and(|message| {
                message.role == providers::Role::Assistant
                    && !message
                        .content
                        .iter()
                        .any(|block| matches!(block, providers::ContentBlock::ToolUse { .. }))
            });
        Ok(Self {
            saved_children: Default::default(),
            model_system: descriptor.model_system,
            archive_cache_diagnostic: None,
            input_selection_transition: descriptor.input_selection_transition,
            recovery_waits: descriptor.recovery_waits,
            tool_descriptions: descriptor.tool_descriptions,
            mcp_snapshot: descriptor.mcp_snapshot,
            harness_notice_pending: descriptor.harness_notice_pending,
            provenance: provenance::ConversationProvenance::unknown().with_lifecycle_receipts(
                descriptor.lifecycle_receipts,
                descriptor.shutdown_dispatch_joins,
            ),
            snapshot_revision: revision::SnapshotRevision::unknown(),
            admission_reservation: None,
            turn: descriptor.turn,
            continuity: descriptor.continuity,
            pending_reference_id: descriptor.pending_reference_id,
            boundary_pending: descriptor.boundary_pending,
            messages,
            checkpoints,
            responses_replay,
            trigger: None,
            turn_completed,
            saved_turn_completed: turn_completed,
            saved_run_id: Some(record.run_id.clone()),
            idle_turn_observed: false,
            sdk_finished: None,
            allowed_directories: Box::new(descriptor.allowed_directories),
            allowed_instructions: Box::new(descriptor.allowed_instructions),
            project_rule_injections: descriptor.project_rule_injections,
            plan_notice: descriptor.plan_notice,
            plan_reminder: descriptor.plan_reminder,
            loaded_skills: descriptor.loaded_skills,
            host_inputs: serde_json::from_str(&record.host_inputs_json).unwrap_or_default(),
            cache_observation: descriptor.cache_observation,
            reasoning_pin: descriptor.reasoning_pin,
            image_targets: SavedImageTargets {
                multimodal_looker: descriptor.hides_multimodal_looker,
                worker_visual: descriptor.hides_worker_visual,
            },
            sdk_unsent_basis: false,
            cloud_interruptions: descriptor.cloud_interruptions,
            sdk_wake: Default::default(),
            sdk_safe_stop: None,
            sdk_batch_return_unknown: descriptor.sdk_batch_return_unknown,
            sdk_stop_proven: false,
            sdk_unattended_boundary: descriptor.sdk_unattended_boundary,
            sdk_user_origin: false,
            previous_end_cause: descriptor
                .end_cause
                .map(|cause| crate::end_cause::SavedEndCause {
                    owner: record.run_id.clone(),
                    cause,
                }),
        })
    }
}

/// Legacy snapshots with this exact sole reason may reuse history after all
/// current non-owner guards pass. New snapshots never produce this marker.
pub(crate) const OWNERSHIP_ONLY_UNRESTORABLE_REASON: &str = "復元対象外の実行状態: ownership";

pub(crate) const ROOT_CONTEXT_RENEWAL_REQUIRED_REASON: &str =
    "current_root_context_authority_required";

/// Calls with uncertain effects or in an incomplete batch. Inputs are excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptedToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub result_observed: bool,
    /// Based on the tool's registered permissions at dispatch; unknown/meta writes fail closed.
    pub may_have_side_effects: bool,
}

/// 非直列化の実行権限を含まない復元用設定。拒否理由も snapshot に残す。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct RunRestoreDescriptor {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::prompt::model_preset::deserialize_present"
    )]
    pub model_system: Option<crate::FrozenModelSystem>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::tool_descriptions::deserialize_present"
    )]
    pub tool_descriptions: Option<crate::tool_descriptions::FrozenToolDescriptions>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_waits: Vec<crate::quiesce::DurableWait>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_boundary: Option<crate::checkpoint::CheckpointBoundary>,
    /// Frozen definitions/order/bindings/permission class, never live sessions or secrets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_snapshot: Option<tools::mcp::types::FrozenMcpSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_replay: Option<crate::ResponsesReplayState>,
    /// Identifies one unregistered chat attempt for conditional consumption release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) admission_reservation_id: Option<String>,
    /// Conversation identity only; legacy snapshots did not record it.
    #[serde(default)]
    pub thread_id: Option<String>,
    /// Comparison material only; a snapshot never grants Setup authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_binding: Option<uuid::Uuid>,
    /// Comparison material only; a snapshot never grants Discord intake authority. A value of
    /// an earlier layout reads as the legacy generation, which no host issues.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "config::deserialize_saved_intake"
    )]
    pub discord_intake: Option<config::IntakeGeneration>,
    /// Comparison material only; a snapshot never grants GitHub intake authority. A value
    /// that does not read fails the decode of this record alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_intake: Option<config::GithubGeneration>,
    #[serde(default)]
    pub lane_scope: Option<event_bus::LaneScope>,
    #[serde(default)]
    pub spawn_credits: crate::budget_tracker::SpawnCredits,
    /// Recovery marker only, never Lane progress or user authority.
    #[serde(default)]
    pub harness_notice_pending: bool,
    /// Explicit input provenance, never reconstructed by counting canonical history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<providers::RequestTurnContext>,
    /// Fixed-size prompt-cache observation (fingerprints and pending boundary evidence) saved
    /// with the context it describes. A damaged value restores as unusable, never as an error.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "providers::cache_observation::deserialize_lenient"
    )]
    pub cache_observation: Option<providers::cache_observation::CacheObservationSnapshot>,
    /// The reasoning controls the run was first sent with (Claude API-key backend), as one
    /// opaque record. Only an absent field is `None`: a `null` or damaged record is kept and
    /// written back as it is, never read here, and never stops the run from being restored.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "providers::reasoning_pin::deserialize_present"
    )]
    pub reasoning_pin: Option<providers::reasoning_pin::SavedReasoningPin>,
    /// Present when the run is not offered `multimodal_looker` (issue #1956). Only an absent
    /// field means it is offered; see [`SavedImageTargetMarker`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "image_targets::deserialize_present"
    )]
    pub hides_multimodal_looker: Option<SavedImageTargetMarker>,
    /// The same for the `visual` category of `worker`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "image_targets::deserialize_present"
    )]
    pub hides_worker_visual: Option<SavedImageTargetMarker>,
    /// The Error end of a run whose reasoning effort was refused before anything was sent to its
    /// SDK session. An unreadable record reads as none; the field is consumed by the admission of
    /// the continuation it allows.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sdk_unsent::deserialize_lenient"
    )]
    pub sdk_unsent_first: Option<SdkUnsentFirst>,
    /// The storage failure that ended the run with Error, kept by the checkpoints of the same
    /// run until it ends again. An unreadable value reads as none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::end_cause::lenient"
    )]
    pub(crate) end_cause: Option<crate::end_cause::EndCause>,
    #[serde(default)]
    pub boundary_pending: bool,
    #[serde(default)]
    pub continuity: crate::continuity::Continuity,
    #[serde(default)]
    pub pending_reference_id: Option<String>,
    pub role: String,
    pub name: Option<String>,
    pub parent_run_id: Option<RunId>,
    pub interactive: bool,
    pub keep_alive: bool,
    /// Review eligibility evidence only; does not restore execution authority.
    #[serde(default)]
    pub implementation_worker: bool,
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_basis: Option<crate::ReviewBasis>,
    /// The mode a Planner was created in. Only restore reads it, and only to pick the run's
    /// authority ceiling; a record without it is a Planner created before the mode existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub planner_scratch: bool,
    pub load_skills: Vec<String>,
    pub model_preference: Option<ModelPreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_selection_transition: Option<InputSelectionTransition>,
    pub restorable: bool,
    pub non_restorable_reason: Option<String>,
    #[serde(default)]
    pub interrupted_tool_calls: Vec<InterruptedToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lifecycle_receipts: Vec<lifecycle::LifecycleReceipt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) shutdown_dispatch_joins: Vec<lifecycle::ShutdownDispatchJoin>,
    /// These calls' recovery notices are already in this snapshot's history.
    /// Fresh execution snapshots reset this: synthetic shell IDs can recur.
    #[serde(default)]
    pub(crate) outcome_notices_persisted: bool,
    #[serde(default)]
    pub durable_task_id: Option<String>,
    /// Model identity at the last snapshot, for inspection only; restore never routes by it.
    #[serde(default)]
    pub selected_model: Option<String>,
    /// Tool definitions visible to the model at the last snapshot, for inspection only.
    #[serde(default)]
    pub tool_names: Vec<String>,
    /// Project the run worked in; a restored run continues there. Older records omit it.
    #[serde(default)]
    pub project_root: Option<std::path::PathBuf>,
    /// A memo-only child whose provider has not started. Contains no authority.
    #[serde(default)]
    pub pending_escalation: Option<PendingEscalation>,
    /// Raw history boundary of a normal final response; Length/ContentFilter are unfinished.
    #[serde(default)]
    pub completed_turn_end: Option<usize>,
    /// A host summary that the run's user did not start (ADR 0048) has continued this run, and
    /// no proven completed turn or new input of its user has restored the allowance since. A
    /// record without it holds none used, which does not prove that none was.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sdk_unattended_boundary: bool,
    /// The calls of a tool batch a host summary continued, or a restore of the same run carried
    /// on (#2358), without proof that its results never reached the old SDK session (ADR 0048,
    /// case (2)). Held while that batch is still the last step of the saved history, so that a
    /// restart activation never summarizes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_batch_return_unknown: Option<Vec<String>>,
    /// Role chain pins at the last snapshot; restore seeds them back (ADR 0030).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_pins: Vec<crate::RoutePinRecord>,
    /// Allowed directories last told to the run (ADR 0032); restore appends only changes.
    #[serde(
        default,
        skip_serializing_if = "crate::allowed_directories::ToldDirectories::is_unused"
    )]
    pub allowed_directories: crate::allowed_directories::ToldDirectories,
    /// Allowed-directory rules and skills the run has read (ADR 0032); never re-appended.
    #[serde(
        default,
        skip_serializing_if = "crate::allowed_instructions::AllowedInstructions::is_empty"
    )]
    pub allowed_instructions: crate::allowed_instructions::AllowedInstructions,
    #[serde(
        default,
        skip_serializing_if = "crate::rules::ProjectRuleInjections::is_empty"
    )]
    pub(crate) project_rule_injections: crate::rules::ProjectRuleInjections,
    /// Whether the one-time plan notice is still owed. A record saved before the
    /// plan tools replaced the retired todo tool lacks it and owes the notice.
    #[serde(default = "crate::conversation_plan::notice::PlanNotice::pending")]
    pub plan_notice: crate::conversation_plan::notice::PlanNotice,
    /// The plan reminder's counters. A record without them starts measuring when restored.
    #[serde(
        default,
        skip_serializing_if = "crate::conversation_plan::reminder::PlanReminderState::is_unused"
    )]
    pub(crate) plan_reminder: crate::conversation_plan::reminder::PlanReminderState,
    /// Skills handed to the escalation reviewer; restore reads them again by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_skills: Vec<crate::escalation_review::LoadedSkillRef>,
    /// The ids of a cloud run's tool calls (ADR 0056 §10). A local run has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_interruptions: Option<crate::cloud_exec::CloudInterruptionLedger>,
}

impl RunRestoreDescriptor {
    pub(crate) fn prepared_prompt_member(&self) -> Option<routing::MemberKey> {
        self.model_system
            .as_ref()
            .and_then(crate::FrozenModelSystem::prepared_member)
    }

    pub(crate) fn has_uncertain_effects(&self) -> bool {
        self.interrupted_tool_calls
            .iter()
            .any(|call| call.may_have_side_effects)
    }

    /// Whether a GitHub intake marker stands beside another dedicated purpose's. No run
    /// saves that, so such a record is refused whatever authority is presented.
    pub(crate) fn mixes_dedicated_markers(&self) -> bool {
        self.github_intake.is_some()
            && (self.setup_binding.is_some() || self.discord_intake.is_some())
    }

    /// ownership のみが復元不可の理由である記録かを返す。
    ///
    /// ownership は復元しない。未確定の副作用があっても、現在の権限で
    /// history のみ再利用し、既存の outcome-unknown 通知を追記できる。
    /// ツールの再実行や disk execution の復元を許可する条件ではない。
    pub(crate) fn renewable_ownership_only(&self) -> bool {
        self.non_restorable_reason.as_deref() == Some(OWNERSHIP_ONLY_UNRESTORABLE_REASON)
    }

    pub(crate) fn renewable_root_context(&self) -> bool {
        !self.has_uncertain_effects()
            && self.parent_run_id.is_none()
            && self.non_restorable_reason.as_deref() == Some(ROOT_CONTEXT_RENEWAL_REQUIRED_REASON)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SnapshotError {
    #[error("durable resume intent cannot be persisted: {0}")]
    ResumeIntent(String),
    /// The snapshot, with its host input receipts, is committed and notified; only the
    /// intent write that follows failed. Reads the same as [`Self::ResumeIntent`].
    #[error("durable resume intent cannot be persisted: {cause}")]
    IntentAfterCommit {
        cause: crate::quiesce::AdmissionError,
    },
    #[error("invalid replay snapshot: {0}")]
    Replay(String),
    #[error("unobserved shell effects require a durable checkpoint; resources retained")]
    UnrecordedShellEffects,
    #[error("assistant reference cannot be persisted: {0}")]
    AssistantReference(#[source] Box<crate::RuntimeError>),
    #[error("復元コンテキストを直列化できません: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("復元コンテキストを保存できません: {0}")]
    Storage(#[from] StorageError),
    #[error("保存済みスナップショットの revision が不明なため上書きできません")]
    RevisionUnknown,
    #[error("保存時刻を取得できません: {0}")]
    Clock(#[from] std::time::SystemTimeError),
    #[error("保存時刻が範囲外です: {0}")]
    Timestamp(#[from] std::num::TryFromIntError),
    #[error(transparent)]
    ThreadDeleted(#[from] crate::thread_retention::ThreadDeleted),
}

/// Persist only at a completed tool round; a failed write leaves the last snapshot intact.
pub(crate) fn persist_checkpoint(
    state: &LoopState,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    let end = safe_context_end(&state.context.messages);
    if end == 0 || end != state.context.messages.len() {
        return Ok(crate::checkpoint::SnapshotReference::none(
            crate::checkpoint::SnapshotNoneReason::Skipped,
        ));
    }
    write_snapshot(state, "Checkpoint", end)
}

/// The only persistence entrance allowed to retain an unfinished tool batch.
pub(crate) fn persist_tools_waiting(
    state: &LoopState,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    if state
        .shared
        .executor
        .has_running_shell_jobs(&state.task.run_id.to_string())
        || state.has_unstaged_shell_results()
        || state.run_js_unconfirmed_detail().is_some()
    {
        return Err(SnapshotError::UnrecordedShellEffects);
    }
    if !lifecycle::uncertain_calls(
        &state.context.messages,
        &state.context.provenance.lifecycle_receipts,
        &state.context.provenance.shutdown_dispatch_joins,
        state.cloud_call_ids().as_ref(),
    )
    .is_empty()
    {
        return Err(SnapshotError::ResumeIntent(
            "unconfirmed completed tool result".into(),
        ));
    }
    waiting::validate_wait_messages(
        state.task.run_id,
        &state.context.messages,
        &state.recovery_waits,
    )
    .map_err(SnapshotError::ResumeIntent)?;
    if state.recovery_waits.is_empty() {
        return Err(SnapshotError::ResumeIntent("empty ToolsWaiting".into()));
    }
    write_snapshot(state, "Checkpoint", state.context.messages.len())
}

pub(crate) fn persist_prepared_context(
    state: &LoopState,
    context: &crate::AgentContext,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    let end = safe_context_end(&context.messages);
    write_snapshot_with_context(state, context, "Checkpoint", end, &[], None)
}

/// [`persist_prepared_context`] for an idle compaction: the writer commits only if `gate`
/// still permits it at the last step.
pub(crate) fn persist_prepared_context_gated(
    state: &LoopState,
    context: &crate::AgentContext,
    gate: Arc<dyn storage::thread_index::SnapshotCommitGate>,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    let end = safe_context_end(&context.messages);
    write_snapshot_gated(state, context, "Checkpoint", end, &[], None, Some(gate))
}

/// Record uncertain tool effects before dispatch. A failed write must prevent dispatch.
/// Recovery never repeats an incomplete batch. Current-authority chat entrances
/// retain history and report missing outcomes as errors on the next turn.
pub(crate) fn persist_tool_intent(
    state: &LoopState,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    if let Some(cause) = state.intent_activity_failed.get() {
        return Err(SnapshotError::ResumeIntent(cause.text.clone()));
    }
    let end = safe_context_end(&state.context.messages);
    if end == 0 || end == state.context.messages.len() {
        return Ok(crate::checkpoint::SnapshotReference::none(
            crate::checkpoint::SnapshotNoneReason::Skipped,
        ));
    }
    write_snapshot(state, "Checkpoint", end)
}

/// `dropped` are host inputs the run never read. The snapshot delivers the
/// appended inputs it holds; the rest become unknown in the same transaction.
pub(crate) fn persist_terminal_snapshot(
    state: &LoopState,
    dropped: &[String],
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    let phase = match state.run_state.phase() {
        AgentRunPhase::Done => "Done",
        AgentRunPhase::Error => "Error",
        AgentRunPhase::Stopped => "Stopped",
        AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting => {
            return Ok(crate::checkpoint::SnapshotReference::none(
                crate::checkpoint::SnapshotNoneReason::Skipped,
            ));
        }
    };
    let end = safe_context_end(&state.context.messages);
    if end == 0 {
        return Ok(crate::checkpoint::SnapshotReference::none(
            crate::checkpoint::SnapshotNoneReason::Skipped,
        ));
    }
    let settled = state.terminal_host_inputs(dropped, Some(end), "outside_terminal_snapshot");
    write_snapshot_with_context(state, &state.context, phase, end, &settled, None)
}

/// Whether saving `messages` redacts a credential, or cannot tell. The SDK's transcript copy
/// holds the same conversation before that redaction, so a run whose saved history was redacted
/// no longer matches its copy and keeps none.
pub(crate) fn saved_history_is_redacted(messages: &[providers::Message]) -> bool {
    serde_json::to_value(messages).map_or(true, |mut value| {
        secret_guard::SecretRedactor::from_env().redact_json(&mut value) > 0
    })
}

/// Non-system message count. Host follow-ups may refresh system messages,
/// so fork boundaries count only the append-only conversation.
pub(crate) fn conversation_len(messages: &[providers::Message]) -> usize {
    messages
        .iter()
        .filter(|message| message.role != providers::Role::System)
        .count()
}

/// Raw index just past the `len`-th non-system message, if the history has that many.
pub(crate) fn conversation_end(messages: &[providers::Message], len: usize) -> Option<usize> {
    if len == 0 {
        return Some(0);
    }
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role != providers::Role::System)
        .nth(len - 1)
        .map(|(index, _)| index + 1)
}

/// A pending batch is omitted as a whole, so restored history never asks a provider
/// to accept tool calls whose results were lost when the run was interrupted.
pub(crate) fn safe_context_end(messages: &[providers::Message]) -> usize {
    let mut pending = std::collections::HashSet::new();
    let mut end = 0;
    for (index, message) in messages.iter().enumerate() {
        for block in &message.content {
            match block {
                providers::ContentBlock::ToolUse { id, .. } => {
                    pending.insert(id.as_str());
                }
                providers::ContentBlock::ToolResult { tool_call_id, .. } => {
                    pending.remove(tool_call_id.as_str());
                }
                _ => {}
            }
        }
        if pending.is_empty() {
            end = index + 1;
        }
    }
    end
}

pub(crate) fn persist_lane_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    claim: &storage::lane_delivery::LaneDeliveryClaim,
    now: i64,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_with_context(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::Outbox((
            &crate::lane_delivery::outbox::DeliveryClaim::Lane(claim.clone()),
            now,
            None,
        ))),
    )
}

pub(crate) fn persist_pr_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    claim: &storage::pull_request_auto_fix::PrDeliveryClaim,
    now: i64,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_with_context(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::Outbox((
            &crate::lane_delivery::outbox::DeliveryClaim::PullRequest(claim.clone()),
            now,
            None,
        ))),
    )
}

pub(crate) fn persist_federation_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    claim: &storage::federation_link::FederationDeliveryClaim,
    now: i64,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_with_context(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::Outbox((
            &crate::lane_delivery::outbox::DeliveryClaim::Federation(claim.clone()),
            now,
            None,
        ))),
    )
}

pub(crate) fn persist_discord_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    claim: &storage::discord_notice::DiscordNoticeClaim,
    outcomes: &[storage::discord_candidate::DiscordPendingOutcome],
    now: i64,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_gated(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::Discord(claim, outcomes, now)),
        None,
    )
}

pub(crate) fn persist_github_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    claim: &storage::github_notice::GithubNoticeClaim,
    now: i64,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_gated(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::Github(claim, now)),
        None,
    )
}

pub(crate) fn persist_discord_candidate_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    candidate_id: &str,
    core_epoch: &str,
    now: i64,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_gated(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::Candidate(candidate_id, core_epoch, now)),
        None,
    )
}

pub(crate) fn persist_github_candidate_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    accept: &storage::github_candidate::GithubCandidateAccept,
    now: i64,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_gated(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::GithubCandidate(accept, now)),
        None,
    )
}

pub(crate) fn persist_reminder_delivery(
    state: &LoopState,
    context: &crate::AgentContext,
    claim: &storage::reminders::ReminderClaim,
    now: i64,
    archive: storage::reminders::ReminderArchiveFence,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_with_context(
        state,
        context,
        "Checkpoint",
        context.messages.len(),
        &[],
        Some(Adoption::Outbox((
            &crate::lane_delivery::outbox::DeliveryClaim::Reminder(claim.clone()),
            now,
            Some(archive),
        ))),
    )
}

fn write_snapshot(
    state: &LoopState,
    terminal_phase: &str,
    end: usize,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_with_context(state, &state.context, terminal_phase, end, &[], None)
}

/// What a snapshot commits together with its receipts: an outbox source's claim (lane, pull
/// request, reminder) or a batch of Discord or GitHub notices.
enum Adoption<'a> {
    Outbox(
        (
            &'a crate::lane_delivery::outbox::DeliveryClaim,
            i64,
            Option<storage::reminders::ReminderArchiveFence>,
        ),
    ),
    Discord(
        &'a storage::discord_notice::DiscordNoticeClaim,
        &'a [storage::discord_candidate::DiscordPendingOutcome],
        i64,
    ),
    Github(&'a storage::github_notice::GithubNoticeClaim, i64),
    /// A GitHub candidate the lead takes for the first time.
    GithubCandidate(&'a storage::github_candidate::GithubCandidateAccept, i64),
    /// A Discord candidate the lead takes: its id, the core that reserved it and the time.
    Candidate(&'a str, &'a str, i64),
}

/// Every snapshot delivers the tracked host inputs it holds for the first time;
/// `settled` adds the final receipt changes of a terminal snapshot.
fn write_snapshot_with_context(
    state: &LoopState,
    context: &crate::AgentContext,
    terminal_phase: &str,
    end: usize,
    settled: &[storage::HostInputTransition],
    adoption: Option<Adoption<'_>>,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    write_snapshot_gated(state, context, terminal_phase, end, settled, adoption, None)
}

/// Whether the history ends in the run's own successful `finish`, called after what its latest
/// checkpoint covers.
fn finished_since_summary(context: &crate::AgentContext, terminal_phase: &str) -> bool {
    use crate::sdk_finished::{finish_batch, prove_finish_end};
    context.latest_checkpoint().is_some_and(|checkpoint| {
        prove_finish_end(&context.messages, terminal_phase).is_some()
            && finish_batch(&context.messages)
                .is_some_and(|batch| batch.batch_at >= checkpoint.range.1)
    })
}

/// The mark of a batch continued without proof, as a snapshot of `saved` holds it: only while
/// that batch is still the last step of it.
fn kept_unproven_batch(
    mark: Option<&[String]>,
    saved: &[providers::Message],
) -> Option<Vec<String>> {
    mark.filter(|calls| crate::sdk_boundary::last_batch_calls(saved).as_deref() == Some(*calls))
        .map(<[String]>::to_vec)
}

/// [`write_snapshot_with_context`] whose writer asks `gate` right before the last durable
/// step. A refusal leaves the stored snapshot untouched.
fn write_snapshot_gated(
    state: &LoopState,
    context: &crate::AgentContext,
    terminal_phase: &str,
    end: usize,
    settled: &[storage::HostInputTransition],
    adoption: Option<Adoption<'_>>,
    gate: Option<Arc<dyn storage::thread_index::SnapshotCommitGate>>,
) -> Result<crate::checkpoint::SnapshotReference, SnapshotError> {
    context
        .responses_replay
        .validate(&context.messages, context.checkpoints())
        .map_err(SnapshotError::Replay)?;
    if let Some(system) = &context.model_system {
        system
            .validate(&context.messages)
            .map_err(|error| SnapshotError::Replay(error.into()))?;
    }
    if end > context.messages.len() {
        return Err(SnapshotError::Replay("saved end outside history".into()));
    }
    lifecycle::ensure_latest_batch_visible(context, end)?;
    let Some(runtime) = state.runtime() else {
        return Ok(crate::checkpoint::SnapshotReference::none(
            crate::checkpoint::SnapshotNoneReason::NoRunStore,
        ));
    };
    let Some(store) = runtime.shared.run_store.get() else {
        return Ok(crate::checkpoint::SnapshotReference::none(
            crate::checkpoint::SnapshotNoneReason::NoRunStore,
        ));
    };
    let config = state.run_config();
    let mut unsupported = Vec::new();
    for (present, field) in [
        (config.memory.is_some(), "memory"),
        (config.learning_internal, "learning_internal"),
        (
            config.purpose != crate::RunPurpose::General,
            "learning_purpose",
        ),
    ] {
        if present {
            unsupported.push(field);
        }
    }
    let mut interrupted_tool_calls = interrupted_tool_calls(&context.messages[end..]);
    for call in lifecycle::uncertain_calls(
        &context.messages[..end],
        &context.provenance.lifecycle_receipts,
        &context.provenance.shutdown_dispatch_joins,
        state.cloud_call_ids().as_ref(),
    ) {
        if !interrupted_tool_calls
            .iter()
            .any(|pending| pending.call_id == call.call_id)
        {
            interrupted_tool_calls.push(call);
        }
    }
    if state
        .shared
        .executor
        .has_unobserved_shell_jobs(&state.caller_run_id().to_string())
    {
        interrupted_tool_calls.push(InterruptedToolCall {
            call_id: "unobserved-shell-jobs".into(),
            tool_name: "shell".into(),
            result_observed: false,
            may_have_side_effects: true,
        });
    }
    for call in &mut interrupted_tool_calls {
        call.may_have_side_effects =
            tool_may_have_side_effects(&state.shared.executor, &call.tool_name);
    }
    // Tool uncertainty is diagnostic history, not an execution configuration.
    // Preserve the independent authority-renewal reason even for interrupted runs.
    let non_restorable_reason = if config.purpose.setup_binding().is_some() {
        Some(crate::setup::RENEWAL_REQUIRED.into())
    } else if config.purpose.discord_intake().is_some() {
        Some(crate::discord_intake::RENEWAL_REQUIRED.into())
    } else if config.purpose.github_intake().is_some() {
        Some(crate::github_intake::RENEWAL_REQUIRED.into())
    } else if state.task.parent.is_none() && unsupported.as_slice() == ["memory"] {
        Some(ROOT_CONTEXT_RENEWAL_REQUIRED_REASON.into())
    } else {
        match unsupported.as_slice() {
            [] => None,
            _ => Some(format!("復元対象外の実行状態: {}", unsupported.join(", "))),
        }
    };
    let (lifecycle_receipts, shutdown_dispatch_joins) = lifecycle::recoverable_receipts(
        &context.messages[..end],
        &context.provenance.lifecycle_receipts,
        &context.provenance.shutdown_dispatch_joins,
    );
    let descriptor = RunRestoreDescriptor {
        model_system: context.model_system.clone(),
        recovery_waits: if terminal_phase == "Checkpoint" && end == context.messages.len() {
            state.recovery_waits.clone()
        } else {
            Vec::new()
        },
        recovery_boundary: (terminal_phase == "Checkpoint"
            && end == context.messages.len()
            && !state.recovery_waits.is_empty())
        .then_some(crate::checkpoint::CheckpointBoundary::ToolsWaiting),
        tool_descriptions: state.tool_descriptions.clone(),
        mcp_snapshot: state.frozen_mcp_snapshot().cloned(),
        responses_replay: Some(context.responses_replay.for_saved_end(end)),
        admission_reservation_id: None,
        thread_id: state.thread_id.clone(),
        setup_binding: config.purpose.setup_binding(),
        discord_intake: config.purpose.discord_intake(),
        github_intake: config.purpose.github_intake(),
        lane_scope: config.lane_scope,
        spawn_credits: state.budget.spawn_credits.clone(),
        harness_notice_pending: context.harness_notice_pending,
        turn: Some(state.turn.clone()),
        boundary_pending: state.boundary_pending,
        continuity: state.continuity.clone(),
        pending_reference_id: runtime
            .persist_pending_reference(state.caller_run_id())
            .map_err(|error| SnapshotError::AssistantReference(Box::new(error)))?
            .map(|pending| pending.reference_id),
        role: state.run_role().name().to_string(),
        name: config.name.clone(),
        parent_run_id: state.task.parent,
        interactive: config.interactive,
        keep_alive: config.keep_alive,
        implementation_worker: crate::runtime::output::is_implementation_worker(
            state.run_role(),
            config.purpose,
            config.conversation,
            config.category.as_deref(),
        ),
        category: config.category.clone(),
        review_basis: config.review_basis.clone(),
        planner_scratch: config.planner_scratch,
        load_skills: config.load_skills.clone(),
        model_preference: state.channels.model_preference_rx.borrow().clone(),
        input_selection_transition: state.input_selection_transition.clone(),
        restorable: non_restorable_reason.is_none(),
        non_restorable_reason,
        interrupted_tool_calls,
        lifecycle_receipts,
        shutdown_dispatch_joins,
        outcome_notices_persisted: false,
        durable_task_id: config.task_id.clone(),
        selected_model: Some(crate::compaction::selected_model(state)),
        tool_names: state
            .tool_specs
            .iter()
            .map(|spec| spec.name.clone())
            .collect(),
        project_root: state
            .mcp_project_root()
            .or_else(|| config.project_root.clone()),
        pending_escalation: None,
        completed_turn_end: state
            .completed_turn_end
            .filter(|completed| *completed == end),
        // A `finish` records no completed turn, so its own proof restores the allowance here.
        sdk_unattended_boundary: state.sdk_unattended_boundary
            && !(end == context.messages.len() && finished_since_summary(context, terminal_phase)),
        sdk_batch_return_unknown: kept_unproven_batch(
            state.sdk_batch_return_unknown.as_deref(),
            &context.messages[..end],
        ),
        route_pins: {
            // Whatever model is current now, it saves what the run itself knows.
            state.sync_first_sdk_ends();
            state
                .shared
                .model
                .route_pins(&state.caller_run_id().to_string())
        },
        allowed_directories: state.told_directories.clone(),
        allowed_instructions: state.allowed_instructions.clone(),
        project_rule_injections: state.project_rule_injections.clone(),
        plan_notice: state.plan_notice,
        plan_reminder: state.plan_reminder.clone(),
        loaded_skills: state.review_skill_refs(),
        cloud_interruptions: state
            .cloud_interruptions
            .as_ref()
            .and_then(|ledger| ledger.ledger(&state.task.run_id.to_string())),
        cache_observation: Some(if end == context.messages.len() {
            state
                .cache_candidate
                .clone()
                .unwrap_or_else(|| state.cache_observation.snapshot())
        } else {
            providers::cache_observation::CacheObservationSnapshot::unusable()
        }),
        reasoning_pin: state
            .shared
            .model
            .reasoning_pins()
            .and_then(|pins| pins.snapshot(&state.caller_run_id().to_string())),
        hides_multimodal_looker: state.image_targets.multimodal_looker.clone(),
        hides_worker_visual: state.image_targets.worker_visual.clone(),
        // Only the Error end of the run's own refusal, with the history the refusal left whole.
        sdk_unsent_first: (state.unsent_first_pending
            && terminal_phase == "Error"
            && end == context.messages.len())
        .then(|| SdkUnsentFirst::of(&state.caller_run_id().to_string(), &context.messages[..end]))
        .flatten(),
        end_cause: state.end_cause_for(terminal_phase),
    };
    let host_inputs = state.host_inputs().snapshot(end);
    let record = RunContextRecord {
        run_id: state.caller_run_id().to_string(),
        role: descriptor.role.clone(),
        name: descriptor
            .name
            .clone()
            .unwrap_or_else(|| descriptor.role.clone()),
        parent_run_id: descriptor.parent_run_id.map(|id| id.to_string()),
        config_json: serde_json::to_string(&descriptor)?,
        messages_json: serde_json::to_string(&context.messages[..end])?,
        checkpoints_json: serde_json::to_string(
            &context
                .checkpoints()
                .iter()
                .filter(|checkpoint| checkpoint.range.1 <= end)
                .collect::<Vec<_>>(),
        )?,
        terminal_phase: terminal_phase.to_string(),
        restorable: descriptor.restorable,
        updated_at_ns: i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())?,
        host_inputs_json: serde_json::to_string(&host_inputs.ids)?,
    };
    let host_write = storage::HostInputWrite {
        transitions: host_inputs
            .delivered
            .iter()
            .map(|id| {
                storage::HostInputTransition::new(
                    id.clone(),
                    storage::HostInputStatus::Delivered,
                    None,
                )
            })
            .chain(settled.iter().cloned())
            .collect(),
        ..Default::default()
    };
    // `context` may be a candidate cloned from the run's context earlier (a
    // compaction or model switch). The run's own context holds the latest
    // commit, so it is the precondition and is the one kept current.
    let expected = state
        .context
        .snapshot_revision
        .get()
        .ok_or(SnapshotError::RevisionUnknown)?;
    let write = context.provenance.write(record, expected)?;
    let _commit = runtime.shared.quiesce.begin_snapshot_commit();
    let (saved, applied) = if let Some(Adoption::Candidate(id, core, now)) = adoption {
        let saved = store
            .handle
            .accept_discord_candidate(id.to_owned(), core.to_owned(), write, now)?
            .ok_or(SnapshotError::RevisionUnknown)?;
        (saved, Vec::new())
    } else if let Some(Adoption::Discord(claim, outcomes, now)) = adoption {
        let saved = store
            .handle
            .adopt_discord_batch(claim.clone(), outcomes.to_vec(), write, now)?
            .ok_or(SnapshotError::RevisionUnknown)?;
        (saved, Vec::new())
    } else if let Some(Adoption::GithubCandidate(accept, now)) = adoption {
        // Nothing is written when this run already took the candidate.
        let saved = store
            .handle
            .accept_github_candidate(accept.clone(), write, now)?
            .ok_or(storage::StorageError::LaneDeliveryConflict(
                "stale_candidate",
            ))?;
        #[cfg(test)]
        if runtime
            .shared
            .lanes
            .delivery
            .github_candidates
            .lose_acknowledgement()
        {
            return Err(SnapshotError::RevisionUnknown);
        }
        (saved, Vec::new())
    } else if let Some(Adoption::Github(claim, now)) = adoption {
        let saved = store
            .handle
            .adopt_github_batch(claim.clone(), write, now)?
            .ok_or(SnapshotError::RevisionUnknown)?;
        (saved, Vec::new())
    } else if let Some(Adoption::Outbox((claim, now, archive))) = adoption {
        use crate::lane_delivery::outbox::DeliveryClaim;
        let saved = match claim {
            DeliveryClaim::Lane(claim) => {
                store
                    .handle
                    .accept_lane_delivery(claim.clone(), write, now)?
            }
            DeliveryClaim::PullRequest(claim) => store.handle.accept_pr_delivery(
                claim.clone(),
                write,
                now,
                runtime.pull_requests().map_or(
                    config::PullRequestsConfig::default().auto_fix_enabled,
                    |s| s.settings().auto_fix_enabled,
                ),
            )?,
            DeliveryClaim::Reminder(claim) => store.handle.accept_reminder(
                claim.clone(),
                write,
                now,
                archive.ok_or(SnapshotError::RevisionUnknown)?,
            )?,
            DeliveryClaim::Federation(claim) => {
                store
                    .handle
                    .accept_federation_delivery(claim.clone(), write, now)?
            }
        }
        .ok_or(SnapshotError::RevisionUnknown)?;
        (saved, Vec::new())
    } else {
        match gate {
            Some(gate) => store
                .handle
                .save_snapshot_bundle_with_host_inputs_gated_owned(write, host_write, gate),
            None => store
                .handle
                .save_snapshot_bundle_with_host_inputs_owned(write, host_write),
        }
        .map_err(storage::StorageError::from)?
    };
    // The transaction that committed our revision also computed the receipt
    // from the redacted bytes it wrote; a concurrent replacement would have
    // failed the compare-and-swap above, so nothing is read back.
    state
        .context
        .snapshot_revision
        .commit(saved.snapshot_revision);
    context.snapshot_revision.commit(saved.snapshot_revision);
    let receipt = saved.run_context_receipt;
    // Committed: later snapshots keep these IDs without delivering them again.
    state.host_inputs().committed(&host_inputs.delivered);
    runtime.emit_host_input_transitions(state.caller_run_id(), &applied);
    #[cfg(test)]
    if let Ok(execution) = runtime.execution_snapshot(state.task.run_id) {
        runtime.execution_hook(crate::runtime::HookPoint::SnapshotCommitted, &execution);
    }
    let reference = crate::checkpoint::SnapshotReference::RunContext { receipt };
    #[cfg(any(test, feature = "recovery-test-support"))]
    runtime
        .shared
        .quiesce
        .snapshot_committed(state.task.run_id, context.checkpoints().len());
    // A committed terminal snapshot ends the restart boundary this run inherited with its
    // restore. A checkpoint the loop recorded itself stays: the restart that asked for it
    // judges the run as before.
    let retire_inherited_checkpoint = matches!(terminal_phase, "Done" | "Error" | "Stopped")
        && !state
            .recorded_restart_checkpoint
            .load(std::sync::atomic::Ordering::Acquire);
    runtime
        .shared
        .quiesce
        .update_typed(
            state.task.run_id,
            &state.task.publication.incarnation(),
            Some(store),
            |intent| {
                intent.initial_input = None;
                intent
                    .inputs
                    .retain(|input| !state.consumed_intent_inputs.contains(&input.id));
                intent.snapshot = Some(reference.clone());
                if retire_inherited_checkpoint {
                    intent.checkpoint = None;
                }
                intent.tool_intent = descriptor.interrupted_tool_calls.clone();
                intent.provider_input = state.last_provider_input.clone();
                intent.boundary_pending = state.boundary_pending;
                intent.responses_replay = context.responses_replay.clone();
                intent.compactions = context.checkpoints().to_vec();
                intent.route_pins = descriptor.route_pins.clone();
            },
        )
        .map_err(|cause| SnapshotError::IntentAfterCommit { cause })?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if providers::provider::claude_agent_sdk::PLATFORM_ENABLED {
        providers::provider::claude_agent_sdk::acknowledge_first_response(
            &state.task.run_id.to_string(),
            || {
                context
                    .visible_indexed()
                    .into_iter()
                    .filter(|(index, _)| *index < end)
                    .map(|(_, message)| message)
                    .collect()
            },
        );
    }
    Ok(reference)
}

fn interrupted_tool_calls(messages: &[providers::Message]) -> Vec<InterruptedToolCall> {
    let results: std::collections::HashSet<&str> = messages
        .iter()
        .flat_map(|message| {
            message.content.iter().filter_map(|block| match block {
                providers::ContentBlock::ToolResult { tool_call_id, .. } => {
                    Some(tool_call_id.as_str())
                }
                _ => None,
            })
        })
        .collect();
    messages
        .iter()
        .flat_map(|message| {
            message.content.iter().filter_map(|block| match block {
                providers::ContentBlock::ToolUse { id, name, .. } => Some(InterruptedToolCall {
                    call_id: id.clone(),
                    tool_name: name.clone(),
                    result_observed: results.contains(id.as_str()),
                    may_have_side_effects: true,
                }),
                _ => None,
            })
        })
        .collect()
}

fn tool_may_have_side_effects(executor: &tools::ToolExecutor, name: &str) -> bool {
    // A reserved video call only reads a video the run already holds, and an older build ran
    // one under that name as an unknown tool: neither changed anything.
    if providers::message::video::is_reserved_name(name) {
        return false;
    }
    if let Some(permissions) = executor.tool_permissions(name) {
        return permissions.fs_write || permissions.process_spawn || permissions.network;
    }
    !matches!(
        name,
        "list_agents"
            | "inspect_agent"
            | "run_output"
            | "skill_load"
            | "wait"
            | "wait_reply"
            | "inbox"
            | "working_note_read"
            | "history_read"
            | "thread_search"
            | "thread_grep"
            | "thread_read"
            | "compact"
    )
}

// Runtime interruption produces a protocol-complete error result, but cannot
// establish whether a process or delegate had already performed its effects.
fn cancelled_tool_calls(
    messages: &[providers::Message],
    cloud: Option<&std::collections::HashSet<String>>,
) -> Vec<InterruptedToolCall> {
    // Only an environment call of a cloud run's own ledger, or a `run_js` call of it whose
    // program calls ran there, is told the fixed cloud text; the same words from any other
    // call are an ordinary error.
    let environment: std::collections::HashSet<&str> = cloud.map_or_else(Default::default, |ids| {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                providers::ContentBlock::ToolUse { id, name, .. }
                    if ids.contains(id)
                        && (crate::cloud_exec::is_environment_tool(name)
                            || name == tools::tools::run_js::NAME) =>
                {
                    Some(id.as_str())
                }
                _ => None,
            })
            .collect()
    });
    let cancelled: std::collections::HashSet<&str> = messages
        .iter()
        .flat_map(|message| {
            message.content.iter().filter_map(|block| match block {
                providers::ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error: true,
                } if content.iter().any(|part| {
                    matches!(part,
                        providers::ToolResultContent::Text { text }
                            if matches!(text.as_str(), "cancelled" | "stopped" | "wait cancelled")
                                || text.lines().next().is_some_and(crate::quiesce::LifecycleInterrupt::matches_result)
                                || (text == crate::cloud_exec::ENVIRONMENT_INTERRUPTED
                                    && environment.contains(tool_call_id.as_str()))
                    )
                }) =>
                {
                    Some(tool_call_id.as_str())
                }
                _ => None,
            })
        })
        .collect();
    interrupted_tool_calls(messages)
        .into_iter()
        .filter(|call| cancelled.contains(call.call_id.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::safe_context_end;
    use providers::{ContentBlock, Message, Role, ToolResultContent};

    #[test]
    fn the_fixed_cloud_text_marks_a_run_js_call_of_the_runs_own_ledger() {
        let calls = [
            ("program", "run_js"),
            ("other-run", "run_js"),
            ("core", "web_search"),
        ];
        let messages = [
            Message {
                role: Role::Assistant,
                content: calls
                    .map(|(id, name)| ContentBlock::ToolUse {
                        id: id.into(),
                        name: name.into(),
                        input: serde_json::json!({}),
                    })
                    .into(),
            },
            Message {
                role: Role::User,
                content: calls
                    .map(|(id, _)| ContentBlock::ToolResult {
                        tool_call_id: id.into(),
                        content: vec![ToolResultContent::Text {
                            text: crate::cloud_exec::ENVIRONMENT_INTERRUPTED.into(),
                        }],
                        is_error: true,
                    })
                    .into(),
            },
        ];
        let ledger = ["program", "core"].map(str::to_owned).into();

        let interrupted: Vec<_> = super::cancelled_tool_calls(&messages, Some(&ledger))
            .into_iter()
            .map(|call| call.call_id)
            .collect();

        assert_eq!(interrupted, ["program"]);
        assert_eq!(super::cancelled_tool_calls(&messages, None), []);
    }

    #[test]
    fn an_unfinished_reserved_video_call_has_no_side_effects_and_a_real_tool_may() {
        let executor = tools::ToolExecutor::new(std::sync::Arc::new(event_bus::EventBus::new(8)));
        for name in [
            providers::message::video::READ_CALL,
            providers::message::video::METADATA_CALL,
        ] {
            assert!(
                !super::tool_may_have_side_effects(&executor, name),
                "{name}"
            );
        }
        assert!(super::tool_may_have_side_effects(&executor, "mystery_tool"));
    }

    /// What a core without the cloud ledger wrote for a run with interrupted calls.
    const DESCRIPTOR_WITHOUT_LEDGER: &str = r#"{"thread_id":"thread","lane_scope":null,"spawn_credits":{"wait_events":[],"spawned":[],"observed":[],"unobserved":0,"uncollected_lane_open_count":0,"uncollected_lane_ids":[]},"harness_notice_pending":false,"boundary_pending":false,"continuity":{"inherited_note":null,"sources":[]},"pending_reference_id":null,"role":"Worker","name":null,"parent_run_id":null,"interactive":true,"keep_alive":false,"implementation_worker":false,"category":null,"load_skills":[],"model_preference":null,"restorable":true,"non_restorable_reason":null,"interrupted_tool_calls":[{"call_id":"A","tool_name":"read","result_observed":true,"may_have_side_effects":false},{"call_id":"B","tool_name":"shell","result_observed":false,"may_have_side_effects":true}],"outcome_notices_persisted":false,"durable_task_id":null,"selected_model":null,"tool_names":[],"project_root":null,"pending_escalation":null,"completed_turn_end":null,"plan_notice":"pending"}"#;

    const INTENT_WITHOUT_LEDGER: &str = r#"{"version":1,"run_id":"run-1","incarnation":"incarnation","parent_run_id":null,"role":"Worker","wait":{"kind":"safe_point"},"initial_input":null,"inputs":[],"active":true,"replay_secret_detected":false,"resume_requested":false,"stop_reason":null,"checkpoint":null,"snapshot":null,"tool_intent":[{"call_id":"A","tool_name":"read","result_observed":true,"may_have_side_effects":false},{"call_id":"B","tool_name":"shell","result_observed":false,"may_have_side_effects":true}],"provider_input":null,"boundary_pending":false,"responses_replay":{"floor":0,"binding":{"mode":"unbound"}},"compactions":[],"route_pins":[]}"#;

    #[test]
    fn a_record_without_a_cloud_ledger_is_read_and_written_byte_for_byte() {
        let descriptor: super::RunRestoreDescriptor =
            serde_json::from_str(DESCRIPTOR_WITHOUT_LEDGER).unwrap();
        assert_eq!(descriptor.interrupted_tool_calls.len(), 2);
        assert_eq!(
            serde_json::to_string(&descriptor).unwrap(),
            DESCRIPTOR_WITHOUT_LEDGER
        );
        let intent: crate::quiesce::ResumeIntent =
            serde_json::from_str(INTENT_WITHOUT_LEDGER).unwrap();
        assert_eq!(intent.tool_intent, descriptor.interrupted_tool_calls);
        assert_eq!(
            serde_json::to_string(&intent).unwrap(),
            INTENT_WITHOUT_LEDGER
        );
    }

    // Given: a record saved before the non-human recovery allowance existed
    // When: it is read, written again, and read after the allowance was used up
    // Then: it holds none used and is written byte for byte, and a used one is written and read
    #[test]
    fn a_record_without_a_used_recovery_allowance_is_read_and_written_byte_for_byte() {
        let mut descriptor: super::RunRestoreDescriptor =
            serde_json::from_str(DESCRIPTOR_WITHOUT_LEDGER).unwrap();
        assert!(!descriptor.sdk_unattended_boundary);
        assert_eq!(
            serde_json::to_string(&descriptor).unwrap(),
            DESCRIPTOR_WITHOUT_LEDGER
        );
        descriptor.sdk_unattended_boundary = true;
        let used = serde_json::to_string(&descriptor).unwrap();
        assert!(used.contains(r#""sdk_unattended_boundary":true"#), "{used}");
        let read: super::RunRestoreDescriptor = serde_json::from_str(&used).unwrap();
        assert!(read.sdk_unattended_boundary);
    }

    // Given: a record saved before the mark of an unproven batch existed
    // When: it is read, written again, and read after a mark was set
    // Then: it holds none and is written byte for byte, and a mark is written and read
    #[test]
    fn a_record_without_an_unproven_batch_mark_is_read_and_written_byte_for_byte() {
        let mut descriptor: super::RunRestoreDescriptor =
            serde_json::from_str(DESCRIPTOR_WITHOUT_LEDGER).unwrap();
        assert_eq!(descriptor.sdk_batch_return_unknown, None);
        assert_eq!(
            serde_json::to_string(&descriptor).unwrap(),
            DESCRIPTOR_WITHOUT_LEDGER
        );
        descriptor.sdk_batch_return_unknown = Some(vec!["call-1".into(), "call-2".into()]);
        let marked = serde_json::to_string(&descriptor).unwrap();
        assert!(
            marked.contains(r#""sdk_batch_return_unknown":["call-1","call-2"]"#),
            "{marked}"
        );
        let read: super::RunRestoreDescriptor = serde_json::from_str(&marked).unwrap();
        assert_eq!(
            read.sdk_batch_return_unknown,
            descriptor.sdk_batch_return_unknown
        );
    }

    #[test]
    fn an_intake_marker_of_an_earlier_layout_restores_as_the_legacy_one_and_never_fails_the_run() {
        for (marker, expected) in [
            (serde_json::json!(5), config::IntakeGeneration::LEGACY),
            (
                serde_json::json!("garbage"),
                config::IntakeGeneration::LEGACY,
            ),
            (
                serde_json::json!("i0000000000000007-3"),
                config::IntakeGeneration::new(7, 3),
            ),
        ] {
            let config = serde_json::json!({
                "role": "orchestrator", "name": null, "parent_run_id": null,
                "interactive": true, "keep_alive": true, "category": null,
                "load_skills": [], "model_preference": null,
                "restorable": true, "non_restorable_reason": null,
                "discord_intake": marker,
            });
            let descriptor: super::RunRestoreDescriptor = serde_json::from_value(config)
                .expect("an earlier layout of the marker does not fail the restore");
            assert_eq!(descriptor.discord_intake, Some(expected));
        }
    }

    #[test]
    fn restored_state_preserves_mcp_snapshot_and_pending_harness_notice() {
        let snapshot = tools::mcp::types::FrozenMcpSnapshot::default();
        let config = serde_json::json!({
            "role": "worker", "name": null, "parent_run_id": null,
            "interactive": false, "keep_alive": false, "category": null,
            "load_skills": [], "model_preference": null,
            "restorable": true, "non_restorable_reason": null,
            "mcp_snapshot": snapshot, "harness_notice_pending": true,
        });
        let messages = [Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "continue".into(),
            }],
        }];
        let record = storage::RunContextRecord {
            run_id: "mixed-restore".into(),
            role: "worker".into(),
            name: "worker".into(),
            parent_run_id: None,
            config_json: config.to_string(),
            messages_json: serde_json::to_string(&messages).unwrap(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Running".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        };
        let restored = super::RestoredState::from_record(&record).unwrap();
        assert_eq!(
            restored.mcp_snapshot,
            Some(tools::mcp::types::FrozenMcpSnapshot::default())
        );
        assert!(restored.harness_notice_pending);
    }

    #[test]
    fn incomplete_tool_batches_are_not_checkpoint_boundaries() {
        let mut messages = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "work".into(),
            }],
        }];
        assert_eq!(safe_context_end(&messages), 1);
        messages.push(Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolUse {
                    id: "a".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                },
                ContentBlock::ToolUse {
                    id: "b".into(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                },
            ],
        });
        let result = |id: &str| Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: id.into(),
                content: vec![ToolResultContent::Text {
                    text: "done".into(),
                }],
                is_error: false,
            }],
        };
        assert_eq!(safe_context_end(&messages), 1);
        messages.push(result("a"));
        assert_eq!(safe_context_end(&messages), 1);
        messages.push(result("b"));
        assert_eq!(safe_context_end(&messages), 4);
    }

    #[test]
    fn told_allowed_directories_round_trip_and_stay_out_of_unused_snapshots() {
        // Given: a descriptor written before allowed directories were told
        let legacy = serde_json::json!({
            "role": "worker", "name": null, "parent_run_id": null, "interactive": false,
            "keep_alive": false, "category": null, "load_skills": [],
            "model_preference": null, "restorable": true, "non_restorable_reason": null,
        });
        let mut descriptor: super::RunRestoreDescriptor = serde_json::from_value(legacy).unwrap();
        assert_eq!(descriptor.thread_id, None);
        descriptor.thread_id = Some("thread-test".into());
        assert_eq!(
            serde_json::from_str::<super::RunRestoreDescriptor>(
                &serde_json::to_string(&descriptor).unwrap()
            )
            .unwrap()
            .thread_id,
            descriptor.thread_id
        );
        // Then: it reads as told nothing and writes back without the field
        assert!(descriptor.allowed_directories.is_unused());
        assert!(
            serde_json::to_value(&descriptor).unwrap()["allowed_directories"].is_null(),
            "unused record is omitted"
        );
        // When: a run was told a directory
        descriptor.allowed_directories =
            crate::allowed_directories::ToldDirectories::started(vec![
                crate::allowed_directories::ToldDirectory {
                    path: "/shared".into(),
                    access: crate::allowed_directories::DirectoryAccess::ReadWrite,
                    delegated_access: None,
                },
            ]);
        let json = serde_json::to_string(&descriptor).unwrap();
        // Then: the told list survives the snapshot
        let restored: super::RunRestoreDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.allowed_directories, descriptor.allowed_directories);
    }

    // Given: descriptors of a Planner written before the dedicated scratch existed, and of one
    //        created with it / When: they are read and written back
    // Then: a missing mark reads as false and a false mark is not written, so an older Planner
    //       resumes with the catalog it was created with; a true mark survives the round trip
    #[test]
    fn planner_scratch_mark_is_read_as_false_when_missing_and_omitted_when_false() {
        let legacy = serde_json::json!({
            "role": "Planner", "name": null, "parent_run_id": null, "interactive": false,
            "keep_alive": false, "category": null, "load_skills": [],
            "model_preference": null, "restorable": true, "non_restorable_reason": null,
        });
        let mut descriptor: super::RunRestoreDescriptor = serde_json::from_value(legacy).unwrap();
        assert!(!descriptor.planner_scratch);
        assert!(
            serde_json::to_value(&descriptor)
                .unwrap()
                .get("planner_scratch")
                .is_none(),
            "false is not written"
        );
        descriptor.planner_scratch = true;
        let restored: super::RunRestoreDescriptor =
            serde_json::from_str(&serde_json::to_string(&descriptor).unwrap()).unwrap();
        assert!(restored.planner_scratch);
    }
}
