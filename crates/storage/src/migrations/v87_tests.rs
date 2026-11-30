use super::apply_up_to;
use rusqlite::Connection;

fn parent_index(db: &Connection) -> Vec<String> {
    db.prepare("SELECT name FROM pragma_index_info('idx_usage_requests_parent') ORDER BY seqno")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn the_parent_index_gains_the_child_run_and_undo_restores_it_without_touching_the_ledger() {
    // Given: a v86 ledger with one delegated run that issued two requests.
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 86).unwrap();
    assert_eq!(parent_index(&db), ["parent_run_id"]);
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

    // Then: the same index name now covers the parent and the child run, and the rows stay.
    assert_eq!(parent_index(&db), ["parent_run_id", "run_id"]);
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

    // Then: the single-column index is back and the rows are untouched.
    assert_eq!(parent_index(&db), ["parent_run_id"]);
    assert_eq!(rows(&db), 2);
}
