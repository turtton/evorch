use rusqlite::{Connection, params};

use super::*;
use crate::repo::lane_delivery::queued_head;

const TABLE: &str = "lane_instruction_withdrawals";

fn apply_up_to(db: &Connection, last: usize) {
    let applied: usize = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    for (index, sql) in MIGRATIONS.iter().take(last).enumerate().skip(applied) {
        let version = index + 1;
        db.execute_batch(sql)
            .unwrap_or_else(|error| panic!("migration v{version}: {error}"));
        db.pragma_update(None, "user_version", version).unwrap();
    }
}

fn objects(db: &Connection) -> Vec<(String, String, String, Option<String>)> {
    db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn lane(db: &Connection, id: &str) {
    crate::repo::lanes::create(
        db,
        &crate::lanes::NewLane {
            lane_id: id.into(),
            thread_id: format!("thread-{id}"),
            origin_thread_id: "lead".into(),
            origin_run_id: "lead-root".into(),
            creation_key: format!("open-{id}"),
            brief: crate::lanes::LaneBrief {
                verification_requirements: Default::default(),
                objective: "task".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["test".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: crate::lanes::LanePolicy::Attached,
            },
            start_seed: "seed".into(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        },
    )
    .unwrap();
}

/// A queued instruction of `ledger`, accepted under revision 1, whose notice names
/// `notice_lane`, as a build before the withdrawal left it.
fn queued(db: &Connection, ledger: &str, seq: u64, id: &str, notice_lane: &str) {
    db.execute(
        "INSERT INTO lane_instructions(lane_id,instruction_seq,kind,operation_id,body,lead_thread_id,lead_root_run_id,accepted_management_revision,brief_revision_before,brief_revision_after,notification_id,created_at_ns)
         VALUES (?1,?2,'supplement',?3,'body','lead','lead-root',1,1,1,?3,1)",
        params![ledger, seq, id],
    )
    .unwrap();
    db.execute(
        "INSERT INTO lane_notifications(notification_id,lane_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload)
         VALUES (?1,?2,1,'instruction',?1,'lead',?3,'{}')",
        params![id, notice_lane, format!("thread-{ledger}")],
    )
    .unwrap();
}

fn close(db: &Connection, lane: &str, explicit: bool) {
    db.execute(
        "INSERT INTO lane_closes(close_id,lane_id,payload) VALUES (?1,?2,'{}')",
        params![format!("close-{lane}"), lane],
    )
    .unwrap();
    db.execute(
        "UPDATE lanes SET current_close_id=?1, explicit_close_at_ns=?3 WHERE lane_id=?2",
        params![format!("close-{lane}"), lane, explicit.then_some(2)],
    )
    .unwrap();
}

// Given: queued instructions left on lanes closed by a person, closed for maintenance, of an
//        earlier and of the current management revision, one received, one of a deleted lane,
//        one of a lane whose revision does not decode, and beside them a row of an unknown
//        kind, one whose notice names another lane and one the tombstone fence keeps
// When: the collection runs
// Then: exactly the instructions of the closed and earlier-management lanes that can be
//       updated are withdrawn, counted by the lane of their ledger entry
#[test]
fn the_update_collects_leftovers_of_closed_and_earlier_management_lanes() {
    let db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    crate::migrations::apply_migrations(&db).unwrap();
    for id in [
        "explicit", "second", "upkeep", "earlier", "current", "received", "deleted", "damaged",
    ] {
        lane(&db, id);
    }
    queued(&db, "explicit", 1, "explicit-plain", "explicit");
    queued(&db, "explicit", 2, "explicit-unknown", "explicit");
    queued(&db, "explicit", 3, "explicit-astray", "current");
    queued(&db, "explicit", 4, "explicit-fenced", "explicit");
    queued(&db, "second", 1, "second", "second");
    queued(&db, "upkeep", 1, "upkeep", "upkeep");
    queued(&db, "earlier", 1, "earlier", "earlier");
    queued(&db, "current", 1, "current", "current");
    queued(&db, "received", 1, "received", "received");
    queued(&db, "deleted", 1, "deleted", "deleted");
    queued(&db, "damaged", 1, "damaged", "damaged");
    db.execute_batch(
        "UPDATE lane_notifications SET event_kind='future_kind' WHERE notification_id='explicit-unknown';
         UPDATE lane_notifications SET destination_thread_id='gone' WHERE notification_id='explicit-fenced';
         UPDATE lane_notifications SET receipt_prompt_id='lane-notification:received' WHERE notification_id='received';",
    )
    .unwrap();
    for id in ["explicit", "second", "received", "deleted", "damaged"] {
        close(&db, id, true);
    }
    close(&db, "upkeep", false);
    db.execute_batch(
        "UPDATE lanes SET management_revision=2 WHERE lane_id='earlier';
         UPDATE lanes SET management_revision='two' WHERE lane_id='damaged';
         INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns)
         VALUES ('gone','gone',10),('thread-deleted','thread-deleted',10);",
    )
    .unwrap();

    db.execute_batch(WITHDRAWAL_COLLECT).unwrap();

    let records: Vec<(String, u64, String, u64, String, Option<String>)> = db
        .prepare(&format!(
            "SELECT lane_id,withdrawn_instructions,cause,change_revision,notice,reason FROM {TABLE} ORDER BY lane_id"
        ))
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let record = |lane: &str, count, cause: &str, revision| {
        (
            lane.to_owned(),
            count,
            cause.to_owned(),
            revision,
            "not_yet".to_owned(),
            None,
        )
    };
    assert_eq!(
        records,
        [
            record("earlier", 1, "update_earlier_management", 2),
            record("explicit", 3, "update_closed_lane", 1),
            record("second", 1, "update_closed_lane", 1),
            record("upkeep", 1, "update_closed_lane", 1),
        ]
    );
    let withdrawn: Vec<String> = db
        .prepare(
            "SELECT notification_id FROM lane_notifications WHERE state='obsolete' ORDER BY notification_id",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        withdrawn,
        [
            "earlier",
            "explicit-astray",
            "explicit-plain",
            "explicit-unknown",
            "second",
            "upkeep",
        ]
    );
}

// Given: a database without the withdrawal records
// When: the migration is applied and then undone
// Then: only the record table with its indexes and trigger were added, and the undo restores
//       the earlier objects
#[test]
fn the_migration_is_additive_and_removable() {
    assert!(WITHDRAWAL_COLLECT.contains(queued_head!("n")));
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, MIGRATIONS.len() - 1);
    let before = objects(&db);

    apply_up_to(&db, MIGRATIONS.len());
    let (added, kept): (Vec<_>, Vec<_>) = objects(&db)
        .into_iter()
        .partition(|(_, _, table, _)| table == TABLE);
    assert_eq!(kept, before);
    assert!(!added.is_empty());
    let rows: i64 = db
        .query_row(&format!("SELECT count(*) FROM {TABLE}"), [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0);

    db.execute_batch(include_str!("../../undo/undo_v_withdrawals.sql"))
        .unwrap();
    assert_eq!(objects(&db), before);
}
