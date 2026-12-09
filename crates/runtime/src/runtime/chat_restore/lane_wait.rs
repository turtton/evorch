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
            || !self.lane_wake_destination_current(run_id, scope, store, descriptor, false)?
        {
            return Ok(false);
        }
        let paused = self.recovery_paused(run_id);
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

    /// The wake's destination is this lane's current root: the same run, thread, managed
    /// lane and generation, and not stopped by the operator. `managed_only` additionally
    /// requires a lane a lead still manages and leaves out the reminder thread without a
    /// lane row, which only the saved-wait classification serves.
    fn lane_wake_destination_current(
        &self,
        run_id: RunId,
        scope: &crate::lane_delivery::LaneWakeScope,
        store: &crate::RunStore,
        descriptor: &RunRestoreDescriptor,
        managed_only: bool,
    ) -> Result<bool, storage::StorageError> {
        let run = run_id.to_string();
        if scope.owner.root_run_id != run
            || descriptor.thread_id.as_deref() != Some(scope.thread.as_str())
        {
            return Ok(false);
        }
        Ok(match store.handle.lane_by_thread(&scope.thread)? {
            Some(lane) => {
                lane.root_run_id.as_deref() == Some(run.as_str())
                    && lane.generation == scope.owner.generation
                    && !lane.is_operator_stopped()
                    && (!managed_only || lane.policy.is_managed())
            }
            None => {
                !managed_only
                    && scope.reminder
                    && scope.owner.generation == 0
                    && self.current_thread_root(&scope.thread) == Some(run_id)
            }
        })
    }

    fn recovery_paused(&self, run_id: RunId) -> bool {
        self.shared
            .spawn_intents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&run_id)
            .is_some_and(|intent| intent.paused_recovery.is_some())
    }

    /// The error of an automatic wake that met a single `Activated` claim naming the run's
    /// current execution. The wake stays refused; only when every condition of the human's
    /// explicit Resume is read here, without writing anything, is the refusal the typed one
    /// that tells the lead and the user that the lane chat's Resume is needed. Any gate or
    /// history failure keeps the ordinary failure, with the run's ID and the failure's own
    /// fixed kind, and its retries.
    pub(super) fn activated_claim_refusal(
        &self,
        run_id: RunId,
        store: &crate::RunStore,
        bundle: &SnapshotBundle,
        descriptor: &RunRestoreDescriptor,
    ) -> RuntimeError {
        let fail = |reason| RuntimeError::RunRestoreFailed {
            run_id: run_id.to_string(),
            reason,
        };
        let ordinary = || {
            fail(RunRestoreFailure::UnsupportedConfig(
                "recovery claim requires explicit resolution before Continue".into(),
            ))
        };
        let Some(scope) = crate::lane_delivery::current_lane_wake() else {
            return ordinary();
        };
        if !matches!(
            self.lane_wake_destination_current(run_id, &scope, store, descriptor, true),
            Ok(true)
        ) || !self.shared.quiesce.running()
            || self.require_manual_resume_open().is_err()
            || self.recovery_paused(run_id)
            || self
                .admission_snapshot(run_id)
                .is_some_and(|admission| admission.result.is_none())
        {
            return ordinary();
        }
        // The explicit Resume's own conversion of this bundle; its result is dropped.
        let converted = if descriptor.recovery_waits.is_empty() {
            RestoredState::for_conversation_bundle(bundle)
        } else {
            let role_matches = descriptor.category.as_deref().is_none_or(|category| {
                config::agent_categories::CategoryId::parse(category).is_some_and(|id| {
                    Role::from_name(&descriptor.role)
                        .is_ok_and(|role| id.role() == role.config_key())
                })
            });
            if !role_matches {
                return fail(RunRestoreFailure::CorruptContext(
                    CorruptContextError::wait_category(),
                ));
            }
            RestoredState::for_human_recovery_bundle(bundle)
        };
        match converted {
            Ok(_) => fail(RunRestoreFailure::ActivatedClaimRequiresChatResume),
            Err(error) => error,
        }
    }
}
