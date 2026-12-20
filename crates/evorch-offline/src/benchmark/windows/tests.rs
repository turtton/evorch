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
