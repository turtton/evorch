//! Regression for the Win32 SQLite VFS treating a verbatim disk path as UNC.
use super::*;
use crate::MaintenanceGuard;
use rusqlite::{Connection, OpenFlags};
use std::sync::Barrier;
use std::time::Duration;

#[test]
fn local_config_uses_one_drive_path_without_changing_authority() {
    let parent = tempfile::tempdir().unwrap();
    let name = parent.path().join("設定 workspace");
    let plain = ConfigIdentity::new(&name).unwrap();
    let canonical = name.canonicalize().unwrap();
    let verbatim = ConfigIdentity::new(&canonical).unwrap();
    assert!(matches!(plain.config_dir().components().next(),
        Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_))));
    assert_eq!(plain.config_dir(), verbatim.config_dir());
    assert_eq!(plain.identity(), identity(&canonical));
    assert_eq!(plain.identity(), verbatim.identity());
    assert_eq!(
        plain.default_socket().unwrap(),
        verbatim.default_socket().unwrap()
    );
    let other = ConfigIdentity::new(&parent.path().join("other")).unwrap();
    assert!(plain.revalidate_directory(other.config_dir()).is_err());
    let _guard = MaintenanceGuard::acquire(plain.config_dir()).unwrap();
    assert!(matches!(
        MaintenanceGuard::inspect(&canonical),
        Err(InstanceError::AlreadyRunning)
    ));
}

fn checkpoint(db: &Connection) -> (i64, i64, i64) {
    db.query_row("PRAGMA wal_checkpoint(FULL)", [], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .unwrap()
}

#[test]
fn completed_concurrent_reads_do_not_block_the_writer_barrier() {
    let parent = tempfile::tempdir().unwrap();
    let config = ConfigIdentity::new(&parent.path().join("設定")).unwrap();
    let path = config.config_dir().join("evorch-events.db");
    let db = Connection::open(&path).unwrap();
    db.busy_timeout(Duration::from_millis(100)).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE events(id); INSERT INTO events VALUES (1);",
    )
    .unwrap();
    let canonical = config.config_dir().canonicalize().unwrap();
    let reader_config = ConfigIdentity::new(&canonical).unwrap();
    let read_path = reader_config.config_dir().join("evorch-events.db");
    let mut readers: Vec<_> = (0..6)
        .map(|_| {
            Connection::open_with_flags(
                &read_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap()
        })
        .collect();
    let start = Barrier::new(readers.len());
    std::thread::scope(|scope| {
        for reader in &mut readers {
            let start = &start;
            scope.spawn(move || {
                start.wait();
                let mut query = reader.prepare("SELECT count(*) FROM events").unwrap();
                for _ in 0..512 {
                    let value: i64 = query.query_row([], |r| r.get(0)).unwrap();
                    assert_eq!(value, 1);
                }
            });
        }
    });
    // Keep every connection alive across the barrier, just as Core does.
    db.execute_batch("INSERT INTO events VALUES (2)").unwrap();
    let (busy, frames, synced) = checkpoint(&db);
    assert_eq!(busy, 0);
    assert!(frames > 0);
    assert_eq!(frames, synced);

    // A real reader must still prevent the checkpoint.
    readers[0]
        .execute_batch("BEGIN; SELECT * FROM events;")
        .unwrap();
    db.execute_batch("INSERT INTO events VALUES (3)").unwrap();
    assert_eq!(checkpoint(&db).0, 1);
    readers[0].execute_batch("ROLLBACK").unwrap();
    assert_eq!(checkpoint(&db).0, 0);
}
