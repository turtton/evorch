use super::*;
use std::{fs, os::windows::fs::symlink_dir};

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir(root.join("Fixture 入力")).unwrap();
        fs::create_dir(root.join("user")).unwrap();
        fs::write(root.join(r"Fixture 入力\verify.exe"), b"stand-in").unwrap();
        fs::write(
            root.join("task.json"),
            serde_json::json!({
                "fixture_dir": r".\Fixture 入力",
                "root_prompt": "verify",
                "target": {"role": "worker", "category": null, "occurrence": 1},
                "verifier": {
                    "program": r".\verify.exe", "args": [],
                    "protected_paths": ["verify.exe"], "allowed_changed_paths": ["answer.txt"]
                },
                "budget": {"max_tokens": 20, "max_tool_calls": 2, "timeout_seconds": 5}
            })
            .to_string(),
        )
        .unwrap();
        Self { _tmp: tmp, root }
    }

    fn prepare(&self, output: &Path) -> BenchmarkResult<(TaskSpec, RecordPaths)> {
        RecordPaths::prepare(
            &self.root.join("task.json"),
            output,
            Some(&self.root.join("user")),
            Some(&self.root.join("cache")),
        )
    }
}

#[test]
fn rejects_settings_and_other_protected_names_before_making_parents() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    for path in [
        r"USER\EVORCH-EVENTS.DB",
        r"User\Evorch-Events.db-Wal\child",
        r"USER\EVORCH-EVENTS.DB.maintenance-lock\sub\record",
        r"USER\EVORCH~1.DB",
        r"CaChE\sub\new",
        r"fixture 入力\missing\record",
        r"extra:stream",
        r"unowned.\record",
        r"NUL\record",
    ] {
        assert!(fixture.prepare(&root.join(path)).is_err(), "{path}");
    }
    assert_eq!(fs::read_dir(root.join("user")).unwrap().count(), 0);
    for path in ["cache", r"Fixture 入力\missing", "unowned"] {
        assert!(!root.join(path).exists());
    }
    let outside = root.join("external");
    fs::create_dir(&outside).unwrap();
    if symlink_dir(&outside, root.join("alias")).is_ok() {
        assert!(fixture.prepare(&root.join(r"alias\record")).is_err());
        assert!(!outside.join("record").exists());
    }
}

#[test]
fn protected_names_are_unique_and_cannot_alias_outputs_or_generated_files() {
    let fixture = Fixture::new();
    let spec = TaskSpec::load(&fixture.root.join("task.json")).unwrap();
    for name in [
        r"vErify.exe",
        r"verify.exe\child",
        r"verify.exe:stream",
        "VERIFY~1.EXE",
        "target/output",
        r".BENCHMARK-TOOL-OUTPUT\log",
        ".GiT/config",
        "file.",
        r"dir\NUL.dat",
    ] {
        let mut bad = spec.clone();
        bad.verifier.allowed_changed_paths = vec![PathBuf::from(name)];
        assert!(bad.validate().is_err(), "{name}");
    }
    for name in ["CON", "lPt1", "aux", "COM0", "prn"] {
        assert!(!crate::benchmark::spec::valid_trial(name));
    }
    assert!(crate::benchmark::spec::valid_trial("trial-2"));
}

#[test]
fn pinned_private_output_copies_only_checked_files_and_refuses_reuse() {
    let fixture = Fixture::new();
    let output = fixture.root.join(r"結果\local\run");
    let (spec, pins) = fixture.prepare(&output).unwrap();
    assert_eq!(spec.fixture_dir, fixture.root.join("Fixture 入力"));
    assert!(windows_security::open_private(&output).is_ok());
    assert!(fixture.prepare(&output).is_err());
    assert!(fs::rename(&output, fixture.root.join("replacement")).is_err());
    let dest = pins.output.path().join("workspace");
    fs::write(spec.fixture_dir.join("answer.txt"), b"snow\r\n").unwrap();
    fs::create_dir(spec.fixture_dir.join(".git")).unwrap();
    fs::create_dir(spec.fixture_dir.join("target")).unwrap();
    fs::create_dir(spec.fixture_dir.join("empty")).unwrap();
    copy_fixture(&spec.fixture_dir, &dest).unwrap();
    assert!(!dest.join(".git").exists());
    assert!(!dest.join("target").exists());
    assert!(dest.join("empty").is_dir());
    let files = file_inventory(&dest).unwrap();
    assert_eq!(files[Path::new("answer.txt")], b"snow\r\n");
    assert_eq!(files[Path::new("verify.exe")], b"stand-in");
    assert_eq!(files.len(), 2);
    assert!(reject_git_metadata(&dest).is_ok());
    fs::create_dir(dest.join(".GIT")).unwrap();
    assert!(reject_git_metadata(&dest).is_err());
}

#[test]
fn aliases_links_and_streams_fail_for_both_inventory_and_copy() {
    let fixture = Fixture::new();
    let root = fixture.root.join("Fixture 入力");
    let source = root.join("verify.exe");
    let alias = root.join("alias");
    fs::hard_link(&source, &alias).unwrap();
    assert!(file_inventory(&root).is_err());
    assert!(copy_fixture(&root, &fixture.root.join("copy1")).is_err());
    fs::remove_file(&alias).unwrap();
    fs::write(root.join("verify.exe:extra"), "not represented").unwrap();
    assert!(file_inventory(&root).is_err());
    assert!(copy_fixture(&root, &fixture.root.join("copy2")).is_err());
    fs::remove_file(root.join("verify.exe:extra")).unwrap();
    if symlink_dir(fixture.root.join("user"), &alias).is_ok() {
        assert!(file_inventory(&root).is_err());
        assert!(copy_fixture(&root, &fixture.root.join("copy3")).is_err());
    }
}

#[test]
fn missing_components_cannot_be_claimed_by_a_second_creator() {
    let fixture = Fixture::new();
    let path = fixture.root.join(r"theirs\sub\record");
    let location = Location::resolve(&path).unwrap();
    fs::create_dir(fixture.root.join("theirs")).unwrap();
    assert!(location.create_parents().is_err());
    assert!(!fixture.root.join(r"theirs\sub").exists());
}

#[test]
fn host_suffixes_are_pinned_and_rechecked_before_use() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let cache = root.join(r"absent\cache");
    let mut host = HostPaths::resolve(Some(&root.join("user")), Some(&cache)).unwrap();
    let candidate = Location::resolve(&root.join(r"ABSENT\Cache\record")).unwrap();
    assert!(host.check_location(&candidate).is_err());
    assert!(!root.join("absent").exists());
    if symlink_dir(root.join("Fixture 入力"), root.join("absent")).is_ok() {
        assert!(host.bind().is_err());
        assert!(!root.join(r"Fixture 入力\cache").exists());
    } else {
        host.bind().unwrap();
        assert!(fs::rename(&cache, root.join("renamed")).is_err());
    }
}

#[test]
fn pinned_suffixes_compare_only_the_components_below_the_same_object() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let parent = Directory::pin(root).unwrap();
    let child = Directory::pin(&root.join("user")).unwrap();
    assert_eq!(
        parent.relative_directory(&child).unwrap(),
        Some(Path::new("user"))
    );
    assert_eq!(child.relative_directory(&parent).unwrap(), None);
    assert_eq!(
        child.relative_directory(&child).unwrap(),
        Some(Path::new(""))
    );
}

#[test]
fn private_record_publication_is_atomic_and_only_confirms_missing_files() {
    use private::{present, publish, read};
    let temp = Fixture::new();
    let record = temp.root.join("record");
    let (_spec, _guards) = temp.prepare(&record).unwrap();
    let path = record.join("report.json");
    let alias = record.join("alias");
    assert!(!present(&path).unwrap());
    publish(&path, b"first").unwrap();
    publish(&path, b"second").unwrap();
    let mut budget = 7;
    assert_eq!(read(&path, &mut budget).unwrap(), b"second");
    assert!(read(&path, &mut budget).is_err());
    fs::hard_link(&path, &alias).unwrap();
    assert!(present(&path).is_err());
    assert!(publish(&path, b"unexpected").is_err());
    assert_eq!(fs::read(&alias).unwrap(), b"second");
    fs::remove_file(alias).unwrap();
    fs::write(record.join("report.json:hidden"), "stream").unwrap();
    assert!(present(&path).is_err());
    assert!(publish(&path, b"unexpected").is_err());
    assert_eq!(fs::read(&path).unwrap(), b"second");
}

#[test]
fn lease_closes_the_exact_marker_or_leaves_interruption_evidence() {
    use crate::benchmark::engine::Lease;
    let temp = Fixture::new();
    let root = temp.root.join("record");
    let (_spec, _guards) = temp.prepare(&root).unwrap();
    let lock = root.join("active.lock");
    let mut lease = Lease::acquire(&root).unwrap();
    lease.executing();
    assert!(Lease::acquire(&root).is_err());
    assert!(fs::rename(&lock, root.join("other")).is_err());
    assert!(fs::remove_file(&lock).is_err());
    lease.published();
    drop(lease);
    assert!(!lock.exists());
    let mut interrupted = Lease::acquire(&root).unwrap();
    interrupted.executing();
    drop(interrupted);
    assert!(lock.is_file());
    assert!(Lease::acquire(&root).is_err());
}

#[test]
fn report_discovery_is_read_only_and_never_follows_a_trial_redirect() {
    let temp = Fixture::new();
    let root = temp.root.join("record");
    let (_spec, _guards) = temp.prepare(&root).unwrap();
    assert!(private::trial_paths(&root).unwrap().is_empty());
    assert!(!root.join("trials").exists());
    let trial = private::trial(&root, "First").unwrap();
    assert!(private::trial(&root, "FIRST").is_err());
    assert_eq!(private::trial_paths(&root).unwrap(), [trial.path()]);
    drop(trial);
    if symlink_dir(temp.root.join("user"), root.join(r"trials\linked")).is_ok() {
        assert!(private::trial_paths(&root).is_err());
    }
}

#[test]
fn replay_requires_the_same_directories_and_exact_trusted_inventory() {
    use crate::benchmark::{
        Baseline, Trial,
        storage::{Metrics, protected_files, skipped_evaluation},
    };
    let temp = Fixture::new();
    let root = temp.root.join("record");
    let (spec, _guards) = temp.prepare(&root).unwrap();
    let workspace = root.join("workspace");
    let trusted = root.join("verifier-fixture");
    copy_fixture(&spec.fixture_dir, &workspace).unwrap();
    copy_fixture(&workspace, &trusted).unwrap();
    windows_security::create_private(&root.join("snapshots")).unwrap();
    fs::create_dir(trusted.join("empty")).unwrap();
    let original_files = file_inventory(&workspace).unwrap();
    let protected = protected_files(&spec, &original_files).unwrap();
    drop(private::BoundDirectories::record(&root, &spec, &original_files, &protected).unwrap());
    let mut baseline = Baseline {
        version: 1,
        user_config_dir: Some(temp.root.join("user")),
        initial_snapshot: "0".repeat(40),
        checkpoint_snapshot: None,
        checkpoint: None,
        local: None,
        full: Trial {
            name: "test".into(),
            candidate: None,
            phase: event_bus::AgentRunPhase::Done,
            final_text: None,
            error: None,
            diff: String::new(),
            metrics: Metrics::default(),
            evaluation: skipped_evaluation(),
        },
        protected,
        spec,
        workspace: workspace.clone(),
        original_files,
        poisoned: None,
    };
    let prepare = |record: &Baseline| {
        private::Replay::prepare(&root, record, None, Some(&temp.root.join("cache")))
    };
    drop(prepare(&baseline).unwrap());
    baseline.spec.verifier.args.push("new argument".into());
    assert!(prepare(&baseline).is_err());
    baseline.spec.verifier.args.clear();
    fs::remove_dir(trusted.join("empty")).unwrap();
    assert!(prepare(&baseline).is_err());
    fs::create_dir(trusted.join("empty")).unwrap();
    fs::write(trusted.join("verify.exe"), b"replacement").unwrap();
    assert!(prepare(&baseline).is_err());
    fs::write(trusted.join("verify.exe"), b"stand-in").unwrap();
    let original = std::mem::take(&mut baseline.protected);
    assert!(prepare(&baseline).is_err());
    baseline.protected = original;
    drop(prepare(&baseline).unwrap());
    fs::rename(&workspace, root.join("old-workspace")).unwrap();
    windows_security::create_private(&workspace).unwrap();
    assert!(prepare(&baseline).is_err());
    assert!(!root.join("trials").exists());
}

#[test]
fn verifier_preflight_refuses_loader_inputs_aliases_and_ambiguous_commands() {
    let temp = Fixture::new();
    let mut spec = TaskSpec::load(&temp.root.join("task.json")).unwrap();
    let protected = file_inventory(&spec.fixture_dir).unwrap();
    let mut original = protected.clone();
    original.insert("notes.txt".into(), b"text".to_vec());
    let dirs = BTreeSet::from([PathBuf::from("Source")]);
    let check = |spec: &TaskSpec| projection::preflight(spec, &original, &protected, &dirs);
    spec.verifier
        .allowed_changed_paths
        .push("Source/sub/新規.rs".into());
    check(&spec).unwrap();
    for bad in [
        "c.dll",
        "verify.exe.config",
        "verify.exe.local/code.rs",
        "verify.exe.manifest",
        "source/sub/code.rs",
        "notes.txt/child.rs",
        "NOTES.txt",
        ".cargo/config.rs",
        ".hidden.py",
        "build/tool.exe",
        "native.ocx",
        "run.cmd",
    ] {
        let mut other = spec.clone();
        other.verifier.allowed_changed_paths.push(bad.into());
        assert!(check(&other).is_err(), "{bad}");
    }
    spec.verifier.args = vec!["space here".into(), "".into(), "文字".into()];
    check(&spec).unwrap();
    for bad in [
        "sh",
        "verify.exe",
        "./VERIFY.exe",
        "./other.exe",
        "./verify.exe | sort",
    ] {
        let mut other = spec.clone();
        other.verifier.program = bad.into();
        assert!(check(&other).is_err(), "{bad}");
    }
    spec.verifier.args.push("%PATH%".into());
    assert!(check(&spec).is_err());
}

#[test]
fn materialize_only_the_frozen_tree_and_approved_replacements_additions_and_deletions() {
    let temp = Fixture::new();
    let mut spec = TaskSpec::load(&temp.root.join("task.json")).unwrap();
    let protected = file_inventory(&spec.fixture_dir).unwrap();
    let mut original = protected.clone();
    original.insert("notes.txt".into(), b"stable".to_vec());
    original.insert("answer.txt".into(), b"old".to_vec());
    original.insert("delete.txt".into(), b"remove".to_vec());
    spec.verifier
        .allowed_changed_paths
        .extend(["src/sub/新規.rs".into(), "delete.txt".into()]);
    let dirs = BTreeSet::from([PathBuf::from("empty")]);
    let mut current = original.clone();
    current.remove(Path::new("delete.txt"));
    current.insert("answer.txt".into(), b"new".to_vec());
    current.insert("src/sub/新規.rs".into(), b"fn main() {}".to_vec());
    current.insert("notes.txt".into(), b"do not import".to_vec());
    current.insert("target/poison".into(), b"cache".to_vec());
    fs::write(spec.fixture_dir.join("verify.exe"), "changed on disk").unwrap();
    let workspace = temp.root.join("fresh");
    let project = |protected: &projection::Files| {
        projection::materialize(&workspace, &spec, &original, &dirs, protected, &current)
    };
    assert!(project(&Default::default()).is_err());
    assert!(!workspace.exists());
    project(&protected).unwrap();
    let (files, actual_dirs) = tree::pristine_inventory(&workspace).unwrap();
    assert_eq!(files.len(), 4);
    assert_eq!(files[Path::new("notes.txt")], b"stable");
    assert_eq!(files[Path::new("answer.txt")], b"new");
    assert_eq!(files[Path::new("src/sub/新規.rs")], b"fn main() {}");
    assert_eq!(files[Path::new("verify.exe")], b"stand-in");
    assert_eq!(
        actual_dirs,
        BTreeSet::from(["empty".into(), "src".into(), "src/sub".into()])
    );
    assert!(project(&protected).is_err());
}

#[test]
fn verifier_artifacts_require_a_new_log_and_no_redirects_or_aliases() {
    let temp = Fixture::new();
    let root = temp.root.join("record");
    let (_spec, _guards) = temp.prepare(&root).unwrap();
    let workspace = root.join("workspace");
    windows_security::create_private(&workspace).unwrap();
    let dir = workspace.join(".benchmark-tool-output");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("result.log");
    fs::write(&path, b"log").unwrap();
    let publish = |path: &Path| private::save_artifact(&root, &workspace, path);
    let alias = workspace.join("other.log");
    fs::hard_link(&path, &alias).unwrap();
    assert!(publish(&path).is_err());
    fs::remove_file(&alias).unwrap();
    fs::write(&alias, b"other").unwrap();
    assert!(publish(&alias).is_err());
    let saved = publish(&path).unwrap();
    assert_eq!(saved, root.join(r"verifier-artifacts\result.log"));
    fs::write(&path, b"later").unwrap();
    assert!(publish(&path).is_err());
    assert_eq!(fs::read(saved).unwrap(), b"log");
}

#[tokio::test]
#[ignore = "requires the standalone Windows checker fixture"]
async fn native_verification_waits_for_exit_rejects_tampering_and_keeps_large_logs() {
    use crate::benchmark::{
        storage::protected_files,
        verifier::{VerificationContext, evaluate},
    };
    use std::sync::Arc;

    let temp = Fixture::new();
    // The benchmark session and verifier run concurrently in this test
    // binary. Its durable shell handle allocator has one process-wide root.
    test_support::isolated_state_dir();
    let record = temp.root.join("record");
    let (mut spec, _guards) = temp.prepare(&record).unwrap();
    let workspace = record.join("workspace");
    let checker = std::env::var_os("EVORCH_TEST_CHECKER").expect("checker fixture");
    fs::copy(checker, spec.fixture_dir.join("verify.exe")).unwrap();
    fs::write(spec.fixture_dir.join(".gitignore"), b"ignored.txt\n").unwrap();
    fs::write(
        spec.fixture_dir.join("verify.sh"),
        "test ! -e target/poison",
    )
    .unwrap();
    fs::create_dir(spec.fixture_dir.join("empty")).unwrap();
    spec.verifier.protected_paths.push("verify.sh".into());
    spec.verifier.args = vec![
        "--benchmark-fixture".into(),
        "two words".into(),
        "".into(),
        "文字".into(),
    ];
    spec.budget.timeout_seconds = 20;
    copy_fixture(&spec.fixture_dir, &workspace).unwrap();
    let fixture = record.join("verifier-fixture");
    copy_fixture(&workspace, &fixture).unwrap();
    let (original_files, directories) = tree::pristine_inventory(&fixture).unwrap();
    let protected = protected_files(&spec, &original_files).unwrap();
    let mut context = Arc::new(VerificationContext {
        spec,
        original_files,
        protected,
        directories,
        fixture,
    });
    fs::create_dir(workspace.join("target")).unwrap();
    fs::write(workspace.join("target/poison"), b"not an input").unwrap();
    fs::write(workspace.join("answer.txt"), b"good").unwrap();
    let pass = evaluate(&workspace, &context).await.unwrap();
    assert!(pass.passed && pass.output.contains("verified"), "{pass:?}");
    fs::write(workspace.join("answer.txt"), b"bad").unwrap();
    let fail = evaluate(&workspace, &context).await.unwrap();
    assert!(
        !fail.passed && fail.output.starts_with("exit_code: 7"),
        "{fail:?}"
    );
    fs::write(workspace.join("unexpected.txt"), b"extra").unwrap();
    let unexpected = evaluate(&workspace, &context).await.unwrap();
    assert_eq!(unexpected.unexpected_changes, [Path::new("unexpected.txt")]);
    fs::remove_file(workspace.join("unexpected.txt")).unwrap();
    fs::write(workspace.join("verify.sh"), b"replacement").unwrap();
    let tamper = evaluate(&workspace, &context).await.unwrap();
    assert_eq!(tamper.verifier_tampered, [Path::new("verify.sh")]);
    fs::write(
        workspace.join("verify.sh"),
        &context.protected[Path::new("verify.sh")],
    )
    .unwrap();

    Arc::get_mut(&mut context).unwrap().spec.verifier.args =
        vec!["--benchmark-fixture".into(), "--large".into()];
    let large = evaluate(&workspace, &context).await.unwrap();
    assert!(
        !large.passed && large.output.starts_with("exit_code: 7"),
        "{large:?}"
    );
    let mut files = fs::read_dir(record.join("verifier-artifacts")).unwrap();
    let log = files.next().unwrap().unwrap().path();
    assert!(files.next().is_none());
    assert!(large.output.contains(&*log.to_string_lossy()), "{large:?}");
    assert!(fs::metadata(&log).unwrap().len() >= 512 << 10);
    let spec = &mut Arc::get_mut(&mut context).unwrap().spec;
    spec.verifier.args[1] = "--wait".into();
    spec.budget.timeout_seconds = 2;
    let timeout = evaluate(&workspace, &context).await.unwrap();
    assert!(
        !timeout.passed && timeout.output.contains("timed out"),
        "{timeout:?}"
    );
    for entry in fs::read_dir(&record).unwrap() {
        assert!(
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".tmp")
        );
    }
}

#[tokio::test]
async fn cancelled_publication_holds_the_record_and_trial_names_until_the_writer_exits() {
    use crate::benchmark::storage::Publication;
    use std::time::Duration;

    let temp = Fixture::new();
    let record = temp.root.join("record");
    let (_, guards) = temp.prepare(&record).unwrap();
    let trial = Publication::new(private::trial(&record, "test").unwrap());
    let path = trial.path().to_owned();
    drop(guards);
    let (started, ready) = tokio::sync::oneshot::channel();
    let (resume, go) = std::sync::mpsc::channel();
    let (drop_on_return, dropped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        trial
            .blocking(move |dir| {
                started.send(()).unwrap();
                go.recv_timeout(Duration::from_secs(20)).unwrap();
                private::publish(&dir.join("events.json"), b"[]")?;
                Ok(drop_on_return)
            })
            .await
    });
    ready.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let moved = temp.root.join("moved");
    for source in [&path, &record] {
        assert!(fs::rename(source, &moved).is_err());
    }
    resume.send(()).unwrap();
    assert!(dropped.await.is_err());
    assert_eq!(fs::read(path.join("events.json")).unwrap(), b"[]");
    fs::rename(path, &moved).unwrap();
    fs::rename(record, temp.root.join("old")).unwrap();
}
