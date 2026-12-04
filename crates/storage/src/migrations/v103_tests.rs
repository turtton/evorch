use super::apply_up_to;
use rusqlite::Connection;

// Given: a database at v102 (the history index rebuilt under reducer version 8) that holds
//        history state of its own
// When: v103 is applied and then undone
// Then: the reply ledger tables appear empty, the v102 data is untouched, and the undo
//       leaves exactly the v102 schema, so the two migrations stay independent
#[test]
fn upgrading_a_v102_database_adds_the_reply_ledger_and_undo_restores_v102() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let tables = || {
        count(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('discord_reply_attempts','discord_reply_pause')",
        )
    };
    apply_up_to(&db, 102).unwrap();
    db.execute(
        "INSERT INTO events(schema_version,monotonic_ns,wall_clock_ns,kind,subkind,run_id,payload) VALUES (1,0,0,'compaction','Compacted','r','{}')",
        [],
    )
    .unwrap();
    let reducer = || count("SELECT reducer_version FROM history_control");
    assert_eq!(reducer(), 8);
    assert_eq!(tables(), 0);

    apply_up_to(&db, 103).unwrap();
    assert_eq!(tables(), 2);
    assert_eq!(count("SELECT COUNT(*) FROM discord_reply_attempts"), 0);
    assert_eq!(count("SELECT COUNT(*) FROM discord_reply_pause"), 0);
    assert_eq!(reducer(), 8);
    assert_eq!(count("SELECT COUNT(*) FROM events WHERE run_id='r'"), 1);
    assert_eq!(count("PRAGMA user_version"), 103);

    db.execute_batch(include_str!("../../undo/undo_v103.sql"))
        .unwrap();
    assert_eq!(tables(), 0);
    assert_eq!(reducer(), 8, "v102 stays applied");
    assert_eq!(count("SELECT COUNT(*) FROM events WHERE run_id='r'"), 1);
}
