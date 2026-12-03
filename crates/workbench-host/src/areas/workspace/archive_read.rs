//! The file, not its asynchronous SQLite projection, owns archive state.
use super::*;

#[derive(Clone, Debug)]
pub struct SidebarArchiveReader(SidebarStore);

pub struct SidebarArchiveLease {
    pub(super) lock: workspace_state::SidebarLock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebarThreadArchive {
    Missing,
    Unresolved,
    Resolved {
        family: String,
        membership_epoch: u64,
        archived: bool,
        archive_revision: u64,
        project_id: String,
        project_root: Option<String>,
    },
}

impl SidebarThreadArchive {
    pub fn is_archived(&self) -> bool {
        matches!(self, Self::Resolved { archived: true, .. })
    }

    /// Require the settled relational projection to describe the authority
    /// read from the sidebar's resolved family, not just an archived bit.
    pub fn matches_waiting_thread(
        &self,
        thread: &storage::recovery::restart::ArchivedWaitingThread,
        currently_archived: bool,
    ) -> bool {
        matches!(self, Self::Resolved {
            family, membership_epoch: 0, archived, archive_revision,
            project_id, project_root: Some(project_root),
        } if archived == &currently_archived
            && thread.lineage.last() == Some(family)
            && &thread.archive_revision == archive_revision
            && &thread.project_id == project_id
            && &thread.project_root == project_root)
    }
}

impl WorkspaceArea {
    pub fn archive_reader(&self) -> Option<SidebarArchiveReader> {
        self.inner
            .as_ref()
            .map(|s| SidebarArchiveReader(s.store.clone()))
    }
}

impl SidebarArchiveReader {
    pub(crate) fn at_path(path: &std::path::Path) -> Self {
        Self(SidebarStore::new(path))
    }

    /// Read project identity and effective archive from the same sidebar
    /// observation. Never infer eligibility from the SQLite archive mirror.
    pub(crate) fn reminder_thread(
        &self,
        db: &storage::Database,
        thread: &str,
    ) -> Option<(String, bool)> {
        let sidebar = self.effective_sidebar(db).ok()?;
        let record = sidebar
            .threads
            .iter()
            .find(|t| t.id.to_string() == thread)?;
        if !sidebar.projects.iter().any(|p| p.id == record.project_id) {
            return None;
        }
        let states = sidebar.resolve_effective_states();
        let state = states.get(&record.id).filter(|s| s.is_resolved())?;
        Some((record.project_id.to_string(), state.archived))
    }

    /// The effective archive flag of every resolved thread, a lane close included,
    /// from one sidebar observation: the state `reminder_thread` reports, in bulk.
    pub(crate) fn effective_archived(
        &self,
        db: &storage::Database,
    ) -> Result<BTreeMap<String, bool>, String> {
        let sidebar = self.effective_sidebar(db)?;
        Ok(sidebar
            .resolve_effective_states()
            .into_iter()
            .filter(|(_, state)| state.is_resolved())
            .map(|(id, state)| (id.to_string(), state.archived))
            .collect())
    }

    fn effective_sidebar(
        &self,
        db: &storage::Database,
    ) -> Result<workspace_state::SidebarState, String> {
        let mut document = self.0.read_unlocked().map_err(|e| e.to_string())?;
        let deleted = db.tombstones().map_err(|e| e.to_string())?;
        document.prune_threads(&|id| deleted.contains_thread(id));
        let projection = db
            .sidebar_projection_snapshot(
                document
                    .sidebar
                    .threads
                    .iter()
                    .map(|t| t.id.to_string())
                    .collect(),
            )
            .map_err(|e| e.to_string())?;
        Service::apply_membership(&mut document.sidebar, &projection)?;
        Ok(document.sidebar)
    }

    /// Serialize a disposition of retained Waiting with archive/unarchive.
    /// Call outside CommandHost and never across an await.
    pub fn lock_waiting(&self) -> Result<SidebarArchiveLease, String> {
        self.try_lock_waiting().map_err(|e| e.to_string())
    }

    pub(super) fn try_lock_waiting(&self) -> Result<SidebarArchiveLease, StoreError> {
        self.0.lock().map(|lock| SidebarArchiveLease { lock })
    }

    /// A missing thread produces no entry, distinct from a thread with an
    /// unresolved family. The same normalization as `Service::read` is applied
    /// to a private copy, without its lock, repair save, or projection.
    pub fn observe(
        &self,
        db: &storage::Database,
    ) -> Result<BTreeMap<String, SidebarThreadArchive>, String> {
        let mut document = self.0.read_unlocked().map_err(|e| e.to_string())?;
        let deleted = db.tombstones().map_err(|e| e.to_string())?;
        document.prune_threads(&|id| deleted.contains_thread(id));
        let sidebar = &mut document.sidebar;
        let snapshot = db
            .sidebar_projection_snapshot(sidebar.threads.iter().map(|t| t.id.to_string()).collect())
            .map_err(|e| e.to_string())?;
        Service::apply_membership(sidebar, &snapshot)?;
        let states = sidebar.resolve_states();
        let epochs: BTreeMap<_, _> = sidebar
            .threads
            .iter()
            .filter_map(|thread| {
                let lane = thread
                    .lane
                    .as_ref()
                    .filter(|lane| !lane.policy.is_managed())?;
                Some((&thread.id, lane.detached_since_management_revision?))
            })
            .collect();
        let mut project_roots = BTreeMap::new();
        Ok(sidebar
            .threads
            .iter()
            .map(|thread| {
                let resolved = states
                    .get(&thread.id)
                    .filter(|s| s.is_resolved())
                    .and_then(|state| {
                        let family = state.family.as_ref().ok()?;
                        let project_root = project_roots
                            .entry(thread.project_id.clone())
                            .or_insert_with(|| {
                                sidebar
                                    .projects
                                    .iter()
                                    .find(|p| p.id == thread.project_id)
                                    .and_then(|p| p.repo_root.canonicalize().ok())
                                    .map(|root| path_text(&root))
                            })
                            .clone();
                        Some(SidebarThreadArchive::Resolved {
                            family: family.to_string(),
                            membership_epoch: epochs.get(family).copied().unwrap_or_default(),
                            archived: state.archived,
                            archive_revision: state.archive_revision,
                            project_id: thread.project_id.to_string(),
                            project_root,
                        })
                    })
                    .unwrap_or(SidebarThreadArchive::Unresolved);
                (thread.id.to_string(), resolved)
            })
            .collect())
    }
}

/// The runtime's view of the sidebar: whether a thread is archived (family inheritance
/// and lane closes included) and when that may have changed. It holds no strong
/// reference to the runtime, which owns it.
pub(super) struct HostArchive {
    reader: SidebarArchiveReader,
    runtime: runtime::WeakAgentRuntime,
    changes: Arc<tokio::sync::watch::Sender<u64>>,
}

impl HostArchive {
    pub(super) fn new(service: &Service, runtime: &AgentRuntime) -> Self {
        Self {
            reader: SidebarArchiveReader(service.store.clone()),
            runtime: runtime.downgrade(),
            changes: Arc::clone(&service.archive_changes),
        }
    }
}

impl runtime::idle_compaction::ThreadArchiveAuthority for HostArchive {
    fn state(&self, thread_id: &str) -> runtime::idle_compaction::ThreadArchive {
        use runtime::idle_compaction::ThreadArchive;
        let Some(runtime) = self.runtime.upgrade() else {
            return ThreadArchive::Unknown;
        };
        match runtime.with_storage_reader(|db| Ok(self.reader.effective(db, thread_id))) {
            Ok(Some(state)) => state,
            _ => ThreadArchive::Unknown,
        }
    }

    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

impl SidebarArchiveReader {
    /// The effective archive state of one thread: the file as `observe` normalizes it,
    /// with the lane close overlay applied. Anything that cannot be read or resolved is
    /// `Unknown`; a missing thread is never reported active.
    fn effective(
        &self,
        db: &storage::Database,
        thread: &str,
    ) -> runtime::idle_compaction::ThreadArchive {
        use runtime::idle_compaction::ThreadArchive;
        match self.reminder_thread(db, thread) {
            Some((_, true)) => ThreadArchive::Archived,
            Some((_, false)) => ThreadArchive::Active,
            None => ThreadArchive::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_state::ProjectId;

    #[test]
    fn archive_authority_read_matches_workspace_normalization_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let writer = storage.handle();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = SidebarDocument::default();
        let project = ProjectId::new("p");
        document
            .sidebar
            .add_project(project.clone(), "p", dir.path())
            .unwrap();
        let family = ThreadId::new("family");
        let mut orphan = ThreadRecord::new(ThreadId::new("unresolved"), project.clone(), "orphan");
        orphan.parent_thread_id = Some(ThreadId::new("no-parent"));
        document.sidebar.threads = vec![
            ThreadRecord::new(family.clone(), project.clone(), "family"),
            ThreadRecord::new(ThreadId::new("deleted"), project, "deleted"),
            orphan,
        ];
        document
            .sidebar
            .set_family_archived(&family, true, 7)
            .unwrap();
        store.write(&store.lock().unwrap(), &document).unwrap();
        writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "family".into(),
                archived: Some(false),
                archive_revision: 4,
                ..Default::default()
            }])
            .unwrap();
        rusqlite::Connection::open(&config.db_path).unwrap().execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES('deleted','deleted',1)",
            [],
        ).unwrap();
        let area =
            WorkspaceArea::with_store(store.clone(), None, vec![], None, |id| id == "deleted")
                .with_mirror(writer.clone());
        let db = storage::Database::open(&config).unwrap();
        let file = std::fs::read(store.path()).unwrap();
        let stamp = writer.observe_thread_ledger().unwrap();
        // A writer holds the file lock: read-only observation must not wait for it.
        let lock = store.lock().unwrap();
        let observed = area.archive_reader().unwrap().observe(&db).unwrap();
        drop(lock);
        assert_eq!(std::fs::read(store.path()).unwrap(), file);
        assert!(stamp.is_current());
        assert!(!db.thread("family").unwrap().unwrap().archived);
        assert!(!observed.contains_key("deleted"));
        assert!(!observed.contains_key("no-parent"));
        assert_eq!(observed["unresolved"], SidebarThreadArchive::Unresolved);
        let saved = area.inner.as_ref().unwrap().read().unwrap();
        let normal = &saved.sidebar.resolve_states()[&family];
        assert_eq!(
            observed["family"],
            SidebarThreadArchive::Resolved {
                family: family.to_string(),
                membership_epoch: 0,
                archived: normal.archived,
                archive_revision: normal.archive_revision,
                project_id: "p".into(),
                project_root: Some(path_text(&dir.path().canonicalize().unwrap())),
            }
        );
        assert!(normal.archived);
        assert_eq!(normal.archive_revision, 5);
    }

    // Given: the file archives a family while the asynchronous projection still says
    // active, a tombstoned thread, an unresolvable thread and one the file lacks
    // When: the effective archive state is read for each
    // Then: the file wins, and only a resolved unarchived thread is Active
    #[test]
    fn effective_archive_state_comes_from_the_file_and_never_defaults_to_active() {
        use runtime::idle_compaction::ThreadArchive;
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let writer = storage.handle();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = SidebarDocument::default();
        let project = ProjectId::new("p");
        document
            .sidebar
            .add_project(project.clone(), "p", dir.path())
            .unwrap();
        let archived = ThreadId::new("archived");
        let mut orphan = ThreadRecord::new(ThreadId::new("unresolved"), project.clone(), "orphan");
        orphan.parent_thread_id = Some(ThreadId::new("no-parent"));
        document.sidebar.threads = vec![
            ThreadRecord::new(archived.clone(), project.clone(), "archived"),
            ThreadRecord::new(ThreadId::new("active"), project.clone(), "active"),
            ThreadRecord::new(ThreadId::new("deleted"), project, "deleted"),
            orphan,
        ];
        document
            .sidebar
            .set_family_archived(&archived, true, 7)
            .unwrap();
        store.write(&store.lock().unwrap(), &document).unwrap();
        writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "archived".into(),
                archived: Some(false),
                archive_revision: 4,
                ..Default::default()
            }])
            .unwrap();
        rusqlite::Connection::open(&config.db_path).unwrap().execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES('deleted','deleted',1)",
            [],
        ).unwrap();
        let area =
            WorkspaceArea::with_store(store.clone(), None, vec![], None, |id| id == "deleted")
                .with_mirror(writer);
        let db = storage::Database::open(&config).unwrap();
        let reader = area.archive_reader().unwrap();

        // A holder of the sidebar lock does not delay the read.
        let lock = store.lock().unwrap();
        let state = |id: &str| reader.effective(&db, id);
        assert_eq!(state("archived"), ThreadArchive::Archived);
        assert_eq!(state("active"), ThreadArchive::Active);
        assert_eq!(state("deleted"), ThreadArchive::Unknown);
        assert_eq!(state("unresolved"), ThreadArchive::Unknown);
        assert_eq!(state("absent"), ThreadArchive::Unknown);
        drop(lock);
    }

    // Given: a service that announces its saves / When: one is published
    // Then: a subscriber made before it sees a change
    #[test]
    fn a_published_save_ticks_the_archive_changes() {
        let dir = tempfile::tempdir().unwrap();
        let area = WorkspaceArea::with_store(
            SidebarStore::new(dir.path().join("sidebar.json")),
            None,
            vec![],
            None,
            |_| false,
        );
        let service = area.inner.as_ref().unwrap();
        let changes = service.archive_changes.subscribe();
        assert!(!changes.has_changed().unwrap());

        service.publish();

        assert!(changes.has_changed().unwrap());
    }
}
