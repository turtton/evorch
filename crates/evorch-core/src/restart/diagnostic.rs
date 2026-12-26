//! Process-local restart evidence and its bounded management projection.
use super::*;
use runtime::quiesce::RestartBlockerKind;
use workbench_protocol::namespaces::lifecycle::AdminId;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use workbench_protocol::namespaces::lifecycle::restart::RestartPreAttemptRefusal;

const MAX_DIAGNOSTICS: usize = 32;
const MAX_CAUSES: usize = 16;
const MAX_THREAD_BYTES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparationStage {
    EvaluationDrain,
    LearningDrain,
    RecipeObservation,
    ProducerDrain,
    SafePoints,
    ForcedSafePoints,
    HostDrain,
    DispatchTailDrain,
    StorageSeal,
    SealedLedgerValidation,
    TargetValidation,
    AuditMapping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparationFailure {
    Deadline,
    InterruptDeadline,
    ObservationExhausted,
    RecipeUnavailable,
    MemberChanged,
    BindingChanged,
    ApprovalPending,
    DrainFailed,
    Storage,
    TargetChanged,
    AuditUnavailable,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparationCause {
    pub run: RunId,
    pub thread: Option<String>,
    pub blocker: Option<RestartBlockerKind>,
    pub uninterruptible_tool: Option<runtime::quiesce::UninterruptibleTool>,
    pub reason: Option<PreparationCauseReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparationCauseReason {
    ArchivedChildWithoutAuthority,
    ThreadLedgerChanged,
}

impl PreparationCauseReason {
    pub fn remediation(self) -> &'static str {
        match self {
            Self::ArchivedChildWithoutAuthority => {
                "unarchive the thread or wait for the child to finish before retrying"
            }
            Self::ThreadLedgerChanged => "inspect the current thread or lane before retrying",
        }
    }
}

#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
    allow(dead_code)
)]
impl PreparationCause {
    pub(crate) fn archived_child(
        members: impl IntoIterator<Item = runtime::RestartRecipeDiagnosticMember>,
        is_archived: impl Fn(&str) -> bool,
    ) -> Option<Self> {
        members.into_iter().find_map(|m| {
            let thread = m.thread.as_deref()?;
            (m.active && !m.lane && m.parent.is_some() && is_archived(thread)).then(|| {
                Self::new(
                    m.run,
                    Some(thread),
                    Some(PreparationCauseReason::ArchivedChildWithoutAuthority),
                )
            })
        })
    }

    pub(crate) fn archived_child_message(&self) -> String {
        let thread = self.thread.as_deref().unwrap_or_default();
        let advice = PreparationCauseReason::ArchivedChildWithoutAuthority.remediation();
        format!(
            "unfinished child {} of archived thread {thread} has no current execution authority; {advice}",
            self.run
        )
    }

    pub(crate) fn new(
        run: RunId,
        thread: Option<&str>,
        reason: Option<PreparationCauseReason>,
    ) -> Self {
        Self {
            run,
            thread: thread.map(|thread| {
                let mut bounded = String::new();
                for ch in thread.chars().filter(|c| !c.is_control()) {
                    if bounded.len() + ch.len_utf8() > MAX_THREAD_BYTES {
                        break;
                    }
                    bounded.push(ch);
                }
                bounded
            }),
            blocker: None,
            uninterruptible_tool: None,
            reason,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum FailureCause {
    Run(RunId),
    #[cfg_attr(
        not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
        allow(dead_code)
    )]
    Recipe(PreparationCause),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparationDiagnostic {
    pub operation: Option<AdminId>,
    pub attempt: RestartId,
    pub stage: PreparationStage,
    pub reason: PreparationFailure,
    pub causes: Vec<PreparationCause>,
    pub total: usize,
    pub omitted: usize,
    /// Whether this attempt left admission open, not a promise that a later
    /// request will pass its independent preflight checks.
    pub retryable: bool,
}

impl PreparationDiagnostic {
    pub(super) fn log_terminal(&self) {
        let causes: Vec<_> = self
            .causes
            .iter()
            .map(|cause| {
                (
                    cause.run.to_string(),
                    cause.thread.as_deref(),
                    cause.blocker,
                    cause.uninterruptible_tool.as_ref().map(|tool| {
                        (
                            tool.tool_name.as_str(),
                            tool.call_id.as_str(),
                            tool.job_id.as_deref(),
                            tool.reason(),
                        )
                    }),
                    cause.reason,
                    cause.reason.map(PreparationCauseReason::remediation),
                )
            })
            .collect();
        tracing::warn!(
            target: crate::logging::RESTART_DIAGNOSTIC_TARGET,
            operation_id = self.operation.as_ref().map(AdminId::as_str),
            attempt_id = self.attempt.public_id().as_str(),
            stage = ?self.stage,
            reason = ?self.reason,
            causes = ?causes,
            total = self.total,
            omitted = self.omitted,
            retryable = self.retryable,
            "restart preparation terminated"
        );
    }
}

impl RestartCoordinator {
    pub fn preparation_diagnostic(&self, attempt: RestartId) -> Option<PreparationDiagnostic> {
        self.0
            .state
            .lock()
            .ok()?
            .diagnostics
            .iter()
            .filter_map(DiagnosticEntry::as_attempt)
            .find(|d| d.attempt == attempt)
            .cloned()
    }

    pub fn operation_diagnostic(&self, operation: &AdminId) -> Option<PreparationDiagnostic> {
        self.0
            .state
            .lock()
            .ok()?
            .diagnostics
            .iter()
            .rev()
            .filter(|entry| entry.matches(operation))
            .find_map(DiagnosticEntry::as_attempt)
            .cloned()
    }

    pub fn current_preparation_stage(&self) -> PreparationStage {
        self.0.state.lock().unwrap().preparation_stage
    }

    pub(super) fn preparation_stage(&self, id: RestartId, stage: PreparationStage) {
        let mut state = self.0.state.lock().unwrap();
        // An owned cancellation keeps the stage it began at for its diagnostic.
        if state.id == Some(id)
            && !state.capture_started
            && state.owned_cancel().is_none()
            && state.preparation_stage != stage
        {
            state.preparation_stage = stage;
            let phase = state.phase;
            self.publish(&mut state, phase);
        }
    }

    pub(super) fn record_preparation_failure(
        &self,
        state: &mut State,
        reason: PreparationFailure,
        reason_cause: Option<FailureCause>,
    ) {
        if state.id.is_none() || self.has_attempt_diagnostic(state) {
            return;
        }
        let blockers = self.0.runtime.restart_blockers();
        self.record_observed_preparation_failure(state, reason, reason_cause, &blockers);
    }

    fn has_attempt_diagnostic(&self, state: &State) -> bool {
        state
            .diagnostics
            .back()
            .and_then(DiagnosticEntry::as_attempt)
            .is_some_and(|d| Some(d.attempt) == state.id)
    }

    /// As `record_preparation_failure`, with blockers the caller observed under
    /// the same guard so that a cancellation can also display them.
    pub(super) fn record_observed_preparation_failure(
        &self,
        state: &mut State,
        reason: PreparationFailure,
        reason_cause: Option<FailureCause>,
        blockers: &[runtime::quiesce::RestartBlocker],
    ) {
        let Some(attempt) = state.id else {
            return;
        };
        // The first reason wins even when cancellation finishes asynchronously.
        if self.has_attempt_diagnostic(state) {
            return;
        }
        let pending = (reason == PreparationFailure::ApprovalPending)
            .then(|| self.0.runtime.pending_approvals());
        let cause = |run, blocker| PreparationCause {
            run,
            // Only consult the in-memory thread directory here.
            thread: self
                .0
                .runtime
                .thread_of_live_run(run)
                .filter(|t| t.len() <= MAX_THREAD_BYTES),
            blocker,
            uninterruptible_tool: None,
            reason: None,
        };
        let (total, causes) = if let Some(approvals) = &pending {
            let runs: std::collections::BTreeSet<RunId> = approvals
                .iter()
                .filter_map(|approval| approval.run_id.parse().ok())
                .collect();
            (
                runs.len(),
                runs.into_iter()
                    .take(MAX_CAUSES)
                    .map(|run| cause(run, Some(RestartBlockerKind::ApprovalPending)))
                    .collect(),
            )
        } else if let Some(reason_cause) = reason_cause {
            let cause = match reason_cause {
                FailureCause::Run(run) => cause(run, None),
                FailureCause::Recipe(cause) => cause,
            };
            (1, vec![cause])
        } else {
            (
                blockers.len(),
                blockers
                    .iter()
                    .take(MAX_CAUSES)
                    .map(|b| PreparationCause {
                        uninterruptible_tool: b.uninterruptible_tool.clone(),
                        ..cause(b.run, Some(b.kind))
                    })
                    .collect(),
            )
        };
        let diagnostic = PreparationDiagnostic {
            operation: state.operation.clone(),
            attempt,
            stage: state.preparation_stage,
            reason,
            omitted: total - causes.len(),
            causes,
            total,
            retryable: false,
        };
        state.record_diagnostic(Diagnostic::Attempt(diagnostic));
    }

    pub(super) fn cancel_for_failure(
        &self,
        id: RestartId,
        reason: PreparationFailure,
        run: Option<RunId>,
    ) {
        let _ = self.cancel_with_diagnostic(id, None, None, reason, run.map(FailureCause::Run));
    }
}

pub(super) fn classify_failure(error: &RuntimeError) -> PreparationFailure {
    match error {
        RuntimeError::RestartStorage { .. } => PreparationFailure::Storage,
        _ => PreparationFailure::DrainFailed,
    }
}

/// The current attempt's wait, or the end of the last one, as the management
/// status projects it. Built from memory only: the live blockers while the
/// attempt waits, the evidence saved before admission reopened once it ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptDiagnostic {
    pub operation: Option<AdminId>,
    pub attempt: RestartId,
    pub stage: PreparationStage,
    /// Absent while the attempt is still waiting.
    pub reason: Option<PreparationFailure>,
    pub causes: Vec<PreparationCause>,
    pub total: usize,
    pub omitted: usize,
    /// The attempt ended with the old core accepting work again.
    pub reopened: bool,
}

#[derive(Debug)]
pub(super) enum Diagnostic {
    Attempt(PreparationDiagnostic),
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Refusal(RestartPreAttemptRefusal),
}

#[derive(Debug)]
pub(super) struct DiagnosticEntry {
    diagnostic: Diagnostic,
    joined_operations: Vec<AdminId>,
}

impl DiagnosticEntry {
    pub(super) fn as_attempt(&self) -> Option<&PreparationDiagnostic> {
        match &self.diagnostic {
            Diagnostic::Attempt(diagnostic) => Some(diagnostic),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            Diagnostic::Refusal(_) => None,
        }
    }

    pub(super) fn as_attempt_mut(&mut self) -> Option<&mut PreparationDiagnostic> {
        match &mut self.diagnostic {
            Diagnostic::Attempt(diagnostic) => Some(diagnostic),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            Diagnostic::Refusal(_) => None,
        }
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    fn as_refusal(&self) -> Option<&RestartPreAttemptRefusal> {
        match &self.diagnostic {
            Diagnostic::Attempt(_) => None,
            Diagnostic::Refusal(refusal) => Some(refusal),
        }
    }

    fn matches(&self, operation: &AdminId) -> bool {
        let owner = match &self.diagnostic {
            Diagnostic::Attempt(diagnostic) => diagnostic.operation.as_ref(),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            Diagnostic::Refusal(refusal) => Some(&refusal.operation_id),
        };
        owner == Some(operation) || self.joined_operations.contains(operation)
    }
}

impl State {
    pub(super) fn record_diagnostic(&mut self, diagnostic: Diagnostic) {
        if self.diagnostics.len() == MAX_DIAGNOSTICS {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(DiagnosticEntry {
            diagnostic,
            joined_operations: self.joined_operations.clone(),
        });
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) fn join_diagnostic(&mut self, operation: &AdminId) -> bool {
        const MAX_JOINED_OPERATIONS: usize = 32;
        if self.operation.as_ref() == Some(operation)
            || self
                .resolution
                .as_ref()
                .is_some_and(|r| r.identity.operation_id == *operation)
            || self.joined_operations.contains(operation)
        {
            return true;
        }
        if self.joined_operations.len() == MAX_JOINED_OPERATIONS {
            return false;
        }
        self.joined_operations.push(operation.clone());
        // FailedClosed can keep the attempt live after recording its evidence;
        // keep the retained entry and live aliases in sync for later readback.
        if let Some(attempt) = self.id
            && let Some(entry) = self.diagnostics.back_mut()
            && entry.as_attempt().is_some_and(|d| d.attempt == attempt)
        {
            entry.joined_operations.push(operation.clone());
        }
        true
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub(super) fn pre_attempt_refusal(
        &self,
        operation: Option<&AdminId>,
    ) -> Option<RestartPreAttemptRefusal> {
        if let Some(operation) = operation {
            return self
                .diagnostics
                .iter()
                .rev()
                .filter(|entry| entry.matches(operation))
                .find_map(DiagnosticEntry::as_refusal)
                .map(|r| RestartPreAttemptRefusal {
                    operation_id: operation.clone(),
                    reason: r.reason,
                });
        }
        if self.id.is_some() || self.resolution.is_some() {
            return None;
        }
        self.diagnostics
            .back()
            .and_then(DiagnosticEntry::as_refusal)
            .cloned()
    }

    /// A diagnostic belongs to exactly one attempt. While an attempt exists, only
    /// its own saved evidence or its live blockers are shown; the previous
    /// attempt's evidence is shown only once no attempt exists.
    pub(super) fn attempt_diagnostic(
        &self,
        blockers: &[runtime::quiesce::RestartBlocker],
        blocker_total: usize,
        operation: Option<&AdminId>,
    ) -> Option<AttemptDiagnostic> {
        let ended = |d: &PreparationDiagnostic| AttemptDiagnostic {
            operation: operation.or(d.operation.as_ref()).cloned(),
            attempt: d.attempt,
            stage: d.stage,
            reason: Some(d.reason),
            causes: d.causes.clone(),
            total: d.total,
            omitted: d.omitted,
            reopened: d.retryable,
        };
        if let Some(operation) = operation
            && (self.id.is_none()
                || (self.operation.as_ref() != Some(operation)
                    && !self.joined_operations.contains(operation)))
        {
            return self
                .diagnostics
                .iter()
                .rev()
                .filter(|entry| entry.matches(operation))
                .find_map(DiagnosticEntry::as_attempt)
                .map(ended);
        }
        let Some(attempt) = self.id else {
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            if self.resolution.is_some() {
                return None;
            }
            return self
                .diagnostics
                .back()
                .and_then(DiagnosticEntry::as_attempt)
                .map(ended);
        };
        if let Some(saved) = self
            .diagnostics
            .iter()
            .rev()
            .filter_map(DiagnosticEntry::as_attempt)
            .find(|d| d.attempt == attempt)
        {
            return Some(ended(saved));
        }
        let causes: Vec<_> = blockers
            .iter()
            .take(MAX_CAUSES)
            .map(|b| PreparationCause {
                run: b.run,
                thread: None,
                blocker: Some(b.kind),
                uninterruptible_tool: b.uninterruptible_tool.clone(),
                reason: None,
            })
            .collect();
        Some(AttemptDiagnostic {
            operation: operation.or(self.operation.as_ref()).cloned(),
            attempt,
            stage: self.preparation_stage,
            reason: None,
            omitted: blocker_total - causes.len(),
            total: blocker_total,
            causes,
            reopened: false,
        })
    }
}

impl AttemptDiagnostic {
    /// Typed facts only. A tool name, call ID or job ID that is not a valid opaque
    /// identifier is left out, never rewritten; no internal text is copied.
    pub fn to_dto(
        &self,
    ) -> Option<workbench_protocol::namespaces::lifecycle::restart::RestartDiagnostic> {
        use workbench_protocol::namespaces::lifecycle::restart as dto;
        let id = |text: &str| AdminId::new(text).ok();
        let stage = match self.stage {
            PreparationStage::EvaluationDrain => dto::RestartStage::EvaluationDrain,
            PreparationStage::LearningDrain => dto::RestartStage::LearningDrain,
            PreparationStage::RecipeObservation => dto::RestartStage::RecipeObservation,
            PreparationStage::ProducerDrain => dto::RestartStage::ProducerDrain,
            PreparationStage::SafePoints => dto::RestartStage::SafePoints,
            PreparationStage::ForcedSafePoints => dto::RestartStage::ForcedSafePoints,
            PreparationStage::HostDrain => dto::RestartStage::HostDrain,
            PreparationStage::DispatchTailDrain => dto::RestartStage::DispatchTailDrain,
            PreparationStage::StorageSeal => dto::RestartStage::StorageSeal,
            PreparationStage::SealedLedgerValidation => dto::RestartStage::SealedLedgerValidation,
            PreparationStage::TargetValidation => dto::RestartStage::TargetValidation,
            PreparationStage::AuditMapping => dto::RestartStage::AuditMapping,
        };
        let reason = self.reason.map(|reason| match reason {
            PreparationFailure::Deadline => dto::RestartFailureReason::Deadline,
            PreparationFailure::InterruptDeadline => dto::RestartFailureReason::InterruptDeadline,
            PreparationFailure::ObservationExhausted => {
                dto::RestartFailureReason::ObservationExhausted
            }
            PreparationFailure::RecipeUnavailable => dto::RestartFailureReason::RecipeUnavailable,
            PreparationFailure::MemberChanged => dto::RestartFailureReason::MemberChanged,
            PreparationFailure::BindingChanged => dto::RestartFailureReason::BindingChanged,
            PreparationFailure::ApprovalPending => dto::RestartFailureReason::ApprovalPending,
            PreparationFailure::DrainFailed => dto::RestartFailureReason::DrainFailed,
            PreparationFailure::Storage => dto::RestartFailureReason::Storage,
            PreparationFailure::TargetChanged => dto::RestartFailureReason::TargetChanged,
            PreparationFailure::AuditUnavailable => dto::RestartFailureReason::AuditUnavailable,
            PreparationFailure::Cancelled => dto::RestartFailureReason::Cancelled,
        });
        let causes: Vec<_> = self
            .causes
            .iter()
            .map(|cause| dto::RestartCause {
                run: workbench_protocol::ids::RunId::new(cause.run.to_string()).ok(),
                blocker: cause.blocker.map(blocker_kind_dto),
                tool: cause
                    .uninterruptible_tool
                    .as_ref()
                    .map(|tool| dto::RestartCauseTool {
                        name: id(&tool.tool_name),
                        call_id: id(&tool.call_id),
                        job_id: tool.job_id.as_deref().and_then(id),
                        not_interruptible: Some(if tool.tool_name == "shell" {
                            dto::NotInterruptibleReason::ShellDescendantsUnconfirmed
                        } else {
                            dto::NotInterruptibleReason::TeardownUnconfirmed
                        }),
                    }),
                reason: cause.reason.map(|reason| match reason {
                    PreparationCauseReason::ArchivedChildWithoutAuthority => {
                        dto::RestartCauseReason::ArchivedChildWithoutAuthority
                    }
                    PreparationCauseReason::ThreadLedgerChanged => {
                        dto::RestartCauseReason::ThreadLedgerChanged
                    }
                }),
            })
            .collect();
        Some(dto::RestartDiagnostic {
            operation_id: self.operation.clone(),
            restart_id: workbench_protocol::ids::RestartId::new(self.attempt.public_id().as_str())
                .ok()?,
            stage,
            reason,
            total: self.total as u64,
            omitted: self.omitted as u64,
            causes,
            admission_reopened: self.reopened && self.reason.is_some(),
        })
    }
}

pub(super) fn blocker_kind_dto(
    kind: RestartBlockerKind,
) -> workbench_protocol::namespaces::lifecycle::RestartBlockerKind {
    use workbench_protocol::namespaces::lifecycle::RestartBlockerKind as Dto;
    match kind {
        RestartBlockerKind::InFlightAdmission => Dto::InFlightAdmission,
        RestartBlockerKind::AcceptedResumePending => Dto::AcceptedResumePending,
        RestartBlockerKind::AwaitingSafePoint => Dto::AwaitingSafePoint,
        RestartBlockerKind::ShellRunning => Dto::ShellRunning,
        RestartBlockerKind::ShellResultUnobserved => Dto::ShellResultUnobserved,
        RestartBlockerKind::UnconfirmedRunJs => Dto::UnconfirmedRunJs,
        RestartBlockerKind::UnfinishedToolBatch => Dto::UnfinishedToolBatch,
        RestartBlockerKind::ApprovalPending => Dto::ApprovalPending,
    }
}
