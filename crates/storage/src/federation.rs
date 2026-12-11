//! Cluster side of core federation (ADR 0050): the journal a peer reads, the operations it sends
//! and the values it reads back. The writes live in one transaction each; this module only
//! names their inputs and outputs.
use crate::lanes::NewLane;
use serde::{Deserialize, Serialize};

/// Longest body of a journal row; longer text is cut and the row says `truncated`.
pub const JOURNAL_BODY_MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalAnchor {
    pub seq: u64,
    pub notice_id: String,
    pub body_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRow {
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
pub struct JournalPage {
    pub head_seq: u64,
    pub anchor: Option<JournalAnchor>,
    pub rows: Vec<JournalRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRegistration {
    pub instance_id: String,
    pub head_seq: u64,
    pub anchor: Option<JournalAnchor>,
}

/// One lane's current values, read from the lane's own rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneStateRecord {
    pub remote_lane_id: String,
    pub ended: bool,
    pub terminal_seq: Option<u64>,
    pub state_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneStatesPage {
    pub head_seq: u64,
    pub lanes: Vec<LaneStateRecord>,
    pub unknown: Vec<String>,
    pub deferred: Vec<String>,
}

/// The result of an operation: stored with its effect (a retry returns it unchanged), or the
/// reason it was refused with the lane's current values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpOutcome {
    pub applied: bool,
    pub code: String,
    pub body_json: String,
    /// This answer was read from the stored receipt of an earlier request.
    pub replayed: bool,
}

/// Who is asking and what they expect; checked before any effect.
#[derive(Debug, Clone)]
pub struct OpContext {
    pub peer_id: String,
    pub expected_instance: String,
    pub op_id: String,
    /// Hash of everything of the request but its id and fence.
    pub request_hash: String,
    pub at_ns: i64,
}

/// An `open_lane` request, with the lane the runtime prepared for it.
#[derive(Debug, Clone)]
pub struct FederatedOpen {
    pub context: OpContext,
    pub local_lane_id: String,
    pub lane: NewLane,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederatedOpened {
    pub outcome: OpOutcome,
    /// The lane exists (created now or by an earlier request) and may need its root started.
    pub lane: Option<crate::lanes::LaneRecord>,
}

#[derive(Debug, Clone)]
pub struct FederatedClose {
    pub context: OpContext,
    pub remote_lane_id: String,
    pub ready_seq: u64,
    pub expected_management_revision: u64,
    pub expected_request_revision: u64,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct FederatedInstruction {
    pub context: OpContext,
    pub remote_lane_id: String,
    pub expected_management_revision: u64,
    pub expected_brief_revision: u64,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct FederatedAnswer {
    pub context: OpContext,
    pub remote_lane_id: String,
    pub group_id: String,
    pub management_revision: u64,
    pub routing_revision: u64,
    pub decision: FederatedDecision,
}

#[derive(Debug, Clone)]
pub enum FederatedDecision {
    Answer(Vec<(String, String)>),
    RouteToUser(Option<String>),
}

/// What a close or an answer leaves for the runtime to announce after the commit.
#[derive(Default)]
pub struct FederatedEffects {
    pub closed: Option<crate::lane_control::LaneCloseResult>,
    pub cancelled: Vec<crate::reminders::ReminderChange>,
    pub questions: Vec<event_bus::UserQuestion>,
    pub answered: bool,
    pub requester_thread: Option<String>,
}

/// Give an unopened database a new federation instance id (the offline `rotate-instance`).
/// The caller holds the core's launch guard, so no core serves requests meanwhile.
pub fn rotate_instance(db: &crate::Database) -> Result<String, crate::StorageError> {
    crate::repo::federation::rotate_instance(&db.conn)
}

/// The thread id of a peer's proxy lead.
#[must_use]
pub fn proxy_thread_id(peer_id: &str) -> String {
    crate::repo::federation::proxy_thread_id(peer_id)
}

/// The run id a peer's proxy acts as.
#[must_use]
pub fn external_run_id(peer_id: &str) -> String {
    crate::repo::federation::external_run_id(peer_id)
}
