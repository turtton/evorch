//! What a restored chat run is told about the cloud tool calls a restart interrupted, and
//! what a person should hear of (ADR 0056 §10). Nothing here asks an environment, decides an
//! outcome or sends a call: the saved ledger names the calls, the dispatch journal and the
//! environments the host knows are read, and the notices are adopted once, proved by their
//! receipts.

use std::fmt::Write as _;

use storage::{HostInputProvenance, HostInputReceipt, HostInputStatus, StorageHandle};
#[cfg(unix)]
use storage::{NoticeReceiptRow, StorageError};

use super::Refusal;
use crate::restore::RunRestoreDescriptor;

#[cfg(all(test, unix))]
#[path = "recovery_tests.rs"]
mod tests;

/// The environments of a run's thread, as their owner knows them. Called while a restore
/// holds its gates, so it must answer from memory or local state without waiting.
#[cfg(unix)]
pub trait RecoveryEnvironmentSource: Send + Sync {
    /// `None` when they cannot be told, which is not the same as a thread with none.
    fn environments(
        &self,
        run_id: &str,
        thread_id: &str,
    ) -> Option<Vec<remote_exec::session::recovery::ThreadEnvironment>>;
}

/// A recovery notice of one interrupted call, to be adopted into the run history.
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "only the unix route builds notices")
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloudNotice {
    pub(crate) notice_id: String,
    pub(crate) interruption_id: String,
    pub(crate) text: String,
}

impl CloudNotice {
    /// Proof that the notice is in the history; written in the same transaction as it.
    pub(crate) fn receipt(&self, run_id: &str, at_ns: i64) -> HostInputReceipt {
        HostInputReceipt {
            provenance: HostInputProvenance::CloudRecoveryNotice {
                interruption_id: self.interruption_id.clone(),
            },
            prompt_id: self.notice_id.clone(),
            run_id: run_id.to_owned(),
            root_run_id: String::new(),
            text: String::new(),
            status: HostInputStatus::Delivered,
            reason: None,
            accepted_at_ns: at_ns,
            status_at_ns: at_ns,
            evidence_id: None,
        }
    }
}

/// What keeps the recovery of one restore from being vouched for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Attention {
    pub(crate) journal_unavailable: bool,
    pub(crate) unreadable_rows: u32,
    /// Not known is not the same as none.
    pub(crate) environments_unknown: bool,
    pub(crate) report_incomplete: bool,
    pub(crate) invalid_interruptions: u32,
    pub(crate) occupied_receipts: u32,
    pub(crate) duplicate_notices: u32,
    pub(crate) unsupported_platform: bool,
}

impl Attention {
    /// Fixed words and counts only, never model text.
    pub(crate) fn detail(&self) -> String {
        let mut detail = String::from("Cloud tool recovery needs attention");
        let flags = [
            (self.journal_unavailable, "dispatch journal unavailable"),
            (self.environments_unknown, "environments unknown"),
            (self.report_incomplete, "recovery report incomplete"),
            (
                self.unsupported_platform,
                "recovery is not available on this platform",
            ),
        ];
        let counts = [
            (self.unreadable_rows, "unreadable dispatch records"),
            (self.invalid_interruptions, "invalid interruption records"),
            (self.occupied_receipts, "notice receipt IDs occupied"),
            (self.duplicate_notices, "duplicate notice IDs"),
        ];
        let mut separator = ": ";
        for (_, label) in flags.iter().filter(|(found, _)| *found) {
            let _ = write!(detail, "{separator}{label}");
            separator = "; ";
        }
        for (count, label) in counts.iter().filter(|(count, _)| *count > 0) {
            let _ = write!(detail, "{separator}{label}: {count}");
            separator = "; ";
        }
        detail.push('.');
        detail
    }

    #[cfg(unix)]
    fn needed(self) -> Option<Self> {
        (self != Self::default()).then_some(self)
    }
}

/// What one restore of a run with a ledger found.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Assessment {
    /// The notices to adopt, in the order of the interrupted calls, one per ID.
    pub(crate) fresh: Vec<CloudNotice>,
    pub(crate) already_adopted: u32,
    pub(crate) attention: Option<Attention>,
}

/// `Ok(None)`, without reading anything, for a run without a ledger. `adopt` is false for a
/// restore that takes no notice into its history; it is still told what needs attention.
#[cfg(unix)]
pub(crate) fn assess(
    store: &StorageHandle,
    run_id: &str,
    descriptor: &RunRestoreDescriptor,
    thread_id: Option<&str>,
    source: Option<&dyn RecoveryEnvironmentSource>,
    adopt: bool,
) -> Result<Option<Assessment>, Refusal> {
    use remote_exec::session::recovery::{
        InterruptionId, RecoveryInput, RecoveryItem, RouteHint, interpret, notices,
    };

    let Some(ledger) = &descriptor.cloud_interruptions else {
        return Ok(None);
    };
    let mut attention = Attention::default();
    let mut items = Vec::new();
    for call in &descriptor.interrupted_tool_calls {
        let Some(interruption) = ledger.calls.get(&call.call_id) else {
            continue;
        };
        let hint = if super::is_environment_tool(&call.tool_name) {
            RouteHint::Remote
        } else if call.tool_name == "run_js" {
            RouteHint::Parent
        } else {
            continue;
        };
        match InterruptionId::new(interruption.clone()) {
            Some(interruption) => items.push(RecoveryItem {
                interruption,
                call_id: call.call_id.clone(),
                tool: call.tool_name.clone(),
                hint,
            }),
            None => attention.invalid_interruptions += 1,
        }
    }
    let journal = super::journal_view(read_journal(store, run_id));
    attention.journal_unavailable = !journal.available;
    attention.unreadable_rows = journal.unreadable_rows;
    let environments = source
        .zip(thread_id)
        .and_then(|(source, thread_id)| source.environments(run_id, thread_id));
    attention.environments_unknown = environments.is_none();
    let report = interpret(&RecoveryInput {
        run_id: run_id.to_owned(),
        items,
        journal,
        environments: environments.unwrap_or_default(),
        attempts: Vec::new(),
    });
    attention.report_incomplete = report.needs_attention();
    let candidates: Vec<CloudNotice> = notices(&report)
        .into_iter()
        .map(|notice| CloudNotice {
            notice_id: notice.notice_id,
            interruption_id: notice.interruption.as_str().to_owned(),
            text: notice.text,
        })
        .collect();
    let mut assessment = Assessment::default();
    if adopt && !candidates.is_empty() {
        let ids = candidates.iter().map(|notice| notice.notice_id.clone());
        let rows = read_receipts(store, ids.collect()).map_err(|error| {
            tracing::warn!(run_id, %error, "cannot read cloud recovery notice receipts");
            Refusal::ReceiptsUnreadable
        })?;
        classify(run_id, candidates, &rows, &mut assessment, &mut attention);
    }
    assessment.attention = attention.needed();
    Ok(Some(assessment))
}

/// Splits `candidates` into the ones to adopt and the ones an earlier restore did. A row
/// that does not prove that adoption still holds its ID, so that notice is left out: one
/// damaged row never stops the run.
#[cfg(unix)]
fn classify(
    run_id: &str,
    candidates: Vec<CloudNotice>,
    rows: &[NoticeReceiptRow],
    assessment: &mut Assessment,
    attention: &mut Attention,
) {
    let mut seen = std::collections::BTreeSet::new();
    for notice in candidates {
        if !seen.insert(notice.notice_id.clone()) {
            attention.duplicate_notices += 1;
            continue;
        }
        match rows.iter().find(|row| row.prompt_id == notice.notice_id) {
            None => assessment.fresh.push(notice),
            Some(row) if proves_adoption(row, run_id, &notice) => assessment.already_adopted += 1,
            Some(_) => attention.occupied_receipts += 1,
        }
    }
}

/// Only the whole receipt the host writes proves an adoption: its kind, run, interruption,
/// status and empty body. An unknown or damaged column proves nothing.
#[cfg(unix)]
fn proves_adoption(row: &NoticeReceiptRow, run_id: &str, notice: &CloudNotice) -> bool {
    row.run_id.as_deref() == Some(run_id)
        && row.status.as_deref() == Some(HostInputStatus::Delivered.as_str())
        && row.text_empty
        && row.evidence_null
        && row
            .provenance_text
            .as_deref()
            .and_then(|text| serde_json::from_str::<HostInputProvenance>(text).ok())
            .is_some_and(|provenance| {
                matches!(provenance, HostInputProvenance::CloudRecoveryNotice { interruption_id }
                    if interruption_id == notice.interruption_id)
            })
}

#[cfg(unix)]
fn read_journal(
    store: &StorageHandle,
    run_id: &str,
) -> Result<Vec<storage::cloud_ledger::CloudDispatchRead>, StorageError> {
    #[cfg(test)]
    if test_hooks::read_fails(&test_hooks::JOURNAL_READ_FAULT, &test_hooks::JOURNAL_READS) {
        return Err(StorageError::WriterClosed);
    }
    store.cloud_dispatches_of_run(run_id.to_owned())
}

#[cfg(unix)]
fn read_receipts(
    store: &StorageHandle,
    ids: Vec<String>,
) -> Result<Vec<NoticeReceiptRow>, StorageError> {
    #[cfg(test)]
    if test_hooks::read_fails(&test_hooks::RECEIPT_READ_FAULT, &test_hooks::RECEIPT_READS) {
        return Err(StorageError::WriterClosed);
    }
    store.cloud_recovery_notice_receipts(ids)
}

impl crate::AgentRuntime {
    /// [`assess`] with the environment source the host installed.
    #[cfg(unix)]
    pub(crate) fn assess_cloud_recovery(
        &self,
        store: &StorageHandle,
        run_id: &str,
        descriptor: &RunRestoreDescriptor,
        thread_id: Option<&str>,
        adopt: bool,
    ) -> Result<Option<Assessment>, Refusal> {
        let source = self
            .shared
            .cloud_execution
            .get()
            .and_then(super::CloudExecution::recovery_environments);
        assess(store, run_id, descriptor, thread_id, source, adopt)
    }

    /// Without the cloud route nothing is read or adopted; a person is told so.
    #[cfg(not(unix))]
    pub(crate) fn assess_cloud_recovery(
        &self,
        _: &StorageHandle,
        _: &str,
        descriptor: &RunRestoreDescriptor,
        _: Option<&str>,
        _: bool,
    ) -> Result<Option<Assessment>, Refusal> {
        Ok(descriptor
            .cloud_interruptions
            .is_some()
            .then(|| Assessment {
                attention: Some(Attention {
                    unsupported_platform: true,
                    ..Attention::default()
                }),
                ..Assessment::default()
            }))
    }
}

/// Faults and read counts for the tests. Thread-local: a restore runs on its caller's thread.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::cell::{Cell, RefCell};
    #[cfg(unix)]
    use std::thread::LocalKey;

    use crate::RuntimeError;
    use crate::runtime::SnapshotReservation;

    type AfterCommit =
        Box<dyn FnOnce(Option<&mut SnapshotReservation>) -> Result<(), RuntimeError>>;

    thread_local! {
        /// The next read of the dispatch journal fails.
        pub(crate) static JOURNAL_READ_FAULT: Cell<bool> = const { Cell::new(false) };
        /// The next bulk read of notice receipts fails.
        pub(crate) static RECEIPT_READ_FAULT: Cell<bool> = const { Cell::new(false) };
        /// Runs once, right after the snapshot write of a restore succeeded.
        pub(crate) static AFTER_RESTORE_COMMIT: RefCell<Option<AfterCommit>> =
            const { RefCell::new(None) };
        pub(crate) static JOURNAL_READS: Cell<u32> = const { Cell::new(0) };
        pub(crate) static RECEIPT_READS: Cell<u32> = const { Cell::new(0) };
        pub(crate) static LANE_READS: Cell<u32> = const { Cell::new(0) };
        /// The saved history the last judgement of a finished SDK run read.
        pub(crate) static FINISHED_PLAN_READ: RefCell<Option<String>> =
            const { RefCell::new(None) };
    }

    #[cfg(unix)]
    pub(super) fn read_fails(
        fault: &'static LocalKey<Cell<bool>>,
        reads: &'static LocalKey<Cell<u32>>,
    ) -> bool {
        reads.set(reads.get() + 1);
        fault.replace(false)
    }

    pub(crate) fn after_restore_commit(
        reservation: Option<&mut SnapshotReservation>,
    ) -> Result<(), RuntimeError> {
        match AFTER_RESTORE_COMMIT.with(|hook| hook.borrow_mut().take()) {
            Some(hook) => hook(reservation),
            None => Ok(()),
        }
    }
}
