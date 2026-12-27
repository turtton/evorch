//! The core archive checker resolves saved family state. Real writer leases,
//! bidirectional binding and the worker barrier protect each collection attempt.

use sandbox::attachments::AttachmentRoot;
use sandbox::scratch::ScratchRoot;
use sha2::{Digest, Sha256};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use workbench_host::archive_grace::ArchiveGrace;
use workbench_host::scratch_archive::{install, sidebar_checker};
use workspace_state::{ProjectId, SidebarDocument, SidebarStore, ThreadId, ThreadRecord};

struct World {
    sockets: test_socket_dir::SocketDir,
    data: tempfile::TempDir,
    scratch: Arc<runtime::scratch::ThreadScratch>,
    _storage: storage::Storage,
    _maintenance: storage::SharedLeases,
    archive: runtime::scratch::archive::ArchiveService,
    sidebar: PathBuf,
}

fn record(id: &str, parent: Option<&str>) -> ThreadRecord {
    let mut record = ThreadRecord::new(ThreadId::new(id), ProjectId::new("p"), id);
    record.parent_thread_id = parent.map(ThreadId::new);
    record
}

fn world() -> World {
    let sockets = test_socket_dir::SocketDir::new();
    let data = tempfile::tempdir().unwrap();
    let sidebar = data.path().join("sidebar.json");
    let config = storage::StorageConfig {
        db_path: data.path().join("archive.db"),
        ..Default::default()
    };
    drop(storage::Database::open(&config).unwrap());
    let maintenance =
        storage::shared_with_wait(&config.db_path, sockets.path(), std::time::Duration::ZERO)
            .unwrap();
    let leases = Arc::new(
        storage::WriterLeases::acquire(&config.db_path, sockets.path(), std::time::Duration::ZERO)
            .unwrap(),
    );
    let storage = storage::Storage::open_with_writer_lease(
        config.clone(),
        maintenance.db_lease().unwrap(),
        leases.db_lease(),
    )
    .unwrap();
    let scratch = Arc::new(
        runtime::scratch::ThreadScratch::for_ownership_root_in(sockets.path(), sockets.path())
            .unwrap(),
    );
    let archive = runtime::scratch::archive::ArchiveService::new(
        &scratch,
        runtime::scratch::archive::authority(
            config,
            sockets.path().into(),
            sidebar.clone(),
            leases,
            scratch.clone(),
        ),
    )
    .unwrap();
    World {
        sockets,
        data,
        scratch,
        archive,
        sidebar,
        _storage: storage,
        _maintenance: maintenance,
    }
}

impl World {
    fn save(&self, threads: Vec<ThreadRecord>, archived: &[&str]) {
        self.save_without(threads, archived, &[]);
    }

    /// Saves the family archived, then drops the `missing` records from the file so
    /// the remaining threads name parents that are not listed.
    fn save_without(&self, threads: Vec<ThreadRecord>, archived: &[&str], missing: &[&str]) {
        let mut document = SidebarDocument::default();
        document
            .sidebar
            .add_project(ProjectId::new("p"), "p", self.data.path())
            .unwrap();
        document.sidebar.threads.extend(threads);
        for id in archived {
            document
                .sidebar
                .set_family_archived(&ThreadId::new(*id), true, 1)
                .unwrap();
        }
        document
            .sidebar
            .threads
            .retain(|thread| !missing.iter().any(|id| thread.id == ThreadId::new(*id)));
        let store = SidebarStore::new(self.sidebar.clone());
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }

    /// A scratch directory with content, owned by this process.
    fn scratch(&self, thread: &str) -> PathBuf {
        let dir = self.scratch.thread_dir(thread);
        let name = sandbox::scratch::ScratchRoot::name_of_entry(
            dir.file_name().unwrap().to_str().unwrap(),
        );
        // Same identity-marked root `ThreadScratch::for_ownership_root` builds, so
        // the owner treats the parent as its own.
        let canonical = self.sockets.path().canonicalize().unwrap();
        let digest = format!("{:x}", Sha256::digest(canonical.as_os_str().as_bytes()));
        let prepared =
            ScratchRoot::fixed_for_owner_in(self.sockets.path(), &digest[..8], &digest, &canonical)
                .unwrap()
                .prepare(name)
                .unwrap();
        assert_eq!(prepared, dir);
        std::fs::write(dir.join("keep"), b"scratch").unwrap();
        dir
    }

    /// One archive pass over `thread`, finished (renamed or kept) on return.
    fn hint_and_wait(&self, thread: &str) {
        self.archive.hint(thread);
        self.archive.barrier().recv().unwrap();
    }
}

#[test]
fn a_saved_archived_thread_is_collected() {
    let w = world();
    w.save(vec![record("t", None)], &["t"]);
    install(
        &w.archive,
        Some(w.sidebar.clone()),
        ArchiveGrace::immediate(),
    );
    let dir = w.scratch("t");
    w.hint_and_wait("t");
    assert!(!dir.exists());
}

#[test]
fn a_saved_unarchived_thread_keeps_its_scratch_and_the_hint_is_dropped() {
    let w = world();
    w.save(vec![record("t", None)], &[]);
    install(
        &w.archive,
        Some(w.sidebar.clone()),
        ArchiveGrace::immediate(),
    );
    let dir = w.scratch("t");
    w.hint_and_wait("t");
    assert!(dir.join("keep").exists());
    // The hint is gone: archiving later without a new hint collects nothing.
    w.save(vec![record("t", None)], &["t"]);
    w.archive.barrier().recv().unwrap();
    assert!(dir.join("keep").exists());
}

#[test]
fn collection_does_not_wait_for_the_sidebar_save_lock() {
    let w = world();
    w.save(vec![record("t", None)], &["t"]);
    install(
        &w.archive,
        Some(w.sidebar.clone()),
        ArchiveGrace::immediate(),
    );
    let dir = w.scratch("t");
    let store = SidebarStore::new(w.sidebar.clone());
    let _held = store.lock().unwrap();
    w.hint_and_wait("t");
    assert!(
        !dir.exists(),
        "the pass finished while the save lock was held"
    );
}

#[test]
fn anything_the_checker_cannot_establish_keeps_the_scratch() {
    // No shared sidebar at all.
    let w = world();
    install(&w.archive, None, ArchiveGrace::immediate());
    let dir = w.scratch("t");
    w.hint_and_wait("t");
    assert!(dir.join("keep").exists());

    // The file is not there, so the thread is unknown.
    install(
        &w.archive,
        Some(w.sidebar.clone()),
        ArchiveGrace::immediate(),
    );
    w.hint_and_wait("t");
    assert!(dir.join("keep").exists());

    // The file cannot be parsed.
    std::fs::write(&w.sidebar, b"{ not json").unwrap();
    w.hint_and_wait("t");
    assert!(dir.join("keep").exists());

    // The thread is listed, but its parent is not: the family is unresolved,
    // even though the thread itself is marked archived.
    w.save_without(
        vec![record("gone", None), record("t", Some("gone"))],
        &["t"],
        &["gone"],
    );
    w.hint_and_wait("t");
    assert!(dir.join("keep").exists());

    // Once the family resolves, the retained hint collects.
    w.save(vec![record("t", None)], &["t"]);
    w.hint_and_wait("t");
    assert!(!dir.exists());
}

#[test]
fn the_checker_answers_from_the_resolved_family_state() {
    let w = world();
    w.save(
        vec![
            record("root", None),
            record("fork", Some("root")),
            record("lone", None),
        ],
        &["root", "fork"],
    );
    let check = sidebar_checker(Some(w.sidebar.clone()), ArchiveGrace::immediate());
    assert!(check("root").unwrap());
    assert!(check("fork").unwrap());
    assert!(!check("lone").unwrap());
    assert_eq!(
        check("missing").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(sidebar_checker(None, ArchiveGrace::immediate())("root").is_err());
}

#[test]
fn collection_never_touches_attachments() {
    use rustix::fs::OFlags;
    use std::io::Write;
    let w = world();
    w.save(vec![record("t", None)], &["t"]);
    install(
        &w.archive,
        Some(w.sidebar.clone()),
        ArchiveGrace::immediate(),
    );
    let dir = w.scratch("t");
    let canonical = Path::new(w.sockets.path()).canonicalize().unwrap();
    let root = AttachmentRoot::for_scope_in(w.sockets.path(), &canonical);
    let files = root.files("t").unwrap();
    files
        .file(
            "sentinel.txt",
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
        )
        .unwrap()
        .write_all(b"attachment")
        .unwrap();
    w.hint_and_wait("t");
    assert!(!dir.exists());
    assert_eq!(
        std::fs::read(files.path().join("sentinel.txt")).unwrap(),
        b"attachment"
    );
    // Test cleanup of the attachment root belongs to the test.
    let _lock = root.lock_thread("t").unwrap();
    root.remove_thread("t").unwrap();
}

const DAY: i64 = 86_400 * 1_000_000_000;

/// A one-day grace over the clock in `now` (Unix nanoseconds).
fn grace_at(now: &Arc<std::sync::atomic::AtomicI64>) -> ArchiveGrace {
    let now = now.clone();
    ArchiveGrace::new(1).with_clock(move || now.load(std::sync::atomic::Ordering::SeqCst))
}

// Given: a family archived at second 1 and a one-day grace / When: its scratch is hinted
// within the grace and again at its end / Then: the first pass keeps it (and drops the hint),
// the pass at the end collects it
#[test]
fn a_family_archive_keeps_its_scratch_until_its_grace_ended() {
    let w = world();
    w.save(vec![record("t", None)], &["t"]);
    let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000_000_000 + DAY - 1));
    install(&w.archive, Some(w.sidebar.clone()), grace_at(&now));
    let dir = w.scratch("t");
    w.hint_and_wait("t");
    assert!(dir.join("keep").exists(), "within the grace");
    now.store(1_000_000_000 + DAY, std::sync::atomic::Ordering::SeqCst);
    w.hint_and_wait("t");
    assert!(!dir.exists(), "at the end of the grace");
}

// Given: archived families with and without a time, and a one-day grace
// When: the checker is asked right at the archive time / Then: only the archive without a time
// is due; no grace answers every archive at once
#[test]
fn an_archive_saved_without_a_time_is_due_at_once() {
    let w = world();
    w.save(
        vec![record("timed", None), record("legacy", None)],
        &["timed", "legacy"],
    );
    let store = SidebarStore::new(w.sidebar.clone());
    {
        let lock = store.lock().unwrap();
        let mut document = store.read(&lock).unwrap();
        for family in &mut document.sidebar.families {
            if family.key == ThreadId::new("legacy") {
                family.archived_at = None;
            }
        }
        store.write(&lock, &document).unwrap();
    }
    let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000_000_000));
    let check = sidebar_checker(Some(w.sidebar.clone()), grace_at(&now));
    assert!(!check("timed").unwrap());
    assert!(check("legacy").unwrap());
    let immediate = sidebar_checker(Some(w.sidebar.clone()), ArchiveGrace::immediate());
    assert!(immediate("timed").unwrap() && immediate("legacy").unwrap());
}
