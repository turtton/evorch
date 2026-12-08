use super::apply_up_to;
use rusqlite::Connection;

// Given: a v108 database whose reply ledger holds a reserved attempt of another core, a sent attempt, an
//        attempt of unknown outcome and a stop
// When: v109 is applied, deletion rows are written, and the migration is undone
// Then: the reply rows are exactly what they were (a reservation stays a reservation, a send stays a
//       send, the stop stays), the deletion ledger starts empty with its own checks, and the undo
//       leaves the reply rows alone
#[test]
fn upgrading_a_v108_database_keeps_every_reply_row_and_adds_an_empty_deletion_ledger() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    apply_up_to(&db, 108).unwrap();
    db.execute_batch(
        "INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,core_epoch,reserved_at)
           VALUES ('300','200',4,5,'901','d1','auto','core-old',1000);
         INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,state,core_epoch,reserved_at,settled_at)
           VALUES ('300','200',4,5,'902','d2','auto','sent','core-old',2000,2001);
         INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,state,core_epoch,reserved_at,settled_at)
           VALUES ('300','200',4,5,'903','d3','confirmed','unknown','core-old',3000,3001);
         INSERT INTO discord_reply_pause(bot_user_id,channel_id,reason,paused_at) VALUES ('300','200','forbidden',4000);",
    )
    .unwrap();
    let replies = || -> Vec<(String, String, String, i64)> {
        db.prepare(
            "SELECT target_message_id,mode,state,reserved_at FROM discord_reply_attempts ORDER BY attempt_id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    };
    let before = replies();
    assert_eq!(before.len(), 3);

    apply_up_to(&db, 109).unwrap();
    assert_eq!(count("PRAGMA user_version"), 109);
    assert_eq!(replies(), before);
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM discord_reply_pause WHERE reason='forbidden' AND paused_at=4000"
        ),
        1
    );
    assert_eq!(count("SELECT COUNT(*) FROM discord_delete_attempts"), 0);
    assert_eq!(count("SELECT COUNT(*) FROM discord_delete_pause"), 0);
    assert!(
        db.execute(
            "INSERT INTO discord_delete_attempts(bot_user_id,channel_id,target_channel_id,generation,policy,target_message_id,call_id,state,core_epoch,reserved_at)
               VALUES ('300','200','200',4,5,'901','c','invented','core',1)",
            [],
        )
        .is_err(),
        "a deletion has one of four states"
    );
    db.execute_batch(
        "INSERT INTO discord_delete_attempts(bot_user_id,channel_id,target_channel_id,generation,policy,target_message_id,call_id,core_epoch,reserved_at)
           VALUES ('300','200','700','4','5','901','c','core',1);",
    )
    .unwrap();
    assert!(
        db.execute(
            "INSERT INTO discord_delete_attempts(bot_user_id,channel_id,target_channel_id,generation,policy,target_message_id,call_id,core_epoch,reserved_at)
               VALUES ('300','200','700',4,5,'901','c2','core',2)",
            [],
        )
        .is_err(),
        "one message of one channel has one deletion under way"
    );
    db.execute_batch(
        "INSERT INTO discord_delete_attempts(bot_user_id,channel_id,target_channel_id,generation,policy,target_message_id,call_id,core_epoch,reserved_at)
           VALUES ('300','200','200',4,5,'901','c3','core',3);",
    )
    .unwrap();

    db.execute_batch(include_str!("../../undo/undo_v109.sql"))
        .unwrap();
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('discord_delete_attempts','discord_delete_pause')"
        ),
        0
    );
    assert_eq!(replies(), before);
}
