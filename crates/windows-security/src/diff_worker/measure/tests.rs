//! Git is an independent oracle here, on disposable test data only.
mod labels;

use super::*;
use crate::git_patch::Stat;
use std::process::{Command, Stdio};

fn git(repo: &Path, args: &[&str], input: &[u8]) -> String {
    String::from_utf8(git_bytes(repo, args, input))
        .unwrap()
        .trim()
        .to_owned()
}

fn git_bytes(repo: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    #[cfg(windows)]
    let git = crate::installation::MachineGit::pin().unwrap();
    #[cfg(windows)]
    let mut command = Command::new(git.path());
    #[cfg(not(windows))]
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(name);
        }
    }
    let mut child = command
        .current_dir(repo)
        .env("LANGUAGE", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@evorch.invalid",
            "-c",
            "core.ignorecase=true",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.filemode=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.excludesFile=/dev/null",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn dated_commit(root: &Path, tree: &str, parents: &[&str], message: &str, date: &str) -> String {
    let mut text = format!("tree {tree}\n");
    for parent in parents {
        text.push_str(&format!("parent {parent}\n"));
    }
    text.push_str("author Test <example@example.org> 1577836800 +0000\n");
    text.push_str(&format!(
        "committer Test <example@example.org> {date} -0800\n\n"
    ));
    text.push_str(message);
    git(
        root,
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            "--literally",
            "--stdin",
        ],
        text.as_bytes(),
    )
}

#[test]
fn head_queries_share_the_checked_commit_without_reading_index_or_tree() {
    use crate::git_head::{
        Query::{Branch, Commit},
        Revision,
    };
    let commit = || Commit {
        revision: Revision::HEAD,
        short: false,
    };

    for format in ["sha1", "sha256"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |args: &[&str]| git_bytes(root, args, &[]);
        let check = || {
            assert_eq!(
                query_head(root, commit()).unwrap(),
                run(&["rev-parse", "HEAD"])
            );
            assert_eq!(
                query_head(root, Branch).unwrap(),
                run(&["branch", "--show-current"])
            );
        };
        run(&[
            "init",
            "--template=",
            "--initial-branch=team/日本語",
            &format!("--object-format={format}"),
        ]);
        run(&["config", "core.filemode", "false"]);
        assert_eq!(
            query_head(root, Branch).unwrap(),
            run(&["branch", "--show-current"])
        );
        assert!(query_head(root, commit()).is_err());
        run(&["commit", "--allow-empty", "-qm", "first"]);
        check();
        run(&["pack-refs", "--all"]);
        check();
        run(&["commit", "--allow-empty", "-qm", "loose over packed"]);
        check();
        let head = run(&["rev-parse", "HEAD"]);
        let dir = root.join(".git");
        fs::write(dir.join("HEAD"), &head).unwrap();
        check();
        fs::write(dir.join("index"), b"unusable index").unwrap();
        assert_eq!(query_head(root, commit()).unwrap(), head);
        assert_eq!(query_head(root, Branch).unwrap(), b"");
        for name in [
            "refs/HEAD",
            "refs/tags/HEAD",
            "refs/heads/HEAD",
            "refs/remotes/HEAD",
            "refs/remotes/HEAD/HEAD",
        ] {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &head).unwrap();
            assert!(query_head(root, commit()).is_err(), "{name}");
            fs::remove_file(path).unwrap();
            if name.ends_with("/HEAD/HEAD") {
                fs::remove_dir(dir.join("refs/remotes/HEAD")).unwrap();
            }
            let mut entry = head[..head.len() - 1].to_vec();
            writeln!(entry, " {name}").unwrap();
            fs::write(dir.join("packed-refs"), entry).unwrap();
            assert!(query_head(root, commit()).is_err(), "packed {name}");
            fs::remove_file(dir.join("packed-refs")).unwrap();
            assert_eq!(query_head(root, commit()).unwrap(), head);
        }
        let broken = || {
            assert!(query_head(root, commit()).is_err());
            assert!(query_head(root, Branch).is_err());
        };
        fs::create_dir(dir.join("refs/replace")).unwrap();
        broken();
        fs::remove_dir(dir.join("refs/replace")).unwrap();
        let branch = dir.join("refs/heads/team/日本語");
        fs::write(dir.join("HEAD"), "ref: refs/heads/team/日本語\n").unwrap();
        fs::write(&branch, "ref: refs/heads/other\n").unwrap();
        broken();
        let id = "f".repeat(head.len() - 1);
        fs::write(&branch, &id).unwrap();
        broken();
        let objects = dir.join("objects").join(&id[..2]);
        fs::create_dir_all(&objects).unwrap();
        fs::write(objects.join(&id[2..]), b"corrupt commit").unwrap();
        broken();
    }
}

#[test]
fn reversible_measurement_matches_git_for_both_object_formats() {
    for format in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("recorded");
        let oracle = tmp.path().join("independent");
        fs::create_dir(&root).unwrap();
        let run = |args: &[&str]| git(&root, args, &[]);
        let init = format!("--object-format={format}");
        run(&["init", "--initial-branch=main", &init]);
        let origin = root.join(".git").join(ORIGIN_DIR);
        fs::create_dir(&origin).unwrap();
        git(
            &origin,
            &["init", "--bare", "--initial-branch=main", &init],
            &[],
        );
        let put = |name: &str, data: &[u8]| fs::write(root.join(name), data).unwrap();
        for dir in ["sub", "ignored", "tree", "tree/a"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        put("remove.txt", b"removed\n");
        put("old.bin", b"\x00before");
        put("change.bin", b"\x00old\xff");
        put("sub/hello world.txt", b"last line");
        put("tree/a/exe", b"mode only\n");
        put("tree/a.c", b"sort before directory\n");
        put("ignored/tracked", b"before");
        // These blobs already have CRLF when automatic conversion is
        // enabled. A renormalizing clean would produce the wrong tree.
        put("preserve.txt", b"before\r\n");
        run(&["add", "preserve.txt"]);
        put(
            ".gitattributes",
            b"* text=auto\n/sub/*.txt text eol=lf\n*.raw -text\n",
        );
        run(&["add", "--all"]);
        put(
            ".gitignore",
            "ignored/\n*.log\n*.{new,old}\nanswer.txt\u{3000}\nlog[[:digit:]].txt\n!log[7].txt\n"
                .as_bytes(),
        );
        put("sub/.gitignore", b"!keep.log\nout/\n");
        run(&["add", "--all"]);
        run(&["commit", "-m", "base"]);
        let start = run(&["write-tree"]);
        let head = run(&["rev-parse", "HEAD"]);
        run(&["push", ".git/evorch-origin.git", "main"]);
        git(&origin, &["pack-refs", "--all"], &[]);
        run(&["repack", "-ad"]);
        git(
            tmp.path(),
            &["clone", "--quiet", "--no-local", "recorded", "independent"],
            &[],
        );
        run(&["update-ref", "refs/evorch/eval-start", &start]);
        run(&["update-index", "--index-version=4"]);
        assert_eq!(
            &fs::read(root.join(".git/index")).unwrap()[4..8],
            &4u32.to_be_bytes()
        );
        let baseline = Baseline::capture(&root, &start).unwrap();
        let measure = || -> io::Result<Measurement> {
            baseline.decode(&super::run(&root, baseline.clone())?)
        };
        assert_eq!(measure().unwrap().final_tree, start);
        let rules = fs::read(root.join(".gitattributes")).unwrap();
        for assignment in ["-diff", "-whitespace"] {
            put(".gitattributes", format!("*.txt {assignment}\n").as_bytes());
            run(&["add", ".gitattributes"]);
            assert!(measure().is_err());
        }
        put(".gitattributes", &rules);
        run(&["add", ".gitattributes"]);
        assert_eq!(measure().unwrap().final_tree, start);
        fs::remove_file(root.join("remove.txt")).unwrap();
        fs::remove_file(root.join("old.bin")).unwrap();
        put("change.bin", &(0u8..=255).collect::<Vec<_>>());
        put("new.bin", b"\xab\x00data");
        put("empty", b"");
        put("sub/hello world.txt", b"changed\r\nend");
        put("sub/\u{5b50} one", b"\xffnot UTF-8");
        put("ignored/tracked", b"after");
        put("answer.txt", b"the rule ends with ideographic space");
        put("log3.txt", b"ignored by POSIX class");
        put("log7.txt", b"rescued");
        put("rev7.txt", b"rescued by POSIX class");
        put("still.new", b"Git treats braces literally");
        put("ignored/other", b"ignore");
        fs::create_dir(root.join("sub/out")).unwrap();
        put("sub/out/keep.log", b"ignore");
        put("hidden.log", b"ignore");
        put("sub/keep.log", b"include");
        fs::create_dir_all(root.join(".git/info")).unwrap();
        put(
            ".git/info/exclude",
            b"/excluded\nrev*.txt\n!rev[[:digit:]].txt\n",
        );
        put("excluded", b"ignore");
        put("tree/a.c", b"after\r\n");
        put("preserve.txt", b"changed\r\n");
        put("sub/keep.raw", b"raw\r\n");
        put("binary.txt", b"\0raw\r\n");
        run(&["update-index", "--chmod=+x", "tree/a/exe"]);
        // Local metadata may move. Neither HEAD nor this ref is a baseline.
        let substituted = run(&["write-tree"]);
        assert_ne!(substituted, start);
        run(&["update-ref", "refs/evorch/eval-start", &substituted]);
        git(&origin, &["update-ref", "refs/heads/added", &head], &[]);
        let result = measure().unwrap();
        assert_eq!(
            result.origin_refs,
            BTreeMap::from([
                ("refs/heads/added".into(), head.clone()),
                ("refs/heads/main".into(), head)
            ])
        );
        run(&["add", "--all", "--", ":/"]);
        let expected = run(&["write-tree"]);
        assert_eq!(result.final_tree, expected);
        for (reverse, wanted) in [(false, &expected), (true, &start)] {
            let mut args = vec!["apply", "--binary", "--index", "--whitespace=nowarn"];
            if reverse {
                args.push("-R");
            }
            git(&oracle, &args, &result.diff);
            assert_eq!(git(&oracle, &["write-tree"], &[]), *wanted);
        }

        fs::remove_file(origin.join("refs/heads/added")).unwrap();
        assert_eq!(measure().unwrap().origin_refs.len(), 1);
        fs::write(origin.join("refs/heads/added"), "ref: refs/heads/main\n").unwrap();
        assert!(measure().is_err());
        fs::remove_file(origin.join("refs/heads/added")).unwrap();
        fs::create_dir_all(origin.join("objects/info")).unwrap();
        fs::write(origin.join("objects/info/alternates"), "not-a-store\n").unwrap();
        assert!(measure().is_err());
        fs::remove_file(origin.join("objects/info/alternates")).unwrap();
        assert!(measure().is_ok());
        put(".git/config", b"[core]\n\tignorecase = false\n");
        assert!(measure().is_err());
    }
}

#[test]
fn primary_checkout_ignores_secondary_worktree_pointers() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("primary");
    let other = temp.path().join("other");
    fs::create_dir(&root).unwrap();
    let run = |args: &[&str]| git(&root, args, &[]);
    run(&["init", "--template=", "--initial-branch=main"]);
    run(&["config", "core.filemode", "false"]);
    run(&["config", "core.autocrlf", "false"]);
    fs::write(root.join("data"), b"before\n").unwrap();
    run(&["add", "data"]);
    run(&["commit", "-qm", "base"]);
    run(&["worktree", "add", "--detach", "../other"]);
    fs::write(root.join("data"), b"primary\n").unwrap();
    fs::write(other.join("data"), b"secondary\n").unwrap();
    let expected = git_bytes(&root, &["diff"], &[]);
    let status = crate::git_status::Options::parse("status -s").unwrap();
    let expect_status = git_bytes(&root, &["status", "-s"], &[]);
    assert!(!expected.is_empty());
    let check = || {
        assert_eq!(
            query(
                &root,
                Query::Diff(Source::Worktree { no_renames: false }, None, Output::Patch)
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            query(&root, Query::Status(status, ".")).unwrap(),
            expect_status
        );
        assert_eq!(
            query(&root, Query::Index(IndexQuery::Names, ".")).unwrap(),
            b"data\n"
        );
    };
    check();
    assert!(
        query(
            &other,
            Query::Diff(Source::Worktree { no_renames: false }, None, Output::Patch)
        )
        .is_err()
    );
    assert!(query(&other, Query::Index(IndexQuery::Names, ".")).is_err());
    // The snapshot still describes the main checkout if the external
    // worktree vanished. A redirect at its own root remains forbidden.
    fs::rename(&other, temp.path().join("moved")).unwrap();
    check();
    fs::write(root.join(".git/commondir"), b"../outside\n").unwrap();
    assert!(
        query(
            &root,
            Query::Diff(Source::Worktree { no_renames: false }, None, Output::Patch)
        )
        .is_err()
    );
}

#[test]
fn status_matches_git_for_unborn_packed_loose_and_detached_heads() {
    for format in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let run = |args: &[&str]| git(&root, args, &[]);
        let put = |name: &str, data: &[u8]| fs::write(root.join(name), data).unwrap();
        let status = |no_renames| {
            query(
                &root,
                Query::Status(
                    crate::git_status::Options {
                        short: false,
                        branch: false,
                        untracked: crate::git_status::Untracked::All,
                        no_renames,
                    },
                    ".",
                ),
            )
        };
        let branch = |options: &str| {
            let options = crate::git_status::Options::parse(options).unwrap();
            query(&root, Query::Status(options, "."))
        };
        let check = |no_renames| {
            let mut args = vec![
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
            ];
            if no_renames {
                args.push("--no-renames");
            }
            let expected = git_bytes(&root, &args, &[]);
            let index = root.join(".git/index");
            let before = fs::read(&index).ok();
            let actual = status(no_renames).unwrap();
            assert_eq!(
                String::from_utf8(actual).unwrap(),
                String::from_utf8(expected).unwrap()
            );
            args.push("--branch");
            let actual = if no_renames {
                branch("status -b -uall --porcelain --no-renames")
            } else {
                branch("status --porcelain=v1 --branch -uall")
            };
            assert_eq!(actual.unwrap(), git_bytes(&root, &args, &[]));
            assert_eq!(fs::read(index).ok(), before);
            assert!(!root.join(".git/index.lock").exists());
        };
        run(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        for (key, value) in [
            ("core.filemode", "false"),
            ("core.autocrlf", "false"),
            ("core.ignorecase", "true"),
        ] {
            run(&["config", key, value]);
        }
        run(&["symbolic-ref", "HEAD", "refs/heads/team/作業"]);
        check(false);
        run(&["commit", "--allow-empty", "-qm", "empty tree"]);
        check(false);
        run(&["symbolic-ref", "HEAD", "refs/heads/main"]);
        put("spaces and 子", b"untracked\n");
        check(false);
        fs::create_dir(root.join("dir")).unwrap();
        for name in ["a", "b", "c", "d", "exec", "dir/file", "tracked.log"] {
            put(name, b"original\n");
        }
        put(".gitignore", b"*.log\n!keep.log\n");
        put(".gitattributes", b"* text=auto\n*.bin -text\n");
        run(&["add", "."]);
        run(&["add", "-f", "tracked.log"]);
        check(false);
        run(&["commit", "-qm", "base"]);
        let head = run(&["rev-parse", "HEAD"]);
        run(&["pack-refs", "--all"]);
        check(false);
        put("a", b"second\n");
        run(&["commit", "-qam", "loose override"]);
        check(false);
        put("a", b"stage\r\n");
        put("added", b"stage\r\n");
        put("gone", b"stage\r\n");
        run(&["add", "a", "added", "gone"]);
        run(&["update-index", "--chmod=+x", "exec"]);
        put("a", b"unstaged\r\n");
        put("added", b"new\r\n");
        fs::remove_file(root.join("gone")).unwrap();
        fs::remove_file(root.join("b")).unwrap();
        fs::create_dir(root.join("b")).unwrap();
        put("b/child", b"untracked");
        fs::remove_file(root.join("dir/file")).unwrap();
        fs::remove_dir(root.join("dir")).unwrap();
        put("dir", b"replacement");
        put("tracked.log", b"tracked");
        put("ignored.log", b"ignored");
        put("keep.log", b"untracked");
        put("spaces and 子", b"changed");
        put("子 新", b"text");
        fs::create_dir_all(root.join("new sub/a/b")).unwrap();
        fs::create_dir(root.join("ignored only")).unwrap();
        put("ignored only/skip.log", b"ignored");
        put("new sub/a/b/one", b"untracked");
        put("new sub/a/b/two", b"untracked");
        put("new sub.txt", b"sibling");
        fs::create_dir_all(root.join("tracked/nested")).unwrap();
        put("tracked/staged", b"visible");
        put("tracked/nested/one", b"untracked");
        put("tracked/extra", b"untracked");
        run(&["add", "tracked/staged"]);
        for cwd in [".", "tracked", "b", "new sub", "new sub/a/b"] {
            for args in [
                "status -s",
                "status -sb",
                "status --porcelain -b",
                "status --porcelain",
                "status -uall --short",
                "status --short -uno",
            ] {
                let options = crate::git_status::Options::parse(args).unwrap();
                let mut command = vec!["-C", cwd];
                command.extend(args.split(' '));
                let expected = git_bytes(&root, &command, &[]);
                let actual = query(&root, Query::Status(options, cwd)).unwrap();
                assert_eq!(
                    String::from_utf8(actual).unwrap(),
                    String::from_utf8(expected).unwrap(),
                    "{format} {cwd} {args}"
                );
            }
        }
        check(false);
        run(&["config", "core.quotepath", "false"]);
        check(false);
        run(&["update-index", "--force-remove", "d"]);
        assert!(status(false).is_err(), "possible staged rename");
        check(true);
        let config = fs::read_to_string(root.join(".git/config")).unwrap();
        let plain = status(true).unwrap();
        put(
            ".git/config",
            format!("{config}\n[branch \"team/作業\"]\nremote=origin\nmerge=refs/heads/other\n")
                .as_bytes(),
        );
        check(true);
        for header in ["[branch \"main\"]", "[BrAnCh.main]"] {
            put(
                ".git/config",
                format!("{config}\n{header}\nremote=.\nmerge=refs/heads/team/作業\n").as_bytes(),
            );
            assert!(branch("status -sb --no-renames").is_err());
            assert_eq!(status(true).unwrap(), plain);
        }
        put(".git/HEAD", format!("{head}\n").as_bytes());
        check(true);
        put(".git/config", config.as_bytes());
        for bad in [
            "ref: refs/heads/../main",
            "ref: refs/remotes/origin/main",
            "bad",
        ] {
            put(".git/HEAD", bad.as_bytes());
            assert!(status(true).is_err(), "{bad}");
        }
        put(".git/HEAD", "f".repeat(head.len()).as_bytes());
        assert!(
            status(true).is_err(),
            "a missing commit is not an unborn branch"
        );
        put(".git/HEAD", b"ref: refs/heads/main\n");
        put(".git/refs/heads/main", b"bad\n");
        assert!(
            status(true).is_err(),
            "a bad loose ref must not fall back to packed"
        );
    }
}

#[test]
fn staged_patch_uses_only_head_and_index_even_when_working_files_differ() {
    for format in ["sha1", "sha256"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |args: &[&str]| git(root, args, &[]);
        let put = |path: &str, data: &[u8]| fs::write(root.join(path), data).unwrap();
        let filtered = |path: &str, no_renames: bool| {
            let mut args = vec!["diff", "--staged"];
            if no_renames {
                args.push("--no-renames");
            }
            args.extend(["--", path]);
            let expected = git_bytes(root, &args, &[]);
            let got = query(
                root,
                Query::Diff(Source::Index { no_renames }, Some(path), Output::Patch),
            )
            .unwrap();
            assert_eq!(got, expected, "{path}");
        };
        let check = || {
            let expected = git_bytes(root, &["diff", "--cached"], &[]);
            let index = root.join(".git/index");
            let before = fs::read(&index).ok();
            let got = query(
                root,
                Query::Diff(Source::Index { no_renames: false }, None, Output::Patch),
            )
            .unwrap();
            assert_eq!(
                String::from_utf8(got).unwrap(),
                String::from_utf8(expected).unwrap()
            );
            assert_eq!(before, fs::read(index).ok());
        };
        run(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        for key in ["core.autocrlf", "core.filemode"] {
            run(&["config", key, "false"]);
        }
        check();
        fs::create_dir(root.join("sub")).unwrap();
        put("sub/one 子", b"initial\r\n");
        put("bin", b"binary\0start");
        put("empty", b"");
        put("exec", b"unchanged\n");
        put("gone", b"deleted\n");
        run(&["add", "."]);
        put("sub/one 子", b"working only");
        check();
        for path in ["sub", "sub/one 子", "su", "not-there", "."] {
            filtered(path, false);
        }
        run(&["commit", "-qm", "start"]);
        run(&["repack", "-ad"]);
        run(&["pack-refs", "--all"]);
        check();
        put("sub/one 子", b"staged only");
        put("bin", b"bin\0new");
        run(&["add", "sub", "bin"]);
        run(&["update-index", "--chmod=+x", "exec"]);
        run(&["update-index", "--force-remove", "gone", "empty"]);
        put("sub/one 子", b"working again\n");
        put("bin", b"not staged\n");
        check();
        let head = run(&["rev-parse", "HEAD"]);
        put(".git/HEAD", format!("{head}\n").as_bytes());
        check();
        put("sub/.gitattributes", b"* diff=custom\n");
        assert!(
            query(
                root,
                Query::Diff(Source::Index { no_renames: false }, None, Output::Patch)
            )
            .is_err()
        );
        fs::remove_file(root.join("sub/.gitattributes")).unwrap();
        put("new", b"deleted\n");
        run(&["add", "new"]);
        assert!(
            query(
                root,
                Query::Diff(Source::Index { no_renames: false }, None, Output::Patch)
            )
            .is_err(),
            "possible rename"
        );
        // A rename whose other side is excluded appears as a single
        // addition or deletion. An unrelated subtree stays unambiguous.
        for path in ["new", "gone", "sub", "empty", "absent"] {
            filtered(path, false);
        }
        filtered(".", true);
        fs::remove_file(root.join(".git/index")).unwrap();
        check();
        filtered("sub", false);
        run(&["config", "diff.renames", "copies"]);
        assert!(
            query(
                root,
                Query::Diff(Source::Index { no_renames: false }, None, Output::Patch)
            )
            .is_err()
        );
    }
}

#[test]
fn head_patch_uses_index_membership_and_worktree_content() {
    for format in ["sha1", "sha256"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |args: &[&str]| git(root, args, &[]);
        let put = |path: &str, data: &[u8]| fs::write(root.join(path), data).unwrap();
        let head = |path: Option<&str>, no_renames| {
            query(
                root,
                Query::Diff(Source::Head { no_renames }, path, Output::Patch),
            )
        };
        let check = |path: Option<&str>, no_renames: bool| {
            let mut args = vec!["diff"];
            if no_renames {
                args.push("--no-renames");
            }
            args.push("HEAD");
            if let Some(name) = path {
                args.extend(["--", name]);
            }
            let expected = git_bytes(root, &args, &[]);
            let index = root.join(".git/index");
            let before = fs::read(&index).ok();
            let got = head(path, no_renames).unwrap();
            assert_eq!(got, expected, "{args:?}");
            assert_eq!(before, fs::read(index).ok());
        };
        run(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        for key in ["core.autocrlf", "core.filemode"] {
            run(&["config", key, "false"]);
        }
        assert!(head(None, false).is_err());
        fs::create_dir(root.join("sub")).unwrap();
        put("sub/one 子", b"first\n");
        put("sub/binary", b"\0before");
        put("preserve.txt", b"old\n");
        put("restore", b"restore\n");
        put("mode", b"same\n");
        put("gone", b"original\n");
        run(&["add", "."]);
        assert!(head(None, false).is_err());
        run(&["commit", "-qm", "start"]);
        run(&["repack", "-ad"]);
        run(&["pack-refs", "--all"]);
        check(None, false);
        put("sub/one 子", b"index\n");
        put("restore", b"index\n");
        put("preserve.txt", b"index\r\n");
        put("added", b"original\n");
        run(&["add", "."]);
        put(".gitattributes", b"*.txt text=auto\n");
        run(&["add", ".gitattributes"]);
        put("preserve.txt", b"still CRLF\r\n");
        put("sub/one 子", b"worktree\n");
        put("sub/binary", b"\0after");
        put("restore", b"restore\n");
        run(&["update-index", "--chmod=+x", "mode"]);
        check(None, false);
        assert!(head(Some("restore"), false).unwrap().is_empty());
        run(&["update-index", "--force-remove", "gone"]);
        put("gone", b"untracked replacement\n");
        assert!(head(None, false).is_err());
        for filter in [
            "sub",
            "sub/one 子",
            "restore",
            "gone",
            "added",
            "mode",
            "absent",
        ] {
            check(Some(filter), false);
        }
        check(None, true);
        fs::remove_file(root.join("added")).unwrap();
        check(Some("added"), false);
        run(&["update-index", "--force-remove", ".gitattributes"]);
        fs::remove_file(root.join(".gitattributes")).unwrap();
        check(None, false);
        let oid = run(&["rev-parse", "HEAD"]);
        put(".git/HEAD", format!("{oid}\n").as_bytes());
        check(None, false);
        put("sub/.gitattributes", b"* diff=custom\n");
        assert!(head(Some("sub"), false).is_err());
        fs::remove_file(root.join("sub/.gitattributes")).unwrap();
        fs::remove_file(root.join("mode")).unwrap();
        fs::create_dir(root.join("mode")).unwrap();
        assert!(head(Some("mode"), false).is_err());
        check(Some("sub"), false);
        fs::remove_dir(root.join("mode")).unwrap();
        check(None, false);
        fs::remove_file(root.join(".git/index")).unwrap();
        check(None, false);
    }
}

#[test]
fn line_counts_match_git_for_empty_binary_repeated_and_unterminated_lines() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = |args: &[&str]| git_bytes(root, args, &[]);
    let put = |path: &str, data: &[u8]| fs::write(root.join(path), data).unwrap();
    let check = |source, args: &[&str], filters: &[Option<&str>]| {
        for (flag, kind) in [("--numstat", Stat::Numbers), ("--shortstat", Stat::Summary)] {
            let format = Output::Stats {
                kind,
                minimal: true,
            };
            for &filter in filters {
                let mut cmd = vec!["--no-optional-locks", "diff", "--minimal", flag];
                cmd.extend(args);
                if let Some(path) = filter {
                    cmd.extend(["--", path]);
                }
                assert_eq!(
                    query(root, Query::Diff(source, filter, format)).unwrap(),
                    git(&cmd),
                    "{cmd:?}"
                );
            }
        }
    };
    git(&["init", "--template=", "--initial-branch=main"]);
    git(&["config", "core.autocrlf", "false"]);
    git(&["config", "core.filemode", "false"]);
    put(".gitattributes", b"opaque -diff\n*.txt text eol=lf\n");
    put("opaque", b"plain");
    put("mode", b"stable\n");
    put("binary", b"b\0n");
    put("empty", b"");
    put("文 字.txt", b"before\r\nlast");
    // Git for Windows 2.56.1 reports 429/429 by default and 428/428
    // with --minimal for this deterministic pair of repetitive files.
    let sequence = |mut state: u32| -> Vec<u8> {
        (0..890)
            .flat_map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                [b'a' + (state >> 29) as u8, b'\n']
            })
            .collect()
    };
    put("repeat", &sequence(0));
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let work = Source::Worktree { no_renames: false };
    let staged = Source::Index { no_renames: true };
    check(work, &[], &[None]);
    put("opaque", b"changed");
    put("binary", b"b\0n\nafter");
    put("文 字.txt", b"before\r\nlast\r\n");
    put("repeat", &sequence(87));
    fs::remove_file(root.join("empty")).unwrap();
    put("added", b"first\nsecond");
    git(&["add", "-A"]);
    git(&["update-index", "--chmod=+x", "mode"]);
    let filters = [
        None,
        Some("mode"),
        Some("binary"),
        Some("empty"),
        Some("added"),
        Some("文 字.txt"),
    ];
    check(staged, &["--cached", "--no-renames"], &filters);
    let graph = Output::Stats {
        kind: Stat::Graph,
        minimal: true,
    };
    assert_eq!(
        query(root, Query::Diff(staged, None, graph)).unwrap(),
        git(&["diff", "--no-renames", "--cached", "--minimal", "--stat"])
    );
    for kind in [Stat::Numbers, Stat::Summary, Stat::Graph] {
        let format = Output::Stats {
            kind,
            minimal: false,
        };
        let error = query(root, Query::Diff(staged, None, format)).unwrap_err();
        assert!(error.to_string().contains("--minimal"));
        assert!(query(root, Query::Diff(staged, Some("repeat"), format)).is_err());
    }
    for kind in [Stat::Numbers, Stat::Summary, Stat::Graph] {
        let output = Output::Stats {
            kind,
            minimal: true,
        };
        let source = Source::Index { no_renames: false };
        assert!(query(root, Query::Diff(source, None, output)).is_err());
    }
    git(&["commit", "-qm", "staged"]);
    git(&["repack", "-ad"]);
    git(&["config", "core.quotepath", "false"]);
    put("文 字.txt", b"working\r\n");
    fs::remove_file(root.join("added")).unwrap();
    let base = crate::git_head::Revision::parse("HEAD~1").unwrap();
    let short = &[None, Some("文 字.txt")];
    check(work, &[], short);
    // After a valid deletion row, the unquoted multibyte path prevents
    // a graph. Numeric reports above still have the exact same bytes.
    let error = query(root, Query::Diff(work, None, graph)).unwrap_err();
    assert!(error.to_string().contains("--numstat"));
    check(Source::Head { no_renames: false }, &["HEAD"], short);
    check(
        Source::Commits {
            base: base.into(),
            no_renames: true,
        },
        &["--no-renames", "HEAD~1", "HEAD"],
        short,
    );
    check(
        Source::Against {
            base,
            no_renames: true,
            cached: true,
        },
        &["--cached", "--no-renames", "HEAD~1"],
        short,
    );
    git(&["config", "diff.algorithm", "histogram"]);
    for kind in [Stat::Numbers, Stat::Summary, Stat::Graph] {
        let format = Output::Stats {
            kind,
            minimal: true,
        };
        assert!(query(root, Query::Diff(work, Some("文 字.txt"), format)).is_err());
    }
}

#[test]
fn graph_widths_match_git_for_scaled_shortened_and_mixed_changes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let git = |args: &[&str]| git_bytes(root, args, &[]);
    git(&["init", "--template=", "--initial-branch=main"]);
    git(&["config", "core.autocrlf", "false"]);
    git(&["config", "core.filemode", "false"]);
    let long = "a".repeat(72);
    let cut = "b".repeat(73);
    let parent = "sub".repeat(20);
    fs::create_dir(root.join(&parent)).unwrap();
    let nested = format!("{parent}/subfile");
    for (name, rows) in [
        ("tie", 5),
        ("more", 11),
        ("less", 12),
        ("mixed", 1),
        ("removed", 120),
    ] {
        fs::write(root.join(name), b"old\n".repeat(rows)).unwrap();
    }
    fs::write(root.join("mode"), b"binary\0data").unwrap();
    fs::write(root.join("binary"), b"binary\0before").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    for (name, rows) in [
        ("tie", 5),
        ("more", 12),
        ("less", 11),
        ("mixed", 1),
        ("removed", 0),
        ("added", 1200),
        ("empty", 0),
        ("quoted 日本語", 3),
        (&long, 1),
        (&cut, 1),
        (&nested, 2),
    ] {
        fs::write(root.join(name), b"new\n".repeat(rows)).unwrap();
    }
    fs::write(root.join("binary"), b"\0after").unwrap();
    git(&["add", "."]);
    git(&["update-index", "--chmod=+x", "mode"]);
    let source = Source::Index { no_renames: false };
    let output = Output::Stats {
        kind: Stat::Graph,
        minimal: false,
    };
    for filter in [
        None,
        Some(long.as_str()),
        Some(cut.as_str()),
        Some("mode"),
        Some("binary"),
        Some("missing"),
        Some("tie"),
    ] {
        let mut cmd = vec!["diff", "--cached", "--stat"];
        if let Some(path) = filter {
            cmd.extend(["--", path]);
        }
        assert_eq!(
            query(root, Query::Diff(source, filter, output)).unwrap(),
            git(&cmd),
            "{cmd:?}"
        );
    }
}

#[test]
fn diff_name_reports_follow_git_byte_order_modes_and_quoting() {
    for format in ["sha1", "sha256"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let git = |args: &[&str]| git_bytes(root, args, &[]);
        let put = |path: &str, data: &[u8]| fs::write(root.join(path), data).unwrap();
        let check = |source, flags: &[&str]| {
            for (option, output) in [
                ("--name-only", Output::NameOnly),
                ("--name-status", Output::NameStatus),
            ] {
                let mut args = vec!["-C", "sub dir", "diff", option];
                args.extend(flags);
                let expected = git(&args);
                assert_eq!(
                    query(root, Query::Diff(source, None, output)).unwrap(),
                    expected,
                    "{format} {args:?}"
                );
                for (path, filter) in [
                    (".", "sub dir"),
                    ("name 変更.txt", "sub dir/name 変更.txt"),
                    ("absent", "sub dir/absent"),
                ] {
                    let mut limited = args.clone();
                    limited.extend(["--", path]);
                    let expected = git(&limited);
                    assert_eq!(
                        query(root, Query::Diff(source, Some(filter), output)).unwrap(),
                        expected,
                        "{format} {limited:?}"
                    );
                }
            }
        };
        git(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        for key in ["core.autocrlf", "core.filemode"] {
            git(&["config", key, "false"]);
        }
        fs::create_dir(root.join("sub dir")).unwrap();
        put("sub dir/name 変更.txt", b"before\r\n");
        put("bin", b"binary\0original");
        put("mode", b"no content change\n");
        put("removed", b"staged deletion\n");
        put("gone", b"worktree deletion\n");
        git(&["add", "."]);
        check(Source::Index { no_renames: false }, &["--cached"]);
        let explicit = |base, cached| Source::Against {
            base,
            cached,
            no_renames: true,
        };
        let head = crate::git_head::Revision::HEAD;
        assert!(
            query(
                root,
                Query::Diff(explicit(head, true), None, Output::NameOnly)
            )
            .is_err()
        );
        git(&["commit", "-qm", "base"]);
        check(Source::Worktree { no_renames: false }, &[]);
        put("bin", b"binary\0changed");
        put("sub dir/name 変更.txt", b"staged\r\n");
        put("added", b"new\n");
        git(&["add", "."]);
        git(&["update-index", "--chmod=+x", "mode"]);
        git(&["update-index", "--force-remove", "removed"]);
        fs::remove_file(root.join("gone")).unwrap();
        put("sub dir/name 変更.txt", b"working again\r\n");
        git(&["repack", "-ad"]);
        for quote in ["true", "false"] {
            git(&["config", "core.quotepath", quote]);
            check(Source::Worktree { no_renames: false }, &[]);
            check(
                Source::Index { no_renames: true },
                &["--staged", "--no-renames"],
            );
            check(Source::Head { no_renames: true }, &["--no-renames", "HEAD"]);
            for source in [
                Source::Index { no_renames: false },
                Source::Head { no_renames: false },
            ] {
                assert!(query(root, Query::Diff(source, None, Output::NameStatus)).is_err());
            }
        }

        // Compare two immutable trees even when the index and the working
        // files have both moved on. No rename inference across add/delete.
        git(&["commit", "-qm", "second"]);
        let base = crate::git_head::Revision::parse("HEAD~1").unwrap();
        let source = Source::Commits {
            base: base.into(),
            no_renames: true,
        };
        let flags = ["--no-renames", "HEAD~1", "HEAD"];
        let diff = |output, filter| query(root, Query::Diff(source, filter, output));
        put("bin", b"staged again");
        git(&["add", "-A"]);
        put("sub dir/name 変更.txt", b"working\n");
        // An untracked recreation cannot supply the staged deletion's contents.
        put("gone", b"recreated\n");
        let index = root.join(".git/index");
        let saved = fs::read(&index).unwrap();
        for packed in [false, true] {
            if packed {
                git(&["repack", "-ad"]);
            }
            check(source, &flags);
            for (variant, flags) in [
                (explicit(base, false), &["--no-renames", "HEAD~1"][..]),
                (
                    explicit(base, true),
                    &["--cached", "--no-renames", "HEAD~1"][..],
                ),
                (
                    explicit(head, true),
                    &["--cached", "--no-renames", "HEAD"][..],
                ),
            ] {
                check(variant, flags);
                let mut args = vec!["diff"];
                args.extend_from_slice(flags);
                assert_eq!(
                    query(root, Query::Diff(variant, None, Output::Patch)).unwrap(),
                    git(&args)
                );
            }
            assert_eq!(
                diff(Output::Patch, None).unwrap(),
                git(&["diff", "--no-renames", "HEAD~1", "HEAD"])
            );
            assert_eq!(
                diff(Output::Patch, Some("sub dir")).unwrap(),
                git(&["diff", "--no-renames", "HEAD~1", "HEAD", "--", "sub dir"])
            );
            assert!(
                query(
                    root,
                    Query::Diff(
                        Source::Commits {
                            base: base.into(),
                            no_renames: false
                        },
                        None,
                        Output::NameStatus
                    )
                )
                .is_err()
            );
        }
        assert_eq!(fs::read(&index).unwrap(), saved);
        put("sub dir/.gitattributes", b"* diff=custom\n");
        assert!(diff(Output::Patch, None).is_err());
        fs::remove_file(root.join("sub dir/.gitattributes")).unwrap();
        let shallow = root.join(".git/shallow");
        fs::write(&shallow, git(&["rev-parse", "HEAD"])).unwrap();
        for cached in [false, true] {
            assert!(
                query(
                    root,
                    Query::Diff(explicit(base, cached), None, Output::NameOnly)
                )
                .is_err()
            );
        }
        fs::remove_file(shallow).unwrap();
        let expected = diff(Output::NameOnly, None).unwrap();
        put(".git/index", b"unusable");
        assert_eq!(diff(Output::NameOnly, None).unwrap(), expected);
        assert!(diff(Output::Patch, None).is_err());
        put(".git/index", &saved);

        // Do not reduce a file/directory transition to unrelated changes.
        let id = String::from_utf8(git(&["rev-parse", "HEAD:mode"])).unwrap();
        git(&["update-index", "--force-remove", "mode"]);
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{},mode/file", id.trim()),
        ]);
        git(&["commit", "-qm", "file becomes directory"]);
        assert!(diff(Output::NameOnly, Some("bin")).is_err());
    }
}

#[test]
fn git_show_checks_blob_mode_identity_ambiguity_and_size_before_output() {
    use crate::git_head::Query::Blob;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let run = |args: &[&str]| git(root, args, &[]);
    run(&["init", "--template=", "--object-format=sha1"]);
    let payload = b"original\0\r\n\xff";
    let id = git(root, &["hash-object", "-w", "--stdin"], payload);
    let show = || query_head(root, Blob(crate::git_head::Revision::HEAD, "entry".into()));
    let set = |mode: &str, id: &str| {
        run(&["update-index", "--add", "--cacheinfo", mode, id, "entry"]);
        run(&["commit", "-qm", mode]);
    };
    set("100755", &id);
    assert_eq!(show().unwrap(), payload);
    let ambiguous = root.join(".git/refs/tags/HEAD");
    fs::write(&ambiguous, run(&["rev-parse", "HEAD"])).unwrap();
    assert!(show().is_err());
    fs::remove_file(ambiguous).unwrap();
    set("120000", &id);
    assert!(show().is_err());
    set("160000", &run(&["rev-parse", "HEAD"]));
    assert!(show().is_err());
    let huge = git(
        root,
        &["hash-object", "-w", "--stdin"],
        &vec![1; MAX_FILE + 1],
    );
    set("100644", &huge);
    assert!(show().is_err());
    set("100644", &id);
    fs::write(root.join(".git/index"), b"invalid index").unwrap();
    assert_eq!(show().unwrap(), payload);
    let object = |id: &str| root.join(".git/objects").join(&id[..2]).join(&id[2..]);
    let other = git(root, &["hash-object", "-w", "--stdin"], b"substitute");
    fs::rename(object(&id), root.join("original-blob")).unwrap();
    assert!(show().is_err());
    fs::rename(object(&other), object(&id)).unwrap();
    assert!(show().is_err());
}

#[test]
fn bounded_history_matches_verified_git_commits_and_refuses_incomplete_walks() {
    use crate::git_head::Query;
    for format in ["sha1", "sha256"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join(".git");
        let run = |args: &[&str]| git(root, args, &[]);
        run(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        run(&["config", "core.filemode", "false"]);
        let query = |s: &str| query_head(root, Query::parse(s).unwrap());
        let compare = |s: &str| {
            let args = s.split_ascii_whitespace().collect::<Vec<_>>();
            assert_eq!(
                query(s).unwrap(),
                git_bytes(root, &args, &[]),
                "{format} {s}"
            );
        };
        assert!(query("log -1 --oneline").is_err());
        let tree = git(root, &["mktree"], &[]);
        let dated = |parents: &[&str], message: &str, date: &str| {
            dated_commit(root, &tree, parents, message, date)
        };
        let make = |parents: &[&str], message: &str| dated(parents, message, "1577836800");
        let base = make(&[], "");
        let mid = make(&[&base], "  \n subject \t\nsecond \r\n\nbody\n");
        let tip = make(&[&mid], "日本語\n\nwithout final newline");
        let head = dir.join("refs/heads/main");
        fs::write(&head, format!("{tip}\n")).unwrap();
        for style in [
            "--format=%s",
            "--format=%H",
            "--format=%B",
            "--format=oneline",
            "--oneline",
        ] {
            compare(&format!("log -100 {style}"));
        }
        let parent = dir.join("objects").join(&base[..2]).join(&base[2..]);
        fs::rename(&parent, root.join("removed")).unwrap();
        assert!(query("log -3 --format=%s").is_err());
        assert!(query("rev-parse HEAD~2").is_err());
        let shallow = dir.join("shallow");
        fs::write(&shallow, format!("{mid}\n")).unwrap();
        compare("log -100 --format=%H");
        compare("rev-parse --verify HEAD~1");
        fs::rename(root.join("removed"), &parent).unwrap();
        assert!(query("rev-parse HEAD~2").is_err());
        compare("log -100 --oneline");
        fs::remove_file(&shallow).unwrap();
        let side = make(&[&base], "side\n");
        let merge = make(&[&tip, &side], "merge\n");
        fs::write(&head, format!("{merge}\n")).unwrap();
        compare("log -1 --oneline");
        compare("log -2 --oneline");
        compare("rev-parse --short HEAD~1");
        compare("rev-parse HEAD~2");
        compare("rev-parse --verify HEAD~3");
        assert!(query("rev-parse HEAD~4").is_err());
        let compare_trees = |name| {
            let base = crate::git_patch::CommitBase::parse(name).unwrap();
            super::super::query(
                root,
                super::super::Query::Diff(
                    Source::Commits {
                        base,
                        no_renames: false,
                    },
                    None,
                    Output::NameOnly,
                ),
            )
        };
        assert_eq!(
            compare_trees("HEAD~3").unwrap(),
            git_bytes(root, &["diff", "--name-only", "HEAD~3", "HEAD"], &[])
        );
        assert!(compare_trees("HEAD~4").is_err());
        assert!(compare_trees("HEAD~1^2").is_err());
        let second = dir.join("objects").join(&side[..2]).join(&side[2..]);
        fs::rename(&second, root.join("removed")).unwrap();
        assert!(compare_trees("HEAD^2").is_err());
        assert!(compare_trees("HEAD~1").is_ok());
        fs::rename(root.join("removed"), &second).unwrap();
        compare("log -10 --format=%H");
        compare("log --first-parent -n 4 --oneline");
        // The first parent is a shallow root. Its sibling still leads to base.
        for data in [
            format!("{tip}\n"),
            format!("{tip}\r\n{side}\r\n"),
            merge.clone(),
        ] {
            let at_head = data == merge;
            fs::write(&shallow, data).unwrap();
            assert_eq!(compare_trees("HEAD~1").is_err(), at_head);
            assert_eq!(compare_trees("HEAD^2").is_err(), at_head);
            assert!(compare_trees("HEAD~2").is_err());
            compare("log -100 --format=%H");
            compare("log --first-parent -n 4 --oneline");
        }
        fs::remove_file(&shallow).unwrap();
        // Two merge directions, a skewed clock, a newer second parent and
        // an octopus merge. Both routes must visit a shared ancestor once.
        let reverse = make(&[&side, &tip], "other direction");
        let newer = dated(&[&reverse], "newer", "1577836820");
        let skew = dated(&[&newer], "skew", "1577836700");
        let octopus = make(&[&skew, &newer, &merge, &side], "octopus");
        let cross = make(&[&reverse, &merge], "cross");
        for id in [&octopus, &cross] {
            fs::write(&head, format!("{id}\n")).unwrap();
            for script in [
                "log -100 --format=%H",
                "log -4 --oneline",
                "log -3 --format=%B",
                "log -100 --format=oneline",
                "log -100 --first-parent --format=%s",
            ] {
                compare(script);
            }
        }
        let limit = make(&vec![base.as_str(); 4096], "exact edge limit");
        fs::write(&head, format!("{limit}\n")).unwrap();
        compare("log -2 --oneline");
        compare("rev-parse HEAD~1");
        let invalid = dated(&[&base], "no date", "bad");
        let oversize = make(&vec![base.as_str(); 4097], "too many edges");
        fs::write(&head, format!("{oversize}\n")).unwrap();
        assert!(query("rev-parse HEAD~1").is_err());
        for id in [
            invalid,
            oversize,
            make(&[&tip, &"1".repeat(base.len())], "missing parent"),
        ] {
            fs::write(&head, format!("{id}\n")).unwrap();
            assert!(query("log -2 --oneline").is_err());
        }
        fs::write(&head, format!("{octopus}\n")).unwrap();
        run(&["pack-refs", "--all"]);
        run(&["repack", "-ad"]);
        compare("log --first-parent --max-count=100 --format=%s");
        compare("log --max-count=100 --format=%s");
        fs::write(dir.join("HEAD"), format!("{merge}\n")).unwrap();
        compare("log --first-parent -n5 --oneline");
        // Abbreviation considers the whole object inventory. The commit is
        // packed. A synthetic, unused loose name shares its first seven
        // digits. Neither implementation should need the other payload.
        let digit = if merge.as_bytes()[7] == b'0' {
            '1'
        } else {
            '0'
        };
        let extra = dir.join("objects").join(&merge[..2]).join(format!(
            "{}{digit}{}",
            &merge[2..7],
            &merge[8..]
        ));
        fs::create_dir_all(extra.parent().unwrap()).unwrap();
        fs::write(&extra, b"unused name").unwrap();
        compare("log -1 --oneline");
        compare("rev-parse --short HEAD");
        compare("rev-parse --short HEAD~2");
        assert!(
            query("log -1 --oneline")
                .unwrap()
                .starts_with(&merge.as_bytes()[..8])
        );
        fs::remove_file(extra).unwrap();
        fs::write(&shallow, format!("{mid}\n{side}\n")).unwrap();
        compare("log -100 --format=%s");
        compare("log --first-parent -100 --oneline");
        for data in [
            String::new(),
            format!("{merge}\n\n"),
            format!("{tip}\n{tip}\n"),
            format!("{merge}\n{tree}\n"),
            format!("{tip} extra\n"),
            "1".repeat(tip.len()),
            "0".repeat(tip.len()),
            "1".repeat(tip.len() - 1),
            format!("{tip}\r\n").repeat(4097),
        ] {
            fs::write(&shallow, data).unwrap();
            assert!(query("log -1 --oneline").is_err());
        }
        fs::remove_file(shallow).unwrap();
        for file in ["shallow.lock", "info/grafts"] {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, format!("{tip}\n")).unwrap();
            assert!(query("log -1 --oneline").is_err());
            assert!(query("rev-parse HEAD~1").is_err());
            fs::remove_file(path).unwrap();
        }
        run(&["config", "log.decorate", "full"]);
        assert!(query("log -1 --oneline").is_err());
        compare("rev-parse --verify HEAD");
    }
}

#[test]
fn conflicts_have_one_status_per_path_and_remain_tracked() {
    use crate::git_status::Options;
    for format in ["sha1", "sha256"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let run = |args: &[&str]| git(&root, args, &[]);
        run(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        run(&["config", "core.filemode", "false"]);
        fs::create_dir(root.join("sub dir")).unwrap();
        fs::write(root.join("sub dir/7-例"), b"old\n").unwrap();
        fs::write(root.join(".gitignore"), b"sub dir/[1-7]-*\nblock*\n").unwrap();
        run(&["add", "-f", "."]);
        run(&["commit", "-qm", "initial"]);
        let id = run(&["rev-parse", "HEAD:sub dir/7-例"]);
        let zero = "0".repeat(id.len());
        let mut records = String::new();
        for mask in 1..=7 {
            let path = format!("sub dir/{mask}-例");
            records += &format!("0 {zero}\t{path}\n");
            for stage in 1..=3 {
                if mask & (1 << (stage - 1)) != 0 {
                    records += &format!("100644 {id} {stage}\t{path}\n");
                }
            }
            if mask % 2 != 0 {
                fs::write(root.join(&path), b"working\n").unwrap();
            }
        }
        fs::write(root.join("sub dir/other"), b"untracked\n").unwrap();
        fs::write(root.join("added"), b"added\n").unwrap();
        run(&["add", "added"]);
        let insert = |input: &str| git(&root, &["update-index", "--index-info"], input.as_bytes());
        insert(&records);
        let index = root.join(".git/index");
        let before = fs::read(&index).unwrap();
        for (cwd, cmd) in [
            (".", "status -s"),
            ("sub dir", "status -s -uall"),
            ("sub dir", "status -bs -uall"),
            ("sub dir", "status --porcelain=v1 -uno"),
        ] {
            let options = Options::parse(cmd).unwrap();
            let mut args = vec!["--no-optional-locks", "-C", cwd];
            args.extend(cmd.split_ascii_whitespace());
            let expected = git_bytes(&root, &args, &[]);
            let actual = query(&root, Query::Status(options, cwd)).unwrap();
            assert_eq!(actual, expected, "{format} {cmd}");
            assert_eq!(fs::read(&index).unwrap(), before);
        }
        let status = || {
            query(
                &root,
                Query::Status(Options::parse("status -s").unwrap(), "."),
            )
        };
        // Stage 2 can be absent, deleted, modified, or unchanged after
        // CRLF conversion. Name-only retains every duplicate record.
        fs::write(root.join("sub dir/3-例"), b"old\r\n").unwrap();
        run(&["config", "core.autocrlf", "true"]);
        let cached = Source::Index { no_renames: false };
        let head = Source::Head { no_renames: false };
        let work = Source::Worktree { no_renames: false };
        let separate = Source::Worktree { no_renames: true };
        for source in [separate, cached] {
            for (flag, output) in [
                ("--name-only", Output::NameOnly),
                ("--name-status", Output::NameStatus),
            ] {
                let mut args = vec![
                    "--no-optional-locks",
                    "-c",
                    "core.autocrlf=true",
                    "diff",
                    flag,
                ];
                if source == cached {
                    args.push("--cached");
                } else {
                    let paired = git_bytes(&root, &args, &[]);
                    let err = query(&root, Query::Diff(work, None, output)).unwrap_err();
                    assert!(err.to_string().contains("--no-renames"));
                    for path in ["sub dir/2-例", "sub dir/3-例", "sub dir/1-例"] {
                        let mut filtered = args.clone();
                        filtered.extend(["--", path]);
                        assert_eq!(
                            query(&root, Query::Diff(work, Some(path), output)).unwrap(),
                            git_bytes(&root, &filtered, &[])
                        );
                    }
                    args.push("--no-renames");
                    assert_ne!(paired, git_bytes(&root, &args, &[]));
                }
                let expected = git_bytes(&root, &args, &[]);
                let actual = query(&root, Query::Diff(source, None, output)).unwrap();
                assert_eq!(actual, expected, "{format} {args:?}");
            }
            for output in std::iter::once(Output::Patch).chain(Output::statistics()) {
                for filter in [None, Some("sub dir/3-例")] {
                    assert!(query(&root, Query::Diff(source, filter, output)).is_err());
                }
            }
        }
        for output in [Output::Patch, Output::NameOnly, Output::NameStatus] {
            assert!(query(&root, Query::Diff(head, Some("added"), output)).is_err());
        }
        assert_eq!(fs::read(&index).unwrap(), before);
        let kind = ObjectId::from_hex(id.as_bytes()).unwrap().kind();
        let tree = ObjectId::from_hex(run(&["rev-parse", "HEAD^{tree}"]).as_bytes()).unwrap();
        let store = objects(&root.join(".git"), kind).unwrap();
        assert!(super::compare(&root, &store, tree, &mut Budget(512 << 20)).is_err());
        let check_names = || {
            assert!(query(&root, Query::Diff(separate, None, Output::NameStatus)).is_err());
            let expected = git_bytes(
                &root,
                &["--no-optional-locks", "diff", "--cached", "--name-status"],
                &[],
            );
            assert_eq!(
                query(&root, Query::Diff(cached, None, Output::NameStatus)).unwrap(),
                expected
            );
        };
        // A regular deletion can pair with a present conflict even
        // if the conflict has no entry for the user's side.
        let plain = "pair/plain";
        let theirs = "pair/theirs";
        insert(&format!("100644 {id}\t{plain}\n100644 {id} 3\t{theirs}\n"));
        fs::create_dir(root.join("pair")).unwrap();
        fs::write(root.join(theirs), b"old\r\n").unwrap();
        for (flag, output) in [
            ("--name-status", Output::NameStatus),
            ("--name-only", Output::NameOnly),
        ] {
            assert!(
                query(&root, Query::Diff(work, Some("pair"), output))
                    .unwrap_err()
                    .to_string()
                    .contains("--no-renames")
            );
            let expected = git_bytes(
                &root,
                &[
                    "--no-optional-locks",
                    "diff",
                    flag,
                    "--no-renames",
                    "--",
                    "pair",
                ],
                &[],
            );
            assert_eq!(
                query(&root, Query::Diff(separate, Some("pair"), output)).unwrap(),
                expected
            );
        }
        fs::write(&index, &before).unwrap();
        // Ambiguous working layouts and unresolved attributes prevent
        // worktree comparison, but never change the cached name report.
        fs::create_dir(root.join("sub dir/2-例")).unwrap();
        assert!(status().is_err());
        check_names();
        fs::remove_dir(root.join("sub dir/2-例")).unwrap();
        fs::create_dir(root.join("sub dir/4-例")).unwrap();
        check_names();
        fs::remove_dir(root.join("sub dir/4-例")).unwrap();
        fs::write(root.join("blocked"), b"ignored\n").unwrap();
        for path in [
            "blocked/child",
            ".gitattributes",
            "sub dir/.gitattributes",
            ".gitignore",
            "sub dir/.gitignore",
        ] {
            insert(&format!("0 {zero}\t{path}\n100644 {id} 2\t{path}\n"));
            assert!(status().is_err(), "{path}");
            if path != ".gitignore" && path != "sub dir/.gitignore" {
                check_names();
            }
            fs::write(&index, &before).unwrap();
        }
        assert!(status().is_ok());
    }
}

#[test]
fn repeated_sparse_trees_share_one_traversal_and_path_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    git(&root, &["init", "--template=", "--object-format=sha1"], &[]);
    fs::write(root.join("a"), "line\n").unwrap();
    git(&root, &["add", "a"], &[]);
    let object = |args: &[&str]| ObjectId::from_hex(git(&root, args, &[]).as_bytes()).unwrap();
    let id = object(&["write-tree"]);
    let blob = object(&["rev-parse", ":a"]);
    let store = objects(&root.join(".git"), Kind::Sha1).unwrap();
    let size = b"100644 a\0".len() + 20;
    assert!(tree::pair(&store, (id, id), &mut Budget(size * 2 - 1)).is_err());
    let (left, right) = tree::pair(&store, (id, id), &mut Budget(size * 2)).unwrap();
    assert_eq!(left, right);
    let dir = |path: String, id| index::Entry {
        path,
        mode: 0o040000,
        stat_size: 0,
        id,
        stage: 0,
        skip_worktree: true,
    };
    let paths = |n: usize| (0..n).map(|i| dir(format!("d{i:05}/"), id)).collect();
    let expanded = expand_index(&store, paths(2)).unwrap();
    assert_eq!(expanded.len(), 2);
    assert!(expanded.iter().all(|entry| entry.skip_worktree));
    // Two 7-byte directory names and two 8-byte file names. Reusing
    // a tree cannot reset either limit, even with a different prefix.
    let expand =
        |items, bytes| tree::expand_with_limits(&store, paths(2), Budget(items), Budget(bytes));
    assert_eq!(expand(4, 30).unwrap().len(), 2);
    assert!(expand(3, 30).is_err());
    assert!(expand(4, 29).is_err());
    assert!(expand_index(&store, vec![dir("x/".repeat(MAX_DEPTH), id)]).is_err());
    assert!(expand_index(&store, vec![dir("file/".into(), blob)]).is_err());
}

#[test]
fn branch_status_reports_only_verified_local_origin_refs() {
    use crate::git_status::Options;
    for format in ["sha1", "sha256"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let command = |args: &[&str]| git_bytes(&root, args, &[]);
        command(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        command(&["config", "core.filemode", "false"]);
        command(&["config", "core.autocrlf", "false"]);
        command(&["config", "remote.origin.url", "file:///unused"]);
        command(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        command(&["config", "branch.main.remote", "origin"]);
        command(&["config", "branch.main.merge", "refs/heads/開発/test"]);
        fs::create_dir(root.join("sub")).unwrap();
        let status = |args: &str| query(&root, Query::Status(Options::parse(args).unwrap(), "sub"));
        let index = root.join(".git/index");
        let check = || {
            let before = fs::read(&index).ok();
            for text in ["status -sb", "status --porcelain=v1 --branch -uall"] {
                let mut args = vec!["--no-optional-locks", "-C", "sub"];
                args.extend(text.split_ascii_whitespace());
                let expected = command(&args);
                assert_eq!(status(text).unwrap(), expected, "{format} {text}");
            }
            assert_eq!(fs::read(&index).ok(), before);
            assert!(!root.join(".git/index.lock").exists());
        };
        check();
        command(&["commit", "--allow-empty", "-qm", "start"]);
        check();
        // Git distinguishes two refs whose names differ only by a final
        // ideographic space, including when one of them is absent.
        command(&["config", "branch.main.merge", "refs/heads/main\u{3000}"]);
        command(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        check();
        command(&["update-ref", "refs/remotes/origin/main\u{3000}", "HEAD"]);
        check();
        command(&["update-ref", "-d", "refs/remotes/origin/main"]);
        check();
        command(&["config", "branch.main.merge", "refs/heads/開発/test"]);
        let upstream = "refs/remotes/origin/開発/test";
        command(&["update-ref", upstream, "HEAD"]);
        check();
        fs::write(root.join("sub/tracked"), b"tracked\n").unwrap();
        command(&["add", "."]);
        command(&["pack-refs", "--all"]);
        check();
        let plain = status("status -s").unwrap();
        let refuse = || {
            assert!(status("status -sb").is_err());
            assert_eq!(status("status -s").unwrap(), plain);
        };
        let loose = root.join(".git").join(upstream);
        fs::create_dir_all(loose.parent().unwrap()).unwrap();
        let id = command(&["rev-parse", "HEAD"]);
        for bad in [
            b"ref: refs/heads/main\n".to_vec(),
            b"invalid\n".to_vec(),
            vec![b'f'; id.len() - 1],
            vec![b'0'; id.len() - 1],
        ] {
            fs::write(&loose, bad).unwrap();
            refuse();
        }
        fs::remove_file(&loose).unwrap();
        let shadow = "refs/heads/origin/開発/test";
        command(&["update-ref", shadow, "HEAD"]);
        refuse();
        command(&["pack-refs", "--all"]);
        refuse();
        command(&["update-ref", "-d", shadow]);
        check();
        for (key, bad, restore) in [
            (
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/custom/*",
                "+refs/heads/*:refs/remotes/origin/*",
            ),
            ("branch.main.remote", ".", "origin"),
            (
                "branch.main.merge",
                "refs/heads/../main",
                "refs/heads/開発/test",
            ),
        ] {
            command(&["config", key, bad]);
            refuse();
            command(&["config", key, restore]);
        }
        command(&["commit", "-qm", "ahead"]);
        check();
        command(&["update-ref", upstream, "HEAD"]);
        check();

        let tree = git(&root, &["rev-parse", "HEAD^{tree}"], &[]);
        let make = |parents: &[&str], subject: &str, date: &str| {
            dated_commit(&root, &tree, parents, subject, date)
        };
        let base = make(&[], "base", "1700000000");
        let a = make(&[&base], "left", "1500000000");
        let b = make(&[&base], "right", "1600000000");
        let left = make(&[&a, &b], "merge left", "1400000000");
        let right = make(&[&b, &a], "merge right", "1800000000");
        let orphan = make(&[], "other", "1710000000");
        let join = make(&[&left, &right, &orphan], "join", "1670000000");
        let tips = |local: &str, remote: &str| {
            fs::write(root.join(".git/refs/heads/main"), format!("{local}\n")).unwrap();
            fs::write(&loose, format!("{remote}\n")).unwrap();
        };
        for (local, remote) in [
            (&base, &a),
            (&a, &b),
            (&a, &right),
            (&left, &right),
            (&join, &a),
            (&orphan, &left),
        ] {
            tips(local, remote);
            check();
        }
        tips(&left, &right);
        let shallow = root.join(".git/shallow");
        for boundary in [&left, &a, &right] {
            fs::write(&shallow, format!("{boundary}\n")).unwrap();
            check();
        }
        fs::remove_file(shallow).unwrap();
        let large = make(&vec![base.as_str(); 4097], "too many edges", "1700000100");
        tips(&large, &a);
        assert_eq!(
            status("status -sb").unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        tips(&a, &b);
        let common = root.join(".git/objects").join(&base[..2]).join(&base[2..]);
        // Loose objects can be read-only on Windows. Move this fixture
        // outside the object store without changing its attributes.
        let held = tempfile::tempdir().unwrap();
        fs::rename(common, held.path().join("common")).unwrap();
        assert!(
            status("status -sb").is_err(),
            "the intersection itself must be verified"
        );
        tips(&left, &right);
        assert!(
            status("status -sb").is_err(),
            "a missing common ancestor in the full walk"
        );
    }
}
