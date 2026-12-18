//! The root-start table of a run is reclaimed with the run, and a database that has not yet
//! been migrated to it is not an error.
use super::*;

fn index_of_root_starts() -> u32 {
    RUN_TABLES
        .iter()
        .position(|(name, _)| *name == "thread_root_starts")
        .unwrap() as u32
}

fn step(conn: &Connection) -> (Work, Cursor) {
    let tx = conn.unchecked_transaction().unwrap();
    let mut cursor = Cursor {
        run: Some("dead".into()),
        table_idx: index_of_root_starts(),
        ..Default::default()
    };
    let work = run_tables(&tx, "family", &mut cursor).unwrap();
    tx.commit().unwrap();
    (work, cursor)
}

// Given: root-start records of a reclaimed run and of another run
// When: the run's tables are worked off at the root-start table
// Then: only the reclaimed run's record goes
#[test]
fn the_reclaimed_runs_root_start_is_deleted_and_no_other() {
    let db = crate::Database::open_in_memory().unwrap();
    db.conn
        .execute_batch(
            "INSERT INTO thread_root_starts(run_id,thread_id,intake_generation,created_at_ns)
             VALUES ('dead','t',NULL,1),('live','t','i0000000000000001-1',1);",
        )
        .unwrap();
    let (work, cursor) = step(&db.conn);
    assert_eq!(work.rows, 1);
    assert_eq!(
        db.conn
            .query_row(
                "SELECT group_concat(run_id) FROM thread_root_starts",
                [],
                |r| { r.get::<_, String>(0) }
            )
            .unwrap(),
        "live"
    );
    assert_eq!(cursor.table_idx, index_of_root_starts());
}

// Given: a database laid out as before v119, which has no such table
// When: the run's tables are worked off at that table
// Then: the table is skipped and the cursor moves on
#[test]
fn a_database_laid_out_before_the_table_skips_it() {
    let db = crate::Database::open_in_memory().unwrap();
    db.conn
        .execute_batch(include_str!("../../../undo/undo_v119.sql"))
        .unwrap();
    let (work, cursor) = step(&db.conn);
    assert_eq!(work.rows, 0);
    assert_eq!(cursor.table_idx, index_of_root_starts() + 1);
}
