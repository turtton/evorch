//! Federation namespace (ADR 0050): the link a local core (L) uses to run lanes on a
//! cluster core (C). Only a connection that declared `LocalSurface::Federation` may use it,
//! and such a connection may use nothing else but `get_core_status`.
//!
//! Three kinds of data cross it, and they are kept apart:
//!
//! * **L to C business payloads**: the brief, instructions, answers, a close note and identifiers
//!   (`open_remote_lane`, `send_remote_instruction`, `close_remote_lane`, `answer_remote_group`).
//! * **C to L notices and current values**: the append-only journal (`fetch_journal`), each lane's
//!   current state (`get_remote_lane_states`) and the lead-addressed questions (`list_lead_questions`).
//! * **Control metadata**: `peer_id`, `expected_instance`, `op_id`, sequence numbers. Every request
//!   but `register_peer` names the cluster instance it expects, and C checks it before any effect.
//!
//! An operation that C refuses for a reason of the lane's state is an answer, not a protocol
//! error: [`FederationOpResult::applied`] is false and `code` names the reason, so the caller
//! always receives the lane's current values with it.
use crate::{
    handshake::{Capability, WireLimits},
    validation::{ValidationError, check_all, check_count, check_line, check_text},
};
use serde::{Deserialize, Serialize};

pub const COMMAND_OPERATIONS: &[&str] = &[
    "register_peer",
    "open_remote_lane",
    "send_remote_instruction",
    "close_remote_lane",
    "answer_remote_group",
];
pub const QUERY_OPERATIONS: &[&str] = &[
    "fetch_journal",
    "get_remote_lane_states",
    "list_lead_questions",
];
pub const EVENT_TYPES: &[&str] = &[];
/// `answer_remote_group`'s `decision.type` values.
pub const ANSWER_DECISIONS: &[&str] = &["answer", "route_to_user"];
pub const NESTED_COMMANDS: &[super::NestedOperation] = &[super::NestedOperation {
    operation: "answer_remote_group",
    pointer: "/decision/type",
    known: ANSWER_DECISIONS,
}];

/// Most rows a `fetch_journal` page holds.
pub const MAX_JOURNAL_ROWS: u32 = 20;
/// Most bytes (of row bodies) a `fetch_journal` page holds.
pub const MAX_JOURNAL_PAGE_BYTES: u32 = 512 * 1024;
/// Longest body of one journal row; a longer one is cut by C and marked `truncated`.
pub const MAX_JOURNAL_BODY_BYTES: usize = 16 * 1024;
/// Most lanes one `get_remote_lane_states` asks about.
pub const MAX_STATE_LANES: usize = 64;
/// Most bytes of lane states in one reply; the lanes that do not fit are named in `deferred`.
pub const MAX_STATES_PAGE_BYTES: u32 = 256 * 1024;
/// Longest brief, as JSON.
pub const MAX_BRIEF_JSON_BYTES: usize = 64 * 1024;
/// Longest instruction, close note or answer.
pub const MAX_PAYLOAD_TEXT_BYTES: usize = 64 * 1024;
/// Most answers one group holds.
pub const MAX_GROUP_ANSWERS: usize = 5;
const MAX_ID_BYTES: usize = 256;

fn id(field: &'static str, value: &str) -> Result<(), ValidationError> {
    check_line(field, value, MAX_ID_BYTES, false)
}

/// The fence every request but `register_peer` carries.
fn fence(peer_id: &str, expected_instance: &str) -> Result<(), ValidationError> {
    id("peer_id", peer_id)?;
    id("expected_instance", expected_instance)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterPeer {
    pub peer_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenLane {
    pub peer_id: String,
    pub expected_instance: String,
    pub op_id: String,
    /// The lane's id on L; C echoes it in every notice so L can bind the first notice to it.
    pub local_lane_id: String,
    /// The id of a project registered on C.
    pub remote_project_id: String,
    /// A `LaneBrief` as JSON. Its report policy must be a managed one.
    pub brief_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendInstruction {
    pub peer_id: String,
    pub expected_instance: String,
    pub op_id: String,
    pub remote_lane_id: String,
    pub expected_management_revision: u64,
    pub expected_brief_revision: u64,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseLane {
    pub peer_id: String,
    pub expected_instance: String,
    pub op_id: String,
    pub remote_lane_id: String,
    /// The `report_seq` of the Ready being closed.
    pub ready_seq: u64,
    pub expected_management_revision: u64,
    pub expected_request_revision: u64,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AnswerDecision {
    /// One text per question of the group.
    Answer { answers: Vec<GroupAnswer> },
    RouteToUser {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupAnswer {
    pub question_id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerGroup {
    pub peer_id: String,
    pub expected_instance: String,
    pub op_id: String,
    pub remote_lane_id: String,
    pub group_id: String,
    pub management_revision: u64,
    pub routing_revision: u64,
    pub decision: AnswerDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FederationCommand {
    RegisterPeer(RegisterPeer),
    OpenRemoteLane(OpenLane),
    SendRemoteInstruction(SendInstruction),
    CloseRemoteLane(CloseLane),
    AnswerRemoteGroup(AnswerGroup),
}

impl FederationCommand {
    pub fn required_capability(&self) -> Capability {
        Capability::Federation
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::RegisterPeer(c) => id("peer_id", &c.peer_id),
            Self::OpenRemoteLane(c) => {
                fence(&c.peer_id, &c.expected_instance)?;
                id("op_id", &c.op_id)?;
                id("local_lane_id", &c.local_lane_id)?;
                id("remote_project_id", &c.remote_project_id)?;
                check_text("brief_json", &c.brief_json, MAX_BRIEF_JSON_BYTES, false)
            }
            Self::SendRemoteInstruction(c) => {
                fence(&c.peer_id, &c.expected_instance)?;
                id("op_id", &c.op_id)?;
                id("remote_lane_id", &c.remote_lane_id)?;
                check_text("message", &c.message, MAX_PAYLOAD_TEXT_BYTES, false)
            }
            Self::CloseRemoteLane(c) => {
                fence(&c.peer_id, &c.expected_instance)?;
                id("op_id", &c.op_id)?;
                id("remote_lane_id", &c.remote_lane_id)?;
                check_text("note", &c.note, MAX_PAYLOAD_TEXT_BYTES, false)
            }
            Self::AnswerRemoteGroup(c) => {
                fence(&c.peer_id, &c.expected_instance)?;
                id("op_id", &c.op_id)?;
                id("remote_lane_id", &c.remote_lane_id)?;
                id("group_id", &c.group_id)?;
                match &c.decision {
                    AnswerDecision::Answer { answers } => {
                        check_count("answers", answers.len(), MAX_GROUP_ANSWERS)?;
                        check_all(answers, |a| {
                            id("question_id", &a.question_id)?;
                            check_text("text", &a.text, MAX_PAYLOAD_TEXT_BYTES, false)
                        })
                    }
                    AnswerDecision::RouteToUser { note } => note.as_deref().map_or(Ok(()), |n| {
                        check_text("note", n, MAX_PAYLOAD_TEXT_BYTES, false)
                    }),
                }
            }
        }
    }
}

/// Where a peer stands after registering: the cluster's instance and the journal's head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerRegistered {
    pub instance_id: String,
    pub head_seq: u64,
    /// The row at `head_seq`; absent while the journal is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<JournalAnchor>,
}

/// What C answers to an operation: the result it stored with the effect (a retry returns it
/// unchanged) or the reason it refused, with the lane's current values for a stale request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationOpResult {
    pub applied: bool,
    /// Empty when `applied`.
    pub code: String,
    /// JSON: the operation's result, or the current values of a refused one.
    pub body_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FederationResult {
    Registered(PeerRegistered),
    Op(FederationOpResult),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FetchJournal {
    pub peer_id: String,
    pub expected_instance: String,
    pub after_seq: u64,
    pub max_rows: u32,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetLaneStates {
    pub peer_id: String,
    pub expected_instance: String,
    pub remote_lane_ids: Vec<String>,
    pub max_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListLeadQuestions {
    pub peer_id: String,
    pub expected_instance: String,
    /// The `next_cursor` of the previous page; absent for the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FederationQuery {
    FetchJournal(FetchJournal),
    GetRemoteLaneStates(GetLaneStates),
    ListLeadQuestions(ListLeadQuestions),
}

impl FederationQuery {
    pub fn required_capability(&self) -> Capability {
        Capability::Federation
    }

    pub fn validate(&self, limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::FetchJournal(q) => {
                fence(&q.peer_id, &q.expected_instance)?;
                if q.max_rows == 0 || q.max_rows > MAX_JOURNAL_ROWS {
                    return Err(ValidationError::OutOfRange {
                        field: "max_rows",
                        reason: "outside 1..=20",
                    });
                }
                if q.max_bytes == 0
                    || q.max_bytes > MAX_JOURNAL_PAGE_BYTES.min(limits.max_frame_bytes / 2)
                {
                    return Err(ValidationError::OutOfRange {
                        field: "max_bytes",
                        reason: "outside the page bound",
                    });
                }
                Ok(())
            }
            Self::GetRemoteLaneStates(q) => {
                fence(&q.peer_id, &q.expected_instance)?;
                check_count("remote_lane_ids", q.remote_lane_ids.len(), MAX_STATE_LANES)?;
                check_all(&q.remote_lane_ids, |l| id("remote_lane_id", l))?;
                if q.max_bytes == 0
                    || q.max_bytes > MAX_STATES_PAGE_BYTES.min(limits.max_frame_bytes / 2)
                {
                    return Err(ValidationError::OutOfRange {
                        field: "max_bytes",
                        reason: "outside the page bound",
                    });
                }
                Ok(())
            }
            Self::ListLeadQuestions(q) => {
                fence(&q.peer_id, &q.expected_instance)?;
                q.cursor
                    .as_deref()
                    .map_or(Ok(()), |c| check_line("cursor", c, 2048, false))
            }
        }
    }
}

/// The identity of one journal row, enough to prove a stream continues unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalAnchor {
    pub seq: u64,
    pub notice_id: String,
    pub body_sha256: String,
}

/// One notice. `terminal` and `local_lane_id` are readable without the body, so a damaged body
/// cannot hide that a relationship ended or whom the notice is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalPage {
    pub head_seq: u64,
    /// The row at the requested `after_seq` (absent for 0 or when the journal is shorter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<JournalAnchor>,
    /// Consecutive rows after `after_seq`, ascending.
    pub rows: Vec<JournalRow>,
}

/// One lane's current values. `state_json` is read from the lane's own rows, never rebuilt
/// from the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneStateView {
    pub remote_lane_id: String,
    /// `active`, or `ended` with the sequence of its terminal row.
    pub ended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_seq: Option<u64>,
    pub state_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaneStatesPage {
    pub head_seq: u64,
    pub lanes: Vec<LaneStateView>,
    /// Asked for, but this peer has no such lane.
    pub unknown: Vec<String>,
    /// Asked for, but left out so the reply stays bounded; ask again.
    pub deferred: Vec<String>,
}

/// A page of lead-addressed questions: C's own `LaneQuestionPage`, as JSON. A group may continue
/// on the next page; its answer is still one atomic `answer_group`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeadQuestionsPage {
    pub page_json: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FederationReply {
    Journal(JournalPage),
    LaneStates(LaneStatesPage),
    LeadQuestions(LeadQuestionsPage),
}

impl FederationReply {
    pub fn validate(&self, limits: &WireLimits) -> Result<(), ValidationError> {
        let budget = (limits.max_frame_bytes / 2) as usize;
        match self {
            Self::Journal(p) => {
                check_count("rows", p.rows.len(), MAX_JOURNAL_ROWS as usize)?;
                let bytes: usize = p.rows.iter().map(|r| r.body_json.len()).sum();
                if bytes > budget {
                    return Err(ValidationError::TooLong {
                        field: "rows",
                        max: budget,
                        actual: bytes,
                    });
                }
                Ok(())
            }
            Self::LaneStates(p) => {
                check_count("lanes", p.lanes.len(), MAX_STATE_LANES)?;
                let bytes: usize = p.lanes.iter().map(|l| l.state_json.len()).sum();
                if bytes > budget {
                    return Err(ValidationError::TooLong {
                        field: "lanes",
                        max: budget,
                        actual: bytes,
                    });
                }
                Ok(())
            }
            Self::LeadQuestions(p) => {
                if p.page_json.len() > budget {
                    return Err(ValidationError::TooLong {
                        field: "page_json",
                        max: budget,
                        actual: p.page_json.len(),
                    });
                }
                Ok(())
            }
        }
    }
}

no_events!(FederationEvent);
