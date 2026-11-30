use super::apply_up_to;
use rusqlite::Connection;

fn index_columns(db: &Connection, index: &str) -> Vec<String> {
    db.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
        .unwrap()
        .query_map([index], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn the_child_run_index_is_added_beside_the_parent_index_and_undo_removes_only_it() {
    // Given: a v86 ledger with one delegated run that issued two requests.
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 86).unwrap();
    assert_eq!(
        index_columns(&db, "idx_usage_requests_parent"),
        ["parent_run_id"]
    );
    for request in ["a", "b"] {
        db.execute(
            "INSERT INTO usage_requests (request_id, at_ns, provider, model, run_id, parent_run_id, \
             status) VALUES (?1, 1, 'openai', 'gpt', 'child', 'root', 'ok')",
            [request],
        )
        .unwrap();
    }

    // When: v87 is applied.
    apply_up_to(&db, 87).unwrap();

    // Then: the parent index is unchanged, the new one covers parent and child run,
    // and the rows stay.
    assert_eq!(
        index_columns(&db, "idx_usage_requests_parent"),
        ["parent_run_id"]
    );
    assert_eq!(
        index_columns(&db, "idx_usage_requests_parent_run"),
        ["parent_run_id", "run_id"]
    );
    let rows = |db: &Connection| {
        db.query_row("SELECT COUNT(*) FROM usage_requests", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(rows(&db), 2);

    // When: it is undone.
    db.execute_batch(include_str!("../../undo/undo_v87.sql"))
        .unwrap();

    // Then: only the new index is gone.
    assert_eq!(
        index_columns(&db, "idx_usage_requests_parent"),
        ["parent_run_id"]
    );
    assert!(index_columns(&db, "idx_usage_requests_parent_run").is_empty());
    assert_eq!(rows(&db), 2);
}
