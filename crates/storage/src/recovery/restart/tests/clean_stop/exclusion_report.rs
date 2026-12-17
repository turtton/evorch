//! The operator's report of what a cold restart excluded (the migration script of the fix for
//! #1841) selects the one transaction of the running core by the endpoint's identity and epoch,
//! never by recency or by the largest epoch.
use super::*;

/// The script's queries, as the operator runs them against `evorch-events.db`.
const THIS_CORE: &str = "SELECT restart_id FROM restart_transactions \
    WHERE purpose = 'clean_stop' AND config_identity = ? AND adopted_epoch = ?";
const EXCLUDED: &str = "SELECT lane_id, thread_id, root_run_id, component_id, reason, COUNT(*) \
    FROM restart_excluded_members WHERE restart_id = ? \
    GROUP BY component_id, root_run_id, thread_id, lane_id, reason \
    ORDER BY lane_id IS NULL, lane_id, root_run_id";

/// An epoch that a floating-point reader would round (above 2^53).
const EPOCH: i64 = 9_007_199_254_740_993 + 6;

fn adopted(db: &Database, id: &str, config: &str, epoch: i64) {
    let tx = create_clean(db, id, 1);
    assert_eq!(tx.metadata.purpose, RestartPurpose::CleanStop);
    db.conn
        .execute(
            "UPDATE restart_transactions SET config_identity = ?1, adopted_epoch = ?2 \
             WHERE restart_id = ?3",
            rusqlite::params![config, epoch, id],
        )
        .unwrap();
}

fn exclude(db: &Database, id: &str, run: &str, lane: Option<&str>, component: &str) {
    db.conn
        .execute(
            "INSERT INTO restart_excluded_members \
             (restart_id, run_id, root_run_id, thread_id, lane_id, component_id, reason) \
             VALUES (?1, ?2, ?3, 'thread', ?4, ?5, 'explicit Stop, disconnect or deletion')",
            rusqlite::params![id, run, "root", lane, component],
        )
        .unwrap();
}

fn matches(db: &Database, config: &str, epoch: i64) -> Vec<String> {
    let mut statement = db.conn.prepare(THIS_CORE).unwrap();
    statement
        .query_map(rusqlite::params![config, epoch], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn the_report_selects_the_transaction_of_the_running_core_by_identity_and_epoch() {
    let db = Database::open_in_memory().unwrap();
    // Earlier restarts of the same config carry larger and smaller epochs than this core's: an
    // epoch is a random number, not a clock.
    adopted(&db, "past-larger", "config", EPOCH + 1_000);
    adopted(&db, "current", "config", EPOCH);
    adopted(&db, "past-smaller", "config", 3);
    adopted(&db, "another-config", "other", EPOCH);
    exclude(&db, "past-larger", "old-run", None, "old-component");
    exclude(&db, "current", "run-b", None, "component-2");
    exclude(&db, "current", "run-a", Some("lane-1"), "component-1");
    exclude(&db, "current", "run-c", Some("lane-1"), "component-1");
    exclude(&db, "another-config", "foreign", None, "component-x");

    assert_eq!(matches(&db, "config", EPOCH), ["current"]);
    let mut statement = db.conn.prepare(EXCLUDED).unwrap();
    let rows: Vec<(Option<String>, String, String)> = statement
        .query_map(["current"], |row| {
            Ok((
                row.get(0)?,
                row.get(2)?,
                row.get(5).map(|n: i64| n.to_string())?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (Some("lane-1".into()), "root".into(), "2".into()),
            (None, "root".into(), "1".into()),
        ]
    );
}

#[test]
fn the_report_does_not_read_no_match_or_several_as_no_exclusion() {
    let db = Database::open_in_memory().unwrap();
    adopted(&db, "first", "config", EPOCH);
    adopted(&db, "second", "config", EPOCH);
    assert_eq!(matches(&db, "config", EPOCH).len(), 2);
    assert!(matches(&db, "config", EPOCH + 1).is_empty());
    assert!(matches(&db, "missing", EPOCH).is_empty());
}
