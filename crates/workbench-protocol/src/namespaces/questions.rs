//! Questions namespace: answering and listing questions agents asked.
use crate::{
    commands::AnswerUserQuestionGroup,
    handshake::{Capability, WireLimits},
    ids::{QuestionGroupId, ThreadId},
    limits::{MAX_QUESTION_ANSWER_BYTES, MAX_QUESTION_GROUP_SIZE},
    queries::{PageRequest, PendingQuery},
    validation::{ValidationError, check_count, check_text},
    views::{LegacyPendingQuestionsEntry, Page, QuestionGroupContextView, QuestionView},
};
use serde::{Deserialize, Serialize};

pub const COMMAND_OPERATIONS: &[&str] = &["answer_user_question_group"];
pub const QUERY_OPERATIONS: &[&str] = &[
    "list_questions",
    "get_question_group_context",
    "get_legacy_pending_questions",
];
pub const EVENT_TYPES: &[&str] = &["question_changed"];
/// Tagged choices inside a command's payload that classification names (none).
pub const NESTED_COMMANDS: &[super::NestedOperation] = &[];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum QuestionsCommand {
    AnswerUserQuestionGroup(AnswerUserQuestionGroup),
}

impl QuestionsCommand {
    pub fn required_capability(&self) -> Capability {
        Capability::Questions
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::AnswerUserQuestionGroup(c) => {
                if c.answers.is_empty() {
                    return Err(ValidationError::Empty { field: "answers" });
                }
                check_count("answers", c.answers.len(), MAX_QUESTION_GROUP_SIZE)?;
                c.answers.iter().try_for_each(|a| {
                    check_text("answer", &a.answer, MAX_QUESTION_ANSWER_BYTES, false)
                })
            }
        }
    }
}

no_results!(QuestionsResult);

/// The reports around one question group, for the user who answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionGroupContextQuery {
    pub thread: ThreadId,
    pub group_id: QuestionGroupId,
}

/// Which page of the unreadable pending questions of the old format to read, for one conversation
/// or for all of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyPendingQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
    #[serde(default)]
    pub page: PageRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum QuestionsQuery {
    ListQuestions(PendingQuery),
    GetQuestionGroupContext(QuestionGroupContextQuery),
    /// Unanswered questions an earlier version stored, which can no longer be read.
    GetLegacyPendingQuestions(LegacyPendingQuery),
}

impl QuestionsQuery {
    pub fn required_capability(&self) -> Capability {
        Capability::Questions
    }

    pub fn validate(&self, _limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::ListQuestions(q) => q.page.validate(),
            Self::GetQuestionGroupContext(_) => Ok(()),
            Self::GetLegacyPendingQuestions(q) => q.page.validate(),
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
pub enum QuestionsReply {
    Questions(Page<QuestionView>),
    GroupContext(QuestionGroupContextView),
    LegacyPending(Page<LegacyPendingQuestionsEntry>),
}

impl QuestionsReply {
    pub fn validate(&self, limits: &WireLimits) -> Result<(), ValidationError> {
        match self {
            Self::Questions(page) => page.validate_with(QuestionView::validate),
            Self::GroupContext(context) => context.validate(),
            Self::LegacyPending(page) => page.validate(),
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
pub enum QuestionsEvent {
    QuestionChanged { question: QuestionView },
}

impl QuestionsEvent {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::QuestionChanged { question } => question.validate(),
        }
    }
}
