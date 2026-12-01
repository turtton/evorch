//! Public restart leaf contract. Product coordinator registration is deferred.
use super::contracts::*;
use crate::{
    validation::ValidationError,
    wire::{InstanceEpoch, Revision},
};
use serde::{Deserialize, Serialize};
mod diagnostic;
mod legacy;
/// Starts the refusal text of a restart target whose workbench protocol differs
/// from the running core's; clients show that text as it is.
pub const PROTOCOL_MISMATCH_PREFIX: &str = "Workbench protocol mismatch:";
pub use diagnostic::*;
pub use legacy::*;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartBinding {
    pub target_id: AdminId,
    pub expected_core_epoch: InstanceEpoch,
    pub target_revision: Revision,
    pub operation_id: AdminId,
    /// After the original natural wait, wait at most 30 seconds more and try to
    /// interrupt what still holds the restart up. Part of the conditions the
    /// request is admitted under: another request joins only with the same value.
    pub interrupt_on_timeout: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRestart {
    pub binding: RestartBinding,
    pub confirmed: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestCleanStop {
    pub expected_core_epoch: InstanceEpoch,
    pub operation_id: AdminId,
    pub confirmed: bool,
    /// Absent for the first intent; required to end an observed natural wait.
    pub observation: Option<StopObservation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopObservation {
    pub stop_id: AdminId,
    pub connection_epoch: InstanceEpoch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "purpose",
    content = "intent",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RestartRequest {
    Planned(RequestRestart),
    CleanStop(RequestCleanStop),
}

impl RestartRequest {
    pub fn core_epoch(&self) -> InstanceEpoch {
        match self {
            Self::Planned(r) => r.binding.expected_core_epoch,
            Self::CleanStop(r) => r.expected_core_epoch,
        }
    }

    fn operation_id(&self) -> &AdminId {
        match self {
            Self::Planned(r) => &r.binding.operation_id,
            Self::CleanStop(r) => &r.operation_id,
        }
    }

    fn confirmed(&self) -> bool {
        match self {
            Self::Planned(r) => r.confirmed,
            Self::CleanStop(r) => r.confirmed,
        }
    }
}

/// Connection-local owner facts, independent of the management receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopNotice {
    pub core_epoch: InstanceEpoch,
    pub operation_id: AdminId,
    pub fact: StopFact,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StopFact {
    OwnerAccepted {
        observation: Option<StopObservation>,
    },
    AlreadyStopping {
        observation: Option<StopObservation>,
    },
    OwnerRejected {
        reason: StopRejection,
    },
    Terminal {
        outcome: StopTerminal,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopRejection {
    Busy,
    Disconnected,
    ObservationChanged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StopTerminal {
    Sealed {
        seal_id: AdminId,
        seal_revision: Revision,
    },
    Unsealed {
        reason: StopTerminalReason,
    },
    Unconfirmed {
        reason: StopTerminalReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopTerminalReason {
    SealNotCommitted,
    SealNotVerified,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRestart {
    pub restart_id: AdminId,
    pub expected_core_epoch: InstanceEpoch,
    pub expected_revision: Revision,
    pub operation_id: AdminId,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptBinding {
    pub restart_id: AdminId,
    pub core_epoch: InstanceEpoch,
    pub connection_epoch: InstanceEpoch,
    pub run_incarnation: AdminId,
    pub blocker_identity: AdminId,
    pub revision: Revision,
    pub phase: RestartPhase,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InterruptShell {
    pub binding: InterruptBinding,
    pub operation_id: AdminId,
    pub confirmed: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RestartCommand {
    Request(RestartRequest),
    Cancel(CancelRestart),
    Interrupt(InterruptShell),
}
impl RestartCommand {
    pub fn action(&self) -> AdminAction {
        match self {
            Self::Request(_) => AdminAction::Request,
            Self::Cancel(_) => AdminAction::Cancel,
            Self::Interrupt(_) => AdminAction::Interrupt,
        }
    }
    pub fn operation_id(&self) -> &AdminId {
        match self {
            Self::Request(r) => r.operation_id(),
            Self::Cancel(r) => &r.operation_id,
            Self::Interrupt(r) => &r.operation_id,
        }
    }
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Request(r) => confirmation(r.confirmed()),
            Self::Interrupt(r) => confirmation(r.confirmed),
            Self::Cancel(_) => Ok(()),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RestartQuery {
    Targets,
    Status,
    /// The same core status, with evidence restricted to this operation.
    StatusFor {
        operation_id: AdminId,
    },
    ShellBlockers,
}
impl RestartQuery {
    pub fn action(&self) -> AdminAction {
        match self {
            Self::Targets => AdminAction::Targets,
            Self::Status | Self::StatusFor { .. } | Self::ShellBlockers => AdminAction::Status,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartTarget {
    pub id: AdminId,
    pub revision: Revision,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartTargets {
    /// Process management epoch, independent of the event cursor epoch.
    pub core_epoch: InstanceEpoch,
    pub revision: Revision,
    pub targets: Vec<RestartTarget>,
    pub truncated: bool,
}
/// Public management status; the legacy quiesce DTO remains unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestartManagementStatus {
    pub audit: AdminAuditDiagnostics,
    pub core_epoch: InstanceEpoch,
    pub status: RestartStatus,
    /// What holds the current attempt up, or why the last one ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<RestartDiagnostic>,
    /// An admitted command target being resolved, before a restart attempt exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolving: Option<RestartResolution>,
    /// An operation that failed before a restart ID could be allocated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<RestartPreAttemptRefusal>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RestartReply {
    Targets(RestartTargets),
    Status(Box<RestartManagementStatus>),
    ShellBlockers(ShellBlockers),
}
impl RestartReply {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Targets(t) => items(&t.targets)?,
            Self::Status(s) => {
                s.status.validate()?;
                if let Some(diagnostic) = &s.diagnostic {
                    diagnostic.validate()?;
                }
            }
            Self::ShellBlockers(s) => {
                items(&s.blockers)?;
                if s.total.get().checked_sub(s.blockers.len() as u64) != Some(s.omitted.get()) {
                    return Err(ValidationError::Inconsistent {
                        field: "restart.shell_blockers",
                        reason: "total must include displayed and omitted blockers",
                    });
                }
            }
        };
        bounded(self)
    }
}

/// Process-local, bounded best-effort audit diagnostics. All values reset on restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminAuditDiagnostics {
    /// Aggregate rows dropped, unknown, or lost to cross-window queue saturation.
    pub denial_persistence_failures: Revision,
    pub denial_loss: Option<DenialLossSummary>,
}
/// Denials lost specifically to cross-window queue saturation. Memory only: this
/// is not an audit row, never rewrites timestamps, and is cleared on restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DenialLossSummary {
    pub count: Revision,
    pub first_ms: Revision,
    pub last_ms: Revision,
}

/// Opaque confirmation handles, never shell arguments, output, paths or credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellBlocker {
    pub run: crate::ids::RunId,
    pub teardown_confirmed: bool,
    pub observed: bool,
    pub binding: InterruptBinding,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShellBlockers {
    pub blockers: Vec<ShellBlocker>,
    pub total: Revision,
    pub omitted: Revision,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clean_stop_confirmation_does_not_admit_planned_or_private_fields() {
        let mut wire = serde_json::json!({
            "type": "request",
            "payload": {
                "purpose": "clean_stop",
                "intent": {"expected_core_epoch": "2", "operation_id": "stop", "confirmed": true}
            }
        });
        let parsed: RestartCommand = serde_json::from_value(wire.clone()).unwrap();
        assert!(parsed.validate().is_ok());
        assert_eq!(parsed.operation_id().as_str(), "stop");
        for field in [
            "binding",
            "target_id",
            "path",
            "argv",
            "interrupt_on_timeout",
        ] {
            let mut extra = wire.clone();
            extra["payload"]["intent"][field] = serde_json::json!("marker");
            assert!(
                serde_json::from_value::<RestartCommand>(extra).is_err(),
                "{field}"
            );
        }
        wire["payload"]["intent"]["confirmed"] = serde_json::json!(false);
        let parsed: RestartCommand = serde_json::from_value(wire).unwrap();
        assert!(parsed.validate().is_err());
    }
    fn blocker() -> ShellBlocker {
        ShellBlocker {
            run: crate::ids::RunId::new("run").unwrap(),
            teardown_confirmed: false,
            observed: false,
            binding: InterruptBinding {
                restart_id: AdminId::new("restart").unwrap(),
                core_epoch: InstanceEpoch(1),
                connection_epoch: InstanceEpoch(2),
                run_incarnation: AdminId::new("incarnation").unwrap(),
                blocker_identity: AdminId::new("shell").unwrap(),
                revision: Revision(3),
                phase: RestartPhase::WaitingSafePoint,
            },
        }
    }
    #[test]
    fn shell_blocker_projection_is_bounded_and_counts_omissions_exactly() {
        let blocker = blocker();
        let reply = |n, total, omitted| {
            RestartReply::ShellBlockers(ShellBlockers {
                blockers: vec![blocker.clone(); n],
                total: Revision(total),
                omitted: Revision(omitted),
            })
        };
        assert!(reply(0, 0, 0).validate().is_ok());
        assert!(reply(64, 70, 6).validate().is_ok());
        assert!(reply(65, 65, 0).validate().is_err());
        assert!(reply(64, 63, 0).validate().is_err());
        assert!(reply(64, 70, 5).validate().is_err());
        assert!(reply(0, u64::MAX, u64::MAX).validate().is_ok());
        assert!(reply(1, u64::MAX, u64::MAX).validate().is_err());
    }
    #[test]
    fn shell_blocker_wire_retains_confirmation_binding_and_rejects_extra_fields() {
        let query = serde_json::to_value(RestartQuery::ShellBlockers).unwrap();
        assert_eq!(query, serde_json::json!({"type": "shell_blockers"}));
        assert_eq!(
            serde_json::from_value::<RestartQuery>(query).unwrap(),
            RestartQuery::ShellBlockers
        );
        let original = blocker();
        let wire = serde_json::to_value(&original).unwrap();
        assert_eq!(
            serde_json::from_value::<ShellBlocker>(wire.clone()).unwrap(),
            original
        );
        let mut extra = wire.clone();
        extra["path"] = serde_json::json!("/not-a-wire-target");
        assert!(serde_json::from_value::<ShellBlocker>(extra).is_err());
        let mut invalid_id = wire.clone();
        invalid_id["binding"]["blocker_identity"] = serde_json::json!("x".repeat(129));
        assert!(serde_json::from_value::<ShellBlocker>(invalid_id).is_err());
        let mut missing = wire;
        missing["binding"]
            .as_object_mut()
            .unwrap()
            .remove("connection_epoch");
        assert!(serde_json::from_value::<ShellBlocker>(missing).is_err());
    }
    #[test]
    fn maximum_shell_projection_fits_the_total_wire_budget() {
        let mut b = blocker();
        // Escaping doubles the run ID's serialized size without violating its byte limit.
        b.run = crate::ids::RunId::new("\\".repeat(crate::limits::MAX_ID_BYTES)).unwrap();
        let maximum = AdminId::new("x".repeat(128)).unwrap();
        b.binding.restart_id = maximum.clone();
        b.binding.run_incarnation = maximum.clone();
        b.binding.blocker_identity = maximum;
        b.binding.core_epoch = InstanceEpoch(u64::MAX);
        b.binding.connection_epoch = InstanceEpoch(u64::MAX);
        b.binding.revision = Revision(u64::MAX);
        let reply = RestartReply::ShellBlockers(ShellBlockers {
            blockers: vec![b; MAX_ADMIN_ITEMS],
            total: Revision(u64::MAX),
            omitted: Revision(u64::MAX - MAX_ADMIN_ITEMS as u64),
        });
        reply.validate().unwrap();
        assert!(serde_json::to_vec(&reply).unwrap().len() <= MAX_ADMIN_REPLY_BYTES);
    }
}
