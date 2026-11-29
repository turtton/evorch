use super::*;
use crate::quiesce::{ForceRequest, LifecycleInterrupt};
use crate::restore::lifecycle::LifecycleReceipt;
use tokio::sync::watch;

pub(super) struct PendingCall {
    pub(super) index: usize,
    pub(super) id: String,
    pub(super) name: String,
    /// Original input for ordinary error handling, not tool dispatch.
    pub(super) input: Value,
    pub(super) shell_poll: Option<Value>,
}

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
        ctx: &tools::executor::ToolExecutionContext,
        pending: impl Iterator<Item = &'a PendingCall>,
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
        if let Some(PendingCall {
            id,
            name,
            shell_poll,
            ..
        }) = pending
            .filter(|call| forcing || call.name == "shell")
            .min_by_key(|call| (call.name != "shell", call.index))
        {
            let job_id = if name != "shell" {
                None
            } else if let Some(args) = shell_poll {
                // Poll has its own call ID. Do not substitute a launch call
                // or another job if this handle is stale or not owned.
                state.shared.executor.running_shell_poll_handle(ctx, args)
            } else {
                state
                    .shared
                    .executor
                    .shell_job_snapshots(&ctx.run_id)
                    .into_iter()
                    .find(|job| job.call_id.as_ref() == Some(id))
                    .map(|job| job.identity.id().to_owned())
            };
            runtime.shared.quiesce.block_uninterruptible(
                state.task.run_id,
                &state.task.publication.incarnation(),
                crate::quiesce::RestartBlockerKind::UnfinishedToolBatch,
                Some(id),
                name,
                job_id.as_deref(),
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
                after_dispatch: None,
            });
        self.context.push_tool_result(id, result);
        self.publish_message_count();
    }
}
