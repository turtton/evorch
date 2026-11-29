use super::*;
use crate::quiesce::{ForceRequest, LifecycleInterrupt};
use crate::restore::lifecycle::LifecycleReceipt;
use tokio::sync::watch;

pub(super) type CallIdentity = (usize, String, String, Value);

/// Dispatched work always drains through its original owner. The watch is
/// diagnostic only: it never queues a stop or changes the actual result.
pub(super) struct WaveInterrupts(Option<watch::Receiver<u64>>);

impl WaveInterrupts {
    pub(super) fn new(state: &LoopState) -> Self {
        Self(state.runtime().map(|r| r.subscribe_restart_state()))
    }

    pub(super) async fn changed(&mut self) {
        if let Some(rx) = &mut self.0
            && rx.changed().await.is_ok()
        {
            return;
        }
        self.0 = None;
        std::future::pending::<()>().await
    }

    pub(super) fn observe<'a>(
        &self,
        state: &LoopState,
        pending: impl Iterator<Item = &'a CallIdentity>,
    ) {
        let Some(runtime) = state.runtime() else {
            return;
        };
        if runtime.shared.quiesce.running() {
            return;
        }
        let forcing = state.active_lifecycle_interrupt().is_some();
        // Prefer a pending shell for the retained cause, otherwise pick the
        // first original call position rather than HashMap iteration order.
        if let Some((_, id, name, _)) = pending
            .filter(|(_, _, name, _)| forcing || name == "shell")
            .min_by_key(|(position, _, name, _)| (name != "shell", *position))
        {
            let job = (name == "shell")
                .then(|| {
                    state
                        .shared
                        .executor
                        .shell_job_snapshots(&state.task.run_id.to_string())
                })
                .and_then(|jobs| {
                    jobs.into_iter()
                        .find(|job| job.call_id.as_ref() == Some(id))
                });
            runtime.shared.quiesce.block_uninterruptible(
                state.task.run_id,
                &state.task.publication.incarnation(),
                crate::quiesce::RestartBlockerKind::UnfinishedToolBatch,
                Some(id),
                name,
                job.as_ref().map(|job| job.identity.id()),
            );
        }
    }
}

impl LoopState {
    pub(crate) fn active_lifecycle_interrupt(&self) -> Option<ForceRequest> {
        if self.interrupted().is_some() {
            return None;
        }
        self.runtime()?
            .lifecycle_interrupt_for(self.task.run_id, &self.task.publication.incarnation())
    }

    pub(in crate::agent_loop) fn finish_delegate_wave(
        &mut self,
        dispatched: impl IntoIterator<Item = (String, meta::DispatchResult)>,
        skipped: impl IntoIterator<Item = (String, LifecycleInterrupt)>,
    ) {
        for (id, dispatch) in dispatched {
            self.ledger_tool_completed("delegate", &id, &dispatch.result);
            self.record_tool_outcome("delegate", &dispatch.result, None);
            // Retire only this completed call, not other restored waits.
            self.recovery_waits.retain(|wait| wait.tool_call_id != id);
            self.context.push_tool_result(id, dispatch.result);
            dispatch.observations.presented(self);
            self.publish_message_count();
        }
        self.delegate_wait_calls.clear();
        for (id, reason) in skipped {
            self.record_skipped_lifecycle_call(id, "delegate", reason);
        }
    }

    pub(super) fn record_skipped_lifecycle_call(
        &mut self,
        id: String,
        name: &str,
        reason: LifecycleInterrupt,
    ) {
        let result = ToolResult::error(reason.result(false));
        self.ledger_tool_completed(name, &id, &result);
        self.context
            .provenance
            .lifecycle_receipts
            .push(LifecycleReceipt {
                call_id: id.clone(),
                reason,
            });
        self.context.push_tool_result(id, result);
        self.publish_message_count();
    }
}
