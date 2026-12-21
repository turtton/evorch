//! Git for Windows owns the worktree records used for these tests.
use super::*;

fn checkout(format: &str) -> Fixture {
    let mut f = Fixture::with_format(format);
    // Match a normal workspace selected via its full local drive path.
    let long = f.workspace.canonicalize().unwrap();
    f.workspace = crate::installation::Directory::pin(&long)
        .unwrap()
        .dos_path()
        .unwrap()
        .to_owned();
    let path = |name: &str| f.workspace.join(name);
    fs::write(path(".gitignore"), "/target/\r\n").unwrap();
    fs::write(path(".gitattributes"), "*.txt text eol=crlf\r\n").unwrap();
    fs::write(path("sub folder/変更.txt"), b"before\r\n").unwrap();
    fs::write(path("deleted"), b"old\r\n").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "base"]);
    f.git(&["worktree", "add", "-q", "-b", "topic", "tree 日本語"]);
    fs::write(path("tree 日本語/sub folder/変更.txt"), b"linked\r\n").unwrap();
    f.git(&["-C", "tree 日本語", "add", "."]);
    f.git(&["-C", "tree 日本語", "commit", "-q", "-m", "linked"]);
    fs::write(path("tree 日本語/sub folder/変更.txt"), b"staged\r\n").unwrap();
    f.git(&["-C", "tree 日本語", "add", "."]);
    fs::write(path("tree 日本語/sub folder/変更.txt"), b"working\r\n").unwrap();
    fs::remove_file(path("tree 日本語/deleted")).unwrap();
    fs::write(path("tree 日本語/untracked"), b"new\r\n").unwrap();
    fs::write(path("primary"), b"outside this checkout").unwrap();
    f.git(&["add", "primary"]);
    f
}

#[test]
fn linked_worktrees_match_git_with_distinct_heads_indexes_and_working_files() {
    if !requested() {
        return;
    }
    for format in ["sha1", "sha256"] {
        let f = checkout(format);
        let root = f.workspace.join("tree 日本語");
        let sub = "tree 日本語/sub folder";
        let primary = f.git(&["rev-parse", "HEAD"]);
        assert_ne!(primary, f.git(&["-C", sub, "rev-parse", "HEAD"]));
        // No common working file or other worktree administration directory
        // may be included, even for unfiltered diff or status.
        let primary_metadata = f.workspace.join(".git");
        let unrelated = primary_metadata.join("worktrees/elsewhere");
        fs::create_dir(&unrelated).unwrap();
        fs::hard_link(f.workspace.join("primary"), unrelated.join("file")).unwrap();
        let query = |cwd: &str, script: &str| {
            let mut args = vec!["-C", cwd];
            args.extend(script.split_ascii_whitespace().skip(1));
            let wanted = f.git(&args);
            assert_eq!(
                f.execute(cwd, Invocation::shell(script.into()).unwrap(), true),
                wanted,
                "{format} {cwd} {script}"
            );
        };
        query("tree 日本語", "git branch --show-current");
        query(sub, "git ls-files");
        query(sub, "git ls-files --stage");
        query(sub, "git show :./変更.txt");
        query(sub, "git log --oneline -2");
        query(sub, "git show HEAD:./変更.txt");
        query(sub, "git show HEAD:deleted");
        query(sub, "git rev-parse HEAD");
        let expected = f.git(&["-C", sub, "diff", "--", "変更.txt"]);
        assert!(String::from_utf8_lossy(&expected).contains("+working"));
        assert_eq!(f.worker(sub, Some("変更.txt"), true), expected);
        assert!(f.session(sub, Some("../../primary")).is_err());
        f.git(&["pack-refs", "--all"]);
        f.git(&["repack", "-ad"]);
        query(sub, "git rev-parse HEAD");
        query(sub, "git diff --cached");
        query(sub, "git diff --cached --name-only");
        query(sub, "git diff HEAD~1 HEAD -- 変更.txt");
        query(sub, "git diff HEAD~1 -- 変更.txt");
        query(sub, "git diff --cached HEAD~1 -- 変更.txt");
        query(sub, "git diff --name-status HEAD~1 HEAD");
        query(sub, "git show HEAD:./変更.txt");
        query(sub, "git diff --name-status HEAD -- 変更.txt");
        query(sub, "git diff HEAD");
        query(sub, "git diff --staged -- 変更.txt");
        query(sub, "git status --short");
        query("tree 日本語", "git status --porcelain");
        f.git(&["config", "remote.origin.url", "file:///unused"]);
        f.git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        f.git(&["config", "branch.topic.remote", "origin"]);
        f.git(&["config", "branch.topic.merge", "refs/heads/main"]);
        f.git(&["update-ref", "refs/remotes/origin/main", "refs/heads/topic"]);
        query(sub, "git status -sb");
        f.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        query(sub, "git status --short --branch");
        let ambiguous = primary_metadata.join("origin");
        fs::create_dir(&ambiguous).unwrap();
        fs::write(ambiguous.join("main"), &primary).unwrap();
        assert!(
            f.prepare(sub, Invocation::shell("git status -sb".into()).unwrap())
                .is_err()
        );
        query(sub, "git status -s");
        fs::remove_file(ambiguous.join("main")).unwrap();
        fs::remove_dir(ambiguous).unwrap();
        fs::create_dir(root.join("target")).unwrap();
        fs::hard_link(f.workspace.join("primary"), root.join("target/build")).unwrap();
        query(sub, "git diff");
        query(sub, "git diff --name-status");
        query(sub, "git status -s");
        let detached = "separate";
        f.git(&["worktree", "add", "-q", "--detach", detached, "topic"]);
        query(detached, "git branch --show-current");
        query(detached, "git rev-parse HEAD");
        query(detached, "git rev-parse --verify HEAD");
        query(detached, "git log --first-parent -2 --format=%s");
        assert_eq!(primary, f.git(&["rev-parse", "HEAD"]));
        let shallow = primary_metadata.join("shallow");
        let linked = f.git(&["-C", sub, "rev-parse", "HEAD"]);
        fs::write(&shallow, &linked).unwrap();
        query(sub, "git log -2 --oneline");
        f.execute(
            sub,
            Invocation::shell("git diff --name-only HEAD~1 HEAD".into()).unwrap(),
            false,
        );
        assert_eq!(fs::read(&shallow).unwrap(), linked);
        fs::write(&shallow, b"bad boundary\n").unwrap();
        f.execute(
            sub,
            Invocation::shell("git log -2 --oneline".into()).unwrap(),
            false,
        );
    }
}

#[test]
fn incomplete_or_unsupported_linked_metadata_cannot_use_the_primary_checkout() {
    if !requested() {
        return;
    }
    let f = checkout("sha1");
    let linked = "tree 日本語";
    let marker = f.workspace.join(linked).join(".git");
    let sibling = f.workspace.join("private-stage");
    crate::create_private(&sibling).unwrap();
    let project_id = crate::identity(&crate::relative::open_root(&f.workspace).unwrap()).unwrap();
    assert!(
        Session::prepare(
            &sibling,
            &f.workspace,
            project_id,
            Path::new(linked),
            Invocation::git_diff(None),
            None,
            &mut || Ok(()),
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&sibling).unwrap().count(), 0);
    let contents = fs::read_to_string(&marker).unwrap();
    let admin = Path::new(contents.trim_end().strip_prefix("gitdir: ").unwrap());
    let common = f.workspace.join(".git");
    let query = || f.prepare(linked, Invocation::shell("git ls-files".into()).unwrap());
    for lock in [
        admin.join("index.lock"),
        admin.join("shallow.lock"),
        common.join("shallow.lock"),
        common.join("config.worktree"),
        admin.join("config.worktree"),
    ] {
        fs::write(&lock, "unsupported").unwrap();
        assert!(query().is_err());
        fs::remove_file(lock).unwrap();
    }
    for name in ["index", "HEAD", "gitdir", "commondir"] {
        let entry = admin.join(name);
        let backup = admin.join("backup");
        fs::rename(&entry, &backup).unwrap();
        assert!(query().is_err(), "{name}");
        fs::rename(backup, entry).unwrap();
    }
    let alternate = common.join("objects/info/alternates");
    fs::create_dir_all(alternate.parent().unwrap()).unwrap();
    fs::write(&alternate, "unsupported\n").unwrap();
    f.execute(
        linked,
        Invocation::shell("git ls-files".into()).unwrap(),
        false,
    );
    fs::remove_file(&alternate).unwrap();
    // A copy of the pointer in a different directory has no reciprocal link.
    let fake = f.workspace.join("impostor");
    fs::create_dir(&fake).unwrap();
    fs::copy(marker, fake.join(".git")).unwrap();
    assert!(f.session("impostor", None).is_err());
    assert_eq!(fs::read_dir(&f.private).unwrap().count(), 0);
}
