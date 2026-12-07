use super::apply_up_to;
use rusqlite::Connection;

// Given: a v106 database with a positioned source, an unpositioned one and a pending notice
// When: v107 is applied and then undone
// Then: the positioned source loses its position and is marked incomplete (a position of the
//       earlier layout is discarded, never read as an empty channel), nothing else changes, and
//       the undo leaves the v106 columns
#[test]
fn upgrading_a_v106_database_discards_positions_that_have_no_floor_and_undo_restores_v106() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let has_floor = || {
        count(
            "SELECT COUNT(*) FROM pragma_table_info('discord_scan_state') WHERE name='floor_message_id'",
        )
    };
    apply_up_to(&db, 106).unwrap();
    assert_eq!(has_floor(), 0);
    db.execute_batch(
        "INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy,initialized,cursor_message_id,scan_upper_message_id,scan_before_message_id,unattended_batches)
           VALUES ('200','thread-a',4,5,1,'900','950','930',3);
         INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy,initialized)
           VALUES ('201','thread-a',6,7,0);
         INSERT INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id)
           VALUES ('discord:n1','200',4,5,'901','general',0,'thread-a');",
    )
    .unwrap();

    apply_up_to(&db, 107).unwrap();
    assert_eq!(has_floor(), 1);
    assert_eq!(count("PRAGMA user_version"), 107);
    let row = |channel: &str| {
        db.query_row(
            "SELECT initialized,cursor_message_id,scan_upper_message_id,scan_before_message_id,sync_incomplete,floor_message_id,generation,policy FROM discord_scan_state WHERE channel_id=?1",
            [channel],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(row("200"), (0, None, None, None, 1, None, 4, 5));
    assert_eq!(row("201"), (0, None, None, None, 0, None, 6, 7));
    // Nothing of the earlier layout is closed to scanners: only the host's retirement does that.
    assert_eq!(
        count("SELECT COUNT(*) FROM discord_scan_state WHERE retired_through=0"),
        2
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM discord_notices WHERE state='pending'"),
        1
    );
    // The count the rows of the earlier layout held is now the intake's own.
    assert_eq!(
        count(
            "SELECT unattended_batches FROM discord_intake_attention WHERE destination_thread_id='thread-a'"
        ),
        3
    );
    assert_eq!(count("SELECT COUNT(*) FROM discord_intake_attention"), 1);
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM pragma_table_info('discord_scan_state') WHERE name='unattended_batches'"
        ),
        0
    );

    db.execute_batch(include_str!("../../undo/undo_v107.sql"))
        .unwrap();
    assert_eq!(has_floor(), 0);
    assert_eq!(count("SELECT COUNT(*) FROM discord_scan_state"), 2);
    assert_eq!(
        count("SELECT MAX(unattended_batches) FROM discord_scan_state"),
        3
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM sqlite_master WHERE name='discord_intake_attention'"),
        0
    );
}
