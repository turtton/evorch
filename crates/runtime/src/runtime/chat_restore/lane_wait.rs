//! A lane delivery wake that stops at a saved wait only the lane chat's Resume continues.
//!
//! The ordinary loader refuses a root whose snapshot is a validated `ToolsWaiting`
//! boundary: aborting those waits is a human's explicit Continue, never an automatic
//! wake's. Retrying cannot change that, so the failure is classified instead of retried.
//! Nothing here writes, aborts a wait, synthesizes a ToolResult or replays a tool.
use super::*;
use storage::thread_index::SnapshotBundle;

impl AgentRuntime {
    /// Attach the classification to the ordinary loader's own failure, when `error` is one
    /// and a human Resume of this lane's chat would continue the saved wait. Any other
    /// failure, and any doubt, keeps `error` unchanged.
    pub(super) fn classify_lane_wake_failure(
        &self,
        run_id: RunId,
        store: &crate::RunStore,
        bundle: &SnapshotBundle,
        descriptor: &RunRestoreDescriptor,
        error: RuntimeError,
    ) -> RuntimeError {
        let Some(scope) = crate::lane_delivery::current_lane_wake() else {
            return error;
        };
        let RuntimeError::RunRestoreFailed {
            run_id: failed,
            reason,
        } = &error
        else {
            return error;
        };
        if !matches!(
            self.lane_wake_needs_chat_resume(run_id, &scope, store, bundle, descriptor),
            Ok(true)
        ) {
            return error;
        }
        RuntimeError::RunRestoreFailed {
            run_id: failed.clone(),
            reason: RunRestoreFailure::ChatResumeRequired {
                cause: Box::new(reason.clone()),
            },
        }
    }

    /// Every condition is read, none is assumed: the destination is this lane's current
    /// root, nothing local or in graph recovery owns the run, and the saved wait and its
    /// history are valid for the explicit Continue that would abort it.
    fn lane_wake_needs_chat_resume(
        &self,
        run_id: RunId,
        scope: &crate::lane_delivery::LaneWakeScope,
        store: &crate::RunStore,
        bundle: &SnapshotBundle,
        descriptor: &RunRestoreDescriptor,
    ) -> Result<bool, storage::StorageError> {
        let run = run_id.to_string();
        if descriptor.recovery_waits.is_empty()
            || scope.owner.root_run_id != run
            || descriptor.thread_id.as_deref() != Some(scope.thread.as_str())
        {
            return Ok(false);
        }
        match store.handle.lane_by_thread(&scope.thread)? {
            Some(lane)
                if lane.root_run_id.as_deref() == Some(run.as_str())
                    && lane.generation == scope.owner.generation
                    && !lane.is_operator_stopped() => {}
            None if scope.reminder
                && scope.owner.generation == 0
                && self.current_thread_root(&scope.thread) == Some(run_id) => {}
            _ => return Ok(false),
        }
        let paused = self
            .shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run_id)
            .is_some_and(|intent| intent.paused_recovery.is_some());
        if paused
            || self.shared.quiesce.active(run_id)
            || self
                .admission_snapshot(run_id)
                .is_some_and(|admission| admission.result.is_none())
            || store.with_database(|db| db.recovery_graph_owns_run(&run))?
            || self.require_manual_resume_open().is_err()
        {
            return Ok(false);
        }
        let role_matches = descriptor.category.as_deref().is_none_or(|category| {
            config::agent_categories::CategoryId::parse(category).is_some_and(|id| {
                Role::from_name(&descriptor.role).is_ok_and(|role| id.role() == role.config_key())
            })
        });
        Ok(role_matches
            && RestoredState::from_recovery_bundle(bundle, &descriptor.recovery_waits).is_ok())
    }
}
