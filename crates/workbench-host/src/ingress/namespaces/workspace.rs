//! Workspace namespace adapter: listings and details of projects and threads are
//! read from the projection; everything the shared sidebar owns (trust, allowed
//! directories, families, renames) is done by `self.areas.workspace`.
use workbench_protocol::commands::CommandReply;
use workbench_protocol::envelope::Provenance;
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::namespaces::{WorkspaceCommand, WorkspaceQuery};
use workbench_protocol::queries::{Query, QueryReply};

use crate::areas::workspace::ArchiveWaitingPublication;
use crate::ingress::CommandHost;

mod skills;
mod thread_search;
pub use thread_search::ThreadSearchJob;

impl CommandHost {
    pub(in crate::ingress) fn workspace_command(
        &mut self,
        command: WorkspaceCommand,
        provenance: &Provenance,
        archive_waiting: Option<&mut Option<ArchiveWaitingPublication>>,
    ) -> Result<CommandReply, WorkbenchError> {
        let changes_projects = matches!(
            command,
            WorkspaceCommand::RegisterProject(_) | WorkspaceCommand::RenameProject(_)
        );
        let restoring = match &command {
            WorkspaceCommand::SetFamilyArchived(c) if !c.archived => Some(&c.expected_family),
            WorkspaceCommand::SetFamilyPinned(c) if c.pinned => Some(&c.expected_family),
            _ => None,
        };
        if archive_waiting.is_none()
            && let Some(family) = restoring
            && !self
                .service()
                .runtime()
                .retained_waiting_family(family.key.as_str())
                .is_empty()
        {
            return Err(crate::ingress::restart::busy());
        }
        let mut saved = None;
        let reply = self
            .areas
            .workspace
            .command_observing_save(command, provenance, &mut saved)?;
        if let Some(save) = saved {
            if save.archived {
                let roots = self
                    .service()
                    .runtime()
                    .retained_waiting_family(save.family.key.as_str());
                let service = self.service_mut();
                let mut removed = false;
                for (run, receipt) in roots {
                    let thread = &receipt.thread.thread_id;
                    service.invalidate_root_recovery(thread);
                    if service.bindings.chat_runs.get(thread) == Some(&run) {
                        service.bindings.chat_runs.remove(thread);
                        removed = true;
                    }
                }
                if removed {
                    service.publish_lane_bindings();
                }
            } else if let Some(archive_waiting) = archive_waiting {
                *archive_waiting = ArchiveWaitingPublication::prepare(self, &save);
            }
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
            | WorkspaceQuery::GetRetention(_)
            | WorkspaceQuery::GetNewThreadDefaults(_)
            | WorkspaceQuery::GetProjectLayout {} => self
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
