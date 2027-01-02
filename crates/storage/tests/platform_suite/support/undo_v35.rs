//! Shared by the migration tests that rebuild an older schema by hand.

use rusqlite::Connection;

fn triggers(connection: &Connection) -> Vec<String> {
    let mut statement = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'fence\\_%' ESCAPE '\\'")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Rebuilds the lesson tables as they were before migration v42: no favorite flag, and a
/// ledger that only knows the 'lesson', 'finding' and 'eval_trace' kinds. The tables are
/// left empty.
pub fn undo_v42(connection: &Connection) {
    connection
        .execute_batch(
            "DROP TABLE memory_entries;
             DROP TABLE memory_ledger;
             CREATE TABLE memory_ledger (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 entry_id TEXT NOT NULL, project TEXT NOT NULL, task_id TEXT NOT NULL,
                 content TEXT NOT NULL, evidence TEXT NOT NULL,
                 status TEXT NOT NULL CHECK(status IN ('candidate','validated','promoted','rejected'))
             );
             ALTER TABLE memory_ledger ADD COLUMN kind TEXT NOT NULL DEFAULT 'lesson'
                 CHECK(kind IN ('lesson', 'finding', 'eval_trace'));
             ALTER TABLE memory_ledger ADD COLUMN scope TEXT NOT NULL DEFAULT 'project'
                 CHECK(scope IN ('project', 'harness', 'user'));
             CREATE INDEX idx_memory_ledger_entry ON memory_ledger(entry_id, seq);
             CREATE UNIQUE INDEX idx_eval_trace_identity ON memory_ledger(entry_id) WHERE kind='eval_trace';
             CREATE INDEX idx_eval_trace_project ON memory_ledger(project, seq) WHERE kind='eval_trace';
             CREATE TRIGGER memory_ledger_no_update BEFORE UPDATE ON memory_ledger
             BEGIN SELECT RAISE(ABORT, 'memory ledger is append-only'); END;
             CREATE TRIGGER memory_ledger_no_delete BEFORE DELETE ON memory_ledger
             BEGIN SELECT RAISE(ABORT, 'memory ledger is append-only'); END;
             CREATE TABLE memory_entries (
                 id TEXT PRIMARY KEY, project TEXT NOT NULL, task_id TEXT NOT NULL,
                 content TEXT NOT NULL, evidence TEXT NOT NULL,
                 status TEXT NOT NULL CHECK(status IN ('candidate','validated','promoted','rejected')),
                 ledger_seq INTEGER NOT NULL REFERENCES memory_ledger(seq)
             );
             ALTER TABLE memory_entries ADD COLUMN scope TEXT NOT NULL DEFAULT 'project'
                 CHECK(scope IN ('project', 'harness', 'user'));
             CREATE INDEX idx_memory_entries_project_status ON memory_entries(project, status);
             CREATE INDEX idx_memory_entries_scope_status ON memory_entries(scope, status);
             CREATE TRIGGER memory_entries_insert AFTER INSERT ON memory_entries BEGIN
                 INSERT INTO memory_fts(rowid, content) VALUES(new.rowid, new.content);
             END;
             CREATE TRIGGER memory_entries_update AFTER UPDATE ON memory_entries BEGIN
                 INSERT INTO memory_fts(memory_fts, rowid, content) VALUES('delete', old.rowid, old.content);
                 INSERT INTO memory_fts(rowid, content) VALUES(new.rowid, new.content);
             END;
             CREATE TRIGGER memory_entries_delete AFTER DELETE ON memory_entries BEGIN
                 INSERT INTO memory_fts(memory_fts, rowid, content) VALUES('delete', old.rowid, old.content);
             END;
             INSERT INTO memory_fts(memory_fts) VALUES('delete-all');",
        )
        .unwrap();
}

/// Restores the whole-conversation `run_contexts` shape migration v40 replaced, after
/// undoing v46 (pull request tables), v45 (lane start reason), v44 (event bodies), v43 (provenance rows) and v42.
pub fn undo_v40(connection: &Connection) {
    connection
        .execute_batch(concat!(
            concat!(
                include_str!("../../../undo/undo_v138.sql"),
                include_str!("../../../undo/undo_v137.sql"),
                include_str!("../../../undo/undo_v135.sql"),
                include_str!("../../../undo/undo_v134.sql"),
                include_str!("../../../undo/undo_v133.sql"),
                include_str!("../../../undo/undo_v132.sql"),
                include_str!("../../../undo/undo_v131.sql"),
                include_str!("../../../undo/undo_v130.sql"),
                include_str!("../../../undo/undo_v129.sql"),
                include_str!("../../../undo/undo_v128.sql"),
                include_str!("../../../undo/undo_v127.sql"),
                include_str!("../../../undo/undo_v126.sql"),
                include_str!("../../../undo/undo_v125.sql"),
                include_str!("../../../undo/undo_v124.sql"),
                include_str!("../../../undo/undo_v123.sql"),
                include_str!("../../../undo/undo_v122.sql"),
                include_str!("../../../undo/undo_v121.sql"),
                include_str!("../../../undo/undo_v120.sql"),
                include_str!("../../../undo/undo_v119.sql"),
                include_str!("../../../undo/undo_v118.sql"),
                include_str!("../../../undo/undo_v117.sql"),
                include_str!("../../../undo/undo_v116.sql"),
                include_str!("../../../undo/undo_v115.sql"),
                include_str!("../../../undo/undo_v114.sql"),
                include_str!("../../../undo/undo_v113.sql"),
                include_str!("../../../undo/undo_v112.sql"),
                include_str!("../../../undo/undo_v111.sql"),
                include_str!("../../../undo/undo_v110.sql"),
                include_str!("../../../undo/undo_v109.sql"),
                include_str!("../../../undo/undo_v108.sql"),
                include_str!("../../../undo/undo_v107.sql"),
                include_str!("../../../undo/undo_v106.sql"),
                include_str!("../../../undo/undo_v105.sql"),
                include_str!("../../../undo/undo_v104.sql"),
                include_str!("../../../undo/undo_v103.sql"),
                include_str!("../../../undo/undo_v102.sql"),
                include_str!("../../../undo/undo_v101.sql"),
                include_str!("../../../undo/undo_v100.sql"),
                include_str!("../../../undo/undo_v99.sql"),
                include_str!("../../../undo/undo_v98.sql"),
                include_str!("../../../src/migrations/v5.sql"),
                include_str!("../../../undo/undo_v96.sql"),
                include_str!("../../../undo/undo_v95.sql"),
                include_str!("../../../undo/undo_v94.sql"),
                include_str!("../../../undo/undo_v93.sql"),
                include_str!("../../../undo/undo_v92.sql"),
                include_str!("../../../undo/undo_v91.sql"),
                include_str!("../../../undo/undo_v89.sql"),
                include_str!("../../../undo/undo_v88.sql"),
                include_str!("../../../undo/undo_v87.sql"),
                include_str!("../../../undo/undo_v86.sql"),
                include_str!("../../../undo/undo_v85.sql"),
                include_str!("../../../undo/undo_v84.sql"),
                include_str!("../../../undo/undo_v83.sql"),
                include_str!("../../../undo/undo_v82.sql"),
                include_str!("../../../undo/undo_v81.sql"),
                include_str!("../../../undo/undo_v80.sql"),
                include_str!("../../../undo/undo_v79.sql"),
                include_str!("../../../undo/undo_v78.sql"),
                include_str!("../../../undo/undo_v77.sql"),
                include_str!("../../../undo/undo_v76.sql"),
                include_str!("../../../undo/undo_v75.sql"),
                include_str!("../../../undo/undo_v74.sql"),
                include_str!("../../../undo/undo_v73.sql"),
                include_str!("../../../undo/undo_v72.sql"),
                include_str!("../../../undo/undo_v71.sql"),
                include_str!("../../../undo/undo_v70.sql"),
                include_str!("../../../undo/undo_v69.sql"),
                include_str!("../../../undo/undo_v68.sql"),
                include_str!("../../../undo/undo_v67.sql"),
                include_str!("../../../undo/undo_v66.sql"),
                include_str!("../../../undo/undo_v65.sql"),
                include_str!("../../../undo/undo_v64.sql"),
                include_str!("../../../undo/undo_v63.sql"),
                include_str!("../../../undo/undo_v62.sql"),
                include_str!("../../../undo/undo_v61.sql"),
                include_str!("../../../undo/undo_v60.sql"),
                include_str!("../../../undo/undo_v59.sql"),
                include_str!("../../../undo/undo_v58.sql"),
                include_str!("../../../undo/undo_v57.sql"),
                include_str!("../../../undo/undo_v56.sql"),
                include_str!("../../../undo/undo_v55.sql"),
                include_str!("../../../undo/undo_v54.sql"),
                include_str!("../../../undo/undo_v53.sql"),
                include_str!("../../../undo/undo_v52.sql"),
                include_str!("../../../undo/undo_v51.sql"),
                include_str!("../../../undo/undo_v50.sql"),
                include_str!("../../../undo/undo_v49.sql"),
                include_str!("../../../undo/undo_v48.sql"),
                include_str!("../../../undo/undo_v47.sql")
            ),
            include_str!("../../../undo/undo_v46.sql")
        ))
        .unwrap();
    connection
        .execute_batch(include_str!("../../../undo/undo_v45.sql"))
        .unwrap();
    connection
        .execute_batch(include_str!("../../../undo/undo_v44.sql"))
        .unwrap();
    undo_v42(connection);
    connection
        .execute_batch(include_str!("../../../undo/undo_v43.sql"))
        .unwrap();
    connection
        .execute_batch(include_str!("../../../undo/undo_v40.sql"))
        .unwrap();
}

/// Removes the content blob tables migration v39 added, after undoing v40.
pub fn undo_v39(connection: &Connection) {
    undo_v40(connection);
    connection
        .execute_batch(
            "DROP TABLE IF EXISTS content_blob_gc_queue; DROP TABLE IF EXISTS content_blobs;",
        )
        .unwrap();
}

/// Restores what migration v38 dropped (the unnumbered-writer markers) and removes what it
/// added (the table of unresolved families), after undoing v39.
pub fn undo_v38(connection: &Connection) {
    undo_v39(connection);
    connection
        .execute_batch(
            "DROP TABLE IF EXISTS retention_unresolved;
             ALTER TABLE threads ADD COLUMN archive_unnumbered INTEGER NOT NULL DEFAULT 0
                 CHECK (archive_unnumbered IN (0, 1));
             ALTER TABLE threads ADD COLUMN pin_unnumbered INTEGER NOT NULL DEFAULT 0
                 CHECK (pin_unnumbered IN (0, 1));",
        )
        .unwrap();
}

/// Removes the columns migration v37 added to a table the older schema keeps.
pub fn undo_v37(connection: &Connection) {
    undo_v38(connection);
    connection
        .execute_batch(
            "ALTER TABLE gc_state DROP COLUMN ref_cursor;
             ALTER TABLE gc_state DROP COLUMN meta_count;
             ALTER TABLE gc_state DROP COLUMN meta_hash;",
        )
        .unwrap();
}

/// Removes the columns migrations v36 to v39 added to tables the older schema keeps.
/// (Its indexes are created with `IF NOT EXISTS`, so replaying leaves them be.)
pub fn undo_v36(connection: &Connection) {
    undo_v37(connection);
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS idx_thread_index_runs_archived_pending;
             ALTER TABLE thread_index_runs DROP COLUMN purge_deferred;
             ALTER TABLE thread_index_state DROP COLUMN archive_backfill_done;
             ALTER TABLE thread_index_state DROP COLUMN archive_backfill_thread;
             ALTER TABLE thread_index_state DROP COLUMN archive_backfill_run;",
        )
        .unwrap();
}

/// Removes everything migrations v35 to v39 changed to the tables a hand-built
/// older schema keeps, so that the test can replay the migrations from its version.
pub fn undo_v35(connection: &Connection) {
    undo_v36(connection);
    for name in triggers(connection) {
        connection
            .execute_batch(&format!("DROP TRIGGER {name};"))
            .unwrap();
    }
    connection
        .execute_batch(
            "DROP INDEX IF EXISTS idx_events_orchestrator_unattributed;
             DROP INDEX IF EXISTS idx_tasks_parent_run;
             DROP INDEX IF EXISTS idx_assistant_references_source;
             DROP INDEX IF EXISTS idx_run_contexts_chat_thread;
             DROP TRIGGER run_ledger_no_delete;
             CREATE TRIGGER run_ledger_no_delete BEFORE DELETE ON run_ledger
             BEGIN SELECT RAISE(ABORT, 'run ledger is append-only'); END;
             DROP TRIGGER task_queue_no_delete;
             CREATE TRIGGER task_queue_no_delete BEFORE DELETE ON task_queue_ledger
             BEGIN SELECT RAISE(ABORT, 'task queue ledger is append-only'); END;
             DROP TABLE artifact_refs; DROP TABLE gc_state; DROP TABLE gc_unknown_meta;
             DROP TABLE reclaim_jobs; DROP TABLE reclaim_oversized;
             DROP TABLE retention_binding; DROP TABLE retention_identity;
             DROP TABLE retention_staging; DROP TABLE retention_staging_state;
             DROP TABLE run_ledger_delete_grants; DROP TABLE task_queue_delete_grants;
             DROP TABLE run_tombstones; DROP TABLE task_tombstones; DROP TABLE thread_tombstones;",
        )
        .unwrap();
    let has_mirror_columns: bool = connection
        .query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('threads') WHERE name = 'archived_at_ns'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    if has_mirror_columns {
        connection
            .execute_batch(
                "DROP INDEX idx_threads_archived; DROP INDEX idx_threads_root_run;
                 DROP INDEX idx_threads_escalation_source;
                 ALTER TABLE threads DROP COLUMN archived_at_ns;
                 ALTER TABLE threads DROP COLUMN pinned;
                 ALTER TABLE threads DROP COLUMN archive_revision;
                 ALTER TABLE threads DROP COLUMN pin_revision;
                 ALTER TABLE threads DROP COLUMN archive_unnumbered;
                 ALTER TABLE threads DROP COLUMN pin_unnumbered;",
            )
            .unwrap();
    }
}
