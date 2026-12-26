use super::*;
use std::sync::Arc;
use tokio::time::Instant;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::quiesce::fixture::Fixture;
    use std::time::Duration;

    #[tokio::test]
    async fn exclusive_tail_is_recorded_under_its_original_id_without_dispatch() {
        let mut f =
            Fixture::with_execution_mode(2, false, false, tools::ToolExecutionMode::Exclusive);
        let run = f.start();
        f.model.entered.notified().await;
        f.model.release.add_permits(1);
        assert_eq!(f.entered.recv().await, Some(0));
        let attempt = f.runtime.begin_restart_quiesce().unwrap();
        f.runtime
            .begin_lifecycle_interrupt(
                &attempt,
                LifecycleInterrupt::Shutdown,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        f.release[0].add_permits(1);
        assert_eq!(f.completed.recv().await, Some(0));
        f.runtime.wait_quiesced().await.unwrap();
        assert!(f.entered.try_recv().is_err());
        assert!(f.intent(run).tool_intent.is_empty());
        let record = f
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        let restored = crate::restore::RestoredState::for_conversation(&record).unwrap();
        assert_eq!(restored.provenance.lifecycle_receipts.len(), 1);
        assert!(
            !serde_json::to_string(&restored.messages)
                .unwrap()
                .contains("ToolExecutionOutcomeUnknown")
        );
        let view = f.runtime.run_context_view(run).unwrap().unwrap();
        let outcomes = view
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                providers::ContentBlock::ToolResult {
                    tool_call_id,
                    is_error,
                    content,
                } => Some((
                    tool_call_id.as_str(),
                    *is_error,
                    content[0].text_or_image_note().into_owned(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            outcomes,
            [
                ("call-0", false, "result-0".to_owned()),
                (
                    "call-1",
                    true,
                    LifecycleInterrupt::Shutdown.result(false).to_owned()
                )
            ]
        );
        f.cleanup(run).await;
    }

    #[tokio::test]
    async fn completed_owner_result_wins_when_delivery_is_later_than_force() {
        let delivery = Arc::new(tokio::sync::Semaphore::new(0));
        let mut f = Fixture::with_outcome_delivery(
            1,
            false,
            false,
            tools::ToolExecutionMode::Exclusive,
            Some(delivery.clone()),
        );
        let run = f.start();
        f.model.entered.notified().await;
        f.model.release.add_permits(1);
        assert_eq!(f.entered.recv().await, Some(0));
        f.release[0].add_permits(1);
        // The owner already selected its real result, but the wave cannot
        // observe it yet. A force request must not replace that result.
        assert_eq!(f.completed.recv().await, Some(0));
        let attempt = f.runtime.begin_restart_quiesce().unwrap();
        f.runtime
            .begin_lifecycle_interrupt(
                &attempt,
                LifecycleInterrupt::Restart,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        assert_ne!(f.runtime.quiesce_state(), QuiesceState::Checkpointed);
        delivery.add_permits(1);
        f.runtime.wait_quiesced().await.unwrap();
        let record = f
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        let restored = crate::restore::RestoredState::for_conversation(&record).unwrap();
        assert!(restored.provenance.lifecycle_receipts.is_empty());
        let result = restored
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|b| match b {
                providers::ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                } if tool_call_id == "call-0" => Some((*is_error, content[0].text_or_image_note())),
                _ => None,
            })
            .unwrap();
        assert_eq!(result, (false, "result-0".into()));
        f.cleanup(run).await;
    }

    #[tokio::test]
    async fn unsupported_parallel_wave_is_not_aborted_or_acknowledged_partway() {
        let mut f = Fixture::new(2);
        let run = f.start();
        f.model.entered.notified().await;
        f.model.release.add_permits(1);
        let first = f.entered.recv().await.unwrap();
        let second = f.entered.recv().await.unwrap();
        assert_ne!(first, second);
        let attempt = f.runtime.begin_restart_quiesce().unwrap();
        let mut changed = f.runtime.subscribe_restart_state();
        f.runtime
            .begin_lifecycle_interrupt(
                &attempt,
                LifecycleInterrupt::Restart,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        loop {
            if let Some(blocker) = f
                .runtime
                .restart_blockers()
                .into_iter()
                .find_map(|b| b.uninterruptible_tool)
            {
                assert_eq!(blocker.tool_name, "read");
                assert!(matches!(blocker.call_id.as_str(), "call-0" | "call-1"));
                break;
            }
            changed.changed().await.unwrap();
        }
        f.release[first].add_permits(1);
        assert_eq!(f.completed.recv().await, Some(first));
        assert_ne!(f.runtime.quiesce_state(), QuiesceState::Checkpointed);
        f.release[second].add_permits(1);
        assert_eq!(f.completed.recv().await, Some(second));
        f.runtime.wait_quiesced().await.unwrap();
        assert!(f.intent(run).tool_intent.is_empty());
        f.cleanup(run).await;
    }
}

/// Why the enclosing lifecycle is quiescing. This does not stop the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleInterrupt {
    Restart,
    Shutdown,
}

impl LifecycleInterrupt {
    pub(crate) fn result(self, dispatched: bool) -> &'static str {
        match (self, dispatched) {
            (Self::Restart, true) => {
                "Interrupted by restart. Side effects may already have occurred; the operation was not automatically rerun."
            }
            (Self::Shutdown, true) => {
                "Interrupted by shutdown. Side effects may already have occurred; the operation was not automatically rerun."
            }
            (Self::Restart, false) => {
                "Interrupted by restart before dispatch. This call did not run; earlier calls may already have had side effects. Nothing was automatically rerun."
            }
            (Self::Shutdown, false) => {
                "Interrupted by shutdown before dispatch. This call did not run; earlier calls may already have had side effects. Nothing was automatically rerun."
            }
        }
    }

    pub(crate) fn matches_result(text: &str) -> bool {
        [Self::Restart, Self::Shutdown].into_iter().any(|reason| {
            [true, false]
                .into_iter()
                .any(|dispatched| text == reason.result(dispatched))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ForceRequest {
    pub(crate) generation: u64,
    pub(crate) reason: LifecycleInterrupt,
    deadline: Instant,
}

impl crate::AgentRuntime {
    pub(super) fn begin_clean_stop_interrupt(
        &self,
        attempt: &RestartAttempt,
        deadline: tokio::time::Instant,
        approvals: &sandbox::approval::ApprovalShutdownFence,
    ) -> Result<(), crate::RuntimeError> {
        let registry = sandbox::approval::ApprovalRegistry::for_bus(&self.event_bus());
        if !approvals.belongs_to(&registry) {
            return Err(crate::RuntimeError::RestartBusy);
        }
        let mut inner = self.shared.quiesce.lock();
        if !inner.clean_stop
            || !inner.clean_dispatch_closed
            || !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails)
            || attempt.generation() != inner.generation
            || inner.force.is_some()
        {
            return Err(crate::RuntimeError::RestartBusy);
        }
        inner.clean_approvals_fenced = true;
        inner.force = Some(ForceRequest {
            generation: inner.generation,
            reason: LifecycleInterrupt::Shutdown,
            deadline,
        });
        drop(inner);
        self.shared.quiesce.changed();
        Ok(())
    }

    pub fn begin_lifecycle_interrupt(
        &self,
        attempt: &RestartAttempt,
        reason: LifecycleInterrupt,
        deadline: Instant,
    ) -> Result<(), crate::RuntimeError> {
        if !cfg!(any(
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )) || !self.pending_approvals().is_empty()
        {
            return Err(crate::RuntimeError::RestartBusy);
        }
        let mut inner = self.shared.quiesce.lock();
        if !Arc::ptr_eq(&attempt.owner, &self.shared.dispatch_tails)
            || inner.clean_stop
            || attempt.generation() != inner.generation
            || !inner.requested
            || inner.cancelling
            || inner.shutting_down
            || inner.failure.is_some()
            || Instant::now() >= deadline
        {
            return Err(crate::RuntimeError::RestartBusy);
        }
        let request = ForceRequest {
            generation: inner.generation,
            reason,
            deadline,
        };
        if let Some(previous) = inner.force.filter(|old| old.generation == inner.generation) {
            return if previous == request {
                Ok(())
            } else {
                Err(crate::RuntimeError::RestartBusy)
            };
        }
        inner.force = Some(request);
        drop(inner);
        self.shared.quiesce.changed();
        Ok(())
    }

    pub(crate) fn lifecycle_interrupt_for(
        &self,
        run: RunId,
        incarnation: &str,
    ) -> Option<ForceRequest> {
        let inner = self.shared.quiesce.lock();
        let request = inner.force_for(run, incarnation)?;
        if inner.clean_stop {
            return inner.clean_approvals_fenced.then_some(request);
        }
        drop(inner);
        self.pending_approvals().is_empty().then_some(request)
    }
}

impl Inner {
    fn force_for(&self, run: RunId, incarnation: &str) -> Option<ForceRequest> {
        self.force.filter(|request| {
            self.requested
                && !self.cancelling
                && !self.shutting_down
                && self.failure.is_none()
                && request.generation == self.generation
                && Instant::now() < request.deadline
                && self
                    .intents
                    .get(&run)
                    .is_some_and(|intent| intent.active && intent.incarnation == incarnation)
        })
    }
}
