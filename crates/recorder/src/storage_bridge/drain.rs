//! Bounded write evidence for one FIFO barrier interval (or the shutdown tail).

use event_bus::{Event, EventKind};
use storage::{LimitKind, StorageError};

/// Metadata only. It must be safe to keep after discarding the rejected event.
#[derive(Clone, Debug)]
pub struct OversizeSample {
    pub kind: &'static str,
    pub subkind: &'static str,
    pub run_id: Option<String>,
    pub actual: u64,
    pub max: u64,
}

impl OversizeSample {
    pub(super) fn new(event: &Event, actual: u64, max: u64) -> Self {
        let kind = match &event.kind {
            EventKind::Lifecycle(_) => "Lifecycle",
            EventKind::Message(_) => "Message",
            EventKind::Tool(_) => "Tool",
            EventKind::Usage(_) => "Usage",
            EventKind::Provider(_) => "Provider",
            EventKind::Fault(_) => "Fault",
            EventKind::AgentMessage(_) => "AgentMessage",
            EventKind::Compaction(_) => "Compaction",
            EventKind::Orchestrator(_) => "Orchestrator",
            EventKind::Diagnostic(_) => "Diagnostic",
            EventKind::Ledger(_) => "Ledger",
            EventKind::PullRequest(_) => "PullRequest",
            EventKind::ConversationPlan(_) => "ConversationPlan",
        };
        Self {
            kind,
            subkind: event.kind.subkind_name(),
            run_id: event
                .primary_run_id()
                .map(|id| id[..id.floor_char_boundary(64)].to_owned()),
            actual,
            max,
        }
    }

    pub(super) fn storage_error(&self) -> StorageError {
        StorageError::LimitExceeded {
            limit: LimitKind::EventSize,
            actual: self.actual,
            max: self.max,
        }
    }
}

/// A completed bridge interval. Oversize rejections here are specifically
/// non-audit events; an audit rejection is a fatal error.
#[derive(Clone, Debug, Default)]
pub struct DrainReport {
    rejected_oversize: u64,
    first_oversize: Option<OversizeSample>,
    first_fatal: Option<FatalFailure>,
}

#[derive(Clone, Debug)]
struct FatalFailure {
    message: String,
    // Strict callers still get the first write failure in FIFO order.
    preceded_by_oversize: bool,
}

impl DrainReport {
    pub fn rejected_oversize(&self) -> u64 {
        self.rejected_oversize
    }

    pub fn first_oversize(&self) -> Option<&OversizeSample> {
        self.first_oversize.as_ref()
    }

    pub fn fatal_error(&self) -> Option<&str> {
        self.first_fatal
            .as_ref()
            .map(|failure| failure.message.as_str())
    }

    pub(super) fn record_oversize(&mut self, sample: OversizeSample) {
        self.rejected_oversize = self.rejected_oversize.saturating_add(1);
        self.first_oversize.get_or_insert(sample);
    }

    pub(super) fn record_fatal(&mut self, message: String) {
        self.first_fatal.get_or_insert(FatalFailure {
            message,
            preceded_by_oversize: self.first_oversize.is_some(),
        });
    }

    pub(super) fn is_clean(&self) -> bool {
        self.first_oversize.is_none() && self.first_fatal.is_none()
    }

    pub(super) fn into_strict_result(self) -> std::io::Result<()> {
        let message = match (self.first_oversize, self.first_fatal) {
            (_, Some(fatal)) if !fatal.preceded_by_oversize => fatal.message,
            (Some(sample), _) => sample.storage_error().to_string(),
            (None, Some(fatal)) => fatal.message,
            (None, None) => return Ok(()),
        };
        Err(std::io::Error::other(message))
    }
}
