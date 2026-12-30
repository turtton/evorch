use super::*;
use crate::quiesce::{ForceRequest, LifecycleInterrupt};
use crate::restore::lifecycle::{
    JoinedShutdownOutcome, LifecycleReceipt, ShutdownDispatchJoin, ShutdownOperation,
};
use providers::ContentBlock;
use sandbox::approval::{ApprovalRegistry, ApprovalShutdown, ApprovalWaitKind};
use tokio::sync::watch;

pub(super) struct PendingCall {
    pub(super) index: usize,
    pub(super) id: String,
    pub(super) name: String,
    /// Original input for ordinary error handling, not tool dispatch.
    pub(super) input: Value,
    pub(super) shell_poll: Option<Value>,
    pub(super) original_call_digest: Option<String>,
    /// The call of a cloud run that executes in its environment.
    pub(super) environment: bool,
}

pub(super) struct JoinedToolTask {
    pub(super) id: tokio::task::Id,
    pub(super) original_call_digest: Option<String>,
    pub(super) result: ToolResult,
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
        // Prefer a pending shell for the retained cause, otherwise pick the
        // first original call position rather than HashMap iteration order.
        if let Some(PendingCall {
            id,
            name,
            shell_poll,
            ..
        }) = pending.min_by_key(|call| (call.name != "shell", call.index))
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
    pub(super) fn original_tool_use(&self, batch: usize, id: &str) -> Option<&ContentBlock> {
        let mut uses =
            self.context.messages.get(batch)?.content.iter().filter(
                |block| matches!(block, ContentBlock::ToolUse { id: call, .. } if call == id),
            );
        let call = uses.next()?;
        uses.next().is_none().then_some(call)
    }

    fn shutdown_approval_owner(&self, id: &str, proof: &ApprovalShutdown) -> Option<u64> {
        let execution = self.runtime()?.execution_snapshot(self.task.run_id).ok()?;
        let registry = ApprovalRegistry::existing(&self.shared.bus)?;
        (execution.publication().incarnation() == self.task.publication.incarnation()
            && proof.belongs_to(
                &registry,
                &execution.approvals,
                &self.task.run_id.to_string(),
                id,
            ))
        .then(|| execution.approvals.evidence_generation())
    }

    pub(super) fn record_shutdown_approval(
        &mut self,
        id: String,
        name: &str,
        proof: &ApprovalShutdown,
        batch: Option<usize>,
        joined: Option<JoinedToolTask>,
    ) {
        use JoinedShutdownOutcome::*;
        let before_effect = |operation| Some(InterruptedBeforeEffect { operation });
        let outcome = match proof.kind() {
            ApprovalWaitKind::Prepared
            | ApprovalWaitKind::NetworkScope
            | ApprovalWaitKind::McpScope => None,
            ApprovalWaitKind::ShellStart => before_effect(ShutdownOperation::ShellStart),
            ApprovalWaitKind::ShellStdinOrClose => {
                before_effect(ShutdownOperation::ShellStdinOrClose)
            }
            ApprovalWaitKind::FileOperation => before_effect(ShutdownOperation::FileOperation),
            ApprovalWaitKind::ExecutorBody => before_effect(ShutdownOperation::ExecutorBody),
            ApprovalWaitKind::EvalStart => before_effect(ShutdownOperation::EvalStart),
            ApprovalWaitKind::EvalApplyConfig => before_effect(ShutdownOperation::EvalApplyConfig),
            ApprovalWaitKind::Retry => Some(FirstAttemptCompletedRetryInterrupted),
            // Host-owned (ADR 0047): a tool call never waits on one, so none ends here.
            ApprovalWaitKind::DiscordReply => None,
        };
        let execution_attempt = self.shutdown_approval_owner(&id, proof);
        if outcome.is_none()
            && joined.is_none()
            && execution_attempt.is_some()
            && batch
                .and_then(|index| self.original_tool_use(index, &id))
                .is_some()
        {
            self.record_skipped_lifecycle_call(id, name, LifecycleInterrupt::Shutdown);
            return;
        }

        let (dispatch, result) = match joined {
            Some(join) => (
                join.original_call_digest.map(|digest| (join.id, digest)),
                join.result,
            ),
            None => (None, ToolResult::error(tools::result::BEFORE_EFFECT)),
        };
        self.ledger_tool_completed(name, &id, &result);
        // Hash the block as actually appended to history, after output
        // limiting, control-marker escaping, and redaction.
        self.context.push_tool_result(&id, result);
        let evidence = (|| {
            let batch = batch?;
            let call = self.original_tool_use(batch, &id)?;
            let result = self.context.messages.last()?.content.first()?;
            ShutdownDispatchJoin::observed(
                self.task.run_id,
                self.task.publication.incarnation(),
                execution_attempt?,
                u64::try_from(batch).ok()?.checked_add(1)?,
                dispatch?,
                outcome?,
                (call, result),
            )
        })();
        if let Some((join, receipt)) = evidence {
            self.context.provenance.shutdown_dispatch_joins.push(join);
            self.context.provenance.lifecycle_receipts.push(receipt);
        } else {
            self.context.unproven_shutdown = true;
        }
        self.publish_message_count();
    }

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
            self.ledger_meta_completed("delegate", &id, &dispatch);
            self.record_tool_outcome("delegate", &dispatch.result, None);
            // Retire only this completed call, not other restored waits.
            self.recovery_waits.retain(|wait| wait.tool_call_id != id);
            dispatch
                .observations
                .present_result(self, id, dispatch.result);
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
