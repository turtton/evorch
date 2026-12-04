use super::apply_up_to;
use rusqlite::Connection;

const OLD_COLUMNS: &str = "id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec,state,fired_at_ns,delivered_at_ns,receiver_run_id,wake_kind,delay_reason,failure_code,revision";

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn reminder(db: &Connection, id: &str, state: &str, failure: Option<&str>) {
    let delivered = state == "delivered";
    db.execute(
        "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,failure_code,delivered_at_ns,receiver_run_id,wake_kind)
         VALUES (?1,'p','t',1,2,'body','human',?1,'{}',?2,?3,?4,?5,?6)",
        rusqlite::params![
            id,
            state,
            failure,
            delivered.then_some(5),
            delivered.then_some("run"),
            delivered.then_some("running")
        ],
    )
    .unwrap();
}

fn outbox(db: &Connection, id: &str) {
    db.execute(
        "INSERT INTO lane_notifications(notification_id,source_kind,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload)
         VALUES ('reminder:'||?1,'reminder',?1,1,'due',?1,'t','t','{}')",
        [id],
    )
    .unwrap();
}

fn series_row(
    db: &Connection,
    id: &str,
    series: &str,
    index: i64,
    state: &str,
) -> rusqlite::Result<usize> {
    let first = series == id;
    let delivered = state == "delivered";
    db.execute(
        "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec,state,delivered_at_ns,receiver_run_id,wake_kind,series_id,series_index,recurrence,covered_end_index,covered_last_due_ns)
         VALUES (?1,'p','t',1,2,'body','human',?1,'{}',?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        rusqlite::params![
            id,
            state,
            delivered.then_some(5),
            delivered.then_some("run"),
            delivered.then_some("running"),
            series,
            index,
            first.then_some("{}"),
            delivered.then_some(index),
            delivered.then_some(2),
        ],
    )
}

// Given: a v103 database holding one-time reminders in every state and the outbox rows
//        that reference them, with foreign keys enforced as in production
// When: v104 is applied and then undone
// Then: every reminder and outbox row survives with its references, the new columns and
//       constraints work (one open row per series, the new failure code), and the undo
//       restores the v103 table, keeping only what a one-time reminder can express
#[test]
fn upgrading_a_v103_database_keeps_reminders_and_adds_series_columns() {
    let db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    apply_up_to(&db, 103).unwrap();
    reminder(&db, "scheduled", "scheduled", None);
    reminder(&db, "pending", "pending", None);
    outbox(&db, "pending");
    reminder(&db, "delivered", "delivered", None);
    outbox(&db, "delivered");
    reminder(&db, "failed", "failed", Some("project_changed"));
    let before = count(&db, "SELECT COUNT(*) FROM reminders");

    apply_up_to(&db, 104).unwrap();
    assert_eq!(count(&db, "PRAGMA user_version"), 104);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM reminders"), before);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM lane_notifications"), 2);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM reminders WHERE series_id IS NOT NULL"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM lane_notifications WHERE source_key=reminder_id"
        ),
        2
    );
    assert!(
        db.execute("DELETE FROM reminders WHERE id='pending'", [])
            .is_err(),
        "the outbox row still references it"
    );

    // A series: the first row names itself; later rows name it.
    series_row(&db, "s", "s", 1, "delivered").unwrap();
    series_row(&db, "s-2", "s", 2, "scheduled").unwrap();
    assert!(
        series_row(&db, "s-3", "s", 3, "pending").is_err(),
        "one open row per series"
    );
    assert!(
        series_row(&db, "s-2b", "s", 2, "cancelled").is_err(),
        "one row per occurrence number"
    );
    assert!(
        series_row(&db, "x-2", "x", 2, "scheduled").is_ok(),
        "a row whose series is missing is stored, so it can be failed later"
    );
    // The first row must carry the rule, and only it.
    assert!(
        db.execute("UPDATE reminders SET recurrence=NULL WHERE id='s'", [])
            .is_err()
    );
    assert!(
        db.execute("UPDATE reminders SET recurrence='{}' WHERE id='s-2'", [])
            .is_err()
    );
    // Consumed occurrences only on a delivered series row.
    assert!(
        db.execute(
            "UPDATE reminders SET covered_end_index=2,covered_last_due_ns=1 WHERE id='scheduled'",
            []
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE reminders SET covered_end_index=NULL,covered_last_due_ns=NULL WHERE id='s'",
            []
        )
        .is_err()
    );
    assert!(
        db.execute(
            "UPDATE reminders SET state='failed',failure_code='invalid_recurrence' WHERE id='s-2'",
            []
        )
        .is_ok()
    );
    assert!(
        db.execute(
            "UPDATE reminders SET failure_code='other' WHERE id='s-2'",
            []
        )
        .is_err()
    );
    // Only a registration, not a later series row, uses the registration key.
    db.execute("INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec) VALUES ('dup','p','t',1,2,'b','human','s','{}')", [])
        .unwrap_err();
    series_row(&db, "s-4", "s", 4, "cancelled").unwrap();
    db.execute("INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creation_key,time_spec) VALUES ('same-key','p','t',1,2,'b','human','s-4','{}')", [])
        .unwrap();

    db.execute_batch(include_str!("../../undo/undo_v104.sql"))
        .unwrap();
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
        0
    );
    assert_eq!(
        db.prepare("SELECT name FROM pragma_table_info('reminders')")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(","),
        OLD_COLUMNS
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM reminders WHERE id IN ('scheduled','pending','delivered','failed','s')"
        ),
        5
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM reminders WHERE id LIKE 's-%' OR id LIKE 'x-%'"
        ),
        0
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM lane_notifications"), 2);
}
