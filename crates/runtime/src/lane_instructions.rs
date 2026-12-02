//! A lane lead's supplements and brief revisions (ADR 0044 §5). The caller is the
//! dispatcher-supplied run, never a model-supplied ID. Acceptance is one storage commit;
//! the lane conversation receives the text later, at a safe boundary, through the
//! durable outbox.
use crate::{AgentRuntime, RunId, lanes::LaneError};
pub use storage::lane_instructions::{
    LaneInstructionAction, LaneInstructionDelivery, LaneInstructionRequest, LaneInstructionResult,
};
use storage::{lane_instructions::LaneInstructionActor, lane_management::LaneManagementActor};

#[derive(Debug, serde::Serialize)]
pub struct LaneInstructionOutcome {
    /// The original commit result, also on a replay after later edits.
    pub operation: LaneInstructionResult,
    /// A fresh observation: acceptance does not mean the lane has read the text.
    pub delivery: Option<LaneInstructionDelivery>,
}

fn instruction_error(error: storage::StorageError) -> LaneError {
    match error {
        storage::StorageError::LaneManagement(reason) => {
            LaneError::new(reason.as_str(), reason.as_str())
        }
        other => other.into(),
    }
}

impl AgentRuntime {
    /// Accept a supplement or brief revision for a lane the caller currently leads.
    ///
    /// # Errors
    /// The caller is not the lane's current lead root, a revision fence failed, the
    /// operation ID was reused for another request, the lane has not started, the input
    /// is invalid, or the ledger failed. Nothing is stored on an error.
    pub fn send_lane_instruction(
        &self,
        caller: RunId,
        request: LaneInstructionRequest,
    ) -> Result<LaneInstructionOutcome, LaneError> {
        let _retention_admission = self.retention_run_admission(caller);
        self.deny_deleted_run(&caller.to_string())
            .map_err(|e| LaneError::new("thread_deleted", e.to_string()))?;
        let store = self.shared.run_store.get().ok_or_else(|| {
            LaneError::new("storage_unavailable", "lane ledger is not configured")
        })?;
        // Same lock order as management, question resolution and restore.
        let completion = store
            .restore_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (actor, _) = self.lane_lead_actor(store, caller)?;
        let LaneManagementActor::Lead {
            thread_id,
            root_run_id,
        } = actor
        else {
            return Err(LaneError::new("not_current_lead", "caller is not a lead"));
        };
        let lane_id = request.lane_id.clone();
        let revises_brief = matches!(request.action, LaneInstructionAction::ReviseBrief { .. });
        let operation = store
            .handle
            .apply_lane_instruction(
                request,
                LaneInstructionActor {
                    thread_id,
                    root_run_id,
                },
                crate::run_store::review_time_ns(),
            )
            .map_err(instruction_error)?;
        // The commit is the acceptance. A failed read-back must not turn it into a
        // retryable error: the receipt answers the retry.
        let delivery = operation.instruction_seq.and_then(|seq| {
            store
                .handle
                .lane_instruction_delivery(&lane_id, seq)
                .ok()
                .flatten()
        });
        let lane = store.handle.lane(&lane_id).ok().flatten();
        // A brief revision moves the revision and clears the lane's current close, but
        // appends no event of its own: tell the hosts to read the lane again.
        if revises_brief
            && operation.changed
            && !operation.replayed
            && let Some(lane) = &lane
        {
            self.shared.bus.emit(event_bus::Event::new(
                lane.brief_revised_event(Some(caller.to_string())),
            ));
        }
        let destination = lane.map(|lane| lane.thread_id);
        drop(completion);
        if operation.changed {
            self.sync_lane_plan(&lane_id);
        }
        if delivery == Some(LaneInstructionDelivery::Queued)
            && let Some(thread) = destination
        {
            self.schedule_lane_deliveries(&thread);
        }
        Ok(LaneInstructionOutcome {
            operation,
            delivery,
        })
    }
}
