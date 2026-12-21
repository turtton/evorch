use super::apply_up_to;
use rusqlite::Connection;

fn columns(db: &Connection) -> Vec<(String, bool)> {
    db.prepare(
        "SELECT name, \"notnull\" FROM pragma_table_info('usage_requests') \
         WHERE name IN ('generation_ttft_ms', 'generation_span_usable') ORDER BY cid",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

// Given: a v120 database whose usage_requests have no generation observation columns
// When: v121 is applied, old rows are read, and v121 is undone
// Then: both columns exist as nullable / not-null-default-0, old rows keep NULL and 0, and undo removes them
#[test]
fn the_generation_observation_columns_are_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 120).unwrap();
    assert!(columns(&db).is_empty());
    db.execute_batch(
        "INSERT INTO usage_requests (request_id, at_ns, provider, model, status, input_tokens, \
         output_tokens, ttft_ms, duration_ms, cost_usd, usage_reported) \
         VALUES ('old', 1, 'openai', 'gpt', 'ok', 10, 20, 5, 100, 0.5, 1)",
    )
    .unwrap();

    apply_up_to(&db, 121).unwrap();
    assert_eq!(
        columns(&db),
        vec![
            ("generation_ttft_ms".to_owned(), false),
            ("generation_span_usable".to_owned(), true),
        ]
    );
    let stored: (Option<i64>, i64, Option<i64>, i64, Option<f64>) = db
        .query_row(
            "SELECT generation_ttft_ms, generation_span_usable, ttft_ms, output_tokens, cost_usd \
             FROM usage_requests WHERE request_id = 'old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(stored, (None, 0, Some(5), 20, Some(0.5)));

    db.execute_batch(include_str!("../../undo/undo_v121.sql"))
        .unwrap();
    assert!(columns(&db).is_empty());
    let kept: (i64, i64) = db
        .query_row(
            "SELECT output_tokens, ttft_ms FROM usage_requests WHERE request_id = 'old'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(kept, (20, 5));
}
