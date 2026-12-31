//! No public terminal state until the old incarnation can no longer affect its successor.
use super::LoopState;
use crate::end_cause::EndCause;
use crate::runtime::TerminalSnapshot;
use event_bus::LifecycleEvent;

impl LoopState {
    pub(super) async fn finalize_clean_retirement(&mut self) {
        for (_, completion) in self.foreground_completions.drain(..) {
            completion.retire();
        }
        if let Some(lease) = &self.mcp_lease {
            lease
                .shutdown(tools::mcp::transport::ShutdownReason::Completed)
                .await;
        }
        self.mcp_cancellation.take();
        self.shared.executor.drain_post_edit_hooks().await;
        let run = self.task.run_id.to_string();
        self.shared.executor.cancel_shell_jobs(&run);
        let result = self
            .shared
            .executor
            .drain_shell_jobs(&run)
            .await
            .and_then(|()| self.shared.executor.release_shell_jobs(&run));
        if let Some(runtime) = self.runtime() {
            if let Err(error) = result {
                runtime.mark_clean_stop_cleanup_failed(error.to_string());
            }
            if let Some(detail) = self.run_js_unconfirmed_detail() {
                runtime.mark_clean_stop_cleanup_failed(detail);
            }
        }
    }

    pub(super) async fn finalize(&mut self) {
        let run_id = self.task.run_id.to_string();
        // Keep frozen metadata available to the terminal snapshot after session cleanup.
        if let Some(lease) = &self.mcp_lease {
            lease
                .shutdown(tools::mcp::transport::ShutdownReason::Completed)
                .await;
        }
        self.mcp_cancellation.take();
        // Cancelled tool futures may leave a supervisor reaping its child.
        // Every terminal path waits before shell or workspace teardown.
        self.shared.executor.drain_post_edit_hooks().await;
        let drained = match self.shared.executor.drain_shell_jobs(&run_id).await {
            Ok(()) => true,
            Err(error) => {
                self.finalization_error(format!(
                    "shell job cleanup failed; workspace retained: {error}"
                ));
                self.snapshot_diagnostic(&error);
                false
            }
        };
        let drained = if let Some(detail) = self.run_js_unconfirmed_detail() {
            self.finalization_error(format!(
                "run_js could not confirm that what it started has stopped ({detail}); workspace retained"
            ));
            false
        } else {
            drained
        };
        // No host input enters this incarnation from here: wait out a send in
        // progress, then take what never reached the context.
        crate::runtime::user_inbox::seal_off_thread(std::sync::Arc::clone(
            &self.channels.user_inbox,
        ))
        .await;
        let dropped = self.drain_undelivered_inbox();
        let uncertain = self.shared.executor.has_unobserved_shell_jobs(&run_id);
        // ADR 0027 §5: drain -> persist uncertainty/terminal history -> release
        // handles -> publish terminal.
        let (snapshot, saved) = {
            match crate::restore::persist_terminal_snapshot(self, &dropped) {
                Ok(snapshot) => {
                    let saved = matches!(
                        snapshot,
                        crate::checkpoint::SnapshotReference::RunContext { .. }
                    );
                    if saved {
                        self.snapshot_saved_diagnostic();
                    } else {
                        self.settle_unsaved_host_inputs(&dropped, "no_terminal_snapshot");
                    }
                    (snapshot, saved)
                }
                Err(error) => {
                    self.snapshot_diagnostic(&error);
                    // Nothing of a failed transaction was notified; settle separately,
                    // or leave the receipts for reconciliation. A failure after the
                    // commit leaves nothing to settle: the commit did it.
                    if !matches!(
                        error,
                        crate::restore::SnapshotError::IntentAfterCommit { .. }
                    ) {
                        self.settle_unsaved_host_inputs(&dropped, "terminal_snapshot_failed");
                    }
                    if uncertain
                        || matches!(error, crate::restore::SnapshotError::AssistantReference(_))
                    {
                        self.finalization_error(format!(
                            "terminal context snapshot failed: {error}"
                        ));
                        self.persistence_failure.get_or_insert_with(|| {
                            EndCause::from_snapshot(&error, self.intent_activity_failed.get())
                        });
                    }
                    (
                        crate::checkpoint::SnapshotReference::none(
                            crate::checkpoint::SnapshotNoneReason::WriteFailed,
                        ),
                        false,
                    )
                }
            }
        };
        // Without a run store there is no saved history the SDK session record could outlast.
        let lost = !saved
            && !matches!(
                snapshot,
                crate::checkpoint::SnapshotReference::None {
                    reason: crate::checkpoint::SnapshotNoneReason::NoRunStore,
                }
            );
        let unfollowed = if lost {
            TerminalSnapshot::Unsaved
        } else {
            TerminalSnapshot::Settled
        };
        if uncertain && !saved {
            let refused =
                "unobserved shell effects require a durable terminal snapshot; resources retained";
            // This replaces the reason set above, so it has to keep the storage error.
            self.finalization_error(match &self.persistence_failure {
                Some(cause) => format!("{refused}: {}", cause.text),
                None => refused.into(),
            });
        }
        // Never clear active authority when shell effects cannot be recorded.
        if self.run_state.phase() == event_bus::AgentRunPhase::Error
            && let Some(runtime) = self.runtime()
            && let Err(error) = runtime.record_lane_harness_failure(
                self.task.run_id,
                &self.lane_failure_episode,
                storage::lane_delivery::RUNTIME_FAILED,
                self.interrupted() != Some(crate::InterruptKind::Cancel),
                self.lane_failure
                    .map(crate::sdk_finished::LaneContinuationFailure::summary),
                self.persistence_failure
                    .as_ref()
                    .map(|cause| cause.text.as_str()),
            )
        {
            runtime.lane_delivery_diagnostic(
                Some(self.task.run_id),
                "lane_failure_report_failed",
                &error.to_string(),
            );
        }
        // Without unknown shell effects, snapshot failure remains a non-fatal
        // diagnostic and does not suppress ordinary completion or workspace cleanup.
        let released = if drained && (saved || !uncertain) {
            // Releasing handles erases their snapshots. Consume confirmed
            // teardown first, even if the asynchronous monitor has not run yet.
            self.sync_scratch_shell_users();
            match self.shared.executor.release_shell_jobs(&run_id) {
                Ok(()) => true,
                Err(error) => {
                    self.finalization_error(error.to_string());
                    self.snapshot_diagnostic(&error);
                    false
                }
            }
        } else {
            false
        };
        if released {
            self.release_scratch_usage();
        }
        if let Some(runtime) = self.runtime()
            && runtime.shared.quiesce.strict_restart_accounting()
            && (!drained || !saved || !released)
        {
            // Ordinary completion keeps ADR 0027's non-fatal snapshot policy,
            // but a restart may not turn failed teardown/persistence into success.
            runtime
                .shared
                .quiesce
                .fail("terminal finalization did not commit a safe checkpoint");
        }
        if released && let Some(memo) = self.take_pending_escalation() {
            // Handoff publishes its own terminal event and returns early. Retire
            // this incarnation before that publication, just like ordinary exit.
            self.record_intent_terminal();
            let shared = self.shared.runtime.clone();
            crate::escalation::handoff::complete(&shared, self, memo, unfollowed).await;
            return;
        }
        // The work period is over, whatever ended it. After a completed
        // escalation the source root no longer owns a list, so this is a no-op.
        // It must precede the terminal event and never changes how the run ended.
        self.reconcile_root_plan();
        self.record_intent_terminal();
        // A child that finished naturally with a saved snapshot its parent can continue from
        // keeps its SDK session's copy (see `publish_terminal_relay`).
        let followup = match (&snapshot, self.runtime()) {
            (crate::checkpoint::SnapshotReference::RunContext { receipt }, Some(runtime))
                if self.task.parent.is_some()
                    && self.run_state.phase() == event_bus::AgentRunPhase::Done =>
            {
                !crate::restore::saved_history_is_redacted(&self.context.messages)
                    && runtime.sdk_followup_eligible(self.task.run_id, receipt)
            }
            _ => false,
        };
        self.publish_terminal(if followup {
            TerminalSnapshot::Followup
        } else {
            unfollowed
        });
    }

    /// Settle host inputs no terminal snapshot records: `dropped` were never
    /// read, and unrecorded appends may have been. A failure leaves them
    /// accepted, which the host shows as of unknown delivery.
    fn settle_unsaved_host_inputs(&self, dropped: &[String], reason: &str) {
        #[cfg(test)]
        if let Some(runtime) = self.runtime()
            && let Ok(execution) = runtime.execution_snapshot(self.task.run_id)
        {
            runtime.execution_hook(
                crate::runtime::HookPoint::UnsavedHostInputsSettled,
                &execution,
            );
        }
        let transitions = self.terminal_host_inputs(dropped, None, reason);
        if let Some(runtime) = self.runtime() {
            runtime.settle_host_inputs(self.task.run_id, &transitions);
        }
    }

    fn finalization_error(&mut self, reason: String) {
        if let Some((previous, _)) = self.pending_terminal.take() {
            self.run_state = previous;
        }
        self.channels.result_tx.send_replace(None);
        self.pending_escalation = None;
        self.finish_error(reason);
    }

    pub(crate) fn publish_terminal(&mut self, snapshot: TerminalSnapshot) {
        let Some((_, event)) = self.pending_terminal.take() else {
            return;
        };
        let LifecycleEvent::AgentRunStateChanged { to, reason, .. } = &event else {
            return;
        };
        let phase = *to;
        self.publish_durable_task(phase, reason.clone());
        if let Some(runtime) = self.runtime() {
            self.terminal_dispatch =
                runtime.publish_terminal_with(self.task.run_id, event, snapshot);
        }
    }
}

#[cfg(test)]
mod scratch_tests {
    use crate::scratch::usage::tests::{Harness, has_shell_users};
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn shell_teardown_is_consumed_before_finalization_erases_job_handles() {
        let mut h = Harness::new().await;
        h.terminal(false);
        h.state.sync_scratch_shell_users();
        assert!(h.has_shell_users());
        h.terminal(true);
        *h.shell.release_probe.lock().unwrap() = Some(Box::new({
            let scratch = h.scratch.clone();
            let key = h.key.clone();
            move || {
                assert!(
                    !has_shell_users(&scratch, &key),
                    "teardown must be consumed before the job snapshot disappears"
                );
            }
        }));
        h.state.finalize().await;
        assert_eq!(h.shell.released.load(Ordering::SeqCst), 1);
        assert!(!h.has_users());
    }
}
