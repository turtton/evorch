use super::apply_up_to;
use rusqlite::Connection;

// Given: a database at v93 whose run state has been indexed
// When: v94 is applied and a compaction event is inserted, updated and deleted
// Then: the index is rebuilt under the new reducer version and the compaction event is
// watched like any other committed source; the undo restores the old watch set
#[test]
fn upgrade_and_undo_watch_the_compaction_event_without_modifying_events() {
    let db = Connection::open_in_memory().unwrap();
    let int = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let phase = || int("SELECT phase FROM history_run_state WHERE run_id='r'");
    let version = || int("SELECT reducer_version FROM history_control");
    let source = || int("SELECT source FROM history_run_state WHERE run_id='r'");
    let insert = || {
        db.execute(
            "INSERT INTO events(schema_version,monotonic_ns,wall_clock_ns,kind,subkind,run_id,payload) VALUES (1,0,0,'compaction','Compacted','r','{}')",
            [],
        )
        .unwrap()
    };
    apply_up_to(&db, 93).unwrap();
    insert();
    db.execute_batch("INSERT INTO history_run_state(run_id,phase,source,applied,generation,checkpoint) VALUES ('r',2,1,1,1,1);").unwrap();
    let before = source();
    insert();
    assert_eq!(source(), before, "v93 does not watch compaction events");

    apply_up_to(&db, 94).unwrap();
    assert_eq!(version(), crate::history::index::REDUCER_VERSION);
    assert_eq!(phase(), 0);
    assert_eq!(
        int("SELECT COUNT(*) FROM events WHERE id=1 AND payload='{}'"),
        1
    );
    let before = source();
    insert();
    assert_eq!(source(), before + 1);
    db.execute("UPDATE events SET wall_clock_ns=1 WHERE id=3", [])
        .unwrap();
    assert_eq!(source(), before + 3);
    db.execute("DELETE FROM events WHERE id=3", []).unwrap();
    assert_eq!(source(), before + 4);

    db.execute_batch("UPDATE history_run_state SET phase=2;")
        .unwrap();
    db.execute_batch(include_str!("../../undo/undo_v94.sql"))
        .unwrap();
    assert_eq!(version(), 6);
    assert_eq!(phase(), 0);
    let before = source();
    insert();
    db.execute_batch(
        "UPDATE events SET wall_clock_ns=1 WHERE id=4; DELETE FROM events WHERE id=4;",
    )
    .unwrap();
    assert_eq!(source(), before);
}
