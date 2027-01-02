//! Durable lane routing/delivery contracts (ADR 0044 Phase 1c).
//!
//! All clocks are caller supplied Unix nanoseconds. Runtime authenticates callers,
//! resolves and validates current root bindings around these APIs.
//! A successful source write is not delivery: snapshot + receipt precedes ACK.

pub use event_bus::lane::{
    ArtifactRevision, LaneDeliveryBinding, LaneNotification, LaneNotificationKind,
    QuestionRequester, QuestionResponder, QuestionRouting, WithdrawalCause,
};
use serde::{Deserialize, Serialize};

/// The stored kind of [`LaneNotificationKind::InstructionsWithdrawn`], in the outbox and in a
/// cluster's journal.
pub const INSTRUCTIONS_WITHDRAWN: &str = "instructions_withdrawn";
pub const LANE_DELIVERY_PAGE_MAX: usize = 20;
pub const LANE_DELIVERY_PAGE_BYTES: usize = 16 * 1024;
/// Most bytes of one `lane_questions` page. It is larger than a delivery page so that one
/// question at the `ask_user` limits still fits a page of its own when every byte of its
/// texts takes two bytes in JSON (quotes, backslashes, newlines): about 20 KiB. A page keeps
/// 1 KiB of headroom. A group too large for its notice is summarized there and read here.
pub const LANE_QUESTIONS_PAGE_BYTES: usize = 24 * 1024;
/// Reserve the batch header, conditional headers and separators independently of
/// the JSON references. This retains the original reference budget for PR notices. The
/// reserve also holds the decode flag ([`LANE_REPORT_DECODE_MARK`]) every reference of a page
/// may carry.
pub const LANE_DELIVERY_HEADER_RESERVE_BYTES: usize = 1024;
/// Added before the closing brace of a reference line whose report cannot be decoded, so the
/// lead can tell a report that is unreadable from one that was merely left out of the budget.
pub const LANE_REPORT_DECODE_MARK: &str = r#","report_err":"decode""#;
/// Per Closed notice: the line, with its newline, that says how many undelivered instructions
/// the close withdrew.
pub const LANE_CLOSE_WITHDRAWAL_RESERVE_BYTES: usize = 256;
/// Per forwarded user answer: presentation overhead excluding the raw text.
pub const LANE_USER_ANSWER_FRAME_RESERVE_BYTES: usize = 128;
/// Longest line that presents a question group with its notice.
pub const LANE_QUESTION_GROUP_PRESENTATION_MAX_BYTES: usize = 10 * 1024;
// A claim of that line alone (with its newline, the largest notice payload and the framing of
// the reference list) always fits a page.
const _: () = assert!(
    LANE_QUESTION_GROUP_PRESENTATION_MAX_BYTES + 1 + 4096 + 16
        <= LANE_DELIVERY_PAGE_BYTES - LANE_DELIVERY_HEADER_RESERVE_BYTES
);
pub const LANE_NO_PROGRESS_LIMIT: u32 = 20;

/// One lane notice that the current checks find a problem with, as
/// [`crate::Database::lane_record_issues`] lists it. It names no notification or thread and
/// carries no content: a value that is not safe to show is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRecordIssueRow {
    pub lane_id: Option<String>,
    /// The stored event kind.
    pub kind: Option<String>,
    /// The sequence number of the instruction ledger entry the notice is linked to.
    pub instruction_seq: Option<u64>,
    pub problem: LaneNoticeProblem,
    pub state: LaneNoticeState,
    pub receipt: LaneNoticeReceipt,
    /// It is the oldest pending instruction of its lane and more are pending after it.
    pub holds_back_instructions: bool,
}

/// The longest reason a withdrawal record is shown with.
pub const MAX_LANE_WITHDRAWAL_REASON: usize = 256;

/// One withdrawal record of a lane, as [`crate::Database::lane_withdrawal_records`] lists it. A
/// lane ID that is not safe to show is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneWithdrawalRow {
    Record {
        lane_id: Option<String>,
        withdrawn_instructions: u64,
        cause: WithdrawalCause,
        change_revision: u64,
        recorded_at_ns: i64,
        notice: LaneWithdrawalRowNotice,
    },
    /// A record with a column this build cannot read or show.
    Unreadable { lane_id: Option<String> },
}

/// Whether the lead of a withdrawal record was told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneWithdrawalRowNotice {
    NotYet,
    Sent,
    Unreachable { reason: String },
}

/// Why a lane notice is listed. The last three apply to pending notices only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneNoticeProblem {
    /// A column or the payload does not decode.
    Unreadable,
    /// An event kind this build does not know.
    UnknownKind,
    /// The payload does not match its row or its instruction ledger entry.
    Mismatch,
    /// It belongs to an earlier management revision of the lane.
    StaleRevision,
    /// Another notice holds its receipt ID.
    ReceiptConflict,
    /// It holds a receipt ID that no receipt proves.
    ReceiptUnproven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneNoticeState {
    Pending,
    Acknowledged,
    Retired,
    /// A retired instruction that was never received.
    Withdrawn,
    Unknown,
}

/// What the receipt column says; no receipt ID does not prove that nothing was received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneNoticeReceipt {
    NotReceived,
    Received,
    ReceivedUnproven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuestionCapacity {
    /// The request would exceed the recipient's quota for unanswered questions.
    Requester,
}
impl QuestionCapacity {
    pub const fn limit(self) -> u32 {
        match self {
            Self::Requester => 32,
        }
    }
}

/// One diagnostic slot per lane, overwritten/aggregated, never an append-only log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionCapacityBlocked {
    /// Exact recipient whose owned + inherited quota rejected creation.
    pub requester_run_id: String,
    pub capacity: QuestionCapacity,
    pub attempts: u64,
    pub first_at_ns: i64,
    pub last_at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneQuestionCreated<T = Box<event_bus::UserQuestion>> {
    Created(T),
    CapacityBlocked(QuestionCapacityBlocked),
}

/// Identifies a currently bound destination root; never execution authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneDeliveryOwner {
    pub root_run_id: String,
    pub generation: u64,
}

/// Durable destination binding, readable after restart or a lost bind reply.
/// This is an observation for CAS, never an ownership permit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneDeliveryDestination {
    pub thread_id: String,
    pub epoch: u64,
    pub stopped: bool,
    pub owner: Option<LaneDeliveryOwner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneDeliveryClaim<N = LaneNotification> {
    pub destination_thread_id: String,
    pub destination_epoch: u64,
    pub claim_epoch: u64,
    pub token: String,
    pub lease_until_ns: i64,
    pub owner: LaneDeliveryOwner,
    /// A completed-root wake, fixed from the claim request. Active deliveries
    /// do not count toward the per-source automatic-wake guard.
    pub completed_root_wake: bool,
    pub notifications: Vec<N>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneDeliveryNack {
    UnknownThread,
    BindingConflict,
    Stopped,
    RestoreFailed,
    /// The destination's saved ToolsWaiting wait can only be continued from the
    /// lane's chat (a human Resume); an automatic wake neither aborts the wait nor
    /// restores the history. Never retried: one actual failure suppresses it.
    ChatResumeRequired,
    /// An `Activated` recovery claim names the destination root's current execution: an
    /// automatic wake never runs it, and only a human's explicit continuation of the lane
    /// chat does. Never retried: one actual refusal suppresses it.
    ActivatedClaimRequiresChatResume,
    /// The provider the destination's root runs on is not set up, so its run was refused before
    /// it started (see `event_bus::setup_required`). Never retried: one actual refusal suppresses
    /// it, and only a human's explicit continuation of the lane chat, after the set-up, resumes it.
    SetupRequired,
    StorageFailed,
    /// The referenced PR body is absent or cannot fit the immutable input batch.
    PayloadUnavailable,
}

/// Rebinding the root never implicitly resumes a stopped destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneDestinationAction {
    Bind,
    Stop,
    ExplicitUserResume,
    /// [`Self::ExplicitUserResume`] made by a human's explicit continuation of the
    /// destination's own chat: the chat's Resume, or a message the human sends in it. It
    /// also uses up the notice of an `activated_claim_requires_chat_resume` failure of
    /// this destination in the same transaction. A delivery-only Resume never does.
    ExplicitChatContinuation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneClaimResult<N = LaneNotification> {
    Claimed(LaneDeliveryClaim<N>),
    Empty,
    Busy,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneClaimRequest {
    pub destination_thread_id: String,
    pub expected_destination_epoch: u64,
    pub owner: LaneDeliveryOwner,
    pub token: String,
    pub now_ns: i64,
    pub lease_until_ns: i64,
    /// False for a completed root when only milestones/interventions are pending.
    pub allow_non_waking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LaneWakeGuard {
    pub revision: u64,
    pub no_progress_batches: u32,
    pub artifact_fingerprint: Option<String>,
    pub failure_episode: Option<String>,
    /// Stable causal wake-batch ID, retained across receipt/ACK retries.
    pub last_wake_batch_id: Option<String>,
    pub suppressed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneGuardSignal {
    WakeBatch {
        batch_id: String,
    },
    TerminalArtifact {
        revision: Option<ArtifactRevision>,
        failure_episode: Option<String>,
    },
    RealUserInput,
    ExplicitUserResume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneQuestionPage {
    pub questions: Vec<event_bus::UserQuestion>,
    pub next_cursor: Option<LaneQuestionCursor>,
    pub has_more: bool,
    /// Lanes with unanswered questions stored before groups, which nobody can read or
    /// answer: the lane has to ask again. Only the first page lists them.
    pub unreadable_pending: Vec<UnreadableLaneQuestions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadableLaneQuestions {
    pub lane_id: String,
    pub count: u32,
}

/// Opaque page continuation; management changes make it stale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneQuestionCursor {
    pub lead_thread_id: String,
    pub management_fingerprint: String,
    pub snapshot_max_rowid: i64,
    pub after_question_id: String,
}

/// The lead's decision on one whole question group. The returned projections must be
/// published as UserQuestionUpdated after commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneGroupMutation {
    pub lane_id: String,
    pub group_id: String,
    pub lead_thread_id: String,
    pub expected_management_revision: u64,
    pub expected_routing_revision: u64,
    pub operation_id: String,
    pub action: LaneGroupAction,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneGroupAction {
    /// One answer per member, as (question ID, text).
    Answer {
        answers: Vec<(String, String)>,
        origin: event_bus::AnswerOrigin,
    },
    RouteToUser {
        note: Option<String>,
    },
}

/// Longest lead note saved with a route to the user.
pub const MAX_LEAD_NOTE_BYTES: usize = 2048;

/// One member of a [`LaneGroupMutation`]; the member-level step of a single commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneQuestionMutation {
    pub lane_id: String,
    pub question_id: String,
    pub lead_thread_id: String,
    pub expected_management_revision: u64,
    pub expected_routing_revision: u64,
    pub operation_id: String,
    pub action: LaneQuestionAction,
    pub at_ns: i64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaneQuestionAction {
    RouteToUser {
        #[serde(default)]
        note: Option<String>,
    },
    Answer {
        text: String,
        origin: event_bus::AnswerOrigin,
    },
}

/// A lead's hand-over of a question to the user, read from the route's recorded operation
/// (not from the route's revisions, which a later management change may rewrite).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneQuestionForwarding {
    pub lead_thread_id: String,
    /// The management revision the lead handed it over under.
    pub management_revision: u64,
    /// The routing revision before the hand-over.
    pub routing_revision_before: u64,
}

/// Read-only observations for a host that shows delivery state. Writes, claims and
/// resumes stay with the runtime; these never change a lane's place or its guard.
impl crate::Database {
    /// The lane's durable wake guard (`suppressed` once the no-progress limit is hit).
    ///
    /// # Errors
    /// Returns an error if the lane is unknown or SQLite access or decoding fails.
    pub fn lane_wake_guard(&self, lane_id: &str) -> Result<LaneWakeGuard, crate::StorageError> {
        crate::repo::lane_delivery::guard(&self.conn, lane_id)
    }

    /// The lane's single bounded `question_capacity_blocked` diagnostic, if any.
    ///
    /// # Errors
    /// Returns an error if the lane is unknown or SQLite access or decoding fails.
    pub fn lane_question_capacity_diagnostic(
        &self,
        lane_id: &str,
    ) -> Result<Option<QuestionCapacityBlocked>, crate::StorageError> {
        crate::repo::lane_delivery::capacity_diagnostic(&self.conn, lane_id)
    }

    /// The durable destination binding of `thread_id` (a lead), including Stop.
    ///
    /// # Errors
    /// Returns an error if SQLite access or decoding fails.
    pub fn lane_delivery_destination(
        &self,
        thread_id: &str,
    ) -> Result<Option<LaneDeliveryDestination>, crate::StorageError> {
        crate::repo::lane_delivery::destination(&self.conn, thread_id)
    }
}

/// Maximum number of actual failed restores of one unchanged source.
pub const LANE_RESTORE_FAILURE_LIMIT: u32 = 3;
/// Failure class and report `reason_code` of a wake that needs the lane chat's Resume.
pub const CHAT_RESUME_REQUIRED: &str = "chat_resume_required";
/// Failure class and report `reason_code` of a wake an `Activated` recovery claim refuses.
pub const ACTIVATED_CLAIM_REQUIRES_CHAT_RESUME: &str = "activated_claim_requires_chat_resume";
/// Failure class and report `reason_code` of a wake whose provider is not set up.
pub const SETUP_REQUIRED: &str = "setup_required";
/// `reason_code` of the Failed Harness report of a restore whose cloud recovery state needs a
/// person's attention (ADR 0056 §10). A recovery diagnostic, never work progress.
pub const CLOUD_RECOVERY_ATTENTION: &str = "cloud_recovery_attention";
/// `reason_code` of the Failed Harness report a run that ended in error leaves on its lane.
pub const RUNTIME_FAILED: &str = "runtime_failed";
/// Summary of the Failed report of a restore failure whose cause the runtime did not name.
pub const RESTORE_FAILED_SUMMARY: &str = "Runtime recovery failed; inspect the recovery episode.";
/// Longest part of a refusal reason that goes into [`restore_refused_summary`], so the whole
/// summary stays within `LANE_SUMMARY_MAX_BYTES`.
const RESTORE_REFUSAL_MAX_BYTES: usize = 640;
/// Summary of the Failed report of a restore failure whose cause is a refusal of the wake:
/// `refusal` is the runtime's own fixed reason text. The reason comes first, so a preview that
/// is cut short still shows it.
#[must_use]
pub fn restore_refused_summary(run: &str, refusal: &str) -> String {
    let mut end = refusal.len().min(RESTORE_REFUSAL_MAX_BYTES);
    while !refusal.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "This lane's root could not be woken: {}. Nothing was sent to its model (run {run}). For this lane's remaining work, open a new lane.",
        &refusal[..end]
    )
}
/// What an actual failed restore of one unchanged source turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneRecoveryFailureKind {
    /// An ordinary restore failure: retried until [`LANE_RESTORE_FAILURE_LIMIT`].
    RestoreFailed,
    /// Only a human Resume of the lane's chat continues the saved wait: this single
    /// failure suppresses the episode.
    ChatResumeRequired,
    /// An `Activated` claim names the root's current execution (see
    /// [`LaneDeliveryNack::ActivatedClaimRequiresChatResume`]): this single refusal
    /// suppresses the episode.
    ActivatedClaimRequiresChatResume,
    /// The run's provider is not set up (see [`LaneDeliveryNack::SetupRequired`]): this single
    /// refusal suppresses the episode.
    SetupRequired,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneRecoveryState {
    Retryable,
    Suppressed,
    Resolved,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneRecoveryEpisode {
    pub episode_id: String,
    pub destination_thread_id: String,
    pub saved_root_run_id: String,
    pub stable_recovery_target: String,
    pub attempts: u32,
    pub last_attempt_at_ns: Option<i64>,
    pub state: LaneRecoveryState,
    pub last_failure_class: Option<String>,
    pub revision: u64,
    pub failure_report_ref: Option<String>,
}
impl LaneRecoveryEpisode {
    /// Suppressed by a single [`LaneRecoveryFailureKind::ChatResumeRequired`] failure.
    #[must_use]
    pub fn is_chat_resume_required(&self) -> bool {
        self.state == LaneRecoveryState::Suppressed
            && self.last_failure_class.as_deref() == Some(CHAT_RESUME_REQUIRED)
    }
    /// Suppressed by a single [`LaneRecoveryFailureKind::ActivatedClaimRequiresChatResume`]
    /// refusal.
    #[must_use]
    pub fn is_activated_claim_requires_chat_resume(&self) -> bool {
        self.state == LaneRecoveryState::Suppressed
            && self.last_failure_class.as_deref() == Some(ACTIVATED_CLAIM_REQUIRES_CHAT_RESUME)
    }
    /// Suppressed by a single [`LaneRecoveryFailureKind::SetupRequired`] refusal.
    #[must_use]
    pub fn is_setup_required(&self) -> bool {
        self.state == LaneRecoveryState::Suppressed
            && self.last_failure_class.as_deref() == Some(SETUP_REQUIRED)
    }
    /// Suppressed because only the lane chat's Resume can continue the root, whichever of the
    /// causes found it: a delivery-only Resume does not repair any of them.
    #[must_use]
    pub fn requires_chat_resume(&self) -> bool {
        self.is_chat_resume_required()
            || self.is_activated_claim_requires_chat_resume()
            || self.is_setup_required()
    }
}
/// Report CAS captured BEFORE an external restore, separate from episode identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRecoveryReportTarget {
    pub lane_id: String,
    pub management_revision: u64,
    pub generation: u64,
    pub report_seq: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRecoveryAttempt {
    /// Ownership/claim fencing only, never episode identity.
    pub destination_epoch: u64,
    pub owner: LaneDeliveryOwner,
    pub token: String,
    pub episode: LaneRecoveryEpisode,
    pub report_target: Option<LaneRecoveryReportTarget>,
    /// The runtime's reason for refusing the wake, kept in memory only: it names the cause in
    /// a `RestoreFailed` report's summary and never decides whether the attempt counts.
    pub restore_refusal: Option<&'static str>,
}
#[derive(Debug, Clone)]
pub struct LaneRecoveryFailure {
    pub episode: LaneRecoveryEpisode,
    /// This call moved the episode to `Suppressed`. False when it was already
    /// suppressed and the same attempt token is replayed.
    pub newly_suppressed: bool,
    pub report: Option<crate::lanes::LaneReportAppended>,
}
