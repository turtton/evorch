//! One-question helpers for tests, built on the group entry points. Every question these
//! tests create is a group of one, so answering, routing or forwarding "the question" is
//! the same transaction as the group's. Nothing here is a second path into storage.
#![allow(dead_code)]

use event_bus::{AnswerOrigin, UserQuestion, lane::QuestionRouting};
use storage::lane_control::ForwardLaneGroup;
use storage::lane_delivery::{LaneGroupAction, LaneGroupMutation};
use storage::{GroupAnswerItem, GroupAnswered, ReviewEvidenceRow, StorageError, StorageHandle};

/// What an earlier answer means to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerMode {
    Idempotent,
    /// Succeeds only for the answer stored by this call.
    FirstOnly,
}

#[derive(Debug, Clone)]
pub struct ForwardLaneQuestion {
    pub caller_root: String,
    pub question_id: String,
    pub expected_lane_generation: u64,
    pub expected_management_revision: u64,
    pub operation_id: String,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneQuestionAction {
    Answer { text: String, origin: AnswerOrigin },
    RouteToUser,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneQuestionMutation {
    pub lane_id: String,
    pub question_id: String,
    pub lead_thread_id: String,
    pub expected_management_revision: u64,
    pub expected_routing_revision: u64,
    pub operation_id: String,
    pub action: LaneQuestionAction,
    pub at_ns: i64,
}

/// The group a question made by [`UserQuestion::id_for`] belongs to.
pub fn group_of(question_id: &str) -> String {
    let nonce = question_id
        .strip_prefix("question-")
        .and_then(|rest| rest.rsplit_once('-'))
        .map(|(nonce, _)| nonce)
        .unwrap_or_else(|| panic!("{question_id} is not a question ID made for a group"));
    UserQuestion::group_id_for(nonce)
}

pub trait SingleQuestion {
    fn answer_user_question(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
    ) -> Result<(), StorageError>;
    fn answer_user_question_with_mode(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
        mode: AnswerMode,
    ) -> Result<(), StorageError>;
    fn answer_user_question_with_evidence(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
        evidence: &[ReviewEvidenceRow],
    ) -> Result<(), StorageError>;
    fn answer_user_question_with_evidence_and_mode(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
        evidence: &[ReviewEvidenceRow],
        mode: AnswerMode,
    ) -> Result<(), StorageError>;
    fn mutate_lane_question(
        &self,
        request: LaneQuestionMutation,
    ) -> Result<UserQuestion, StorageError>;
    fn forward_lane_question(
        &self,
        request: ForwardLaneQuestion,
    ) -> Result<QuestionRouting, StorageError>;
}

impl SingleQuestion for StorageHandle {
    fn answer_user_question(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
    ) -> Result<(), StorageError> {
        self.answer_user_question_with_evidence_and_mode(
            id,
            answer,
            origin,
            &[],
            AnswerMode::Idempotent,
        )
    }

    fn answer_user_question_with_mode(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
        mode: AnswerMode,
    ) -> Result<(), StorageError> {
        self.answer_user_question_with_evidence_and_mode(id, answer, origin, &[], mode)
    }

    fn answer_user_question_with_evidence(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
        evidence: &[ReviewEvidenceRow],
    ) -> Result<(), StorageError> {
        self.answer_user_question_with_evidence_and_mode(
            id,
            answer,
            origin,
            evidence,
            AnswerMode::Idempotent,
        )
    }

    fn answer_user_question_with_evidence_and_mode(
        &self,
        id: &str,
        answer: &str,
        origin: &AnswerOrigin,
        evidence: &[ReviewEvidenceRow],
        mode: AnswerMode,
    ) -> Result<(), StorageError> {
        let item = GroupAnswerItem {
            question_id: id.into(),
            answer: answer.into(),
            expected_routing_revision: None,
        };
        match self.answer_user_question_group(&group_of(id), &[item], origin, evidence)? {
            GroupAnswered::Saved(_) => Ok(()),
            GroupAnswered::Repeated(_) if mode == AnswerMode::FirstOnly => {
                Err(StorageError::QuestionAlreadyAnswered)
            }
            GroupAnswered::Repeated(_) => Ok(()),
        }
    }

    fn mutate_lane_question(
        &self,
        request: LaneQuestionMutation,
    ) -> Result<UserQuestion, StorageError> {
        let id = request.question_id.clone();
        let questions = self.mutate_lane_question_group(LaneGroupMutation {
            lane_id: request.lane_id,
            group_id: group_of(&id),
            lead_thread_id: request.lead_thread_id,
            expected_management_revision: request.expected_management_revision,
            expected_routing_revision: request.expected_routing_revision,
            operation_id: request.operation_id,
            action: match request.action {
                LaneQuestionAction::Answer { text, origin } => LaneGroupAction::Answer {
                    answers: vec![(id.clone(), text)],
                    origin,
                },
                LaneQuestionAction::RouteToUser => LaneGroupAction::RouteToUser { note: None },
            },
            at_ns: request.at_ns,
        })?;
        Ok(questions
            .into_iter()
            .find(|question| question.id == id)
            .expect("the group holds the question"))
    }

    fn forward_lane_question(
        &self,
        request: ForwardLaneQuestion,
    ) -> Result<QuestionRouting, StorageError> {
        let id = request.question_id.clone();
        let routes = self.forward_lane_question_group(ForwardLaneGroup {
            caller_root: request.caller_root,
            group_id: group_of(&id),
            expected_lane_generation: request.expected_lane_generation,
            expected_management_revision: request.expected_management_revision,
            operation_id: request.operation_id,
            at_ns: request.at_ns,
        })?;
        Ok(routes
            .into_iter()
            .find(|route| route.question_id == id)
            .expect("the group holds the question"))
    }
}
