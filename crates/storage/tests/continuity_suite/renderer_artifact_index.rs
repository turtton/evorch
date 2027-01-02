//! The renderer metadata index must seek inside a thread, before pagination.
//! SQL statement counters, not elapsed time, bound the work of each page.
use rusqlite::{Connection, StatementStatus, params};
use storage::{Database, StorageConfig};

const PAGE: &str = "SELECT artifact_id FROM artifact_refs \
    WHERE thread_id = ?1 AND artifact_id > ?2 ORDER BY artifact_id LIMIT 2";

fn assert_seek(sql: &Connection, cursor: &str) -> (Vec<String>, i32) {
    let plan: Vec<String> = sql
        .prepare(&format!("EXPLAIN QUERY PLAN {PAGE}"))
        .unwrap()
        .query_map(params!["owned", cursor], |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        plan.iter().any(|step| {
            step.contains("SEARCH")
                && step.contains("thread_id=?")
                && step.contains("artifact_id>?")
        }),
        "a page must seek by both thread and cursor: {plan:?}"
    );
    let mut statement = sql.prepare(PAGE).unwrap();
    let items = statement
        .query_map(params!["owned", cursor], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<String>, _>>()
        .unwrap();
    assert_eq!(statement.get_status(StatementStatus::FullscanStep), 0);
    assert_eq!(statement.get_status(StatementStatus::Sort), 0);
    (items, statement.get_status(StatementStatus::VmStep))
}

fn seed(sql: &Connection) {
    sql.execute_batch(
        "INSERT INTO artifact_refs VALUES
         ('a', 'same-blob', 'owned', 'run-a', 1),
         ('b', 'same-blob', 'other', 'run-b', 2),
         ('c', 'same-blob', 'owned', NULL, 3),
         ('d', 'same-blob', NULL, NULL, 4),
         ('e', 'other-blob', 'owned', 'run-e', 5);",
    )
    .unwrap();
}

#[test]
fn upgrading_v68_preserves_references_and_adds_a_thread_cursor_seek() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("upgrade.db"),
        ..Default::default()
    };
    let before = Database::open(&config).unwrap();
    let sql = Connection::open(&config.db_path).unwrap();
    seed(&sql);
    let expected = before.artifact_refs_after(None, 10).unwrap();
    drop(before);
    // Reconstruct v68, as the other historical migration fixtures do.
    sql.execute_batch(concat!(
        include_str!("../../undo/undo_v138.sql"),
        include_str!("../../undo/undo_v137.sql"),
        include_str!("../../undo/undo_v135.sql"),
        include_str!("../../undo/undo_v134.sql"),
        include_str!("../../undo/undo_v133.sql"),
        include_str!("../../undo/undo_v132.sql"),
        include_str!("../../undo/undo_v131.sql"),
        include_str!("../../undo/undo_v130.sql"),
        include_str!("../../undo/undo_v129.sql"),
        include_str!("../../undo/undo_v128.sql"),
        include_str!("../../undo/undo_v127.sql"),
        include_str!("../../undo/undo_v126.sql"),
        include_str!("../../undo/undo_v125.sql"),
        include_str!("../../undo/undo_v124.sql"),
        include_str!("../../undo/undo_v123.sql"),
        include_str!("../../undo/undo_v122.sql"),
        include_str!("../../undo/undo_v121.sql"),
        include_str!("../../undo/undo_v120.sql"),
        include_str!("../../undo/undo_v119.sql"),
        include_str!("../../undo/undo_v118.sql"),
        include_str!("../../undo/undo_v117.sql"),
        include_str!("../../undo/undo_v116.sql"),
        include_str!("../../undo/undo_v115.sql"),
        include_str!("../../undo/undo_v114.sql"),
        include_str!("../../undo/undo_v113.sql"),
        include_str!("../../undo/undo_v112.sql"),
        include_str!("../../undo/undo_v111.sql"),
        include_str!("../../undo/undo_v110.sql"),
        include_str!("../../undo/undo_v109.sql"),
        include_str!("../../undo/undo_v108.sql"),
        include_str!("../../undo/undo_v107.sql"),
        include_str!("../../undo/undo_v106.sql"),
        include_str!("../../undo/undo_v105.sql"),
        include_str!("../../undo/undo_v104.sql"),
        include_str!("../../undo/undo_v103.sql"),
        include_str!("../../undo/undo_v102.sql"),
        include_str!("../../undo/undo_v101.sql"),
        include_str!("../../undo/undo_v100.sql"),
        include_str!("../../undo/undo_v99.sql"),
        include_str!("../../undo/undo_v98.sql"),
        include_str!("../../src/migrations/v5.sql"),
        include_str!("../../undo/undo_v96.sql"),
        include_str!("../../undo/undo_v95.sql"),
        include_str!("../../undo/undo_v94.sql"),
        include_str!("../../undo/undo_v93.sql"),
        include_str!("../../undo/undo_v92.sql"),
        include_str!("../../undo/undo_v91.sql"),
        include_str!("../../undo/undo_v89.sql"),
        include_str!("../../undo/undo_v88.sql"),
        include_str!("../../undo/undo_v87.sql"),
        include_str!("../../undo/undo_v86.sql"),
        include_str!("../../undo/undo_v85.sql"),
        include_str!("../../undo/undo_v84.sql"),
        include_str!("../../undo/undo_v83.sql"),
        include_str!("../../undo/undo_v82.sql"),
        include_str!("../../undo/undo_v81.sql"),
        include_str!("../../undo/undo_v80.sql"),
        include_str!("../../undo/undo_v79.sql"),
        include_str!("../../undo/undo_v78.sql"),
        include_str!("../../undo/undo_v77.sql"),
        include_str!("../../undo/undo_v76.sql"),
        include_str!("../../undo/undo_v75.sql"),
        include_str!("../../undo/undo_v74.sql"),
        include_str!("../../undo/undo_v73.sql"),
        include_str!("../../undo/undo_v72.sql"),
        include_str!("../../undo/undo_v71.sql"),
        include_str!("../../undo/undo_v70.sql"),
        include_str!("../../undo/undo_v69.sql")
    ))
    .unwrap();
    sql.pragma_update(None, "user_version", 68).unwrap();
    drop(sql);
    let upgraded = Database::open(&config).unwrap();
    assert_eq!(upgraded.artifact_refs_after(None, 10).unwrap(), expected);
    drop(upgraded);
    // A second open must not rerun CREATE INDEX.
    drop(Database::open(&config).unwrap());
    let sql = Connection::open(&config.db_path).unwrap();
    let (first, _) = assert_seek(&sql, "");
    assert_eq!(first, ["a", "c"]);
    let (next, _) = assert_seek(&sql, "c");
    assert_eq!(next, ["e"]);
    assert!(assert_seek(&sql, "e").0.is_empty());
}

#[test]
fn fresh_indexed_pages_do_not_walk_unrelated_threads() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("fresh.db"),
        ..Default::default()
    };
    drop(Database::open(&config).unwrap());
    let sql = Connection::open(&config.db_path).unwrap();
    seed(&sql);
    let first = assert_seek(&sql, "");
    let next = assert_seek(&sql, "c");
    // Insert many other-thread rows both before and after the page's cursor.
    sql.execute_batch(
        "WITH RECURSIVE n(x) AS (
             VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x < 10000
         )
         INSERT INTO artifact_refs
         SELECT printf('b-%05d', x), 'shared', 'other', NULL, x FROM n;
         WITH RECURSIVE n(x) AS (
             VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x < 10000
         )
         INSERT INTO artifact_refs
         SELECT printf('d-%05d', x), 'shared', 'other', NULL, x FROM n;",
    )
    .unwrap();
    // Both page boundaries and VM steps stay unchanged as foreign rows grow.
    assert_eq!(assert_seek(&sql, ""), first);
    assert_eq!(assert_seek(&sql, "c"), next);
}
