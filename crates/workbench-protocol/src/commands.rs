//! State-changing requests.
//!
//! Types and validation only; the host handlers that execute them come later.
//! Meanings follow the existing in-process commands (`WorkbenchCommand` in the
//! GUI, `ModelPreference` and `ChatForkSeed` in the runtime) without depending
//! on them. Every struct rejects unknown fields, so a client cannot smuggle in
//! host-only inputs such as an `automatic` continuation flag or a provenance.

use crate::handshake::Capability;
use crate::ids::{
    ApprovalId, GoalId, ProjectId, QuestionGroupId, QuestionId, RunId, SubmissionId, ThreadId,
};
use crate::limits::{
    MAX_CONSTRAINT_BYTES, MAX_CONSTRAINTS, MAX_NAME_BYTES, MAX_OBJECTIVE_BYTES,
    MAX_REFERENCE_BYTES, MAX_REFERENCES, MAX_SKILLS, MAX_TEXT_BYTES,
};
use crate::namespaces::{
    approvals::{ApprovalsCommand, ApprovalsResult},
    artifacts::{ArtifactsCommand, ArtifactsResult},
    auth::{AuthCommand, AuthResult},
    browser::{BrowserCommand, BrowserResult},
    conversation::{ConversationCommand, ConversationResult},
    diagnostics::{DiagnosticsCommand, DiagnosticsResult},
    evaluation::{EvaluationCommand, EvaluationResult},
    execution::{ExecutionCommand, ExecutionResult},
    federation::{FederationCommand, FederationResult},
    improvement::{ImprovementCommand, ImprovementResult},
    lanes::{LanesCommand, LanesResult},
    lifecycle::{LifecycleCommand, LifecycleResult},
    maintenance::{MaintenanceCommand, MaintenanceResult},
    mcp::{McpCommand, McpResult},
    memory::{MemoryCommand, MemoryResult},
    projection::{ProjectionCommand, ProjectionResult},
    pull_requests::{PullRequestsCommand, PullRequestsResult},
    questions::{QuestionsCommand, QuestionsResult},
    settings::{SettingsCommand, SettingsResult},
    workspace::{WorkspaceCommand, WorkspaceResult},
};
use crate::validation::{ValidationError, check_all, check_count, check_line, check_text};
use crate::wire::{InstanceEpoch, MessageCount, Revision};
use serde::{Deserialize, Serialize};

/// Which composer a message was typed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposerRole {
    #[default]
    Worker,
    Orchestrator,
}

/// An uploaded image a message refers to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentRef {
    pub id: crate::ids::AttachmentId,
    pub filename: String,
    pub media_type: String,
    pub byte_length: u64,
    pub sha256: String,
}

/// Explicit provider selection for one chat; `model: None` uses the profile default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPreference {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absent means standard.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::ModelSpeed::is_default"
    )]
    pub speed: crate::model_attributes::ModelSpeed,
    /// Absent means off.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::DaybreakAccess::is_default"
    )]
    pub daybreak: crate::model_attributes::DaybreakAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Completed-turn boundary a forked thread starts from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkSeed {
    pub source_run_id: RunId,
    /// Non-system message count published by the turn the fork starts after.
    pub context_len: MessageCount,
}

impl ForkSeed {
    pub(crate) fn validate(&self) -> Result<(), ValidationError> {
        if self.context_len.get() == 0 {
            return Err(ValidationError::OutOfRange {
                field: "context_len",
                reason: "a fork point requires a positive context length",
            });
        }
        Ok(())
    }
}

/// Send a user message to a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendChat {
    pub project: ProjectId,
    pub thread: ThreadId,
    /// Names this message across its delivery states; resending the same id is a no-op.
    pub submission_id: SubmissionId,
    #[serde(default)]
    pub composer_role: ComposerRole,
    /// What the user typed; skills are expanded by the core, not the client.
    pub text: String,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<crate::ids::AttachmentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_preference: Option<ModelPreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_seed: Option<ForkSeed>,
    /// Only meaningful when this message creates the thread. Which review setting the new
    /// thread starts with; absent, the project's default at the time it is created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_review: Option<crate::namespaces::workspace::NewThreadReview>,
}

/// Ask the core to continue a thread. Automatic continuations are the core's
/// own decision and cannot be requested by a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinueChat {
    pub project: ProjectId,
    pub thread: ThreadId,
    #[serde(default)]
    pub composer_role: ComposerRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_preference: Option<ModelPreference>,
}

/// A command that only names a thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadTarget {
    pub thread: ThreadId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopRun {
    pub thread: ThreadId,
    pub run: RunId,
}

/// Most live descendants one [`ObservedStop::Subagents`] names. A client never truncates
/// a larger set: it does not send the Stop.
pub const MAX_STOP_DESCENDANTS: usize = 256;

/// Stop what a thread shows as running, but only if the core still sees the same thing.
///
/// The core finds the thread's root run itself; `expected_root` and `expected` are only
/// compared with that. A different root or a different live set is refused with
/// `ErrorDetails::StopTargetChanged` before anything is stopped, so a click on a stale
/// screen never stops more (or other) runs than the person saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopChat {
    pub thread: ThreadId,
    /// The conversation root the client showed.
    pub expected_root: RunId,
    pub expected: ObservedStop,
}

/// What the client showed as the scope of a Stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ObservedStop {
    /// The root is active and the Stop stops the root only; its children are not compared.
    RootOnly,
    /// The root is already stopped and the Stop stops the subagents. `live_descendants` is every
    /// live descendant of the root (grandchildren included, the root excluded) the client counted.
    /// The order carries no meaning; it is never empty and has no duplicates.
    Subagents { live_descendants: Vec<RunId> },
    /// The root was woken automatically and ended in `Failed` again, and the Stop keeps it from
    /// being woken again. `execution` is the root's current execution the client showed
    /// (`RunSummary::automatic_wake_failure`); a different one, or a root that is no longer in
    /// that state, is refused with `ErrorDetails::StopTargetChanged`.
    AutomaticWakeFailure { execution: RunId },
}

impl StopChat {
    /// A Stop of an active root, as a client that showed it running sends it.
    pub fn root_only(thread: ThreadId, root: RunId) -> Self {
        Self {
            thread,
            expected_root: root,
            expected: ObservedStop::RootOnly,
        }
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        let ObservedStop::Subagents { live_descendants } = &self.expected else {
            return Ok(());
        };
        if live_descendants.is_empty() {
            return Err(ValidationError::Empty {
                field: "expected.live_descendants",
            });
        }
        check_count(
            "expected.live_descendants",
            live_descendants.len(),
            MAX_STOP_DESCENDANTS,
        )?;
        let mut seen = std::collections::HashSet::with_capacity(live_descendants.len());
        for run in live_descendants {
            if *run == self.expected_root {
                return Err(ValidationError::Inconsistent {
                    field: "expected.live_descendants",
                    reason: "must not contain the root",
                });
            }
            if !seen.insert(run) {
                return Err(ValidationError::Inconsistent {
                    field: "expected.live_descendants",
                    reason: "must not repeat a run",
                });
            }
        }
        Ok(())
    }
}

/// Take back a queued follow-up that the agent has not adopted yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawFollowUp {
    pub thread: ThreadId,
    pub run: RunId,
    pub submission_id: SubmissionId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    Packet,
    Issue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacketReference {
    pub kind: ReferenceKind,
    pub value: String,
}

/// How a goal is handed to agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Delegation {
    /// The thread's own orchestrator works the goal.
    Direct,
    /// Hand the goal to a packet or issue the host resolves.
    Reference { value: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitGoal {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub objective: String,
    #[serde(default)]
    pub references: Vec<PacketReference>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<Delegation>,
    /// As [`SendChat::thread_review`], for a goal that creates its thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_review: Option<crate::namespaces::workspace::NewThreadReview>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetGoalReview {
    pub thread: ThreadId,
    pub goal: GoalId,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetGoalChecksPaused {
    pub thread: ThreadId,
    pub goal: GoalId,
    pub paused: bool,
}

/// The answer to one question of a group, with the revision the user saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionGroupAnswer {
    pub question_id: QuestionId,
    /// The question revision the user saw; a changed question is refused as stale.
    pub question_revision: Revision,
    pub answer: String,
}

/// Answer every question of one `ask_user` group at once. A group of one question uses the
/// same command. The answers must name every member exactly once: the core saves all or none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerUserQuestionGroup {
    pub thread: ThreadId,
    pub group_id: QuestionGroupId,
    pub answers: Vec<QuestionGroupAnswer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

/// Approve or deny one tool call. The epoch and revision stop a decision made
/// against a request that was replaced or lost in a core restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideToolApproval {
    pub approval_id: ApprovalId,
    pub core_epoch: InstanceEpoch,
    pub approval_revision: Revision,
    pub decision: ApprovalDecision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetAgentWebToolsEnabled {
    pub enabled: bool,
}

/// Every state-changing request a client may send: one namespace, then one of
/// its operations (`{"type": <namespace>, "payload": {"type": <operation>, ..}}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Command {
    Conversation(ConversationCommand),
    Workspace(WorkspaceCommand),
    Execution(ExecutionCommand),
    Questions(QuestionsCommand),
    Approvals(ApprovalsCommand),
    Lanes(LanesCommand),
    Lifecycle(LifecycleCommand),
    Projection(ProjectionCommand),
    Settings(SettingsCommand),
    Auth(AuthCommand),
    Mcp(McpCommand),
    Diagnostics(DiagnosticsCommand),
    Memory(MemoryCommand),
    Evaluation(EvaluationCommand),
    Improvement(ImprovementCommand),
    PullRequests(PullRequestsCommand),
    Browser(BrowserCommand),
    Artifacts(ArtifactsCommand),
    Maintenance(MaintenanceCommand),
    Federation(FederationCommand),
}

impl Command {
    /// Wire names of every namespace, for rejecting unknown ones precisely.
    pub const TYPES: [&'static str; 20] = crate::namespaces::NAMESPACE_NAMES;

    /// The capability a core must offer before this command may be sent.
    pub fn required_capability(&self) -> Capability {
        match self {
            Self::Conversation(c) => c.required_capability(),
            Self::Workspace(c) => c.required_capability(),
            Self::Execution(c) => c.required_capability(),
            Self::Questions(c) => c.required_capability(),
            Self::Approvals(c) => c.required_capability(),
            Self::Lanes(c) => c.required_capability(),
            Self::Lifecycle(c) => c.required_capability(),
            Self::Projection(c) => c.required_capability(),
            Self::Settings(c) => c.required_capability(),
            Self::Auth(c) => c.required_capability(),
            Self::Mcp(c) => c.required_capability(),
            Self::Diagnostics(c) => c.required_capability(),
            Self::Memory(c) => c.required_capability(),
            Self::Evaluation(c) => c.required_capability(),
            Self::Improvement(c) => c.required_capability(),
            Self::PullRequests(c) => c.required_capability(),
            Self::Browser(c) => c.required_capability(),
            Self::Artifacts(c) => c.required_capability(),
            Self::Maintenance(c) => c.required_capability(),
            Self::Federation(c) => c.required_capability(),
        }
    }

    /// Check every string, collection and cross-field rule.
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Conversation(c) => c.validate(),
            Self::Workspace(c) => c.validate(),
            Self::Execution(c) => c.validate(),
            Self::Questions(c) => c.validate(),
            Self::Approvals(c) => c.validate(),
            Self::Lanes(c) => c.validate(),
            Self::Lifecycle(c) => c.validate(),
            Self::Projection(c) => c.validate(),
            Self::Settings(c) => c.validate(),
            Self::Auth(c) => c.validate(),
            Self::Mcp(c) => c.validate(),
            Self::Diagnostics(c) => c.validate(),
            Self::Memory(c) => c.validate(),
            Self::Evaluation(c) => c.validate(),
            Self::Improvement(c) => c.validate(),
            Self::PullRequests(c) => c.validate(),
            Self::Browser(c) => c.validate(),
            Self::Artifacts(c) => c.validate(),
            Self::Maintenance(c) => c.validate(),
            Self::Federation(c) => c.validate(),
        }
    }
}

/// Persisted next-send choice, distinct from an input update instruction.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ModelChoice {
    #[default]
    RoleDefault,
    Explicit(ModelPreference),
}

impl ModelChoice {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::RoleDefault => Ok(()),
            Self::Explicit(p) => p.validate(),
        }
    }
}

impl ModelPreference {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line(
            "model_preference.profile",
            &self.profile,
            MAX_NAME_BYTES,
            false,
        )?;
        if let Some(model) = &self.model {
            check_line("model_preference.model", model, MAX_NAME_BYTES, false)?;
        }
        if let Some(effort) = &self.reasoning_effort {
            check_line(
                "model_preference.reasoning_effort",
                effort,
                MAX_NAME_BYTES,
                false,
            )?;
        }
        Ok(())
    }
}

impl SendChat {
    pub fn validate(&self) -> Result<(), ValidationError> {
        // A message may be only images, so text can be empty then.
        check_text(
            "text",
            &self.text,
            MAX_TEXT_BYTES,
            !self.attachments.is_empty(),
        )?;
        check_count("skills", self.skills.len(), MAX_SKILLS)?;
        check_all(&self.skills, |s| {
            check_line("skills", s, MAX_NAME_BYTES, false)
        })?;
        check_count("attachments", self.attachments.len(), 32)?;
        if let Some(seed) = &self.fork_seed {
            seed.validate()?;
        }
        self.model_preference
            .as_ref()
            .map_or(Ok(()), ModelPreference::validate)
    }
}

impl SubmitGoal {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_text("objective", &self.objective, MAX_OBJECTIVE_BYTES, false)?;
        check_count("references", self.references.len(), MAX_REFERENCES)?;
        check_all(&self.references, |r| {
            check_line("references.value", &r.value, MAX_REFERENCE_BYTES, false)
        })?;
        check_count("constraints", self.constraints.len(), MAX_CONSTRAINTS)?;
        check_all(&self.constraints, |c| {
            check_text("constraints", c, MAX_CONSTRAINT_BYTES, false)
        })?;
        if let Some(Delegation::Reference { value }) = &self.delegation {
            check_line("delegation.value", value, MAX_REFERENCE_BYTES, false)?;
        }
        Ok(())
    }
}

/// How the core took a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandDisposition {
    Accepted,
    /// The same request or submission was applied before; nothing changed now.
    AlreadyApplied,
}

/// An operation's own answer, typed by the namespace it belongs to. Only
/// operations that have something to say beyond the common receipt produce
/// one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CommandResult {
    Conversation(ConversationResult),
    Workspace(WorkspaceResult),
    Execution(ExecutionResult),
    Questions(QuestionsResult),
    Approvals(ApprovalsResult),
    Lanes(LanesResult),
    Lifecycle(LifecycleResult),
    Projection(ProjectionResult),
    Settings(SettingsResult),
    Auth(AuthResult),
    Mcp(McpResult),
    Diagnostics(DiagnosticsResult),
    Memory(MemoryResult),
    Evaluation(EvaluationResult),
    Improvement(ImprovementResult),
    PullRequests(PullRequestsResult),
    Browser(BrowserResult),
    Artifacts(ArtifactsResult),
    Maintenance(MaintenanceResult),
    Federation(FederationResult),
}

/// Success answer to a command: the common receipt, plus the operation's typed
/// result when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandReply {
    pub disposition: CommandDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<SubmissionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    /// Revision of the thread after the command, when it changed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_revision: Option<Revision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Box<CommandResult>>,
}

impl CommandReply {
    /// An accepted command with no operation-specific result.
    pub fn accepted() -> Self {
        Self {
            disposition: CommandDisposition::Accepted,
            submission_id: None,
            run_id: None,
            thread_revision: None,
            result: None,
        }
    }

    /// An accepted command answering with `result`.
    pub fn with_result(result: CommandResult) -> Self {
        Self {
            result: Some(Box::new(result)),
            ..Self::accepted()
        }
    }
}
