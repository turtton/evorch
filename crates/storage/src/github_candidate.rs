//! GitHub candidates (migration v134): what the intake proposed to its lead, the route to that
//! lead, the receipts of the lead runs that took a candidate and the unattended budget.
//!
//! The limits and the budget are per binding. The only free text is the intake's summary, and it
//! exists only while the candidate waits. A receipt marks a history for good; it gives current
//! authority only while its route revision is current.

use crate::github_binding::GithubExpect;
use crate::github_notice::{GithubItemKind, GithubRowDiagnostic, ViewerFence};

/// The most candidates of one binding that wait for their lead, reserved and held ones included.
pub const GITHUB_CANDIDATE_PENDING_LIMIT: usize = 5;
/// The most candidates of one binding shown to a lead before its owner acts again.
pub const GITHUB_CANDIDATE_UNATTENDED_LIMIT: u64 = 5;
/// The most characters of a summary.
pub const GITHUB_CANDIDATE_SUMMARY_MAX_CHARS: usize = 400;
pub const GITHUB_CANDIDATE_PREFIX: &str = "gcand-";
/// The prefix of the host input receipt of a candidate a lead took.
pub const GITHUB_CANDIDATE_RECEIPT_PREFIX: &str = "github-candidate:";

/// `gcand-` followed by 32 lower-case hex characters.
pub fn valid_github_candidate_id(id: &str) -> bool {
    id.strip_prefix(GITHUB_CANDIDATE_PREFIX).is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubCandidateState {
    Queued,
    Reserved,
    Delivered,
    Retired,
}

impl GithubCandidateState {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "queued" => Some(Self::Queued),
            "reserved" => Some(Self::Reserved),
            "delivered" => Some(Self::Delivered),
            "retired" => Some(Self::Retired),
            _ => None,
        }
    }
}

/// What the lead recorded of a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubCandidateOutcome {
    Accepted,
    Declined,
    Completed,
}

impl GithubCandidateOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Completed => "completed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "accepted" => Some(Self::Accepted),
            "declined" => Some(Self::Declined),
            "completed" => Some(Self::Completed),
            _ => None,
        }
    }
}

/// An item an intake run read and proposes to the lead of its binding.
#[derive(Debug, Clone)]
pub struct GithubProposal {
    pub expect: GithubExpect,
    /// Present when the lists name `@me`.
    pub viewer_fence: Option<ViewerFence>,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub project_key: String,
    /// The lead the host saw; the stored route has to name the same one.
    pub lead_thread: String,
    pub candidate_id: String,
    /// `owner/name` in lower case.
    pub repo: String,
    pub kind: GithubItemKind,
    pub number: u32,
    /// For judging only; never delivered.
    pub author_login: Option<String>,
    pub summary: String,
    pub now_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubProposeOutcome {
    /// `new` is false when the item already had a live candidate, which is returned unchanged.
    Queued { candidate_id: String, new: bool },
    /// The binding already has its limit of waiting candidates.
    Paused,
    /// The binding has no lead, or another one than the host saw.
    Unavailable,
    /// The binding, its thread or the viewer moved on: nothing was written.
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubProposeTx {
    pub outcome: GithubProposeOutcome,
    pub diagnostics: Vec<GithubRowDiagnostic>,
}

/// A request to reserve the next candidate of one binding for its lead.
#[derive(Debug, Clone)]
pub struct GithubCandidateClaim {
    pub binding_key: String,
    pub lead_thread: String,
    /// The binding's project and intake thread now. A change of either is a new generation, so a
    /// queued row of this generation that names another is damaged.
    pub project_key: String,
    pub intake_thread: String,
    pub core_epoch: String,
    pub expect: GithubExpect,
    /// Present when the lists name `@me`.
    pub viewer_fence: Option<ViewerFence>,
    pub repos: Vec<String>,
    pub ignore: Vec<String>,
    pub blocked: Vec<String>,
    /// Who `@me` stands for, when it is known.
    pub viewer_login: Option<String>,
    pub now_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubReservedCandidate {
    pub candidate_id: String,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub project_key: String,
    pub lead_thread: String,
    pub generation: u64,
    pub route_revision: u64,
    pub epoch: u64,
    pub repo: String,
    pub kind: GithubItemKind,
    pub number: u32,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubCandidateReserve {
    Reserved(GithubReservedCandidate),
    NothingQueued,
    UnattendedLimit,
    /// The binding or the viewer is not what the claim was judged under: nothing was written.
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubCandidateReservation {
    pub result: GithubCandidateReserve,
    pub retired: usize,
    pub diagnostics: Vec<GithubRowDiagnostic>,
}

/// The reserved candidate a lead run is about to take into its history.
#[derive(Debug, Clone)]
pub struct GithubCandidateAccept {
    pub candidate_id: String,
    pub core_epoch: String,
    pub expect: GithubExpect,
    pub viewer_fence: Option<ViewerFence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubCandidateRow {
    pub candidate_id: String,
    pub binding_key: String,
    pub project_key: String,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub generation: u64,
    pub route_revision: u64,
    pub lead_thread: String,
    pub repo: String,
    pub kind: GithubItemKind,
    pub number: u32,
    pub state: GithubCandidateState,
    pub outcome: Option<GithubCandidateOutcome>,
}

/// The oldest candidate of a binding waiting for one lead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubQueuedCandidate {
    pub candidate_id: String,
    pub binding_key: String,
    pub project_key: String,
    pub intake_thread: String,
    pub intake_run_id: String,
    pub generation: u64,
    pub route_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GithubCandidateBudget {
    pub epoch: u64,
    pub presented: u64,
}

/// What the lead of a delivered candidate may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubLeadReadTarget {
    pub binding_key: String,
    pub generation: u64,
    pub intake_thread: String,
    pub repo: String,
    pub kind: GithubItemKind,
    pub number: u32,
}

/// Whether a run ever took a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GithubCandidateReceived {
    pub received: bool,
    /// Host input receipts of this run whose candidate receipt cannot be read or does not name
    /// it. The history stays marked.
    pub unreadable: usize,
}

/// The most characters of an instruction as the lead typed it. Redaction can make the stored
/// text longer, and it is stored and delivered whole.
pub const GITHUB_INSTRUCTION_MAX_CHARS: usize = 1000;
/// The most instructions of one binding that wait for its intake.
pub const GITHUB_PENDING_INSTRUCTIONS_MAX: usize = 20;

/// What a lead answers about a candidate it took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubReply {
    State(GithubCandidateOutcome),
    /// Redacted text.
    Instruction(String),
}

#[derive(Debug, Clone)]
pub struct GithubReplyRecord {
    pub candidate_id: String,
    pub lead_thread: String,
    pub lead_run_id: String,
    /// The intake run the reply names; the candidate's proposer.
    pub intake_run_id: String,
    pub reply: GithubReply,
    pub expect: GithubExpect,
    pub now_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubReplyRecorded {
    Recorded,
    /// The candidate already has a state the new one cannot follow.
    Conflict,
    /// The binding already has its limit of instructions waiting.
    InstructionLimit,
    /// The candidate, the caller's receipt, the route or the binding does not allow it.
    Refused,
}
