#![cfg(windows)]
use sandbox::{
    BwrapConfig, BwrapSandbox, CredentialStore, FileCredentialStore, ScratchRoot, Secret,
    attachments::{AttachmentRoot, OFlags},
    owned::{OwnedCommand, OwnedSession},
};
use std::{io::Write, process::Stdio};

#[test]
fn unsupported_isolation_never_launches_a_named_program() {
    let root = tempfile::tempdir().unwrap();
    let config = BwrapConfig::new(root.path().to_owned());
    let ledger = sandbox::SpawnLedger::new();
    let unowned = sandbox::production_sandbox(config.clone()).unwrap();
    let owned = sandbox::platform_owned(config.clone(), &ledger).unwrap();
    for platform in [owned, unowned] {
        assert!(platform.with_network_access().is_err());
        let command = sandbox::CommandSpec {
            program: "cmd.exe".into(),
            args: vec![],
            cwd: None,
            extra_env: vec![],
        };
        assert!(platform.wrap(command).is_err());
    }
    assert_eq!(ledger.child_stats().registered, 0);
    assert!(BwrapSandbox::detect_with_program(std::path::Path::new("cmd.exe"), config).is_err());
}

#[test]
fn private_scopes_retain_files_and_refuse_aliases() {
    let temp = tempfile::tempdir().unwrap();
    let root = ScratchRoot::at(temp.path().join("scratch"));
    assert!(root.prepare("NUL.txt").is_err());
    assert!(root.prepare("trailing.").is_err());
    let dir = root.prepare("thread").unwrap();
    std::fs::write(dir.join("output"), b"hello").unwrap();
    assert!(!root.remove_bounded("thread", 1).unwrap().complete);
    assert!(root.remove_bounded("thread", 8).unwrap().complete);
    let attachments = AttachmentRoot::at(temp.path().join("attachments"));
    let lock = attachments.lock_thread("t").unwrap();
    assert!(attachments.try_lock_thread("t").is_err());
    drop(lock);
    let _lock = attachments.try_lock_thread("t").unwrap();
    let files = attachments.files("t").unwrap();
    assert!(files.file("CON", OFlags::RDONLY).is_err());
    let mut source = files
        .file("input", OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY)
        .unwrap();
    source.write_all(b"hello").unwrap();
    files.promote_to("input", &files, "out").unwrap();
    assert_eq!(files.names().unwrap(), vec!["out"]);
    drop(source);
    drop(files);
    attachments.remove_thread("t").unwrap();
}

#[test]
fn credentials_round_trip_below_a_private_dacl() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("credentials");
    let store = FileCredentialStore::open(&dir).unwrap();
    store
        .set("example", &Secret::from("test".to_owned()))
        .unwrap();
    drop(store);
    let store = FileCredentialStore::open(&dir).unwrap();
    assert_eq!(store.get("example").unwrap().unwrap().expose(), "test");
    store.delete("example").unwrap();
    assert!(store.get("example").unwrap().is_none());
}

#[test]
fn trusted_child_is_owned_before_its_first_instruction() {
    let mut command = OwnedCommand::new(
        std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe"),
    );
    command
        .args(["/d", "/c", "echo", "hello"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = OwnedSession::spawn(&mut command).unwrap();
    assert!(child.id().is_some());
    let mut stdout = child.take_stdout().unwrap();
    let mut stderr = child.take_stderr().unwrap();
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "{status}: {}",
        std::io::read_to_string(&mut stderr).unwrap()
    );
    assert_eq!(
        std::io::read_to_string(&mut stdout).unwrap().trim(),
        "hello"
    );
    assert!(child.id().is_none());
}

#[test]
fn directory_walk_uses_bounded_fresh_cursors_and_rejects_links() {
    use sandbox::{PathAccess, pinned::*};
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let inside = root.join("project");
    std::fs::create_dir(&inside).unwrap();
    std::fs::write(inside.join("alpha"), b"first").unwrap();
    std::fs::write(inside.join("beta"), b"second").unwrap();
    let regions = ResolvedRegions::single(&inside, PathAccess::ReadOnly);
    let directory = regions.select(&inside).unwrap().open().unwrap().into_fd();
    assert_eq!(
        list_directory_names_bounded(&directory, 1).unwrap().len(),
        1
    );
    assert_eq!(list_directory_names(&directory).unwrap().len(), 2);
    assert!(open_child_file(&directory, std::ffi::OsStr::new("alpha:stream")).is_err());
    assert!(open_child_file(&directory, std::ffi::OsStr::new("..")).is_err());
    std::fs::hard_link(inside.join("alpha"), root.join("outside")).unwrap();
    assert!(
        regions
            .select(&inside.join("alpha"))
            .unwrap()
            .open()
            .is_err()
    );
}

#[test]
fn upload_names_and_regions_are_checked_twice() {
    use sandbox::{BoundaryRegion, PathAccess, upload::UploadBatch};
    let base = tempfile::tempdir().unwrap();
    let mut batch = UploadBatch::new_in(base.path(), &[]).unwrap();
    batch
        .write(std::ffi::OsStr::new("報告書.txt"), b"report")
        .unwrap();
    assert_eq!(std::fs::read(&batch.paths()[0]).unwrap(), b"report");
    assert!(
        batch
            .write(std::ffi::OsStr::new("file:alternate"), b"")
            .is_err()
    );
    assert!(
        batch
            .check_regions(&[BoundaryRegion {
                path: base.path().to_owned(),
                access: PathAccess::ReadOnly,
                identity: None
            }])
            .is_err()
    );
}

#[test]
fn replay_creates_link_parents_before_resolving_directory_targets() {
    let mut links: [(&str, &[u8]); 2] = [("a-link", b"z-dir"), ("z-dir/inner", b"../tracked.txt")];
    for _ in 0..2 {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("tracked.txt"), "original").unwrap();
        if let Err((name, error)) = sandbox::pinned::restore_local_links(tmp.path(), &links) {
            if error.raw_os_error() == Some(1314) && std::env::var_os("GITHUB_ACTIONS").is_none() {
                eprintln!("Creating symbolic links requires Developer Mode or privilege");
                return;
            }
            panic!("{name}: {error}");
        }
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("a-link/inner")).unwrap(),
            "original"
        );
        links.reverse();
    }
}
