//! Recovery-only publication. Status is shared by several queries, so
//! admission also checks the exact command or query before dispatch.
use super::*;

pub(super) fn recovery_action(action: AdminAction) -> bool {
    matches!(
        action,
        AdminAction::Quarantine
            | AdminAction::Status
            | AdminAction::Discard
            | AdminAction::Release
            | AdminAction::Resume
    )
}

pub(super) fn recovery_intent(intent: &AdminIntent) -> bool {
    matches!(
        intent,
        AdminIntent::Quarantine(_) | AdminIntent::OwnedGraphs(_)
    )
}

pub(super) fn recovery_query(query: &AdminQuery) -> bool {
    matches!(
        query,
        AdminQuery::Quarantine(_) | AdminQuery::OwnedGraphs(_) | AdminQuery::OperationStatus { .. }
    )
}

pub(super) fn recovery_operation(operation: AuditOperation) -> bool {
    matches!(
        operation,
        AuditOperation::Discard | AuditOperation::Release | AuditOperation::Resume
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::lifecycle::{
        AdminId,
        owned_graphs::OwnedGraphsQuery,
        quarantine::QuarantineQuery,
        restart::{RequestCleanStop, RestartCommand, RestartRequest},
        update::UpdateQuery,
    };

    #[test]
    fn recovery_does_not_grant_restart_status_stop_update_or_receipts() {
        let op = AdminId::new("test-stop").unwrap();
        assert!(recovery_action(AdminAction::Status));
        assert!(recovery_query(&AdminQuery::Quarantine(
            QuarantineQuery::List
        )));
        assert!(recovery_query(&AdminQuery::OwnedGraphs(
            OwnedGraphsQuery::Undisposed
        )));
        assert!(recovery_query(&AdminQuery::OperationStatus {
            operation_id: op.clone()
        }));
        assert!(!recovery_query(&AdminQuery::Restart(RestartQuery::Status)));
        assert!(!recovery_query(&AdminQuery::Update(UpdateQuery::Targets)));
        assert!(!recovery_action(AdminAction::Request));
        assert!(!recovery_intent(&AdminIntent::Restart(
            RestartCommand::Request(RestartRequest::CleanStop(RequestCleanStop {
                expected_core_epoch: InstanceEpoch(1),
                operation_id: op,
                confirmed: true,
                observation: None
            }))
        )));
        for op in [
            AuditOperation::RestartRequest,
            AuditOperation::Cancel,
            AuditOperation::Interrupt,
        ] {
            assert!(!recovery_operation(op));
        }
        for op in [
            AuditOperation::Discard,
            AuditOperation::Release,
            AuditOperation::Resume,
        ] {
            assert!(recovery_operation(op));
        }
    }
}
