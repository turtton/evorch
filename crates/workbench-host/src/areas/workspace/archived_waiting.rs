use super::*;
use crate::bootstrap::restart::HostCommandPermit;
use crate::lane::ThreadBinding;
use std::sync::{Mutex, Weak};
use storage::recovery::restart::ArchivedWaitingReceipt;

impl WorkspaceArea {
    pub(crate) fn connect_retained_delivery(&mut self, host: Weak<Mutex<crate::CommandHost>>) {
        self.delivery_host = Some(host);
    }

    pub(crate) fn deliver_retained_waiting(
        &self,
        family: FamilyIdentity,
        revision: Revision,
        permit: HostCommandPermit,
    ) {
        let (Some(host), Some(tasks), Some(archive), Some(runtime)) = (
            self.delivery_host.clone(),
            self.tasks.as_ref(),
            self.archive_reader(),
            self.inner.as_ref().and_then(|s| s.runtime.clone()),
        ) else {
            return;
        };
        if family.membership_epoch != 0 {
            return;
        }
        let key = family.key.as_str();
        let retained = runtime.retained_waiting_family_with_unobserved_children(key);
        if retained.is_empty() {
            return;
        }
        let sidebar = self.inner.as_ref().unwrap().store.path().to_owned();
        let scheduled = tasks.spawn_counted_tracked("unarchive-waiting", Some(permit), move |_| {
            async move {
                let Some(host) = host.upgrade() else { return Ok(()) };
                let result = (|| {
                    let _lease = archive.lock_waiting()?;
                    let db = runtime.open_storage_reader()
                        .ok_or("archive storage unavailable")?
                        .map_err(|e| e.to_string())?;
                    let states = archive.observe(&db)?;
                    drop(db);
                    for (run, receipt) in retained {
                        let thread = &receipt.thread.thread_id;
                        if let Err(reason) = deliver_one(
                            &host, &runtime, &sidebar, &states,
                            revision, run, &receipt,
                        ) {
                            tracing::warn!(%run, %thread, %reason, "unarchive held completion not delivered");
                        }
                    }
                    Ok::<(), String>(())
                })();
                if let Err(reason) = result {
                    tracing::warn!(%reason, "unarchive held completion not delivered");
                }
                Ok(())
            }
        });
        if let Err(error) = scheduled {
            tracing::warn!(?error, "unarchive held completion delivery not scheduled");
        }
    }
}

fn deliver_one(
    host: &Mutex<crate::CommandHost>,
    runtime: &AgentRuntime,
    sidebar: &Path,
    states: &BTreeMap<String, SidebarThreadArchive>,
    revision: Revision,
    run: runtime::RunId,
    receipt: &ArchivedWaitingReceipt,
) -> Result<(), String> {
    let thread = &receipt.thread.thread_id;
    let current = runtime
        .with_storage_reader(|db| db.waiting_thread_identity(thread, &receipt.thread.root_run_id))
        .map_err(|e| e.to_string())?
        .flatten()
        .filter(|(current, archived)| {
            !archived
                && receipt.thread.same_authority_scope(current)
                && current.archive_revision == revision.0
                && revision.0 > receipt.thread.archive_revision
                && states
                    .get(thread)
                    .is_some_and(|state| state.matches_waiting_thread(current, false))
        })
        .ok_or("unarchive Waiting authority changed")?
        .0;
    let project = crate::lane::current_thread_project(
        runtime,
        Some(sidebar),
        thread,
        Some(Path::new(&current.project_root)),
    )
    .map_err(|e| e.message)?
    .ok_or("unarchive project unavailable")?;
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
        {
            return Err("unarchive root binding was replaced".into());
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
    let authority = runtime::RunConfig {
        project_root: Some(project.clone()),
        memory: crate::lane::memory_boundary(runtime, memory.as_ref(), Some(&project)),
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    runtime
        .wake_retained_archived_waiting(run, authority)
        .map_err(|e| e.to_string())?;
    host.lock()
        .map_err(|_| "command host unavailable")?
        .service_mut()
        .complete_root_recovery(guard);
    Ok(())
}
