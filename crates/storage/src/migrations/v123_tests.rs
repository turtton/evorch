use super::apply_up_to;
use crate::COMMITTED_SUBKINDS;
use crate::history::index::REDUCER_VERSION;
use rusqlite::{Connection, params};

fn int(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn insert(db: &Connection, kind: &str, subkind: &str, run: &str) {
    db.execute(
        "INSERT INTO events(schema_version,monotonic_ns,wall_clock_ns,kind,subkind,run_id,payload) VALUES (1,0,0,?1,?2,?3,'{}')",
        params![kind, subkind, run],
    )
    .unwrap();
}

/// `(phase, source, generation, source = applied)` of one run.
fn state(db: &Connection, run: &str) -> (i64, i64, i64, bool) {
    db.query_row(
        "SELECT phase,source,COALESCE(generation,0),COALESCE(source = applied,0) FROM history_run_state WHERE run_id=?1",
        [run],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .unwrap()
}

fn mark_ready(db: &Connection) {
    db.execute_batch("UPDATE history_run_state SET phase=2, applied=source;")
        .unwrap();
}

fn events(db: &Connection) -> Vec<(i64, String, String, String, String)> {
    let mut statement = db
        .prepare("SELECT id,kind,subkind,run_id,payload FROM events ORDER BY id")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// Given: a ready events-only index built at v122 under reducer version 8
// When: v123 is applied and then undone
// Then: every run is invalidated with its source and generation advanced under each version
//       change, and the source events stay as they were
#[test]
fn a_ready_index_is_invalidated_by_the_upgrade_and_by_the_undo() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 122).unwrap();
    insert(&db, "Message", "MessageCompleted", "a");
    insert(&db, "Lifecycle", "TaskPromptPublished", "b");
    mark_ready(&db);
    assert_eq!(int(&db, "SELECT reducer_version FROM history_control"), 8);
    let stored = events(&db);
    let before = [state(&db, "a"), state(&db, "b")];
    assert!(before.iter().all(|run| run.0 == 2 && run.3));

    apply_up_to(&db, 123).unwrap();
    assert_eq!(
        int(&db, "SELECT reducer_version FROM history_control"),
        REDUCER_VERSION
    );
    assert_eq!(REDUCER_VERSION, 9);
    for (run, old) in ["a", "b"].into_iter().zip(before) {
        let new = state(&db, run);
        assert_eq!(new.0, 0);
        assert!(new.1 > old.1 && new.2 > old.2 && !new.3);
    }
    assert_eq!(events(&db), stored);

    mark_ready(&db);
    let ready = state(&db, "a");
    db.execute_batch(include_str!("../../undo/undo_v123.sql"))
        .unwrap();
    assert_eq!(int(&db, "SELECT reducer_version FROM history_control"), 8);
    let undone = state(&db, "a");
    assert_eq!(undone.0, 0);
    assert!(undone.1 > ready.1 && undone.2 > ready.2);
    assert_eq!(events(&db), stored);
}

// Given: the migrated schema
// When: an event of each committed pair is inserted, rewritten and deleted
// Then: each of the three triggers invalidates the run, so they watch what the scanner reads
#[test]
fn every_committed_pair_is_watched_by_the_three_triggers() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 123).unwrap();
    for (kind, subkind) in COMMITTED_SUBKINDS {
        let run = format!("{kind}-{subkind}");
        insert(&db, kind, subkind, &run);
        let inserted = state(&db, &run);
        mark_ready(&db);
        db.execute("UPDATE events SET payload='[]' WHERE run_id=?1", [&run])
            .unwrap();
        let updated = state(&db, &run);
        assert!(updated.0 == 0 && updated.1 > inserted.1, "{run} update");
        mark_ready(&db);
        db.execute("DELETE FROM events WHERE run_id=?1", [&run])
            .unwrap();
        let deleted = state(&db, &run);
        assert!(deleted.0 == 0 && deleted.1 > updated.1, "{run} delete");
    }
}
