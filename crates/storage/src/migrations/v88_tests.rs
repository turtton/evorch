use super::apply_up_to;
use rusqlite::Connection;

fn names(db: &Connection, kind: &str, pattern: &str) -> Vec<String> {
    db.prepare("SELECT name FROM sqlite_master WHERE type = ?1 AND name LIKE ?2 ORDER BY name")
        .unwrap()
        .query_map([kind, pattern], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn insert_block(db: &Connection, ordinal: i64, text: &str) -> i64 {
    db.query_row(
        "INSERT INTO conversation_blocks(run_id, source_kind, source_key, ordinal, block_index, \
         role, kind, truncated, hash, text) \
         VALUES ('run', 'message', ?1, ?2, 0, 'user', 'text', 0, 'h', ?3) RETURNING id",
        rusqlite::params![format!("{ordinal}:0"), ordinal, text],
        |row| row.get(0),
    )
    .unwrap()
}

fn text_of(db: &Connection, id: i64) -> Option<String> {
    db.query_row(
        "SELECT text FROM conversation_blocks WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .ok()
}

#[test]
fn the_full_text_index_goes_with_its_triggers_and_blocks_stay_writable() {
    // Given: a v87 store with indexed blocks and a live trigram table.
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 87).unwrap();
    let first = insert_block(&db, 0, "kept across the migration");
    let second = insert_block(&db, 1, "rewritten later");
    assert_eq!(names(&db, "table", "conversation_fts%").len(), 4);
    assert_eq!(names(&db, "trigger", "conversation_blocks_%").len(), 3);

    // When: v88 is applied.
    apply_up_to(&db, 88).unwrap();

    // Then: the virtual table, its shadow tables and the sync triggers are gone, while
    // the blocks and the guard triggers of other migrations remain.
    assert!(names(&db, "table", "conversation_fts%").is_empty());
    assert!(names(&db, "trigger", "conversation_blocks_%").is_empty());
    assert_eq!(
        names(&db, "trigger", "fence_conversation_blocks_%").len(),
        2
    );
    assert_eq!(
        text_of(&db, first).as_deref(),
        Some("kept across the migration")
    );

    // And: insert, text update and delete of blocks all still work.
    let third = insert_block(&db, 2, "written after the migration");
    db.execute(
        "UPDATE conversation_blocks SET text = 'rewritten' WHERE id = ?1",
        [second],
    )
    .unwrap();
    assert_eq!(text_of(&db, second).as_deref(), Some("rewritten"));
    db.execute("DELETE FROM conversation_blocks WHERE id = ?1", [first])
        .unwrap();
    assert_eq!(text_of(&db, first), None);
    assert_eq!(
        text_of(&db, third).as_deref(),
        Some("written after the migration")
    );
}

#[test]
fn undo_restores_a_searchable_index_over_the_surviving_blocks() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 88).unwrap();
    insert_block(&db, 0, "undo should index this sentence");

    db.execute_batch(include_str!("../../undo/undo_v88.sql"))
        .unwrap();

    let hits: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM conversation_fts WHERE conversation_fts MATCH '\"sentence\"'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(hits, 1);
    db.execute("DELETE FROM conversation_blocks", []).unwrap();
    db.execute(
        "INSERT INTO conversation_fts(conversation_fts) VALUES('integrity-check')",
        [],
    )
    .unwrap();
}
