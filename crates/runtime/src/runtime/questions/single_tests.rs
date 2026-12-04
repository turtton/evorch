//! One-question helpers for the lane operations. A question asked on its own is a
//! group of one, so deciding or forwarding "the question" is the group operation: nothing
//! here is a second path into the runtime.
use super::routing::{LaneAnswerRequest, LaneDecision};
use crate::{AgentRuntime, RunId, lanes::LaneError};
use event_bus::UserQuestion;
use event_bus::lane::QuestionRouting;

/// A lead's decision on a group of one: `answer: None` routes it to the user.
pub(crate) struct SingleLaneAnswer {
    pub question_id: String,
    pub management_revision: u64,
    pub routing_revision: u64,
    pub operation_id: String,
    pub answer: Option<String>,
}

pub(crate) trait SingleLaneQuestion {
    fn resolve_lane_question(
        &self,
        caller: RunId,
        request: SingleLaneAnswer,
    ) -> Result<UserQuestion, LaneError>;
    fn forward_lane_question(
        &self,
        caller: RunId,
        question_id: &str,
        operation_id: &str,
    ) -> Result<QuestionRouting, LaneError>;
}

fn group_of_one(runtime: &AgentRuntime, id: &str) -> Result<UserQuestion, LaneError> {
    let question = runtime
        .user_question(id)
        .map_err(|error| LaneError::new("storage_unavailable", error))?
        .ok_or_else(|| LaneError::new("unknown_question", "unknown question"))?;
    assert_eq!(question.group_size, 1, "{id} belongs to a larger group");
    Ok(question)
}

impl SingleLaneQuestion for AgentRuntime {
    fn resolve_lane_question(
        &self,
        caller: RunId,
        request: SingleLaneAnswer,
    ) -> Result<UserQuestion, LaneError> {
        let question = group_of_one(self, &request.question_id)?;
        let decision = match request.answer {
            Some(answer) => LaneDecision::Answer(vec![(question.id.clone(), answer)]),
            None => LaneDecision::RouteToUser { note: None },
        };
        let mut questions = self.resolve_lane_question_group(
            caller,
            LaneAnswerRequest {
                group_id: question.group_id,
                management_revision: request.management_revision,
                routing_revision: request.routing_revision,
                operation_id: request.operation_id,
                decision,
            },
        )?;
        Ok(questions.remove(0))
    }

    fn forward_lane_question(
        &self,
        caller: RunId,
        question_id: &str,
        operation_id: &str,
    ) -> Result<QuestionRouting, LaneError> {
        let question = group_of_one(self, question_id)?;
        let mut routes =
            self.forward_lane_question_group(caller, &question.group_id, operation_id)?;
        Ok(routes.remove(0))
    }
}
