use super::apply_up_to;
use rusqlite::Connection;

// Given: a v111 database with a suppressed recovery episode of a lane destination
// When: v112 is applied, the episode's notice is marked used up, and the migration is undone
// Then: the earlier episode is exactly what it was with the mark clear, the mark takes only 0 or 1,
//       and the undo drops the column and leaves the episode alone
#[test]
fn upgrading_a_v111_database_keeps_every_episode_with_its_notice_unused() {
    let db = Connection::open_in_memory().unwrap();
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    apply_up_to(&db, 111).unwrap();
    db.execute_batch(
        "INSERT INTO lane_delivery_destinations(thread_id) VALUES ('lane-thread');
         INSERT INTO lane_recovery_episodes(episode_id,destination_thread_id,saved_root_run_id,stable_recovery_target,attempts,state,last_failure_class,revision)
           VALUES ('lr-old','lane-thread','run-1','snapshot:1',1,'suppressed','activated_claim_requires_chat_resume',2);",
    )
    .unwrap();
    apply_up_to(&db, 112).unwrap();
    assert_eq!(count("PRAGMA user_version"), 112);
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM lane_recovery_episodes WHERE episode_id='lr-old' AND notice_consumed=0 AND state='suppressed' AND attempts=1"
        ),
        1
    );
    assert!(
        db.execute("UPDATE lane_recovery_episodes SET notice_consumed=2", [])
            .is_err(),
        "the mark is 0 or 1"
    );
    db.execute_batch("UPDATE lane_recovery_episodes SET notice_consumed=1")
        .unwrap();
    assert_eq!(
        count("SELECT COUNT(*) FROM lane_recovery_episodes WHERE notice_consumed=1"),
        1
    );

    db.execute_batch(include_str!("../../undo/undo_v112.sql"))
        .unwrap();
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM pragma_table_info('lane_recovery_episodes') WHERE name='notice_consumed'"
        ),
        0
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM lane_recovery_episodes WHERE episode_id='lr-old' AND state='suppressed'"
        ),
        1
    );
}
