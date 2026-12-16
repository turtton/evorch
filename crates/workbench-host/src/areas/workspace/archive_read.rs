//! The file, not its asynchronous SQLite projection, owns archive state.
use super::*;

#[derive(Clone, Debug)]
pub struct SidebarArchiveReader(SidebarStore);

pub(crate) struct EffectiveThreadView {
    pub archived: bool,
    pub pinned: bool,
    pub reminders_held: bool,
    pub tree: workbench_protocol::views::ThreadTreeSummary,
}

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

    /// Read project identity and whether the thread's reminders are held, from the same sidebar
    /// observation. A thread holds its reminders when it is archived (family inheritance and the
    /// lane close overlay included) or when it is a lane whose close stands, whatever the kind of
    /// close: the same predicate the ledger applies to registration and delivery. Never infer
    /// eligibility from the SQLite archive mirror.
    pub(crate) fn reminder_thread(
        &self,
        db: &storage::Database,
        thread: &str,
    ) -> Option<(String, bool)> {
        let (project, archived, closed) = self.archive_thread(db, thread)?;
        Some((project, archived || closed))
    }

    /// The project and the effective archive flag of one thread, and whether the thread is a lane
    /// whose close stands. Idle compaction asks for the archive alone.
    fn archive_thread(&self, db: &storage::Database, thread: &str) -> Option<(String, bool, bool)> {
        let (sidebar, closed) = self.effective_sidebar(db, false).ok()?;
        let record = sidebar
            .threads
            .iter()
            .find(|t| t.id.to_string() == thread)?;
        if !sidebar.projects.iter().any(|p| p.id == record.project_id) {
            return None;
        }
        let states = sidebar.resolve_effective_states();
        let state = states.get(&record.id).filter(|s| s.is_resolved())?;
        Some((
            record.project_id.to_string(),
            state.archived,
            closed.contains(thread),
        ))
    }

    /// In one sidebar observation, read the list's flags and tree and the hold
    /// reported by `reminder_thread`. A closed lane in its grace can hold
    /// reminders without being archived.
    pub(crate) fn effective_thread_views(
        &self,
        db: &storage::Database,
    ) -> Result<BTreeMap<String, EffectiveThreadView>, String> {
        let (sidebar, closed) = self.effective_sidebar(db, true)?;
        let states = sidebar.resolve_effective_states();
        Ok(sidebar
            .threads
            .into_iter()
            .map(|record| {
                let id = record.id.to_string();
                let state = states.get(&record.id);
                let wire_thread = |id: &ThreadId| WireThread::new(id.to_string()).ok();
                let view = EffectiveThreadView {
                    archived: state.is_some_and(|state| state.archived),
                    pinned: state.is_some_and(|state| state.pinned),
                    reminders_held: state.is_some_and(|state| {
                        state.is_resolved() && (state.archived || closed.contains(&id))
                    }),
                    tree: workbench_protocol::views::ThreadTreeSummary {
                        family: state
                            .and_then(|s| s.family.as_ref().ok())
                            .and_then(wire_thread),
                        parent_thread: record.parent_thread_id.as_ref().and_then(wire_thread),
                        lineage: thread_lineage(&record),
                        root_run: record
                            .root_run_id
                            .as_deref()
                            .and_then(|id| workbench_protocol::ids::RunId::new(id).ok()),
                        active_root: record.active_root.as_deref().map(path_text),
                    },
                };
                (id, view)
            })
            .collect())
    }

    /// The sidebar with the lane close overlay applied, and the lane threads whose close stands.
    fn effective_sidebar(
        &self,
        db: &storage::Database,
        adopt_lanes: bool,
    ) -> Result<
        (
            workspace_state::SidebarState,
            std::collections::BTreeSet<String>,
        ),
        String,
    > {
        let mut document = self.0.read_unlocked().map_err(|e| e.to_string())?;
        let deleted = db.tombstones().map_err(|e| e.to_string())?;
        document.prune_threads(&|id| deleted.contains_thread(id));
        // The runtime can open a lane in the ledger before any query has saved a
        // sidebar entry. Resolve it like a detail read, but only in this copy.
        if adopt_lanes {
            let listed = document
                .sidebar
                .threads
                .iter()
                .map(|t| t.id.to_string())
                .collect();
            for (lane, thread) in db
                .unlisted_lane_threads_lenient(listed)
                .map_err(|e| e.to_string())?
                .value
            {
                Service::materialize_lane(&mut document.sidebar, &lane, thread.as_ref(), &|id| {
                    deleted.contains_thread(id)
                })?;
            }
        }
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
        let closed = projection
            .fence
            .closes
            .iter()
            .filter(|close| close.current_close_id.is_some())
            .map(|close| close.thread_id.clone())
            .collect();
        Ok((document.sidebar, closed))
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
        match self.archive_thread(db, thread) {
            Some((_, true, _)) => ThreadArchive::Archived,
            Some((_, false, _)) => ThreadArchive::Active,
            None => ThreadArchive::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_state::ProjectId;

    #[test]
    fn thread_views_adopt_a_ledger_lane_like_detail_without_saving_it() {
        use storage::lanes::{LaneBrief, LanePolicy, NewLane};

        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let writer = storage.handle();
        let root = dir.path().to_string_lossy().into_owned();
        writer
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "lead".into(),
                project_id: Some("p".into()),
                project_root: Some(root.clone()),
                ..Default::default()
            }])
            .unwrap();
        writer
            .create_lane(NewLane {
                lane_id: "lane-1".into(),
                thread_id: "lane-thread".into(),
                origin_thread_id: "lead".into(),
                origin_run_id: "lead-root".into(),
                creation_key: "open-1".into(),
                brief: LaneBrief {
                    objective: "Review the change".into(),
                    acceptance_criteria: vec!["The change was reviewed".into()],
                    inputs: vec![],
                    deliverables: vec![],
                    constraints: vec![],
                    verification_requirements: Default::default(),
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
                start_seed: "seed".into(),
                project_id: Some("p".into()),
                project_root: Some(root),
                title: Some("Review".into()),
                at_ns: 1,
            })
            .unwrap();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = SidebarDocument::default();
        let project = ProjectId::new("p");
        document
            .sidebar
            .add_project(project.clone(), "p", dir.path())
            .unwrap();
        document
            .sidebar
            .create_thread(ThreadId::new("lead"), project, "Lead")
            .unwrap();
        store.write(&store.lock().unwrap(), &document).unwrap();
        let area = WorkspaceArea::with_store(store.clone(), None, vec![], None, |_| false)
            .with_mirror(writer);

        let db = storage::Database::open(&config).unwrap();
        let lock = store.lock().unwrap();
        let views = area
            .archive_reader()
            .unwrap()
            .effective_thread_views(&db)
            .unwrap();
        let lane = &views["lane-thread"];
        assert_eq!(
            lane.tree.family.as_ref(),
            Some(&WireThread::new("lead").unwrap())
        );
        assert_eq!(lane.tree.family, views["lead"].tree.family);
        assert_eq!(
            store.read(&lock).unwrap(),
            document,
            "projection must not save the lane"
        );
        drop(lock);

        let detail = area
            .query(&WorkspaceQuery::GetThreadDetail(
                workbench_protocol::commands::ThreadTarget {
                    thread: WireThread::new("lane-thread").unwrap(),
                },
            ))
            .unwrap();
        let WorkspaceReply::ThreadDetail(detail) = detail else {
            panic!("{detail:?}")
        };
        assert_eq!(lane.tree.family, detail.family);
        assert_eq!(
            (lane.archived, lane.pinned),
            (detail.archived, detail.pinned)
        );
    }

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
    struct ClosedLanes {
        _dir: tempfile::TempDir,
        config: storage::StorageConfig,
        storage: storage::Storage,
        reader: SidebarArchiveReader,
    }

    /// A lead, an attached lane thread with a fork under it, and an open sibling lane; none is
    /// closed yet.
    fn closed_lanes() -> ClosedLanes {
        use storage::lanes::{LaneBrief, LanePolicy, NewLane};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let handle = storage.handle();
        handle
            .upsert_run_context(&storage::RunContextRecord {
                run_id: "run-1".into(),
                role: "Orchestrator".into(),
                name: "chat:Orchestrator:lead".into(),
                parent_run_id: None,
                config_json: "{}".into(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "Done".into(),
                restorable: true,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
        handle
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "lead".into(),
                project_id: Some("p1".into()),
                project_root: Some(root.to_string_lossy().into_owned()),
                root_run_id: Some("run-1".into()),
                chat_role: Some("Orchestrator".into()),
                ..Default::default()
            }])
            .unwrap();
        let store = SidebarStore::new(dir.path().join("sidebar.json"));
        let mut document = SidebarDocument::default();
        let project = ProjectId::new("p1");
        document
            .sidebar
            .add_project(project.clone(), "repo", &root)
            .unwrap();
        for (id, parent) in [
            ("lead", None),
            ("lane-thread", None),
            ("fork", Some("lane-thread")),
            ("open-thread", None),
        ] {
            let mut record = ThreadRecord::new(ThreadId::new(id), project.clone(), id);
            record.parent_thread_id = parent.map(ThreadId::new);
            document.sidebar.threads.push(record);
        }
        for (lane_id, thread) in [("lane", "lane-thread"), ("open", "open-thread")] {
            let lane = handle
                .create_lane(NewLane {
                    lane_id: lane_id.into(),
                    thread_id: thread.into(),
                    origin_thread_id: "lead".into(),
                    origin_run_id: "run-1".into(),
                    creation_key: lane_id.into(),
                    brief: LaneBrief {
                        verification_requirements: Default::default(),
                        objective: "implement".into(),
                        inputs: vec![],
                        deliverables: vec!["patch".into()],
                        acceptance_criteria: vec!["tests".into()],
                        constraints: vec![],
                        workspace: Default::default(),
                        report_policy: LanePolicy::Attached,
                    },
                    start_seed: "seed".into(),
                    project_id: None,
                    project_root: Some(root.to_string_lossy().into_owned()),
                    title: Some(lane_id.into()),
                    at_ns: 1,
                })
                .unwrap()
                .lane;
            document
                .sidebar
                .set_lane_link(
                    &ThreadId::new(thread),
                    workspace_state::LaneLink {
                        lane_id: lane.lane_id.clone(),
                        origin_thread_id: ThreadId::new("lead"),
                        lead_thread_id: Some(ThreadId::new("lead")),
                        policy: workspace_state::LanePolicy::Attached,
                        management_revision: lane.management_revision,
                        detached_since_management_revision: None,
                        close_archive: None,
                    },
                )
                .unwrap();
        }
        document.sidebar.refresh_derived();
        store.write(&store.lock().unwrap(), &document).unwrap();
        ClosedLanes {
            _dir: dir,
            config,
            storage,
            reader: SidebarArchiveReader(store),
        }
    }

    impl ClosedLanes {
        fn close(&self, lane: &str, at_ns: i64) {
            use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
            let handle = self.storage.handle();
            let context = handle.lane_close_context(lane.into()).unwrap();
            handle
                .close_lane(CloseLane {
                    closer: LaneCloser::Human {
                        surface: "web".into(),
                        client_id: None,
                    },
                    kind: LaneCloseKind::Discarded,
                    lane_id: lane.into(),
                    ready_seq: None,
                    expected_management_revision: context.management_revision,
                    expected_request_revision: context.request_revision,
                    note: "ending this lane".into(),
                    verification_id: None,
                    at_ns,
                })
                .unwrap();
        }

        fn db(&self) -> storage::Database {
            storage::Database::open(&self.config).unwrap()
        }

        fn held(&self, thread: &str) -> Option<bool> {
            self.reader
                .reminder_thread(&self.db(), thread)
                .map(|(_, held)| held)
        }

        fn clear(&self, lane: &str) {
            rusqlite::Connection::open(&self.config.db_path)
                .unwrap()
                .execute(
                    "UPDATE lanes SET brief_revision=brief_revision+1 WHERE lane_id=?1",
                    [lane],
                )
                .unwrap();
        }
    }

    // Given: a lane in its closed-lane grace, with a fork under it, and an open sibling lane
    // When: the reminders' hold and the effective archive are read, then the close is cleared
    // Then: the lane holds its reminders without being archived, its fork and the sibling do not,
    //       and clearing the close releases the hold
    #[test]
    fn a_lane_in_its_grace_holds_its_reminders_without_being_archived() {
        use runtime::idle_compaction::ThreadArchive;
        let w = closed_lanes();
        assert_eq!(w.held("lane-thread"), Some(false));

        w.close("lane", 30);

        assert_eq!(w.held("lane-thread"), Some(true));
        assert_eq!(
            w.held("fork"),
            Some(false),
            "a descendant waits for the archive"
        );
        assert_eq!(w.held("open-thread"), Some(false));
        assert_eq!(w.held("lead"), Some(false));
        assert_eq!(
            w.reader.effective(&w.db(), "lane-thread"),
            ThreadArchive::Active,
            "idle compaction sees no archive before the grace ends"
        );
        let bulk = w.reader.effective_thread_views(&w.db()).unwrap();
        assert!(bulk["lane-thread"].reminders_held);
        assert!(!bulk["lane-thread"].archived);
        assert!(!bulk["fork"].reminders_held);

        w.clear("lane");
        assert_eq!(w.held("lane-thread"), Some(false));
        w.storage.close();
    }

    // Given: a closed lane in its grace, then the sweep decides its archive
    // When: the hold and the effective archive are read
    // Then: the lane, its fork and no other thread are archived and hold their reminders
    #[test]
    fn a_decided_archive_reaches_the_lane_and_its_fork_only() {
        use runtime::idle_compaction::ThreadArchive;
        let w = closed_lanes();
        w.close("lane", 30);
        assert_eq!(
            w.storage
                .handle()
                .archive_due_lane_close(30, 31)
                .unwrap()
                .as_deref(),
            Some("lane")
        );

        assert_eq!(w.held("fork"), Some(true));
        assert_eq!(w.held("lane-thread"), Some(true));
        assert_eq!(
            w.reader.effective(&w.db(), "lane-thread"),
            ThreadArchive::Archived
        );
        assert_eq!(w.reader.effective(&w.db(), "fork"), ThreadArchive::Archived);
        assert_eq!(w.held("open-thread"), Some(false));
        assert_eq!(w.held("lead"), Some(false));
        w.storage.close();
    }

    // Given: a lane whose current close is a maintenance close (no grace start, never archives)
    // When: the hold is read
    // Then: the reminders are held, whatever the kind of close, and the lane is not archived
    #[test]
    fn a_maintenance_close_holds_reminders_but_never_archives() {
        use runtime::idle_compaction::ThreadArchive;
        let w = closed_lanes();
        let sql = rusqlite::Connection::open(&w.config.db_path).unwrap();
        sql.execute_batch(
            "INSERT INTO lane_closes(close_id,lane_id,kind,payload) VALUES ('maint','lane','discarded','{}');
             UPDATE lanes SET current_close_id='maint' WHERE lane_id='lane';",
        )
        .unwrap();

        assert_eq!(w.held("lane-thread"), Some(true));
        assert_eq!(
            w.reader.effective(&w.db(), "lane-thread"),
            ThreadArchive::Active
        );
        assert_eq!(
            w.storage
                .handle()
                .archive_due_lane_close(i64::MAX, 1)
                .unwrap(),
            None
        );
        w.storage.close();
    }
}
