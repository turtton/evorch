//! The closed-lane archive grace through the real owner tick. Every tick receives its `now`; no
//! test waits on a clock. A lane is closed at an injected time, and `tick(now)` decides what is due.
use crate::common;
use std::sync::{Arc, Mutex};
use storage::WriterLeases;
use storage::lane_control::{CloseLane, LaneCloseKind, LaneCloser};
use storage::lanes::{LaneBrief, LanePolicy, NewLane};
use storage::thread_retention::ExclusiveFixtureStorage;
use storage::thread_retention::{AutoArchiveAuthority, AutoArchivePolicy};
use storage::{Database, StorageConfig, StorageHandle};
use workbench_host::thread_retention::{AutoArchiveCoordinator, RetentionReport};
use workbench_host::{
    CommandHost,
    areas::{Areas, workspace::WorkspaceArea},
    commands::CommandService,
};
use workspace_state::{ProjectId, SidebarDocument, SidebarStore, ThreadId, ThreadRecord};

const HOUR: i64 = 3_600_000_000_000;
const DAY: i64 = 24 * HOUR;
/// The close time of most tests, away from zero so earlier instants exist.
const T: i64 = 10 * DAY;

struct World {
    dir: tempfile::TempDir,
    config: StorageConfig,
    store: SidebarStore,
    root: std::path::PathBuf,
    rt: tokio::runtime::Runtime,
    scratch_hints: Arc<Mutex<Vec<String>>>,
    /// Runs once, right after the scratch hint of the next cleanup that reaches it.
    on_hint: OnHint,
}

type OnHint = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("events.db"),
            ..Default::default()
        };
        Database::open(&config).unwrap();
        Self {
            store: SidebarStore::new(dir.path().join("sidebar.json")),
            dir,
            config,
            root,
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            scratch_hints: Default::default(),
            on_hint: Default::default(),
        }
    }

    fn leases(&self) -> WriterLeases {
        WriterLeases::acquire(
            &self.config.db_path,
            self.dir.path(),
            std::time::Duration::ZERO,
        )
        .unwrap()
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }

    fn db(&self) -> Database {
        Database::open(&self.config).unwrap()
    }

    /// `closed_lane_days` is the sweep's grace; the family archive is off.
    fn coordinator(&self, closed_lane_days: u32) -> AutoArchiveCoordinator {
        AutoArchiveCoordinator::new(
            self.config.clone(),
            self.dir.path().into(),
            AutoArchivePolicy { after_days: 0 },
        )
        .with_closed_lane_archive_policy(closed_lane_days)
    }

    fn archived_in_db(&self, thread: &str) -> bool {
        self.db()
            .thread(thread)
            .unwrap()
            .is_some_and(|row| row.archived)
    }

    fn decided(&self, lane: &str) -> Option<i64> {
        self.sql()
            .query_row(
                "SELECT close_archived_at_ns FROM lanes WHERE lane_id=?1",
                [lane],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn pending(&self) -> Option<String> {
        self.db().pending_close_projection_after(None).unwrap()
    }
}

/// One process of the core: the leases, the writer, the host and the owner's coordinator.
struct Core<'a> {
    w: &'a World,
    coordinator: AutoArchiveCoordinator,
    host: Arc<Mutex<CommandHost>>,
    storage: ExclusiveFixtureStorage<'a>,
    leases: &'a WriterLeases,
}

impl<'a> Core<'a> {
    fn open(w: &'a World, leases: &'a WriterLeases, closed_lane_days: u32) -> Self {
        Self::open_with(
            w,
            leases,
            closed_lane_days,
            workbench_host::archive_grace::ArchiveGrace::immediate(),
        )
    }

    fn open_with(
        w: &'a World,
        leases: &'a WriterLeases,
        closed_lane_days: u32,
        grace: workbench_host::archive_grace::ArchiveGrace,
    ) -> Self {
        let storage =
            ExclusiveFixtureStorage::open(w.config.clone(), w.dir.path(), leases).unwrap();
        let handle = storage.handle();
        let runtime = common::runtime()
            .with_run_store(runtime::RunStore::open(&w.config, handle.clone()).unwrap());
        runtime
            .set_tombstone_guard(runtime::thread_retention::TombstoneGuard::new(
                storage::thread_retention::TombstoneSet::default(),
            ))
            .unwrap();
        let attachments =
            sandbox::attachments::AttachmentRoot::at(w.dir.path().join("attachments"));
        runtime.set_thread_scratch(Arc::new(
            runtime::scratch::ThreadScratch::at(w.dir.path().join("scratch"))
                .with_fixture_attachments(attachments),
        ));
        let area = WorkspaceArea::with_store(
            SidebarStore::new(w.store.path()),
            Some(runtime.clone()),
            vec![],
            None,
            |_| false,
        )
        .with_mirror(handle)
        .with_archive_grace(grace)
        .with_scratch_hint({
            let seen = w.scratch_hints.clone();
            let on_hint = w.on_hint.clone();
            Arc::new(move |id| {
                seen.lock().unwrap().push(id.into());
                let hook = on_hint.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook();
                }
            })
        });
        let host = Arc::new(Mutex::new(
            CommandHost::new(CommandService::new(runtime, w.rt.handle().clone())).with_areas(
                Areas {
                    workspace: area,
                    ..Default::default()
                },
            ),
        ));
        Self {
            w,
            coordinator: w.coordinator(closed_lane_days),
            host,
            storage,
            leases,
        }
    }

    fn handle(&self) -> StorageHandle {
        self.storage.handle()
    }

    /// A tick whose failures the caller inspects (a binding mismatch is reported as one).
    fn coordinator_tick_allowing_failures(&mut self, now: i64) -> RetentionReport {
        let authority: AutoArchiveAuthority<'_> = self.leases.authority().unwrap();
        self.coordinator.tick(&self.host, Some(&authority), now)
    }

    fn tick(&mut self, now: i64) -> RetentionReport {
        let authority: AutoArchiveAuthority<'_> = self.leases.authority().unwrap();
        let report = self.coordinator.tick(&self.host, Some(&authority), now);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        report
    }

    /// The lead with its run, and one started lane per `(lane, thread, parent)`; a parent is the
    /// thread a lane's thread forks from in the sidebar. Plain threads `forks` hang under a lane
    /// thread.
    fn seed(&self, lanes: &[(&str, &str)], forks: &[(&str, &str)]) {
        let handle = self.handle();
        let root = self.w.root.to_string_lossy().into_owned();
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
                project_root: Some(root.clone()),
                root_run_id: Some("run-1".into()),
                chat_role: Some("Orchestrator".into()),
                ..Default::default()
            }])
            .unwrap();
        let mut document = SidebarDocument::default();
        let project = ProjectId::new("p1");
        document
            .sidebar
            .add_project(project.clone(), "repo", &self.w.root)
            .unwrap();
        let mut push = |id: &str, parent: Option<&str>| {
            let mut record = ThreadRecord::new(ThreadId::new(id), project.clone(), id);
            record.parent_thread_id = parent.map(ThreadId::new);
            document.sidebar.threads.push(record);
        };
        push("lead", None);
        for (_, thread) in lanes {
            push(thread, None);
        }
        for (thread, parent) in forks {
            push(thread, Some(parent));
        }
        let mut links = Vec::new();
        for (lane_id, thread) in lanes {
            let lane = handle
                .create_lane(NewLane {
                    lane_id: (*lane_id).into(),
                    thread_id: (*thread).into(),
                    origin_thread_id: "lead".into(),
                    origin_run_id: "run-1".into(),
                    creation_key: (*lane_id).into(),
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
                    project_root: Some(root.clone()),
                    title: Some((*lane_id).into()),
                    at_ns: 1,
                })
                .unwrap()
                .lane;
            handle
                .start_lane_run(lane_id, 0, &format!("{lane_id}-run"), 2)
                .unwrap();
            links.push((*thread, lane));
        }
        for (thread, lane) in links {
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
        self.w
            .store
            .write(&self.w.store.lock().unwrap(), &document)
            .unwrap();
    }

    /// A human close of the lane at `at_ns` (an explicit close).
    fn close(&self, lane: &str, at_ns: i64) {
        let handle = self.handle();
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

    /// A real input to the lane's brief, which clears a standing close.
    fn revise_brief(&self, lane: &str, at_ns: i64) {
        let record = self.w.db().lane(lane).unwrap().unwrap();
        let mut brief = record.brief.clone();
        brief.objective = format!("revised at {at_ns}");
        self.handle()
            .revise_lane_brief(lane, record.management_revision, brief, at_ns)
            .unwrap();
    }
}

fn sidebar_archived(w: &World, thread: &str) -> bool {
    let document = w.store.read_unlocked().unwrap();
    document
        .sidebar
        .resolve_effective_states()
        .get(&ThreadId::new(thread))
        .is_some_and(|state| state.archived)
}

// Given: a lane closed at T with a one-day grace
// When: the owner ticks 12 hours after, and again after a restart (new storage, host and coordinator)
//       a day after the close
// Then: nothing is decided within the grace, and the restarted owner decides the archive and
//       projects it into the sidebar and the threads table
#[test]
fn a_restart_during_the_grace_still_archives_the_lane_when_it_ends() {
    let w = World::new();
    {
        let leases = w.leases();
        let mut core = Core::open(&w, &leases, 1);
        core.seed(&[("lane", "lane-thread")], &[]);
        core.close("lane", T);
        let early = core.tick(T + 12 * HOUR);
        assert_eq!(early.closed_lane_archives, 0, "{early:?}");
        assert_eq!(w.decided("lane"), None);
        assert!(!w.archived_in_db("lane-thread"));
    }
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    let due = core.tick(T + DAY);
    assert_eq!(due.closed_lane_archives, 1, "{due:?}");
    assert_eq!(w.decided("lane"), Some(T + DAY));
    assert_eq!(w.pending(), None, "the same tick projects it");
    assert!(w.archived_in_db("lane-thread"));
    assert!(sidebar_archived(&w, "lane-thread"));
    assert!(!sidebar_archived(&w, "lead"));
}

// Given: a one-day grace
// When: the tick is one nanosecond before the end, and exactly at it
// Then: the lane is not due before, and due at the end
#[test]
fn the_grace_ends_exactly_one_day_after_the_close() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    assert_eq!(core.tick(T + DAY - 1).closed_lane_archives, 0);
    assert_eq!(core.tick(T + DAY).closed_lane_archives, 1);
}

// Given: a closed lane whose grace ended days ago and nothing ran since
// When: the first Bound tick comes
// Then: the archive is decided at that tick's time, not at the end of the grace
#[test]
fn an_overdue_lane_is_archived_at_the_first_tick() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    let report = core.tick(T + 5 * DAY);
    assert_eq!(report.closed_lane_archives, 1);
    assert_eq!(w.decided("lane"), Some(T + 5 * DAY));
}

// Given: the setting is off
// When: a lane has been closed for three days, then the setting is turned on and the core restarts
// Then: nothing is done while it is off (not even a probe's writer work), and the overdue lane is
//       decided once it is on
#[test]
fn turning_the_setting_on_archives_lanes_closed_while_it_was_off() {
    let w = World::new();
    {
        let leases = w.leases();
        let mut core = Core::open(&w, &leases, 0);
        core.seed(&[("lane", "lane-thread")], &[]);
        core.close("lane", T);
        let report = core.tick(T + 3 * DAY);
        assert_eq!(report.closed_lane_archives, 0);
        assert_eq!(w.decided("lane"), None);
        assert!(!w.archived_in_db("lane-thread"));
    }
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    assert_eq!(core.tick(T + 3 * DAY).closed_lane_archives, 1);
    assert!(w.archived_in_db("lane-thread"));
}

// Given: a lane closed at T, cleared at T+12h by a real brief revision and closed again at T+19h
// When: the owner ticks at T+29h (the first close would be due) and at T+43h
// Then: the second close has its own grace: it is not due at T+29h and is decided at T+43h
#[test]
fn a_reclose_starts_a_new_grace() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    core.revise_brief("lane", T + 12 * HOUR);
    assert_eq!(
        w.sql()
            .query_row::<Option<i64>, _, _>(
                "SELECT explicit_close_at_ns FROM lanes WHERE lane_id='lane'",
                [],
                |r| r.get(0)
            )
            .unwrap(),
        None
    );
    let second = T + 19 * HOUR;
    core.close("lane", second);

    assert_eq!(core.tick(T + DAY + 5 * HOUR).closed_lane_archives, 0);
    assert_eq!(w.decided("lane"), None);
    assert_eq!(core.tick(T + DAY + 19 * HOUR).closed_lane_archives, 1);
}

// Given: three lanes closed together, all due
// When: Bound ticks run one after another
// Then: each tick decides exactly one lane, in lane id order, and after three ticks all are decided
#[test]
fn each_tick_decides_one_due_lane_in_order() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(&[("l3", "t3"), ("l1", "t1"), ("l2", "t2")], &[]);
    for lane in ["l1", "l2", "l3"] {
        core.close(lane, T);
    }
    let mut seen = Vec::new();
    for tick in 1..=3 {
        let report = core.tick(T + 2 * DAY + tick);
        assert_eq!(report.closed_lane_archives, 1, "tick {tick}: {report:?}");
        let decided: Vec<_> = ["l1", "l2", "l3"]
            .into_iter()
            .filter(|lane| w.decided(lane).is_some())
            .collect();
        assert_eq!(
            decided.len(),
            tick as usize,
            "exactly one new lane per tick"
        );
        seen.push(decided.last().copied().unwrap());
    }
    assert_eq!(seen, ["l1", "l2", "l3"]);
    assert_eq!(core.tick(T + 3 * DAY).closed_lane_archives, 0);
}

// Given: decided archives of l1 and l3 whose projection is still pending, with the owner's cursor
//        just after l2 (it projected l2 first), and no lane left to decide
// When: Bound ticks continue
// Then: within P+1 = 3 ticks every pending lane is projected: the pending flags are gone, the
//       threads are archived in the table and in the sidebar, and no tick decides anything new
#[test]
fn a_pending_projection_finishes_within_the_pending_count_plus_one_ticks() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(&[("l1", "t1"), ("l2", "t2"), ("l3", "t3")], &[]);
    core.close("l2", T);
    core.close("l1", T + HOUR);
    core.close("l3", T + HOUR);
    // Only l2's grace is over: the owner decides and projects it, which puts its cursor at l2.
    let first = core.tick(T + DAY);
    assert_eq!(first.closed_lane_archives, 1);
    assert_eq!(w.pending(), None);
    assert!(w.archived_in_db("t2"));
    // The other two are decided from outside the owner, so that nothing new is decided by it.
    for n in 0..2 {
        assert!(
            core.handle()
                .archive_due_lane_close(i64::MAX, T + DAY + n)
                .unwrap()
                .is_some()
        );
    }
    assert!(w.pending().is_some());

    for tick in 1..=3 {
        let report = core.tick(T + DAY + 10 + tick);
        assert_eq!(
            report.closed_lane_archives, 0,
            "no new decision: {report:?}"
        );
    }
    assert_eq!(w.pending(), None);
    for thread in ["t1", "t2", "t3"] {
        assert!(w.archived_in_db(thread), "{thread}");
        assert!(sidebar_archived(&w, thread), "{thread}");
    }
}

// Given: a lead, a closed lane A with a fork F, and an open sibling lane B
// When: A's grace ends
// Then: only A and F are archived; the lead and B are not
#[test]
fn only_the_closed_lane_and_its_descendants_are_archived() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(
        &[("a", "a-thread"), ("b", "b-thread")],
        &[("fork", "a-thread")],
    );
    core.close("a", T);
    assert_eq!(core.tick(T + DAY).closed_lane_archives, 1);
    for (thread, archived) in [
        ("a-thread", true),
        ("fork", true),
        ("lead", false),
        ("b-thread", false),
    ] {
        assert_eq!(
            sidebar_archived(&w, thread),
            archived,
            "{thread} in the sidebar"
        );
    }
    assert!(w.archived_in_db("a-thread"));
    assert!(!w.archived_in_db("b-thread"));
    assert!(!w.archived_in_db("lead"));
}

// Given: a lane whose archive is decided at D, with a one-day temporary file grace
// When: the owner ticks 12 hours and one day after D
// Then: the cleanup scan gives no scratch hint within the grace (the decision's time, not the
//       close's, starts it) and gives one once it ended
#[test]
fn the_temporary_file_grace_counts_from_the_decision() {
    let w = World::new();
    let leases = w.leases();
    let grace = workbench_host::archive_grace::ArchiveGrace::new(1)
        .with_clock(|| panic!("the tick's own time decides the cleanup"));
    let mut core = Core::open_with(&w, &leases, 1, grace);
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    let d = T + 3 * DAY;
    assert_eq!(core.tick(d).closed_lane_archives, 1);
    let scan = |core: &mut Core<'_>, now: i64| -> usize {
        (0..4).map(|_| core.tick(now).scratch_hints).sum()
    };
    assert_eq!(
        scan(&mut core, d + 12 * HOUR),
        0,
        "within the grace of the decision"
    );
    assert_eq!(scan(&mut core, d + DAY - 1), 0);
    assert!(
        scan(&mut core, d + DAY) >= 1,
        "the grace of the decision ended"
    );
}

// Given: two coordinators, one for the family archive and one for the closed lane
// When: the family archive is off and the lane's setting is on, and the other way round
// Then: the lane sweep depends only on its own setting
#[test]
fn the_closed_lane_sweep_is_independent_of_the_family_setting() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 0);
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    // Family archive off (after_days 0), lane sweep off: nothing happens.
    assert_eq!(core.tick(T + 3 * DAY).closed_lane_archives, 0);
    // Family archive on (7 days), lane sweep off: the lane is still not archived by its close.
    let mut family_only = AutoArchiveCoordinator::new(
        w.config.clone(),
        w.dir.path().into(),
        AutoArchivePolicy { after_days: 7 },
    );
    let authority = core.leases.authority().unwrap();
    let report = family_only.tick(&core.host, Some(&authority), T + 3 * DAY);
    assert_eq!(report.closed_lane_archives, 0);
    assert_eq!(w.decided("lane"), None);
    // Lane sweep on, family archive off: the lane is archived.
    let mut lane_only = w.coordinator(1);
    let report = lane_only.tick(&core.host, Some(&authority), T + 3 * DAY);
    assert_eq!(report.closed_lane_archives, 1);
    assert!(w.decided("lane").is_some());
}

// Given: a closed lane that is due and an ownership root bound to another database
// When: the owner ticks, and ticks again once the root no longer names another database
// Then: the first tick holds with BindingMismatch and decides nothing; the next decides the archive
#[test]
fn a_binding_mismatch_decides_nothing_until_the_root_is_bound() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    let binding = w.dir.path().join(".evorch-retention-binding.json");
    std::fs::write(
        &binding,
        r#"{"db_id":"someone-else","db_path":"/elsewhere/events.db","bound_at_ns":1}"#,
    )
    .unwrap();

    let report = core.coordinator_tick_allowing_failures(T + 2 * DAY);
    assert!(report.holds.contains_key("BindingMismatch"), "{report:?}");
    assert_eq!(report.closed_lane_archives, 0);
    assert_eq!(w.decided("lane"), None);

    std::fs::remove_file(&binding).unwrap();
    assert_eq!(core.tick(T + 2 * DAY).closed_lane_archives, 1);
}

// Given: a closed lane that is not due yet
// When: the owner ticks
// Then: the sweep leaves the lane's decision alone and never bumps the observation of close cleanup
#[test]
fn a_tick_without_a_due_lane_makes_no_decision() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    let before = core.handle().observe_close_cleanup().unwrap();
    let report = core.tick(T + HOUR);
    assert_eq!(report.closed_lane_archives, 0);
    assert!(
        before.is_current(),
        "a probe that finds nothing writes nothing"
    );
}

// Given: a closed lane whose thread is archived and due, with many runs, and a lead that is
//        still in use
// When: the owner ticks past the delete period
// Then: the lane is held by its lead's protection, never by the closure's member budget that
//       the closure alone reports for it, and nothing is deleted
#[test]
fn a_big_lane_family_with_a_live_lead_is_held_by_the_lead_not_by_a_budget() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 1);
    core.coordinator =
        w.coordinator(1)
            .with_delete_policy(storage::thread_retention::ThreadRetentionPolicy {
                archived_delete_after_days: 1,
                ..Default::default()
            });
    core.seed(&[("lane", "lane-thread")], &[]);
    core.close("lane", T);
    assert_eq!(core.tick(T + DAY).closed_lane_archives, 1);
    w.sql()
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1030)
             INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth)
             SELECT printf('extra-%04d',i),'lane-thread',printf('extra-%04d',i),1 FROM n;",
        )
        .unwrap();
    assert_eq!(
        w.db()
            .retention_online_closure(
                "lane-thread",
                storage::thread_retention::online::OnlineBudget::default()
            )
            .unwrap(),
        storage::thread_retention::online::OnlineOutcome::Hold("ClosureMemberBudget"),
        "the closure alone is over budget"
    );
    let mut held_by_lead = false;
    for _ in 0..8 {
        let report = core.tick(T + 2 * DAY);
        assert!(
            !report.holds.contains_key("ClosureMemberBudget"),
            "{report:?}"
        );
        held_by_lead |= report.holds.contains_key("MemberNotArchived");
    }
    assert!(held_by_lead, "the lead's protection was never reported");
    let db = w.db();
    let tombstones = db.tombstones().unwrap();
    assert!(tombstones.is_empty(), "nothing was deleted");
}

fn detach(handle: &StorageHandle) {
    use storage::lane_management::{
        LaneManagementAction, LaneManagementActor, LaneManagementRequest,
    };
    handle
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "detach".into(),
                lane_id: "lane".into(),
                expected_management_revision: 1,
                action: LaneManagementAction::Detach,
            },
            LaneManagementActor::User,
            None,
            T,
        )
        .unwrap();
}

/// The lead's family archived in the sidebar file, with a kept attachment in the lead's and the
/// lane thread's directories. Returns `(lane files, lead files)`.
fn archive_family_with_attachments(w: &World) -> (std::path::PathBuf, std::path::PathBuf) {
    let lock = w.store.lock().unwrap();
    let mut document = w.store.read(&lock).unwrap();
    document
        .sidebar
        .set_family_archived(&ThreadId::new("lead"), true, 0)
        .unwrap();
    w.store.write(&lock, &document).unwrap();
    drop(lock);
    assert!(sidebar_archived(w, "lane-thread") && sidebar_archived(w, "lead"));
    let attachments = sandbox::attachments::AttachmentRoot::at(w.dir.path().join("attachments"));
    let lane_files = attachments.files("lane-thread").unwrap().path().to_owned();
    let lead_files = attachments.files("lead").unwrap().path().to_owned();
    for dir in [&lane_files, &lead_files] {
        std::fs::write(dir.join("kept.txt"), b"attachment").unwrap();
    }
    (lane_files, lead_files)
}

// Given: an archived family whose lane thread is a member in the sidebar file, and a lane detach
//        committed in the ledger that no saved sidebar repair has ACKed yet
// When: the owner cleans up for a whole cursor round, then a foreground read repairs and ACKs the
//       sidebar, and the owner cleans up once more
// Then: nothing is removed or hinted while the detach is unprojected, and the next tick after the
//       ACK removes only the attachments of the thread still archived (the lead)
#[test]
fn cleanup_removes_nothing_on_membership_a_committed_detach_has_not_repaired() {
    use workbench_protocol::{
        namespaces::{WorkspaceQuery, WorkspaceReply},
        queries::PageRequest,
    };
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 0);
    core.seed(&[("lane", "lane-thread")], &[]);
    let (lane_files, lead_files) = archive_family_with_attachments(&w);
    detach(&core.handle());
    assert!(w.db().management_projection_pending().unwrap());
    assert!(
        sidebar_archived(&w, "lane-thread"),
        "the file is still stale"
    );

    let mut pending = 0;
    for _ in 0..3 {
        let report = core.tick(T + DAY);
        assert_eq!(
            (report.attachment_calls, report.scratch_hints),
            (0, 0),
            "{report:?}"
        );
        pending += report
            .holds
            .get("MembershipProjectionPending")
            .copied()
            .unwrap_or(0);
    }
    assert_eq!(
        pending, 2,
        "the two candidates, then the cursor starts over"
    );
    assert!(lane_files.join("kept.txt").is_file());
    assert!(lead_files.join("kept.txt").is_file());
    assert!(w.scratch_hints.lock().unwrap().is_empty());

    let foreground = WorkspaceArea::with_store(
        SidebarStore::new(w.store.path()),
        Some(core.host.lock().unwrap().service().runtime().clone()),
        vec![],
        None,
        |_| false,
    )
    .with_mirror(core.handle());
    let WorkspaceReply::Families(_) = foreground
        .query(&WorkspaceQuery::ListFamilies(PageRequest::default()))
        .unwrap()
    else {
        panic!("families")
    };
    assert!(!w.db().management_projection_pending().unwrap());
    assert!(!sidebar_archived(&w, "lane-thread"));
    assert!(sidebar_archived(&w, "lead"));

    let resumed = core.tick(T + DAY);
    assert_eq!(
        (resumed.attachment_calls, resumed.scratch_hints),
        (1, 1),
        "{resumed:?}"
    );
    assert!(!lead_files.exists());
    assert!(lane_files.join("kept.txt").is_file());
    assert_eq!(*w.scratch_hints.lock().unwrap(), ["lead"]);
}

// Given: an archived family whose cleanup passed the ledger checks and hinted its scratch
// When: a lane detach commits from inside that hint, before the removal
// Then: the removal is not taken (the writer fence moved), and nothing is deleted
#[test]
fn cleanup_keeps_attachments_when_a_detach_commits_after_its_ledger_read() {
    let w = World::new();
    let leases = w.leases();
    let mut core = Core::open(&w, &leases, 0);
    core.seed(&[("lane", "lane-thread")], &[]);
    let (lane_files, lead_files) = archive_family_with_attachments(&w);
    assert!(
        !w.db().management_projection_pending().unwrap(),
        "revision 1 only"
    );
    let handle = core.handle();
    *w.on_hint.lock().unwrap() = Some(Box::new(move || detach(&handle)));

    let report = core.tick(T + DAY);
    assert_eq!(report.scratch_hints, 1, "{report:?}");
    assert_eq!(*w.scratch_hints.lock().unwrap(), ["lane-thread"]);
    assert_eq!(report.attachment_calls, 0, "{report:?}");
    assert_eq!(report.holds.get("StaleRevision"), Some(&1), "{report:?}");
    assert!(lane_files.join("kept.txt").is_file());
    assert!(lead_files.join("kept.txt").is_file());
    assert!(w.db().management_projection_pending().unwrap());
}
