//! What an `ask_user` group refers to, and which earlier group it replaces.
//!
//! Both are kept beside `user_questions`, never in a question's payload. A stored reference is a
//! claim about where to look, not a permission: every reader checks its target again.
use serde::{Deserialize, Serialize};

use crate::lenient::Lenient;
use crate::pull_requests::PullRequestKey;
use crate::{Database, StorageError};

/// The most references a group names explicitly.
pub const MAX_QUESTION_REFS: usize = 8;
/// The most wake sources stored with a group beside its explicit references.
pub const MAX_WAKE_REFS: usize = 8;
/// The most reference rows of one group that a read decodes.
pub const MAX_GROUP_REF_ROWS: usize = MAX_QUESTION_REFS + MAX_WAKE_REFS;
/// The longest lane or reminder ID a wake source may carry, in bytes.
pub const MAX_WAKE_ID_BYTES: usize = 128;

/// A reference as the caller names it, before it is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskRef {
    LaneReport { lane_id: String, seq: u64 },
    Artifact { id: String },
    PullRequest { key: PullRequestKey },
    PlanTask { task_id: String },
    Run { run_id: String },
}

impl AskRef {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::LaneReport { .. } => "lane_report",
            Self::Artifact { .. } => "artifact",
            Self::PullRequest { .. } => "pull_request",
            Self::PlanTask { .. } => "plan_task",
            Self::Run { .. } => "run",
        }
    }
}

/// A checked reference as it is stored: the kind is its own column, the rest the `target` JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum QuestionRefTarget {
    LaneReport {
        lane_id: String,
        seq: u64,
    },
    /// The thread that held the artifact when the question was asked.
    Artifact {
        id: String,
        owner_thread: String,
    },
    /// The asking thread's link to the pull request when the question was asked.
    PullRequest {
        repo: String,
        number: u64,
        link_id: u64,
    },
    PlanTask {
        task_id: String,
    },
    Run {
        run_id: String,
    },
    /// A delivered reminder; only ever a wake source.
    Reminder {
        id: String,
    },
}

impl QuestionRefTarget {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::LaneReport { .. } => "lane_report",
            Self::Artifact { .. } => "artifact",
            Self::PullRequest { .. } => "pull_request",
            Self::PlanTask { .. } => "plan_task",
            Self::Run { .. } => "run",
            Self::Reminder { .. } => "reminder",
        }
    }

    pub(crate) fn encode(&self) -> Result<String, StorageError> {
        serde_json::to_string(self)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)).into())
    }

    pub(crate) fn decode(kind: &str, target: &str) -> Result<Self, StorageError> {
        fn body<T: serde::de::DeserializeOwned>(target: &str) -> Result<T, StorageError> {
            // The `target` column of `GROUP_REFS_SQL`; the parse error stays the source.
            serde_json::from_str(target).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
                .into()
            })
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct LaneReport {
            lane_id: String,
            seq: u64,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Artifact {
            id: String,
            owner_thread: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PullRequest {
            repo: String,
            number: u64,
            link_id: u64,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PlanTask {
            task_id: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Run {
            run_id: String,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Reminder {
            id: String,
        }
        Ok(match kind {
            "lane_report" => {
                let LaneReport { lane_id, seq } = body(target)?;
                Self::LaneReport { lane_id, seq }
            }
            "artifact" => {
                let Artifact { id, owner_thread } = body(target)?;
                Self::Artifact { id, owner_thread }
            }
            "pull_request" => {
                let PullRequest {
                    repo,
                    number,
                    link_id,
                } = body(target)?;
                Self::PullRequest {
                    repo,
                    number,
                    link_id,
                }
            }
            "plan_task" => {
                let PlanTask { task_id } = body(target)?;
                Self::PlanTask { task_id }
            }
            "run" => {
                let Run { run_id } = body(target)?;
                Self::Run { run_id }
            }
            "reminder" => {
                let Reminder { id } = body(target)?;
                Self::Reminder { id }
            }
            _ => {
                return Err(StorageError::Serialization(
                    "unknown question reference kind".into(),
                ));
            }
        })
    }
}

/// Who added a reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionRefOrigin {
    /// Named by the agent that asked.
    Lead,
    /// Woke the asking conversation in this work period.
    Wake,
    /// Named by the agent, and also a wake source of this work period.
    LeadAndWake,
}

impl QuestionRefOrigin {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::Wake => "wake",
            Self::LeadAndWake => "lead_and_wake",
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self, StorageError> {
        match text {
            "lead" => Ok(Self::Lead),
            "wake" => Ok(Self::Wake),
            "lead_and_wake" => Ok(Self::LeadAndWake),
            _ => Err(StorageError::Serialization(
                "unknown question reference origin".into(),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredQuestionRef {
    pub position: u32,
    pub origin: QuestionRefOrigin,
    pub target: QuestionRefTarget,
}

/// The references of one group, in position order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuestionGroupRefs {
    pub refs: Vec<StoredQuestionRef>,
    /// Rows among the first [`MAX_GROUP_REF_ROWS`] that did not decode.
    pub skipped: usize,
    /// More rows are stored than are ever read.
    pub beyond: bool,
}

/// What a creation carries besides its questions.
#[derive(Debug, Clone)]
pub struct AskExtras {
    /// The conversation thread that asks.
    pub asking_thread: String,
    /// The execution that asks.
    pub caller_run: String,
    pub refs: Vec<(AskRef, QuestionRefOrigin)>,
    /// The group this one replaces.
    pub supersedes: Option<String>,
    /// What woke the asking conversation; the host records it, it grants nothing.
    pub wake: Option<WakeAttachment>,
}

/// One source that woke a conversation, as the host observed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeRef {
    LaneReport { lane_id: String, seq: u64 },
    Run { run_id: String },
    Reminder { id: String },
}

/// The wake sources of the work period a group is asked in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WakeAttachment {
    /// The sources no explicit reference names, in first-seen order.
    pub refs: Vec<WakeRef>,
    /// Sources recorded but not listed in `refs`.
    pub omitted: u32,
    /// Every distinct source seen; a lower bound when `overflow` or `incomplete`.
    pub total: u32,
    pub overflow: bool,
    /// Sources from before a restart in this work period are missing.
    pub incomplete: bool,
}

/// The stored counts of a group's wake sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakeSummary {
    pub omitted: u32,
    pub total: u32,
    pub overflow: bool,
    pub incomplete: bool,
}

/// Whether `text` is the canonical spelling of a run ID: `run-` followed by the decimal form of
/// a sequential ID, or by 26 lowercase Crockford digits of a larger one. Mirrors
/// `runtime::RunId`, which this crate cannot depend on.
#[must_use]
pub fn canonical_run_id(text: &str) -> bool {
    const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let Some(body) = text.strip_prefix("run-") else {
        return false;
    };
    if body.len() == 26 {
        let mut value = 0_u128;
        for (index, byte) in body.bytes().enumerate() {
            let Some(digit) = CROCKFORD.iter().position(|candidate| *candidate == byte) else {
                return false;
            };
            // 26 digits of 5 bits are 130 bits, so the first one is at most 7.
            if index == 0 && digit > 7 {
                return false;
            }
            value = (value << 5) | digit as u128;
        }
        return value > u128::from(u64::MAX);
    }
    body.parse::<u64>()
        .is_ok_and(|value| value.to_string() == body)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionRefRejection {
    OutOfScopeOrMissing,
    Unreadable,
}

/// Why a group cannot be replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupersedeRejection {
    /// No such group, or not one the caller owns.
    NotFound,
    Answered,
    /// Cancelled, or already replaced.
    Closed,
    LaneRouted,
}

impl SupersedeRejection {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Answered => "answered",
            Self::Closed => "closed",
            Self::LaneRouted => "lane_routed",
        }
    }
}

/// A committed creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedGroup {
    pub questions: Vec<event_bus::UserQuestion>,
    /// The members of the group this one closed, as they are now.
    pub replaced: Vec<event_bus::UserQuestion>,
}

/// One group of a thread that replaced another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupersessionRow {
    pub old_group: String,
    pub new_group: String,
    pub replaced_created_at_ns: i64,
}

impl Database {
    /// The references stored with `group_id`; none for an ID no group has. Targets are not read.
    ///
    /// # Errors
    /// SQLite access fails.
    pub fn question_group_refs(&self, group_id: &str) -> Result<QuestionGroupRefs, StorageError> {
        crate::repo::question_refs::group_refs(&self.conn, group_id)
    }

    /// The wake counts stored with `group_id`. An unreadable row is counted as skipped and
    /// gives `None`.
    ///
    /// # Errors
    /// SQLite access fails.
    pub fn question_wake_summary(
        &self,
        group_id: &str,
    ) -> Result<Lenient<Option<WakeSummary>>, StorageError> {
        crate::repo::question_refs::wake_summary(&self.conn, group_id)
    }

    /// Every replacement recorded for `thread_id`, without the rows that do not decode.
    ///
    /// # Errors
    /// SQLite access fails.
    pub fn question_supersessions_lenient(
        &self,
        thread_id: &str,
    ) -> Result<Lenient<Vec<SupersessionRow>>, StorageError> {
        crate::repo::question_refs::supersessions_lenient(&self.conn, thread_id)
    }

    /// Whether `thread_id` is within what `asking_thread_id` may refer to: itself, or a live
    /// local lane it manages.
    ///
    /// # Errors
    /// SQLite access fails, or the lane's row does not decode.
    pub fn ref_in_scope(
        &self,
        asking_thread_id: &str,
        thread_id: &str,
    ) -> Result<bool, StorageError> {
        crate::repo::ref_targets::in_scope(&self.conn, asking_thread_id, thread_id)
    }
}
