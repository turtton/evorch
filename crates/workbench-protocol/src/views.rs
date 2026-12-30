//! Read models. Stable DTOs, not runtime or storage types.
//!
//! Views go to the owner's own clients (ADR 0045 §5), so the core does not mask
//! text that is only displayed. A string that also leaves the owner's display (a
//! browser title, a CLI diagnostic, a link target, an answer sent back to an
//! agent) is masked by the core before it is put in a view; this crate only
//! bounds text.

use crate::commands::ForkSeed;
use crate::envelope::Provenance;
use crate::ids::{
    ApprovalId, BodyId, PageCursor, ProjectId, QuestionGroupId, QuestionId, RunId, SubmissionId,
    ThreadId,
};
use crate::lane_attention::LaneId;
use crate::limits::{
    MAX_INLINE_MESSAGE_BYTES, MAX_LEAD_NOTE_BYTES, MAX_NAME_BYTES, MAX_OPTION_BYTES, MAX_OPTIONS,
    MAX_PAGE_SIZE, MAX_QUESTION_BODY_BYTES, MAX_QUESTION_CONTEXT_REPORTS, MAX_QUESTION_GROUP_SIZE,
    MAX_QUESTION_HEADING_BYTES, MAX_QUESTION_TITLE_BYTES, MAX_TEXT_BYTES, MAX_TITLE_BYTES,
    MIN_BODY_CHUNK_BYTES,
};
use crate::namespaces::artifacts::ArtifactPresentationView;
use crate::namespaces::conversation::{ReminderDeliveryView, ThreadReminderSummary};
use crate::refs::{QuestionRefView, ReportRefView, check_question_refs, check_report_refs};
use crate::validation::{ValidationError, check_bytes, check_count, check_text};
use crate::wire::{
    ByteOffset, InstanceEpoch, MessageCount, QuestionOrder, Revision, Sequence, UnixMillis,
};
use serde::{Deserialize, Serialize};

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// Present when more items follow. Opaque: valid only for the same query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<PageCursor>,
    /// Equality token of the listed collection at this cut. It may be a content
    /// hash: compare for equality only, never numeric age/order.
    pub snapshot_revision: Revision,
}

impl<T> Page<T> {
    /// Reject a page larger than the protocol allows.
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("items", self.items.len(), MAX_PAGE_SIZE as usize)
    }

    /// Reject an oversized page, then check every item with `check`.
    pub fn validate_with(
        &self,
        check: impl Fn(&T) -> Result<(), ValidationError>,
    ) -> Result<(), ValidationError> {
        self.validate()?;
        self.items.iter().try_for_each(check)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSummary {
    pub id: ProjectId,
    pub display_name: String,
    pub thread_count: u32,
    pub revision: Revision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadState {
    Idle,
    Running,
    WaitingForUser,
    WaitingForApproval,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchOrigin {
    pub parent_thread: ThreadId,
    pub point: ForkSeed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadSummary {
    pub id: ThreadId,
    pub project: ProjectId,
    pub title: String,
    pub state: ThreadState,
    /// Effective sidebar flags, including a lane's close archive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Metadata needed to place the thread in the workspace tree without a detail read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<Box<ThreadTreeSummary>>,
    /// The lead thread when this is a lane (ADR 0044).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_thread: Option<ThreadId>,
    /// The owning thread and completed turn this fork was created from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_origin: Option<BranchOrigin>,
    /// True when this is the thread of a lane, attached or detached, whether or not its
    /// lead is known: clients that must not treat a lane as an ordinary conversation
    /// (no branching from it) read this, never an id or a lead.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lane: bool,
    /// True while this thread, as a delivery destination, has failed several delivery
    /// attempts in a row and none has succeeded since. Not persisted: the core's current
    /// state, read when the summary is built; absent (false) otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lane_delivery_scan_stalled: bool,
    /// How many of the thread's plan tasks without subtasks are completed. Absent when the
    /// thread has no plan or its plan has no tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_progress: Option<ThreadPlanProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminders: Option<Box<ThreadReminderSummary>>,
    pub revision: Revision,
    pub updated_at: UnixMillis,
}

/// The completed and total plan tasks that have no subtasks, for a thread list's progress bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadPlanProgress {
    pub completed: u32,
    /// At least 1, and at least `completed`.
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadView {
    pub summary: ThreadSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<RunId>,
    pub pending_questions: u32,
    pub pending_approvals: u32,
    pub queued_follow_ups: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunRole {
    Orchestrator,
    Worker,
    Planner,
    Reviewer,
    Advisor,
    Explorer,
    WebResearcher,
    MultimodalLooker,
    Evaluator,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Pending,
    Running,
    WaitingForUser,
    WaitingForApproval,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunWaitingKind {
    /// The run finished its turn and waits for the next input.
    TurnCompleted,
    /// The run waits for the answer to a question that blocks it.
    BlockingQuestions,
    /// The run is `Running` and its model request waits for a free slot of its provider
    /// profile (`providers.<name>.max_concurrent_requests`).
    ProviderCapacity,
    /// The run is `Running` and its model request waits in line for a resident place of the
    /// Claude Agent SDK (`max_resident_sessions`).
    ResidentSession,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSummary {
    pub id: RunId,
    pub thread: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<RunId>,
    pub role: RunRole,
    pub phase: RunPhase,
    /// Why a live run waits, only when it is one of the reasons the user sees apart: a finished
    /// turn or a question that needs an answer (`WaitingForUser`), or a model request that waits
    /// for a free provider slot (`Running`). Absent for every other wait, for a run only history
    /// knows, and while an approval decides the phase. A change to it
    /// moves `revision` but not the ListRuns paging cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_kind: Option<RunWaitingKind>,
    /// Latest request in the current execution. Neither this field nor its changes
    /// to `revision` affect the ListRuns paging cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<RunContextUsage>,
    /// When the core planned to compact this idle conversation while its prompt cache is
    /// still warm: present only for a live run that waits for its next input and holds a
    /// reservation the core confirmed. The core, not the client, decides whether and when
    /// the compaction starts; this is display only, and a change to it moves `revision`
    /// but not the ListRuns paging cursor. Absent once the plan is spent, withdrawn or
    /// never made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_compact_due_at: Option<UnixMillis>,
    /// Present only on the root of a conversation whose current registered execution was
    /// started by an automatic wake (a lane delivery, an agent message or a reminder), ended in
    /// `Failed`, and that no Stop has completed since. The value is the opaque id of that
    /// execution, so a client can name exactly what it showed. Held in memory only: it does not
    /// survive a restart and carries no count or time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_wake_failure: Option<RunId>,
    pub revision: Revision,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadTreeSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<crate::namespaces::workspace::LineageType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<ThreadId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunContextUsage {
    pub used_tokens: u64,
    pub window_tokens: u64,
}

/// The run and thread that raised a question, and the conversation's root run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionRequester {
    pub run: RunId,
    pub thread: ThreadId,
    pub root_run: RunId,
}

/// Who must answer (ADR 0044: a lane's question may go to its lead).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum QuestionTarget {
    User,
    Lead {
        lead_thread: ThreadId,
        lead_run: RunId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionAnswer {
    pub text: String,
    /// Absent for a legacy answer whose authenticated source was not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<Provenance>,
}

impl QuestionAnswer {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("answer.text", &self.text, MAX_TEXT_BYTES, true)?;
        self.answered_by
            .as_ref()
            .map_or(Ok(()), Provenance::validate)
    }
}

/// The `ask_user` call a question belongs to. The questions of one group are created,
/// routed and answered together; `index` is the position inside the group (0-based).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionGroupInfo {
    pub id: QuestionGroupId,
    /// Why the questions are asked: the purpose and background of the whole group.
    pub title: String,
    pub index: u32,
    pub size: u32,
    /// The group that replaced this one. A replaced question is cancelled and unanswered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<QuestionGroupId>,
    /// The group this one replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<QuestionReplacement>,
}

/// The group another group replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionReplacement {
    pub group: QuestionGroupId,
    /// When the replaced group was asked.
    pub asked_at: UnixMillis,
}

impl QuestionGroupInfo {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("group.title", &self.title, MAX_QUESTION_TITLE_BYTES, true)?;
        check_count("group.size", self.size as usize, MAX_QUESTION_GROUP_SIZE)?;
        if self.size == 0 || self.index >= self.size {
            return Err(ValidationError::Inconsistent {
                field: "group.index",
                reason: "the index is inside the group",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionView {
    pub id: QuestionId,
    pub requester: QuestionRequester,
    pub target: QuestionTarget,
    /// Changes when the question is rerouted by a lead.
    pub management_revision: Revision,
    pub routing_revision: Revision,
    /// A blocking question holds its run until answered.
    pub blocking: bool,
    pub group: QuestionGroupInfo,
    /// A short label for this question inside its group.
    pub heading: String,
    /// The question itself; readable on its own.
    pub body: String,
    pub options: Vec<String>,
    /// A lead moved this group to the user with `route_to_user` (shown as "via lead").
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub routed_by_lead: bool,
    /// The lead's note left with that route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<QuestionAnswer>,
    /// Closed without an answer: by offline maintenance, or because a newer group replaced
    /// this one (`group.superseded_by`). Terminal and never combined with `answer`: it is not
    /// an answer, an approval or a pending request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    /// The revision `AnswerUserQuestionGroup` must quote for this question.
    pub revision: Revision,
    /// Creation order in the core: a question created later has a larger value, across
    /// every run and thread. It is an ordering key only (neither an ID nor a count) and is
    /// unchanged by routing, answers and reconnects.
    pub sequence: QuestionOrder,
    /// Who raised the question: an agent run.
    pub raised_by: Provenance,
}

impl QuestionView {
    /// Neither answered nor cancelled.
    pub fn is_pending(&self) -> bool {
        self.answer.is_none() && !self.cancelled
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        // Agent-authored text: bounded, not restricted to a character set.
        self.group.validate()?;
        if self.group.superseded_by.is_some() && (!self.cancelled || self.answer.is_some()) {
            return Err(ValidationError::Inconsistent {
                field: "group.superseded_by",
                reason: "a replaced question is cancelled and unanswered",
            });
        }
        if self
            .group
            .replaces
            .as_ref()
            .is_some_and(|replaced| replaced.group == self.group.id)
        {
            return Err(ValidationError::Inconsistent {
                field: "group.replaces",
                reason: "a group does not replace itself",
            });
        }
        check_bytes("heading", &self.heading, MAX_QUESTION_HEADING_BYTES, false)?;
        check_bytes("body", &self.body, MAX_QUESTION_BODY_BYTES, false)?;
        if let Some(note) = &self.lead_note {
            check_bytes("lead_note", note, MAX_LEAD_NOTE_BYTES, false)?;
        }
        check_count("options", self.options.len(), MAX_OPTIONS)?;
        self.options
            .iter()
            .try_for_each(|o| check_bytes("options", o, MAX_OPTION_BYTES, true))?;
        self.raised_by.validate()?;
        if let Some(answer) = &self.answer {
            answer.validate()?;
            if self.cancelled {
                return Err(ValidationError::Inconsistent {
                    field: "cancelled",
                    reason: "a cancelled question has no answer",
                });
            }
        }
        Ok(())
    }
}

/// Where a lane report stands against a question group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionContextPlacement {
    /// Reported before the questions were asked.
    Before,
    /// Reported after the questions were asked.
    After,
}

/// One lane report that helps answer a question group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionContextReport {
    pub lane_thread: ThreadId,
    pub seq: Sequence,
    pub placement: QuestionContextPlacement,
    /// The report names one of the group's questions in its `question_refs`.
    pub explicit: bool,
    pub summary: String,
    pub created_at: UnixMillis,
    /// The report's references, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<ReportRefView>,
    /// Stored references of this report that cannot be shown as they were written, so they
    /// are left out of `refs`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unreadable_refs: u32,
}

/// The reports around a question group, bounded. Read-only: a group without reports is
/// answered like any other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionGroupContextView {
    pub group: QuestionGroupId,
    pub reports: Vec<QuestionContextReport>,
    /// Reports of the lane that the context read found but cannot read, each counted once.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unreadable_reports: u32,
    /// What the group itself refers to: what the asker named, in its order, then the wake
    /// sources. At most [`crate::MAX_QUESTION_REFS`] named and [`crate::MAX_WAKE_REFS`] wake.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<QuestionRefView>,
    /// Stored references of the group that cannot be shown, so they are left out of `refs`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unreadable_refs: u32,
    /// Absent when no wake source was recorded and none is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<crate::refs::QuestionWakeView>,
}

pub(crate) fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl QuestionGroupContextView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("reports", self.reports.len(), MAX_QUESTION_CONTEXT_REPORTS)?;
        check_question_refs(&self.refs, self.unreadable_refs, self.wake.as_ref())?;
        self.reports.iter().try_for_each(|r| {
            check_bytes("summary", &r.summary, MAX_TITLE_BYTES, true)?;
            check_report_refs(&r.refs, r.unreadable_refs)
        })
    }
}

/// Unanswered questions that an earlier version stored and this one can no longer read, in one
/// conversation. Nobody can answer them: the agent has to ask again. Answered and cancelled ones
/// of that format are history and are not listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyPendingQuestionsEntry {
    /// The conversation they belong to, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
    /// Whether the conversation is a lane.
    pub lane: bool,
    pub count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    Pending,
    Approved,
    Denied,
    /// The request is gone (run ended or core restarted); it can no longer be decided.
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalView {
    pub id: ApprovalId,
    /// Core instance that issued the request; a decision must quote it.
    pub core_epoch: InstanceEpoch,
    pub revision: Revision,
    pub thread: ThreadId,
    pub run: RunId,
    pub tool_name: String,
    pub summary: String,
    /// True when either the registry or projection bounded this summary.
    pub summary_truncated: bool,
    /// Original canonical JSON input bytes, before secret masking.
    pub input_bytes: ByteOffset,
    pub state: ApprovalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<Provenance>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputReceiptState {
    /// The runtime took it; the run may still hold it in its inbox.
    Accepted,
    Withdrawn,
    /// A committed context contains it.
    Delivered,
    /// Its run ended before reading it.
    Dropped,
    /// The core cannot tell whether the agent received it.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputReceipt {
    pub submission_id: SubmissionId,
    pub thread: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    pub state: InputReceiptState,
    pub revision: Revision,
    pub sent_by: Provenance,
    /// A short look at an input a person can still edit or restore (`Accepted`,
    /// `Dropped`, `Unknown`). Absent in every other state, and for an input the core
    /// holds no editable words of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<InputPreview>,
    /// Why a dropped input never reached a run, when the core knows. Only on `Dropped`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_delivered: Option<NotDeliveredReason>,
}

/// Why the core dropped an input without delivering it to a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotDeliveredReason {
    /// The check that the Discord intake is still the user's current one refused the run.
    IntakeUnverified,
}

/// Longest preview of an input, in bytes.
pub const MAX_INPUT_PREVIEW_BYTES: usize = 1024;
/// Most attachments an input records, for validation.
pub const MAX_INPUT_ATTACHMENTS: u32 = 1024;

/// The start of an input's words and how many attachments it carried. The attachments
/// themselves are never kept: a person adds them again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputPreview {
    pub text: String,
    /// The words were longer than `text`.
    pub truncated: bool,
    pub image_count: u32,
    /// Every attachment, images included.
    pub attachment_count: u32,
}

impl InputPreview {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_text("preview", &self.text, MAX_INPUT_PREVIEW_BYTES, true)?;
        validate_attachment_counts(self.image_count, self.attachment_count)
    }
}

/// Images are attachments, so there are never more of them than of attachments.
pub fn validate_attachment_counts(
    image_count: u32,
    attachment_count: u32,
) -> Result<(), ValidationError> {
    if image_count > attachment_count || attachment_count > MAX_INPUT_ATTACHMENTS {
        return Err(ValidationError::OutOfRange {
            field: "attachment_count",
            reason: "image count exceeds attachment count or attachments are too many",
        });
    }
    Ok(())
}

/// What a committed-history row is. `Tool` rows carry a [`ToolCallView`] and `Artifacts` rows
/// an [`ArtifactPresentationView`]; no other role carries either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    Tool,
    /// Displayable reasoning of an accepted model response; never a reply.
    Reasoning,
    /// A core-written note about the run, such as a provider switch.
    Notice,
    /// A core-written failure of a request or of the run.
    Error,
    /// Artifacts the conversation owner presented; the row carries an
    /// [`ArtifactPresentationView`] and no content.
    Artifacts,
    /// Metadata marking a completed, persisted turn; not a message body.
    TurnBoundary,
    /// A divider marking that the conversation's history was replaced by a summary. The row
    /// carries a [`CompactionView`]; its content is the summary text.
    Compaction,
    /// An accepted scheduled input. The row carries its body and verified delivery metadata.
    Reminder,
    /// Input the run's user did not type: another agent's message, a delivery or a delegated
    /// task. The row carries an [`AgentInputView`].
    AgentInput,
}

/// Where the text of a [`MessageRole::AgentInput`] row came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentInputKind {
    TaskPrompt,
    LaneBrief,
    Handoff,
    Send,
    Reply,
    Steering,
    CompletionNotice,
    QuestionNotice,
    ParentAnswer,
    LaneAnswer,
    LaneNotification,
    WorkspaceUpdate,
    HarnessNotice,
    /// A kind this build does not know.
    #[serde(other)]
    Other,
}

/// What a [`MessageRole::AgentInput`] row shows besides its content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentInputView {
    pub kind: AgentInputKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// One line about the input; absent when the writer had nothing to build one from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_thread: Option<ThreadId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<LaneId>,
    /// The id of the delivered item, such as a message, question or notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    /// Present when the content is a shortened copy: the size of the full text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated_from_bytes: Option<ByteOffset>,
}

impl AgentInputView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        for (field, value, max) in [
            ("topic", &self.topic, MAX_NAME_BYTES),
            ("summary", &self.summary, MAX_TITLE_BYTES),
            ("item_id", &self.item_id, MAX_NAME_BYTES),
        ] {
            if let Some(value) = value {
                check_bytes(field, value, max, false)?;
            }
        }
        Ok(())
    }
}

/// What started the compaction a [`MessageRole::Compaction`] row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum CompactionOrigin {
    /// The context passed its threshold.
    Automatic,
    /// The person asked for it.
    Manual,
    /// The agent chose to.
    Agent,
    /// The conversation moved to another model.
    ModelSwitch,
    /// The core compacted the conversation while it waited for input, before its prompt
    /// cache expired. `delay_minutes` is the delay that was configured for the route when it
    /// started, not a measured wait.
    Idle { delay_minutes: u32 },
}

/// The facts a compaction row shows. The summary is the row's content, not part of this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionView {
    pub origin: CompactionOrigin,
    /// Estimated tokens of the context before and after the replacement.
    pub tokens_before: u64,
    pub tokens_after: u64,
    /// The operation, which joins the row to its live card
    /// ([`crate::namespaces::conversation::CompactionLiveView`]). Absent when the id is
    /// longer than a name may be: such an operation has no live card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// The context window the compaction measured against, in tokens.
    pub context_window_tokens: u64,
    /// The threshold it fired at, as a whole percent of the window.
    pub threshold_percent: u32,
    /// The messages replaced: from `range_start` (included) to `range_end` (excluded).
    pub range_start: u64,
    pub range_end: u64,
    /// The checkpoint that keeps the replaced context.
    pub checkpoint_id: String,
    /// `checkpoint_id` was cut to the length a name may have: it is not the checkpoint's id.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checkpoint_id_truncated: bool,
}

impl CompactionView {
    fn validate(&self) -> Result<(), ValidationError> {
        if let Some(operation) = &self.operation {
            check_bytes("operation", operation, MAX_NAME_BYTES, false)?;
        }
        check_bytes("checkpoint_id", &self.checkpoint_id, MAX_NAME_BYTES, true)
    }
}

/// A body stored apart from its message because it is large.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BodyRef {
    pub body_id: BodyId,
    pub total_bytes: ByteOffset,
}

/// Message text, inline when small and by reference otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum MessageContent {
    Inline { text: String },
    Body(BodyRef),
}

impl MessageContent {
    pub(crate) fn validate(&self, field: &'static str) -> Result<(), ValidationError> {
        match self {
            Self::Inline { text } => check_bytes(field, text, MAX_INLINE_MESSAGE_BYTES, true),
            Self::Body(_) => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Succeeded,
    Failed,
}

/// One finished tool call as committed history records it. The call's result is the
/// row's `content`; a call without output has empty content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallView {
    pub tool_name: String,
    /// Provider call id; together with the row's run it identifies the call.
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
    /// One line naming what the call acted on, absent when its arguments have no obvious subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_summary: Option<String>,
    /// The arguments as text; absent when the call's start was not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<MessageContent>,
    pub status: ToolCallStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Metadata the tool attached to its result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<MessageContent>,
}

impl ToolCallView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("tool_name", &self.tool_name, MAX_NAME_BYTES, false)?;
        check_bytes("call_id", &self.call_id, MAX_NAME_BYTES, false)?;
        if let Some(parent) = &self.parent_call_id {
            check_bytes("parent_call_id", parent, MAX_NAME_BYTES, false)?;
        }
        if let Some(summary) = &self.input_summary {
            check_bytes("input_summary", summary, MAX_TITLE_BYTES, false)?;
        }
        self.input
            .as_ref()
            .map_or(Ok(()), |input| input.validate("input"))?;
        self.detail
            .as_ref()
            .map_or(Ok(()), |detail| detail.validate("detail"))
    }
}

/// A message that is part of committed history. Streaming deltas are never exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommittedMessage {
    pub thread: ThreadId,
    pub run: RunId,
    /// Position within the run's committed history.
    pub index: Sequence,
    pub role: MessageRole,
    pub content: MessageContent,
    /// The submission this user row was accepted as: the id of the core's input receipt, which is
    /// the composer's `SendChat::submission_id` for a message a client sent. Present only on `User`
    /// rows read from an input receipt; absent on every other row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<SubmissionId>,
    /// Non-system messages through this turn; present exactly on `TurnBoundary`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_len: Option<MessageCount>,
    /// Present exactly on `Tool` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolCallView>,
    /// Present exactly on `Artifacts` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<Box<ArtifactPresentationView>>,
    /// Present exactly on `Compaction` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionView>,
    /// Present exactly on `Reminder` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reminder: Option<Box<ReminderDeliveryView>>,
    /// Present exactly on `AgentInput` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_input: Option<Box<AgentInputView>>,
}

impl CommittedMessage {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.content.validate("content")?;
        match (self.role, &self.agent_input) {
            (MessageRole::AgentInput, Some(input)) => input.validate()?,
            (MessageRole::AgentInput, None) => {
                return Err(ValidationError::Inconsistent {
                    field: "agent_input",
                    reason: "an agent input row must describe its source",
                });
            }
            (_, Some(_)) => {
                return Err(ValidationError::Inconsistent {
                    field: "agent_input",
                    reason: "only an agent input row describes a source",
                });
            }
            (_, None) => {}
        }
        if self.submission_id.is_some() && self.role != MessageRole::User {
            return Err(ValidationError::Inconsistent {
                field: "submission_id",
                reason: "only a user row is a submission",
            });
        }
        match (self.role, &self.reminder) {
            (MessageRole::Reminder, Some(delivery)) if delivery.receiver_run == self.run => {}
            (MessageRole::Reminder, _) | (_, Some(_)) => {
                return Err(ValidationError::Inconsistent {
                    field: "reminder",
                    reason: "only a reminder row describes delivery to its receiving run",
                });
            }
            (_, None) => {}
        }
        match (self.role, &self.compaction) {
            (MessageRole::Compaction, Some(compaction)) => {
                if self.tool.is_some() || self.presentation.is_some() || self.context_len.is_some()
                {
                    return Err(ValidationError::Inconsistent {
                        field: "compaction",
                        reason: "a compaction row carries nothing else",
                    });
                }
                return compaction.validate();
            }
            (MessageRole::Compaction, None) => {
                return Err(ValidationError::Inconsistent {
                    field: "compaction",
                    reason: "a compaction row must describe its compaction",
                });
            }
            (_, Some(_)) => {
                return Err(ValidationError::Inconsistent {
                    field: "compaction",
                    reason: "only a compaction row describes a compaction",
                });
            }
            (_, None) => {}
        }
        match (self.role, self.context_len) {
            (MessageRole::TurnBoundary, Some(count)) if count.get() > 0 => {
                if !matches!(&self.content, MessageContent::Inline { text } if text.is_empty()) {
                    return Err(ValidationError::Inconsistent {
                        field: "content",
                        reason: "a turn boundary has no content",
                    });
                }
            }
            (MessageRole::TurnBoundary, _) => {
                return Err(ValidationError::Inconsistent {
                    field: "context_len",
                    reason: "a turn boundary requires a positive context length",
                });
            }
            (_, Some(_)) => {
                return Err(ValidationError::Inconsistent {
                    field: "context_len",
                    reason: "only a turn boundary carries a context length",
                });
            }
            (_, None) => {}
        }
        match (&self.role, &self.presentation) {
            (MessageRole::Artifacts, Some(presentation)) => {
                if self.tool.is_some() {
                    return Err(ValidationError::Inconsistent {
                        field: "tool",
                        reason: "only a tool row describes a call",
                    });
                }
                if !matches!(&self.content, MessageContent::Inline { text } if text.is_empty()) {
                    return Err(ValidationError::Inconsistent {
                        field: "content",
                        reason: "an artifacts row has no content",
                    });
                }
                return presentation.validate();
            }
            (MessageRole::Artifacts, None) => {
                return Err(ValidationError::Inconsistent {
                    field: "presentation",
                    reason: "an artifacts row must describe its presentation",
                });
            }
            (_, Some(_)) => {
                return Err(ValidationError::Inconsistent {
                    field: "presentation",
                    reason: "only an artifacts row describes a presentation",
                });
            }
            (_, None) => {}
        }
        match (&self.role, &self.tool) {
            (MessageRole::Tool, Some(tool)) => tool.validate(),
            (MessageRole::Tool, None) => Err(ValidationError::Inconsistent {
                field: "tool",
                reason: "a tool row must describe its call",
            }),
            (_, Some(_)) => Err(ValidationError::Inconsistent {
                field: "tool",
                reason: "only a tool row describes a call",
            }),
            (_, None) => Ok(()),
        }
    }
}

/// One slice of a body. Offsets are in bytes and always fall on character
/// boundaries, so `text` is valid UTF-8 by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BodyChunk {
    pub body_id: BodyId,
    pub offset: ByteOffset,
    pub text: String,
    pub total_bytes: ByteOffset,
    /// Where the next chunk starts; absent at the end of the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<ByteOffset>,
}

impl BodyChunk {
    /// Cut the chunk starting at `offset`, at most `max_bytes` long, backing off
    /// to a character boundary. This is the one place that rule lives.
    pub fn slice(
        body_id: BodyId,
        body: &str,
        offset: ByteOffset,
        max_bytes: u32,
    ) -> Result<Self, ValidationError> {
        let range = chunk_range(body, offset, max_bytes)?;
        let (start, end) = (range.start, range.end);
        Ok(Self {
            body_id,
            offset,
            text: body[start..end].to_owned(),
            total_bytes: ByteOffset(body.len() as u64),
            next_offset: (end < body.len()).then_some(ByteOffset(end as u64)),
        })
    }

    pub fn validate(&self, max_chunk_bytes: u32) -> Result<(), ValidationError> {
        validate_text_chunk(
            self.offset,
            &self.text,
            self.total_bytes,
            self.next_offset,
            max_chunk_bytes,
        )
    }
}

pub(crate) fn chunk_range(
    body: &str,
    offset: ByteOffset,
    max_bytes: u32,
) -> Result<std::ops::Range<usize>, ValidationError> {
    if max_bytes < MIN_BODY_CHUNK_BYTES {
        return Err(ValidationError::OutOfRange {
            field: "max_bytes",
            reason: "smaller than one UTF-8 scalar",
        });
    }
    let start = usize::try_from(offset.get())
        .ok()
        .filter(|start| *start <= body.len())
        .ok_or(ValidationError::OutOfRange {
            field: "offset",
            reason: "beyond the end of the body",
        })?;
    if !body.is_char_boundary(start) {
        return Err(ValidationError::OutOfRange {
            field: "offset",
            reason: "not on a character boundary",
        });
    }
    let mut end = body.len().min(start.saturating_add(max_bytes as usize));
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    Ok(start..end)
}

pub(crate) fn validate_text_chunk(
    offset: ByteOffset,
    text: &str,
    total_bytes: ByteOffset,
    next_offset: Option<ByteOffset>,
    max_chunk_bytes: u32,
) -> Result<(), ValidationError> {
    check_bytes("text", text, max_chunk_bytes as usize, true)?;
    let end = offset
        .get()
        .checked_add(text.len() as u64)
        .ok_or(ValidationError::OutOfRange {
            field: "offset",
            reason: "offset plus chunk length overflows",
        })?;
    if end > total_bytes.get() {
        return Err(ValidationError::Inconsistent {
            field: "total_bytes",
            reason: "chunk extends past the end of the body",
        });
    }
    if text.is_empty() && next_offset.is_some() {
        // A reader following next_offset would loop without making progress.
        return Err(ValidationError::Inconsistent {
            field: "text",
            reason: "a chunk that is not the last must carry text",
        });
    }
    match next_offset {
        Some(next) if next.get() != end || end >= total_bytes.get() => {
            Err(ValidationError::Inconsistent {
                field: "next_offset",
                reason: "must equal the chunk end and lie inside the body",
            })
        }
        None if end != total_bytes.get() => Err(ValidationError::Inconsistent {
            field: "next_offset",
            reason: "missing before the end of the body",
        }),
        _ => Ok(()),
    }
}

impl ProjectSummary {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("display_name", &self.display_name, MAX_TITLE_BYTES, true)
    }
}

impl ThreadSummary {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("title", &self.title, MAX_TITLE_BYTES, true)?;
        if let Some(origin) = &self.branch_origin {
            origin.point.validate()?;
        }
        if let Some(progress) = &self.plan_progress
            && (progress.total == 0 || progress.completed > progress.total)
        {
            return Err(ValidationError::Inconsistent {
                field: "plan_progress",
                reason: "total must be at least 1 and at least completed",
            });
        }
        Ok(())
    }
}

impl ThreadView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.summary.validate()
    }
}

impl ApprovalView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("tool_name", &self.tool_name, MAX_NAME_BYTES, true)?;
        check_bytes("summary", &self.summary, MAX_INLINE_MESSAGE_BYTES, true)?;
        self.decided_by
            .as_ref()
            .map_or(Ok(()), Provenance::validate)
    }
}

impl InputReceipt {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.sent_by.validate()?;
        if self.not_delivered.is_some() && self.state != InputReceiptState::Dropped {
            return Err(ValidationError::OutOfRange {
                field: "not_delivered",
                reason: "only a dropped input has a reason it was not delivered",
            });
        }
        if let Some(preview) = &self.preview {
            if !matches!(
                self.state,
                InputReceiptState::Accepted
                    | InputReceiptState::Dropped
                    | InputReceiptState::Unknown
            ) {
                return Err(ValidationError::OutOfRange {
                    field: "preview",
                    reason: "only an input that can still be edited or restored has a preview",
                });
            }
            preview.validate()?;
        }
        Ok(())
    }
}
