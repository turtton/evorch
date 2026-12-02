use std::time::Duration;

use event_bus::{AgentRunPhase, Event, EventKind, EventMeta};
use rusqlite::{Connection, params};
use serde_json::json;

use super::state_histories;
use crate::repo::event::{EventAccounting, append_event};
use crate::{Database, HardLimits, StorageConfig};

fn open() -> (tempfile::TempDir, Database) {
    let dir = tempfile::TempDir::new().unwrap();
    let db = Database::open(&StorageConfig {
        db_path: dir.path().join("events.db"),
        ..StorageConfig::default()
    })
    .unwrap();
    (dir, db)
}

fn lifecycle(variant: &str, payload: serde_json::Value) -> EventKind {
    let value = json!({"kind": "Lifecycle", "payload": {"kind": variant, "payload": payload}});
    serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{error}: {value}"))
}

fn phase(name: &str) -> &'static str {
    match name {
        "Pending" => "Pending",
        "Running" => "Running",
        "Waiting" => "Waiting",
        "Stopped" => "Stopped",
        "Done" => "Done",
        _ => "Error",
    }
}

fn change(run: &str, from: &str, to: &str) -> EventKind {
    lifecycle(
        "AgentRunStateChanged",
        json!({"run_id": run, "from": phase(from), "to": phase(to), "reason": null}),
    )
}

fn append_at(conn: &Connection, kind: &EventKind, wall_secs: u64) -> i64 {
    let event = Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::from_nanos(7),
            wall_clock: std::time::UNIX_EPOCH + Duration::from_secs(wall_secs),
        },
        kind: kind.clone(),
    };
    append_event(
        conn,
        Some("session"),
        &event,
        &HardLimits::default(),
        &mut EventAccounting::default(),
    )
    .unwrap()
    .id
}

fn insert_unconverted(conn: &Connection, kind: &EventKind) -> i64 {
    conn.execute(
        "INSERT INTO events (session_id, schema_version, monotonic_ns, wall_clock_ns, kind, payload) \
         VALUES (NULL, 1, 1, 10000000000, 'Lifecycle', ?1)",
        params![serde_json::to_string(kind).unwrap()],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn ids(history: &crate::RunStateHistory) -> Vec<i64> {
    history.transitions.iter().map(|t| t.id).collect()
}

#[test]
fn only_the_transitions_of_the_asked_runs_are_read_in_id_order() {
    // Given: two runs whose transitions interleave with unrelated rows of both.
    let (_dir, db) = open();
    let conn = &db.conn;
    let a1 = append_at(conn, &change("run-a", "Pending", "Running"), 10);
    let _ = append_at(
        conn,
        &lifecycle(
            "AgentRunStarted",
            json!({"run_id": "run-a", "agent_name": "w", "role": "Worker", "parent_run_id": null, "provider": "p", "model": "m", "skills": []}),
        ),
        11,
    );
    let b1 = append_at(conn, &change("run-b", "Pending", "Running"), 12);
    let a2 = append_at(conn, &change("run-a", "Running", "Waiting"), 13);
    let b2 = append_at(conn, &change("run-b", "Running", "Done"), 14);
    let meter = crate::test_support::meter_event_rows(&db);

    // When: only run-a is asked for.
    let before = meter.counts().rows_fetched;
    let histories = state_histories(conn, &["run-a".to_owned()]).unwrap();

    // Then: its two transitions are read with their phases and times, and no other row.
    assert_eq!(histories.len(), 1);
    assert_eq!(ids(&histories[0]), [a1, a2]);
    assert_eq!(
        (
            histories[0].transitions[1].from,
            histories[0].transitions[1].to
        ),
        (AgentRunPhase::Running, AgentRunPhase::Waiting)
    );
    assert_eq!(histories[0].transitions[1].wall_clock_ns, 13_000_000_000);
    assert_eq!(meter.counts().rows_fetched - before, 2);
    let both = state_histories(conn, &["run-b".to_owned(), "run-a".to_owned()]).unwrap();
    assert_eq!(ids(&both[0]), [b1, b2]);
    assert_eq!(ids(&both[1]), [a1, a2]);
}

#[test]
fn the_production_query_searches_the_partial_index_by_run() {
    // Given: a database of the latest schema.
    let (_dir, db) = open();

    // When: the plan of the production statement is asked for.
    let mut statement = db
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", super::TRANSITIONS_SQL))
        .unwrap();
    let mut rows = statement.query(params!["run"]).unwrap();
    let mut plan = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        plan.push(row.get::<_, String>(3).unwrap());
    }

    // Then: one step, a search of the partial index by the run, with no scan and no sort.
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert!(
        plan[0].starts_with("SEARCH events USING INDEX idx_events_state_changed_by_run (run_id=?"),
        "{plan:?}"
    );
}

#[test]
fn a_deleted_run_has_no_history() {
    // Given: a run with a transition and a tombstone for it.
    let (_dir, db) = open();
    let conn = &db.conn;
    append_at(conn, &change("run-a", "Pending", "Running"), 10);
    conn.execute(
        "INSERT INTO run_tombstones(run_id, thread_id, family_key) VALUES ('run-a', 't', 'f')",
        [],
    )
    .unwrap();

    // When / Then: the run is not listed at all.
    assert!(
        state_histories(conn, &["run-a".to_owned()])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_damaged_transition_row_fails_the_read_instead_of_being_skipped() {
    // Given: a transition row of the run whose payload is not an event of this build.
    let (_dir, db) = open();
    let conn = &db.conn;
    append_at(conn, &change("run-a", "Pending", "Running"), 10);
    conn.execute(
        "INSERT INTO events (schema_version, monotonic_ns, wall_clock_ns, kind, payload, subkind, run_id) \
         VALUES (1, 1, 1, 'Lifecycle', '{\"kind\":\"Removed\"}', 'AgentRunStateChanged', 'run-a')",
        [],
    )
    .unwrap();

    // When / Then: the run's read fails, and a run without a damaged row is still readable.
    assert!(state_histories(conn, &["run-a".to_owned()]).is_err());
    assert!(
        state_histories(conn, &["run-b".to_owned()]).unwrap()[0]
            .transitions
            .is_empty()
    );
}

#[test]
fn a_row_not_converted_yet_between_two_transitions_is_marked_as_a_gap() {
    // Given: transitions of a run with an unconverted row between the second and third, and
    // another one after the last.
    let (_dir, db) = open();
    let conn = &db.conn;
    let t1 = append_at(conn, &change("run-a", "Pending", "Running"), 10);
    let t2 = append_at(conn, &change("run-a", "Running", "Waiting"), 11);
    let ghost = insert_unconverted(conn, &change("run-a", "Waiting", "Running"));
    let t3 = append_at(conn, &change("run-a", "Waiting", "Running"), 13);

    // When / Then: only the transition after the unconverted row has a gap before it, and the
    // end has none while the row lies before it.
    let histories = state_histories(conn, &["run-a".to_owned()]).unwrap();
    let gaps: Vec<_> = histories[0]
        .transitions
        .iter()
        .map(|t| t.gap_before)
        .collect();
    assert_eq!(ids(&histories[0]), [t1, t2, t3]);
    assert_eq!(gaps, [false, false, true]);
    assert!(!histories[0].gap_after);

    // And: a row converted later is not a gap any more, one after the last transition is.
    conn.execute(
        "UPDATE events SET subkind = 'AgentRunStateChanged', run_id = 'run-a' WHERE id = ?1",
        [ghost],
    )
    .unwrap();
    let tail = insert_unconverted(conn, &change("run-a", "Running", "Done"));
    let histories = state_histories(conn, &["run-a".to_owned()]).unwrap();
    assert_eq!(ids(&histories[0]), [t1, t2, ghost, t3]);
    assert!(histories[0].transitions.iter().all(|t| !t.gap_before));
    assert!(histories[0].gap_after);
    assert!(tail > t3);
}

#[test]
fn a_transition_committed_after_the_runs_were_read_is_not_in_that_read_but_in_the_next() {
    // Given: a thread with one run that has one transition, read through a second
    // connection as the host reads it.
    let (dir, writer) = open();
    writer
        .conn
        .execute_batch(
            "INSERT INTO threads(thread_id,root_run_id,created_at_ns,updated_at_ns,source)
             VALUES ('thread','run-a',0,0,'runtime');
             INSERT INTO thread_runs VALUES ('run-a','thread','run-a',0);",
        )
        .unwrap();
    let first = append_at(&writer.conn, &change("run-a", "Pending", "Running"), 10);
    let reader = Database::open_read_only(&dir.path().join("events.db")).unwrap();

    // When: the writer commits the run's next transition right after its membership is read.
    let mut committed = None;
    let (runs, histories) = reader
        .thread_state_histories_after_membership("thread", || {
            committed = Some(append_at(
                &writer.conn,
                &change("run-a", "Running", "Done"),
                20,
            ));
        })
        .unwrap();

    // Then: that read has the membership and transitions of one moment, without the new one.
    let committed = committed.expect("the writer committed during the read");
    assert_eq!(runs.len(), 1);
    assert_eq!(ids(&histories[0]), [first]);

    // And: the next read sees it.
    let (_, later) = reader.thread_state_histories("thread").unwrap();
    assert_eq!(ids(&later[0]), [first, committed]);
}
