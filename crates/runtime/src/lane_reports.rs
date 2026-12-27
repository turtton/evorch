//! One runtime Report boundary: immutable scope/current root,
//! then management CAS. Storage deliberately does not authenticate run generations.
use crate::{AgentRuntime, RunId, lanes::LaneError};
#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_LANE_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// The refusal of an oversized report says the limit counts UTF-8 bytes and that nothing was
/// stored, so the model shortens and resends. Other refusals keep the shared wording.
pub(crate) fn report_rejection(error: &event_bus::LaneValidationError) -> String {
    use event_bus::LaneValidationKind::TooLarge;
    match (&error.kind, error.field) {
        (TooLarge { .. }, "report") => format!(
            "{error} (UTF-8 bytes of the report serialized as JSON, not characters). Nothing was stored: shorten the summary or drop references and call lane_report again."
        ),
        (TooLarge { .. }, _) => format!(
            "{error} (UTF-8 bytes, not characters). Nothing was stored: shorten it and call lane_report again."
        ),
        _ => error.to_string(),
    }
}

impl AgentRuntime {
    pub(crate) fn append_lane_agent_report(
        &self,
        caller: RunId,
        report: event_bus::LaneReportInput,
    ) -> Result<storage::lanes::LaneReportAppended, LaneError> {
        {
            let runs = self
                .shared
                .runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let run = runs
                .get(&caller)
                .ok_or_else(|| LaneError::new("lane_unavailable", "caller is not live"))?;
            if run.parent.is_some()
                || run.role != agents::Role::Orchestrator
                || run.config.lane_scope.is_none()
            {
                return Err(LaneError::new(
                    "lane_unavailable",
                    "only a lane root may report",
                ));
            }
        }
        self.validate_run_mutation(caller)
            .map_err(|e| LaneError::new("lane_unavailable", e))?;
        let store = self.shared.run_store.get().ok_or_else(|| {
            LaneError::new("storage_unavailable", "lane ledger is not configured")
        })?;
        let thread = self
            .goal_thread(caller)
            .ok_or_else(|| LaneError::new("lane_unavailable", "no lane thread"))?;
        let lane = store
            .handle
            .lane_by_thread(&thread)?
            .ok_or_else(|| LaneError::new("lane_unavailable", "lane record is missing"))?;
        if lane.root_run_id.as_deref() != Some(&caller.to_string())
            || lane.policy == event_bus::LanePolicy::Detached
        {
            return Err(LaneError::new(
                "lane_unavailable",
                "not the current managed lane root",
            ));
        }
        #[cfg(test)]
        if let Some(hook) = AFTER_LANE_READ.with(|h| h.borrow_mut().take()) {
            hook();
        }
        store
            .handle
            .append_lane_report_with_delivery(
                lane.lane_id,
                lane.management_revision,
                report,
                crate::run_store::review_time_ns(),
            )
            .map_err(|error| {
                // The stored form (identity and counters added) can be over the limit even
                // when the input was not.
                let guidance = match &error {
                    storage::StorageError::LaneInvalid(invalid)
                        if matches!(
                            invalid.kind,
                            event_bus::LaneValidationKind::TooLarge { .. }
                        ) =>
                    {
                        Some(report_rejection(invalid))
                    }
                    _ => None,
                };
                let mut lane_error = LaneError::from(error);
                if let Some(message) = guidance {
                    lane_error.message = message;
                }
                lane_error
            })
            .inspect(|appended| self.sync_lane_plan(&appended.lane.lane_id))
    }
}
