//! A close's sidebar projection is repairable; its SQL pointer is authoritative.
use super::*;

impl WorkspaceArea {
    pub(crate) fn close_projection_source(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }

    pub(crate) fn project_pending_close(
        &self,
        db: &storage::Database,
        lane_id: &str,
        hint: bool,
    ) -> Result<usize, String> {
        self.inner
            .as_ref()
            .ok_or("workspace unavailable")?
            .project_pending_close(db, lane_id, hint)
    }

    /// Under the (already acquired) attachment lock, only an actual lane input
    /// may accept existing attachments through a close overlay. Family archive
    /// never gets that exception.
    pub(crate) fn check_uploaded_send(&self, thread: &str) -> Result<(), WorkbenchError> {
        let Some(service) = self.inner.as_ref() else {
            return Ok(());
        };
        let document = service.read()?;
        let id = ThreadId::new(thread);
        let family = document.sidebar.resolve_states();
        let rejected = family.get(&id).is_some_and(|state| state.archived)
            || (document
                .sidebar
                .resolve_effective_states()
                .get(&id)
                .is_some_and(|state| state.archived)
                && !document
                    .sidebar
                    .threads
                    .iter()
                    .any(|row| row.id == id && row.lane.is_some()));
        if rejected {
            return Err(WorkbenchError::new(
                ErrorCode::Conflict,
                "thread is archived; restore it before attaching files",
                RetryAdvice::SameRequest,
            ));
        }
        Ok(())
    }
}

impl Service {
    fn project_pending_close(
        &self,
        db: &storage::Database,
        lane_id: &str,
        hint_safe: bool,
    ) -> Result<usize, String> {
        let Some(writer) = &self.mirror else {
            return Ok(0);
        };
        let Some(close) = db.close_projection(lane_id).map_err(|e| e.to_string())? else {
            return Ok(0);
        };
        let deleted = (self.tombstones)()?;
        let lock = self.store.lock().map_err(|e| e.to_string())?;
        let mut document = self.store.read(&lock).map_err(|e| e.to_string())?;
        let before = document.clone();
        document.prune_threads(&*deleted);
        let sidebar = &mut document.sidebar;
        let root = ThreadId::new(&close.thread_id);
        if !sidebar.threads.iter().any(|thread| thread.id == root) {
            let Some(record) = db.lane(lane_id).map_err(|e| e.to_string())? else {
                return Ok(0);
            };
            let row = db.thread(&close.thread_id).map_err(|e| e.to_string())?;
            if !Self::materialize_lane(sidebar, &record, row.as_ref(), &*deleted)? {
                return Ok(0);
            }
        }
        let ids = sidebar.subtree(&root);
        let snapshot = writer
            .sidebar_projection_snapshot(ids.iter().map(ToString::to_string).collect())
            .map_err(|e| e.to_string())?;
        // A raced transaction is handled on another tick, never by retrying
        // under this lock. Only the owner can consume close pending.
        if !snapshot.fence.closes.contains(&close) {
            return Ok(0);
        }
        Self::apply_lane_links(sidebar, &snapshot)?;
        let ids: std::collections::BTreeSet<_> =
            ids.union(&sidebar.subtree(&root)).cloned().collect();
        let family = sidebar.resolve_states();
        if ids
            .iter()
            .any(|id| !family.get(id).is_some_and(|s| s.is_resolved()))
        {
            return Ok(0);
        }
        sidebar
            .settle_effective_archive_matching(
                &|id| {
                    snapshot
                        .revision_floors
                        .get(&id.to_string())
                        .map_or(0, |r| r.0)
                },
                |id| ids.contains(id),
            )
            .map_err(str::to_owned)?;
        if document != before {
            self.store
                .write(&lock, &document)
                .map_err(|e| e.to_string())?;
        }
        let upserts = Self::upserts_matching(&document, |id| ids.contains(id));
        writer
            .project_sidebar_close(upserts, snapshot.fence, lane_id.into())
            .map_err(|e| e.to_string())?;
        drop(lock);
        self.publish();
        let mut hints = 0;
        if hint_safe
            && close.archive_at_ns.is_some()
            && let Some(hint) = &self.scratch_hint
        {
            let states = document.sidebar.resolve_effective_states();
            for id in ids {
                if states.get(&id).is_some_and(|s| s.archived) {
                    hint(&id.to_string());
                    hints += 1;
                }
            }
        }
        // No wake here: the original input commit schedules the ordinary lane
        // outbox and startup/the delivery scan repair a missed notification.
        Ok(hints)
    }
}

/// Both cleanup paths call this after proving writer/binding authority. Sample
/// the writer before reading the current reason so a stale SQLite observation
/// cannot get a fresh generation after an intervening commit.
/// The final check relies on the core writer fence. Writes that bypass the
/// writer lease are outside the contract in `docs/storage-maintenance.md`.
pub(crate) fn observe_close_cleanup(
    sidebar: &workspace_state::SidebarState,
    id: &ThreadId,
    db: &storage::Database,
    writer: &storage::StorageHandle,
) -> Result<Option<storage::CloseCleanupObservation>, storage::StorageError> {
    let Some(path) = sidebar.resolved_lane_path(id) else {
        return Ok(None);
    };
    if !path.iter().any(|(_, link)| link.close_archive.is_some()) {
        return Ok(None);
    }
    let Some(observed) = writer.observe_close_cleanup() else {
        return Ok(None);
    };
    let lanes: Vec<_> = path.iter().map(|(_, link)| link.lane_id.as_str()).collect();
    let current = db.close_path_projection(&lanes, &id.to_string())?;
    let mut archived = false;
    for (thread, link) in path {
        let Some(current) = current.iter().find(|record| record.lane_id == link.lane_id) else {
            return Ok(None);
        };
        if current.thread_id != thread.to_string()
            || current.management_revision != link.management_revision
        {
            return Ok(None);
        }
        archived |= link.close_archive.as_ref().is_some_and(|reason| {
            current.current_close_id.as_ref() == Some(&reason.close_id)
                && current.archive_at_ns == Some(reason.at_ns)
        });
    }
    Ok(archived.then_some(observed))
}
