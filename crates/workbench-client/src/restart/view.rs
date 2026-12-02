//! What a person is told. Surfaces differ in wording
//! but not in what they distinguish, so the distinctions live here: which
//! failure is a stale target, whether the audit trail is in trouble, where the
//! reconnect stands and by when it must succeed.
use super::reconnect::Stage;
use crate::{ClientError, TransportError};
use std::time::Duration;
use workbench_protocol::{
    ErrorCode, RetryAdvice,
    errors::ErrorDetails,
    ids::RunId,
    namespaces::lifecycle::{
        AdminOperationState, AdminOutcome, AdminReceipt, RestartBlockerKind, RestartCancelReason,
        RestartPhase, RestartStatus,
        restart::{
            NotInterruptibleReason, PROTOCOL_MISMATCH_PREFIX, RestartCause, RestartCauseReason,
            RestartDiagnostic, RestartFailureReason, RestartManagementStatus,
            RestartPreAttemptRefusal, RestartRefusalReason, RestartResolution, RestartStage,
            RestartTargets, ShellBlockers,
        },
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The target, epoch or revision shown is no longer the core's. Read again.
    Stale,
    Busy,
    ActionRequired,
    /// The core does not offer restart (or not on this platform).
    Unsupported,
    Denied,
    /// The command may have run. It was not sent again; ask the core.
    Unknown,
    Other,
}

pub fn classify(error: &ClientError) -> FailureKind {
    match error {
        ClientError::Server(e) => match e.code {
            ErrorCode::Conflict | ErrorCode::StaleRevision | ErrorCode::StaleEpoch => {
                FailureKind::Stale
            }
            ErrorCode::Busy if e.retry == RetryAdvice::UserActionRequired => {
                FailureKind::ActionRequired
            }
            ErrorCode::Busy | ErrorCode::LimitExceeded | ErrorCode::Draining => FailureKind::Busy,
            ErrorCode::UnsupportedCapability | ErrorCode::UnsupportedVersion => {
                FailureKind::Unsupported
            }
            ErrorCode::PermissionDenied => FailureKind::Denied,
            ErrorCode::Internal => FailureKind::Unknown,
            _ => FailureKind::Other,
        },
        ClientError::Transport(TransportError::OutcomeUnknown { .. }) => FailureKind::Unknown,
        _ => FailureKind::Other,
    }
}

/// Which check refused, when the core said so as a classification.
pub fn refusal_reason(error: &ClientError) -> Option<RestartRefusalReason> {
    match error {
        ClientError::Server(e) => match e.details {
            Some(ErrorDetails::RestartRefusal { reason }) => Some(reason),
            _ => None,
        },
        _ => None,
    }
}

/// The core's own, complete sentence for a Workbench protocol mismatch of a
/// fixed restart target. It already names both versions and the cold-restart
/// steps, so nothing is put in front of it and no generic advice follows it.
pub fn protocol_mismatch_notice(error: &ClientError) -> Option<&str> {
    match error {
        ClientError::Server(e)
            if e.code == ErrorCode::InvalidRequest
                && e.message.starts_with(PROTOCOL_MISMATCH_PREFIX) =>
        {
            Some(&e.message)
        }
        _ => None,
    }
}

pub fn stop_unconfirmed_notice(error: &ClientError) -> Option<&'static str> {
    (refusal_reason(error) == Some(RestartRefusalReason::StopUnconfirmed)).then_some(
        "Stop could not be confirmed while a restart is being prepared. Any Stop already applied remains in effect. Check the target run and the restart status.",
    )
}

/// What the person can do about a refusal. Only things that exist.
pub fn refusal_advice(reason: RestartRefusalReason) -> &'static str {
    match reason {
        RestartRefusalReason::InvocationsRunning => {
            "Wait for the running `evorch run` invocation(s) to finish, or stop them, then ask again."
        }
        RestartRefusalReason::ApprovalsPending => {
            "Approve or deny the pending approval(s), or stop the run, then ask again."
        }
        RestartRefusalReason::ChildReapUnconfirmed => {
            "A child process the core started was not confirmed finished. Asking again cannot clear this; see the core's log."
        }
        RestartRefusalReason::CoreEpochChanged
        | RestartRefusalReason::TargetChanged
        | RestartRefusalReason::ConditionsConflict
        | RestartRefusalReason::AuthorityChanged
        | RestartRefusalReason::ObservationChanged
        | RestartRefusalReason::ProofExpired => {
            "Read the targets and the status again, then decide again."
        }
        RestartRefusalReason::TargetExecutableChanged => {
            "The target executable changed or is incompatible. Check that you selected the intended build. If the Workbench protocol version or the handoff, restart, or snapshot format version differs, cleanly stop the running core, wait for it to exit, then cold-start the target build. Otherwise, fix or rebuild the target, then ask again."
        }
        RestartRefusalReason::ArchivedChildWithoutAuthority => {
            "Unarchive the thread, or wait for its unfinished child to finish, then ask again."
        }
        RestartRefusalReason::RunUnavailable => {
            "A running run cannot be carried over. Wait for it to finish or stop it, then ask again."
        }
        RestartRefusalReason::AdmissionClosed => {
            "A restart is already being prepared or the core is closing. Read the restart status."
        }
        RestartRefusalReason::StorageUnavailable => {
            "The core's storage check failed. Ask again once storage is healthy."
        }
        RestartRefusalReason::ResolutionCancelled => "Target resolution was cancelled.",
        RestartRefusalReason::ResolutionDeadline => "The target resolver ran out of time.",
        RestartRefusalReason::ResolutionFailed => {
            "The target resolver failed. Check the local target configuration and core log."
        }
        RestartRefusalReason::ResolutionOutputInvalid => {
            "The target resolver did not provide a usable output directory. Check the local target configuration."
        }
        RestartRefusalReason::StopUnconfirmed => {
            "Check the target run and the restart status before stopping again."
        }
    }
}

pub fn describe_failure(error: &ClientError) -> String {
    let text = describe_failure_text(error);
    if protocol_mismatch_notice(error).is_some() {
        return text;
    }
    match refusal_reason(error) {
        Some(reason) => format!("{text}. {}", refusal_advice(reason)),
        None => text,
    }
}

fn describe_failure_text(error: &ClientError) -> String {
    let detail = match error {
        ClientError::Server(e) => e.message.clone(),
        other => other.to_string(),
    };
    match classify(error) {
        FailureKind::Stale => format!(
            "conflict: the target or state you confirmed is no longer current ({detail}); nothing was changed. Read the targets and status again and decide again"
        ),
        FailureKind::Busy => format!("the core is busy ({detail}); nothing was changed"),
        FailureKind::ActionRequired => format!("{detail}; nothing was changed"),
        FailureKind::Unsupported => {
            format!("this core does not offer safe restart ({detail}); nothing was changed")
        }
        FailureKind::Denied => format!("not permitted ({detail}); nothing was changed"),
        FailureKind::Unknown => format!(
            "the outcome is unknown ({detail}); the request was not sent again. Read the status or the operation before doing it again"
        ),
        FailureKind::Other => detail,
    }
}

pub fn phase_name(phase: RestartPhase) -> &'static str {
    match phase {
        RestartPhase::Running => "running",
        RestartPhase::Requested => "requested",
        RestartPhase::PreparingDrains => "preparing",
        RestartPhase::WaitingSafePoint => "waiting for a safe point",
        RestartPhase::Sealing => "sealing",
        RestartPhase::Sealed => "sealed",
        RestartPhase::Capturing => "capturing",
        RestartPhase::Finalizing => "finalizing",
        RestartPhase::Cancelling => "cancelling",
        RestartPhase::FailedClosed => "failed closed",
        RestartPhase::ShuttingDown => "shutting down",
    }
}

fn blocker_kind_name(kind: RestartBlockerKind) -> &'static str {
    match kind {
        RestartBlockerKind::InFlightAdmission => "admission in flight",
        RestartBlockerKind::AcceptedResumePending => "accepted resume pending",
        RestartBlockerKind::AwaitingSafePoint => "awaiting a safe point",
        RestartBlockerKind::ShellRunning => "shell running",
        RestartBlockerKind::ShellResultUnobserved => "shell result not observed",
        RestartBlockerKind::UnconfirmedRunJs => "run_js not confirmed",
        RestartBlockerKind::UnfinishedToolBatch => "tool batch unfinished",
        RestartBlockerKind::ApprovalPending => {
            "approval pending (approve or deny it, or stop the run)"
        }
    }
}

fn cancel_reason(reason: RestartCancelReason) -> String {
    match reason {
        RestartCancelReason::ApprovalPending { pending } => format!(
            "{pending} approval(s) were pending, and a restart would lose them; approve or deny the pending approval(s), or stop the run, then retry"
        ),
    }
}

pub fn approval_blocked_runs(status: &RestartStatus) -> impl Iterator<Item = &RunId> {
    status
        .blockers
        .iter()
        .filter(|blocker| blocker.kind == RestartBlockerKind::ApprovalPending)
        .map(|blocker| &blocker.run)
}

pub fn describe_targets(targets: &RestartTargets) -> Vec<String> {
    let mut lines = vec![format!(
        "core epoch {}, targets revision {}",
        targets.core_epoch.get(),
        targets.revision.get()
    )];
    for target in &targets.targets {
        lines.push(format!(
            "  {} (revision {})",
            target.id.as_str(),
            target.revision.get()
        ));
    }
    if targets.truncated {
        lines.push("  (the list was cut off)".into());
    }
    lines
}

pub fn describe_resolution(resolving: &RestartResolution) -> String {
    format!("Resolving restart target {}", resolving.target_id.as_str())
}

pub fn describe_pre_attempt_refusal(refusal: &RestartPreAttemptRefusal) -> String {
    format!(
        "Operation {} did not reach restart preparation. {}",
        refusal.operation_id.as_str(),
        refusal_advice(refusal.reason)
    )
}

pub fn describe_status(status: &RestartManagementStatus) -> Vec<String> {
    let s = &status.status;
    let mut lines = vec![format!(
        "restart: {} (revision {}, core epoch {})",
        phase_name(s.phase),
        s.revision,
        status.core_epoch.get()
    )];
    if let Some(resolving) = &status.resolving {
        lines.push(format!("  {}", describe_resolution(resolving)));
    }
    if let Some(refusal) = &status.refusal {
        lines.push(format!("  {}", describe_pre_attempt_refusal(refusal)));
    }
    if let Some(id) = &s.restart_id {
        lines.push(format!("  restart id {id}"));
    }
    if s.blocker_total > 0 {
        lines.push(format!(
            "  {} blocker(s){}",
            s.blocker_total,
            if s.blocker_omitted > 0 {
                format!(", {} not listed", s.blocker_omitted)
            } else {
                String::new()
            }
        ));
        for blocker in &s.blockers {
            lines.push(format!(
                "    run {}: {}",
                blocker.run,
                blocker_kind_name(blocker.kind)
            ));
        }
    }
    if let Some(reason) = s.cancel_reason {
        lines.push(format!(
            "  last restart cancelled: {}",
            cancel_reason(reason)
        ));
    }
    if let Some(diagnostic) = &status.diagnostic {
        lines.extend(describe_diagnostic(diagnostic, None));
    }
    let audit = &status.audit;
    if audit.denial_persistence_failures.get() > 0 || audit.denial_loss.is_some() {
        lines.push(format!(
            "  audit trouble: {} denial record(s) could not be stored",
            audit.denial_persistence_failures.get()
        ));
        if let Some(loss) = &audit.denial_loss {
            lines.push(format!(
                "  audit trouble: {} denial(s) lost between {} and {} (ms)",
                loss.count.get(),
                loss.first_ms.get(),
                loss.last_ms.get()
            ));
        }
    }
    lines
}

pub fn describe_blockers(blockers: &ShellBlockers) -> Vec<String> {
    let mut lines = Vec::new();
    for (i, b) in blockers.blockers.iter().enumerate() {
        lines.push(format!(
            "  [{i}] run {} (blocker {}, phase {}, teardown {}, result {})",
            b.run,
            b.binding.blocker_identity.as_str(),
            phase_name(b.binding.phase),
            if b.teardown_confirmed {
                "confirmed"
            } else {
                "not confirmed"
            },
            if b.observed {
                "observed"
            } else {
                "not observed"
            }
        ));
    }
    if blockers.omitted.get() > 0 {
        lines.push(format!("  {} more not listed", blockers.omitted.get()));
    }
    lines
}

pub fn describe_receipt(receipt: &AdminReceipt) -> Vec<String> {
    let state = match receipt.state {
        AdminOperationState::Pending => "accepted, not started",
        AdminOperationState::Started => "started",
        AdminOperationState::Completed => "completed",
        AdminOperationState::Unknown => "state unknown",
    };
    let outcome = match receipt.outcome {
        AdminOutcome::Pending => "pending",
        AdminOutcome::Succeeded => "succeeded",
        AdminOutcome::Failed => "failed",
        AdminOutcome::Cancelled => "cancelled",
        AdminOutcome::Conflict => "conflict (the target changed)",
        AdminOutcome::Unknown => "unknown",
    };
    let mut lines = vec![format!(
        "operation {}: {state}, outcome {outcome}",
        receipt.operation_id.as_str()
    )];
    if receipt.audit_warning {
        lines.push(
            "warning: the audit record for this operation could not be stored in full".into(),
        );
    }
    lines
}

/// Where the reconnect stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectView {
    pub stage: Stage,
    pub remaining: Duration,
}

pub fn describe_reconnect(view: &ReconnectView) -> String {
    let (what, total) = match view.stage {
        Stage::RestartingToReady => (
            "restarting: connecting only, no new core is started; waiting for the successor",
            120,
        ),
        Stage::ReadyToReconnect => ("the successor is ready; rebuilding this session", 30),
    };
    format!("{what} ({}s left of {total}s)", view.remaining.as_secs())
}

pub fn describe_expiry(stage: Stage) -> String {
    match stage {
        Stage::RestartingToReady => "the successor core did not accept connections within 120 seconds; the core was not killed and no other core was started".into(),
        Stage::ReadyToReconnect => "the successor was ready but this session was not rebuilt within 30 seconds; nothing was resent".into(),
    }
}

pub fn stage_name(stage: RestartStage) -> &'static str {
    match stage {
        RestartStage::EvaluationDrain => "draining evaluations",
        RestartStage::LearningDrain => "draining learning work",
        RestartStage::RecipeObservation => "observing the runs",
        RestartStage::ProducerDrain => "draining producers",
        RestartStage::SafePoints => "waiting for the runs to reach a safe point",
        RestartStage::ForcedSafePoints => {
            "interrupting what is left (the original wait ended; at most 30 more seconds)"
        }
        RestartStage::HostDrain => "draining the host",
        RestartStage::DispatchTailDrain => "settling the dispatched tool calls",
        RestartStage::StorageSeal => "sealing storage",
        RestartStage::SealedLedgerValidation => "validating the sealed state",
        RestartStage::TargetValidation => "validating the target",
        RestartStage::AuditMapping => "recording the audit mapping",
    }
}

pub fn failure_reason_name(reason: RestartFailureReason) -> &'static str {
    match reason {
        RestartFailureReason::Deadline => "the wait for safe points ended",
        RestartFailureReason::InterruptDeadline => {
            "the extra window for interrupting ended before the work stopped"
        }
        RestartFailureReason::ObservationExhausted => {
            "the runs kept changing while they were being observed"
        }
        RestartFailureReason::RecipeUnavailable => "a run cannot supply what a restart needs",
        RestartFailureReason::MemberChanged => "the set of runs changed",
        RestartFailureReason::BindingChanged => "the chat, goal, project or lane authority changed",
        RestartFailureReason::ApprovalPending => "an approval was pending",
        RestartFailureReason::DrainFailed => "internal work could not be drained",
        RestartFailureReason::Storage => "the storage check failed",
        RestartFailureReason::TargetChanged => "the target executable changed",
        RestartFailureReason::AuditUnavailable => "the audit record could not be stored",
        RestartFailureReason::Cancelled => "it was cancelled",
    }
}

fn cause_reason_name(reason: RestartCauseReason) -> &'static str {
    match reason {
        RestartCauseReason::ArchivedChildWithoutAuthority => {
            "an unfinished child of an archived thread has no execution authority (unarchive the thread or wait for the child)"
        }
        RestartCauseReason::ThreadLedgerChanged => {
            "its thread or lane changed (inspect it before asking again)"
        }
    }
}

fn not_interruptible_name(reason: NotInterruptibleReason) -> &'static str {
    match reason {
        NotInterruptibleReason::ShellDescendantsUnconfirmed => {
            "not eligible for forced interruption: the teardown of every shell descendant cannot be confirmed"
        }
        NotInterruptibleReason::TeardownUnconfirmed => {
            "not eligible for forced interruption: its teardown cannot be confirmed"
        }
    }
}

fn describe_cause(cause: &RestartCause) -> String {
    let mut text = match (&cause.run, cause.blocker) {
        (Some(run), Some(kind)) => format!("    run {run}: {}", blocker_kind_name(kind)),
        (Some(run), None) => format!("    run {run}"),
        (None, Some(kind)) => format!("    {}", blocker_kind_name(kind)),
        (None, None) => "    (not attributed to a run)".to_owned(),
    };
    if let Some(tool) = &cause.tool {
        let mut parts = Vec::new();
        if let Some(name) = &tool.name {
            parts.push(format!("tool {}", name.as_str()));
        }
        if let Some(call) = &tool.call_id {
            parts.push(format!("call {}", call.as_str()));
        }
        if let Some(job) = &tool.job_id {
            parts.push(format!("job {}", job.as_str()));
        }
        if !parts.is_empty() {
            text.push_str(&format!(" ({})", parts.join(", ")));
        }
        if let Some(reason) = tool.not_interruptible {
            text.push_str(&format!("; {}", not_interruptible_name(reason)));
        }
    }
    if let Some(reason) = cause.reason {
        text.push_str(&format!("; {}", cause_reason_name(reason)));
    }
    text
}

pub fn holds_a_shell(diagnostic: &RestartDiagnostic) -> bool {
    diagnostic.causes.iter().any(|c| {
        matches!(
            c.blocker,
            Some(RestartBlockerKind::ShellRunning | RestartBlockerKind::ShellResultUnobserved)
        )
    })
}

/// The bounded diagnostic as lines. `interrupt_hint` is the surface's own way to
/// interrupt a shell explicitly; pass it only while the core offers a valid
/// binding for one. Nothing is said about asking again unless the old core
/// accepts work again.
pub fn describe_diagnostic(
    diagnostic: &RestartDiagnostic,
    interrupt_hint: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let of = diagnostic
        .operation_id
        .as_ref()
        .map(|op| format!(" (operation {})", op.as_str()))
        .unwrap_or_default();
    match diagnostic.reason {
        None => lines.push(format!("  waiting{of}: {}", stage_name(diagnostic.stage))),
        Some(reason) => lines.push(format!(
            "  the last attempt{of} ended while {}: {}",
            stage_name(diagnostic.stage),
            failure_reason_name(reason)
        )),
    }
    if diagnostic.total == 0 {
        lines.push("  no run is listed as holding it up".into());
    } else {
        lines.push(format!(
            "  held up by {} cause(s){}:",
            diagnostic.total,
            if diagnostic.omitted > 0 {
                format!(", {} not listed", diagnostic.omitted)
            } else {
                String::new()
            }
        ));
        lines.extend(diagnostic.causes.iter().map(describe_cause));
    }
    let shell = holds_a_shell(diagnostic);
    match diagnostic.reason {
        None if shell => {
            let mut next = "  finish the shell: open the run and stop its shell job in the usual way; the restart continues when it ends".to_owned();
            if let Some(hint) = interrupt_hint {
                next.push_str(&format!(", or {hint}"));
            }
            lines.push(next);
        }
        Some(_) if !diagnostic.admission_reopened => lines.push(
            "  the core stays closed to new work and cannot reopen by itself; do not ask again, see the core's log".into(),
        ),
        Some(RestartFailureReason::Cancelled) => {}
        Some(_) if shell => lines.push(
            "  the core accepts work again. Finish the shell first (open the run and stop its shell job in the usual way), then ask again".into(),
        ),
        Some(_) => lines.push(
            "  the core accepts work again. Resolve what is listed, then ask again".into(),
        ),
        None => {}
    }
    lines
}

/// Whether the diagnostic is the one of the operation this person started.
/// A diagnostic of another operation is not shown as theirs.
pub fn diagnostic_of<'a>(
    status: &'a RestartManagementStatus,
    operation: &workbench_protocol::namespaces::lifecycle::AdminId,
) -> Option<&'a RestartDiagnostic> {
    status
        .diagnostic
        .as_ref()
        .filter(|d| d.operation_id.as_ref() == Some(operation))
}
