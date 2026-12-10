//! Producer-specific ingress and the shared scope-bound submission ingress.
use workbench_protocol::commands::{CommandDisposition, CommandReply, CommandResult};
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::ids::ProjectId;
use workbench_protocol::namespaces::improvement::files::DecideFileProposal;
use workbench_protocol::namespaces::improvement::submission::REPORT_SCOPE_ID;
use workbench_protocol::namespaces::improvement::{
    ImprovementCommand, ImprovementQuery, ImprovementReply, ImprovementResult,
};
use workbench_protocol::queries::{Query, QueryReply};

use crate::{
    ingress::CommandHost,
    issue_submission::{IssueSubmission, VerifiedLocal},
    queries::error,
};

fn is_setup_scope(project: &ProjectId) -> bool {
    project.as_str() == crate::setup::PROJECT
}

fn is_report_scope(project: &ProjectId) -> bool {
    project.as_str() == REPORT_SCOPE_ID
}

fn report_only() -> WorkbenchError {
    error(
        ErrorCode::PermissionDenied,
        "This operation is not available for a report you wrote",
    )
}

fn setup_only() -> WorkbenchError {
    error(
        ErrorCode::PermissionDenied,
        "This operation is not available for the Settings assistant",
    )
}

impl CommandHost {
    fn issue_submission(&self) -> Result<&IssueSubmission, WorkbenchError> {
        self.areas.improvement.issue_submission().ok_or_else(|| {
            error(
                ErrorCode::UnsupportedCapability,
                "issue submission is not available",
            )
        })
    }

    /// The reserved setup scope is addressed without a project root: asking for
    /// it must never create the setup workspace. An existing registration that
    /// contradicts the reserved root, or a host that cannot establish it, is refused.
    fn setup_scope_available(&self) -> Result<(), WorkbenchError> {
        let (Some(sidebar), Some(root)) = (
            &self.lane_sidebar_path,
            self.service.runtime().setup_workspace(),
        ) else {
            return Err(error(
                ErrorCode::UnsupportedCapability,
                "The Settings assistant's identity cannot be established on this host",
            ));
        };
        crate::setup::check_project(sidebar, root)
    }

    pub(in crate::ingress) fn improvement_command(
        &mut self,
        command: ImprovementCommand,
        verified: Option<VerifiedLocal>,
        restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        let submission = match command {
            ImprovementCommand::PrepareSetupIssue(prepare) => {
                self.setup_scope_available()?;
                let source = self.setup_handle();
                self.issue_submission()?
                    .prepare_only(prepare, verified, source, restart)?
            }
            ImprovementCommand::PrepareManualIssue(prepare) => {
                // No project root and no assistant workspace: only the person and the
                // summary they quote.
                let source = self.setup_handle();
                self.issue_submission()?
                    .prepare_manual(prepare, verified, source, restart)?
            }
            ImprovementCommand::ReportImprovement(report) => {
                if is_setup_scope(&report.project) {
                    return Err(setup_only());
                }
                if is_report_scope(&report.project) {
                    return Err(report_only());
                }
                let root = self.project_root(&report.project)?;
                self.issue_submission()?
                    .report(report, root, verified, restart)?
            }
            ImprovementCommand::ConfirmIssueSubmission(confirm) => {
                let setup = if is_setup_scope(&confirm.project) {
                    self.setup_scope_available()?;
                    Some(self.setup_handle())
                } else if is_report_scope(&confirm.project) {
                    None
                } else {
                    self.project_root(&confirm.project)?;
                    None
                };
                self.issue_submission()?
                    .confirm(confirm, verified, setup, restart)?
            }
            ImprovementCommand::ResolveIssueSubmission(resolve) => {
                if is_setup_scope(&resolve.project) {
                    return Err(setup_only());
                }
                if is_report_scope(&resolve.project) {
                    return Err(report_only());
                }
                self.project_root(&resolve.project)?;
                self.issue_submission()?
                    .resolve(resolve, verified, restart)?
            }
            ImprovementCommand::StartInstructionReview(start) => {
                self.require_local(verified.as_ref())?;
                if is_setup_scope(&start.project) {
                    return Err(setup_only());
                }
                if is_report_scope(&start.project) {
                    return Err(report_only());
                }
                let root = self.project_root(&start.project)?;
                let started = self
                    .areas
                    .improvement
                    .instruction_review()?
                    .start(&root, &start)?;
                return Ok(CommandReply::with_result(CommandResult::Improvement(
                    ImprovementResult::ReviewStart(started),
                )));
            }
            ImprovementCommand::ConfirmFileProposal(decide) => {
                self.require_local(verified.as_ref())?;
                return self.decide_file_proposal(decide, true);
            }
            ImprovementCommand::DismissFileProposal(decide) => {
                self.require_local(verified.as_ref())?;
                return self.decide_file_proposal(decide, false);
            }
            command => {
                let update = command.candidate_update().expect("candidate update");
                if is_setup_scope(update.project) {
                    return Err(setup_only());
                }
                if is_report_scope(update.project) {
                    return Err(report_only());
                }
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

    fn require_local(&self, verified: Option<&VerifiedLocal>) -> Result<(), WorkbenchError> {
        verified
            .filter(|actor| actor.is_live())
            .map(|_| ())
            .ok_or_else(|| {
                error(
                    ErrorCode::PermissionDenied,
                    "changing instruction files requires a verified local human",
                )
            })
    }

    fn decide_file_proposal(
        &self,
        decide: DecideFileProposal,
        confirm: bool,
    ) -> Result<CommandReply, WorkbenchError> {
        if is_setup_scope(&decide.project) {
            return Err(setup_only());
        }
        if is_report_scope(&decide.project) {
            return Err(report_only());
        }
        let root = self.project_root(&decide.project)?;
        let review = self.areas.improvement.instruction_review()?;
        let decided = if confirm {
            review.confirm(&root, &decide)?
        } else {
            review.dismiss(&root, &decide)?
        };
        decided.validate()?;
        Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::FileDecision(decided),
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
            ImprovementQuery::ListFileProposals(list) => {
                let list = improvement
                    .instruction_review()?
                    .list(&self.project_root(&list.project)?)?;
                list.validate()?;
                ImprovementReply::FileProposals(list)
            }
            ImprovementQuery::GetFileProposal(get) => {
                let detail = improvement
                    .instruction_review()?
                    .get(&self.project_root(&get.project)?, get)?;
                detail.validate()?;
                ImprovementReply::FileProposal(Box::new(detail))
            }
            ImprovementQuery::GetReviewJob(get) => {
                let status = improvement
                    .instruction_review()?
                    .job_status(&self.project_root(&get.project)?, get)?;
                ImprovementReply::ReviewJob(status)
            }
            ImprovementQuery::ListReviewTargets(list) => {
                let targets = improvement
                    .instruction_review()?
                    .targets(&self.project_root(&list.project)?);
                targets.validate()?;
                ImprovementReply::ReviewTargets(targets)
            }
            ImprovementQuery::GetIssueReporting(get) => {
                let status = self
                    .issue_submission()?
                    .reporting_status(get.check_gh, verified);
                status.validate()?;
                ImprovementReply::IssueReporting(status)
            }
            ImprovementQuery::GetIssueSubmission(get) => {
                let setup = if is_setup_scope(&get.project) {
                    self.setup_scope_available()?;
                    Some(self.setup_handle())
                } else if is_report_scope(&get.project) {
                    None
                } else {
                    self.project_root(&get.project)?;
                    None
                };
                let view = self.issue_submission()?.status(get, verified, setup)?;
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
