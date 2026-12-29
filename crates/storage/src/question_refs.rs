//! What an `ask_user` group refers to, and which earlier group it replaces.
//!
//! Both are kept beside `user_questions`, never in a question's payload. A stored reference is a
//! claim about where to look, not a permission: every reader checks its target again.
use serde::{Deserialize, Serialize};

use crate::lenient::Lenient;
use crate::pull_requests::PullRequestKey;
use crate::{Database, StorageError};

/// The most references one group may name; also the most a read looks at.
pub const MAX_QUESTION_REFS: usize = 8;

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
}

impl QuestionRefOrigin {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Lead => "lead",
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self, StorageError> {
        match text {
            "lead" => Ok(Self::Lead),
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
    /// Rows among the first [`MAX_QUESTION_REFS`] that did not decode.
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
