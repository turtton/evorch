//! A unit that fails is retried from where it stopped, protections and other holds are
//! consumed at once, and an idle thread that was just seen protected is passed over.
//! Synthetic DB, explicit ticks and admission guards only: no clock decides a result.
use super::super::*;
use super::tests::{Direct, NOW, Pause, append_tool_output};
use crate::thread_retention::{AutoArchiveCoordinator, ToolBodyTick};
use workspace_state::{SidebarDocument, SidebarStore, ThreadRecord};

struct Thread {
    id: &'static str,
    run: &'static str,
    archived: bool,
    in_sidebar: bool,
}
const fn thread(id: &'static str, run: &'static str, archived: bool) -> Thread {
    Thread {
        id,
        run,
        archived,
        in_sidebar: true,
    }
}

struct Env {
    core: BootstrappedHost,
    dir: test_socket_dir::SplitDir,
    db: rusqlite::Connection,
}

async fn open(threads: &[Thread]) -> Env {
    let dir = test_socket_dir::SplitDir::new();
    std::fs::write(
        dir.path().join("config.toml"),
        "[storage.thread_retention]\nauto_archive_after_days=0\narchived_delete_after_days=0\ntool_body_delete_after_days=7\n",
    )
    .unwrap();
    let store = SidebarStore::new(dir.path().join("sidebar.json"));
    let mut doc = SidebarDocument::default();
    doc.sidebar
        .add_project(workspace_state::ProjectId::new("p"), "p", dir.path())
        .unwrap();
    for t in threads.iter().filter(|t| t.in_sidebar) {
        let id = workspace_state::ThreadId::new(t.id);
        let mut record = ThreadRecord::new_at(
            id.clone(),
            workspace_state::ProjectId::new("p"),
            t.id,
            std::time::UNIX_EPOCH,
        );
        record.root_run_id = Some(t.run.into());
        record.run_ids.push(t.run.into());
        doc.sidebar.threads.push(record);
        if t.archived {
            doc.sidebar.set_family_archived(&id, true, 1).unwrap();
        }
    }
    doc.sidebar.refresh_derived();
    store.write(&store.lock().unwrap(), &doc).unwrap();
    let core = BootstrappedHost::open_with_test_seams(
        BootstrapOptions {
            config_dir: dir.path().into(),
            project_root: dir.path().into(),
            ownership_root: dir.sockets().into(),
        },
        TestSeams {
            model: Arc::new(Pause::default()),
            sandbox: Arc::new(Direct),
        },
    )
    .await
    .unwrap();
    let db = rusqlite::Connection::open(&core.storage_config().db_path).unwrap();
    for t in threads {
        db.execute(
            "INSERT OR IGNORE INTO threads(thread_id,root_run_id,created_at_ns,updated_at_ns,source,archived,pin_revision) VALUES(?1,?2,0,0,'host',?3,0)",
            rusqlite::params![t.id, t.run, t.archived],
        )
        .unwrap();
        db.execute(
            "UPDATE threads SET root_run_id=?2, archived=?3 WHERE thread_id=?1",
            rusqlite::params![t.id, t.run, t.archived],
        )
        .unwrap();
        db.execute(
            "INSERT OR IGNORE INTO thread_runs VALUES(?1,?2,?1,0)",
            rusqlite::params![t.run, t.id],
        )
        .unwrap();
    }
    Env { core, dir, db }
}

impl Env {
    /// Events of one run in id order, each carrying an inline body that archive
    /// retention replaces (256 bytes) or, with `blob`, a tokenized one.
    fn append(&self, run: &str, count: usize, blob: bool) -> Vec<i64> {
        (0..count)
            .map(|i| {
                let body = if blob {
                    format!("{i:06}{}", "x".repeat(2100))
                } else {
                    "a".repeat(256)
                };
                append_tool_output(&self.core, &self.db, run, body)
            })
            .collect()
    }
    fn coordinator(&self, seed: u64) -> AutoArchiveCoordinator {
        AutoArchiveCoordinator::new_seeded(
            self.core.storage_config().clone(),
            self.dir.sockets().into(),
            storage::thread_retention::AutoArchivePolicy { after_days: 0 },
            seed,
        )
        .with_tool_body_policy(7)
    }
    fn tick(
        &self,
        c: &mut AutoArchiveCoordinator,
        now: i64,
    ) -> crate::thread_retention::RetentionReport {
        let leases = self.core.writer_leases.clone();
        let authority = leases.authority().unwrap();
        c.tick(&self.core.host, Some(&authority), now)
    }
    fn rewritten(&self, id: i64) -> bool {
        self.db
            .query_row(
                "SELECT instr(CAST(payload AS TEXT), ?1) > 0 FROM events WHERE id=?2",
                rusqlite::params![storage::thread_retention::tool_bodies::REMOVED, id],
                |r| r.get(0),
            )
            .unwrap()
    }
}

fn tb(r: &crate::thread_retention::RetentionReport) -> &ToolBodyTick {
    r.tool_body_tick.as_ref().unwrap_or_else(|| panic!("{r:?}"))
}
fn shape(t: &ToolBodyTick) -> (&'static str, &'static str, u32) {
    (t.outcome, t.reason, t.attempt)
}

/// A seed whose first archive candidate starts right before event `first`, archive first.
fn archive_seed(first: i64) -> u64 {
    ((first - 1) as u64) << 1
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_unit_resumes_at_its_own_position_and_a_stuck_one_gives_way() {
    let mut env = open(&[
        thread("a-thread", "run-50", true),
        thread("b-thread", "run-51", true),
    ])
    .await;
    let a = env.append("run-50", 513, false);
    let b = env.append("run-51", 1, false);
    let mut c = env.coordinator(archive_seed(a[0]));

    let first = env.tick(&mut c, NOW);
    let t = tb(&first);
    assert_eq!(
        (
            t.source,
            t.outcome,
            t.attempt,
            t.changed,
            t.after,
            t.next_after
        ),
        ("archive", "advance", 1, 256, a[0] - 1, a[255])
    );
    assert!(a[..256].iter().all(|id| env.rewritten(*id)));

    // The second unit meets an in-flight workspace operation: its transaction is
    // rolled back, and the same position is offered again.
    let admission = env.core.runtime.retention_workspace_admission();
    for attempt in 1..=3 {
        let r = env.tick(&mut c, NOW);
        let t = tb(&r);
        assert_eq!(
            (shape(t), t.after, t.next_after, t.changed, t.stage),
            (
                ("retry", "AdmissionChanged", attempt),
                a[255],
                a[255],
                0,
                "writer"
            )
        );
        assert!(!env.rewritten(a[256]) && !env.rewritten(b[0]));
    }
    // A tick that could not even start (host busy) is not an attempt.
    {
        let _host = env.core.host.lock().unwrap();
        let r = env.tick(&mut c, NOW);
        assert_eq!(
            (shape(tb(&r)), tb(&r).stage, tb(&r).source),
            (
                ("not_attempted", "ForegroundPending", 0),
                "preflight",
                "none"
            )
        );
    }
    let r = env.tick(&mut c, NOW);
    assert_eq!(shape(tb(&r)), ("retry", "AdmissionChanged", 4));
    drop(admission);

    // The next free tick continues from the failed position, not from the first row of
    // the run and not from another candidate.
    let r = env.tick(&mut c, NOW);
    let t = tb(&r);
    assert_eq!(
        (shape(t), t.after, t.next_after, t.changed),
        (("advance", "Progress", 5), a[255], a[511], 256)
    );
    assert!(a[256..512].iter().all(|id| env.rewritten(*id)));
    assert!(!env.rewritten(a[512]) && !env.rewritten(b[0]));

    // Success started the next unit's count from zero: seven failures are retried, the
    // eighth gives the position up.
    let admission = env.core.runtime.retention_workspace_admission();
    for attempt in 1..=7 {
        let r = env.tick(&mut c, NOW);
        assert_eq!(shape(tb(&r)), ("retry", "AdmissionChanged", attempt));
    }
    let r = env.tick(&mut c, NOW);
    let t = tb(&r);
    assert_eq!(
        (shape(t), t.after, t.next_after),
        (("retry_exhausted", "AdmissionChanged", 8), a[511], a[511])
    );
    // The stuck unit no longer holds the slot: the next candidate is tried.
    let r = env.tick(&mut c, NOW);
    let t = tb(&r);
    assert_eq!(
        (shape(t), t.after, t.run.as_deref()),
        (("retry", "AdmissionChanged", 1), 0, Some("run-51"))
    );
    drop(admission);
    let r = env.tick(&mut c, NOW);
    let t = tb(&r);
    assert_eq!((t.outcome, t.changed, t.attempt), ("done", 1, 2));
    assert!(env.rewritten(b[0]));
    assert!(
        !env.rewritten(a[512]),
        "the exhausted run waits for the next lap"
    );
    env.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn protections_and_other_holds_are_consumed_even_after_a_failure() {
    let mut env = open(&[
        thread("a-thread", "run-60", true),
        Thread {
            in_sidebar: false,
            ..thread("c-thread", "run-62", true)
        },
    ])
    .await;
    let a = env.append("run-60", 300, false);
    let c_rows = env.append("run-62", 1, false);
    let mut c = env.coordinator(archive_seed(a[0]));
    assert_eq!(
        shape(tb(&env.tick(&mut c, NOW))),
        ("advance", "Progress", 1)
    );

    let admission = env.core.runtime.retention_workspace_admission();
    assert_eq!(
        shape(tb(&env.tick(&mut c, NOW))),
        ("retry", "AdmissionChanged", 1)
    );
    // The pin appears between two tries: the retry re-reads it and writes nothing.
    env.db
        .execute("UPDATE threads SET pinned=1 WHERE thread_id='a-thread'", [])
        .unwrap();
    let r = env.tick(&mut c, NOW);
    let t = tb(&r);
    assert_eq!(
        (shape(t), t.changed, t.stage),
        (("protected", "ToolBodyPinned", 2), 0, "snapshot")
    );
    assert!(!env.rewritten(a[256]));
    drop(admission);

    // A thread the sidebar does not know is a plain hold: consumed on the first try.
    let r = env.tick(&mut c, NOW);
    let t = tb(&r);
    assert_eq!(
        (shape(t), t.run.as_deref()),
        (
            ("consumed_hold", "ToolBodySidebarMissing", 1),
            Some("run-62")
        )
    );
    assert!(!env.rewritten(c_rows[0]));
    let r = env.tick(&mut c, NOW);
    assert_eq!(shape(tb(&r)).0, "no_candidate", "{r:?}");
    env.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_thread_seen_protected_is_passed_over_until_the_walk_wraps() {
    let mut env = open(&[
        thread("p-thread", "run-70", false),
        thread("q-thread", "run-71", false),
    ])
    .await;
    let p = env.append("run-70", 300, true);
    let q = env.append("run-71", 1, true);
    env.db
        .execute(
            "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload) VALUES('q','run-70','run-70','r','{}')",
            [],
        )
        .unwrap();
    // A `now` that is a multiple of the largest reference event ID starts the idle walk
    // before the first reference.
    let max: i64 = env
        .db
        .query_row(
            "SELECT max(event_id) FROM content_blob_refs_event",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let now = NOW - NOW % max;
    let mut c = env.coordinator(1);

    let r = env.tick(&mut c, now);
    let t = tb(&r);
    assert_eq!(
        (t.source, shape(t), t.skipped_idle_refs),
        ("idle", ("protected", "UnansweredQuestion", 1), 0)
    );
    // Everything left in the next 256-reference window belongs to the protected thread.
    let r = env.tick(&mut c, now);
    let t = tb(&r);
    assert_eq!((t.outcome, t.skipped_idle_refs), ("no_candidate", 256));
    // The window after that passes the rest of it and reaches the other thread.
    let r = env.tick(&mut c, now);
    let t = tb(&r);
    assert_eq!(
        (
            t.source,
            t.outcome,
            t.changed,
            t.skipped_idle_refs,
            t.run.as_deref()
        ),
        ("idle", "done", 1, 300 - 1 - 256, Some("run-71"))
    );
    assert!(env.rewritten(q[0]) && !env.rewritten(p[299]));

    // The protection ends. Past the last reference the walk wraps and drops the set, so
    // the first thread is offered again and its rows are processed.
    env.db.execute("DELETE FROM user_questions", []).unwrap();
    let r = env.tick(&mut c, now);
    assert_eq!(shape(tb(&r)).0, "no_candidate", "{r:?}");
    let r = env.tick(&mut c, now);
    let t = tb(&r);
    assert_eq!(
        (t.source, t.outcome, t.run.as_deref()),
        ("idle", "advance", Some("run-70"))
    );
    assert!(t.changed > 0 && env.rewritten(p[0]), "{r:?}");
    env.core.shutdown().await.unwrap();
}
