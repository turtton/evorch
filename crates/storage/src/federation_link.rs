//! Local side of core federation (ADR 0050): what a lead's core keeps about the clusters it
//! runs lanes on. The SQL lives in `repo::federation_link`; this module names its inputs and
//! outputs.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Most operations one binding holds before it refuses more (open, send, close and answer
/// share the one limit; a retry of a known operation takes no new slot).
pub const OUTBOUND_QUEUE_MAX: usize = 256;
/// Most lanes a status read asks about at once.
pub const STATES_PER_ROUND: usize = 64;

/// Why a binding stopped. Each is permanent: only a person who repairs the cause (and removes
/// the binding's record) starts it again.
pub mod halt {
    pub const INSTANCE_MISMATCH: &str = "instance_mismatch";
    pub const JOURNAL_REGRESSED: &str = "journal_regressed";
    pub const CURSOR_AHEAD: &str = "cursor_ahead";
    pub const JOURNAL_DIVERGED: &str = "journal_diverged";
    pub const JOURNAL_GAP: &str = "journal_gap";
    pub const JOURNAL_CONFLICT: &str = "journal_conflict";
    pub const JOURNAL_UNREADABLE: &str = "journal_unreadable";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Halted {
    pub reason: String,
    pub detail: String,
    pub at_ns: i64,
}

/// The row of the cluster's journal a cursor stands on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub notice_id: String,
    pub body_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub binding_id: String,
    pub cluster: String,
    pub kube_context: String,
    pub namespace: String,
    pub instance_id: Option<String>,
    pub cursor: u64,
    pub head_seen: u64,
    pub anchor: Option<Anchor>,
    pub halted: Option<Halted>,
    pub questions_dirty: bool,
}

/// What registering with the cluster answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub instance_id: String,
    pub head_seq: u64,
    pub anchor: Option<(u64, Anchor)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterOutcome {
    Ready,
    Halted(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FedLaneState {
    Opening,
    Open,
    OpenFailed,
    Closed,
    Ended,
    Lost,
}

impl FedLaneState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Open => "open",
            Self::OpenFailed => "open_failed",
            Self::Closed => "closed",
            Self::Ended => "ended",
            Self::Lost => "lost",
        }
    }

    pub(crate) fn parse(text: &str) -> Self {
        match text {
            "opening" => Self::Opening,
            "open" => Self::Open,
            "open_failed" => Self::OpenFailed,
            "closed" => Self::Closed,
            "ended" => Self::Ended,
            _ => Self::Lost,
        }
    }

    /// No operation, notice or state read changes a lane that has reached one of these.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Opening | Self::Open)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FedLane {
    pub lane_id: String,
    pub lead_thread_id: String,
    pub creation_key: String,
    pub request_hash: String,
    pub binding_id: String,
    pub remote_project_id: String,
    pub policy: String,
    pub objective_preview: String,
    pub remote_lane_id: Option<String>,
    pub state: FedLaneState,
    /// The cluster's own answer to the last status read, replaced as a whole.
    pub current: Option<Value>,
    pub activity_ns: i64,
    pub created_at_ns: i64,
}

#[derive(Debug, Clone)]
pub struct NewFedLane {
    pub lane_id: String,
    pub lead_thread_id: String,
    pub creation_key: String,
    pub request_hash: String,
    pub binding_id: String,
    pub remote_project_id: String,
    pub policy: String,
    pub objective_preview: String,
    pub open_payload_json: String,
    pub at_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Open,
    Send,
    Close,
    Answer,
}

impl OpKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Send => "send",
            Self::Close => "close",
            Self::Answer => "answer",
        }
    }

    pub(crate) fn parse(text: &str) -> Self {
        match text {
            "open" => Self::Open,
            "send" => Self::Send,
            "close" => Self::Close,
            _ => Self::Answer,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outbound {
    pub id: i64,
    pub binding_id: String,
    pub op_id: String,
    pub lane_id: String,
    pub kind: OpKind,
    pub payload_json: String,
    pub request_hash: String,
    pub attempted: bool,
    pub state: String,
    pub result_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewOutbound {
    pub op_id: String,
    pub lane_id: String,
    pub kind: OpKind,
    pub payload_json: String,
    pub request_hash: String,
    pub at_ns: i64,
}

/// What the cluster answered to an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpAnswer {
    pub applied: bool,
    pub code: String,
    pub body_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingRow {
    pub seq: u64,
    pub notice_id: String,
    pub remote_lane_id: String,
    pub local_lane_id: String,
    pub kind: String,
    pub terminal: bool,
    pub body_json: String,
    pub body_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingPage {
    pub head_seq: u64,
    /// The row at the cursor the page was asked for.
    pub anchor: Option<Anchor>,
    pub rows: Vec<IncomingRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptOutcome {
    Accepted {
        cursor: u64,
        rows: usize,
        quarantined: usize,
    },
    /// The page does not continue what this binding accepted; it stopped for this reason.
    Halted(String),
    /// The binding moved or stopped since the page was asked for; nothing was written.
    Stale,
}

/// One lane's current values as the cluster reported them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateView {
    pub remote_lane_id: String,
    pub ended: bool,
    pub state_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionRead {
    pub question_id: String,
    pub question_json: String,
}

/// One accepted notice, as the lead's presentation reads it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FederationNoticeRef {
    pub notification_id: String,
    pub destination_thread_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredNotice {
    pub binding_id: String,
    pub stream: String,
    pub seq: u64,
    pub notice_id: String,
    pub lane_id: Option<String>,
    pub remote_lane_id: String,
    pub kind: String,
    pub terminal: bool,
    pub body_json: String,
    pub state: String,
    pub reason: Option<String>,
    pub destination_thread_id: Option<String>,
}

pub type FederationDeliveryClaim = crate::lane_delivery::LaneDeliveryClaim<FederationNoticeRef>;
/// A question group of a lead: the lane it belongs to and each question it holds.
pub type QuestionGroup = (FedLane, Vec<(String, Value)>);
pub type FederationClaimResult = crate::lane_delivery::LaneClaimResult<FederationNoticeRef>;

/// What the lead sees of a lane's link: why it may not progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Execution {
    pub cluster: String,
    pub state: String,
    pub pending_ops: u64,
    /// Operations of a stopped binding that never left: they will not be sent.
    pub not_sent_ops: u64,
    pub unknown_ops: u64,
    pub halted: Option<String>,
    pub halted_detail: Option<String>,
    pub quarantined: u64,
}

/// What of one notice's body a presentation carries. A longer body is cut and says so; two
/// notices per delivery then fit one delivery page.
pub const PRESENTED_BODY_MAX_BYTES: usize = 6 * 1024;

/// The prefix of the id of every lane that runs on a cluster core.
pub const FEDERATED_LANE_PREFIX: &str = "fed-lane-";
