//! What one chat restore does with the cloud tool calls a restart interrupted (ADR 0056
//! §10): refuse before writing, adopt the recovery notices into the history once, keep them
//! and their receipts in the restore's own write, and tell a person what cannot be vouched
//! for. For a run without a cloud ledger none of it reads or changes anything.

use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event, LanePolicy, event::diagnostic_codes};
use storage::lanes::LaneRecord;
use storage::{HostInputReceipt, HostInputWrite, RunContextRecord};

use super::*;
use crate::cloud_exec::recovery::Attention;
use crate::cloud_exec::{Refusal, refusal_before_write};

#[derive(Debug, Default)]
pub(super) struct CloudRecovery {
    receipts: Vec<HostInputReceipt>,
    attention: Option<Attention>,
    /// The lane a report goes to, as it was before the restore wrote anything.
    lane: Option<LaneRecord>,
}

impl AgentRuntime {
    /// Judges the restore and appends the notices not adopted before to `restored`. A
    /// refusal comes before anything is written. An archived wait adopts nothing.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parts of one restore, each read by one judgement"
    )]
    pub(super) fn recover_cloud_calls(
        &self,
        store: &crate::RunStore,
        run_id: RunId,
        descriptor: &RunRestoreDescriptor,
        thread: Option<&str>,
        prompt_id: Option<&str>,
        archived: bool,
        restored: &mut RestoredState,
    ) -> Result<CloudRecovery, Refusal> {
        let run = run_id.to_string();
        if let Some(refusal) = refusal_before_write(&run, descriptor, prompt_id) {
            return Err(refusal);
        }
        let Some(assessment) =
            self.assess_cloud_recovery(&store.handle, &run, descriptor, thread, !archived)?
        else {
            return Ok(CloudRecovery::default());
        };
        if let Some(attention) = &assessment.attention {
            self.cloud_recovery_diagnostic(run_id, thread, &attention.detail());
        }
        restored.adopt_cloud_notices(&assessment.fresh);
        let now = crate::run_store::review_time_ns();
        Ok(CloudRecovery {
            receipts: assessment
                .fresh
                .iter()
                .map(|notice| notice.receipt(&run, now))
                .collect(),
            attention: assessment.attention,
            lane: None,
        })
    }

    fn cloud_recovery_diagnostic(&self, run_id: RunId, thread: Option<&str>, detail: &str) {
        self.shared.bus.emit(Event::new(DiagnosticEvent {
            source: "cloud_recovery".into(),
            severity: DiagnosticSeverity::Warning,
            code: diagnostic_codes::CLOUD_RECOVERY_ATTENTION.into(),
            detail: detail.into(),
            run_id: Some(run_id.to_string()),
            thread_id: thread.map(str::to_owned),
            call_id: None,
        }));
    }
}

impl CloudRecovery {
    /// Puts the adopted notices and their receipts into the restore's own write. A branch
    /// that already saves the restored history leaves `history_written`; otherwise the
    /// history is saved here, so that no receipt is committed without its notice.
    pub(super) fn keep_notices(
        &mut self,
        record: &mut RunContextRecord,
        descriptor: &mut RunRestoreDescriptor,
        restored: &RestoredState,
        host_input: &mut HostInputWrite,
        history_written: bool,
    ) -> Result<(), serde_json::Error> {
        if self.receipts.is_empty() {
            return Ok(());
        }
        if !history_written {
            record.messages_json = serde_json::to_string(&restored.messages)?;
        }
        // The notices of unknown outcomes are in that history too.
        descriptor.outcome_notices_persisted = true;
        host_input.inserts.append(&mut self.receipts);
        Ok(())
    }

    /// Fixes, before the write, the lane a report may go to: the one whose root is this run.
    pub(super) fn fix_report_lane(
        &mut self,
        runtime: &AgentRuntime,
        store: &crate::RunStore,
        run_id: RunId,
        thread: Option<&str>,
    ) {
        let (Some(_), Some(thread)) = (&self.attention, thread) else {
            return;
        };
        #[cfg(test)]
        crate::cloud_exec::recovery::test_hooks::LANE_READS.with(|reads| {
            reads.set(reads.get() + 1);
        });
        match store.handle.lane_by_thread(thread) {
            Ok(lane) => {
                self.lane = lane.filter(|lane| {
                    lane.policy != LanePolicy::Detached
                        && lane.root_run_id.as_deref() == Some(run_id.to_string().as_str())
                });
            }
            Err(error) => {
                tracing::warn!(%run_id, %error, "cannot read the lane of a cloud recovery");
                runtime.cloud_recovery_diagnostic(
                    run_id,
                    Some(thread),
                    "The lane of this run cannot be read, so its lead gets no report.",
                );
            }
        }
    }

    /// The one report of a committed restore that needs attention. `revision` is the
    /// snapshot revision the restore consumed, which names the episode.
    pub(super) fn report(&self, runtime: &AgentRuntime, run_id: RunId, revision: u64) {
        let (Some(attention), Some(lane)) = (&self.attention, &self.lane) else {
            return;
        };
        if let Err(reason) = runtime.report_cloud_recovery(
            lane,
            run_id,
            format!("harness:cloud-recovery:{run_id}:{revision}"),
            format!("{} (run {run_id})", attention.detail()),
        ) {
            runtime.cloud_recovery_diagnostic(run_id, Some(&lane.thread_id), reason);
        }
    }
}
