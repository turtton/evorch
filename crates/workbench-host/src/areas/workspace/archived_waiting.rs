use super::*;
use crate::bootstrap::restart::HostCommandPermit;
use crate::lane::ThreadBinding;
use std::sync::Mutex;
use storage::recovery::restart::ArchivedWaitingReceipt;

/// Bound to the accepted Workspace operation and retained until publication.
/// Core ingress runs it after releasing CommandHost and before replying.
pub struct ArchiveWaitingPublication {
    _permit: HostCommandPermit,
    runtime: AgentRuntime,
    archive: SidebarArchiveReader,
    sidebar: PathBuf,
    revision: Revision,
    retained: Vec<(runtime::RunId, ArchivedWaitingReceipt)>,
}

impl WorkspaceArea {
    pub(crate) fn prepare_retained_waiting(
        &self,
        family: FamilyIdentity,
        revision: Revision,
        permit: HostCommandPermit,
    ) -> Option<ArchiveWaitingPublication> {
        if family.membership_epoch != 0 {
            return None;
        }
        let service = self.inner.as_ref()?;
        let runtime = service.runtime.as_ref()?;
        let archive = self.archive_reader()?;
        let retained = runtime.retained_waiting_family(family.key.as_str());
        (!retained.is_empty()).then(|| ArchiveWaitingPublication {
            _permit: permit,
            runtime: runtime.clone(),
            archive,
            sidebar: service.store.path().to_owned(),
            revision,
            retained,
        })
    }
}

impl ArchiveWaitingPublication {
    pub fn run(self, host: &Mutex<crate::CommandHost>) {
        for (run, receipt) in &self.retained {
            if let Err(reason) = self.publish_one(host, *run, receipt) {
                let thread = &receipt.thread.thread_id;
                tracing::warn!(%run, %thread, %reason, "unarchive Waiting binding not published");
            }
        }
    }

    fn publish_one(
        &self,
        host: &Mutex<crate::CommandHost>,
        run: runtime::RunId,
        receipt: &ArchivedWaitingReceipt,
    ) -> Result<(), String> {
        let runtime = &self.runtime;
        let thread = &receipt.thread.thread_id;
        let project = PathBuf::from(&receipt.thread.project_root);
        let (memory, guard) = {
            let host = host.lock().map_err(|_| "command host unavailable")?;
            let service = host.service();
            let bindings = &service.bindings;
            if bindings
                .chat_runs
                .iter()
                .any(|(key, id)| key != thread && *id == run)
                || bindings.goal_runs.values().any(|id| *id == run)
                || bindings.goal_projects.contains_key(thread)
                || bindings.stopped_by_us.contains(thread)
            {
                return Err("unarchive root stopped or binding was replaced".into());
            }
            let guard = service.begin_root_recovery(vec![(
                thread.clone(),
                ThreadBinding {
                    root: run,
                    project_root: Some(project.clone()),
                    goal_project: None,
                },
            )])?;
            (service.memory_config().cloned(), guard)
        };
        let ledger = {
            // Never acquire CommandHost while holding the sidebar lease:
            // workspace writes take those locks in the opposite order.
            let _lease = self.archive.lock_waiting()?;
            let ledger = runtime
                .observe_archived_waiting_ledger()
                .ok_or("archive ledger is not settled")?;
            let db = runtime
                .open_storage_reader()
                .ok_or("archive storage unavailable")?
                .map_err(|e| e.to_string())?;
            let states = self.archive.observe(&db)?;
            let (current, _) = db
                .waiting_thread_identity(thread, &receipt.thread.root_run_id)
                .map_err(|e| e.to_string())?
                .filter(|(current, archived)| {
                    !archived
                        && receipt.thread.same_authority_scope(current)
                        && current.archive_revision == self.revision.0
                        && self.revision.0 > receipt.thread.archive_revision
                        && states
                            .get(thread)
                            .is_some_and(|state| state.matches_waiting_thread(current, false))
                })
                .ok_or("unarchive Waiting authority changed")?;
            drop(db);
            let current_project = crate::lane::current_thread_project(
                runtime,
                Some(&self.sidebar),
                thread,
                Some(Path::new(&current.project_root)),
            )
            .map_err(|e| e.message)?;
            if current_project.as_ref() != Some(&project) || !ledger.is_current() {
                return Err("unarchive project or archive ledger changed".into());
            }
            let authority = runtime::RunConfig {
                memory: crate::lane::memory_boundary(runtime, memory.as_ref(), Some(&project)),
                project_root: Some(project),
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            };
            runtime
                .wake_retained_archived_waiting(run, authority)
                .map_err(|e| e.to_string())?;
            ledger
        };
        let mut host = host.lock().map_err(|_| "command host unavailable")?;
        if !ledger.is_current()
            || !runtime.archived_waiting_publication_ready(run)
            || host.service().bindings.stopped_by_us.contains(thread)
        {
            return Err("unarchive Waiting authority changed before publication".into());
        }
        host.service_mut().complete_root_recovery(guard);
        Ok(())
    }
}
