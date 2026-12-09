use super::apply_up_to;
use rusqlite::Connection;

// Given: a v112 database with a candidate
// When: v113 is applied, a source is written and the migration is undone
// Then: the candidate is exactly what it was, the new table starts empty and keeps one source per
//       candidate with a position that is not negative, and the undo leaves the candidate alone
#[test]
fn upgrading_a_v112_database_keeps_the_candidates_and_adds_an_empty_source_table() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    apply_up_to(&db, 112).unwrap();
    db.execute_batch(
        "INSERT INTO discord_candidate_routes(project_key,service,intake_thread,lead_thread,revision)
           VALUES ('/work','discord','intake','lead',1);
         INSERT INTO discord_candidates(candidate_id,project_key,service,intake_thread,intake_run_id,route_revision,lead_thread,enqueued_at)
           VALUES ('dcand-1','/work','discord','intake','run-i',1,'lead',10);",
    )
    .unwrap();
    apply_up_to(&db, 113).unwrap();
    assert_eq!(count("PRAGMA user_version"), 113);
    assert_eq!(count("SELECT COUNT(*) FROM discord_candidates"), 1);
    assert_eq!(count("SELECT COUNT(*) FROM discord_candidate_sources"), 0);

    db.execute(
        "INSERT INTO discord_candidate_sources(candidate_id,call_id,result_ordinal,result_block,element,match_ref)
           VALUES ('dcand-1','call-1',3,0,2,'ref')",
        [],
    )
    .unwrap();
    for (sql, why) in [
        (
            "INSERT INTO discord_candidate_sources(candidate_id,call_id,result_ordinal,result_block,element,match_ref) VALUES ('dcand-1','call-2',1,0,0,'r')",
            "one source per candidate",
        ),
        (
            "INSERT INTO discord_candidate_sources(candidate_id,call_id,result_ordinal,result_block,element,match_ref) VALUES ('dcand-2','call-2',-1,0,0,'r')",
            "no negative position",
        ),
    ] {
        assert!(db.execute(sql, []).is_err(), "{why}");
    }

    db.execute_batch(include_str!("../../undo/undo_v113.sql"))
        .unwrap();
    assert_eq!(
        count("SELECT COUNT(*) FROM sqlite_master WHERE name='discord_candidate_sources'"),
        0
    );
    assert_eq!(count("SELECT COUNT(*) FROM discord_candidates"), 1);
}
