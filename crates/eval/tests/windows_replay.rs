//! Exercise preparation against the machine installation of Git for Windows.
#![cfg(windows)]

use eval::workspace::{CommitIdentity, Workspace, check_recorded_source, prepare};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use storage::thread_start::{ThreadStartSnapshot, UntrackedEntry, UntrackedKind};
use windows_security::installation::{Directory, MachineGit};

fn command(root: &Path, args: &[&str]) -> Output {
    let git = MachineGit::pin().unwrap();
    let root = Directory::pin(root).unwrap();
    let mut cmd = Command::new(git.path());
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(git.path().parent().unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-pager",
            "-c",
            "user.name=Example",
            "-c",
            "user.email=test@example.org",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-C",
        ])
        .arg(root.dos_path().unwrap())
        .args(args)
        .output()
        .unwrap()
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let result = command(root, args);
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn text(root: &Path, args: &[&str]) -> String {
    String::from_utf8(git(root, args))
        .unwrap()
        .trim()
        .to_owned()
}

fn inventory(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap().path();
            if entry.is_dir() {
                collect(root, &entry, files);
            } else {
                files.insert(
                    entry.strip_prefix(root).unwrap().to_owned(),
                    fs::read(&entry).unwrap(),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    files
}

fn identity() -> CommitIdentity {
    CommitIdentity {
        name: "Replay".into(),
        email: "replay@example.org".into(),
    }
}

fn fixture(root: &Path, format: &str) -> (PathBuf, ThreadStartSnapshot) {
    let dir = root.join("ソース tree");
    fs::create_dir(&dir).unwrap();
    git(
        &dir,
        &[
            "init",
            "--quiet",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ],
    );
    fs::create_dir(dir.join("app")).unwrap();
    fs::write(dir.join("app/data.bin"), b"initial\0data").unwrap();
    fs::write(dir.join("line.txt"), b"first\r\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "first"]);
    fs::write(dir.join("line.txt"), b"recorded\r\n").unwrap();
    git(&dir, &["commit", "-qam", "recorded"]);
    let head_commit = text(&dir, &["rev-parse", "HEAD"]);
    fs::write(dir.join("app/data.bin"), b"pending\0binary").unwrap();
    let diff = git(&dir, &["diff", "--binary", "HEAD"]);
    let snapshot = ThreadStartSnapshot {
        head_commit,
        head_ref: Some("refs/heads/main".into()),
        repo_prefix: "app/".into(),
        diff,
        untracked: vec![UntrackedEntry {
            path: "app/新規.txt".into(),
            kind: UntrackedKind::File,
            executable: false,
            content: b"untracked\r\n".to_vec(),
        }],
    };
    (dir, snapshot)
}

fn assert_rebuilt(workspace: &Workspace, snapshot: &ThreadStartSnapshot, later: &str) {
    let root = &workspace.toplevel;
    if snapshot.repo_prefix.is_empty() {
        assert_eq!(workspace.project_dir.as_os_str(), root.as_os_str());
    } else {
        assert_eq!(workspace.project_dir, root.join("app"));
    }
    assert_eq!(text(root, &["rev-parse", "HEAD"]), snapshot.head_commit);
    assert_eq!(text(root, &["rev-list", "--count", "HEAD"]), "2");
    assert_eq!(git(root, &["diff", "--binary", "HEAD"]), snapshot.diff);
    assert_eq!(fs::read(root.join("line.txt")).unwrap(), b"recorded\r\n");
    assert_eq!(
        fs::read(root.join("app/新規.txt")).unwrap(),
        b"untracked\r\n"
    );
    assert_eq!(
        fs::read(root.join("app/data.bin")).unwrap(),
        b"pending\0binary"
    );
    assert_eq!(
        text(root, &["rev-parse", "refs/evorch/eval-start"]),
        workspace.start_tree
    );
    assert_eq!(
        git(
            root,
            &["show", &format!("{}:app/新規.txt", workspace.start_tree)]
        ),
        b"untracked\r\n"
    );
    for repository in [root, &workspace.origin] {
        assert!(
            !command(repository, &["cat-file", "-e", later])
                .status
                .success()
        );
        assert!(text(repository, &["tag"]).is_empty());
        assert!(!repository.join("objects/info/alternates").exists());
    }
    assert!(!root.join(".git/objects/info/alternates").exists());
    assert!(!root.join("later.txt").exists());
    assert!(!root.join(".git/FETCH_HEAD").exists());
}

#[test]
fn native_replays_exclude_future_objects_and_preserve_the_source() {
    for (format, packed) in [("sha1", true), ("sha256", false)] {
        let root = test_support::files::long_tempdir().unwrap();
        let (source, mut snapshot) = fixture(root.path(), format);
        fs::write(source.join("later.txt"), b"later").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-qm", "unrelated future"]);
        git(&source, &["tag", "future-tag"]);
        git(&source, &["branch", "future-branch"]);
        let later = text(&source, &["rev-parse", "HEAD"]);
        if packed {
            git(&source, &["repack", "-ad"]);
            git(&source, &["prune-packed"]);
        } else {
            snapshot.head_ref = None;
            snapshot.repo_prefix.clear();
        }
        git(
            &source,
            &["config", "--local", "core.hooksPath", "unexpected-hooks"],
        );
        git(
            &source,
            &["config", "--local", "url.invalid.insteadOf", "file:"],
        );
        let before = inventory(&source);
        check_recorded_source(&source, &snapshot.head_commit).unwrap();
        let workspace = prepare(
            &source,
            &snapshot,
            &root.path().join("workspace"),
            &identity(),
        )
        .unwrap();
        assert_rebuilt(&workspace, &snapshot, &later);
        if snapshot.head_ref.is_some() {
            assert_eq!(
                text(
                    &workspace.toplevel,
                    &["rev-parse", "--abbrev-ref", "main@{upstream}"]
                ),
                "origin/main"
            );
            assert_eq!(
                text(&workspace.origin, &["rev-parse", "refs/heads/main"]),
                snapshot.head_commit
            );
        } else {
            assert!(
                !command(&workspace.toplevel, &["symbolic-ref", "-q", "HEAD"])
                    .status
                    .success()
            );
            assert!(text(&workspace.origin, &["for-each-ref"]).is_empty());
        }
        assert_eq!(inventory(&source), before);
    }
}

#[test]
fn native_preparation_rejects_redirects_and_aliases_before_checkout() {
    let root = test_support::files::long_tempdir().unwrap();
    let (source, snapshot) = fixture(root.path(), "sha1");
    let target = root.path().join("workspace");
    for id in ["HEAD", "main", "--help", &"0".repeat(40)] {
        assert!(check_recorded_source(&source, id).is_err());
    }
    assert!(prepare(&source, &snapshot, &source.join("nested"), &identity()).is_err());
    assert!(!source.join("nested").exists());
    for name in [
        "../escaped",
        ".GiT/config",
        "app/a:stream",
        "app/aux.txt",
        "app/NAME~1",
        r"app\backslash",
    ] {
        let mut invalid = snapshot.clone();
        invalid.untracked[0].path = name.to_owned();
        assert!(
            prepare(&source, &invalid, &target, &identity()).is_err(),
            "{name}"
        );
        assert!(!target.exists());
    }
    let redirects = source.join(".git/objects/info");
    fs::create_dir_all(&redirects).unwrap();
    fs::write(redirects.join("alternates"), b"../external\n").unwrap();
    assert!(prepare(&source, &snapshot, &target, &identity()).is_err());
    assert!(!target.exists());
    fs::remove_file(redirects.join("alternates")).unwrap();

    let id = &snapshot.head_commit;
    let object = source.join(".git/objects").join(&id[..2]).join(&id[2..]);
    fs::hard_link(&object, root.path().join("alias")).unwrap();
    assert!(check_recorded_source(&source, id).is_err());
}

#[test]
fn native_preparation_validates_patched_tree_before_materialization() {
    let root = test_support::files::long_tempdir().unwrap();
    let (source, mut snapshot) = fixture(root.path(), "sha1");
    let target = root.path().join("workspace");
    snapshot.diff = b"diff --git a/LINE.txt b/LINE.txt\nnew file mode 100644\n--- /dev/null\n+++ b/LINE.txt\n@@ -0,0 +1 @@\n+alias\n".to_vec();
    assert!(prepare(&source, &snapshot, &target, &identity()).is_err());
    assert_eq!(fs::read(target.join("line.txt")).unwrap(), b"recorded\r\n");
}

#[test]
fn untracked_files_share_the_post_patch_names_and_directory_budget() {
    let root = test_support::files::long_tempdir().unwrap();
    let (source, mut snapshot) = fixture(root.path(), "sha1");
    let target = root.path().join("case");
    snapshot.untracked[0].path = "APP/new.txt".into();
    let error = prepare(&source, &snapshot, &target, &identity()).unwrap_err();
    assert!(error.to_string().contains("alias"), "{error}");
    assert!(!target.join("app/new.txt").exists());

    let target = root.path().join("file");
    snapshot.untracked[0].path = "line.txt/child.txt".into();
    let error = prepare(&source, &snapshot, &target, &identity()).unwrap_err();
    assert!(error.to_string().contains("alias"), "{error}");

    let target = root.path().join("many");
    snapshot.diff.clear();
    // 512 distinct chains at 64 entries exactly fill the staging limit
    // before counting the three tracked entries, including the app directory.
    snapshot.untracked = (0..512)
        .map(|n| UntrackedEntry {
            path: format!("dir{n}/{}file", "d/".repeat(62)),
            kind: UntrackedKind::File,
            executable: false,
            content: Vec::new(),
        })
        .collect();
    let error = prepare(&source, &snapshot, &target, &identity()).unwrap_err();
    assert!(
        matches!(&error, eval::workspace::PrepareError::Io(e) if e.kind() == std::io::ErrorKind::FileTooLarge),
        "{error}"
    );
    assert!(!target.join("dir0").exists());
}
