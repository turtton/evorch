//! What holds a planned restart up, or ended an attempt, as typed facts.
//!
//! Every field is an enum, a count or an opaque identifier. There is no free
//! text: a tool's arguments or output, an approval's content, a path, an argv, a
//! build log and a raw error never cross this boundary. A tool name, call ID
//! and job ID are carried only when they are valid opaque identifiers; one that
//! is not is left out, never rewritten.
use super::RestartBlockerKind;
use crate::{
    ids::{RestartId, RunId},
    namespaces::lifecycle::contracts::AdminId,
    validation::ValidationError,
};
use serde::{Deserialize, Serialize};

/// Most causes one diagnostic lists; the rest are only counted.
pub const MAX_DIAGNOSTIC_CAUSES: usize = 16;

/// Where the attempt was when it was last observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartStage {
    EvaluationDrain,
    LearningDrain,
    RecipeObservation,
    ProducerDrain,
    SafePoints,
    /// The original wait ended and the extra, bounded interruption window is open.
    ForcedSafePoints,
    HostDrain,
    DispatchTailDrain,
    StorageSeal,
    SealedLedgerValidation,
    TargetValidation,
    AuditMapping,
}

/// Why an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartFailureReason {
    /// The natural wait ended.
    Deadline,
    /// The extra interruption window ended.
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

/// A cause that is not a blocker kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartCauseReason {
    ArchivedChildWithoutAuthority,
    ThreadLedgerChanged,
}

/// Why forced interruption cannot end the work of this tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotInterruptibleReason {
    /// A shell: the teardown of every descendant cannot be confirmed.
    ShellDescendantsUnconfirmed,
    /// Another tool: its teardown cannot be confirmed.
    TeardownUnconfirmed,
}

/// The tool call behind a cause, when the core knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartCauseTool {
    pub name: Option<AdminId>,
    pub call_id: Option<AdminId>,
    pub job_id: Option<AdminId>,
    pub not_interruptible: Option<NotInterruptibleReason>,
}

/// One run (or, without one, one fact) that held the attempt up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartCause {
    pub run: Option<RunId>,
    pub blocker: Option<RestartBlockerKind>,
    pub tool: Option<RestartCauseTool>,
    pub reason: Option<RestartCauseReason>,
}

/// The attempt it describes (`restart_id`) and the operation that asked for it
/// (`operation_id`). A client shows it as its own only when the operation is.
/// `reason` is absent while the attempt is still waiting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartDiagnostic {
    pub operation_id: Option<AdminId>,
    pub restart_id: RestartId,
    pub stage: RestartStage,
    pub reason: Option<RestartFailureReason>,
    pub causes: Vec<RestartCause>,
    /// Causes the core knew of, including those not listed.
    pub total: u64,
    pub omitted: u64,
    /// The attempt ended with the old core accepting work again.
    pub admission_reopened: bool,
}

impl RestartDiagnostic {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.causes.len() > MAX_DIAGNOSTIC_CAUSES {
            return Err(ValidationError::TooMany {
                field: "restart.diagnostic.causes",
                max: MAX_DIAGNOSTIC_CAUSES,
                actual: self.causes.len(),
            });
        }
        if self.total.checked_sub(self.causes.len() as u64) != Some(self.omitted) {
            return Err(ValidationError::Inconsistent {
                field: "restart.diagnostic.total",
                reason: "total must include listed and omitted causes",
            });
        }
        if self.reason.is_none() && self.admission_reopened {
            return Err(ValidationError::Inconsistent {
                field: "restart.diagnostic.admission_reopened",
                reason: "an attempt that is still waiting has not reopened admission",
            });
        }
        Ok(())
    }
}

/// A reserved command target. Neither identifier is a filesystem path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartResolution {
    pub target_id: AdminId,
    pub operation_id: AdminId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartPreAttemptRefusal {
    pub operation_id: AdminId,
    pub reason: RestartRefusalReason,
}

/// Which check refused a restart before any attempt existed (or a stop that
/// could not be confirmed). A classification, never the check's own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartRefusalReason {
    /// CLI invocations are running and a restart cannot carry them over.
    InvocationsRunning,
    ApprovalsPending,
    /// A child process the core started has not been confirmed reaped.
    ChildReapUnconfirmed,
    CoreEpochChanged,
    /// The target ID is no longer configured, or its catalog revision changed.
    TargetChanged,
    /// The target executable or its handoff format changed or is incompatible.
    TargetExecutableChanged,
    /// Another request with different conditions (target, epoch, revision or
    /// interrupt policy) already owns admission.
    ConditionsConflict,
    /// A chat, goal, project or lane authority, or a member of the restart, changed.
    AuthorityChanged,
    /// Normal progress changed what was observed; inspect and ask again.
    ObservationChanged,
    ArchivedChildWithoutAuthority,
    /// A run cannot supply safe restart evidence.
    RunUnavailable,
    /// The lifecycle no longer admits a restart (one is under way, or it closed).
    AdmissionClosed,
    /// The inspection this confirmation rests on is gone or expired.
    ProofExpired,
    StorageUnavailable,
    ResolutionCancelled,
    ResolutionDeadline,
    ResolutionFailed,
    ResolutionOutputInvalid,
    /// A run or chat Stop was applied but could not be confirmed while a
    /// restart is being prepared. Any stop already applied stays in effect.
    StopUnconfirmed,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic() -> RestartDiagnostic {
        RestartDiagnostic {
            operation_id: Some(AdminId::new("op").unwrap()),
            restart_id: RestartId::new("restart-1").unwrap(),
            stage: RestartStage::SafePoints,
            reason: Some(RestartFailureReason::Deadline),
            causes: vec![RestartCause {
                run: Some(RunId::new("run-1").unwrap()),
                blocker: Some(RestartBlockerKind::ShellRunning),
                tool: Some(RestartCauseTool {
                    name: Some(AdminId::new("shell").unwrap()),
                    call_id: Some(AdminId::new("call_1").unwrap()),
                    job_id: None,
                    not_interruptible: Some(NotInterruptibleReason::ShellDescendantsUnconfirmed),
                }),
                reason: None,
            }],
            total: 3,
            omitted: 2,
            admission_reopened: true,
        }
    }

    #[test]
    fn counts_must_add_up_and_the_list_is_bounded() {
        diagnostic().validate().unwrap();
        let mut wrong = diagnostic();
        wrong.omitted = 1;
        assert!(wrong.validate().is_err());
        let mut many = diagnostic();
        many.causes = vec![many.causes[0].clone(); MAX_DIAGNOSTIC_CAUSES + 1];
        many.total = many.causes.len() as u64;
        many.omitted = 0;
        assert!(many.validate().is_err());
        let mut waiting = diagnostic();
        waiting.reason = None;
        assert!(waiting.validate().is_err());
        waiting.admission_reopened = false;
        waiting.validate().unwrap();
    }

    #[test]
    fn the_wire_has_no_place_for_text_a_peer_did_not_define() {
        let wire = serde_json::to_value(diagnostic()).unwrap();
        let mut extra = wire.clone();
        extra["causes"][0]["tool"]["arguments"] = serde_json::json!("secret");
        assert!(serde_json::from_value::<RestartDiagnostic>(extra).is_err());
        let mut text = wire.clone();
        text["reason"] = serde_json::json!("free text from an internal error");
        assert!(serde_json::from_value::<RestartDiagnostic>(text).is_err());
        let mut invalid_name = wire;
        invalid_name["causes"][0]["tool"]["name"] = serde_json::json!("a b/../c");
        assert!(serde_json::from_value::<RestartDiagnostic>(invalid_name).is_err());
    }

    #[test]
    fn maximum_diagnostic_and_legacy_blockers_fit_one_status_reply() {
        use super::super::{
            MAX_ADMIN_REPLY_BYTES, MAX_RESTART_BLOCKERS, RestartBlocker, RestartManagementStatus,
            RestartPhase, RestartReply, RestartStatus,
        };
        use crate::{limits::MAX_ID_BYTES, wire::InstanceEpoch};

        // A backslash costs two JSON bytes in the older general-purpose IDs.
        let escaped = "\\".repeat(MAX_ID_BYTES);
        let run = RunId::new(&escaped).unwrap();
        let opaque = AdminId::new("a".repeat(128)).unwrap();
        let mut diagnostic = diagnostic();
        diagnostic.operation_id = Some(opaque.clone());
        diagnostic.restart_id = RestartId::new(&escaped).unwrap();
        let cause = RestartCause {
            run: Some(run.clone()),
            blocker: Some(RestartBlockerKind::ShellResultUnobserved),
            tool: Some(RestartCauseTool {
                name: Some(opaque.clone()),
                call_id: Some(opaque.clone()),
                job_id: Some(opaque),
                not_interruptible: Some(NotInterruptibleReason::ShellDescendantsUnconfirmed),
            }),
            reason: Some(RestartCauseReason::ArchivedChildWithoutAuthority),
        };
        diagnostic.causes = vec![cause; MAX_DIAGNOSTIC_CAUSES];
        diagnostic.total = u64::MAX;
        diagnostic.omitted = diagnostic.total - MAX_DIAGNOSTIC_CAUSES as u64;
        let reply = RestartReply::Status(Box::new(RestartManagementStatus {
            audit: Default::default(),
            core_epoch: InstanceEpoch(u64::MAX),
            status: RestartStatus {
                restart_id: None,
                phase: RestartPhase::Running,
                revision: u64::MAX,
                blockers: vec![
                    RestartBlocker {
                        run,
                        kind: RestartBlockerKind::ShellResultUnobserved
                    };
                    MAX_RESTART_BLOCKERS
                ],
                blocker_total: u64::MAX,
                blocker_omitted: u64::MAX - MAX_RESTART_BLOCKERS as u64,
                active_producers: u64::MAX,
                cancel_reason: None,
            },
            diagnostic: Some(diagnostic),
            resolving: None,
            refusal: None,
        }));
        reply.validate().unwrap();
        let wire = serde_json::to_vec(&reply).unwrap();
        assert!(wire.len() <= MAX_ADMIN_REPLY_BYTES, "{} bytes", wire.len());
        assert_eq!(
            serde_json::from_slice::<RestartReply>(&wire).unwrap(),
            reply
        );
    }
}
