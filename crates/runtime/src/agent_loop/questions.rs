use event_bus::UserQuestion;
#[cfg(test)]
use providers::{ContentBlock, Role};

use super::{LoopState, presented_inputs};
use crate::AgentRuntime;

/// Computed from one durable snapshot. In particular, an answer arriving after
/// the last model request is work to consume, not permission to finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserQuestionReadiness {
    Ready,
    AnswersAvailable,
    Waiting,
}

impl LoopState {
    pub(crate) fn user_question_readiness(&self) -> Result<UserQuestionReadiness, String> {
        let Some(runtime) = self.runtime() else {
            return Ok(UserQuestionReadiness::Ready);
        };
        let questions = runtime.user_answers(self.task.run_id)?;
        if questions
            .iter()
            .any(|question| question.answer.is_some() && !self.has_user_answer(question))
        {
            return Ok(UserQuestionReadiness::AnswersAvailable);
        }
        if questions
            .iter()
            .any(|question| question.blocking && question.is_pending())
        {
            return Ok(UserQuestionReadiness::Waiting);
        }
        Ok(UserQuestionReadiness::Ready)
    }

    pub(crate) fn user_question_completion_check(&self) -> Result<(), String> {
        match self.user_question_readiness()? {
            UserQuestionReadiness::Ready => Ok(()),
            UserQuestionReadiness::AnswersAvailable => Err(
                "New user answers have arrived. Read and apply them before finishing.".into(),
            ),
            UserQuestionReadiness::Waiting => Err(
                "Required user answers are pending. Continue independent work; stop your turn to wait for the answer.".into(),
            ),
        }
    }

    /// IDs of answered questions that are already in this run's history. A tool
    /// that waits for an answer to arrive treats any other answer as new: the
    /// answer text itself is injected later by `flush_user_answers`, once.
    pub(crate) fn delivered_answer_ids(&self) -> std::collections::HashSet<String> {
        let Some(runtime) = self.runtime() else {
            return std::collections::HashSet::new();
        };
        runtime
            .user_answers(self.task.run_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|question| question.answer.is_some() && self.has_user_answer(question))
            .map(|question| question.id)
            .collect()
    }

    pub(super) fn flush_user_answers(&mut self) -> Result<bool, String> {
        let Some(runtime) = self.runtime() else {
            return Ok(false);
        };
        let questions = runtime.user_answers(self.task.run_id)?;
        let mut received = false;
        for question in questions {
            // Only a stored answer is delivered; a cancelled question has none.
            let Some(message) = question.answer_message() else {
                continue;
            };
            if self.answered_questions.contains(&question.id) {
                continue;
            }
            // A restored run rebuilds its in-memory set from the persisted user
            // message. Reinjecting it on every restart duplicates instructions.
            let already_in_history = self.has_user_answer(&question);
            self.answered_questions.insert(question.id.clone());
            if !already_in_history {
                // The message tag carries who answered, so a parent agent's answer
                // cannot pass for the user's.
                self.begin_internal_input();
                // A host answer is the user's own input; an agent's answer is not.
                if matches!(
                    question.answer_origin,
                    Some(
                        event_bus::AnswerOrigin::ParentAgent { .. }
                            | event_bus::AnswerOrigin::LaneLead { .. }
                    )
                ) {
                    self.context.push_generated_user(&message);
                    if let Some(source) = presented_inputs::answer_source(&question) {
                        self.present_input(source, &message);
                    }
                } else {
                    self.context.push_user(&message);
                }
                self.restore_allowance_for_answer(&runtime, &question);
                match &question.answer_origin {
                    Some(event_bus::AnswerOrigin::ParentAgent { answered_by_run_id }) => {
                        self.observe_parent_input(answered_by_run_id);
                    }
                    Some(event_bus::AnswerOrigin::Host { .. }) if self.task.parent.is_some() => {
                        self.budget.reset_elapsed();
                    }
                    _ => {}
                }
                received = true;
            }
        }
        if received {
            self.publish_message_count();
            self.resumed = true;
        }
        Ok(received)
    }

    /// The user's direct answer, new to the history, restores the non-human recovery allowance.
    /// A lane question its lead routed to the user does not, and neither does one whose route
    /// cannot be read.
    fn restore_allowance_for_answer(&mut self, runtime: &AgentRuntime, question: &UserQuestion) {
        let host = event_bus::AnswerOrigin::Host {
            channel: Default::default(),
        };
        if !self.sdk_unattended_boundary || question.answer_origin.as_ref() != Some(&host) {
            return;
        }
        let Some(store) = runtime.shared.run_store.get() else {
            return;
        };
        match store.handle.lane_question_routing(question.id.clone()) {
            Ok(route) if !route.as_ref().is_some_and(|route| route.routed_by_lead) => {
                self.sdk_unattended_boundary = false;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(run = %self.task.run_id, %error, "the answered question's route cannot be read; the recovery allowance stays used");
            }
        }
    }

    fn has_user_answer(&self, question: &UserQuestion) -> bool {
        self.answered_questions.contains(&question.id)
            || answer_in_history(&self.context.messages, question)
    }
}

fn answer_in_history(messages: &[providers::Message], question: &UserQuestion) -> bool {
    crate::AgentRuntime::answer_is_in_history(messages, question)
}

#[cfg(test)]
mod allowance_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_answer_requires_matching_user_message_not_model_claim() {
        let question = UserQuestion {
            responder: None,
            routing_revision: 0,
            management_revision: None,
            id: "question-1".into(),
            run_id: "run-1".into(),
            root_run_id: "run-1".into(),
            root_name: "chat:Worker:thread".into(),
            recipient_run_ids: Vec::new(),
            group_id: "qgroup-test".into(),
            group_title: "scope?".into(),
            group_index: 0,
            group_size: 1,
            created_at_ns: 0,
            heading: "scope?".into(),
            body: "scope?".into(),
            options: vec![],
            blocking: true,
            answer: Some("A".into()),
            answer_origin: None,
            cancelled: false,
        };
        let mut message = providers::Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: question.answer_message().unwrap(),
            }],
        };
        assert!(!answer_in_history(&[message.clone()], &question));
        message.role = Role::User;
        assert!(answer_in_history(&[message], &question));
    }
}
