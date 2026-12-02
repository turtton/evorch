//! Why a saved run context was judged corrupt.
//!
//! The cause is kept as the concrete error that produced it (`StorageError`,
//! `serde_json::Error`, `ParseRunIdError`, `ToolError`) so [`std::error::Error::source`]
//! reaches it. The cause is never printed for logs: a log line names the failure with
//! [`CorruptContextKind::as_str`], a fixed literal (docs/error-handling.md, ERR-02).
//! `Display` keeps the detail the failure always had, because the model and the GUI read it.

use std::fmt;
use std::sync::Arc;

use storage::StorageError;
use tools::ToolError;

use crate::run::ParseRunIdError;

/// The fixed, content-free class of a corrupt saved context.
///
/// [`Self::as_str`] is the value of the `reason_kind` field of the saved wake-failure log.
/// It never carries a path, a saved text or a lower error's message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CorruptContextKind {
    /// Querying the handoff receipt of a run failed.
    HandoffRead,
    /// Lifting a handoff's pre-start hold failed.
    HandoffWrite,
    /// Reading a run's snapshot (record or bundle) failed.
    SnapshotBundleRead,
    /// Looking up a thread's latest saved root failed.
    TerminalRecordRead,
    /// Reading a run's saved parent failed.
    ParentRead,
    /// Reading a run's ledger failed.
    LedgerRead,
    /// The saved run descriptor is not valid JSON.
    DescriptorJson,
    /// The run descriptor could not be written back as JSON.
    DescriptorEncode,
    /// The saved messages are not valid JSON.
    MessagesJson,
    /// The messages could not be written back as JSON.
    MessagesEncode,
    /// The saved compaction checkpoints are not valid JSON.
    CheckpointsJson,
    /// The compaction checkpoints could not be written back as JSON.
    CheckpointsEncode,
    /// The host input list could not be written back as JSON.
    HostInputsEncode,
    /// The snapshot's provenance input could not be read as JSON.
    ProvenanceWrite,
    /// The saved checkpoints or messages do not describe a restorable range.
    ContextRange,
    /// The frozen model preset snapshot is invalid.
    ModelSystem,
    /// The frozen tool description snapshot is invalid.
    ToolDescriptions,
    /// The saved Responses replay state is invalid.
    ResponsesReplay,
    /// The snapshot is a ToolsWaiting boundary that only the dedicated loader may read.
    WaitLoaderRequired,
    /// The saved waits do not match the saved history.
    WaitContract,
    /// A fork seed boundary does not name a completed turn of the saved history.
    ForkBoundary,
    /// A saved run ID is not a run ID.
    RunId,
    /// The saved history could not be scanned for shell handles.
    ShellHistoryJson,
    /// The tool executor refused to reserve the saved shell handles.
    ShellHandleReservation,
    /// The saved resume intent could not be inspected.
    ResumeIntentInspect,
    /// The saved resume intent failed validation.
    ResumeIntentValidation,
    /// The saved resume intent payload is not readable.
    ResumeIntentPayload,
    /// The secret check of the saved resume intent could not run.
    ResumeIntentSecret,
    /// The saved run does not match the goal's identity.
    GoalIdentity,
    /// The saved descriptor does not match its record.
    DescriptorIdentity,
    /// The thread binding is missing or was refused.
    ThreadBinding,
    /// The saved wait names a category that does not fit its role.
    WaitCategory,
    /// The snapshot has no known revision to save against.
    SnapshotRevision,
    /// The thread goal was refused.
    GoalRejected,
    /// Carrying the saved questions to the new run failed.
    QuestionInheritance,
}

impl CorruptContextKind {
    /// The log value. Fixed literals only.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HandoffRead => "corrupt_handoff_read",
            Self::HandoffWrite => "corrupt_handoff_write",
            Self::SnapshotBundleRead => "corrupt_snapshot_bundle_read",
            Self::TerminalRecordRead => "corrupt_terminal_record_read",
            Self::ParentRead => "corrupt_parent_read",
            Self::LedgerRead => "corrupt_ledger_read",
            Self::DescriptorJson => "corrupt_descriptor_json",
            Self::DescriptorEncode => "corrupt_descriptor_encode",
            Self::MessagesJson => "corrupt_messages_json",
            Self::MessagesEncode => "corrupt_messages_encode",
            Self::CheckpointsJson => "corrupt_checkpoints_json",
            Self::CheckpointsEncode => "corrupt_checkpoints_encode",
            Self::HostInputsEncode => "corrupt_host_inputs_encode",
            Self::ProvenanceWrite => "corrupt_provenance_write",
            Self::ContextRange => "corrupt_context_range",
            Self::ModelSystem => "corrupt_model_system",
            Self::ToolDescriptions => "corrupt_tool_descriptions",
            Self::ResponsesReplay => "corrupt_responses_replay",
            Self::WaitLoaderRequired => "corrupt_wait_loader_required",
            Self::WaitContract => "corrupt_wait_contract",
            Self::ForkBoundary => "corrupt_fork_boundary",
            Self::RunId => "corrupt_run_id",
            Self::ShellHistoryJson => "corrupt_shell_history_json",
            Self::ShellHandleReservation => "corrupt_shell_handle_reservation",
            Self::ResumeIntentInspect => "corrupt_resume_intent_inspect",
            Self::ResumeIntentValidation => "corrupt_resume_intent_validation",
            Self::ResumeIntentPayload => "corrupt_resume_intent_payload",
            Self::ResumeIntentSecret => "corrupt_resume_intent_secret",
            Self::GoalIdentity => "corrupt_goal_identity",
            Self::DescriptorIdentity => "corrupt_descriptor_identity",
            Self::ThreadBinding => "corrupt_thread_binding",
            Self::WaitCategory => "corrupt_wait_category",
            Self::SnapshotRevision => "corrupt_snapshot_revision",
            Self::GoalRejected => "corrupt_goal_rejected",
            Self::QuestionInheritance => "corrupt_question_inheritance",
        }
    }
}

/// Which storage operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageOp {
    HandoffRead,
    HandoffWrite,
    SnapshotBundleRead,
    TerminalRecordRead,
    ParentRead,
    LedgerRead,
}

impl StorageOp {
    const fn kind(self) -> CorruptContextKind {
        match self {
            Self::HandoffRead => CorruptContextKind::HandoffRead,
            Self::HandoffWrite => CorruptContextKind::HandoffWrite,
            Self::SnapshotBundleRead => CorruptContextKind::SnapshotBundleRead,
            Self::TerminalRecordRead => CorruptContextKind::TerminalRecordRead,
            Self::ParentRead => CorruptContextKind::ParentRead,
            Self::LedgerRead => CorruptContextKind::LedgerRead,
        }
    }
}

/// Which JSON document failed to decode or encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonTarget {
    DescriptorDecode,
    DescriptorEncode,
    MessagesDecode,
    MessagesEncode,
    CheckpointsDecode,
    CheckpointsEncode,
    HostInputsEncode,
    ProvenanceWrite,
    ShellHistory,
}

impl JsonTarget {
    const fn kind(self) -> CorruptContextKind {
        match self {
            Self::DescriptorDecode => CorruptContextKind::DescriptorJson,
            Self::DescriptorEncode => CorruptContextKind::DescriptorEncode,
            Self::MessagesDecode => CorruptContextKind::MessagesJson,
            Self::MessagesEncode => CorruptContextKind::MessagesEncode,
            Self::CheckpointsDecode => CorruptContextKind::CheckpointsJson,
            Self::CheckpointsEncode => CorruptContextKind::CheckpointsEncode,
            Self::HostInputsEncode => CorruptContextKind::HostInputsEncode,
            Self::ProvenanceWrite => CorruptContextKind::ProvenanceWrite,
            Self::ShellHistory => CorruptContextKind::ShellHistoryJson,
        }
    }
}

/// Where a saved run ID was read, which decides how the failure reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunIdSite {
    /// The saved ID, worded as the meta tools word it: `invalid run_id: <value>`.
    Saved,
    /// The parse error as it reads itself.
    Parsed,
    /// A saved run's own identity; the detail does not name the value.
    Identity,
    /// The saved parent of a run; the detail does not name the value.
    Parent,
}

/// A violation with no lower error: the fixed text is the whole detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Violation {
    ContextRange,
    ToolDescriptions,
    WaitLoaderRequired,
    WaitBoundary,
    ForkBoundaryOutside,
    ForkBoundaryNotTurnEnd,
    ResumeIntentInspect,
    ResumeIntentValidation,
    ResumeIntentPayload,
    ResumeIntentSecret,
    GoalIdentity,
    DescriptorIdentity,
    MissingThreadBinding,
    WaitCategory,
    UnknownSnapshotRevision,
}

impl Violation {
    const fn kind(self) -> CorruptContextKind {
        match self {
            Self::ContextRange => CorruptContextKind::ContextRange,
            Self::ToolDescriptions => CorruptContextKind::ToolDescriptions,
            Self::WaitLoaderRequired => CorruptContextKind::WaitLoaderRequired,
            Self::WaitBoundary => CorruptContextKind::WaitContract,
            Self::ForkBoundaryOutside | Self::ForkBoundaryNotTurnEnd => {
                CorruptContextKind::ForkBoundary
            }
            Self::ResumeIntentInspect => CorruptContextKind::ResumeIntentInspect,
            Self::ResumeIntentValidation => CorruptContextKind::ResumeIntentValidation,
            Self::ResumeIntentPayload => CorruptContextKind::ResumeIntentPayload,
            Self::ResumeIntentSecret => CorruptContextKind::ResumeIntentSecret,
            Self::GoalIdentity => CorruptContextKind::GoalIdentity,
            Self::DescriptorIdentity => CorruptContextKind::DescriptorIdentity,
            Self::MissingThreadBinding => CorruptContextKind::ThreadBinding,
            Self::WaitCategory => CorruptContextKind::WaitCategory,
            Self::UnknownSnapshotRevision => CorruptContextKind::SnapshotRevision,
        }
    }

    const fn text(self) -> &'static str {
        match self {
            Self::ContextRange => "context range",
            Self::ToolDescriptions => "invalid tool description snapshot",
            Self::WaitLoaderRequired => "ToolsWaiting requires the dedicated recovery loader",
            Self::WaitBoundary => "ToolsWaiting boundary/evidence mismatch or unconfirmed effects",
            Self::ForkBoundaryOutside => "fork seed boundary is outside the saved history",
            Self::ForkBoundaryNotTurnEnd => "fork seed boundary does not end a turn",
            Self::ResumeIntentInspect => "cannot inspect resume intent",
            Self::ResumeIntentValidation | Self::ResumeIntentPayload | Self::ResumeIntentSecret => {
                "invalid resume intent"
            }
            Self::GoalIdentity => "goal identity",
            Self::DescriptorIdentity => "descriptor identity",
            Self::MissingThreadBinding => "missing thread binding",
            Self::WaitCategory => "invalid saved wait category",
            Self::UnknownSnapshotRevision => "snapshot revision is unknown",
        }
    }
}

/// Which API handed back its reason as text only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportedOrigin {
    ModelSystem,
    ResponsesReplay,
    WaitContract,
    ThreadBinding,
    GoalRejected,
    QuestionInheritance,
}

impl ReportedOrigin {
    const fn kind(self) -> CorruptContextKind {
        match self {
            Self::ModelSystem => CorruptContextKind::ModelSystem,
            Self::ResponsesReplay => CorruptContextKind::ResponsesReplay,
            Self::WaitContract => CorruptContextKind::WaitContract,
            Self::ThreadBinding => CorruptContextKind::ThreadBinding,
            Self::GoalRejected => CorruptContextKind::GoalRejected,
            Self::QuestionInheritance => CorruptContextKind::QuestionInheritance,
        }
    }
}

#[derive(Debug)]
enum Cause {
    Storage {
        op: StorageOp,
        source: StorageError,
    },
    Json {
        target: JsonTarget,
        source: serde_json::Error,
    },
    RunId {
        site: RunIdSite,
        source: ParseRunIdError,
    },
    ShellHandles(ToolError),
    Violation(Violation),
    /// The API returned only text (`error-boundary: external-text`): the text is the detail.
    Reported {
        origin: ReportedOrigin,
        detail: String,
    },
}

impl Cause {
    fn kind(&self) -> CorruptContextKind {
        match self {
            Self::Storage { op, .. } => op.kind(),
            Self::Json { target, .. } => target.kind(),
            Self::RunId { .. } => CorruptContextKind::RunId,
            Self::ShellHandles(_) => CorruptContextKind::ShellHandleReservation,
            Self::Violation(violation) => violation.kind(),
            Self::Reported { origin, .. } => origin.kind(),
        }
    }

    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::RunId { source, .. } => Some(source),
            Self::ShellHandles(source) => Some(source),
            Self::Violation(_) | Self::Reported { .. } => None,
        }
    }
}

impl PartialEq for Cause {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Storage { op, source },
                Self::Storage {
                    op: other_op,
                    source: other_source,
                },
            ) => op == other_op && source == other_source,
            // `serde_json::Error` has no equality: its class and position are its structure.
            (
                Self::Json { target, source },
                Self::Json {
                    target: other_target,
                    source: other_source,
                },
            ) => {
                target == other_target
                    && source.classify() == other_source.classify()
                    && source.line() == other_source.line()
                    && source.column() == other_source.column()
            }
            (
                Self::RunId { site, source },
                Self::RunId {
                    site: other_site,
                    source: other_source,
                },
            ) => site == other_site && source == other_source,
            (Self::ShellHandles(source), Self::ShellHandles(other_source)) => {
                source == other_source
            }
            (Self::Violation(violation), Self::Violation(other_violation)) => {
                violation == other_violation
            }
            (
                Self::Reported { origin, detail },
                Self::Reported {
                    origin: other_origin,
                    detail: other_detail,
                },
            ) => origin == other_origin && detail == other_detail,
            _ => false,
        }
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage { source, .. } => fmt::Display::fmt(source, f),
            Self::Json { source, .. } => fmt::Display::fmt(source, f),
            Self::RunId { site, source } => match site {
                RunIdSite::Saved => write!(f, "invalid run_id: {}", source.input()),
                RunIdSite::Parsed => fmt::Display::fmt(source, f),
                RunIdSite::Identity => f.write_str("invalid run identity"),
                RunIdSite::Parent => f.write_str("parent run ID"),
            },
            Self::ShellHandles(source) => fmt::Display::fmt(source, f),
            Self::Violation(violation) => f.write_str(violation.text()),
            Self::Reported {
                origin: ReportedOrigin::QuestionInheritance,
                detail,
            } => write!(f, "question inheritance failed: {detail}"),
            Self::Reported { detail, .. } => f.write_str(detail),
        }
    }
}

/// The reason a saved run context is corrupt. Cheap to clone: the cause is shared.
///
/// `Display` is the detail the failure has always shown. [`std::error::Error::source`]
/// is the lower error itself when there is one (`StorageError`, `serde_json::Error`,
/// `ParseRunIdError`, `ToolError`); a violation that has no lower error has no source.
#[derive(Debug, Clone, PartialEq)]
pub struct CorruptContextError(Arc<Cause>);

impl CorruptContextError {
    fn new(cause: Cause) -> Self {
        Self(Arc::new(cause))
    }

    /// The fixed class of this failure.
    #[must_use]
    pub fn kind(&self) -> CorruptContextKind {
        self.0.kind()
    }

    fn storage(op: StorageOp, source: StorageError) -> Self {
        Self::new(Cause::Storage { op, source })
    }

    fn json(target: JsonTarget, source: serde_json::Error) -> Self {
        Self::new(Cause::Json { target, source })
    }

    fn reported(origin: ReportedOrigin, detail: impl Into<String>) -> Self {
        Self::new(Cause::Reported {
            origin,
            detail: detail.into(),
        })
    }

    fn violation(violation: Violation) -> Self {
        Self::new(Cause::Violation(violation))
    }

    pub(crate) fn handoff_read(source: StorageError) -> Self {
        Self::storage(StorageOp::HandoffRead, source)
    }

    pub(crate) fn handoff_write(source: StorageError) -> Self {
        Self::storage(StorageOp::HandoffWrite, source)
    }

    pub(crate) fn snapshot_bundle_read(source: StorageError) -> Self {
        Self::storage(StorageOp::SnapshotBundleRead, source)
    }

    pub(crate) fn terminal_record_read(source: StorageError) -> Self {
        Self::storage(StorageOp::TerminalRecordRead, source)
    }

    pub(crate) fn parent_read(source: StorageError) -> Self {
        Self::storage(StorageOp::ParentRead, source)
    }

    pub(crate) fn ledger_read(source: StorageError) -> Self {
        Self::storage(StorageOp::LedgerRead, source)
    }

    pub(crate) fn descriptor_json(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::DescriptorDecode, source)
    }

    pub(crate) fn descriptor_encode(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::DescriptorEncode, source)
    }

    pub(crate) fn messages_json(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::MessagesDecode, source)
    }

    pub(crate) fn messages_encode(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::MessagesEncode, source)
    }

    pub(crate) fn checkpoints_json(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::CheckpointsDecode, source)
    }

    pub(crate) fn checkpoints_encode(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::CheckpointsEncode, source)
    }

    pub(crate) fn host_inputs_encode(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::HostInputsEncode, source)
    }

    pub(crate) fn provenance_write(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::ProvenanceWrite, source)
    }

    pub(crate) fn shell_history_json(source: serde_json::Error) -> Self {
        Self::json(JsonTarget::ShellHistory, source)
    }

    pub(crate) fn shell_handle_reservation(source: ToolError) -> Self {
        Self::new(Cause::ShellHandles(source))
    }

    /// A run ID that does not parse; the detail is the parse error's own.
    pub(crate) fn run_id(source: ParseRunIdError) -> Self {
        Self::new(Cause::RunId {
            site: RunIdSite::Parsed,
            source,
        })
    }

    /// A saved run ID that does not parse, worded `invalid run_id: <value>`.
    pub(crate) fn saved_run_id(source: ParseRunIdError) -> Self {
        Self::new(Cause::RunId {
            site: RunIdSite::Saved,
            source,
        })
    }

    /// A saved run's own ID that does not parse; the detail does not name the value.
    pub(crate) fn run_identity(source: ParseRunIdError) -> Self {
        Self::new(Cause::RunId {
            site: RunIdSite::Identity,
            source,
        })
    }

    /// A saved parent ID that does not parse; the detail does not name the value.
    pub(crate) fn parent_run_id(source: ParseRunIdError) -> Self {
        Self::new(Cause::RunId {
            site: RunIdSite::Parent,
            source,
        })
    }

    pub(crate) fn context_range() -> Self {
        Self::violation(Violation::ContextRange)
    }

    pub(crate) fn tool_descriptions() -> Self {
        Self::violation(Violation::ToolDescriptions)
    }

    pub(crate) fn wait_loader_required() -> Self {
        Self::violation(Violation::WaitLoaderRequired)
    }

    pub(crate) fn wait_boundary() -> Self {
        Self::violation(Violation::WaitBoundary)
    }

    pub(crate) fn fork_boundary_outside() -> Self {
        Self::violation(Violation::ForkBoundaryOutside)
    }

    pub(crate) fn fork_boundary_not_turn_end() -> Self {
        Self::violation(Violation::ForkBoundaryNotTurnEnd)
    }

    pub(crate) fn resume_intent_inspect() -> Self {
        Self::violation(Violation::ResumeIntentInspect)
    }

    pub(crate) fn resume_intent_validation() -> Self {
        Self::violation(Violation::ResumeIntentValidation)
    }

    pub(crate) fn resume_intent_payload() -> Self {
        Self::violation(Violation::ResumeIntentPayload)
    }

    pub(crate) fn resume_intent_secret() -> Self {
        Self::violation(Violation::ResumeIntentSecret)
    }

    pub(crate) fn goal_identity() -> Self {
        Self::violation(Violation::GoalIdentity)
    }

    pub(crate) fn descriptor_identity() -> Self {
        Self::violation(Violation::DescriptorIdentity)
    }

    pub(crate) fn missing_thread_binding() -> Self {
        Self::violation(Violation::MissingThreadBinding)
    }

    pub(crate) fn wait_category() -> Self {
        Self::violation(Violation::WaitCategory)
    }

    pub(crate) fn unknown_snapshot_revision() -> Self {
        Self::violation(Violation::UnknownSnapshotRevision)
    }

    // The constructors below take the reason a text-only API returned; the text is the detail.

    pub(crate) fn model_system(reason: &str) -> Self {
        Self::reported(ReportedOrigin::ModelSystem, reason)
    }

    pub(crate) fn responses_replay(reason: String) -> Self {
        Self::reported(ReportedOrigin::ResponsesReplay, reason)
    }

    pub(crate) fn wait_contract(reason: String) -> Self {
        Self::reported(ReportedOrigin::WaitContract, reason)
    }

    pub(crate) fn thread_binding(reason: String) -> Self {
        Self::reported(ReportedOrigin::ThreadBinding, reason)
    }

    pub(crate) fn goal_rejected(reason: String) -> Self {
        Self::reported(ReportedOrigin::GoalRejected, reason)
    }

    pub(crate) fn question_inheritance(reason: String) -> Self {
        Self::reported(ReportedOrigin::QuestionInheritance, reason)
    }
}

impl fmt::Display for CorruptContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

impl std::error::Error for CorruptContextError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

#[cfg(test)]
mod tests;
