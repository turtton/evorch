//! A run whose committed rows cannot be read stops publishing on its own; the other runs do not.

use super::tests::{append, receipt};
use super::*;

const A: &str = "run-a";
const B: &str = "run-b";

struct World {
    _dir: tempfile::TempDir,
    store: storage::Storage,
    db: storage::Database,
    sql: rusqlite::Connection,
    scanner: CommitScanner,
    runs: Vec<String>,
    clock: i64,
}

/// What one pass published: the `(run, text)` rows and the invalidated threads.
#[derive(Debug, PartialEq)]
struct Pass {
    resync: bool,
    invalidated: Vec<String>,
    rows: Vec<(String, String)>,
}

fn pass(invalidated: &[&str], rows: &[(&str, &str)]) -> Pass {
    Pass {
        resync: false,
        invalidated: invalidated.iter().map(|t| (*t).to_owned()).collect(),
        rows: rows
            .iter()
            .map(|(run, text)| ((*run).to_owned(), (*text).to_owned()))
            .collect(),
    }
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let store = storage::Storage::open(config.clone()).unwrap();
        for (thread, run) in [("thread-a", A), ("thread-b", B)] {
            store
                .handle()
                .upsert_threads_host(&[storage::threads::ThreadUpsert {
                    thread_id: thread.into(),
                    root_run_id: Some(run.into()),
                    ..Default::default()
                }])
                .unwrap();
        }
        Self {
            db: storage::Database::open(&config).unwrap(),
            sql: rusqlite::Connection::open(&config.db_path).unwrap(),
            _dir: dir,
            store,
            scanner: Default::default(),
            runs: vec![A.into(), B.into()],
            clock: 100,
        }
    }

    fn say(&mut self, run: &str, text: &str) {
        self.clock += 1;
        append(
            &self.store,
            self.clock,
            MessageEvent::MessageCompleted {
                run_id: run.into(),
                text: text.into(),
            },
        );
    }

    /// Appends a row of `run` that no longer decodes. Returns its id and what it held.
    fn say_corrupt(&mut self, run: &str, text: &str) -> (i64, rusqlite::types::Value) {
        self.say(run, text);
        let id = self.db.last_event_id().unwrap();
        let payload = self
            .sql
            .query_row("SELECT payload FROM events WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .unwrap();
        self.sql
            .execute("UPDATE events SET payload = '{' WHERE id = ?1", [id])
            .unwrap();
        (id, payload)
    }

    fn repair(&self, (id, payload): (i64, rusqlite::types::Value)) {
        self.sql
            .execute(
                "UPDATE events SET payload = ?2 WHERE id = ?1",
                rusqlite::params![id, payload],
            )
            .unwrap();
    }

    fn deliver(&self, run: &str, id: &str, at: i64) {
        receipt(
            &self.store,
            run,
            id,
            id,
            at,
            storage::HostInputStatus::Delivered,
        );
    }

    fn try_step(&mut self) -> Result<Pass, storage::StorageError> {
        let mut rows = Vec::new();
        let changes =
            Bodies::default().changes(&self.db, &mut self.scanner, &self.runs, |message| {
                let MessageContent::Inline { text } = message.content else {
                    panic!("short rows are inline");
                };
                rows.push((message.run.as_str().to_owned(), text));
            })?;
        Ok(Pass {
            resync: changes.resync,
            invalidated: changes
                .invalidated
                .iter()
                .map(|thread| thread.as_str().to_owned())
                .collect(),
            rows,
        })
    }

    fn step(&mut self) -> Pass {
        self.try_step().unwrap()
    }
}

#[test]
fn a_corrupt_row_isolates_its_run_and_publishes_none_of_its_rows() {
    let mut world = World::new();
    assert_eq!(world.step(), pass(&[], &[]));
    world.say(A, "a1");
    world.say(B, "b1");
    assert_eq!(world.step(), pass(&[], &[(A, "a1"), (B, "b1")]));

    // Readable rows of A on both sides of the bad one: none of them is published.
    world.say(A, "a2");
    world.say_corrupt(A, "bad");
    world.say(A, "a3");
    world.say(B, "b2");
    assert_eq!(world.step(), pass(&["thread-a"], &[(B, "b2")]));

    // The thread was told once, and B goes on.
    world.say(A, "a4");
    world.say(B, "b3");
    assert_eq!(world.step(), pass(&[], &[(B, "b3")]));
    assert_eq!(world.step(), pass(&[], &[]));
}

#[test]
fn rows_of_a_late_delivery_fold_are_dropped_with_the_unreadable_run() {
    let mut world = World::new();
    world.step();
    world.say(A, "a1");
    world.say(B, "b1");
    world.step();

    // A delivery older than the published rows folds A again; its new row is still published.
    world.deliver(A, "early", 5);
    world.say(A, "a2");
    assert_eq!(world.step(), pass(&["thread-a"], &[(A, "a2")]));

    // The same path with an unreadable row after a readable one.
    world.deliver(A, "earlier", 4);
    world.say(A, "a3");
    world.say_corrupt(A, "bad");
    world.say(B, "b2");
    assert_eq!(world.step(), pass(&["thread-a"], &[(B, "b2")]));
}

#[test]
fn a_cold_run_that_cannot_be_hydrated_is_isolated() {
    // Woken by a new row, with the bad one before the cut.
    let mut world = World::new();
    world.say_corrupt(A, "bad");
    assert_eq!(world.step(), pass(&[], &[]));
    world.say(A, "a1");
    world.say(B, "b1");
    assert_eq!(world.step(), pass(&["thread-a"], &[(B, "b1")]));
    // Paging still reports the unreadable history as before.
    assert!(committed_messages(&world.db, &[A.into()], i64::MAX).is_err());

    // Thawed by a delivery alone.
    let mut world = World::new();
    world.say_corrupt(A, "bad");
    world.step();
    world.deliver(A, "input", 500);
    world.say(B, "b1");
    assert_eq!(world.step(), pass(&["thread-a"], &[(B, "b1")]));

    // The bad row itself wakes the run.
    let mut world = World::new();
    world.step();
    world.say_corrupt(A, "bad");
    world.say(A, "a1");
    world.say(B, "b1");
    assert_eq!(world.step(), pass(&["thread-a"], &[(B, "b1")]));
}

#[test]
fn a_shared_query_failure_fails_the_step_and_isolates_nothing() {
    let mut world = World::new();
    world.step();
    world.say(A, "a1");
    world.say(B, "b1");
    world.step();
    world.say(A, "a2");
    world.say(B, "b2");

    world
        .sql
        .execute_batch("ALTER TABLE run_tombstones RENAME TO run_tombstones_away")
        .unwrap();
    assert!(world.try_step().is_err());
    world
        .sql
        .execute_batch("ALTER TABLE run_tombstones_away RENAME TO run_tombstones")
        .unwrap();

    assert_eq!(world.step(), pass(&[], &[(A, "a2"), (B, "b2")]));
}

#[test]
fn a_repaired_run_publishes_again_only_once_it_is_read_anew() {
    fn quarantined() -> (World, (i64, rusqlite::types::Value)) {
        let mut world = World::new();
        world.step();
        let bad = world.say_corrupt(A, "bad");
        world.say(B, "b1");
        assert_eq!(world.step(), pass(&["thread-a"], &[(B, "b1")]));
        (world, bad)
    }

    // Repairing alone changes nothing; a re-created scanner reads the run again.
    let (mut world, bad) = quarantined();
    world.repair(bad);
    world.say(A, "a1");
    assert_eq!(world.step(), pass(&[], &[]));
    world.scanner = Default::default();
    assert_eq!(world.step(), pass(&[], &[]));
    world.say(A, "a2");
    assert_eq!(world.step(), pass(&[], &[(A, "a2")]));

    // So does a new cut, when every anchor is gone.
    let (mut world, bad) = quarantined();
    world.repair(bad);
    for (id, _) in &world.scanner.anchors {
        world
            .sql
            .execute("DELETE FROM events WHERE id = ?1", [id])
            .unwrap();
    }
    assert!(world.step().resync);
    world.say(A, "a1");
    assert_eq!(world.step(), pass(&[], &[(A, "a1")]));

    // And listing the run anew.
    let (mut world, bad) = quarantined();
    world.repair(bad);
    world.runs = vec![B.into()];
    world.step();
    world.runs = vec![A.into(), B.into()];
    assert_eq!(world.step(), pass(&[], &[(A, "bad")]));
}

/// A `Compacted` row as builds before the operation id wrote it (#2142).
const COMPACTED_WITHOUT_OPERATION: &str = r#"{"kind":"Compaction","payload":{"kind":"Compacted","payload":{"run_id":"run-a","reason":"automatic","threshold":0.8,"context_window_tokens":200000,"estimated_tokens_before":180000,"estimated_tokens_after":60000,"compacted_range_start":0,"compacted_range_end":42,"checkpoint_id":"checkpoint-1","summary":"old summary"}}}"#;

/// Row texts, and the compaction operation of each compaction row.
fn texts_and_operations(raw: Vec<RawMessage>) -> Vec<(String, Option<Option<String>>)> {
    raw.into_iter()
        .map(|row| {
            (
                row.parts[0].0.clone(),
                row.compaction.map(|row| compaction_view(row).operation),
            )
        })
        .collect()
}

#[test]
fn a_compaction_stored_without_an_operation_id_is_indexed_and_read() {
    use event_bus::{CompactionEvent, EventKind};
    use storage::history::build::{BuildBudget, Clock};
    struct FrozenClock;
    impl Clock for FrozenClock {
        fn now_ns(&self) -> i64 {
            0
        }
    }
    let EventKind::Compaction(decoded) =
        serde_json::from_str::<EventKind>(COMPACTED_WITHOUT_OPERATION).unwrap()
    else {
        panic!("a compaction event");
    };
    assert!(matches!(
        &decoded,
        CompactionEvent::Compacted { operation_id, .. } if operation_id.is_empty()
    ));

    let mut world = World::new();
    world.step();
    world.say(A, "a1");
    // The row gets the columns of a compaction, then the payload of the old build.
    world.clock += 1;
    append(&world.store, world.clock, decoded);
    world
        .sql
        .execute(
            "UPDATE events SET payload = ?2 WHERE id = ?1",
            rusqlite::params![
                world.db.last_event_id().unwrap(),
                COMPACTED_WITHOUT_OPERATION
            ],
        )
        .unwrap();
    world.say(A, "a2");

    // The live scanner publishes the run instead of isolating it.
    assert_eq!(
        world.step(),
        pass(&[], &[(A, "a1"), (A, "old summary"), (A, "a2")])
    );
    let expected = vec![
        ("a1".to_owned(), None),
        ("old summary".to_owned(), Some(None)),
        ("a2".to_owned(), None),
    ];
    let legacy = committed_messages(&world.db, &[A.into()], i64::MAX).unwrap();
    assert_eq!(texts_and_operations(legacy), expected);

    while !world
        .db
        .history_build_step(A, BuildBudget::default(), &FrozenClock)
        .unwrap()
        .ready
    {}
    let request = ReadCommittedHistory {
        direction: Default::default(),
        thread: ThreadId::new("thread-a").unwrap(),
        run: None,
        page: Default::default(),
    };
    let HistoryRead::Indexed { page, .. } =
        read_history(&world.db, &Pager::default(), &request, "scope").unwrap()
    else {
        panic!("the index serves the run");
    };
    let indexed = page.items.into_iter().map(RawMessage::from).collect();
    assert_eq!(texts_and_operations(indexed), expected);
}
