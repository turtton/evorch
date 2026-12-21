//! Git for Windows is the host-side oracle on a synthetic repository.
//! The LPAC uses the Rust worker and never starts Git or reads host config.
use super::*;
#[path = "git_tests/attributes.rs"]
mod attributes;
#[path = "git_tests/linked.rs"]
mod linked;
#[path = "git_tests/merge.rs"]
mod merge;
#[path = "git_tests/partial.rs"]
mod partial;
#[path = "git_tests/sparse.rs"]
mod sparse;
#[path = "git_tests/submodule.rs"]
mod submodule;
use std::{fs::File, path::PathBuf};

struct Fixture {
    temp: tempfile::TempDir,
    workspace: PathBuf,
    private: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_format("sha1")
    }
    fn with_format(format: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("Japanese 日本語");
        let private = temp.path().join("stage");
        crate::create_private(&private).unwrap();
        fs::create_dir_all(workspace.join("sub folder")).unwrap();
        let fixture = Self {
            temp,
            workspace,
            private,
        };
        fixture.git(&["init", "--template=", &format!("--object-format={format}")]);
        fixture.git(&["config", "core.autocrlf", "true"]);
        fixture.git(&["config", "core.filemode", "false"]);
        fixture
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let git = crate::installation::MachineGit::pin().unwrap();
        let mut command = Command::new(git.path());
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(key);
            }
        }
        let result = command
            .env("LANGUAGE", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.temp.path().join("empty"))
            .current_dir(&self.workspace)
            .args([
                "--no-pager",
                "-c",
                "user.email=evorch@example.invalid",
                "-c",
                "user.name=Fixture",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }

    fn session(&self, cwd: &str, path: Option<&str>) -> io::Result<Session> {
        self.prepare(cwd, Invocation::git_diff(path.map(str::to_owned)))
    }

    fn prepare(&self, cwd: &str, invocation: Invocation) -> io::Result<Session> {
        let id = crate::identity(&crate::relative::open_root(&self.workspace)?)?;
        Session::prepare(
            &self.private,
            &self.workspace,
            id,
            Path::new(cwd),
            invocation,
            None,
            &mut || Ok(()),
        )
    }

    fn worker(&self, cwd: &str, path: Option<&str>, success: bool) -> Vec<u8> {
        self.execute(cwd, Invocation::git_diff(path.map(str::to_owned)), success)
    }

    fn execute(&self, cwd: &str, invocation: Invocation, success: bool) -> Vec<u8> {
        let start = Instant::now();
        let mut session = self.prepare(cwd, invocation).unwrap();
        let prepared = start.elapsed();
        let Pipes {
            input,
            output,
            error,
            ..
        } = session.start().unwrap();
        drop(input);
        let drain = |pipe: io::PipeReader| {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                pipe.take(crate::measurement::MAX_OUTPUT as u64 + 1)
                    .read_to_end(&mut bytes)
                    .unwrap();
                bytes
            })
        };
        let stdout = drain(output);
        let stderr = drain(error);
        session.resume().unwrap();
        let status = session.wait(Duration::from_secs(15)).unwrap();
        session.retire().unwrap().cleanup.unwrap();
        let stdout = stdout.join().unwrap();
        let stderr = stderr.join().unwrap();
        eprintln!(
            "LPAC Git worker: prepare={prepared:?}, total={:?}, code={status:#x}, bytes={}",
            start.elapsed(),
            stdout.len()
        );
        assert_eq!(fs::read_dir(&self.private).unwrap().count(), 0);
        assert_eq!(status == 0, success, "{}", String::from_utf8_lossy(&stderr));
        if !success {
            assert!(
                stdout.is_empty(),
                "a rejected repository emitted a partial patch"
            );
            assert!(!stderr.is_empty());
        }
        stdout
    }
}

fn requested() -> bool {
    std::env::var_os("EVORCH_TEST_GIT_WORKER").is_some()
        || std::env::var_os("GITHUB_ACTIONS").is_some()
}

#[test]
fn isolated_index_diff_matches_git_for_windows() {
    if !requested() {
        return;
    }
    let fixture = Fixture::new();
    let path = |relative: &str| fixture.workspace.join(relative);
    type Edit<'a> = (&'a str, &'a [u8], Option<&'a [u8]>);
    let edits: &[Edit<'_>] = &[
        (
            "sub folder/変更.txt",
            b"first\r\nbefore\r\n",
            Some(b"first\r\nafter\r\n"),
        ),
        ("sub folder/space text", b"before\r\n", Some(b"after\r\n")),
        (
            "repeated",
            b"A\r\nB\r\nB\r\nB\r\nC\r\n",
            Some(b"A\r\nB\r\nB\r\nC\r\n"),
        ),
        ("sibling", b"before\r\n", Some(b"elsewhere\r\n")),
        ("deleted file", b"old", None),
        ("empty", b"", None),
        ("binary", b"bin\0abc\r\n", Some(b"bin\0def\r\n")),
        ("binary deletion", b"bin\0abc\r\n", None),
        ("missing newline", b"first\r\nold", Some(b"first\r\nend")),
        ("last line", b"first\r\n", Some(b"end")),
    ];
    for (name, before, _) in edits {
        fs::write(path(name), before).unwrap();
    }
    fixture.git(&["add", "."]);
    fixture.git(&["commit", "-q", "-m", "fixture"]);
    fs::write(path("staged"), b"only in index").unwrap();
    fixture.git(&["add", "staged"]);
    fs::write(path("untracked"), b"not in patch").unwrap();
    for (name, _, after) in edits {
        match after {
            None => fs::remove_file(path(name)).unwrap(),
            Some(bytes) => fs::write(path(name), bytes).unwrap(),
        }
    }
    let file = fixture.git(&["diff", "--", "sub folder/変更.txt"]);
    assert!(String::from_utf8_lossy(&file).contains("+after"));
    assert!(!String::from_utf8_lossy(&file).contains("elsewhere"));
    let directory = fixture.git(&["diff", "--", "sub folder"]);
    let all = fixture.git(&["diff"]);
    assert!(String::from_utf8_lossy(&all).contains("Binary files"));
    assert_eq!(fixture.worker("", None, true), all);
    assert_eq!(fixture.worker("sub folder", Some("."), true), directory);
    assert!(fixture.worker("", Some("staged"), true).is_empty());
    fixture.git(&["repack", "-a", "-d"]);
    assert!(
        fs::read_dir(path(".git/objects/pack"))
            .unwrap()
            .any(|item| item
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "pack"))
    );
    assert_eq!(fixture.worker("", None, true), all);
    for (key, value) in [
        ("core.quotepath", "false"),
        ("core.autocrlf", "false"),
        ("core.autocrlf", "input"),
    ] {
        fixture.git(&["config", key, value]);
        assert_eq!(fixture.worker("", None, true), fixture.git(&["diff"]));
    }
    // The isolated copy must never search project DLLs or execute helpers.
    fs::write(path("libz-1.dll"), b"invalid loader candidate").unwrap();
    fs::write(
        path(".git/config"),
        "[diff]\nexternal = unavailable.exe\n[core]\nfsmonitor = unavailable.exe\n",
    )
    .unwrap();
    assert_eq!(fixture.worker("sub folder", Some("変更.txt"), true), file);
    for path in [
        ".git",
        ".GiT/config",
        "../outside",
        ":(top)foo",
        "C:/windows",
    ] {
        assert!(fixture.session("", Some(path)).is_err());
    }
    assert_eq!(fs::read_dir(&fixture.private).unwrap().count(), 0);
}

#[test]
fn isolated_git_rejects_incomplete_inputs_and_retires_cancelled_workers() {
    if !requested() {
        return;
    }
    let fixture = Fixture::new();
    let path = |relative: &str| fixture.workspace.join(relative);
    fs::write(path("a"), "original\r\n").unwrap();
    fs::write(path("z"), "last\r\n").unwrap();
    fixture.git(&["add", "."]);
    let blob = String::from_utf8(fixture.git(&["rev-parse", ":z"])).unwrap();
    fs::write(path("a"), "change\r\n").unwrap();
    let mut session = fixture.session("", None).unwrap();
    let pipes = session.start().unwrap();
    assert!(
        session
            .resume_with(|| Err::<(), _>(io::ErrorKind::Interrupted.into()))
            .is_err()
    );
    drop(pipes);
    session.retire().unwrap().cleanup.unwrap();
    assert_eq!(fs::read_dir(&fixture.private).unwrap().count(), 0);
    assert!(!fixture.worker("", None, true).is_empty());
    for name in [
        ".git/objects/info/alternates",
        ".gitattributes",
        ".git/objects/pack/a.promisor",
    ] {
        let name = path(name);
        fs::create_dir_all(name.parent().unwrap()).unwrap();
        fs::write(&name, b"unavailable").unwrap();
        fixture.worker("", None, false);
        fs::remove_file(name).unwrap();
    }
    let index = path(".git/index");
    let mut bytes = fs::read(&index).unwrap();
    let original = bytes.clone();
    bytes[12] ^= 1;
    fs::write(&index, bytes).unwrap();
    fixture.worker("", None, false);
    fs::write(index, original).unwrap();
    fs::File::create(path("z"))
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    fixture.worker("", None, false);
    fs::write(path("z"), "different").unwrap();
    let blob = blob.trim();
    let object = path(".git/objects").join(&blob[..2]).join(&blob[2..]);
    fs::rename(object, path("missing")).unwrap();
    fixture.worker("", None, false);
}

#[test]
fn rejects_linked_worker_images_and_locks_the_identity_during_copy() {
    use crate::installation;
    let root = tempfile::tempdir_in(std::env::var_os("LOCALAPPDATA").unwrap()).unwrap();
    let exe = root.path().join("worker.exe");
    let alias = root.path().join("alias.exe");
    fs::write(&exe, b"fixture").unwrap();
    fs::hard_link(&exe, &alias).unwrap();
    assert!(installation::pin_executable(&exe).is_err());
    fs::remove_file(&alias).unwrap();
    let (pinned, _parents) = installation::pin_executable(&exe).unwrap();
    let expected = crate::identity(&pinned).unwrap();
    assert!(fs::write(&exe, b"changed").is_err());
    assert_eq!(
        crate::identity(&File::open(&exe).unwrap()).unwrap(),
        expected
    );
    assert_eq!(fs::read(&exe).unwrap(), b"fixture");
}

#[test]
fn isolated_diff_obeys_tracked_lf_rules_with_or_without_autocrlf() {
    if !requested() {
        return;
    }
    // Seed LF bytes even when Windows checked out the rules file as CRLF.
    // This test changes autocrlf after staging it.
    let rules = include_str!("../../../../.gitattributes").replace("\r\n", "\n");
    let fixture = Fixture::new();
    let path = |name: &str| fixture.workspace.join(name);
    let names = [
        "crates/runtime/skills/builtin/example/SKILL.md",
        "crates/runtime/skills/sibling/a.txt",
        "crates/issue-report/fixtures/example.md",
        "crates/issue-report/fixtures/alternate.MD",
        "crates/issue-report/fixtures/nested/a.md",
        "crates/issue-report/fixtures/data.txt",
        "crates/runtime/tests/fixtures/discord_notices/candidate.txt",
        "crates/runtime/tests/fixtures/discord_notices/sibling.txt",
        "crates/storage/tests/fixtures/discord_reply_input.txt",
        "crates/storage/tests/fixtures/other.txt",
    ];
    let attributes = path(".gitattributes");
    fs::write(&attributes, &rules).unwrap();
    for name in names {
        let target = path(name);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "first\noriginal\n").unwrap();
    }
    fixture.git(&["add", "."]);
    for name in names {
        fs::write(path(name), "first\r\nreplacement\r\n").unwrap();
    }
    for autocrlf in ["true", "false"] {
        fixture.git(&["config", "core.autocrlf", autocrlf]);
        for ignore_case in ["true", "false"] {
            fixture.git(&["config", "core.ignorecase", ignore_case]);
            let git = fixture.git(&["diff"]);
            assert!(!git.is_empty());
            assert_eq!(
                fixture.worker("", None, true),
                git,
                "{autocrlf} {ignore_case}"
            );
        }
    }
    // A path filter cannot hide modified, missing or unsupported attributes.
    let selected = Some(names[0]);
    fs::write(&attributes, format!("{rules}# changed\n")).unwrap();
    fixture.worker("", selected, false);
    fs::remove_file(&attributes).unwrap();
    fixture.worker("", selected, false);
    fs::write(&attributes, &rules).unwrap();
    fs::write(path("crates/.gitattributes"), "*.md filter=unavailable\n").unwrap();
    fixture.worker("", selected, false);
    fs::remove_file(path("crates/.gitattributes")).unwrap();
    fs::write(&attributes, "*.md filter=unavailable\n").unwrap();
    fixture.git(&["add", ".gitattributes"]);
    fixture.worker("", selected, false);
}

#[test]
fn filtered_diff_keeps_the_nearest_repository_and_verified_deletions() {
    if !requested() {
        return;
    }
    let f = Fixture::new();
    let path = |name: &str| f.workspace.join(name);
    fs::create_dir_all(path("src/deleted")).unwrap();
    fs::write(path("src/edited"), "original\r\n").unwrap();
    fs::write(path("src/deleted/file"), "original\r\n").unwrap();
    fs::write(path("elsewhere"), "unrelated").unwrap();
    fs::write(path(".gitattributes"), "/src/** text eol=lf\n").unwrap();
    f.git(&["add", "."]);
    fs::write(path("src/edited"), "changed\r\n").unwrap();
    fs::remove_file(path("src/deleted/file")).unwrap();
    fs::remove_dir(path("src/deleted")).unwrap();
    let modified = f.git(&["diff", "--", "src/edited"]);
    let deleted = f.git(&["diff", "--", "src/deleted/file"]);
    assert!(!modified.is_empty() && !deleted.is_empty());
    assert_eq!(
        f.worker("sub folder", Some("../src/edited"), true),
        modified
    );
    assert_eq!(f.worker("", Some("src/deleted/file"), true), deleted);
    let isolated = |cwd, cmd: &str| f.execute(cwd, Invocation::parse(cmd.into()).unwrap(), true);
    assert_eq!(isolated("src", "git diff -- deleted/file"), deleted);
    fs::hard_link(path("elsewhere"), path("alias")).unwrap();
    assert!(f.session("", None).is_err());
    assert_eq!(f.worker("src", Some("edited"), true), modified);
    assert_eq!(isolated("src", "git diff -- ./edited"), modified);
    assert!(isolated("src", "git diff -- missing").is_empty());
    assert!(f.session("", Some("src/EDITED")).is_err());
    fs::write(path("src/.gitattributes"), "edited -text\n").unwrap();
    f.worker("", Some("src/edited"), false);
    fs::remove_file(path("src/.gitattributes")).unwrap();
    fs::hard_link(path("src/edited"), path("selected-link")).unwrap();
    assert!(f.session("", Some("src/edited")).is_err());
    fs::remove_file(path("selected-link")).unwrap();
    // A nested repository takes precedence, even if the filter names
    // a path that also exists relative to the outer directory.
    f.git(&["-C", "sub folder", "init", "--template="]);
    f.git(&["-C", "sub folder", "config", "core.autocrlf", "true"]);
    fs::write(path("sub folder/elsewhere"), "inside\r\n").unwrap();
    f.git(&["-C", "sub folder", "add", "elsewhere"]);
    fs::write(path("sub folder/elsewhere"), "new\r\n").unwrap();
    let nested = f.git(&["-C", "sub folder", "diff", "--", "elsewhere"]);
    assert!(!nested.is_empty());
    assert_eq!(f.worker("sub folder", Some("elsewhere"), true), nested);
    assert_eq!(isolated("sub folder", "git diff -- elsewhere"), nested);
    assert_eq!(
        isolated("sub folder", "git diff --cached -- elsewhere"),
        f.git(&["-C", "sub folder", "diff", "--cached", "--", "elsewhere"])
    );
    assert!(f.session("sub folder", Some("../src/edited")).is_err());
    assert_eq!(fs::read_dir(&f.private).unwrap().count(), 0);
}

#[test]
fn isolated_replay_reports_the_whole_clone_and_ignores_replaced_start_ref() {
    if !requested() {
        return;
    }
    use crate::measurement::Baseline;
    for format in ["sha1", "sha256"] {
        let f = Fixture::with_format(format);
        let path = |name: &str| f.workspace.join(name);
        let git = |args: &[&str]| String::from_utf8(f.git(args)).unwrap().trim().to_owned();
        git(&["config", "core.autocrlf", "false"]);
        fs::write(path("root.txt"), "first\n").unwrap();
        fs::write(path("sub folder/file.bin"), b"\0data").unwrap();
        git(&["add", "--all"]);
        git(&["commit", "-qm", "base"]);
        let start = git(&["write-tree"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&[
            "clone",
            "--bare",
            "--no-hardlinks",
            "--template=",
            ".",
            ".git/evorch-origin.git",
        ]);
        git(&["repack", "-ad"]);
        git(&["update-ref", "refs/evorch/eval-start", &start]);
        let baseline = Baseline::capture(&f.workspace, &start).unwrap();
        let invocation = || Invocation::measure_replay(baseline.clone());
        assert!(f.prepare("sub folder", invocation()).is_err());
        let measure = |ok| f.execute("", invocation(), ok);
        let before = baseline.decode(&measure(true)).unwrap();
        assert_eq!(before.final_tree, start);
        assert!(before.diff.is_empty());
        fs::write(path("root.txt"), "after\n").unwrap();
        fs::write(path("sub folder/file.bin"), b"\0after").unwrap();
        fs::write(path("追加"), "added\n").unwrap();
        git(&["add", "root.txt"]);
        let substituted = git(&["write-tree"]);
        assert_ne!(substituted, start);
        git(&["update-ref", "refs/evorch/eval-start", &substituted]);
        git(&[
            "--git-dir=.git/evorch-origin.git",
            "update-ref",
            "refs/heads/new",
            &head,
        ]);
        let index = fs::read(path(".git/index")).unwrap();
        let measured = baseline.decode(&measure(true)).unwrap();
        assert_eq!(measured.origin_refs.get("refs/heads/new"), Some(&head));
        let patch = String::from_utf8(measured.diff).unwrap();
        for expected in ["-first\n+after\n", "GIT binary patch", "+added"] {
            assert!(patch.contains(expected), "{patch}");
        }
        assert_eq!(fs::read(path(".git/index")).unwrap(), index);
        git(&["add", "--all"]);
        assert_eq!(git(&["write-tree"]), measured.final_tree);
        fs::write(path(".git/config"), "[core]\n\tignorecase = false\n").unwrap();
        measure(false);
    }
}

#[test]
fn isolated_index_diff_supports_sha256_for_loose_and_packed_objects() {
    if !requested() {
        return;
    }
    let f = Fixture::with_format("sha256");
    let path = |file: &str| f.workspace.join(file);
    fs::write(path("sub folder/例.txt"), b"original\r\n").unwrap();
    fs::write(path("bin"), b"bin\0old").unwrap();
    fs::write(path("deleted"), b"deleted").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-qm", "fixture"]);
    fs::write(path("sub folder/例.txt"), b"after\r\n").unwrap();
    fs::write(path("bin"), b"bin\0new").unwrap();
    fs::remove_file(path("deleted")).unwrap();
    let expected = f.git(&["diff"]);
    assert!(String::from_utf8_lossy(&expected).contains("+after"));
    assert_eq!(f.worker("", None, true), expected);
    f.git(&["repack", "-ad"]);
    assert_eq!(f.worker("", None, true), expected);
    f.git(&["update-index", "--index-version=4"]);
    assert_eq!(
        &fs::read(path(".git/index")).unwrap()[4..8],
        &4u32.to_be_bytes()
    );
    assert_eq!(f.worker("", None, true), expected);
    assert_eq!(
        f.worker("sub folder", Some("例.txt"), true),
        f.git(&["diff", "--", "sub folder/例.txt"])
    );
    // The configured type, index checksum and object database must all
    // agree before any part of the output leaves the worker.
    fs::write(path(".git/config"), "[core]\nrepositoryformatversion=0\n").unwrap();
    f.worker("", None, false);
}

#[test]
fn isolated_diff_matches_git_for_auto_text_and_overlapping_root_rules() {
    if !requested() {
        return;
    }
    let f = Fixture::new();
    let put = |name: &str, data: &[u8]| fs::write(f.workspace.join(name), data).unwrap();
    f.git(&["config", "core.autocrlf", "false"]);
    put("preserve", b"before\r\n");
    f.git(&["add", "preserve"]);
    put(".gitattributes", b"* text=auto\n*.rs text eol=lf\n*.bat eol=crlf\n*.raw -text\n/src/** text\n/src/*.bin -text\n");
    fs::create_dir(f.workspace.join("src")).unwrap();
    let names = [
        "sub folder/例.rs",
        "sub folder/make.bat",
        "example.raw",
        "auto",
        "src/file",
        "src/data.bin",
        "control",
    ];
    for name in names {
        put(name, b"before\r\n");
    }
    f.git(&["add", "."]);
    for name in names {
        put(name, b"replacement\r\n");
    }
    put("control", b"\x01\x02new\r\n");
    put("preserve", b"keep this\r\n");
    for autocrlf in ["false", "true"] {
        f.git(&["config", "core.autocrlf", autocrlf]);
        let expected = f.git(&["diff"]);
        let text = String::from_utf8_lossy(&expected);
        assert!(text.contains("+keep this\r\n"));
        assert!(text.contains("+replacement\n"));
        assert!(text.contains("+replacement\r\n"));
        assert_eq!(f.worker("", None, true), expected);
    }
}

#[test]
fn isolated_head_queries_find_the_nearest_repository_and_match_git() {
    if !requested() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let f = Fixture::with_format(format);
        let query =
            |cmd: &str, ok| f.execute("sub folder", Invocation::parse(cmd.into()).unwrap(), ok);
        let branch = "git branch --show-current";
        let commit = "git rev-parse HEAD";
        f.git(&["symbolic-ref", "HEAD", "refs/heads/topic/実験"]);
        fs::write(f.workspace.join("outside"), b"not needed").unwrap();
        fs::hard_link(f.workspace.join("outside"), f.workspace.join("other")).unwrap();
        assert_eq!(query(branch, true), f.git(&["branch", "--show-current"]));
        query(commit, false);
        f.git(&["commit", "--allow-empty", "-qm", "example"]);
        f.git(&["pack-refs", "--all"]);
        let id = f.git(&["rev-parse", "HEAD"]);
        assert_eq!(query(commit, true), id);
        assert_eq!(query(branch, true), f.git(&["branch", "--show-current"]));
        fs::write(f.workspace.join(".git/HEAD"), &id).unwrap();
        assert_eq!(query(commit, true), id);
        assert!(query(branch, true).is_empty());
        f.git(&["commit", "--allow-empty", "-qm", "shallow tip"]);
        assert_eq!(query("git rev-parse HEAD~1", true), id);
        assert_eq!(
            query("git rev-parse --short HEAD~1", true),
            f.git(&["rev-parse", "--short", "HEAD~1"])
        );
        let tip = f.git(&["rev-parse", "HEAD"]);
        let name = std::str::from_utf8(&id).unwrap().trim_end();
        let parent = f
            .workspace
            .join(".git/objects")
            .join(&name[..2])
            .join(&name[2..]);
        let shallow = f.workspace.join(".git/shallow");
        fs::write(&shallow, &tip).unwrap();
        query("git rev-parse HEAD~1", false);
        let held = f.temp.path().join("held");
        fs::rename(&parent, &held).unwrap();
        assert_eq!(query("git log -2 --format=%H", true), tip);
        assert_eq!(fs::read(&shallow).unwrap(), tip);
        assert!(!parent.exists());
        let lock = f.workspace.join(".git/shallow.lock");
        fs::write(&lock, b"").unwrap();
        assert!(
            f.prepare(
                "sub folder",
                Invocation::shell("git log -2 --oneline".into()).unwrap()
            )
            .is_err()
        );
        fs::remove_file(lock).unwrap();
        fs::remove_file(shallow).unwrap();
        query("git log -2 --format=%H", false);
        fs::rename(held, &parent).unwrap();
        f.git(&[
            "-C",
            "sub folder",
            "init",
            "--template=",
            "--initial-branch=inside",
        ]);
        assert_eq!(query(branch, true), b"inside\n");
        query(commit, false);
    }
}

#[test]
fn isolated_git_shell_diff_and_list_match_nearest_repository_without_writes() {
    if !requested() {
        return;
    }
    let f = Fixture::new();
    let path = |name: &str| f.workspace.join(name);
    let query = |cwd: &str, cmd: &str| f.execute(cwd, Invocation::parse(cmd.into()).unwrap(), true);
    for name in [
        "root",
        "sub folder/例.txt",
        "sub folder/some text",
        "sub folder/deleted",
    ] {
        fs::write(path(name), b"before\r\n").unwrap();
    }
    f.git(&["add", "."]);
    fs::write(path("root"), b"also shown from subfolder\r\n").unwrap();
    fs::write(path("sub folder/例.txt"), b"after\r\n").unwrap();
    fs::remove_file(path("sub folder/deleted")).unwrap();
    fs::write(path("sub folder/untracked"), b"do not list").unwrap();
    for quote in ["true", "false"] {
        f.git(&["config", "core.quotepath", quote]);
        let all = f.git(&["diff"]);
        let listed = f.git(&["-C", "sub folder", "ls-files"]);
        assert!(String::from_utf8_lossy(&all).contains("also shown from subfolder"));
        assert!(String::from_utf8_lossy(&listed).contains("deleted"));
        let index = fs::read(path(".git/index")).unwrap();
        assert_eq!(query("sub folder", "git diff"), all);
        assert_eq!(query("sub folder", "git ls-files"), listed);
        assert_eq!(fs::read(path(".git/index")).unwrap(), index);
        assert_eq!(fs::read(path("sub folder/例.txt")).unwrap(), b"after\r\n");
        assert!(!path(".git/index.lock").exists());
    }
    f.git(&["-C", "sub folder", "init", "--template="]);
    f.git(&["-C", "sub folder", "add", "untracked"]);
    assert_eq!(query("sub folder", "git ls-files"), b"untracked\n");
    assert!(query("sub folder", "git diff").is_empty());
    fs::hard_link(path("root"), path("sub folder/alias")).unwrap();
    assert_eq!(query("sub folder", "git ls-files"), b"untracked\n");
    assert_eq!(query("", "git ls-files"), f.git(&["ls-files"]));
    assert!(f.session("sub folder", None).is_err());
}

#[test]
fn isolated_status_reports_staged_unstaged_and_untracked_without_mutation() {
    if !requested() {
        return;
    }
    let f = Fixture::new();
    let path = |name: &str| f.workspace.join(name);
    let status = |format: &str, extra: &str, success| {
        let cmd = format!("git status {format} --untracked-files=all{extra}");
        f.execute("", Invocation::parse(cmd).unwrap(), success)
    };
    let check = |format: &str, extra: &str| {
        let mut args = vec!["status", format, "--untracked-files=all"];
        if !extra.is_empty() {
            args.push(extra.trim());
        }
        let expected = f.git(&args);
        let index = fs::read(path(".git/index")).ok();
        assert_eq!(status(format, extra, true), expected);
        assert_eq!(fs::read(path(".git/index")).ok(), index);
        assert!(!path(".git/index.lock").exists());
    };
    fs::write(path("sub folder/例.txt"), b"first\r\n").unwrap();
    check("--short", "");
    fs::write(path("gone"), b"before\r\n").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-qm", "base"]);
    f.git(&["pack-refs", "--all"]);
    fs::write(path("sub folder/例.txt"), b"staged\r\n").unwrap();
    fs::write(path("new"), b"new\r\n").unwrap();
    f.git(&["add", "."]);
    fs::write(path("sub folder/例.txt"), b"working\r\n").unwrap();
    fs::write(path(".gitignore"), b"*.log\n").unwrap();
    fs::write(path("ignored.log"), b"ignored\r\n").unwrap();
    fs::write(path("sub folder/untracked"), b"show me").unwrap();
    check("--porcelain=v1", "");
    f.git(&["update-index", "--force-remove", "gone"]);
    status("--short", "", false);
    check("--short", " --no-renames");
    assert_eq!(fs::read(path("gone")).unwrap(), b"before\r\n");
    for format in ["--short", "--porcelain=v1"] {
        let cmd = Invocation::parse(format!("git status {format} --no-renames")).unwrap();
        let expected = f.git(&["-C", "sub folder", "status", format, "--no-renames"]);
        assert_eq!(f.execute("sub folder", cmd, true), expected);
    }
    fs::write(path(".git/HEAD"), b"ref: refs/heads/../invalid\n").unwrap();
    status("--short", " --no-renames", false);
}

#[test]
fn isolated_cached_diff_checks_staged_content_and_rejects_partial_patches() {
    if !requested() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let f = Fixture::with_format(format);
        let path = |name: &str| f.workspace.join(name);
        let query =
            |cmd: &str, ok| f.execute("sub folder", Invocation::parse(cmd.into()).unwrap(), ok);
        let check = |flag: &str| {
            let expected = f.git(&["diff", flag]);
            assert!(!expected.is_empty());
            let index = fs::read(path(".git/index")).unwrap();
            assert_eq!(query(&format!("git diff {flag}"), true), expected);
            assert_eq!(fs::read(path(".git/index")).unwrap(), index);
        };
        fs::write(path("main"), b"base\r\n").unwrap();
        fs::write(path("sub folder/例.txt"), b"text\r\n").unwrap();
        fs::write(path("empty"), []).unwrap();
        fs::write(path("binary"), b"\0start").unwrap();
        f.git(&["add", "."]);
        check("--cached");
        for format in ["--numstat", "--shortstat", "--stat"] {
            assert_eq!(
                query(&format!("git diff --cached {format}"), true),
                f.git(&["diff", "--cached", format])
            );
            assert_eq!(
                query(&format!("git diff {format} --cached -- 例.txt"), true),
                f.git(&["diff", format, "--cached", "--", "sub folder/例.txt"])
            );
        }
        query("git diff HEAD", false);
        assert_eq!(
            query("git diff --cached -- 例.txt", true),
            f.git(&["diff", "--cached", "--", "sub folder/例.txt"])
        );
        f.git(&["commit", "-qm", "start"]);
        f.git(&["pack-refs", "--all"]);
        fs::write(path("main"), b"staged\r\n").unwrap();
        fs::write(path("binary"), b"\0end").unwrap();
        f.git(&["add", "main", "binary"]);
        f.git(&["update-index", "--chmod=+x", "sub folder/例.txt"]);
        f.git(&["update-index", "--force-remove", "empty"]);
        fs::write(path("main"), b"other\r\n").unwrap();
        check("--staged");
        fs::write(path("empty"), b"recreated after removal").unwrap();
        check("HEAD");
        fs::write(path("added"), b"extra").unwrap();
        f.git(&["add", "added"]);
        query("git diff --cached", false);
        query("git diff HEAD", false);
        assert_eq!(
            query("git diff --no-renames HEAD", true),
            f.git(&["diff", "--no-renames", "HEAD"])
        );
        assert_eq!(
            query("git diff HEAD -- .", true),
            f.git(&["-C", "sub folder", "diff", "HEAD", "--", "."])
        );
        assert_eq!(
            query("git diff --staged -- .", true),
            f.git(&["-C", "sub folder", "diff", "--staged", "--", "."])
        );
        assert_eq!(
            query("git diff --cached --no-renames", true),
            f.git(&["diff", "--cached", "--no-renames"])
        );
        for (script, path) in [
            ("git diff --cached -- empty", "empty"),
            ("git diff --staged -- added", "added"),
            (r#"git diff --cached -- "sub folder""#, "sub folder"),
            (
                r#"git diff --staged -- "sub folder/例.txt""#,
                "sub folder/例.txt",
            ),
        ] {
            let expected = f.git(&["diff", "--cached", "--", path]);
            assert!(!expected.is_empty());
            assert_eq!(
                f.execute("", Invocation::parse(script.into()).unwrap(), true),
                expected
            );
        }
        fs::remove_file(path("added")).unwrap();
        check("HEAD");
        f.git(&["update-index", "--force-remove", "added"]);
        // A late missing blob must not leak the patch for "binary".
        let unknown = "f".repeat(if format == "sha1" { 40 } else { 64 });
        f.git(&[
            "update-index",
            "--cacheinfo",
            &format!("100644,{unknown},main"),
        ]);
        query("git diff --cached", false);
        query("git diff --cached --numstat", false);
        query("git diff --cached --shortstat", false);
        query("git diff --cached --stat", false);
        if format == "sha1" {
            fs::write(path("main"), vec![0; (16 << 20) + 1]).unwrap();
            f.git(&["add", "main"]);
            query("git diff --staged", false);
        }
    }
}

#[test]
fn unfiltered_diff_checks_the_index_before_omitting_unrelated_build_output() {
    if !requested() {
        return;
    }
    let f = Fixture::new();
    let target = f.workspace.join("target");
    fs::create_dir(&target).unwrap();
    let tracked = target.join("versioned.txt");
    let text = f.workspace.join("sub folder/changed.txt");
    fs::write(&text, b"before\n").unwrap();
    fs::write(&tracked, b"tracked\n").unwrap();
    fs::write(f.workspace.join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
    f.git(&["add", "."]);
    fs::write(&text, b"after\r\n").unwrap();
    fs::write(&tracked, b"also edited\r\n").unwrap();
    let normal = f.git(&["diff"]);
    assert!(String::from_utf8_lossy(&normal).contains("also edited"));
    assert_eq!(f.worker("", None, true), normal);

    fs::remove_file(&tracked).unwrap();
    let deleted = f.git(&["diff"]);
    assert!(String::from_utf8_lossy(&deleted).contains("-tracked"));
    assert_eq!(f.worker("", None, true), deleted);
    let data = f.temp.path().join("unrelated");
    fs::write(&data, "not project data").unwrap();
    let alias = target.join("object.lib");
    fs::hard_link(&data, &alias).unwrap();
    // An omitted tracked deletion must not produce even the unrelated patch.
    f.worker("", None, false);
    f.git(&["update-index", "--force-remove", "target/versioned.txt"]);
    let expected = f.git(&["diff"]);
    assert!(String::from_utf8_lossy(&expected).contains("+after\n"));
    assert_eq!(f.worker("", None, true), expected);
    assert_eq!(
        f.execute(
            "sub folder",
            Invocation::parse("git diff".into()).unwrap(),
            true
        ),
        expected
    );
    for script in [
        "git diff -- target",
        "git diff --cached -- target",
        "git diff HEAD -- target",
    ] {
        assert!(
            f.prepare("", Invocation::parse(script.into()).unwrap())
                .is_err(),
            "{script}"
        );
    }
    assert!(f.session("target", None).is_err());

    fs::write(
        f.workspace.join("sub folder/.gitattributes"),
        "* diff=custom\n",
    )
    .unwrap();
    f.worker("", None, false);
    fs::remove_file(f.workspace.join("sub folder/.gitattributes")).unwrap();
    fs::hard_link(&data, f.workspace.join("other")).unwrap();
    assert!(f.session("", None).is_err());
    fs::remove_file(f.workspace.join("other")).unwrap();
    f.git(&["-C", "sub folder", "init", "--template="]);
    assert!(f.session("sub folder", None).is_err());
    assert_eq!(fs::read_to_string(&data).unwrap(), "not project data");
    assert_eq!(fs::read_dir(&f.private).unwrap().count(), 0);
}

#[test]
fn a_build_directory_must_be_untracked_and_excluded_to_omit_it_from_status() {
    if !requested() {
        return;
    }
    let f = Fixture::new();
    let path = |p: &str| f.workspace.join(p);
    let execute =
        |cwd: &str, script: &str, ok| f.execute(cwd, Invocation::parse(script.into()).unwrap(), ok);
    let compare = |cwd: &str, script: &str| {
        let mut args = vec!["-C", cwd];
        args.extend(script.split_ascii_whitespace().skip(1));
        let expected = f.git(&args);
        assert_eq!(execute(cwd, script, true), expected, "{script}");
    };
    let ignored = path(".gitignore");
    let file = path("sub folder/変更.txt");
    fs::write(&ignored, "/target/\n").unwrap();
    fs::write(&file, "before\n").unwrap();
    f.git(&["add", "."]);
    fs::create_dir(path("target")).unwrap();
    let outside = f.temp.path().join("unrelated");
    fs::write(&outside, "private").unwrap();
    fs::hard_link(&outside, path("target/item")).unwrap();

    compare("sub folder", "git diff --cached");
    compare("sub folder", "git status --porcelain -uall");
    compare("sub folder", "git status -sb");
    execute("", "git diff HEAD", false);
    f.git(&["commit", "-qm", "base"]);
    let current = String::from_utf8(f.git(&["branch", "--show-current"])).unwrap();
    f.git(&["config", "remote.origin.url", "file:///unused"]);
    f.git(&[
        "config",
        "remote.origin.fetch",
        "+refs/heads/*:refs/remotes/origin/*",
    ]);
    f.git(&[
        "config",
        &format!("branch.{}.remote", current.trim()),
        "origin",
    ]);
    f.git(&[
        "config",
        &format!("branch.{}.merge", current.trim()),
        "refs/heads/main",
    ]);
    compare("sub folder", "git status -sb");
    f.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    fs::write(&file, b"staged\r\n").unwrap();
    f.git(&["add", "."]);
    fs::write(&file, b"working\r\n").unwrap();
    fs::write(path("note.txt"), "visible").unwrap();
    for script in [
        "git diff --staged",
        "git diff HEAD",
        "git status -s",
        "git status --short --branch",
        "git status --porcelain -b -uall",
        "git status --porcelain -uall",
        "git status --short -uno",
    ] {
        compare("sub folder", script);
    }

    // Child-only rules can have exceptions. A later negation in the
    // worktree also wins over a full exclusion in the repository.
    fs::write(&ignored, "target/*\n").unwrap();
    execute("", "git status -s", false);
    fs::create_dir_all(path(".git/info")).unwrap();
    fs::write(path(".git/info/exclude"), "target/\n").unwrap();
    fs::write(&ignored, "!target/\n").unwrap();
    execute("", "git status --porcelain -uall", false);
    compare("sub folder", "git status -s -uno");
    fs::write(&ignored, "").unwrap();
    compare("sub folder", "git status -s");

    // Keep a case variant first only in the index and then only in HEAD.
    let blob = f.git(&["rev-parse", "HEAD:.gitignore"]);
    let oid = std::str::from_utf8(&blob).unwrap().trim();
    f.git(&["config", "core.ignorecase", "false"]);
    f.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("100644,{oid},Target/file"),
    ]);
    for stage in 0..=1 {
        for script in ["git diff --cached", "git diff HEAD", "git status -s -uno"] {
            execute("", script, false);
        }
        if stage == 0 {
            f.git(&["commit", "-qm", "previously tracked"]);
            f.git(&["read-tree", "--empty"]);
        }
    }
    assert_eq!(fs::read_to_string(outside).unwrap(), "private");
}

#[test]
fn isolated_git_show_reads_the_committed_blob_without_a_working_file() {
    if !requested() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let f = Fixture::with_format(format);
        let query =
            |cmd: &str, ok| f.execute("sub folder", Invocation::shell(cmd.into()).unwrap(), ok);
        query("git show HEAD:root", false);
        let root = f.workspace.join("root");
        let sub = f.workspace.join("sub folder/変更.txt");
        fs::write(&sub, b"parent\n").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "parent"]);
        fs::write(&root, b"raw\0\r\n\xffend").unwrap();
        fs::write(&sub, b"saved\r\nno newline").unwrap();
        fs::write(f.workspace.join("empty"), b"").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "saved"]);
        fs::write(&sub, b"staged\n").unwrap();
        f.git(&["add", "."]);
        fs::write(&sub, b"working\n").unwrap();
        fs::remove_file(&root).unwrap();
        fs::hard_link(&sub, f.workspace.join("unrelated")).unwrap();
        let check = || {
            for operand in [
                "HEAD:root",
                "HEAD:./変更.txt",
                "HEAD~1:./変更.txt",
                "HEAD~1:sub folder/変更.txt",
                "HEAD:sub folder/変更.txt",
                "HEAD:empty",
            ] {
                assert_eq!(
                    query(&format!(r#"git show "{operand}""#), true),
                    f.git(&["-C", "sub folder", "show", operand]),
                    "{operand}"
                );
            }
        };
        check();
        f.git(&["repack", "-ad"]);
        let tip = f.git(&["rev-parse", "HEAD"]);
        fs::write(f.workspace.join(".git/HEAD"), tip).unwrap();
        check();
        for bad in [
            "HEAD:ROOT",
            "HEAD~1:root",
            "HEAD~2:./変更.txt",
            "HEAD:missing",
            "HEAD:./root",
            "HEAD:sub folder",
        ] {
            query(&format!(r#"git show "{bad}""#), false);
        }
    }
}

#[test]
fn isolated_index_queries_read_the_requested_stage_and_never_fall_back() {
    if !requested() {
        return;
    }
    for (hash, version) in [("sha1", "2"), ("sha256", "4")] {
        let f = Fixture::with_format(hash);
        let file = f.workspace.join("sub folder/変更.txt");
        fs::write(f.workspace.join("sub folder/ok"), "stable\n").unwrap();
        for label in ["base", "theirs", "ours"] {
            fs::write(&file, format!("{label}\0\r\n")).unwrap();
            f.git(&["add", "."]);
            f.git(&["commit", "-qm", label]);
        }
        // Only the unstaged diff should compare the working bytes with
        // stage two. All blob queries must read the requested object.
        f.git(&["read-tree", "-m", "HEAD~2", "HEAD", "HEAD~1"]);
        f.git(&["update-index", "--index-version", version]);
        fs::write(&file, b"working bytes").unwrap();
        let path = f.workspace.join(".git/index");
        let before = fs::read(&path).unwrap();
        let query = |command: &str, ok| {
            f.execute("sub folder", Invocation::shell(command.into()).unwrap(), ok)
        };
        for command in [
            "ls-files",
            "ls-files --unmerged",
            "ls-files -s",
            "status -s",
            "status --porcelain=v1 -uno",
            "diff --name-only",
            "diff --name-status -- 変更.txt",
            "diff --no-renames --name-status",
            "diff --name-only --no-renames -- 変更.txt",
            "diff --staged --name-only",
            "diff --cached --name-status -- .",
            "show :./ok",
            "show :0:./ok",
            "show :1:./変更.txt",
            "show :2:./変更.txt",
            "show :3:./変更.txt",
        ] {
            let mut args = vec!["--no-optional-locks", "-C", "sub folder"];
            args.extend(command.split_ascii_whitespace());
            let expected = f.git(&args);
            assert!(!expected.is_empty(), "{command}");
            assert_eq!(
                query(&format!("git {command}"), true),
                expected,
                "{command}"
            );
        }
        for command in [
            "git show :./変更.txt",
            "git show :2:./ok",
            "git show :3:./missing",
            "git diff",
            "git diff --cached",
            "git diff --name-only HEAD",
        ] {
            query(command, false);
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read(&file).unwrap(), b"working bytes");
        fs::remove_file(f.workspace.join("sub folder/ok")).unwrap();
        query("git diff --name-only", false);
        for flag in ["--name-only", "--name-status"] {
            let expected = f.git(&["--no-optional-locks", "diff", flag, "--no-renames"]);
            assert_eq!(
                query(&format!("git diff {flag} --no-renames"), true),
                expected
            );
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!f.workspace.join(".git/index.lock").exists());
    }
}

#[test]
fn isolated_full_index_reads_skipped_files_and_lists_opaque_gitlinks() {
    if !requested() {
        return;
    }
    for (format, version) in [("sha1", "3"), ("sha256", "4")] {
        let f = Fixture::with_format(format);
        let hidden = f.workspace.join("hidden/例.txt");
        fs::create_dir(f.workspace.join("hidden")).unwrap();
        fs::write(&hidden, b"skipped\n").unwrap();
        fs::write(f.workspace.join("sub folder/ok"), b"available\n").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "sparse"]);
        f.git(&[
            "sparse-checkout",
            "set",
            "--cone",
            "--no-sparse-index",
            "sub folder",
        ]);
        assert!(!hidden.exists());
        let head = String::from_utf8(f.git(&["rev-parse", "HEAD"])).unwrap();
        f.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},sub folder/lib", head.trim()),
        ]);
        f.git(&["update-index", "--index-version", version]);
        let path = f.workspace.join(".git/index");
        let before = fs::read(&path).unwrap();
        let execute = |cwd: &str, command: &str, success| {
            f.execute(
                cwd,
                Invocation::shell(format!("git {command}")).unwrap(),
                success,
            )
        };
        for (cwd, command) in [
            ("", "ls-files"),
            ("sub folder", "ls-files --stage"),
            ("", "show :hidden/例.txt"),
            ("sub folder", "show :./ok"),
        ] {
            let mut args = vec![
                "--no-optional-locks",
                "-C",
                if cwd.is_empty() { "." } else { cwd },
            ];
            args.extend(command.split_ascii_whitespace());
            assert_eq!(
                execute(cwd, command, true),
                f.git(&args),
                "{format} {command}"
            );
        }
        for cmd in ["show :./lib", "status -s", "diff"] {
            execute("sub folder", cmd, false);
        }
        assert!(!hidden.exists());
        assert_eq!(fs::read(&path).unwrap(), before);
        // A malicious link ID can even name a valid local blob. The
        // worker must reject its mode before attempting object lookup.
        let blob = String::from_utf8(f.git(&["rev-parse", ":sub folder/ok"])).unwrap();
        f.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},sub folder/lib", blob.trim()),
        ]);
        execute("sub folder", "show :./lib", false);
        fs::write(
            f.workspace.join(".git/config.worktree"),
            b"[core]\nworktree=other\n",
        )
        .unwrap();
        execute("", "ls-files", false);
    }
}

#[test]
fn isolated_sparse_directory_queries_expand_only_the_index_trees() {
    if !requested() {
        return;
    }
    for (format, version) in [("sha1", "3"), ("sha256", "4")] {
        let f = Fixture::with_format(format);
        for dir in ["hidden", "other", "sub folder/nested"] {
            fs::create_dir(f.workspace.join(dir)).unwrap();
            fs::write(f.workspace.join(dir).join("例.txt"), b"same\n").unwrap();
        }
        fs::write(f.workspace.join("sub folder/ok"), b"at root\n").unwrap();
        fs::write(f.workspace.join("hidden.txt"), b"adjacent\n").unwrap();
        fs::write(
            f.workspace.join(".gitattributes"),
            b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 123\n",
            "0".repeat(64)
        );
        fs::write(f.workspace.join("hidden/asset.bin"), pointer.as_bytes()).unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "collapsed"]);
        f.git(&[
            "sparse-checkout",
            "set",
            "--cone",
            "--sparse-index",
            "sub folder",
        ]);
        f.git(&["update-index", "--index-version", version]);
        let collapsed = f.git(&["--no-optional-locks", "ls-files", "--sparse", "--stage"]);
        assert_eq!(
            String::from_utf8(collapsed)
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("040000 "))
                .count(),
            2
        );
        fs::write(f.workspace.join("sub folder/ok"), b"staged\n").unwrap();
        f.git(&["add", "sub folder/ok"]);
        // Configure a conversion command only after constructing the
        // repository. Raw metadata queries must not run it.
        f.git(&["config", "filter.lfs.clean", "touch filter-sentinel"]);
        f.git(&["config", "filter.lfs.smudge", "touch filter-sentinel"]);
        f.git(&["config", "filter.lfs.required", "true"]);
        let path = f.workspace.join(".git/index");
        let before = fs::read(&path).unwrap();
        for command in [
            "ls-files",
            "ls-files --stage",
            "ls-files --unmerged",
            "diff --cached --name-status",
            "diff --staged --name-only -- hidden",
            "show :hidden/例.txt",
            "show :other/例.txt",
            "branch --show-current",
            "rev-parse HEAD",
            "log -1 --oneline",
            "show HEAD:hidden/例.txt",
            "show HEAD:hidden/asset.bin",
            "show :hidden/asset.bin",
        ] {
            let mut git = vec!["--no-optional-locks"];
            git.extend(command.split_ascii_whitespace());
            let expected = f.git(&git);
            if command.ends_with("asset.bin") {
                assert_eq!(expected, pointer.as_bytes());
            }
            assert_eq!(
                f.execute(
                    "",
                    Invocation::shell(format!("git {command}")).unwrap(),
                    true
                ),
                expected,
                "{format} {command}"
            );
        }
        f.worker("", None, false);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!f.workspace.join("hidden").exists());
        assert!(!f.workspace.join("other").exists());
        assert!(!f.workspace.join("filter-sentinel").exists());
        // No source file can be imported through a hard link. A cached
        // name report needs only .git, even for the selected path.
        let ok = f.workspace.join("sub folder/ok");
        fs::hard_link(&ok, f.temp.path().join("held")).unwrap();
        assert_eq!(
            f.execute(
                "sub folder",
                Invocation::shell("git diff --cached --name-status -- ok".into()).unwrap(),
                true
            ),
            b"M\tsub folder/ok\n"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}
