//! The list-only lenient search: a row that does not decode is counted instead of failing
//! the read, over the same statement as the strict search.

use rusqlite::Connection;
use storage::memory::{Lesson, LessonScope, MemoryFilter, MemoryStatus};
use storage::{Database, Storage, StorageConfig};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    config: StorageConfig,
    store: Storage,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("memory.db"),
        ..Default::default()
    };
    let store = Storage::open(config.clone()).unwrap();
    Fixture {
        _dir: dir,
        config,
        store,
    }
}

impl Fixture {
    fn lesson(&self, id: &str) {
        self.store
            .handle()
            .append_lesson(&Lesson {
                id: id.into(),
                project: "p".into(),
                task_id: "t".into(),
                content: format!("shared words of {id}"),
                evidence: format!("evidence of {id}"),
                scope: LessonScope::Project,
            })
            .unwrap();
    }

    fn db(&self) -> Database {
        Database::open(&self.config).unwrap()
    }

    fn raw(&self) -> Connection {
        Connection::open(&self.config.db_path).unwrap()
    }

    /// Every stored cell as its type and bytes, which reads damaged values too.
    fn rows(&self) -> Vec<String> {
        let conn = self.raw();
        let cells = [
            "id",
            "project",
            "task_id",
            "content",
            "evidence",
            "status",
            "scope",
            "favorite",
            "ledger_seq",
        ]
        .map(|column| format!("typeof({column}) || ':' || hex({column})"))
        .join(" || ',' || ");
        let mut statement = conn
            .prepare(&format!("SELECT {cells} FROM memory_entries ORDER BY id"))
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
}

#[test]
fn rows_that_do_not_decode_are_counted_and_left_as_they_are() {
    // Given: two healthy lessons and three damaged rows.
    let fixture = fixture();
    for id in ["good-1", "good-2", "bad-blob", "bad-text", "bad-status"] {
        fixture.lesson(id);
    }
    let raw = fixture.raw();
    raw.execute_batch(
        "UPDATE memory_entries SET task_id = X'FF00FE' WHERE id = 'bad-blob';
         UPDATE memory_entries SET content = CAST(X'73686172656420FF' AS TEXT)
             WHERE id = 'bad-text';
         PRAGMA ignore_check_constraints = ON;
         UPDATE memory_entries SET status = 'bogus' WHERE id = 'bad-status';",
    )
    .unwrap();
    drop(raw);
    let before = fixture.rows();
    let database = fixture.db();
    let ids = |filter, words: &str| {
        let read = database
            .search_memory_filtered_lenient("p", words, filter)
            .unwrap();
        let mut ids: Vec<String> = read.value.into_iter().map(|e| e.lesson.id).collect();
        ids.sort();
        (ids, read.skipped)
    };
    let healthy = vec!["good-1".to_owned(), "good-2".to_owned()];

    // When / Then: the strict search fails as a whole, the lenient one counts.
    assert!(
        database
            .search_memory_filtered("p", "", MemoryFilter::default())
            .is_err()
    );
    assert_eq!(ids(MemoryFilter::default(), ""), (healthy.clone(), 3));

    // The filter and the search words still decide which rows are read at all.
    let candidates = MemoryFilter {
        status: Some(MemoryStatus::Candidate),
        favorite: None,
    };
    assert_eq!(ids(candidates, ""), (healthy.clone(), 2));
    assert_eq!(
        ids(MemoryFilter::default(), "\"good-1\""),
        (healthy[..1].to_vec(), 0)
    );
    let (matched, skipped) = ids(MemoryFilter::default(), "\"shared\"");
    assert_eq!((matched, skipped), (healthy, 3));
    assert_eq!(fixture.rows(), before, "reading changes no row");
}

#[test]
fn a_failure_of_the_database_is_an_error_and_not_a_count() {
    // Given: the full-text index the statement reads is gone.
    let fixture = fixture();
    fixture.lesson("good");
    fixture
        .raw()
        .execute_batch("DROP TABLE memory_fts")
        .unwrap();

    // When / Then
    let read = fixture
        .db()
        .search_memory_filtered_lenient("p", "", MemoryFilter::default());
    assert!(read.is_err(), "{read:?}");
}
