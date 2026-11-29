use super::*;
use crate::quiesce::{ForceRequest, LifecycleInterrupt};
use crate::restore::lifecycle::LifecycleReceipt;
use std::collections::BTreeMap;
use tokio::sync::watch;

pub(super) type CallIdentity = (usize, String, String, Value);

/// A wave remains solely owned by the loop. A timeout requests teardown but
/// never aborts the task set or drops any pending result or shell waiter.
pub(super) struct WaveInterrupts {
    state_changes: Option<watch::Receiver<u64>>,
    shell_changes: Option<watch::Receiver<u64>>,
    signalled: BTreeMap<(u64, String), LifecycleInterrupt>,
}

impl WaveInterrupts {
    pub(super) fn new(state: &LoopState) -> Self {
        Self {
            state_changes: state.runtime().map(|r| r.subscribe_restart_state()),
            shell_changes: state.shared.executor.subscribe_shell_job_changes(),
            signalled: BTreeMap::new(),
        }
    }

    pub(super) async fn changed(&mut self) {
        async fn watch(rx: &mut Option<watch::Receiver<u64>>) {
            if let Some(rx) = rx
                && rx.changed().await.is_ok()
            {
                return;
            }
            *rx = None;
            std::future::pending::<()>().await;
        }
        tokio::select! {
            () = watch(&mut self.state_changes) => {},
            () = watch(&mut self.shell_changes) => {},
        }
    }

    pub(super) fn observe<'a>(
        &mut self,
        state: &LoopState,
        pending: impl Iterator<Item = &'a CallIdentity>,
    ) {
        let Some(request) = state.active_lifecycle_interrupt() else {
            return;
        };
        let jobs = state
            .shared
            .executor
            .shell_job_snapshots(&state.task.run_id.to_string());
        let mut blocked = None;
        for call in pending {
            let (_, id, name, input) = call;
            let shell = jobs.iter().find(|job| {
                name == "shell"
                    && match input["action"].as_str().unwrap_or("start") {
                        "start" => job.call_id.as_ref() == Some(id),
                        "poll" | "stdin" | "stop" => {
                            input["job_id"].as_str() == Some(job.handle.as_str())
                        }
                        _ => false,
                    }
            });
            if let Some(job) = shell {
                let key = (request.generation, job.identity.id().to_owned());
                if !self.signalled.contains_key(&key) && state.request_job_interrupt(request, job) {
                    self.signalled.insert(key, request.reason);
                }
            } else if name != "shell" && blocked.is_none() {
                blocked = Some((id, name));
            }
        }
        if let Some((id, name)) = blocked
            && let Some(runtime) = state.runtime()
        {
            runtime.shared.quiesce.block_uninterruptible(
                state.task.run_id,
                &state.task.publication.incarnation(),
                id,
                name,
            );
        }
    }

    /// Only call after a successful join. A running/ordinary result cannot be
    /// reclassified even if its job later produces a lifecycle receipt.
    pub(super) fn joined_result(
        &self,
        state: &mut LoopState,
        id: &str,
        result: &mut ToolResult,
    ) -> Option<LifecycleInterrupt> {
        if let Some((generation, job)) = result.lifecycle_shell_interruption()
            && let Some(reason) = self.signalled.get(&(generation, job.to_owned())).copied()
        {
            let receipt = LifecycleReceipt {
                call_id: id.to_owned(),
                reason,
                shell_job: Some(job.to_owned()),
            };
            result.is_error = true;
            result
                .content
                .insert_str(0, &format!("{}\n", reason.result(true)));
            state.context.provenance.lifecycle_receipts.push(receipt);
            Some(reason)
        } else {
            None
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

    pub(crate) fn request_job_interrupt(
        &self,
        request: ForceRequest,
        job: &tools::ShellJobSnapshot,
    ) -> bool {
        if self.interrupted().is_some()
            || job.nested
            || job.owner_run != self.task.run_id.to_string()
        {
            return false;
        }
        self.runtime().is_some_and(|runtime| {
            runtime
                .signal_lifecycle_shell_job(
                    request,
                    self.task.run_id,
                    &self.task.publication.incarnation(),
                    &self.shared.executor,
                    &job.identity,
                )
                .unwrap_or(false)
        })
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
                shell_job: None,
            });
        self.context.push_tool_result(id, result);
        self.publish_message_count();
    }
}
