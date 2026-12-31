//! What the restore of a chat run with a cloud ledger refuses before it writes anything
//! (ADR 0056 §10). Built on every platform, because a saved run carries the ledger.

use storage::CLOUD_RECOVERY_PREFIX;

use crate::restore::RunRestoreDescriptor;

#[cfg(test)]
#[path = "refusal_tests.rs"]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// A loop takes over only its own run's ledger; the calls of another would run here.
    LedgerOfAnotherRun,
    /// A save writes no ledger rather than an empty one, and a loop drops an empty one.
    EmptyLedger,
    /// The ID would be taken for a recovery notice written with it.
    ReservedPromptId,
    /// Which notices were adopted before cannot be told.
    #[cfg_attr(not(unix), allow(dead_code, reason = "only the unix route reads them"))]
    ReceiptsUnreadable,
}

impl Refusal {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::LedgerOfAnotherRun => {
                "the saved cloud tool call record belongs to another run; this run is not \
                 continued, so none of its calls runs on this machine"
            }
            Self::EmptyLedger => {
                "the saved cloud tool call record is empty; this run is not continued, so none \
                 of its calls runs on this machine"
            }
            Self::ReservedPromptId => {
                "the message ID starts with a prefix reserved for cloud recovery notices"
            }
            Self::ReceiptsUnreadable => {
                "the records of adopted cloud recovery notices cannot be read; continue the run \
                 again once storage is readable"
            }
        }
    }
}

/// A run without a ledger is never refused.
pub(crate) fn refusal_before_write(
    run_id: &str,
    descriptor: &RunRestoreDescriptor,
    prompt_id: Option<&str>,
) -> Option<Refusal> {
    let ledger = descriptor.cloud_interruptions.as_ref()?;
    if ledger.run_id != run_id {
        Some(Refusal::LedgerOfAnotherRun)
    } else if ledger.calls.is_empty() {
        Some(Refusal::EmptyLedger)
    } else if prompt_id.is_some_and(|id| id.starts_with(CLOUD_RECOVERY_PREFIX)) {
        Some(Refusal::ReservedPromptId)
    } else {
        None
    }
}
