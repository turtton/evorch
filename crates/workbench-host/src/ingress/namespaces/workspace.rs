//! Workspace namespace adapter: listings and details of projects and threads are
//! read from the projection; everything the shared sidebar owns (trust, allowed
//! directories, families, renames) is done by `self.areas.workspace`.
use workbench_protocol::commands::CommandReply;
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::namespaces::{WorkspaceCommand, WorkspaceQuery};
use workbench_protocol::queries::{Query, QueryReply};

use crate::ingress::CommandHost;

mod skills;
mod thread_search;
pub use thread_search::ThreadSearchJob;

impl CommandHost {
    pub fn connect_retained_archive_delivery(
        &mut self,
        host: std::sync::Weak<std::sync::Mutex<Self>>,
    ) {
        self.areas.workspace.connect_retained_delivery(host);
    }

    pub(in crate::ingress) fn workspace_command(
        &mut self,
        command: WorkspaceCommand,
        provenance: &Provenance,
        restart: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<CommandReply, WorkbenchError> {
        let changes_projects = matches!(
            command,
            WorkspaceCommand::RegisterProject(_) | WorkspaceCommand::RenameProject(_)
        );
        let unarchive = match &command {
            WorkspaceCommand::SetFamilyArchived(request) if !request.archived => {
                Some(request.expected_family.clone())
            }
            _ => None,
        };
        let reply = self.areas.workspace.command(command, provenance)?;
        if let Some(family) = unarchive
            && let Some(workbench_protocol::commands::CommandResult::Workspace(
                workbench_protocol::namespaces::workspace::WorkspaceResult::Applied(applied),
            )) = reply.result.as_deref()
        {
            self.areas
                .workspace
                .deliver_retained_waiting(family, applied.revision, restart);
        }
        if changes_projects {
            // The sidebar is saved. The directory the commands resolve project
            // ids with, and the projection that lists them, follow it.
            self.sync_projects()?;
        }
        Ok(reply)
    }

    pub(in crate::ingress) fn workspace_query(
        &self,
        query: &Query,
        namespace_query: &WorkspaceQuery,
    ) -> Result<QueryReply, WorkbenchError> {
        match namespace_query {
            WorkspaceQuery::ListProjects(_)
            | WorkspaceQuery::ListThreads(_)
            | WorkspaceQuery::GetThread(_) => self.projection.query(query),
            WorkspaceQuery::GetProjectAccess(_)
            | WorkspaceQuery::ListFamilies(_)
            | WorkspaceQuery::GetThreadDetail(_)
            | WorkspaceQuery::GetRetention(_) => self
                .areas
                .workspace
                .query(namespace_query)
                .map(QueryReply::Workspace),
            WorkspaceQuery::ListSkills(target) => self.list_skills(target),
            // Reads storage, so it never runs under the host lock: the caller
            // takes `prepare_thread_search` and runs the job after releasing it.
            WorkspaceQuery::SearchThreads(_) => Err(WorkbenchError::new(
                ErrorCode::Internal,
                "thread search runs outside the host lock",
                RetryAdvice::Never,
            )),
        }
    }
}
