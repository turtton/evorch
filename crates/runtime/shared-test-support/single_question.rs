//! One-question helpers for tests. A question asked on its own is a group of one, so
//! answering it is the group answer with one item: nothing here is a second path into
//! the runtime, and a question that belongs to a larger group is refused.
#![allow(dead_code)]

use std::future::Future;

use super::{AgentRuntime, AnswerQuestionError, GroupAnswerOutcome, RunId};
use event_bus::UserQuestion;
use storage::GroupAnswerItem;

/// How a first-only answer ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerOutcome {
    /// This call stored the answer.
    Recorded(Box<UserQuestion>),
    /// The question had been answered before this call, by anyone and with any text.
    AlreadyAnswered,
}

pub trait SingleQuestion {
    /// Answers as the host. A repeated identical answer succeeds, anything else after
    /// the first answer is an error.
    fn answer_user_question(&self, id: &str, answer: &str) -> Result<UserQuestion, String>;
    /// Answers as the host and reports an earlier answer as [`AnswerOutcome`].
    fn answer_user_question_if_pending(
        &self,
        id: &str,
        answer: &str,
    ) -> Result<AnswerOutcome, String>;
    /// Answers as the direct parent `caller` of the asking child.
    fn answer_subagent_question(
        &self,
        caller: RunId,
        id: &str,
        answer: &str,
    ) -> impl Future<Output = Result<UserQuestion, String>>;
}

fn group_of_one(runtime: &AgentRuntime, id: &str) -> Result<String, String> {
    let question = runtime
        .user_question(id)?
        .ok_or_else(|| format!("unknown question {id}"))?;
    assert_eq!(
        question.group_size, 1,
        "{id} belongs to a group of {}: answer the group",
        question.group_size
    );
    Ok(question.group_id)
}

fn item(id: &str, answer: &str) -> GroupAnswerItem {
    GroupAnswerItem {
        question_id: id.into(),
        answer: answer.into(),
        expected_routing_revision: None,
    }
}

impl SingleQuestion for AgentRuntime {
    fn answer_user_question(&self, id: &str, answer: &str) -> Result<UserQuestion, String> {
        let group = group_of_one(self, id)?;
        self.answer_user_question_group_from_host(&group, &[item(id, answer)])
            .map(|outcome| outcome.into_questions().remove(0))
            .map_err(|error| error.to_string())
    }

    fn answer_user_question_if_pending(
        &self,
        id: &str,
        answer: &str,
    ) -> Result<AnswerOutcome, String> {
        let group = group_of_one(self, id)?;
        match self.answer_user_question_group_from_host(&group, &[item(id, answer)]) {
            Ok(GroupAnswerOutcome::Recorded { mut questions, .. }) => {
                Ok(AnswerOutcome::Recorded(Box::new(questions.remove(0))))
            }
            Ok(GroupAnswerOutcome::Repeated { .. }) | Err(AnswerQuestionError::AlreadyAnswered) => {
                Ok(AnswerOutcome::AlreadyAnswered)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    async fn answer_subagent_question(
        &self,
        caller: RunId,
        id: &str,
        answer: &str,
    ) -> Result<UserQuestion, String> {
        let group = group_of_one(self, id)?;
        self.answer_subagent_question_group(caller, &group, &[(id.to_owned(), answer.to_owned())])
            .await
            .map(|mut questions| questions.remove(0))
    }
}

/// Answers on the writer directly, for tests that bypass the runtime.
pub trait SingleStorageQuestion {
    fn answer_user_question(
        &self,
        id: &str,
        answer: &str,
        origin: &event_bus::AnswerOrigin,
    ) -> Result<(), storage::StorageError>;
}

impl SingleStorageQuestion for storage::StorageHandle {
    fn answer_user_question(
        &self,
        id: &str,
        answer: &str,
        origin: &event_bus::AnswerOrigin,
    ) -> Result<(), storage::StorageError> {
        let nonce = id
            .strip_prefix("question-")
            .and_then(|rest| rest.rsplit_once('-'))
            .map(|(nonce, _)| nonce)
            .unwrap_or_else(|| panic!("{id} is not a question ID made for a group"));
        self.answer_user_question_group(
            &UserQuestion::group_id_for(nonce),
            &[item(id, answer)],
            origin,
            &[],
        )
        .map(drop)
    }
}
