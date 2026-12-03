//! Producer-specific ingress and the shared scope-bound submission ingress.
use workbench_protocol::commands::{CommandDisposition, CommandReply, CommandResult};
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::namespaces::improvement::{
    ImprovementCommand, ImprovementQuery, ImprovementReply, ImprovementResult,
};
use workbench_protocol::queries::{Query, QueryReply};

use crate::{
    ingress::CommandHost,
    issue_submission::{IssueSubmission, VerifiedLocal},
    queries::error,
};

impl CommandHost {
    fn issue_submission(&self) -> Result<&IssueSubmission, WorkbenchError> {
        self.areas.improvement.issue_submission().ok_or_else(|| {
            error(
                ErrorCode::UnsupportedCapability,
                "issue submission is not available",
            )
        })
    }

    pub(in crate::ingress) fn improvement_command(
        &mut self,
        command: ImprovementCommand,
        verified: Option<VerifiedLocal>,
        restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        let submission = match command {
            ImprovementCommand::ReportImprovement(report) => {
                let root = self.project_root(&report.project)?;
                self.issue_submission()?
                    .report(report, root, verified, restart)?
            }
            ImprovementCommand::ConfirmIssueSubmission(confirm) => {
                self.project_root(&confirm.project)?;
                self.issue_submission()?
                    .confirm(confirm, verified, restart)?
            }
            ImprovementCommand::ResolveIssueSubmission(resolve) => {
                self.project_root(&resolve.project)?;
                self.issue_submission()?
                    .resolve(resolve, verified, restart)?
            }
            command => {
                let update = command.candidate_update().expect("candidate update");
                let root = self.project_root(update.project)?;
                let submitted = self.areas.improvement.submit(&command, root, restart)?;
                let mut reply = CommandReply::with_result(CommandResult::Improvement(
                    ImprovementResult::Operation(submitted.view),
                ));
                if submitted.already_applied {
                    reply.disposition = CommandDisposition::AlreadyApplied;
                }
                return Ok(reply);
            }
        };
        submission.validate()?;
        Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::Submission(submission),
        )))
    }

    pub(in crate::ingress) fn improvement_query(
        &self,
        _query: &Query,
        query: &ImprovementQuery,
        verified: Option<VerifiedLocal>,
    ) -> Result<QueryReply, WorkbenchError> {
        let improvement = &self.areas.improvement;
        Ok(QueryReply::Improvement(match query {
            ImprovementQuery::ListImprovement(list) => ImprovementReply::List(Box::new(
                improvement.list(self.project_root(&list.project)?, list)?,
            )),
            ImprovementQuery::GetImprovement(get) => {
                let outcome = improvement.get(self.project_root(&get.project)?, get)?;
                ImprovementReply::Detail(Box::new(outcome))
            }
            ImprovementQuery::GetImprovementOperation(target) => {
                ImprovementReply::Operation(improvement.operation(&target.operation_id)?)
            }
            ImprovementQuery::GetImprovementUpdate(target) => {
                ImprovementReply::Update(Box::new(improvement.update_of(&target.operation_id)?))
            }
            ImprovementQuery::GetIssueSubmission(get) => {
                self.project_root(&get.project)?;
                let view = self.issue_submission()?.status(get, verified)?;
                view.validate()?;
                ImprovementReply::Submission(view)
            }
        }))
    }

    /// Only the manual commands reserve new work; scoped status never starts a send.
    pub(in crate::ingress) fn improvement_command_access(
        _command: &ImprovementCommand,
    ) -> crate::bootstrap::restart::CommandAccess {
        crate::bootstrap::restart::CommandAccess::NewWork
    }
}
