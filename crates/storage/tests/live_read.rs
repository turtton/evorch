//! `Database::open_live_read_only` against a database a writer in another process has
//! open: it sees the newest commit and leaves every file as it found it, and it never
//! creates a side file.
//!
//! The writer is this test binary run again with `LIVE_READ_WRITER` set (see
//! [`writer_process`]): a reader in the writer's own process would share the writer's
//! mapping of the `-shm` file instead of opening it.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use event_bus::{Event, LifecycleEvent};
use storage::{Database, Storage, StorageConfig};

const WRITER_ENV: &str = "LIVE_READ_WRITER";

type Files = BTreeMap<String, (Vec<u8>, i64, i64, u64)>;

/// Every file of the directory: its bytes, modification time, change time and inode.
fn files(dir: &Path) -> Files {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let meta = std::fs::metadata(&path).unwrap();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                #[cfg(windows)]
                (
                    std::fs::read(&path).unwrap(),
                    meta.last_write_time() as i64,
                    meta.creation_time() as i64,
                    windows_security::identity(&std::fs::File::open(&path).unwrap())
                        .unwrap()
                        .1,
                ),
                #[cfg(unix)]
                (
                    std::fs::read(&path).unwrap(),
                    meta.mtime_nsec() + meta.mtime() * 1_000_000_000,
                    meta.ctime_nsec() + meta.ctime() * 1_000_000_000,
                    meta.ino(),
                ),
            )
        })
        .collect()
}

/// Panic naming the file and the attribute that differ.
fn assert_same(before: &Files, after: &Files) {
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>()
    );
    for (name, (bytes, mtime, ctime, inode)) in before {
        let (b2, m2, c2, i2) = &after[name];
        assert!(bytes == b2, "{name}: contents changed");
        assert_eq!(mtime, m2, "{name}: mtime changed");
        assert_eq!(ctime, c2, "{name}: ctime changed");
        assert_eq!(inode, i2, "{name}: replaced");
    }
}

fn event(n: usize) -> Event {
    Event::new(LifecycleEvent::TaskPromptPublished {
        run_id: "run-1".into(),
        parent_run_id: None,
        agent_name: "agent".into(),
        role: "worker".into(),
        prompt: format!("prompt {n}"),
        user_text: None,
        skills: Vec::new(),
    })
}

/// The writer's side of the protocol: one command per line on stdin, one `@@ok@@` line per command (libtest may have written a partial line before it).
/// Without `LIVE_READ_WRITER` it is a test that does nothing.
#[test]
fn writer_process() {
    let Some(dir) = std::env::var_os(WRITER_ENV).map(PathBuf::from) else {
        return;
    };
    let db_path = dir.join("evorch.db");
    let storage = Storage::open(StorageConfig {
        db_path: db_path.clone(),
        // The writer does nothing on its own, so a changed file is the reader's doing.
        flush_interval: Duration::from_secs(3600),
        checkpoint_interval: Duration::from_secs(3600),
        ..StorageConfig::default()
    })
    .unwrap();
    let handle = storage.handle();
    let mut appended = 0;
    println!("\n@@ok@@");
    for line in std::io::stdin().lock().lines() {
        match line.unwrap().as_str() {
            "append" => {
                handle.append_event(None, &event(appended)).unwrap();
                handle.barrier().unwrap();
                appended += 1;
            }
            "truncate" => {
                let other = rusqlite::Connection::open(&db_path).unwrap();
                other
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                    .unwrap();
            }
            "quit" => {
                drop(storage);
                println!("\n@@ok@@");
                return;
            }
            other => panic!("unknown command {other}"),
        }
        println!("\n@@ok@@");
    }
}

struct Writer {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Writer {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "writer_process",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(WRITER_ENV, dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut writer = Self {
            child,
            input,
            output,
        };
        writer.wait_ok();
        writer
    }

    fn wait_ok(&mut self) {
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                self.output.read_line(&mut line).unwrap() > 0,
                "writer ended"
            );
            if line.trim() == "@@ok@@" {
                return;
            }
        }
    }

    fn send(&mut self, command: &str) {
        writeln!(self.input, "{command}").unwrap();
        self.input.flush().unwrap();
        self.wait_ok();
    }

    fn quit(mut self) {
        self.send("quit");
        assert!(self.child.wait().unwrap().success());
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

fn count(path: &Path) -> usize {
    let db = Database::open_live_read_only(path).unwrap();
    db.events_after(0, 1000).unwrap().events.len()
}

#[test]
fn a_live_read_sees_the_newest_commit_and_changes_nothing() {
    // Given: a writer process that holds the database open with rows only in its WAL.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let mut writer = Writer::start(dir.path());
    for _ in 0..3 {
        writer.send("append");
    }
    assert!(dir.path().join("evorch.db-wal").metadata().unwrap().len() > 0);
    assert!(dir.path().join("evorch.db-shm").exists());
    let before = files(dir.path());

    // When: the reader opens, reads and closes.
    let seen = count(&db_path);

    // Then: it saw every commit, and no file changed or appeared.
    assert_eq!(seen, 3);
    assert_same(&before, &files(dir.path()));

    // And: a later commit is visible to the next read.
    writer.send("append");
    assert_eq!(count(&db_path), 4);
    writer.quit();
}

#[test]
fn a_live_read_of_an_emptied_wal_with_its_shm_reads_the_main_file() {
    // Given: a writer whose WAL was checkpointed to zero bytes while it stays open.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    writer.send("truncate");
    let wal = dir.path().join("evorch.db-wal");
    assert_eq!(wal.metadata().unwrap().len(), 0);
    let before = files(dir.path());

    // When / Then: it reads the row and changes nothing.
    assert_eq!(count(&db_path), 1);
    assert_same(&before, &files(dir.path()));

    // And: what the writer writes next is seen.
    writer.send("append");
    assert_eq!(count(&db_path), 2);
    writer.quit();
}

#[test]
fn a_live_read_after_the_writer_closed_fails_without_creating_a_side_file() {
    // Given: a database its writer closed cleanly, so no side file is left.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    writer.quit();
    assert!(!dir.path().join("evorch.db-wal").exists());
    assert!(!dir.path().join("evorch.db-shm").exists());
    let before = files(dir.path());

    // When: the reader opens it.
    let opened = Database::open_live_read_only(&db_path);

    // Then: it fails (it must not create the side files) and nothing changed.
    assert!(opened.is_err());
    assert_same(&before, &files(dir.path()));
}

#[test]
fn a_live_read_of_a_database_whose_writer_was_killed_reads_the_commits_and_changes_nothing() {
    // Given: a writer that died with its side files in place and no one holding them.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    writer.send("append");
    writer.kill();
    assert!(dir.path().join("evorch.db-wal").metadata().unwrap().len() > 0);
    assert!(dir.path().join("evorch.db-shm").exists());
    let before = files(dir.path());

    // When / Then: the commits are read and no file changed.
    assert_eq!(count(&db_path), 2);
    assert_same(&before, &files(dir.path()));
}

#[cfg(windows)]
#[test]
fn missing_shm_is_never_created_even_with_an_existing_wal() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    writer.kill();
    std::fs::remove_file(dir.path().join("evorch.db-shm")).unwrap();
    let before = files(dir.path());
    assert!(before.contains_key("evorch.db-wal"));
    assert!(Database::open_live_read_only(&dir.path().join("evorch.db")).is_err());
    assert_same(&before, &files(dir.path()));
}

#[cfg(windows)]
#[test]
fn a_live_reader_pins_existing_side_files_until_close() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("試行 #1%");
    std::fs::create_dir(&root).unwrap();
    let mut writer = Writer::start(&root);
    writer.send("append");
    writer.kill();
    let path = root.join("evorch.db");
    let shm = root.join("evorch.db-shm");
    let before = files(&root);
    let reader = Database::open_live_read_only_after_checks(&path, || {
        assert!(std::fs::remove_file(&shm).is_err());
        assert!(std::fs::rename(&root, dir.path().join("moved")).is_err());
    })
    .unwrap();
    assert!(std::fs::remove_file(&shm).is_err());
    assert_eq!(reader.events_after(0, 1000).unwrap().events.len(), 1);
    drop(reader);
    assert_same(&before, &files(&root));
    std::fs::remove_file(shm).unwrap();
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn an_empty_wal_of_another_mode_is_refused_and_no_mode_changes() {
    // Given: a writer that is open, a database file of mode 0600, and a WAL emptied by a checkpoint
    // whose mode is wider (SQLite's own open would `fchmod` an empty file to the database's mode).
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let wal = dir.path().join("evorch.db-wal");
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    writer.send("truncate");
    set_mode(&db_path, 0o600);
    set_mode(&wal, 0o644);
    assert_eq!(wal.metadata().unwrap().len(), 0);
    let before = files(dir.path());

    // When: the reader opens, reads and closes.
    let opened = Database::open_live_read_only(&db_path);

    // Then: it is refused before anything is touched, and every mode is as it was.
    assert!(opened.is_err());
    assert_same(&before, &files(dir.path()));
    assert_eq!(mode(&wal), 0o644);
    assert_eq!(mode(&db_path), 0o600);
    writer.quit();
}

#[cfg(unix)]
#[test]
fn an_empty_shm_of_another_mode_is_refused_and_no_mode_changes() {
    // Given: a closed database of mode 0600 with an empty `-wal` of the same mode and an empty
    // `-shm` of a wider one.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    writer.quit();
    set_mode(&db_path, 0o600);
    let (wal, shm) = (
        dir.path().join("evorch.db-wal"),
        dir.path().join("evorch.db-shm"),
    );
    std::fs::write(&wal, b"").unwrap();
    std::fs::write(&shm, b"").unwrap();
    set_mode(&wal, 0o600);
    set_mode(&shm, 0o664);
    let before = files(dir.path());

    // When / Then: refused, and no mode changed.
    assert!(Database::open_live_read_only(&db_path).is_err());
    assert_same(&before, &files(dir.path()));
    assert_eq!(mode(&shm), 0o664);
    assert_eq!(mode(&wal), 0o600);
}

#[cfg(unix)]
#[test]
fn a_wal_of_another_mode_is_refused_whatever_its_length_and_the_open_is_never_reached() {
    // Given: a writer that is open with rows in its WAL, a database of mode 0600 and a WAL of 0644.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let wal = dir.path().join("evorch.db-wal");
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    set_mode(&db_path, 0o600);
    set_mode(&wal, 0o644);
    assert!(wal.metadata().unwrap().len() > 0);
    let before = files(dir.path());

    // When: the reader opens (the hook runs only if every check passed).
    let mut reached = false;
    let opened = Database::open_live_read_only_after_checks(&db_path, || reached = true);

    // Then: it is refused before the database is opened, and nothing changed.
    assert!(opened.is_err());
    assert!(!reached, "the open must not be reached");
    assert_same(&before, &files(dir.path()));

    // And: the writer then empties the WAL, which is what made SQLite `fchmod` it; the reader is
    // still refused and the mode is still the one it was given.
    writer.send("truncate");
    assert_eq!(wal.metadata().unwrap().len(), 0);
    assert!(Database::open_live_read_only(&db_path).is_err());
    assert_eq!(mode(&wal), 0o644);
    assert_eq!(mode(&db_path), 0o600);
    writer.quit();
}

#[cfg(unix)]
#[test]
fn a_wal_the_writer_empties_between_the_last_check_and_the_open_keeps_its_mode_and_is_read() {
    // Given: a writer with rows in its WAL, and side files of the database's own mode (the control).
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let wal = dir.path().join("evorch.db-wal");
    let shm = dir.path().join("evorch.db-shm");
    let mut writer = Writer::start(dir.path());
    writer.send("append");
    writer.send("append");
    let modes = (mode(&db_path), mode(&wal), mode(&shm));
    assert_eq!(modes.0, modes.1);
    assert_eq!(modes.0, modes.2);
    assert!(wal.metadata().unwrap().len() > 0);

    // When: every check has passed and, before the open, the writer checkpoints the WAL to zero
    // bytes (a round trip with the writer, not a delay).
    let opened = Database::open_live_read_only_after_checks(&db_path, || {
        writer.send("truncate");
        assert_eq!(wal.metadata().unwrap().len(), 0);
    })
    .unwrap();

    // Then: the rows are read from the main file, and no mode changed.
    assert_eq!(opened.events_after(0, 1000).unwrap().events.len(), 2);
    drop(opened);
    assert_eq!((mode(&db_path), mode(&wal), mode(&shm)), modes);
    writer.quit();
}

#[cfg(unix)]
#[test]
fn a_mode_changed_after_the_checks_is_caught_when_the_wal_is_opened() {
    // Given: side files of the database's mode that pass every check.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("evorch.db");
    let wal = dir.path().join("evorch.db-wal");
    let mut writer = Writer::start(dir.path());
    writer.send("append");

    // When: the WAL's mode is changed after the checks and before the open.
    let opened = Database::open_live_read_only_after_checks(&db_path, || {
        set_mode(&wal, 0o640);
    });

    // Then: the open of the WAL itself refuses it, and the mode is the one it was given.
    assert!(opened.is_err());
    assert_eq!(mode(&wal), 0o640);
    writer.quit();
}
