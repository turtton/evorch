//! v24 migration, backfill and run binding against a genuine v23 database.

use std::path::Path;

use rusqlite::{Connection, params};
use tempfile::TempDir;

use crate::threads::{ThreadLineageKind, ThreadRunRow, ThreadSource};
use crate::{Database, StorageConfig};

const V23: usize = 23;

#[test]
fn thread_upserts_admit_the_writer_before_reading_membership() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    use crate::threads::{ThreadUpsert, ThreadWriter};

    for writer in [ThreadWriter::Host, ThreadWriter::Runtime] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("threads.db");
        let database = Database::open(&config(&path)).unwrap();
        let competitor = Connection::open(&path).unwrap();
        competitor.busy_timeout(std::time::Duration::ZERO).unwrap();
        let competitor = Arc::new(Mutex::new(competitor));
        let other = competitor.clone();
        let attempted = Arc::new(AtomicBool::new(false));
        let attempted_in_read = attempted.clone();
        // At the membership read, a second writer tries to enter. With a deferred
        // transaction it gets the write reservation and our read-to-write upgrade
        // fails immediately (busy_timeout cannot resolve that lock ordering).
        // SQLite's authorizer places the interleaving without threads or timing.
        database
            .conn
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if matches!(
                    ctx.action,
                    AuthAction::Read {
                        table_name: "thread_tombstones",
                        ..
                    }
                ) {
                    attempted_in_read.store(true, Ordering::SeqCst);
                    let other = other.lock().unwrap();
                    if other.is_autocommit()
                        && let Err(error) = other.execute_batch("BEGIN IMMEDIATE")
                    {
                        assert_eq!(
                            error.sqlite_error_code(),
                            Some(rusqlite::ErrorCode::DatabaseBusy)
                        );
                    }
                }
                Authorization::Allow
            }))
            .unwrap();
        let result = super::upsert(
            &database.conn,
            writer,
            &[ThreadUpsert {
                thread_id: "live".into(),
                title: Some("mirrored title".into()),
                ..Default::default()
            }],
        );
        database
            .conn
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        let other = competitor.lock().unwrap();
        if !other.is_autocommit() {
            other.execute_batch("ROLLBACK").unwrap();
        }
        assert!(attempted.load(Ordering::SeqCst), "the competing writer ran");
        assert_eq!(result.unwrap(), 0);
        let title: String = database
            .conn
            .query_row(
                "SELECT title FROM threads WHERE thread_id = 'live'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(title, "mirrored title");
    }
}

fn config(path: &Path) -> StorageConfig {
    StorageConfig {
        db_path: path.to_path_buf(),
        ..StorageConfig::default()
    }
}

/// A database exactly as v23 left it.
fn v23_database(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    for migration in &crate::migrations::MIGRATIONS[..V23] {
        conn.execute_batch(migration).unwrap();
    }
    conn.pragma_update(None, "user_version", i64::try_from(V23).unwrap())
        .unwrap();
    conn
}

fn context(
    conn: &Connection,
    run_id: &str,
    name: &str,
    parent: Option<&str>,
    config: &str,
    at: i64,
) {
    // The v23 fixture databases still keep the whole conversation in `messages_json`.
    let legacy: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('run_contexts') WHERE name = 'messages_json'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    if legacy {
        conn.execute(
            "INSERT INTO run_contexts (run_id, role, name, parent_run_id, config_json, messages_json, \
             checkpoints_json, terminal_phase, restorable, updated_at_ns) \
             VALUES (?1, 'worker', ?2, ?3, ?4, '[]', '[]', 'Done', 1, ?5)",
            params![run_id, name, parent, config, at],
        )
        .unwrap();
        return;
    }
    let mut record = crate::repo::run_messages::fixtures::record(run_id);
    record.name = name.into();
    record.parent_run_id = parent.map(str::to_owned);
    record.config_json = config.into();
    record.updated_at_ns = at;
    crate::repo::run_messages::fixtures::insert(conn, &record, 0);
}

fn request(conn: &Connection, id: &str, run_id: &str, parent: Option<&str>) {
    conn.execute(
        "INSERT INTO usage_requests (request_id, at_ns, provider, model, run_id, parent_run_id, \
         status) VALUES (?1, 1, 'openai', 'gpt', ?2, ?3, 'ok')",
        params![id, run_id, parent],
    )
    .unwrap();
}

fn escalation_event(conn: &Connection, source: &str, new_run: &str) {
    let kind = event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::EscalationRequested {
        source_run_id: source.into(),
        new_run_id: new_run.into(),
        summary: event_bus::EscalationMemoSummary {
            original_request: "do it".into(),
            escalation_reason: "too big".into(),
            files_touched: vec![],
            blockers: vec![],
            suggested_next: "plan".into(),
        },
    });
    conn.execute(
        "INSERT INTO events (session_id, schema_version, monotonic_ns, wall_clock_ns, kind, \
         payload) VALUES ('gui', 1, 0, 0, 'Lifecycle', ?1)",
        [serde_json::to_string(&kind).unwrap()],
    )
    .unwrap();
}

fn bindings(conn: &Connection) -> Vec<(String, String, String, i64)> {
    conn.prepare("SELECT run_id, thread_id, root_run_id, depth FROM thread_runs ORDER BY run_id")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn binding(run: &str, thread: &str, root: &str, depth: i64) -> (String, String, String, i64) {
    (run.into(), thread.into(), root.into(), depth)
}

/// Legacy runs covering every backfill source, with a malformed config among them.
fn legacy_data(conn: &Connection) {
    let repo = r#"{"project_root":"/repo"}"#;
    context(conn, "run-1", "chat:Worker:t-1", None, repo, 100);
    context(conn, "run-2", "explore", Some("run-1"), "{}", 150);
    request(conn, "req-3", "run-3", Some("run-2"));
    context(conn, "run-8", "broken", Some("run-1"), "not json", 120);
    context(
        conn,
        "run-4",
        "chat:Orchestrator:escalation-run-4",
        None,
        repo,
        300,
    );
    escalation_event(conn, "run-2", "run-4");
    context(
        conn,
        "run-5",
        "cli",
        None,
        r#"{"project_root":"/other"}"#,
        400,
    );
    context(
        conn,
        "run-6",
        "chat:Worker:t-start",
        None,
        r#"{"project_root":"/config"}"#,
        90,
    );
    conn.execute(
        "INSERT INTO thread_start_states (thread_id, root_run_id, project_root, captured_at_ns, \
         replayable, reason) VALUES ('t-start', 'run-6', '/started', 50, 0, 'no_commit')",
        [],
    )
    .unwrap();
    context(conn, "run-7", "gui-root", None, "{}", 200);
    conn.execute_batch(
        "INSERT INTO usage_run_threads VALUES ('run-7', 't-gui', 'proj-gui'), \
         ('run-1', 't-1', 'proj-1');",
    )
    .unwrap();
    context(conn, "run-10", "chat:Advisor:t-1:consult", None, repo, 110);
}

#[test]
fn v23_database_migrates_backfills_and_opens_read_only() {
    // Given: a v23 database holding runs from every legacy source.
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("v23.db");
    legacy_data(&v23_database(&path));

    // When: the current schema opens it, twice.
    for _ in 0..2 {
        drop(Database::open_unchecked(&config(&path)).unwrap());
    }
    let database = Database::open_read_only(&path).unwrap();

    // Then: runs are bound by name, thread start, GUI attribution and parent links.
    assert_eq!(
        database.pragma_i64("user_version").unwrap(),
        i64::try_from(crate::migrations::MIGRATIONS.len()).unwrap()
    );
    assert_eq!(
        bindings(&database.conn),
        [
            binding("run-1", "t-1", "run-1", 0),
            binding("run-10", "t-1:consult", "run-10", 0),
            binding("run-2", "t-1", "run-1", 1),
            binding("run-3", "t-1", "run-1", 2),
            binding("run-4", "escalation-run-4", "run-4", 0),
            binding("run-6", "t-start", "run-6", 0),
            binding("run-7", "t-gui", "run-7", 0),
            binding("run-8", "t-1", "run-1", 1),
        ]
    );
    // And: threads carry what the metadata supports, and nothing more.
    let t1 = database.thread("t-1").unwrap().unwrap();
    assert_eq!(t1.source, ThreadSource::Backfill);
    assert_eq!(
        (
            t1.project_root.as_deref(),
            t1.project_id.as_deref(),
            t1.root_run_id.as_deref(),
            t1.chat_role.as_deref(),
            t1.title.as_deref(),
            t1.lineage_kind,
        ),
        (
            Some("/repo"),
            Some("proj-1"),
            Some("run-1"),
            Some("Worker"),
            None,
            None
        )
    );
    assert_eq!((t1.created_at_ns, t1.updated_at_ns), (100, 150));
    let escalated = database.thread("escalation-run-4").unwrap().unwrap();
    assert_eq!(
        (
            escalated.lineage_kind,
            escalated.escalation_source_run_id.as_deref(),
            escalated.parent_thread_id.as_deref(),
            escalated.chat_role.as_deref(),
            escalated.project_root.as_deref(),
        ),
        (
            Some(ThreadLineageKind::Escalation),
            Some("run-2"),
            Some("t-1"),
            Some("Orchestrator"),
            Some("/repo")
        )
    );
    let started = database.thread("t-start").unwrap().unwrap();
    assert_eq!(started.project_root.as_deref(), Some("/started"));
    assert_eq!((started.created_at_ns, started.updated_at_ns), (50, 90));
    let gui = database.thread("t-gui").unwrap().unwrap();
    assert_eq!(
        (gui.project_root, gui.project_id.as_deref(), gui.chat_role),
        (None, Some("proj-gui"), None)
    );
    assert!(database.thread("run-5").unwrap().is_none());
    assert_eq!(database.thread_of_run("run-5").unwrap(), None);
    // And: project listing and lineage reads see the backfill.
    let page = database.threads_in_project("/repo", None, 10).unwrap();
    assert_eq!(
        page.threads
            .iter()
            .map(|thread| thread.thread_id.as_str())
            .collect::<Vec<_>>(),
        ["escalation-run-4", "t-1", "t-1:consult"]
    );
    assert_eq!(
        database
            .thread_children("t-1")
            .unwrap()
            .into_iter()
            .map(|thread| thread.thread_id)
            .collect::<Vec<_>>(),
        ["escalation-run-4"]
    );
}

#[test]
fn v23_database_without_runs_migrates_to_empty_tables() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("empty.db");
    drop(v23_database(&path));

    let database = Database::open_unchecked(&config(&path)).unwrap();

    assert!(bindings(&database.conn).is_empty());
    assert!(
        database
            .threads_in_project("/repo", None, 10)
            .unwrap()
            .threads
            .is_empty()
    );
}

#[test]
fn saving_a_context_binds_explicit_named_and_inherited_threads() {
    // Given: a migrated database.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    let save = |run: &str, name: &str, parent: Option<&str>, config: &str| {
        crate::repo::run_context::upsert(
            conn,
            &crate::RunContextRecord {
                run_id: run.into(),
                role: "worker".into(),
                name: name.into(),
                parent_run_id: parent.map(str::to_owned),
                config_json: config.into(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "Running".into(),
                restorable: true,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            },
        )
        .unwrap();
    };

    // When: a named root, its child, a grandchild with an explicit thread and
    // an unrelated root are saved.
    save("root", "chat:Worker:named", None, "{}");
    save("child", "explore", Some("root"), "{}");
    save(
        "grandchild",
        "deep",
        Some("child"),
        r#"{"thread_id":"explicit"}"#,
    );
    save("lonely", "cli", None, "{}");
    save(
        "orphan",
        "sub",
        Some("missing"),
        r#"{"thread_id":"adopted"}"#,
    );

    // Then: each is bound by the strongest evidence it has.
    assert_eq!(
        bindings(conn),
        [
            binding("child", "named", "root", 1),
            binding("grandchild", "explicit", "root", 2),
            binding("orphan", "adopted", "missing", 1),
            binding("root", "named", "root", 0),
        ]
    );

    // When: the root is saved again with an explicit thread.
    save(
        "root",
        "chat:Worker:named",
        None,
        r#"{"thread_id":"renamed"}"#,
    );
    // Then: the explicit binding replaces the inferred one.
    assert_eq!(
        database.thread_of_run("root").unwrap(),
        Some(ThreadRunRow {
            run_id: "root".into(),
            thread_id: "renamed".into(),
            root_run_id: "root".into(),
            depth: 0,
        })
    );
}

#[test]
fn legacy_runs_without_bindings_resolve_by_name_and_parent_chain() {
    // Given: runs written after migration without bindings, as old data was.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    context(conn, "root", "chat:Orchestrator:legacy", None, "{}", 1);
    context(conn, "child", "explore", Some("root"), "{}", 2);
    request(conn, "req", "ledger-only", Some("child"));
    context(conn, "host-root", "gui", None, "{}", 3);
    conn.execute(
        "INSERT INTO threads (thread_id, root_run_id, created_at_ns, updated_at_ns, source) \
         VALUES ('host-thread', 'host-root', 1, 1, 'host')",
        [],
    )
    .unwrap();
    assert!(bindings(conn).is_empty());

    // When / Then: the name, the usage ledger's parent link and a recorded root resolve them.
    let resolved = |run: &str| database.thread_of_run(run).unwrap();
    assert_eq!(
        resolved("ledger-only"),
        Some(ThreadRunRow {
            run_id: "ledger-only".into(),
            thread_id: "legacy".into(),
            root_run_id: "root".into(),
            depth: 2,
        })
    );
    assert_eq!(resolved("child").unwrap().depth, 1);
    assert_eq!(resolved("host-root").unwrap().thread_id, "host-thread");
    assert_eq!(resolved("unknown"), None);
    // And: the resolution without a transaction names the same threads.
    for run in ["ledger-only", "child", "host-root", "unknown"] {
        assert_eq!(
            database.resolve_thread_of_run(run).unwrap(),
            resolved(run).map(|row| row.thread_id),
            "{run}"
        );
    }
    // And: listing the thread finds the same runs.
    assert_eq!(
        database
            .runs_of_thread("legacy")
            .unwrap()
            .into_iter()
            .map(|row| (row.run_id, row.depth))
            .collect::<Vec<_>>(),
        [
            ("root".to_owned(), 0),
            ("child".to_owned(), 1),
            ("ledger-only".to_owned(), 2)
        ]
    );
}

#[test]
fn parent_cycles_fail_closed_upward_and_terminate_downward() {
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    context(conn, "a", "x", Some("b"), "{}", 1);
    context(conn, "b", "y", Some("a"), "{}", 1);

    assert!(database.thread_of_run("a").is_err());

    conn.execute("INSERT INTO thread_runs VALUES ('a', 'cycle', 'a', 0)", [])
        .unwrap();
    assert_eq!(
        database
            .runs_of_thread("cycle")
            .unwrap()
            .into_iter()
            .map(|row| (row.run_id, row.depth))
            .collect::<Vec<_>>(),
        [("a".to_owned(), 0), ("b".to_owned(), 1)]
    );
}

mod retention_series {
    use crate::Database;
    use crate::repo::threads::{in_project, upsert};
    use crate::threads::{ThreadRow, ThreadUpsert, ThreadWriter};

    fn host(id: &str) -> ThreadUpsert {
        ThreadUpsert {
            thread_id: id.to_owned(),
            project_root: Some("/repo".into()),
            created_at_ns: 1,
            updated_at_ns: 1,
            ..ThreadUpsert::default()
        }
    }

    fn archive(id: &str, archived: bool, at: Option<i64>, revision: u64) -> ThreadUpsert {
        ThreadUpsert {
            archived: Some(archived),
            archived_at_ns: at,
            archive_revision: revision,
            ..host(id)
        }
    }

    fn pin(id: &str, pinned: bool, revision: u64) -> ThreadUpsert {
        ThreadUpsert {
            pinned: Some(pinned),
            pin_revision: revision,
            ..host(id)
        }
    }

    fn write(database: &Database, writer: ThreadWriter, thread: ThreadUpsert) {
        upsert(&database.conn, writer, &[thread]).unwrap();
    }

    fn row(database: &Database, id: &str) -> ThreadRow {
        database.thread(id).unwrap().unwrap()
    }

    fn archived_state(row: &ThreadRow) -> (bool, Option<i64>, Option<u64>) {
        (row.archived, row.archived_at_ns, row.archive_revision)
    }

    #[test]
    fn the_first_synchronisation_adopts_the_sidebar_without_inventing_a_time() {
        // Given: a legacy archived thread mirrored without time or revision.
        let database = Database::open_in_memory().unwrap();
        write(&database, ThreadWriter::Host, archive("t", true, None, 0));
        // A missing revision is generation 0, which initialises the series.
        assert_eq!(archived_state(&row(&database, "t")), (true, None, Some(0)));

        // When: the sidebar later supplies a time and a revision.
        write(
            &database,
            ThreadWriter::Host,
            archive("t", true, Some(5), 3),
        );

        // Then: the uninitialised series adopts them as sent.
        assert_eq!(
            archived_state(&row(&database, "t")),
            (true, Some(5), Some(3))
        );
        // And: a repeated mirror without a time does not erase or refresh it.
        write(&database, ThreadWriter::Host, archive("t", true, None, 3));
        assert_eq!(
            archived_state(&row(&database, "t")),
            (true, Some(5), Some(3))
        );
    }

    #[test]
    fn newer_revisions_replace_older_are_ignored_and_ties_keep_the_protective_side() {
        let database = Database::open_in_memory().unwrap();
        write(
            &database,
            ThreadWriter::Host,
            archive("t", true, Some(5), 3),
        );

        // A newer revision replaces the whole series; unarchiving clears the time.
        write(
            &database,
            ThreadWriter::Host,
            archive("t", false, Some(7), 4),
        );
        assert_eq!(archived_state(&row(&database, "t")), (false, None, Some(4)));
        // An older revision is ignored.
        write(
            &database,
            ThreadWriter::Host,
            archive("t", true, Some(9), 2),
        );
        assert_eq!(archived_state(&row(&database, "t")), (false, None, Some(4)));
        // The same revision with a different value keeps the archived side...
        write(
            &database,
            ThreadWriter::Host,
            archive("t", true, Some(9), 4),
        );
        assert_eq!(
            archived_state(&row(&database, "t")),
            (true, Some(9), Some(4))
        );
        // ...and cannot be undone without a newer revision.
        write(&database, ThreadWriter::Host, archive("t", false, None, 4));
        assert_eq!(
            archived_state(&row(&database, "t")),
            (true, Some(9), Some(4))
        );
        write(&database, ThreadWriter::Host, archive("t", false, None, 5));
        assert_eq!(archived_state(&row(&database, "t")), (false, None, Some(5)));
    }

    #[test]
    fn the_pin_series_follows_the_same_rules() {
        let database = Database::open_in_memory().unwrap();
        write(&database, ThreadWriter::Host, pin("t", true, 0));
        assert_eq!(
            (row(&database, "t").pinned, row(&database, "t").pin_revision),
            (true, Some(0))
        );
        // The same generation, now numbered, cannot undo the initial pin.
        write(&database, ThreadWriter::Host, pin("t", false, 0));
        assert!(row(&database, "t").pinned);
        write(&database, ThreadWriter::Host, pin("t", false, 1));
        assert_eq!(
            (row(&database, "t").pinned, row(&database, "t").pin_revision),
            (false, Some(1))
        );
        // Equal revision: pinned wins.
        write(&database, ThreadWriter::Host, pin("t", true, 1));
        write(&database, ThreadWriter::Host, pin("t", false, 1));
        assert!(row(&database, "t").pinned);
        write(&database, ThreadWriter::Host, pin("t", false, 2));
        assert_eq!(
            (row(&database, "t").pinned, row(&database, "t").pin_revision),
            (false, Some(2))
        );
        write(&database, ThreadWriter::Host, pin("t", true, 1));
        assert!(!row(&database, "t").pinned, "older revision is ignored");
    }

    #[test]
    fn a_series_is_untouched_when_the_host_does_not_supply_it_and_the_runtime_never_writes_it() {
        let database = Database::open_in_memory().unwrap();
        write(
            &database,
            ThreadWriter::Host,
            archive("t", true, Some(5), 3),
        );
        write(&database, ThreadWriter::Host, pin("t", true, 2));

        // A host mirror that carries neither flag, and a runtime upsert.
        write(&database, ThreadWriter::Host, host("t"));
        let mut runtime = host("t");
        runtime.archived = Some(false);
        runtime.pinned = Some(false);
        runtime.archive_revision = 99;
        runtime.archived_at_ns = Some(1);
        write(&database, ThreadWriter::Runtime, runtime);
        let stored = row(&database, "t");
        assert_eq!(archived_state(&stored), (true, Some(5), Some(3)));
        assert_eq!((stored.pinned, stored.pin_revision), (true, Some(2)));

        // A thread first seen by the runtime has an uninitialised series.
        let mut fresh = host("fresh");
        fresh.archived = Some(true);
        fresh.archive_revision = 7;
        write(&database, ThreadWriter::Runtime, fresh);
        let fresh = row(&database, "fresh");
        assert_eq!(
            (
                fresh.archived_at_ns,
                fresh.archive_revision,
                fresh.pinned,
                fresh.pin_revision
            ),
            (None, None, false, None)
        );
        // The host then synchronises it from scratch.
        write(
            &database,
            ThreadWriter::Host,
            archive("fresh", true, Some(8), 1),
        );
        assert_eq!(
            archived_state(&row(&database, "fresh")),
            (true, Some(8), Some(1))
        );
    }

    #[test]
    fn a_row_inserted_with_an_explicit_generation_zero_is_numbered_from_the_start() {
        let database = Database::open_in_memory().unwrap();
        write(
            &database,
            ThreadWriter::Host,
            archive("t", true, Some(5), 0),
        );
        write(&database, ThreadWriter::Host, archive("t", false, None, 0));
        assert_eq!(
            archived_state(&row(&database, "t")),
            (true, Some(5), Some(0))
        );
    }

    #[test]
    fn the_runtime_never_changes_the_archive_flag() {
        let database = Database::open_in_memory().unwrap();
        // A thread the runtime created, then described as archived by the runtime.
        let mut created = host("t");
        created.archived = Some(true);
        write(&database, ThreadWriter::Runtime, created.clone());
        assert!(!row(&database, "t").archived);
        write(&database, ThreadWriter::Runtime, created);
        assert!(!row(&database, "t").archived);
        // A backfilled or runtime-owned row follows the host only.
        write(&database, ThreadWriter::Host, archive("t", true, None, 0));
        let mut unarchive = host("t");
        unarchive.archived = Some(false);
        write(&database, ThreadWriter::Runtime, unarchive);
        assert!(row(&database, "t").archived);
    }

    #[test]
    fn project_listing_can_leave_archived_threads_out() {
        let database = Database::open_in_memory().unwrap();
        write(&database, ThreadWriter::Host, archive("old", true, None, 0));
        write(
            &database,
            ThreadWriter::Host,
            archive("live", false, None, 0),
        );
        let ids = |include_archived| {
            in_project(&database.conn, "/repo", None, 10, include_archived)
                .unwrap()
                .threads
                .into_iter()
                .map(|thread| thread.thread_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(true).len(), 2);
        assert_eq!(ids(false), ["live"]);
    }
}

/// The ledger arm as it was written before it walked distinct children: every request row
/// of a parent is joined and the duplicates are dropped by the recursion's `UNION`.
const ROW_BY_ROW_RUNS_OF_THREAD: &str = "WITH RECURSIVE seed(run_id, root_run_id, depth) AS (\
         SELECT run_id, root_run_id, depth FROM thread_runs WHERE thread_id = ?1 \
         UNION SELECT run_id, run_id, 0 FROM run_contexts \
         WHERE parent_run_id IS NULL AND substr(name, 1, 5) = 'chat:' \
         AND instr(substr(name, 6), ':') > 1 \
         AND substr(name, 6 + instr(substr(name, 6), ':')) = ?1 \
         UNION SELECT root_run_id, root_run_id, 0 FROM threads \
         WHERE thread_id = ?1 AND root_run_id IS NOT NULL\
     ), tree(run_id, root_run_id, depth) AS (\
         SELECT run_id, root_run_id, depth FROM seed \
         UNION SELECT c.run_id, tree.root_run_id, tree.depth + 1 \
         FROM run_contexts c JOIN tree ON c.parent_run_id = tree.run_id \
         WHERE tree.depth < ?2 \
         UNION SELECT u.run_id, tree.root_run_id, tree.depth + 1 \
         FROM usage_requests u JOIN tree ON u.parent_run_id = tree.run_id \
         WHERE u.run_id IS NOT NULL AND tree.depth < ?2\
     ) \
     SELECT run_id, root_run_id, MIN(depth) AS depth FROM tree \
     WHERE run_id NOT IN (SELECT run_id FROM run_tombstones) \
     GROUP BY run_id ORDER BY depth, run_id";

fn row_by_row(conn: &Connection, thread: &str) -> Vec<(String, String, i64)> {
    conn.prepare(ROW_BY_ROW_RUNS_OF_THREAD)
        .unwrap()
        .query_map(params![thread, crate::threads::MAX_RUN_LINKS], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn runs_known_only_from_the_usage_ledger_are_listed_once_at_their_shallowest_depth() {
    // Given: a thread whose root has a saved child, and ledger-only runs that issued
    // several requests each: a child of the root, one of the saved child, one below a
    // ledger-only run, and a saved run that the ledger also places deeper.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    context(conn, "root", "chat:Orchestrator:t", None, "{}", 1);
    context(conn, "saved", "explore", Some("root"), "{}", 2);
    context(conn, "elsewhere", "explore", None, "{}", 3);
    context(conn, "other-root", "chat:Orchestrator:other", None, "{}", 4);
    let mut id = 0;
    let mut ledger = |run: Option<&str>, parent: Option<&str>, requests: usize| {
        for _ in 0..requests {
            id += 1;
            conn.execute(
                "INSERT INTO usage_requests (request_id, at_ns, provider, model, run_id, \
                 parent_run_id, status) VALUES (?1, 1, 'openai', 'gpt', ?2, ?3, 'ok')",
                params![format!("req-{id}"), run, parent],
            )
            .unwrap();
        }
    };
    ledger(Some("l-root"), Some("root"), 3);
    ledger(Some("l-saved"), Some("saved"), 2);
    ledger(Some("l-deep"), Some("l-root"), 2);
    ledger(Some("saved"), Some("l-deep"), 2);
    ledger(Some("l-other"), Some("other-root"), 2);
    ledger(None, Some("root"), 2);
    ledger(Some("elsewhere"), None, 1);
    conn.execute(
        "INSERT INTO run_tombstones(run_id, thread_id, family_key) VALUES ('l-gone', 'x', 'f')",
        [],
    )
    .unwrap();
    ledger(Some("l-gone"), Some("root"), 1);

    // When / Then: each ledger-only run appears once, a saved run keeps its shallower
    // depth, requests without a run or a parent add nothing, tombstoned runs are hidden,
    // and another thread's ledger-only run stays out.
    let runs = |thread: &str| {
        database
            .runs_of_thread(thread)
            .unwrap()
            .into_iter()
            .map(|row| (row.run_id, row.root_run_id, i64::from(row.depth)))
            .collect::<Vec<_>>()
    };
    let expected = [
        ("root", "root", 0),
        ("l-root", "root", 1),
        ("saved", "root", 1),
        ("l-deep", "root", 2),
        ("l-saved", "root", 2),
    ]
    .map(|(run, root, depth)| (run.to_owned(), root.to_owned(), depth));
    assert_eq!(runs("t"), expected);
    // And: the listing is what joining every request row gives.
    for thread in ["t", "other", "missing"] {
        assert_eq!(runs(thread), row_by_row(conn, thread), "{thread}");
    }
}

#[test]
fn ledger_parent_cycles_and_deep_chains_stop_at_the_link_limit_like_the_row_join() {
    // Given: ledger-only runs that name each other as parents, and a chain of
    // ledger-only runs longer than the link limit.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    context(conn, "root", "chat:Orchestrator:t", None, "{}", 1);
    let links = crate::threads::MAX_RUN_LINKS as usize;
    let mut edges = vec![
        ("loop-a".to_owned(), "root".to_owned()),
        ("loop-a".to_owned(), "loop-b".to_owned()),
        ("loop-b".to_owned(), "loop-a".to_owned()),
    ];
    edges.push(("chain-0".to_owned(), "root".to_owned()));
    for index in 1..links + 5 {
        edges.push((format!("chain-{index}"), format!("chain-{}", index - 1)));
    }
    for (index, (run, parent)) in edges.iter().enumerate() {
        for copy in 0..2 {
            conn.execute(
                "INSERT INTO usage_requests (request_id, at_ns, provider, model, run_id, \
                 parent_run_id, status) VALUES (?1, 1, 'openai', 'gpt', ?2, ?3, 'ok')",
                params![format!("req-{index}-{copy}"), run, parent],
            )
            .unwrap();
        }
    }

    // When / Then: the same runs at the same depths come back, ending at the link limit.
    let runs = database
        .runs_of_thread("t")
        .unwrap()
        .into_iter()
        .map(|row| (row.run_id, row.root_run_id, i64::from(row.depth)))
        .collect::<Vec<_>>();
    assert_eq!(runs, row_by_row(conn, "t"));
    assert!(runs.contains(&("loop-a".into(), "root".into(), 1)));
    assert!(runs.contains(&("loop-b".into(), "root".into(), 2)));
    assert!(runs.contains(&(format!("chain-{}", links - 1), "root".into(), links as i64)));
    assert!(
        !runs
            .iter()
            .any(|(run, ..)| run == &format!("chain-{links}"))
    );
}

#[test]
fn a_run_reached_at_one_depth_from_two_roots_keeps_the_root_the_row_join_gave_it() {
    // Given: two roots bound to the thread, and runs each of which one root reaches
    // through its saved context and the other through the ledger.
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    for root in ["a", "b"] {
        context(conn, root, "explore", None, "{}", 1);
        conn.execute(
            "INSERT INTO thread_runs (run_id, thread_id, root_run_id, depth) VALUES (?1, 't', ?1, 0)",
            [root],
        )
        .unwrap();
    }
    context(conn, "ledger-a", "explore", Some("b"), "{}", 2);
    request(conn, "req-1", "ledger-a", Some("a"));
    context(conn, "ledger-b", "explore", Some("a"), "{}", 3);
    for copy in 0..3 {
        request(conn, &format!("req-2-{copy}"), "ledger-b", Some("b"));
    }

    // When / Then: each run keeps the root of the parent the row join queued first.
    let runs = database
        .runs_of_thread("t")
        .unwrap()
        .into_iter()
        .map(|row| (row.run_id, row.root_run_id, i64::from(row.depth)))
        .collect::<Vec<_>>();
    assert_eq!(runs, row_by_row(conn, "t"));
    assert!(runs.contains(&("ledger-a".into(), "a".into(), 1)));
    assert!(runs.contains(&("ledger-b".into(), "a".into(), 1)));
}

fn vm_steps(conn: &Connection, work: impl FnOnce()) -> u64 {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    let steps = Arc::new(AtomicU64::new(0));
    let count = steps.clone();
    conn.progress_handler(
        1,
        Some(move || {
            count.fetch_add(1, Ordering::Relaxed);
            false
        }),
    )
    .unwrap();
    work();
    conn.progress_handler(0, None::<fn() -> bool>).unwrap();
    steps.load(Ordering::Relaxed)
}

fn listing_cost(requests_per_run: usize) -> u64 {
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    context(conn, "root", "chat:Orchestrator:t", None, "{}", 1);
    for child in 0..20 {
        for copy in 0..requests_per_run {
            request(
                conn,
                &format!("req-{child}-{copy}"),
                &format!("child-{child}"),
                Some("root"),
            );
        }
    }
    let mut listed = 0;
    let steps = vm_steps(conn, || {
        listed = database.runs_of_thread("t").unwrap().len();
    });
    assert_eq!(listed, 21);
    steps
}

#[test]
fn listing_a_thread_does_not_follow_the_number_of_ledger_requests() {
    // Given / When: the same 20 ledger-only runs with 2 and with 400 requests each.
    let few = listing_cost(2);
    let many = listing_cost(400);

    // Then: the work follows the runs, not the 200x more request rows.
    assert!(few > 0, "the profiler must observe the listing");
    assert!(
        many <= few * 2,
        "200x requests per run changed the VM steps from {few} to {many}"
    );
}

#[test]
fn the_unbudgeted_walk_keeps_reading_the_ledger_the_way_it_always_did() {
    use crate::repo::threads::{CanonicalThread, canonical_thread};
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    context(conn, "root", "chat:Orchestrator:t", None, "{}", 1);
    // A chain of ledger-only runs; rows without a parent come first, and a run with
    // several different parents is not an error: one of them is followed.
    request(conn, "a0", "l1", None);
    request(conn, "a1", "l1", None);
    request(conn, "a2", "l1", Some("l2"));
    request(conn, "b", "l2", Some("root"));
    request(conn, "m1", "multi", Some("root"));
    request(conn, "m2", "multi", Some("l2"));
    // A loop and a chain beyond the link limit.
    request(conn, "c1", "cyc-a", Some("cyc-b"));
    request(conn, "c2", "cyc-b", Some("cyc-a"));
    request(conn, "d0", "deep-0", Some("root"));
    let links = crate::threads::MAX_RUN_LINKS as usize;
    for index in 1..links + 3 {
        request(
            conn,
            &format!("d{index}"),
            &format!("deep-{index}"),
            Some(&format!("deep-{}", index - 1)),
        );
    }
    let thread_of = |run: &str| {
        database
            .thread_of_run(run)
            .unwrap()
            .map(|row| (row.thread_id, row.depth))
    };
    assert_eq!(thread_of("l1"), Some(("t".into(), 2)));
    assert_eq!(
        thread_of("multi").map(|(thread, _)| thread),
        Some("t".into())
    );
    assert!(database.thread_of_run("cyc-a").is_err());
    assert!(
        database
            .thread_of_run(&format!("deep-{}", links + 2))
            .is_err()
    );
    for (run, thread) in [("l1", true), ("multi", true), ("unknown", false)] {
        let mut steps = 0;
        let found = matches!(
            canonical_thread(conn, run, &mut steps).unwrap(),
            CanonicalThread::Thread(_)
        );
        assert_eq!(found, thread, "{run}");
        assert!(steps > 0, "{run}");
    }
    let mut steps = 0;
    assert!(matches!(
        canonical_thread(conn, "cyc-a", &mut steps).unwrap(),
        CanonicalThread::Broken
    ));
    let mut steps = 0;
    assert!(matches!(
        canonical_thread(conn, &format!("deep-{}", links + 2), &mut steps).unwrap(),
        CanonicalThread::Broken
    ));
}
