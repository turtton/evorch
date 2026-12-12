use super::apply_up_to;
use rusqlite::Connection;

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
}

fn link(db: &Connection, thread: &str, number: u32, revision: u32) {
    db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision) \
         VALUES (?1,'github','github.com','o/r',?2,'explicit',10,?3)",
        rusqlite::params![thread, number, revision],
    )
    .unwrap();
}

fn automatic(
    db: &Connection,
    thread: &str,
    number: u32,
    source: (Option<&str>, Option<&str>),
) -> rusqlite::Result<usize> {
    db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision,source_run_id,source_call_id) \
         VALUES (?1,'github','github.com','o/r',?2,'automatic',10,?3,?4,?5)",
        rusqlite::params![thread, number, number, source.0, source.1],
    )
}

// Given: a v116 database with an ended link, a local HEAD, a link id sequence above its
//        largest id (a row was deleted) and a tombstoned thread
// When: v117 is applied
// Then: rows, link ids, the local HEAD and the sequence are as they were, the sequence is not
//       reused, and the tombstone fence still refuses a write of the dead thread
#[test]
fn upgrading_a_v116_database_keeps_the_links_and_the_id_sequence() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 116).unwrap();
    link(&db, "t1", 1, 1);
    db.execute(
        "UPDATE thread_pull_requests SET superseded_at_ns=20,end_reason='unlinked',end_revision=2 WHERE link_id=1",
        [],
    )
    .unwrap();
    link(&db, "t1", 2, 3);
    db.execute(
        "UPDATE thread_pull_requests SET local_head_sha='abc',local_head_observed_at_ns=77 WHERE link_id=2",
        [],
    )
    .unwrap();
    link(&db, "t2", 3, 1);
    db.execute("DELETE FROM thread_pull_requests WHERE link_id=3", [])
        .unwrap();
    db.execute(
        "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('dead','f',1)",
        [],
    )
    .unwrap();
    apply_up_to(&db, 117).unwrap();
    assert_eq!(count(&db, "PRAGMA user_version"), 117);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM thread_pull_requests"), 2);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_pull_requests WHERE link_id=1 AND end_reason='unlinked' AND source_call_id IS NULL"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_pull_requests WHERE link_id=2 AND local_head_sha='abc' AND local_head_observed_at_ns=77"
        ),
        1
    );
    link(&db, "t2", 4, 1);
    assert_eq!(
        count(&db, "SELECT MAX(link_id) FROM thread_pull_requests"),
        4,
        "the id of the deleted link is not handed out again"
    );
    let dead = db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision) \
         VALUES ('dead','github','github.com','o/r',9,'explicit',10,1)",
        [],
    );
    assert!(dead.is_err());
}

// Given: a v117 database
// When: automatic links are written
// Then: an automatic link must name its call, only an automatic link may, a run is never named
//       alone, the source cannot change afterwards and a deleted run cannot be named
#[test]
fn an_automatic_link_names_its_call_and_nothing_else_does() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 117).unwrap();
    assert_eq!(
        automatic(&db, "t1", 1, (Some("run-1"), Some("call-1"))).unwrap(),
        1
    );
    assert!(automatic(&db, "t1", 2, (None, None)).is_err());
    assert!(automatic(&db, "t1", 3, (Some("run-1"), None)).is_err());
    let explicit_with_source = db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision,source_run_id,source_call_id) \
         VALUES ('t1','github','github.com','o/r',4,'explicit',10,4,'run-1','call-1')",
        [],
    );
    assert!(explicit_with_source.is_err());
    let moved = db.execute(
        "UPDATE thread_pull_requests SET source_call_id='call-2' WHERE link_id=1",
        [],
    );
    assert!(moved.is_err());
    db.execute(
        "UPDATE thread_pull_requests SET superseded_at_ns=30,end_reason='relinked',end_revision=2 WHERE link_id=1",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('run-dead','t1','f')",
        [],
    )
    .unwrap();
    assert!(automatic(&db, "t1", 5, (Some("run-dead"), Some("call-1"))).is_err());
}

// Given: a v117 database with an automatic link and an inherited one
// When: the migration is undone
// Then: the origin is not wide any more, the automatic link stays as an explicit one and the
//       link-ended trigger still ends the policy of its pull request
#[test]
fn undoing_v117_restores_the_narrow_origin() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 117).unwrap();
    automatic(&db, "t1", 1, (Some("run-1"), Some("call-1"))).unwrap();
    db.execute_batch(include_str!("../../undo/undo_v117.sql"))
        .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM thread_pull_requests WHERE origin='explicit' AND link_id=1"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM pragma_table_info('thread_pull_requests') WHERE name LIKE 'source_%'"
        ),
        0
    );
    assert!(automatic(&db, "t1", 2, (None, None)).is_err());
    db.execute_batch(
        "INSERT INTO pr_auto_fix_state(pr_key,enabled,destination_thread_id,link_revision,policy_revision) VALUES ('[\"github\",\"github.com\",\"o/r\",1]',1,'t1',1,1);
         UPDATE thread_pull_requests SET superseded_at_ns=30,end_reason='unlinked',end_revision=3 WHERE link_id=1;",
    )
    .unwrap();
    assert_eq!(count(&db, "SELECT enabled FROM pr_auto_fix_state"), 0);
}
