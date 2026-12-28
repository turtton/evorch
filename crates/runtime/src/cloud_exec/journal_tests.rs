use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use cloud::EnvironmentId;
use remote_exec::session::{Incarnation, SessionKey};
use rusqlite::{Connection, OpenFlags};
use storage::cloud_ledger::{CloudDispatchRead, hold_dispatch_commit};
use storage::{Storage, StorageConfig};
use tempfile::TempDir;

use super::*;

fn open() -> (TempDir, Storage, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("journal.db");
    let storage = Storage::open(StorageConfig {
        db_path: db_path.clone(),
        ..Default::default()
    })
    .unwrap();
    (dir, storage, db_path)
}

fn interruption() -> InterruptionId {
    InterruptionId::new("interruption").unwrap()
}

fn entry(call_id: &str) -> DispatchEntry {
    DispatchEntry {
        record_id: uuid::Uuid::new_v4().to_string(),
        key: SessionKey {
            env: EnvironmentId::new("env"),
            incarnation: Incarnation(3),
        },
        run_id: "run".into(),
        call_id: call_id.into(),
        parent_call_id: Some("parent".into()),
        tool: "read".into(),
    }
}

/// The rows another connection sees, so only committed ones.
fn committed(path: &Path) -> i64 {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row("SELECT count(*) FROM cloud_dispatches", [], |row| {
            row.get(0)
        })
        .unwrap()
}

async fn wait(barrier: &Arc<Barrier>) {
    let barrier = barrier.clone();
    tokio::task::spawn_blocking(move || barrier.wait())
        .await
        .unwrap();
}

/// Starts `record` and returns once the writer has inserted the row and not committed it.
async fn held_record(
    storage: &Storage,
) -> (
    tokio::task::JoinHandle<Result<(), JournalError>>,
    Arc<Barrier>,
) {
    let entry = entry("call");
    let barrier = Arc::new(Barrier::new(2));
    hold_dispatch_commit(&entry.record_id, barrier.clone());
    let journal = StoreJournal::new(storage.handle(), interruption());
    let recording = tokio::spawn(async move { journal.record(&entry).await });
    wait(&barrier).await;
    (recording, barrier)
}

// Given: a record held before its commit
// When: the runtime goes on, and the commit is then released
// Then: the record stays pending and unseen while other tasks run, and at Ok another
// connection reads it
#[tokio::test(flavor = "current_thread")]
async fn record_answers_only_after_the_commit() {
    let (_dir, storage, path) = open();
    let (recording, barrier) = held_record(&storage).await;

    let turns = Arc::new(AtomicUsize::new(0));
    let counting = tokio::spawn({
        let turns = turns.clone();
        async move {
            loop {
                turns.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        }
    });
    while turns.load(Ordering::SeqCst) < 3 {
        tokio::task::yield_now().await;
    }
    assert!(!recording.is_finished());
    assert_eq!(committed(&path), 0);

    wait(&barrier).await;
    recording.await.unwrap().unwrap();
    assert_eq!(committed(&path), 1);
    counting.abort();
}

// Given: a record held before its commit
// When: its future is dropped, and the commit is then released
// Then: nothing panics and the write that started is committed
#[tokio::test(flavor = "current_thread")]
async fn a_dropped_record_still_commits() {
    let (_dir, storage, path) = open();
    let (recording, barrier) = held_record(&storage).await;

    recording.abort();
    assert!(recording.await.unwrap_err().is_cancelled());
    assert_eq!(committed(&path), 0);
    wait(&barrier).await;

    // The single writer answers this only after the held job.
    let handle = storage.handle();
    let rows = tokio::task::spawn_blocking(move || handle.cloud_dispatches_of_run("run".into()))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(rows.as_slice(), [CloudDispatchRead::Readable(_)]));
    assert_eq!(committed(&path), 1);
}

// Given: a journal over a real database
// When: a call is recorded twice, out of bounds, over a closed writer or by a write that
// panics
// Then: the second record is a duplicate and every other failure is a failure
#[tokio::test(flavor = "current_thread")]
async fn every_refusal_and_failure_keeps_its_kind() {
    let (_dir, storage, path) = open();
    let journal = StoreJournal::new(storage.handle(), interruption());
    let first = entry("call");
    journal.record(&first).await.unwrap();

    let kind = |result: Result<(), JournalError>| result.unwrap_err().kind;
    assert_eq!(
        kind(journal.record(&first).await),
        JournalErrorKind::Duplicate
    );
    let mut far = entry("far");
    far.key.incarnation = Incarnation(u64::MAX);
    assert_eq!(kind(journal.record(&far).await), JournalErrorKind::Failed);
    let mut unnamed = entry("unnamed");
    unnamed.record_id = "record".into();
    assert_eq!(
        kind(journal.record(&unnamed).await),
        JournalErrorKind::Failed
    );
    assert_eq!(committed(&path), 1);

    let panicking = StoreJournal::with_write(storage.handle(), interruption(), |_, _| {
        panic!("the write panics")
    });
    assert_eq!(
        kind(panicking.record(&entry("panic")).await),
        JournalErrorKind::Failed
    );

    storage.close();
    assert_eq!(
        kind(journal.record(&entry("closed")).await),
        JournalErrorKind::Failed
    );
}
