//! Bounded write evidence for one FIFO barrier interval (or the shutdown tail).

use event_bus::{Event, EventKind};
use secret_guard::SecretRule;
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
        Self {
            kind: kind_name(&event.kind),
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

/// A secret rejection contains only static classifications, never event values.
#[derive(Clone, Debug)]
pub struct SecretRejectionSample {
    pub kind: &'static str,
    pub subkind: &'static str,
    pub field: &'static str,
    pub rule: SecretRule,
}

impl SecretRejectionSample {
    pub(super) fn new(kind: &EventKind, field: &'static str, rule: SecretRule) -> Self {
        Self {
            kind: kind_name(kind),
            subkind: kind.subkind_name(),
            field,
            rule,
        }
    }

    pub(super) fn storage_error(&self) -> StorageError {
        StorageError::SecretDetected {
            entity: "event",
            field: self.field,
            rule: self.rule,
        }
    }

    pub(super) fn bridge_warning(&self) -> String {
        format!(
            "stream event rejected by secret guard: kind={} subkind={} field={} rule={}",
            self.kind, self.subkind, self.field, self.rule
        )
    }
}

fn kind_name(kind: &EventKind) -> &'static str {
    match kind {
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
        EventKind::ReminderChanged { .. } => "ReminderChanged",
    }
}

/// A completed bridge interval. Oversize and secret rejections recorded
/// separately here are non-audit events; an audit rejection is fatal.
#[derive(Clone, Debug, Default)]
pub struct DrainReport {
    first_failure: Option<FailureKind>,
    rejected_oversize: u64,
    first_oversize: Option<OversizeSample>,
    rejected_secret: u64,
    first_secret: Option<SecretRejectionSample>,
    first_fatal: Option<String>,
}

// Keep FIFO order for strict callers without losing a later fatal error.
#[derive(Clone, Copy, Debug)]
enum FailureKind {
    Oversize,
    Secret,
    Fatal,
}

impl DrainReport {
    pub fn rejected_oversize(&self) -> u64 {
        self.rejected_oversize
    }

    pub fn first_oversize(&self) -> Option<&OversizeSample> {
        self.first_oversize.as_ref()
    }

    pub fn rejected_secret(&self) -> u64 {
        self.rejected_secret
    }

    pub fn first_secret(&self) -> Option<&SecretRejectionSample> {
        self.first_secret.as_ref()
    }

    pub fn fatal_error(&self) -> Option<&str> {
        self.first_fatal.as_deref()
    }

    pub(super) fn record_oversize(&mut self, sample: OversizeSample) {
        self.first_failure.get_or_insert(FailureKind::Oversize);
        self.rejected_oversize = self.rejected_oversize.saturating_add(1);
        self.first_oversize.get_or_insert(sample);
    }

    pub(super) fn record_secret(&mut self, sample: SecretRejectionSample) {
        self.first_failure.get_or_insert(FailureKind::Secret);
        self.rejected_secret = self.rejected_secret.saturating_add(1);
        self.first_secret.get_or_insert(sample);
    }

    pub(super) fn record_fatal(&mut self, message: String) {
        self.first_failure.get_or_insert(FailureKind::Fatal);
        self.first_fatal.get_or_insert(message);
    }

    pub(super) fn is_clean(&self) -> bool {
        self.first_failure.is_none()
    }

    pub(super) fn into_strict_result(self) -> std::io::Result<()> {
        let message = match self.first_failure {
            Some(FailureKind::Oversize) => self
                .first_oversize
                .expect("first oversize sample")
                .storage_error()
                .to_string(),
            Some(FailureKind::Secret) => self
                .first_secret
                .expect("first secret sample")
                .storage_error()
                .to_string(),
            Some(FailureKind::Fatal) => self.first_fatal.expect("first fatal error"),
            None => return Ok(()),
        };
        Err(std::io::Error::other(message))
    }
}
