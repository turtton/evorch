//! Lanes namespace: lane management (ADR 0044). The actor is attached by the
//! core's ingress, never sent by a client.
use crate::{
    handshake::{Capability, WireLimits},
    ids::{PageCursor, RunId, ThreadId},
    lane_attention::{
        LaneAttentionAction, LaneAttentionCursor, LaneAttentionSource, LaneId, LaneReadyState,
        LeadAttentionPage, sources_are_sorted,
    },
    lane_management::{
        CloseLane, LaneCloseRecordKind, LaneCloseResult, LaneManagementPolicy,
        LaneManagementResult, LaneManagementState, ManageLane, ManagedLanePolicy,
    },
    limits::{MAX_PAGE_SIZE, MAX_TITLE_BYTES},
    queries::PageRequest,
    refs::{ReportRefView, check_report_refs},
    validation::{ValidationError, check_bytes, check_count},
    views::Page,
    wire::{Revision, Sequence, UnixMillis},
};
use serde::{Deserialize, Serialize};

pub const COMMAND_OPERATIONS: &[&str] = &["manage_lane", "close_lane", "resume_lane_deliveries"];
/// `manage_lane`'s `request.action.type` values: the wire names of
/// [`LaneManagementAction`](crate::lane_management::LaneManagementAction)'s
/// variants (a test keeps the two in step).
pub const MANAGE_LANE_ACTIONS: &[&str] = &["set_policy", "detach", "reattach", "move"];
/// The tagged choice inside a command's payload that classification names.
pub const NESTED_COMMANDS: &[super::NestedOperation] = &[super::NestedOperation {
    operation: "manage_lane",
    pointer: "/request/action/type",
    known: MANAGE_LANE_ACTIONS,
}];
pub const QUERY_OPERATIONS: &[&str] = &[
    "get_lane_management",
    "get_thread_lane_management",
    "list_lanes",
    "get_lane",
    "get_lane_close_preview",
    "list_lead_attention",
    "list_lane_record_issues",
];
pub const EVENT_TYPES: &[&str] = &["lane_changed"];

/// Most attention entries one [`LaneDetail`] shows.
pub const MAX_LANE_DETAIL_ATTENTION: usize = 16;
/// Most acceptance criteria a [`LaneClosePreview`] shows.
pub const MAX_CLOSE_PREVIEW_CRITERIA: usize = 16;
/// Most artifact references a [`LaneClosePreviewReady`] lists; the rest are counted.
pub const MAX_CLOSE_PREVIEW_ARTIFACT_REFS: usize = 8;
/// Longest brief objective a [`LaneClosePreview`] carries, in bytes (cut, not refused).
pub const MAX_CLOSE_PREVIEW_OBJECTIVE_BYTES: usize = 4096;
/// Longest criterion or artifact reference in a [`LaneClosePreview`], in bytes.
pub const MAX_CLOSE_PREVIEW_ITEM_BYTES: usize = 512;
/// The most threads a lane change names besides its lane thread and current lead.
pub const MAX_LANE_EVENT_THREADS: usize = 4;
/// Longest stored event kind a [`LaneNoticeIssue`] names.
pub const MAX_LANE_NOTICE_KIND_BYTES: usize = 64;
/// Longest reason of a [`LaneWithdrawalNotice::Unreachable`].
pub const MAX_LANE_WITHDRAWAL_REASON_BYTES: usize = 256;

/// Whether a lane's root run was ever started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneStartState {
    NotStarted,
    /// A cancelled or locally failed creation; never recovered automatically.
    StartBlocked,
    /// Stopped by the operator before the root started; resumable.
    OperatorStopped,
    Started,
}

/// What the lane itself reported last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneReportStatus {
    Working,
    Waiting,
    Blocked,
    Ready,
    Failed,
}

/// The close that stands for a managed lane now, as the ledger records it. It is a record of
/// a judgement, never a state of any run: a later Report lifts it, and the lane then reads as
/// active again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneCurrentClose {
    pub close_id: String,
    pub kind: LaneCloseRecordKind,
    /// The Ready the close was about; none for a human close without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_seq: Option<Sequence>,
}

/// One lane as a listing shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneSummary {
    pub lane_id: LaneId,
    pub thread_id: ThreadId,
    /// The lead that manages the lane now; absent once detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_thread_id: Option<ThreadId>,
    pub policy: LaneManagementPolicy,
    /// The revision a management action must name: an older one is refused.
    pub management_revision: Revision,
    pub brief_revision: Revision,
    /// The start of the objective: a preview, not the brief.
    pub objective_preview: String,
    /// The current root run; absent until the first start. A run that is not
    /// this one is an older incarnation and is never a target of an action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_run: Option<RunId>,
    /// 0 until the root started, then raised by every start or restart.
    pub generation: Revision,
    pub start: LaneStartState,
    pub last_activity_at: UnixMillis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_report_status: Option<LaneReportStatus>,
    /// The lane reported, but its latest report is stored in a form this core cannot read, so
    /// `latest_report_status` is absent although this is not "no report yet". Only this lane is
    /// affected. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub latest_report_unreadable: bool,
    /// The sequence of the latest report; absent when there is no report, after a dismissed
    /// resume notice, and when the report is unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_report_seq: Option<Sequence>,
    /// The start of that report's summary (at most 256 bytes, cut on a character boundary);
    /// present exactly when `latest_report_seq` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_report_preview: Option<String>,
    /// The close that stands now; absent when none, once a Report lifted it, and for a
    /// detached lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_close: Option<LaneCurrentClose>,
    /// Changes with anything above; compare for equality only.
    pub revision: Revision,
}

/// Longest `latest_report_preview`, in bytes.
pub const MAX_LATEST_REPORT_PREVIEW_BYTES: usize = 256;

impl LaneSummary {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes(
            "objective_preview",
            &self.objective_preview,
            MAX_TITLE_BYTES,
            true,
        )?;
        if let Some(preview) = &self.latest_report_preview {
            check_bytes(
                "latest_report_preview",
                preview,
                MAX_LATEST_REPORT_PREVIEW_BYTES,
                true,
            )?;
        }
        let inconsistent = |reason| ValidationError::Inconsistent {
            field: "latest_report_seq",
            reason,
        };
        if self.latest_report_seq.is_some() != self.latest_report_status.is_some() {
            return Err(inconsistent(
                "the report sequence and status are present together",
            ));
        }
        if self.latest_report_preview.is_some() != self.latest_report_seq.is_some() {
            return Err(inconsistent(
                "the report preview and sequence are present together",
            ));
        }
        if self.latest_report_unreadable && self.latest_report_seq.is_some() {
            return Err(inconsistent("an unreadable report has no sequence"));
        }
        Ok(())
    }
}

/// Most artifact references a [`LaneReportView`] lists.
pub const MAX_LANE_REPORT_REFS: usize = 8;
/// Longest text of one [`LaneReportRefView`], in bytes.
pub const MAX_LANE_REPORT_REF_BYTES: usize = 512;

/// An artifact reference of a lane's report, as the lane reported it: a claim. Nothing opens or
/// fetches it; [`ReportRefView`] carries what the core verified about an artifact or a pull
/// request claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LaneReportRefView {
    Artifact {
        id: String,
    },
    PullRequest {
        repo: String,
        #[serde(with = "crate::wire")]
        number: u64,
    },
    Path {
        path: String,
    },
    Url {
        url: String,
    },
    /// Stored by an earlier version as a plain string; shown as text.
    Text {
        text: String,
    },
}

impl LaneReportRefView {
    /// The wire's rule for a claim: its text is not empty and at most
    /// [`MAX_LANE_REPORT_REF_BYTES`].
    pub fn check(&self) -> Result<(), ValidationError> {
        let text = match self {
            Self::Artifact { id } => id,
            Self::PullRequest { repo, .. } => repo,
            Self::Path { path } => path,
            Self::Url { url } => url,
            Self::Text { text } => text,
        };
        check_bytes("artifact_refs", text, MAX_LANE_REPORT_REF_BYTES, false)
    }
}

/// The latest report of a lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneReportView {
    pub seq: Sequence,
    pub status: LaneReportStatus,
    pub summary: String,
    pub needs_human: bool,
    /// The references the lane reported, in order; with `unreadable_refs` at most
    /// [`MAX_LANE_REPORT_REFS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<ReportRefView>,
    /// Stored references of this report that cannot be shown as they were written, so they
    /// are left out of `artifact_refs`.
    #[serde(default, skip_serializing_if = "crate::views::is_zero")]
    pub unreadable_refs: u32,
    /// The management revision the lane had when it reported.
    pub management_revision: Revision,
    /// The brief revision the lane had *received* when it reported. A Ready
    /// refers to this one, not to the lane's current brief.
    pub brief_revision: Revision,
    pub created_at: UnixMillis,
}

/// What the lane's last Ready claims and where its verification stands. It never
/// stops the lead from closing: closing has no gate of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneReadyView {
    pub report_seq: Sequence,
    /// The brief revision the Ready was reported against.
    pub brief_revision: Revision,
    /// The brief changed after that Ready.
    pub brief_changed_since: bool,
    pub readiness: LaneReadyState,
}

/// Why a lane wants its lead's attention, in short.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneAttentionTag {
    QuestionPending,
    Blocked,
    Failed,
    RestoreFailed,
    ReadyUnclosed,
    QuestionCapacityBlocked,
    WakeSuppressed,
    StopPending,
    Stall,
}

/// One entry of a lane's attention list. The full item is the attention
/// read model's; this is what a detail shows beside the lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneAttentionBrief {
    pub tag: LaneAttentionTag,
    pub summary: String,
    pub revision: Revision,
    pub since: UnixMillis,
    pub available_actions: Vec<LaneAttentionAction>,
}

/// Notices held for the lane's lead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneDeliveryView {
    /// A Stop on the lead holds notices that are not lost; resuming delivers them.
    pub held: bool,
    /// How many notices are held (saturating); 0 when none or unknown.
    pub pending_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneDetail {
    pub summary: LaneSummary,
    /// The management revision at which the lane became independent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_since_management_revision: Option<Revision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_report: Option<LaneReportView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<LaneReadyView>,
    pub delivery: LaneDeliveryView,
    pub attention: Vec<LaneAttentionBrief>,
    /// Sources of this lane's attention, or of this detail's auxiliary reads (the current
    /// close → `report`, the lead's delivery destination → `delivery`), that could not be
    /// read. The value depending on it is absent; everything else is complete. Sorted and
    /// unique; omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attention_unreadable: Vec<LaneAttentionSource>,
}

impl LaneDetail {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.summary.validate()?;
        if let Some(report) = &self.latest_report {
            check_bytes("summary", &report.summary, MAX_TITLE_BYTES, true)?;
            check_report_refs(&report.artifact_refs, report.unreadable_refs)?;
        }
        check_count("attention", self.attention.len(), MAX_LANE_DETAIL_ATTENTION)?;
        for item in &self.attention {
            check_bytes("summary", &item.summary, MAX_TITLE_BYTES, true)?;
        }
        if !sources_are_sorted(&self.attention_unreadable) {
            return Err(ValidationError::Inconsistent {
                field: "attention_unreadable",
                reason: "sources must be sorted and unique",
            });
        }
        Ok(())
    }
}

/// How a Ready's fixed artifact revision is spelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneArtifactRevisionKind {
    CommitSha,
    Sha256,
}

/// The fixed artifact revision a Ready names, exactly as the lane reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneArtifactRevisionView {
    pub kind: LaneArtifactRevisionKind,
    pub value: String,
}

/// The Ready a close would be about, as the lane reported it. Nothing here is checked
/// against Git, GitHub or the artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneClosePreviewReady {
    pub report_seq: Sequence,
    /// The brief revision the Ready was reported for. A Ready for an earlier brief than
    /// [`LaneClosePreview::brief_revision`] is for reference only.
    pub brief_revision: Revision,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_revision: Option<LaneArtifactRevisionView>,
    /// At most [`MAX_CLOSE_PREVIEW_ARTIFACT_REFS`] of the references, in the order reported.
    pub artifact_refs: Vec<String>,
    /// How many references the Ready names in all.
    pub artifact_ref_count: u32,
}

/// What a person reads before ending a managed lane, from one snapshot of the ledger, with
/// the revisions a [`CloseLane`] must name. Read only: no part of it is a condition of the
/// close, and a close stops no run and deletes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneClosePreview {
    pub lane_id: LaneId,
    pub thread_id: ThreadId,
    /// The start of the brief's objective, cut at [`MAX_CLOSE_PREVIEW_OBJECTIVE_BYTES`].
    pub objective: String,
    pub acceptance_criteria: Vec<String>,
    pub brief_revision: Revision,
    /// The revisions `CloseLane` compares; send these, not newer ones.
    pub management_revision: Revision,
    pub request_revision: Revision,
    /// The latest report when it is a Ready for the current management.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<LaneClosePreviewReady>,
    /// Questions raised by the lane's own runs that nobody has answered (saturating). A close
    /// leaves them open.
    pub open_question_count: u32,
    /// A run of the lane's thread is working now (not idle between turns, not finished). A
    /// close does not stop it.
    pub running: bool,
    /// The close that stands now, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_close: Option<LaneCurrentClose>,
}

impl LaneClosePreview {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_bytes(
            "objective",
            &self.objective,
            MAX_CLOSE_PREVIEW_OBJECTIVE_BYTES,
            true,
        )?;
        check_count(
            "acceptance_criteria",
            self.acceptance_criteria.len(),
            MAX_CLOSE_PREVIEW_CRITERIA,
        )?;
        for item in &self.acceptance_criteria {
            check_bytes(
                "acceptance_criteria",
                item,
                MAX_CLOSE_PREVIEW_ITEM_BYTES,
                true,
            )?;
        }
        if let Some(ready) = &self.ready {
            check_bytes("summary", &ready.summary, MAX_TITLE_BYTES, true)?;
            check_count(
                "artifact_refs",
                ready.artifact_refs.len(),
                MAX_CLOSE_PREVIEW_ARTIFACT_REFS,
            )?;
            for item in &ready.artifact_refs {
                check_bytes("artifact_refs", item, MAX_CLOSE_PREVIEW_ITEM_BYTES, true)?;
            }
            if let Some(revision) = &ready.artifact_revision {
                check_bytes(
                    "artifact_revision",
                    &revision.value,
                    MAX_CLOSE_PREVIEW_ITEM_BYTES,
                    true,
                )?;
            }
        }
        Ok(())
    }
}

/// The lanes a lead manages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListLanes {
    pub lead_thread: ThreadId,
    /// Only lanes under this policy; absent for every managed lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<ManagedLanePolicy>,
    /// List the detached lanes (no lead manages them) that `lead_thread` can find again,
    /// instead of the lanes it manages: those opened from it and those it managed last
    /// (the lead of the lane's latest reattach or move). `policy` does not apply: every one of them
    /// is detached. A detached lane is in no lead's managed list, so this is how a client
    /// finds it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detached: bool,
    #[serde(default)]
    pub page: PageRequest,
}

/// One page of the attention of every lane a lead manages (the reply is
/// [`LanesReply::LeadAttention`]). Start without `after` and continue with the page's
/// `next_after`; a cursor of another lead, or one this core did not issue, is a `conflict`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListLeadAttention {
    pub lead_thread: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<LaneAttentionCursor>,
}

/// Deliver the notices held for a lane's lead again. A human action; both
/// expectations are checked under the current state, so a request made against
/// an older lead, root run or management revision is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeLaneDeliveries {
    pub lane_id: LaneId,
    pub expected_management_revision: Revision,
    pub lead_thread_id: ThreadId,
    pub expected_lead_root_run_id: RunId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneDeliveriesResumed {
    pub lane_id: LaneId,
    pub lead_thread_id: ThreadId,
    pub root_run_id: RunId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LanesCommand {
    ManageLane(ManageLane),
    CloseLane(CloseLane),
    ResumeLaneDeliveries(ResumeLaneDeliveries),
}

impl LanesCommand {
    pub fn required_capability(&self) -> Capability {
        Capability::Commands
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::ManageLane(_) | Self::ResumeLaneDeliveries(_) => Ok(()),
            Self::CloseLane(close) => close.validate(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LanesResult {
    Managed(LaneManagementResult),
    Closed(LaneCloseResult),
    DeliveriesResumed(LaneDeliveriesResumed),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LanesQuery {
    GetLaneManagement {
        lane_id: LaneId,
    },
    /// The management state of the lane that owns `thread_id` (a drag in the sidebar knows
    /// the thread, not the lane). The reply is [`LanesReply::LaneManagement`].
    GetThreadLaneManagement {
        thread_id: ThreadId,
    },
    ListLanes(ListLanes),
    GetLane {
        lane_id: LaneId,
    },
    /// What a person reads before closing or discarding a managed lane, with the revisions
    /// the `close_lane` command must name.
    GetLaneClosePreview {
        lane_id: LaneId,
    },
    ListLeadAttention(ListLeadAttention),
    /// The lane records of a thread that the core cannot vouch for. The reply is
    /// [`LanesReply::LaneRecordIssues`].
    ListLaneRecordIssues(ListLaneRecordIssues),
}

impl LanesQuery {
    pub fn required_capability(&self) -> Capability {
        Capability::Queries
    }

    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::GetLaneManagement { .. }
            | Self::GetThreadLaneManagement { .. }
            | Self::GetLane { .. }
            | Self::GetLaneClosePreview { .. }
            | Self::ListLeadAttention(_) => Ok(()),
            Self::ListLanes(q) => q.page.validate(),
            Self::ListLaneRecordIssues(q) => q.page.validate(),
        }
    }
}

/// The lane records addressed to `thread`, or of a lane it leads or is, that the core finds a
/// problem with. Reading changes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListLaneRecordIssues {
    pub thread: ThreadId,
    #[serde(default)]
    pub page: PageRequest,
}

/// One record with a problem. It names no notice or thread and carries no content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneRecordIssue {
    /// Absent when the stored id cannot be shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_id: Option<LaneId>,
    pub issue: LaneRecordIssueKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LaneRecordIssueKind {
    /// A stored lane notice.
    Notice(LaneNoticeIssue),
    /// Undelivered instructions that were withdrawn.
    InstructionsWithdrawn(LaneWithdrawalRecord),
    /// A record of a withdrawal that the core cannot read.
    UnreadableWithdrawalRecord(UnreadableLaneWithdrawalRecord),
}

/// A stored lane notice that the current checks find a problem with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneNoticeIssue {
    /// The stored event kind; absent when it cannot be shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The instruction the notice carries, as the instruction ledger numbers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_seq: Option<Sequence>,
    pub reason: LaneNoticeProblem,
    pub state: LaneNoticeState,
    pub receipt: LaneNoticeReceipt,
    /// It is the oldest pending instruction of its lane and more are pending after it.
    /// Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub holds_back_instructions: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneNoticeProblem {
    /// This core cannot read it.
    Unreadable,
    /// Its kind is one this core does not know.
    UnknownKind,
    /// It does not match its record.
    Mismatch,
    /// It belongs to an earlier management revision of the lane.
    StaleRevision,
    /// Another notice holds its receipt id.
    ReceiptConflict,
    /// Its receipt cannot be proven.
    ReceiptUnproven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneNoticeState {
    Pending,
    Acknowledged,
    Retired,
    /// An instruction withdrawn before it was received.
    Withdrawn,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneNoticeReceipt {
    /// It has no receipt marker; that does not prove it was never received.
    NotReceived,
    Received,
    /// It has a receipt marker that no receipt proves.
    ReceivedUnproven,
}

/// Undelivered instructions of a lane that the core withdrew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneWithdrawalRecord {
    pub withdrawn_instructions: u32,
    pub cause: LaneWithdrawalCause,
    /// The management revision right after the change that withdrew them.
    pub change_revision: Revision,
    pub recorded_at: UnixMillis,
    /// Whether the lane's lead was told.
    pub notice: LaneWithdrawalNotice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneWithdrawalCause {
    ManagementChange,
    UpdateClosedLane,
    UpdateEarlierManagement,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LaneWithdrawalNotice {
    NotYet,
    Sent,
    Unreachable {
        /// At most [`MAX_LANE_WITHDRAWAL_REASON_BYTES`].
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnreadableLaneWithdrawalRecord {}

impl LaneRecordIssue {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match &self.issue {
            LaneRecordIssueKind::Notice(LaneNoticeIssue {
                kind: Some(kind), ..
            }) => {
                check_bytes("kind", kind, MAX_LANE_NOTICE_KIND_BYTES, false)?;
                if kind
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
                {
                    Ok(())
                } else {
                    Err(ValidationError::InvalidChars { field: "kind" })
                }
            }
            LaneRecordIssueKind::InstructionsWithdrawn(LaneWithdrawalRecord {
                notice: LaneWithdrawalNotice::Unreachable { reason },
                ..
            }) => check_bytes("reason", reason, MAX_LANE_WITHDRAWAL_REASON_BYTES, true),
            _ => Ok(()),
        }
    }
}

/// Most lanes an [`UnreadableLanes`] names; the rest are only counted.
pub const MAX_UNREADABLE_LANES: usize = 4;

/// Lanes a listing left out because their stored row could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnreadableLanes {
    /// At most [`MAX_UNREADABLE_LANES`] of them.
    pub lane_ids: Vec<LaneId>,
    /// Lanes left out that are not named: past the cap, or with an id that cannot be shown.
    #[serde(default)]
    pub omitted: u32,
}

/// One page of [`ListLanes`]: a [`Page`] of summaries, and the lanes it could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LanePage {
    pub items: Vec<LaneSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<PageCursor>,
    pub snapshot_revision: Revision,
    /// Absent when every lane could be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable_lanes: Option<UnreadableLanes>,
}

impl From<Page<LaneSummary>> for LanePage {
    fn from(page: Page<LaneSummary>) -> Self {
        Self {
            items: page.items,
            next_cursor: page.next_cursor,
            snapshot_revision: page.snapshot_revision,
            unreadable_lanes: None,
        }
    }
}

impl LanePage {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("items", self.items.len(), MAX_PAGE_SIZE as usize)?;
        self.items.iter().try_for_each(LaneSummary::validate)?;
        if let Some(unreadable) = &self.unreadable_lanes {
            check_count("lane_ids", unreadable.lane_ids.len(), MAX_UNREADABLE_LANES)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LanesReply {
    LaneManagement(LaneManagementState),
    Lanes(LanePage),
    Lane(Box<LaneDetail>),
    LaneClosePreview(Box<LaneClosePreview>),
    LeadAttention(Box<LeadAttentionPage>),
    LaneRecordIssues(Page<LaneRecordIssue>),
}

impl LanesReply {
    pub fn validate(&self, limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::LaneManagement(_) => Ok(()),
            Self::Lanes(page) => page.validate(),
            Self::Lane(lane) => lane.validate(),
            Self::LaneClosePreview(preview) => preview.validate(),
            Self::LeadAttention(page) => page.validate(),
            Self::LaneRecordIssues(page) => {
                check_count("items", page.items.len(), MAX_PAGE_SIZE as usize)?;
                page.items.iter().try_for_each(LaneRecordIssue::validate)
            }
        }?;
        super::browser::validate_wire_size(self, limits)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum LanesEvent {
    /// A lane changed (its management, brief, root run or reports). `also_for` names the
    /// threads that show the lane without being its lane thread or current lead (the leads
    /// that find it again once detached, including the lead that just detached it), so a
    /// scoped subscription to any of them receives the change.
    LaneChanged {
        lane: LaneSummary,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        also_for: Vec<ThreadId>,
    },
}

impl LanesEvent {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::LaneChanged { lane, also_for } => {
                check_count("also_for", also_for.len(), MAX_LANE_EVENT_THREADS)?;
                lane.validate()
            }
        }
    }
}
