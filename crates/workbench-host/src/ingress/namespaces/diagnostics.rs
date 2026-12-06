//! Diagnostics namespace adapter (read side, PR 13): the namespace names no
//! command; its queries read through the `diagnostics` area.
use workbench_protocol::commands::CommandReply;
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::WorkbenchError;
use workbench_protocol::namespaces::diagnostics::{
    DiagnosticsCommand, DiagnosticsQuery, DiagnosticsReply,
};
use workbench_protocol::queries::QueryReply;

use crate::ingress::CommandHost;

impl CommandHost {
    pub(in crate::ingress) fn diagnostics_command(
        &mut self,
        command: DiagnosticsCommand,
        _provenance: &Provenance,
        _restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        match command {}
    }

    pub(in crate::ingress) fn diagnostics_query(
        &self,
        query: &DiagnosticsQuery,
        context: Option<&workbench_authority::IngressContext>,
    ) -> Result<QueryReply, WorkbenchError> {
        let diagnostics = &self.areas.diagnostics;
        Ok(QueryReply::Diagnostics(match query {
            DiagnosticsQuery::ListSetupFailures(scope) => {
                DiagnosticsReply::SetupFailures(self.list_setup_failures(scope, context)?)
            }
            DiagnosticsQuery::GetSetupSummary(request) => {
                DiagnosticsReply::SetupSummary(self.get_setup_summary(request, context)?)
            }
            DiagnosticsQuery::GetUsageSummary(get) => {
                DiagnosticsReply::Usage(Box::new(diagnostics.usage(get)?))
            }
            DiagnosticsQuery::GetRunContext(get) => {
                DiagnosticsReply::Context(Box::new(diagnostics.context(get)?))
            }
            DiagnosticsQuery::GetContextMessage(get) => {
                DiagnosticsReply::ContextMessage(Box::new(diagnostics.context_message(get)?))
            }
            DiagnosticsQuery::GetContextPreview(get) => DiagnosticsReply::ContextPreview(Box::new(
                diagnostics.context_preview(get, self.preview_target(&get.spec)?)?,
            )),
            DiagnosticsQuery::GetContextSection(get) => DiagnosticsReply::ContextSection(Box::new(
                diagnostics.context_section(get, self.preview_target(&get.spec)?)?,
            )),
            DiagnosticsQuery::GetThreadUsage(get) => {
                DiagnosticsReply::ThreadUsage(Box::new(diagnostics.thread_usage(get)?))
            }
            DiagnosticsQuery::GetRunUsage(get) => {
                DiagnosticsReply::RunUsage(Box::new(diagnostics.run_usage(get)?))
            }
            DiagnosticsQuery::GetLiveUsage(get) => {
                DiagnosticsReply::LiveUsage(Box::new(diagnostics.live_usage(get)?))
            }
            DiagnosticsQuery::ListUsageRequests(get) => {
                DiagnosticsReply::UsageRequests(Box::new(diagnostics.usage_requests(get)?))
            }
            DiagnosticsQuery::GetUsageAnalysis(get) => {
                DiagnosticsReply::UsageAnalysis(Box::new(diagnostics.usage_analysis(get)?))
            }
            DiagnosticsQuery::GetProviderQuotas(_) => {
                DiagnosticsReply::ProviderQuotas(diagnostics.provider_quotas()?)
            }
            DiagnosticsQuery::GetDiagnosticsOperation(target) => {
                DiagnosticsReply::Operation(diagnostics.operation(&target.operation_id)?)
            }
        }))
    }
}

impl CommandHost {
    /// What a preview needs of its spec that only this host knows: the root of the project the
    /// spec names. A client never sends a path, and a project the core does not know is refused.
    fn preview_target(
        &self,
        spec: &workbench_protocol::namespaces::diagnostics::ContextPreviewSpec,
    ) -> Result<crate::areas::diagnostics::PreviewTarget, WorkbenchError> {
        let project_root = match spec.project.as_ref() {
            None => None,
            // The setup workspace is named, not prepared: looking at it creates nothing.
            Some(project) if project.as_str() == crate::setup::PROJECT => Some(
                self.service
                    .runtime()
                    .setup_workspace()
                    .map(std::path::Path::to_path_buf)
                    .ok_or_else(|| {
                        WorkbenchError::new(
                            workbench_protocol::errors::ErrorCode::NotFound,
                            "the setup workspace is not available",
                            workbench_protocol::errors::RetryAdvice::Never,
                        )
                    })?,
            ),
            Some(project) => Some(self.project_root(project)?),
        };
        Ok(crate::areas::diagnostics::PreviewTarget { project_root })
    }
}

impl CommandHost {
    /// How a planned restart treats this namespace's commands. The namespace has
    /// none yet, so this cannot be called; the PR that adds the first command
    /// writes the classification here (default: new work), not in the shared
    /// `restart.rs`.
    pub(in crate::ingress) fn diagnostics_command_access(
        command: &DiagnosticsCommand,
    ) -> crate::bootstrap::restart::CommandAccess {
        match *command {}
    }
}
