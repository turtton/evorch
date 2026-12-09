use super::apply_up_to;
use rusqlite::Connection;

// Given: a v110 database with a role ledger row and a notice
// When: v111 is applied, candidate rows are written, and the migration is undone
// Then: every earlier row is exactly what it was, the candidate tables start empty with their own
//       checks (the states, one route per intake, one live candidate per message, one receipt per
//       candidate, one row per outcome word), and the undo leaves the earlier rows alone
#[test]
fn upgrading_a_v110_database_keeps_every_row_and_adds_an_empty_candidate_ledger() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    apply_up_to(&db, 110).unwrap();
    db.execute_batch(
        "INSERT INTO discord_role_attempts(bot_user_id,guild_id,member_id,role_id,assigned,channel_id,generation,policy,call_id,core_epoch,reserved_at)
           VALUES ('300','100','5','20',1,'200',4,5,'c1','core',1);
         INSERT INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id)
           VALUES ('discord:old','200',4,5,'901','general',0,'thread-1');",
    )
    .unwrap();
    apply_up_to(&db, 111).unwrap();
    assert_eq!(count("PRAGMA user_version"), 111);
    assert_eq!(count("SELECT COUNT(*) FROM discord_role_attempts"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM discord_notices"), 1);
    for table in [
        "discord_candidate_routes",
        "discord_candidates",
        "discord_candidate_posts",
        "discord_candidate_receipts",
        "discord_candidate_outcomes",
        "discord_candidate_budget",
    ] {
        assert_eq!(
            count(&format!("SELECT COUNT(*) FROM {table}")),
            0,
            "{table}"
        );
    }

    db.execute_batch(
        "INSERT INTO discord_candidate_routes(project_key,service,intake_thread,lead_thread,revision)
           VALUES ('/work','discord','intake','lead',1);
         INSERT INTO discord_candidates(candidate_id,project_key,service,intake_thread,intake_run_id,route_revision,lead_thread,enqueued_at)
           VALUES ('dcand-1','/work','discord','intake','run-i',1,'lead',10);
         INSERT INTO discord_candidate_posts(candidate_id,intake_thread,guild_id,channel_id,thread_id,message_id,author_id,generation,policy,subscription)
           VALUES ('dcand-1','intake','100','200','','900','5',1,1,0);
         INSERT INTO discord_candidate_receipts(candidate_id,lead_thread,lead_run_id,received_at) VALUES ('dcand-1','lead','run-l',11);
         INSERT INTO discord_candidate_outcomes(candidate_id,outcome,recorded_at) VALUES ('dcand-1','accepted',12);
         INSERT INTO discord_candidate_budget(project_key) VALUES ('/work');",
    )
    .unwrap();
    let refused = |sql: &str, why: &str| {
        assert!(db.execute(sql, []).is_err(), "{why}");
    };
    refused(
        "INSERT INTO discord_candidate_routes(project_key,service,intake_thread,lead_thread,revision) VALUES ('/work','discord','intake','other',2)",
        "one route per intake",
    );
    refused(
        "INSERT INTO discord_candidate_routes(project_key,service,intake_thread,lead_thread,revision) VALUES ('/work','github','x','lead',1)",
        "Discord is the only service",
    );
    refused(
        "INSERT INTO discord_candidate_routes(project_key,service,intake_thread,lead_thread,revision) VALUES ('/work','discord','y','lead',0)",
        "a revision starts at 1",
    );
    refused(
        "INSERT INTO discord_candidates(candidate_id,project_key,service,intake_thread,intake_run_id,route_revision,lead_thread,state,enqueued_at) VALUES ('dcand-2','/work','discord','intake','run-i',1,'lead','invented',1)",
        "a candidate has one of four states",
    );
    refused(
        "INSERT INTO discord_candidates(candidate_id,project_key,service,intake_thread,intake_run_id,route_revision,lead_thread,state,enqueued_at) VALUES ('dcand-2','/work','discord','intake','run-i',1,'lead','reserved',1)",
        "a reservation names the core that made it",
    );
    refused(
        "INSERT INTO discord_candidates(candidate_id,project_key,service,intake_thread,intake_run_id,route_revision,lead_thread,enqueued_at) VALUES ('dcand-1','/work','discord','intake','run-i',1,'lead',1)",
        "a candidate ID is used once",
    );
    refused(
        "INSERT INTO discord_candidate_posts(candidate_id,intake_thread,guild_id,channel_id,thread_id,message_id,author_id,generation,policy,subscription) VALUES ('dcand-2','intake','100','200','','900','5',1,1,0)",
        "a message has one live candidate",
    );
    refused(
        "INSERT INTO discord_candidate_receipts(candidate_id,lead_thread,lead_run_id,received_at) VALUES ('dcand-1','lead','run-other',13)",
        "one receipt per candidate",
    );
    refused(
        "INSERT INTO discord_candidate_outcomes(candidate_id,outcome,recorded_at) VALUES ('dcand-1','accepted',13)",
        "one row per outcome word",
    );
    refused(
        "INSERT INTO discord_candidate_outcomes(candidate_id,outcome,recorded_at) VALUES ('dcand-1','finished',13)",
        "an outcome is one of three words",
    );
    refused(
        "INSERT INTO discord_candidate_outcomes(candidate_id,outcome,recorded_at,delivered_at) VALUES ('dcand-1','completed',13,14)",
        "a delivery names the run that took it",
    );

    db.execute_batch(include_str!("../../undo/undo_v111.sql"))
        .unwrap();
    assert_eq!(
        count("SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'discord_candidate%'"),
        0
    );
    assert_eq!(count("SELECT COUNT(*) FROM discord_role_attempts"), 1);
    assert_eq!(
        count("SELECT COUNT(*) FROM discord_notices WHERE notification_id='discord:old'"),
        1
    );
}
