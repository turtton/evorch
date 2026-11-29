//! Optimistic sidebar snapshots for online confirmation. No writer waits here.
use super::*;
use runtime::thread_retention::gate::GateStamp;
use storage::thread_retention::{RetentionInput, online::OnlineClosure};

pub(crate) struct OnlineSnapshot {
    pub input: RetentionInput,
    pub before: Vec<(String, GateStamp)>,
    pub runtime: AgentRuntime,
    pub writer: storage::StorageHandle,
    pub scratch_hint: Option<ScratchHint>,
}
/// The workspace service's shared handle. Taking it does no I/O, so it is taken under the
/// host mutex; `snapshot` reads the ledger and the sidebar and may wait for the database
/// writer, so it runs after the mutex is released.
pub(crate) struct OnlineSource(Arc<Service>);
// `OnlineSource` must not borrow the host (nor hold its mutex guard): the callers release the
// host mutex before `snapshot`, and this fails to compile if the handle ever cannot outlive it.
const _: () = {
    const fn owned<T: 'static>() {}
    owned::<OnlineSource>();
};
impl WorkspaceArea {
    pub(crate) fn online_retention_source(&self) -> Result<OnlineSource, String> {
        self.inner
            .clone()
            .map(OnlineSource)
            .ok_or_else(|| "WorkspaceUnavailable".to_owned())
    }
}
impl OnlineSource {
    pub(crate) fn snapshot(
        &self,
        closure: Option<&OnlineClosure>,
        root: &Path,
        now_ns: i64,
    ) -> Result<OnlineSnapshot, String> {
        let service = &self.0;
        let runtime = service.runtime.as_ref().ok_or("RuntimeUnavailable")?;
        let writer = service.mirror.clone().ok_or("WriterUnavailable")?;
        let guard = runtime
            .tombstone_guard()
            .ok_or("TombstoneGuardUnavailable")?;
        // Capture BEFORE the file read, not after: an admission that saves a pin
        // between snapshot and stamps must not appear to be part of the snapshot.
        let before = closure
            .map(|c| {
                let mut scopes = vec![String::new()];
                scopes.extend(c.threads.iter().map(|id| format!("t:{id}")));
                scopes.extend(c.runs.iter().map(|id| format!("r:{id}")));
                scopes
                    .into_iter()
                    .map(|s| {
                        let v = runtime.retention_gate_stamp(&s);
                        (s, v)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let lock = service.store.lock().map_err(|_| "SidebarBusy")?;
        let mut document = service
            .store
            .read(&lock)
            .map_err(|_| "SidebarUnavailable")?;
        let old_count = document.sidebar.threads.len();
        if document
            .sidebar
            .threads
            .iter()
            .any(|t| guard.check_thread(&t.id.to_string()).is_err())
        {
            document.prune_threads(&|id| guard.check_thread(id).is_err());
        }
        if old_count != document.sidebar.threads.len() {
            service
                .store
                .write(&lock, &document)
                .map_err(|_| "SidebarCleanupPending")?;
            service.changes.fetch_add(1, Ordering::Relaxed);
            service
                .registered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id| guard.check_thread(id).is_ok());
        }
        // Same repair and save as a sidebar read: a lane only the ledger holds would
        // otherwise be a family member the saved file lacks (SidebarMemberMissing) until
        // some client happened to read the sidebar.
        let before_repair = document.clone();
        let snapshot = service
            .repair_membership(&mut document.sidebar)
            .map_err(|_| "LaneLedgerUnavailable")?;
        let repaired = document != before_repair;
        if repaired {
            service
                .store
                .write(&lock, &document)
                .map_err(|_| "SidebarRepairPending")?;
            service.changes.fetch_add(1, Ordering::Relaxed);
        }
        if repaired
            || service.needs_projection.load(Ordering::Relaxed)
            || snapshot.as_ref().is_some_and(|s| s.projection_pending)
        {
            service.project_saved(&lock, &mut document, snapshot);
        }
        let mut threads = sidebar_threads(&document.sidebar);
        if let Some(closure) = closure {
            threads.retain(|t| closure.threads.contains(&t.thread_id));
        }
        Ok(OnlineSnapshot {
            input: RetentionInput {
                threads,
                sidebar_path: service.store.path().to_string_lossy().into_owned(),
                ownership_root: root.to_string_lossy().into_owned(),
                now_ns,
            },
            before,
            runtime: runtime.clone(),
            writer,
            scratch_hint: service.scratch_hint.clone(),
        })
    }
}
