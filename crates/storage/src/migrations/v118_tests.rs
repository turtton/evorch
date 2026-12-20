use super::{MIGRATIONS, apply_up_to};
use crate::Database;
use rusqlite::Connection;

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
}

fn lane(db: &Connection, id: &str) {
    db.execute(
        "INSERT INTO lanes(lane_id,thread_id,origin_thread_id,origin_run_id,creation_key,
          scope,lead_thread_id,policy,management_revision,brief_json,brief_revision,request_hash,
          start_seed,root_run_id,generation,created_at_ns,updated_at_ns,last_activity_at_ns)
         VALUES (?1,?1||'-thread','lead','lead-root',?1,'lane','lead','attached',1,'{}',1,'fixture',
          'seed',?1||'-run',1,1,1,1)",
        [id],
    )
    .unwrap();
}

/// A standing close row for `id`; `archive_at_ns` is the reason an explicit close wrote before v118.
fn close(db: &Connection, id: &str, archive_at_ns: Option<i64>) {
    db.execute(
        "INSERT INTO lane_closes(close_id,lane_id,kind,payload,archive_at_ns)
         VALUES (?1||'-close',?1,'lead_closed','{}',?2)",
        rusqlite::params![id, archive_at_ns],
    )
    .unwrap();
    db.execute(
        "UPDATE lanes SET current_close_id=?1||'-close' WHERE lane_id=?1",
        [id],
    )
    .unwrap();
}

/// A close as v118 records it: the pointer and the grace start in one statement.
fn explicit_close(db: &Connection, id: &str, at_ns: i64) {
    db.execute(
        "INSERT INTO lane_closes(close_id,lane_id,kind,payload) VALUES (?1||'-close-'||?2,?1,'lead_closed','{}')",
        rusqlite::params![id, at_ns],
    )
    .unwrap();
    db.execute(
        "UPDATE lanes SET current_close_id=?1||'-close-'||?2,explicit_close_at_ns=?2 WHERE lane_id=?1",
        rusqlite::params![id, at_ns],
    )
    .unwrap();
}

fn latest() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    apply_up_to(&db, 118).unwrap();
    db
}

fn aborts(db: &Connection, sql: &str) -> bool {
    db.execute(sql, [])
        .is_err_and(|e| e.to_string().contains("grace start and archive decision"))
}

// Given: a v117 database with an explicit close that already archived the lane and a maintenance close
// When: it is migrated to v118 and the closes are cleared, and the migration is undone and applied again
// Then: the earlier close keeps its reason and archive, clearing it asks for a projection, and the
//       maintenance close does not; the undo removes the new columns and the migration applies again
#[test]
fn closes_from_before_v118_stay_archived_and_the_migration_undoes() {
    let db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    apply_up_to(&db, 117).unwrap();
    for id in ["old", "maint"] {
        lane(&db, id);
    }
    close(&db, "old", Some(42));
    close(&db, "maint", None);
    db.execute("UPDATE lanes SET close_projection_pending=0", [])
        .unwrap();

    apply_up_to(&db, 118).unwrap();

    let database = Database::from_connection(db);
    let old = database.close_projection("old").unwrap().unwrap();
    assert_eq!(old.archive_at_ns, Some(42));
    assert_eq!(
        database
            .close_projection("maint")
            .unwrap()
            .unwrap()
            .archive_at_ns,
        None
    );
    let db = database.conn;
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM lanes WHERE explicit_close_at_ns IS NOT NULL OR close_archived_at_ns IS NOT NULL"
        ),
        0,
        "no backfill: an old close has no grace start"
    );
    db.execute(
        "UPDATE lanes SET brief_revision=brief_revision+1 WHERE lane_id IN ('old','maint')",
        [],
    )
    .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT close_projection_pending FROM lanes WHERE lane_id='old'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT close_projection_pending FROM lanes WHERE lane_id='maint'"
        ),
        0
    );

    db.execute_batch(include_str!("../../undo/undo_v118.sql"))
        .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM pragma_table_info('lanes') WHERE name IN ('explicit_close_at_ns','close_archived_at_ns')"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('lane_close_archive_guard','pr_policy_lane_closed','lane_close_archive_due')"
        ),
        0
    );
    db.execute_batch(MIGRATIONS[117]).unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('lane_close_archive_guard','pr_policy_lane_closed','lane_close_archive_due')"
        ),
        3
    );
}

// Given: v118 lanes with a standing explicit close, a maintenance close and no close
// When: the grace columns and the close history are written directly
// Then: a standing close keeps its start and its single archive decision, a lane without an explicit
//       close cannot be given one, clearing the close clears both columns, and close history stays immutable
#[test]
fn a_standing_close_keeps_its_grace_start_and_single_archive_decision() {
    let db = latest();
    for id in ["a", "maint", "open"] {
        lane(&db, id);
    }
    explicit_close(&db, "a", 100);
    close(&db, "maint", None);

    assert!(aborts(
        &db,
        "UPDATE lanes SET explicit_close_at_ns=NULL WHERE lane_id='a'"
    ));
    assert!(aborts(
        &db,
        "UPDATE lanes SET explicit_close_at_ns=200 WHERE lane_id='a'"
    ));
    assert!(
        aborts(
            &db,
            "UPDATE lanes SET explicit_close_at_ns=1 WHERE lane_id='open'"
        ),
        "a lane without a close has no grace start"
    );
    assert!(
        aborts(
            &db,
            "UPDATE lanes SET close_archived_at_ns=5 WHERE lane_id='open'"
        ),
        "the archive decision needs a start"
    );
    assert!(
        aborts(
            &db,
            "UPDATE lanes SET close_archived_at_ns=5 WHERE lane_id='maint'"
        ),
        "a maintenance close has no grace start to archive after"
    );
    assert!(aborts(
        &db,
        "UPDATE lanes SET explicit_close_at_ns=300,close_archived_at_ns=300 WHERE lane_id='a'"
    ));

    db.execute(
        "UPDATE lanes SET close_archived_at_ns=500,close_projection_pending=1 WHERE lane_id='a'",
        [],
    )
    .unwrap();
    assert!(aborts(
        &db,
        "UPDATE lanes SET close_archived_at_ns=NULL WHERE lane_id='a'"
    ));
    assert!(aborts(
        &db,
        "UPDATE lanes SET close_archived_at_ns=600 WHERE lane_id='a'"
    ));
    assert!(aborts(
        &db,
        "UPDATE lanes SET explicit_close_at_ns=NULL WHERE lane_id='a'"
    ));
    assert_eq!(
        count(
            &db,
            "SELECT close_archived_at_ns FROM lanes WHERE lane_id='a'"
        ),
        500
    );

    db.execute("UPDATE lanes SET close_projection_pending=0", [])
        .unwrap();
    db.execute(
        "UPDATE lanes SET brief_revision=brief_revision+1 WHERE lane_id='a'",
        [],
    )
    .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM lanes WHERE lane_id='a' AND current_close_id IS NULL
               AND explicit_close_at_ns IS NULL AND close_archived_at_ns IS NULL AND close_projection_pending=1"
        ),
        1,
        "clearing an archived close clears both columns and asks for a projection"
    );

    explicit_close(&db, "a", 900);
    assert_eq!(
        count(
            &db,
            "SELECT explicit_close_at_ns FROM lanes WHERE lane_id='a'"
        ),
        900,
        "a new close starts a new grace period"
    );
    let archive_only = db.execute("UPDATE lane_closes SET archive_at_ns=1", []);
    assert!(
        archive_only
            .unwrap_err()
            .to_string()
            .contains("lane close history is immutable")
    );
    let payload = db.execute("UPDATE lane_closes SET payload='{\"x\":1}'", []);
    assert!(
        payload
            .unwrap_err()
            .to_string()
            .contains("lane close history is immutable")
    );
}

// Given: due lanes where the oldest has a tombstoned root run and a later one a tombstoned thread
// When: the probe and the writer pick the lane to archive
// Then: both skip the fenced lanes, agree on the next one, and the writer decides it once at a time
//       that is never before the close
#[test]
fn the_probe_and_the_writer_skip_fenced_lanes_and_agree() {
    let db = latest();
    for (id, at) in [
        ("dead-root", 10),
        ("ok", 20),
        ("dead-thread", 30),
        ("late", 40),
    ] {
        lane(&db, id);
        explicit_close(&db, id, at);
    }
    db.execute(
        "INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('dead-root-run','dead-root-thread','f')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO thread_tombstones VALUES ('dead-thread-thread','dead-thread-thread',2)",
        [],
    )
    .unwrap();
    let database = Database::from_connection(db);

    assert_eq!(database.due_lane_close(19).unwrap(), None);
    assert_eq!(database.due_lane_close(20).unwrap().as_deref(), Some("ok"));
    assert_eq!(
        crate::repo::lane_control::archive_due_close(&database.conn, 19, 1_000).unwrap(),
        None
    );
    assert_eq!(
        crate::repo::lane_control::archive_due_close(&database.conn, 100, 1_000)
            .unwrap()
            .as_deref(),
        Some("ok")
    );
    assert_eq!(
        count(
            &database.conn,
            "SELECT close_archived_at_ns FROM lanes WHERE lane_id='ok'"
        ),
        1_000
    );
    assert_eq!(
        count(
            &database.conn,
            "SELECT close_projection_pending FROM lanes WHERE lane_id='ok'"
        ),
        1
    );
    let projection = database.close_projection("ok").unwrap().unwrap();
    assert_eq!(projection.archive_at_ns, Some(1_000));
    assert_eq!(
        database.due_lane_close(100).unwrap().as_deref(),
        Some("late")
    );
    assert_eq!(
        crate::repo::lane_control::archive_due_close(&database.conn, 100, 5)
            .unwrap()
            .as_deref(),
        Some("late")
    );
    assert_eq!(
        count(
            &database.conn,
            "SELECT close_archived_at_ns FROM lanes WHERE lane_id='late'"
        ),
        40,
        "the decision is never dated before the close"
    );
    assert_eq!(database.due_lane_close(100).unwrap(), None);
}

fn link(db: &Connection, thread: &str, number: u32) {
    db.execute(
        "INSERT INTO thread_pull_requests(thread_id,provider,host,repository,number,origin,created_at_ns,link_revision) \
         VALUES (?1,'github','github.com','o/r',?2,'explicit',10,1)",
        rusqlite::params![thread, number],
    )
    .unwrap();
}

// Given: a full page of links held by explicit lane closes, then a page with a monitored and a held link
// When: the pages are read
// Then: the held page still advances the cursor and reports `full`, the next page returns the monitored
//       link together with `held`, and the plain listing leaves the held links out
#[test]
fn a_page_of_held_links_does_not_hide_the_links_behind_it() {
    let db = latest();
    for n in 0..201 {
        let id = format!("held-{n}");
        lane(&db, &id);
        explicit_close(&db, &id, 10);
        link(&db, &format!("{id}-thread"), n + 1);
    }
    link(&db, "watched", 1000);

    let first = crate::repo::pull_requests::classified_links(&db, 0, 200).unwrap();
    assert!(first.monitored.is_empty());
    assert!(first.held);
    assert!(first.full);
    assert_eq!(first.last_link_id, Some(200));

    let second = crate::repo::pull_requests::classified_links(&db, 200, 200).unwrap();
    assert_eq!(second.monitored.len(), 1);
    assert_eq!(second.monitored[0].thread_id, "watched");
    assert!(second.held);
    assert!(!second.full);
    assert_eq!(second.last_link_id, Some(202));

    let plain = crate::repo::pull_requests::active_links(&db, 0, 200).unwrap();
    assert_eq!(plain.len(), 1);
    assert_eq!(plain[0].thread_id, "watched");
}
