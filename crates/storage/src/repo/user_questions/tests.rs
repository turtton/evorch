use super::*;
use crate::Database;

const LEGACY_FOR_RUN_SQL: &str = "SELECT q.payload FROM user_questions q WHERE ?1 NOT IN (SELECT run_id FROM run_tombstones) AND ((q.run_id=?1 AND q.root_run_id NOT IN (SELECT run_id FROM run_tombstones)) OR EXISTS (SELECT 1 FROM user_question_links l WHERE l.question_id=q.id AND l.run_id != q.run_id AND l.run_id=?1)) ORDER BY q.rowid";

fn ask(conn: &Connection, nonce: &str, run: &str, root: &str) {
    create_batch(
        conn,
        &[UserQuestion::new_single(
            nonce,
            run,
            root,
            "chat:Worker:thread",
            &format!("question {nonce}"),
            vec!["A".into()],
            true,
        )],
    )
    .unwrap();
}

fn link(conn: &Connection, question: &str, run: &str) {
    conn.execute(
        "INSERT INTO user_question_links(question_id, run_id) VALUES (?1, ?2)",
        [format!("question-{question}-0"), run.to_string()],
    )
    .unwrap();
}

fn tombstone(conn: &Connection, run: &str) {
    conn.execute(
        "INSERT INTO run_tombstones(run_id, thread_id, family_key) VALUES (?1, 'thread', 'family')",
        [run],
    )
    .unwrap();
}

fn short(id: &str) -> String {
    id.strip_prefix("question-")
        .and_then(|rest| rest.strip_suffix("-0"))
        .unwrap_or(id)
        .to_string()
}

fn ids(questions: Vec<UserQuestion>) -> Vec<String> {
    questions.into_iter().map(|q| short(&q.id)).collect()
}

#[test]
fn for_run_returns_the_legacy_rows_in_the_legacy_order() {
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    ask(conn, "linkedearly", "run-b", "run-b");
    ask(conn, "owned", "run-a", "run-a");
    ask(conn, "selflinked", "run-a", "run-a");
    ask(conn, "deadroot", "run-a", "root-gone");
    ask(conn, "deadowner", "owner-gone", "owner-gone");
    ask(conn, "doomedowned", "run-gone", "run-gone");
    ask(conn, "linkedlate", "run-b", "run-b");
    ask(conn, "unrelated", "run-b", "run-b");
    link(conn, "linkedlate", "run-a");
    link(conn, "linkedearly", "run-a");
    link(conn, "selflinked", "run-a");
    link(conn, "deadroot", "run-c");
    link(conn, "deadowner", "run-a");
    link(conn, "linkedearly", "run-gone");
    link(conn, "owned", "run-c");
    for run in ["root-gone", "owner-gone", "run-gone"] {
        tombstone(conn, run);
    }

    for (run, expected) in [
        (
            "run-a",
            &[
                "linkedearly",
                "owned",
                "selflinked",
                "deadowner",
                "linkedlate",
            ][..],
        ),
        ("run-b", &["linkedearly", "linkedlate", "unrelated"][..]),
        ("run-c", &["owned", "deadroot"][..]),
        ("run-gone", &[][..]),
        ("root-gone", &[][..]),
        ("owner-gone", &[][..]),
        ("nobody", &[][..]),
    ] {
        let legacy = ids(list(conn, LEGACY_FOR_RUN_SQL, run).unwrap());
        assert_eq!(legacy, expected, "legacy {run}");
        assert_eq!(ids(for_run(conn, run).unwrap()), legacy, "{run}");
    }
}

#[test]
fn for_run_searches_both_run_indexes_instead_of_scanning_questions() {
    let database = Database::open_in_memory().unwrap();
    let plan = database
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {FOR_RUN_SQL}"))
        .unwrap()
        .query_map(["run-a"], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        !plan
            .iter()
            .any(|step| step.starts_with("SCAN q") || step.starts_with("SCAN l")),
        "{plan:?}"
    );
    for index in ["user_questions_run", "user_question_links_run"] {
        assert!(
            plan.iter()
                .any(|step| step.starts_with("SEARCH") && step.contains(index)),
            "{index}: {plan:?}"
        );
    }
}

#[test]
fn for_run_ordered_numbers_questions_in_the_order_they_were_stored_across_runs() {
    let database = Database::open_in_memory().unwrap();
    let conn = &database.conn;
    ask(conn, "zfirst", "run-a", "run-a");
    ask(conn, "msecond", "run-b", "run-b");
    ask(conn, "athird", "run-a", "run-a");
    link(conn, "msecond", "run-a");

    let ordered = for_run_ordered(conn, "run-a").unwrap();
    let ids: Vec<_> = ordered.iter().map(|(_, q)| short(&q.id)).collect();
    assert_eq!(ids, ["zfirst", "msecond", "athird"]);
    let orders: Vec<_> = ordered.iter().map(|(order, _)| *order).collect();
    assert!(
        orders.windows(2).all(|pair| pair[0] < pair[1]),
        "{orders:?}"
    );
    let other_run = for_run_ordered(conn, "run-b").unwrap();
    assert_eq!(other_run[0].0, orders[1], "one question, one order key");
}
