//! The Git subprocess, directory identity and NTFS alias tests run on Windows.
use super::*;
use std::os::windows::fs::symlink_dir;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("作業 folder");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("入力.txt"), b"before\r\n").unwrap();
    (temp, root, base.join("保存 folder"))
}

#[test]
fn native_git_roundtrips_verbatim_paths_and_crlf() {
    let (_temp, root, dir) = fixture();
    let input = root.join("入力.txt");
    let mut store = SnapshotStore::open(&root, &dir).unwrap();
    assert_eq!(
        fs::read(dir.join("evorch-workspace")).unwrap(),
        root.as_os_str().as_encoded_bytes()
    );
    assert!(!store.git_dir.to_str().unwrap().starts_with(r"\\?\"));
    assert!(fs::rename(&root, root.with_file_name("moved")).is_err());
    let before = store.capture_all().unwrap();
    fs::write(&input, b"modified\r\n").unwrap();
    let after = store.capture_all().unwrap();
    let diff = store.diff(&before, &after).unwrap();
    assert!(diff.contains("+modified\r\n"), "{diff:?}");
    drop(store);
    let mut reopened = SnapshotStore::open(&root, &dir).unwrap();
    reopened.restore_all(&before).unwrap();
    assert_eq!(fs::read(&input).unwrap(), b"before\r\n");
    assert_eq!(before, reopened.capture_all().unwrap());
}

#[test]
fn aliases_streams_and_attributes_cannot_modify_the_index_or_workspace() {
    let (_temp, root, dir) = fixture();
    let mut store = SnapshotStore::open(&root, &dir).unwrap();
    let snapshot = store.capture_all().unwrap();
    let input = root.join("入力.txt");
    fs::write(&input, "after").unwrap();
    let index = dir.join("repository").join("index");
    let original = fs::read(&index).unwrap();
    for name in [".Git", ".GITattributes", "link", "入力.txt:stream"] {
        let path = root.join(name);
        if name == "link" {
            fs::hard_link(&input, &path).unwrap();
        } else {
            fs::write(&path, "untrusted").unwrap();
        }
        assert!(store.capture_all().is_err(), "{name}");
        assert!(store.restore_all(&snapshot).is_err(), "{name}");
        assert_eq!(fs::read(&index).unwrap(), original);
        assert_eq!(fs::read(&input).unwrap(), b"after");
        fs::remove_file(path).unwrap();
    }
    store.restore_all(&snapshot).unwrap();
    assert_eq!(fs::read(&input).unwrap(), b"before\r\n");
}

#[test]
fn reopening_checks_metadata_before_spawning_git() {
    let (_temp, root, dir) = fixture();
    let ledger = SpawnLedger::new();
    let reopen = || SnapshotStore::open_owned(&root, &dir, Some(ledger.clone()));
    let opened = reopen().unwrap();
    for name in ["config", "HEAD"] {
        let path = dir.join("repository").join(name);
        assert!(fs::write(&path, b"modified").is_err());
        assert!(fs::rename(&path, dir.join("moved")).is_err());
    }
    drop(opened);
    let before = ledger.child_stats().registered;
    let repo = dir.join("repository");
    let config = repo.join("config");
    let original = fs::read(&config).unwrap();
    for entry in ["commondir", "hooks", "objects/info/alternates", "config"] {
        let path = repo.join(entry);
        fs::write(&path, b"[include]\n\tpath = other\n").unwrap();
        assert!(reopen().is_err(), "{entry}");
        fs::remove_file(path).unwrap();
    }
    fs::write(&config, original).unwrap();
    let head = repo.join("HEAD");
    let original = fs::read(&head).unwrap();
    fs::write(&head, b"ref: refs/heads/other\n").unwrap();
    assert!(reopen().is_err());
    fs::write(&head, original).unwrap();
    let alias = dir.join("alias");
    fs::hard_link(dir.join("evorch-workspace"), &alias).unwrap();
    assert!(reopen().is_err());
    fs::remove_file(alias).unwrap();
    drop(reopen().unwrap());
    let moved = dir.join("moved");
    fs::rename(&repo, &moved).unwrap();
    assert!(reopen().is_err());
    assert!(!repo.exists());
    if symlink_dir(moved, &repo).is_ok() {
        assert!(reopen().is_err());
    }
    assert_eq!(ledger.child_stats().registered, before);
}

#[test]
fn aliases_cannot_nest_metadata_or_create_a_store_after_close() {
    let (_temp, root, dir) = fixture();
    let alias = root.with_file_name("作業 FOLDER");
    assert!(SnapshotStore::open(&root, &alias.join("snapshots")).is_err());
    assert!(!root.join("snapshots").exists());
    for name in ["store:ads", "store.", "NUL"] {
        assert!(SnapshotStore::open(&root, &dir.with_file_name(name)).is_err());
    }
    let ledger = SpawnLedger::new();
    ledger.close_fence();
    assert!(SnapshotStore::open_owned(&root, &dir, Some(ledger.clone())).is_err());
    assert!(!dir.exists());
    assert_eq!(ledger.child_stats().registered, 0);
}

#[test]
fn conflicting_empty_directory_names_fail_before_index_mutation() {
    let (_temp, root, dir) = fixture();
    let mut store = SnapshotStore::open(&root, &dir).unwrap();
    store.capture_all().unwrap();
    let index = dir.join("repository").join("index");
    let before = fs::read(&index).unwrap();
    fs::create_dir(root.join("straße")).unwrap();
    fs::create_dir(root.join("strasse")).unwrap();
    fs::write(root.join("other"), "after").unwrap();
    assert!(store.capture_all().is_err());
    assert_eq!(fs::read(&index).unwrap(), before);
}

#[test]
fn malformed_manifest_is_rejected_before_checkout() {
    let (_temp, root, dir) = fixture();
    let mut store = SnapshotStore::open(&root, &dir).unwrap();
    let snapshot = store.capture_all().unwrap();
    let files = store.file_tree(&snapshot).unwrap();
    let index = dir.join("repository").join("index");
    let original = fs::read(&index).unwrap();
    let input = root.join("入力.txt");
    fs::write(&input, "after").unwrap();
    let object = |args: &[&str], data: &[u8]| {
        let output = store.benchmark_git(args, Some(data)).unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let mut bad = Vec::new();
    for directories in [
        vec!["entry:stream"],
        vec![".gIt"],
        vec!["first", "FIRST"],
        vec!["folder.", "folder"],
        vec!["input~1"],
    ] {
        let manifest =
            serde_json::json!({"version":1,"directories":directories,"root_mode":null,"modes":{}});
        let blob = object(
            &["hash-object", "-w", "--stdin"],
            manifest.to_string().as_bytes(),
        );
        let entries = format!(
            "100644 blob {blob}\tevorch-benchmark-manifest-v1.json\n040000 tree {}\tfiles\n",
            files.as_str(),
        );
        bad.push(SnapshotId::from_hex(object(&["mktree"], entries.as_bytes())).unwrap());
    }
    for id in bad {
        assert!(store.restore_all(&id).is_err());
        assert_eq!(fs::read(&index).unwrap(), original);
        assert_eq!(fs::read(&input).unwrap(), b"after");
    }
}
