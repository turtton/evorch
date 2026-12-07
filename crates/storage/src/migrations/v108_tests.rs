use super::apply_up_to;
use rusqlite::Connection;

// Given: a v107 database with a scanned source, a pending notice and an intake thread that has been
//        deleted (tombstoned)
// When: v108 is applied, thread rows are written, and the migration is undone
// Then: the source and the notice keep their rows and become a source with no thread discovery
//       begun and a notice of a message, a thread row cannot be written for a tombstoned intake,
//       and the undo leaves the v107 columns
#[test]
fn upgrading_a_v107_database_keeps_notices_as_messages_and_undo_restores_v107() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let columns = |table: &str, column: &str| {
        count(&format!(
            "SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name='{column}'"
        ))
    };
    apply_up_to(&db, 107).unwrap();
    assert_eq!(columns("discord_scan_state", "thread_floor_ms"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM sqlite_master WHERE name='discord_threads'"),
        0
    );
    db.execute_batch(
        "INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy,initialized,cursor_message_id,floor_message_id)
           VALUES ('200','thread-a',4,5,1,'900','800');
         INSERT INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id)
           VALUES ('discord:n1','200',4,5,'901','general',0,'thread-a');",
    )
    .unwrap();

    apply_up_to(&db, 108).unwrap();
    assert_eq!(count("PRAGMA user_version"), 108);
    assert_eq!(columns("discord_scan_state", "thread_floor_ms"), 1);
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM discord_scan_state WHERE thread_floor_ms IS NULL AND cursor_message_id='900'"
        ),
        1,
        "discovery has not begun under the connection that was there"
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM discord_notices WHERE kind='message' AND thread_id IS NULL AND thread_ref IS NULL AND state='pending'"
        ),
        1
    );
    assert!(
        db.execute(
            "INSERT INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id,kind)
               VALUES ('discord:n2','200',4,5,'902','general',0,'thread-a','other')",
            [],
        )
        .is_err(),
        "a notice has one of two kinds"
    );
    db.execute_batch(
        "INSERT INTO discord_threads(channel_id,thread_id,generation,policy,destination_thread_id,state,subscribed,subscription)
           VALUES ('200','700',4,5,'thread-a','announced',1,1);",
    )
    .unwrap();
    assert!(
        db.execute(
            "INSERT INTO discord_threads(channel_id,thread_id,generation,policy,destination_thread_id,state)
               VALUES ('200','701',4,5,'thread-a','invented')",
            [],
        )
        .is_err(),
        "a thread has one of four states"
    );

    db.execute_batch(include_str!("../../undo/undo_v108.sql"))
        .unwrap();
    assert_eq!(columns("discord_scan_state", "thread_floor_ms"), 0);
    assert_eq!(columns("discord_notices", "kind"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM sqlite_master WHERE name='discord_threads'"),
        0
    );
    assert_eq!(count("SELECT COUNT(*) FROM discord_scan_state"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM discord_notices"), 1);
}
