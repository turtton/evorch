//! Process-local terminal evidence, retained after reopening admission. The
//! existing protocol has no diagnostic DTO; this ledger is for core readback.
use super::*;
use runtime::quiesce::RestartBlockerKind;
use workbench_protocol::namespaces::lifecycle::AdminId;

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
            .find(|d| d.operation.as_ref() == Some(operation))
            .cloned()
    }

    pub fn current_preparation_stage(&self) -> PreparationStage {
        self.0.state.lock().unwrap().preparation_stage
    }

    pub(super) fn preparation_stage(&self, id: RestartId, stage: PreparationStage) {
        let mut state = self.0.state.lock().unwrap();
        if state.id == Some(id) && !state.capture_started && state.preparation_stage != stage {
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
        let Some(attempt) = state.id else {
            return;
        };
        // The first reason wins even when cancellation finishes asynchronously.
        if state
            .diagnostics
            .back()
            .is_some_and(|d| d.attempt == attempt)
        {
            return;
        }
        let pending = (reason == PreparationFailure::ApprovalPending)
            .then(|| self.0.runtime.pending_approvals());
        let blockers = self.0.runtime.restart_blockers();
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
        if state.diagnostics.len() == MAX_DIAGNOSTICS {
            state.diagnostics.pop_front();
        }
        state.diagnostics.push_back(diagnostic);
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
