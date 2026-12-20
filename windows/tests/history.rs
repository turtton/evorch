use std::time::Duration;

#[test]
fn overlapping_snapshots_cannot_overwrite_a_turn() {
    use storage::private_history::History;
    let tmp = tempfile::tempdir().unwrap();
    let open = |resume| History::open(tmp.path(), "id".into(), resume).unwrap();
    let a = open(false);
    let b = open(false);
    a.append("request".into(), "answer".into()).unwrap();
    assert!(b.append("stale".into(), "stale".into()).is_err());
    let saved = open(true);
    assert_eq!(saved.messages().len(), 2);
    assert_eq!(saved.messages()[1].content, "answer");
}

#[test]
fn history_respects_existing_writer_and_maintenance_locks() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = dir.join("windows-history.sqlite3");
    let root = dir.join("owners");
    let history = || storage::private_history::History::open(dir, "id".into(), false);
    let core = storage::WriterLeases::acquire(&db, &root, Duration::ZERO).unwrap();
    assert!(core.has_root_writer());
    assert!(history().is_err());
    drop(core);
    let offline = storage::try_exclusive(&db, &root).unwrap().unwrap();
    assert!(history().is_err());
    drop(offline);
    let active = history().unwrap();
    assert!(storage::try_exclusive(&db, &root).unwrap().is_none());
    drop(active);
    assert!(storage::try_exclusive(&db, &root).unwrap().is_some());
}
