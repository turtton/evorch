//! The startup leases between processes: another process is refused, the end of a holder
//! releases them, and a duplicated handle keeps them.
//!
//! The other process is this test binary run again with `EVORCH_TEST_LEASE_ROLE` set (see
//! [`lease_child`]).

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const ROLE: &str = "EVORCH_TEST_LEASE_ROLE";
const DB: &str = "EVORCH_TEST_LEASE_DB";
const ROOT: &str = "EVORCH_TEST_LEASE_ROOT";

fn spawn(role: &str, db: &Path, root: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lease_child", "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .env(DB, db)
        .env(ROOT, root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

/// The child's one answer. The harness prints "test <name> ... " before the first line.
fn answer(child: &mut Child) -> String {
    let mut output = BufReader::new(child.stdout.as_mut().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(output.read_line(&mut line).unwrap() > 0, "no answer");
        if let Some((_, rest)) = line.split_once("ACK ") {
            return rest.trim().to_owned();
        }
    }
}

/// What another process sees when it asks for both leases exclusively.
fn probe(db: &Path, root: &Path) -> String {
    let mut child = spawn("probe", db, root);
    let found = answer(&mut child);
    assert!(child.wait().unwrap().success());
    found
}

#[test]
fn lease_child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let db = std::env::var_os(DB).unwrap();
    let root = std::env::var_os(ROOT).unwrap();
    let (db, root) = (Path::new(&db), Path::new(&root));
    if role == "probe" {
        let free = storage::try_exclusive(db, root).unwrap().is_some();
        println!("ACK {}", if free { "free" } else { "busy" });
        return;
    }
    let _leases = storage::shared_with_wait(db, root, Duration::ZERO).unwrap();
    println!("ACK held");
    // Hold until the parent ends this process.
    let _ = std::io::stdin().read(&mut [0]);
}

#[test]
fn the_end_of_another_process_releases_its_leases() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("events.db");
    let root = dir.path().join("root");
    let mut holder = spawn("hold", &db, &root);
    assert_eq!(answer(&mut holder), "held");
    assert!(storage::try_exclusive(&db, &root).unwrap().is_none());

    holder.kill().unwrap();
    holder.wait().unwrap();

    // Windows may release the locks of a killed process after it has exited. A blocking
    // lock on each lease file returns once that happened.
    for lease in [
        dir.path().join("events.db.maintenance-lock"),
        root.join(".ownership-lock"),
    ] {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(lease)
            .unwrap();
        file.lock().unwrap();
        file.unlock().unwrap();
    }
    assert!(storage::try_exclusive(&db, &root).unwrap().is_some());
}

#[test]
fn a_duplicated_handle_keeps_its_lease_from_other_processes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("events.db");
    let root = dir.path().join("root");
    let shared = storage::shared_with_wait(&db, &root, Duration::ZERO).unwrap();
    let database = shared.db_lease().unwrap();
    let ownership = shared.root_lease().unwrap();
    drop(shared);
    assert_eq!(probe(&db, &root), "busy");
    drop(database);
    assert_eq!(probe(&db, &root), "busy");
    drop(ownership);
    assert_eq!(probe(&db, &root), "free");
}
