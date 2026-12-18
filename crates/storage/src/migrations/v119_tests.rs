use super::apply_up_to;
use rusqlite::Connection;

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
}

fn start(
    db: &Connection,
    run: &str,
    thread: &str,
    generation: Option<&str>,
) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO thread_root_starts(run_id,thread_id,intake_generation,created_at_ns) VALUES (?1,?2,?3,1)",
        rusqlite::params![run, thread, generation],
    )
}

// Given: a v118 database with a tombstoned thread and a tombstoned run
// When: v119 is applied
// Then: the new table exists and is empty, a root of a live thread and run is recorded with and
//       without an intake generation, and a root of either tombstoned target is refused
#[test]
fn a_root_start_of_a_tombstoned_thread_or_run_is_refused() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 118).unwrap();
    db.execute_batch(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('dead','f',1);
         INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('dead-run','other','f');",
    )
    .unwrap();
    apply_up_to(&db, 119).unwrap();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM thread_root_starts"), 0);
    start(&db, "r1", "t1", None).unwrap();
    start(&db, "r2", "t1", Some("i0000000000000001-1")).unwrap();
    assert!(
        start(&db, "r3", "dead", None)
            .unwrap_err()
            .to_string()
            .contains("tombstoned")
    );
    assert!(
        start(&db, "dead-run", "t1", None)
            .unwrap_err()
            .to_string()
            .contains("tombstoned")
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM thread_root_starts"), 2);
}

// Given: a recorded root
// When: the same run is recorded again with another generation
// Then: `INSERT OR IGNORE` keeps the first record; a run has one start
#[test]
fn a_run_has_one_root_start() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 119).unwrap();
    start(&db, "r1", "t1", None).unwrap();
    db.execute(
        "INSERT OR IGNORE INTO thread_root_starts(run_id,thread_id,intake_generation,created_at_ns) VALUES ('r1','t1','i0000000000000001-1',2)",
        [],
    )
    .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_root_starts WHERE run_id='r1' AND intake_generation IS NULL"
        ),
        1
    );
    assert!(start(&db, "r1", "t1", None).is_err());
}

// Given: a recorded root
// When: its thread is tombstoned afterwards and the row is updated
// Then: the update is refused by the same fence
#[test]
fn updating_a_root_start_of_a_tombstoned_thread_is_refused() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 119).unwrap();
    start(&db, "r1", "t1", None).unwrap();
    db.execute(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('t1','f',1)",
        [],
    )
    .unwrap();
    let error = db
        .execute(
            "UPDATE thread_root_starts SET created_at_ns=9 WHERE run_id='r1'",
            [],
        )
        .unwrap_err();
    assert!(error.to_string().contains("tombstoned"));
}
