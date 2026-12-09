use super::apply_up_to;
use rusqlite::Connection;

// Given: a v109 database with a deletion ledger, a reply ledger, a pending notice and a stop
// When: v110 is applied, role rows and a notice with an author are written, and the migration is undone
// Then: every earlier row is exactly what it was, the role ledger starts empty with its own checks
//       (the states, one request per member and role, one stop per bot and guild), a notice has an
//       author column that is empty for the old row, and the undo leaves the earlier rows alone
#[test]
fn upgrading_a_v109_database_keeps_every_row_and_adds_an_empty_role_ledger() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    apply_up_to(&db, 109).unwrap();
    db.execute_batch(
        "INSERT INTO discord_delete_attempts(bot_user_id,channel_id,target_channel_id,generation,policy,target_message_id,call_id,state,core_epoch,reserved_at,settled_at)
           VALUES ('300','200','200',4,5,'901','c1','unknown','core-old',1000,1001);
         INSERT INTO discord_delete_pause(bot_user_id,channel_id,reason,paused_at) VALUES ('300','200','outcome_unknown',1002);
         INSERT INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id)
           VALUES ('discord:old','200',4,5,'901','general',0,'thread-1');",
    )
    .unwrap();
    apply_up_to(&db, 110).unwrap();
    assert_eq!(count("PRAGMA user_version"), 110);
    assert_eq!(
        count("SELECT COUNT(*) FROM discord_delete_attempts WHERE state='unknown'"),
        1
    );
    assert_eq!(count("SELECT COUNT(*) FROM discord_delete_pause"), 1);
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM discord_notices WHERE notification_id='discord:old' AND author_id IS NULL"
        ),
        1
    );
    assert_eq!(count("SELECT COUNT(*) FROM discord_role_attempts"), 0);
    assert_eq!(count("SELECT COUNT(*) FROM discord_role_pause"), 0);
    assert!(
        db.execute(
            "INSERT INTO discord_role_attempts(bot_user_id,guild_id,member_id,role_id,assigned,channel_id,generation,policy,call_id,state,core_epoch,reserved_at)
               VALUES ('300','100','5','20',1,'200',4,5,'c','invented','core',1)",
            [],
        )
        .is_err(),
        "an attempt has one of five states"
    );
    db.execute_batch(
        "INSERT INTO discord_role_attempts(bot_user_id,guild_id,member_id,role_id,assigned,channel_id,generation,policy,call_id,core_epoch,reserved_at)
           VALUES ('300','100','5','20',1,'200',4,5,'c1','core',1);",
    )
    .unwrap();
    assert!(
        db.execute(
            "INSERT INTO discord_role_attempts(bot_user_id,guild_id,member_id,role_id,assigned,channel_id,generation,policy,call_id,core_epoch,reserved_at)
               VALUES ('301','100','5','20',0,'201',4,5,'c2','core',2)",
            [],
        )
        .is_err(),
        "one member and role has one request under way, whichever bot or parent asks"
    );
    db.execute_batch(
        "INSERT INTO discord_role_attempts(bot_user_id,guild_id,member_id,role_id,assigned,channel_id,generation,policy,call_id,core_epoch,reserved_at)
           VALUES ('300','100','6','20',0,'200',4,5,'c3','core',3);
         INSERT INTO discord_role_pause(bot_user_id,guild_id,reason,paused_at) VALUES ('300','100','forbidden',4);",
    )
    .unwrap();
    assert!(
        db.execute(
            "INSERT INTO discord_role_pause(bot_user_id,guild_id,reason,paused_at) VALUES ('300','100','forbidden',5)",
            [],
        )
        .is_err(),
        "one stop per bot and guild"
    );
    assert!(
        db.execute(
            "INSERT INTO discord_role_pause(bot_user_id,guild_id,reason,paused_at) VALUES ('300','101','invented',5)",
            [],
        )
        .is_err()
    );

    db.execute_batch(
        "INSERT INTO discord_role_quiet(guild_id,channel_id,member_id,role_id,from_ms,opened_by)
           VALUES ('100','200','5','20',1000,1);",
    )
    .unwrap();
    assert!(
        db.execute(
            "INSERT INTO discord_role_quiet(guild_id,channel_id,member_id,role_id,from_ms,opened_by)
               VALUES ('100','200','5','20',2000,2)",
            [],
        )
        .is_err(),
        "a person has one open quiet period per channel and role"
    );
    assert!(
        db.execute(
            "INSERT INTO discord_role_quiet(guild_id,channel_id,member_id,role_id,from_ms,until_ms,opened_by)
               VALUES ('100','201','5','20',2000,1000,3)",
            [],
        )
        .is_err(),
        "a period does not end before it begins"
    );
    db.execute_batch("UPDATE discord_role_quiet SET until_ms=1500")
        .unwrap();
    db.execute_batch(
        "INSERT INTO discord_role_quiet(guild_id,channel_id,member_id,role_id,from_ms,opened_by)
           VALUES ('100','200','5','20',2000,2);",
    )
    .unwrap();

    db.execute_batch(include_str!("../../undo/undo_v110.sql"))
        .unwrap();
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('discord_role_attempts','discord_role_attempt_channels','discord_role_pause','discord_role_quiet')"
        ),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM discord_delete_attempts WHERE state='unknown'"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM discord_notices WHERE notification_id='discord:old'"),
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM pragma_table_info('discord_notices') WHERE name='author_id'"),
        0
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM pragma_table_info('discord_threads') WHERE name IN ('creator_id','starter_id')"
        ),
        0
    );
}
