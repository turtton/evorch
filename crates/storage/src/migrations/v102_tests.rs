use super::apply_up_to;
use rusqlite::Connection;

// Given: a database at v101 whose run state has been indexed under reducer version 7
// When: v102 is applied and then undone
// Then: the index is invalidated and rebuilt under the new reducer version while the source
//       events stay as they were; the undo restores the old version and invalidates again
#[test]
fn upgrade_and_undo_rebuild_the_index_without_modifying_events() {
    let db = Connection::open_in_memory().unwrap();
    let int = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let phase = || int("SELECT phase FROM history_run_state WHERE run_id='r'");
    let version = || int("SELECT reducer_version FROM history_control");
    let generation = || int("SELECT generation FROM history_run_state WHERE run_id='r'");
    apply_up_to(&db, 101).unwrap();
    db.execute(
        "INSERT INTO events(schema_version,monotonic_ns,wall_clock_ns,kind,subkind,run_id,payload) VALUES (1,0,0,'compaction','Compacted','r','{}')",
        [],
    )
    .unwrap();
    // The event is watched at v101, so the run has its state row; mark it indexed.
    db.execute_batch("UPDATE history_run_state SET phase=2 WHERE run_id='r';")
        .unwrap();
    assert_eq!(version(), 7);
    let before = generation();

    apply_up_to(&db, 102).unwrap();
    assert_eq!(version(), crate::history::index::REDUCER_VERSION);
    assert_eq!(version(), 8);
    assert_eq!(phase(), 0);
    assert!(generation() > before);
    assert_eq!(
        int("SELECT COUNT(*) FROM events WHERE id=1 AND payload='{}'"),
        1
    );

    db.execute_batch("UPDATE history_run_state SET phase=2;")
        .unwrap();
    db.execute_batch(include_str!("../../undo/undo_v102.sql"))
        .unwrap();
    assert_eq!(version(), 7);
    assert_eq!(phase(), 0);
    assert_eq!(
        int("SELECT COUNT(*) FROM events WHERE id=1 AND payload='{}'"),
        1
    );
}
