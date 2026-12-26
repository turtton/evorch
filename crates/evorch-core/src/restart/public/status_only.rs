//! The restart leaf on aarch64-darwin until the planned restart arrives (ADR 0054 step 5, owner
//! decision 5). It answers the management status (the core epoch that a stop, a graph release
//! and a resume read first) from the live coordinator, and refuses every planned-restart
//! inspection, commit, cancellation and query without entering the coordinator.
use super::RestartCoordinator;
use workbench_host::admin::*;
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::namespaces::lifecycle::{
    AdminId, AdminOutcome, LifecycleQuery, LifecycleReply,
    restart::{RestartManagementStatus, RestartQuery, RestartReply},
};
use workbench_protocol::wire::InstanceEpoch;

pub struct PublicRestartCoordinator {
    core: RestartCoordinator,
    epoch: InstanceEpoch,
}

impl PublicRestartCoordinator {
    pub fn new(core: RestartCoordinator, epoch: InstanceEpoch) -> Self {
        Self { core, epoch }
    }

    fn status_view(
        &self,
        connection: &VerifiedConnection,
        operation: Option<&AdminId>,
    ) -> Result<AdminView, AdminFailure> {
        if !connection.matches(connection.epoch()) {
            return Err(WorkbenchError::new(
                ErrorCode::Conflict,
                "restart binding changed",
                RetryAdvice::Never,
            ));
        }
        let snapshot = self.core.snapshot_for(operation);
        Ok(LifecycleReply::Restart(RestartReply::Status(Box::new(
            RestartManagementStatus {
                audit: Default::default(),
                core_epoch: self.epoch,
                status: snapshot.to_dto(),
                resolving: None,
                refusal: None,
                diagnostic: snapshot
                    .diagnostic
                    .as_ref()
                    .and_then(crate::restart::AttemptDiagnostic::to_dto),
            },
        ))))
    }
}

fn unsupported() -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::UnsupportedCapability,
        "a planned restart is not available on macOS yet; a clean stop is",
        RetryAdvice::Never,
    )
}

impl AdminFacade for PublicRestartCoordinator {
    fn inspect<'a>(
        &'a self,
        _: &'a AdminIntent,
        _: &'a VerifiedConnection,
    ) -> AdminIo<'a, AdminInspection> {
        Box::pin(async { Err(unsupported()) })
    }
    fn query<'a>(
        &'a self,
        query: &'a AdminQuery,
        connection: &'a VerifiedConnection,
    ) -> AdminIo<'a, AdminView> {
        Box::pin(async move {
            match query {
                LifecycleQuery::Restart(RestartQuery::Status) => self.status_view(connection, None),
                LifecycleQuery::Restart(RestartQuery::StatusFor { operation_id }) => {
                    self.status_view(connection, Some(operation_id))
                }
                _ => Err(unsupported()),
            }
        })
    }
    fn commit(
        &self,
        _: AdminIntent,
        _: AdminInspection,
        _: CommitAdmission,
        _: &VerifiedConnection,
    ) -> Result<AdminAccepted, AdminFailure> {
        Err(unsupported())
    }
    fn cancel(&self, _: &AdminIntent) -> Result<AdminOutcome, AdminFailure> {
        Err(unsupported())
    }
    fn status(&self, connection: &VerifiedConnection) -> Result<AdminView, AdminFailure> {
        self.status_view(connection, None)
    }
    fn status_for(
        &self,
        connection: &VerifiedConnection,
        operation: &AdminId,
    ) -> Result<AdminView, AdminFailure> {
        self.status_view(connection, Some(operation))
    }
}
