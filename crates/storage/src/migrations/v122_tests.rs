use super::apply_up_to;
use rusqlite::Connection;

const INDEXES: [&str; 3] = [
    "lane_question_routes_lane",
    "lane_notifications_lane_pending",
    "idx_lanes_lead_id",
];

fn present(db: &Connection) -> Vec<String> {
    let mut found = db
        .prepare("SELECT name FROM sqlite_master WHERE type='index' AND name IN (?1,?2,?3)")
        .unwrap()
        .query_map(INDEXES, |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    found.sort();
    found
}

fn columns(db: &Connection, index: &str) -> Vec<String> {
    db.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
        .unwrap()
        .query_map([index], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn index_sql(db: &Connection, index: &str) -> String {
    db.query_row(
        "SELECT sql FROM sqlite_master WHERE name=?1",
        [index],
        |r| r.get(0),
    )
    .unwrap()
}

fn row_counts(db: &Connection) -> Vec<i64> {
    ["lanes", "lane_question_routes", "lane_notifications"]
        .iter()
        .map(|table| {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        })
        .collect()
}

// Given: a v121 database
// When: v122 is applied and undone
// Then: exactly the three lane attention indexes appear (with their columns and partial
// predicates) and disappear, and no row of the tables they index changes
#[test]
fn the_lane_attention_indexes_are_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 121).unwrap();
    assert!(present(&db).is_empty());
    let before = row_counts(&db);

    apply_up_to(&db, 122).unwrap();
    assert_eq!(
        present(&db),
        vec![
            "idx_lanes_lead_id".to_owned(),
            "lane_notifications_lane_pending".to_owned(),
            "lane_question_routes_lane".to_owned(),
        ]
    );
    assert_eq!(
        columns(&db, "lane_question_routes_lane"),
        ["lane_id", "management_revision", "question_id"]
    );
    assert_eq!(
        columns(&db, "lane_notifications_lane_pending"),
        ["lane_id", "management_revision", "destination_thread_id"]
    );
    assert_eq!(
        columns(&db, "idx_lanes_lead_id"),
        ["lead_thread_id", "lane_id"]
    );
    assert!(index_sql(&db, "lane_notifications_lane_pending").ends_with("WHERE state='pending'"));
    assert!(index_sql(&db, "idx_lanes_lead_id").ends_with("WHERE lead_thread_id IS NOT NULL"));
    assert_eq!(row_counts(&db), before);

    db.execute_batch(include_str!("../../undo/undo_v122.sql"))
        .unwrap();
    assert!(present(&db).is_empty());
    assert_eq!(row_counts(&db), before);
}
