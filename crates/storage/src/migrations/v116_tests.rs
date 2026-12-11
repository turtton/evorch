use super::apply_up_to;
use rusqlite::Connection;

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
}

fn pr_key(number: u32) -> String {
    format!(r#"["github","github.com","o/r",{number}]"#)
}

fn link(db: &Connection, thread: &str, number: u32, revision: u32) {
    db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision) \
         VALUES (?1,'github','github.com','o/r',?2,'explicit',10,?3)",
        rusqlite::params![thread, number, revision],
    )
    .unwrap();
}

// Given: a v115 database with an active link and its local HEAD kept by the thread state, a
//        relink history, and a tombstoned thread with the same
// When: v116 is applied
// Then: rows, link ids and counters are as they were, the observation of the active link moves
//       onto its row, the state's columns are empty, and the tombstoned thread is left alone
#[test]
fn upgrading_a_v115_database_keeps_the_links_and_moves_the_local_head_onto_the_active_link() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 115).unwrap();
    link(&db, "t1", 1, 1);
    db.execute(
        "UPDATE thread_pull_requests SET superseded_at_ns=20,end_reason='relinked',end_revision=2 WHERE link_id=1",
        [],
    )
    .unwrap();
    link(&db, "t1", 2, 2);
    link(&db, "dead", 3, 1);
    db.execute_batch(
        "INSERT INTO thread_pull_request_state(thread_id,lifecycle_revision,local_head_link_revision,local_head_sha,local_head_observed_at_ns)
           VALUES ('t1',2,2,'abc',77), ('dead',1,1,'def',88);
         INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('dead','f',1);",
    )
    .unwrap();
    apply_up_to(&db, 116).unwrap();
    assert_eq!(count(&db, "PRAGMA user_version"), 116);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM thread_pull_requests"), 3);
    assert_eq!(
        count(&db, "SELECT MAX(link_id) FROM thread_pull_requests"),
        3
    );
    let head: (Option<String>, Option<i64>) = db
        .query_row(
            "SELECT local_head_sha,local_head_observed_at_ns FROM thread_pull_requests WHERE link_id=2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(head, (Some("abc".into()), Some(77)));
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_pull_requests WHERE link_id<>2 AND local_head_sha IS NOT NULL"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_pull_request_state WHERE thread_id='t1' AND local_head_sha IS NULL AND local_head_link_revision IS NULL AND local_head_observed_at_ns IS NULL"
        ),
        1
    );
    // The tombstone fence refuses every write, so the migration leaves that thread as it was.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_pull_request_state WHERE thread_id='dead' AND local_head_sha='def'"
        ),
        1
    );
    // A pair of columns is both set or both empty.
    assert!(
        db.execute(
            "UPDATE thread_pull_requests SET local_head_sha='x' WHERE link_id=2 AND 0",
            []
        )
        .is_ok()
    );
    assert!(
        db.execute(
            "UPDATE thread_pull_requests SET local_head_observed_at_ns=NULL WHERE link_id=2",
            []
        )
        .is_err()
    );
}

// Given: a v116 database
// When: a thread links a second pull request, and the same pull request again
// Then: the second pull request is accepted and the repeat is refused; an ended link frees its
//       pull request, and an ended link cannot take a local HEAD
#[test]
fn a_thread_can_hold_several_active_links_but_not_the_same_pull_request_twice() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 116).unwrap();
    link(&db, "t1", 1, 1);
    link(&db, "t1", 2, 2);
    let repeated = db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision) \
         VALUES ('t1','github','github.com','o/r',1,'explicit',10,3)",
        [],
    );
    assert!(repeated.is_err());
    db.execute(
        "UPDATE thread_pull_requests SET superseded_at_ns=30,end_reason='unlinked',end_revision=3 WHERE link_id=1",
        [],
    )
    .unwrap();
    link(&db, "t1", 1, 4);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_pull_requests WHERE superseded_at_ns IS NULL"
        ),
        2
    );
    assert!(
        db.execute(
            "UPDATE thread_pull_requests SET local_head_sha='a',local_head_observed_at_ns=1 WHERE link_id=1",
            []
        )
        .is_err(),
        "an ended link is immutable"
    );
}

// Given: a thread with two active links, each with a policy, a notice and a delivery row
// When: one link ends
// Then: the policy, notice and delivery row of that pull request are ended and those of the other
//       pull request are kept; the key the trigger builds is the key the code stores
#[test]
fn ending_one_link_ends_the_side_effects_of_that_pull_request_only() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 116).unwrap();
    link(&db, "t1", 1, 1);
    link(&db, "t1", 2, 2);
    for number in [1_u32, 2] {
        let key = pr_key(number);
        db.execute(
            "INSERT INTO pr_auto_fix_state(pr_key,enabled,destination_thread_id,link_revision,policy_revision) VALUES (?1,1,'t1',?2,1)",
            rusqlite::params![key, number],
        )
        .unwrap();
        db.execute(
            "INSERT INTO pr_notices(notice_id,pr_key,head_sha,mode,destination_thread_id,link_revision,policy_revision,budget_epoch,success_seq,phase,payload) \
             VALUES (?1,?2,'h','auto','t1',?3,1,0,1,'ready','p')",
            rusqlite::params![format!("n{number}"), key, number],
        )
        .unwrap();
        db.execute(
            "INSERT INTO lane_notifications(notification_id,source_kind,pr_key,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload) \
             VALUES (?1,'pull_request_checks_failed',?2,1,'pr_checks_failed','h','t1','t1','{}')",
            rusqlite::params![format!("n{number}"), key],
        )
        .unwrap();
    }
    db.execute(
        "UPDATE thread_pull_requests SET superseded_at_ns=30,end_reason='unlinked',end_revision=3 WHERE link_id=2",
        [],
    )
    .unwrap();
    let state = |sql: &str| count(&db, sql);
    assert_eq!(
        state(
            "SELECT enabled FROM pr_auto_fix_state WHERE pr_key='[\"github\",\"github.com\",\"o/r\",2]'"
        ),
        0
    );
    assert_eq!(
        state(
            "SELECT enabled FROM pr_auto_fix_state WHERE pr_key='[\"github\",\"github.com\",\"o/r\",1]'"
        ),
        1
    );
    assert_eq!(
        state("SELECT COUNT(*) FROM pr_notices WHERE phase='cancelled'"),
        1
    );
    assert_eq!(
        state("SELECT COUNT(*) FROM pr_notices WHERE phase='ready' AND notice_id='n1'"),
        1
    );
    assert_eq!(
        state(
            "SELECT COUNT(*) FROM lane_notifications WHERE state='obsolete' AND notification_id='n2'"
        ),
        1
    );
    assert_eq!(
        state(
            "SELECT COUNT(*) FROM lane_notifications WHERE state='pending' AND notification_id='n1'"
        ),
        1
    );
}

// Given: a v116 database
// When: the migration is undone
// Then: one active link per thread is enforced again and the link-ended trigger ends every
//       policy of the thread, as before
#[test]
fn undoing_v116_restores_the_single_active_link_and_the_wide_trigger() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 116).unwrap();
    link(&db, "t1", 1, 1);
    db.execute_batch(include_str!("../../undo/undo_v116.sql"))
        .unwrap();
    let columns = count(
        &db,
        "SELECT COUNT(*) FROM pragma_table_info('thread_pull_requests') WHERE name LIKE 'local_head%'",
    );
    assert_eq!(columns, 0);
    let second = db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision) \
         VALUES ('t1','github','github.com','o/r',2,'explicit',10,2)",
        [],
    );
    assert!(second.is_err());
    db.execute_batch(
        "INSERT INTO pr_auto_fix_state(pr_key,enabled,destination_thread_id,link_revision,policy_revision) VALUES ('other',1,'t1',1,1);
         UPDATE thread_pull_requests SET superseded_at_ns=30,end_reason='unlinked',end_revision=3 WHERE link_id=1;",
    )
    .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT enabled FROM pr_auto_fix_state WHERE pr_key='other'"
        ),
        0
    );
}
