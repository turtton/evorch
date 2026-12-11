//! Responder routing is independent of continuation inheritance.
use crate::{AgentRuntime, RunId, lanes::LaneError};
use event_bus::lane::LaneDeliveryBinding;
use event_bus::{AnswerOrigin, Event, ToolEvent, UserQuestion};
use storage::lane_delivery::{
    LaneGroupAction, LaneGroupMutation, LaneQuestionCursor, LaneQuestionPage,
};

/// PR C connects these hooks to its installed durable delivery host. Until then
/// an unbound host preserves Phase 1b user routing, and scheduling is a no-op.
pub(crate) trait LaneQuestionBindingSource {
    fn lane_question_binding(&self) -> LaneDeliveryBinding {
        LaneDeliveryBinding::Unbound
    }
    fn schedule_lane_question_delivery(&self, _thread_id: &str) {}
    fn record_lane_question_report_progress(
        &self,
        _report: &event_bus::LaneReport,
    ) -> Result<(), LaneError> {
        Ok(())
    }
}
impl LaneQuestionBindingSource for AgentRuntime {
    fn lane_question_binding(&self) -> LaneDeliveryBinding {
        self.lane_delivery_binding()
    }
    fn schedule_lane_question_delivery(&self, thread_id: &str) {
        self.schedule_lane_deliveries(thread_id);
    }
    fn record_lane_question_report_progress(
        &self,
        report: &event_bus::LaneReport,
    ) -> Result<(), LaneError> {
        self.record_lane_report_progress(report)
    }
}

/// The lead's decision on one whole group.
pub(crate) struct LaneAnswerRequest {
    pub group_id: String,
    pub management_revision: u64,
    pub routing_revision: u64,
    pub operation_id: String,
    pub decision: LaneDecision,
}

pub(crate) enum LaneDecision {
    /// Answers as the lead, one text per question of the group.
    Answer(Vec<(String, String)>),
    /// Hands the original group to the user, with an optional note for them.
    RouteToUser { note: Option<String> },
}

impl AgentRuntime {
    fn current_question_lead(
        &self,
        caller: RunId,
    ) -> Result<(String, crate::RunConfig), LaneError> {
        let (thread, config) = self.lane_lead(caller)?;
        let entry = self
            .entry(caller)
            .map_err(|e| LaneError::new("not_current_lead", e))?;
        if !matches!(
            *entry.phase_rx.borrow(),
            event_bus::AgentRunPhase::Pending
                | event_bus::AgentRunPhase::Running
                | event_bus::AgentRunPhase::Waiting
        ) || entry.execution.cancel_tx.borrow().is_interrupted()
        {
            return Err(LaneError::new("not_current_lead", "lead is not live"));
        }
        drop(entry);
        if let Some(store) = self.shared.run_store.get()
            && store
                .thread(&thread)?
                .and_then(|t| t.root_run_id)
                .as_deref()
                != Some(&caller.to_string())
        {
            return Err(LaneError::new(
                "not_current_lead",
                "caller is not the current lead root",
            ));
        }
        if let Some(store) = self.shared.run_store.get()
            && let Some(destination) = store.handle.lane_delivery_destination(thread.clone())?
            && let Some(owner) = destination.owner
            && owner.root_run_id != caller.to_string()
        {
            return Err(LaneError::new(
                "not_current_lead",
                "a different lead root is bound",
            ));
        }
        Ok((thread, config))
    }

    pub(crate) fn list_lane_questions(
        &self,
        caller: RunId,
        cursor: Option<LaneQuestionCursor>,
    ) -> Result<LaneQuestionPage, LaneError> {
        let (thread, _) = self.current_question_lead(caller)?;
        let store = self.shared.run_store.get().ok_or_else(|| {
            LaneError::new("storage_unavailable", "question storage is not configured")
        })?;
        store
            .handle
            .lane_questions(thread, cursor)
            .map_err(question_error)
    }

    /// Authenticate once, validate the current root binding before the storage
    /// CAS, then publish the committed projection. Never impersonate a parent or
    /// write trusted-user evidence. Offline continuation belongs to the outbox.
    pub(crate) fn resolve_lane_question_group(
        &self,
        caller: RunId,
        request: LaneAnswerRequest,
    ) -> Result<Vec<UserQuestion>, LaneError> {
        let store = self.shared.run_store.get().ok_or_else(|| {
            LaneError::new("storage_unavailable", "question storage is not configured")
        })?;
        // Match parent-answer/restore lock order: completion gate, then current root binding.
        let _completion = store
            .restore_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (thread, _config) = self.current_question_lead(caller)?;
        let group = store
            .user_question_group(&request.group_id)?
            .ok_or_else(|| LaneError::new("unknown_group", "no such question group"))?;
        let route = store
            .handle
            .lane_question_routing(group[0].id.clone())?
            .ok_or_else(|| LaneError::new("missing_routing", "question has no lane routing"))?;
        let destination = route.requester.thread_id;
        let action = match request.decision {
            LaneDecision::Answer(answers) => LaneGroupAction::Answer {
                answers,
                origin: AnswerOrigin::LaneLead {
                    run_id: caller.to_string(),
                    thread_id: thread.clone(),
                },
            },
            LaneDecision::RouteToUser { note } => LaneGroupAction::RouteToUser { note },
        };
        let answered = matches!(action, LaneGroupAction::Answer { .. });
        let questions = store
            .handle
            .mutate_lane_question_group(LaneGroupMutation {
                lane_id: route.lane_id,
                group_id: request.group_id,
                lead_thread_id: thread,
                expected_management_revision: request.management_revision,
                expected_routing_revision: request.routing_revision,
                operation_id: request.operation_id,
                action,
                at_ns: crate::run_store::review_time_ns(),
            })
            .map_err(question_error)?;
        drop(_completion);
        self.publish_lane_question_group(&questions, answered, &destination);
        Ok(questions)
    }

    /// What follows the commit of a group decision: the question caches, the UI projection, the
    /// live requester (it observes `question_version`) and, for an answer, the delivery that
    /// restores a requester that is not live. A federated decision takes the same steps.
    pub(crate) fn publish_lane_question_group(
        &self,
        questions: &[UserQuestion],
        answered: bool,
        destination: &str,
    ) {
        for question in questions {
            self.cache_wait_question(question);
            self.shared
                .bus
                .emit(Event::new(ToolEvent::UserQuestionUpdated {
                    question: question.clone(),
                }));
        }
        self.shared
            .question_version
            .send_modify(|v| *v = v.wrapping_add(1));
        if answered {
            LaneQuestionBindingSource::schedule_lane_question_delivery(self, destination);
        }
    }
}

pub(super) fn question_error(error: storage::StorageError) -> LaneError {
    use storage::StorageError;
    let code = match &error {
        StorageError::LaneOperation(reason) => reason.as_str(),
        StorageError::QuestionAlreadyAnswered => "already_answered",
        StorageError::QuestionCancelled => "question_cancelled",
        StorageError::StaleRevision {
            kind: "routing", ..
        } => "stale_routing",
        StorageError::StaleRevision {
            kind: "management", ..
        } => "stale_management",
        StorageError::LaneDeliveryConflict(code) => code,
        StorageError::Serialization(_) => "invalid_input",
        _ => "storage_error",
    };
    LaneError::new(code, error.to_string())
}
