//! Saved forks are sidebar records. The DB mirror follows the one locked edit.
use super::*;
use workbench_protocol::commands::{CommandDisposition, ForkSeed};
use workbench_protocol::ids::RunId;
use workbench_protocol::views::BranchOrigin;
use workbench_protocol::wire::MessageCount;

pub(super) fn fork_origin(record: &ThreadRecord) -> Option<BranchOrigin> {
    let lineage = record.lineage.as_ref()?;
    let point = lineage.point.as_ref()?;
    if lineage.kind != LineageKind::Fork
        || point.context_len == 0
        || record.lane.is_some()
        || record.escalation_source_run_id.is_some()
    {
        return None;
    }
    Some(BranchOrigin {
        parent_thread: WireThread::new(record.parent_thread_id.as_ref()?.to_string()).ok()?,
        point: ForkSeed {
            source_run_id: RunId::new(&point.run_id).ok()?,
            context_len: MessageCount(point.context_len),
        },
    })
}

pub(crate) struct RecordedFork {
    pub(crate) project_id: workspace_state::ProjectId,
    pub(crate) origin: BranchOrigin,
    pub(crate) role: Option<ThreadChatRole>,
}

pub(crate) fn read_recorded_fork(
    store: &SidebarStore,
    thread: &str,
) -> Result<Option<RecordedFork>, StoreError> {
    // The sidebar is atomically replaced. No repair/write on this lookup:
    // sending may read a branch whose mirror has not been installed yet.
    let document = store.read_unlocked()?;
    let id = ThreadId::new(thread);
    Ok(document
        .sidebar
        .threads
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| {
            Some(RecordedFork {
                project_id: t.project_id.clone(),
                origin: fork_origin(t)?,
                role: t.chat_role,
            })
        }))
}

impl WorkspaceArea {
    pub(crate) fn recorded_fork(
        &self,
        thread: &WireThread,
    ) -> Result<Option<RecordedFork>, WorkbenchError> {
        let Some(service) = &self.inner else {
            return Ok(None);
        };
        read_recorded_fork(&service.store, thread.as_str()).map_err(|e| internal(&e.to_string()))
    }

    pub(crate) fn reserve_branch(
        &self,
        project: &WireProject,
        thread: &WireThread,
        origin: &BranchOrigin,
        role: ThreadChatRole,
    ) -> Result<CommandDisposition, WorkbenchError> {
        let service = self.inner.as_ref().ok_or_else(unwired)?;
        let runtime = service.runtime.as_ref().ok_or_else(unwired)?;
        if service.mirror.is_none() {
            return Err(unwired());
        }
        let lock = service.store.lock().map_err(|error| match error {
            StoreError::Busy => WorkbenchError::new(
                ErrorCode::Busy,
                "the shared sidebar is being saved; retry the branch request",
                RetryAdvice::SameRequest,
            ),
            error => internal(&error.to_string()),
        })?;
        let mut document = service
            .store
            .read(&lock)
            .map_err(|e| internal(&e.to_string()))?;
        let deleted = (service.tombstones)().map_err(|e| internal(&e))?;
        if deleted(thread.as_str()) || deleted(origin.parent_thread.as_str()) {
            return Err(not_found(
                "the source or destination conversation was deleted",
            ));
        }
        document.prune_threads(&*deleted);
        let project = workspace_state::ProjectId::new(project.as_str());
        let parent_id = ThreadId::new(origin.parent_thread.as_str());
        let parent = document
            .sidebar
            .threads
            .iter()
            .find(|t| t.id == parent_id && t.project_id == project && !t.superseded)
            .ok_or_else(|| not_found("the source conversation is not visible in this project"))?;
        if parent.lane.is_some() {
            return Err(WorkbenchError::new(
                ErrorCode::InvalidRequest,
                "cannot branch from a thread that belongs to a lane",
                RetryAdvice::Never,
            ));
        }
        let id = ThreadId::new(thread.as_str());
        let conflict = || {
            WorkbenchError::new(
                ErrorCode::Conflict,
                "the branch destination is already in use",
                RetryAdvice::AfterResync,
            )
        };
        if let Some(existing) = document.sidebar.threads.iter().find(|t| t.id == id) {
            return if existing.project_id == project
                && fork_origin(existing).as_ref() == Some(origin)
            {
                Ok(CommandDisposition::AlreadyApplied)
            } else {
                Err(conflict())
            };
        }
        if runtime
            .with_storage_reader(|db| db.thread(thread.as_str()))
            .map_err(|e| internal(&e.to_string()))?
            .ok_or_else(unwired)?
            .is_some()
        {
            return Err(conflict());
        }

        let suffix = " (fork)";
        let title_end = parent
            .title
            .floor_char_boundary(workbench_protocol::limits::MAX_TITLE_BYTES - suffix.len());
        let title = format!("{}{suffix}", &parent.title[..title_end]);
        let mut record = ThreadRecord::new(id.clone(), project, title);
        record.chat_role = Some(role);
        record.model_preference.clone_from(&parent.model_preference);
        // Made once from the source thread's own setting; the project's default is not consulted.
        record.sandbox_review = super::review::copy_of(parent);
        let copied_review = record.sandbox_review;
        record.parent_thread_id = Some(parent_id);
        record.lineage = Some(workspace_state::ThreadLineage {
            kind: LineageKind::Fork,
            point: Some(workspace_state::ForkPoint {
                run_id: origin.point.source_run_id.to_string(),
                context_len: origin.point.context_len.get(),
            }),
        });
        let dirs = parent.extra_read_dirs.clone();
        for path in &dirs {
            service.protected(path).map_err(|e| {
                WorkbenchError::new(
                    ErrorCode::InvalidRequest,
                    format!("invalid inherited read directory: {e:?}"),
                    RetryAdvice::Never,
                )
            })?;
        }
        document.sidebar.threads.push(record);
        document
            .sidebar
            .set_thread_extra_read_dirs(&id, &dirs)
            .map_err(|e| {
                WorkbenchError::new(ErrorCode::InvalidRequest, e.to_string(), RetryAdvice::Never)
            })?;
        let dirs = document
            .sidebar
            .threads
            .last()
            .expect("new branch")
            .extra_read_dirs
            .clone();
        document.sidebar.refresh_derived();
        let snapshot = service
            .repair_membership(&mut document.sidebar)
            .map_err(|e| internal(&e))?;
        service
            .store
            .write(&lock, &document)
            .map_err(|e| internal(&e.to_string()))?;
        service.project_saved(&lock, &mut document, snapshot);
        runtime.set_thread_read_only_directories(thread.as_str(), dirs);
        service.apply_review_live(&id, copied_review);
        drop(lock);
        service.publish();
        Ok(CommandDisposition::Accepted)
    }
}
