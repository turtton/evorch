use super::*;

#[test]
fn cone_comparisons_distinguish_skips_from_deletions_and_read_absent_ignore_rules() {
    if !requested() {
        return;
    }
    for (format, version, mode) in [
        ("sha1", "3", "--no-sparse-index"),
        ("sha256", "4", "--sparse-index"),
    ] {
        let f = Fixture::with_format(format);
        let root = &f.workspace;
        let hidden = root.join("hidden");
        let file = root.join("src/main.rs");
        let staged = hidden.join("例.txt");
        fs::create_dir(&hidden).unwrap();
        fs::create_dir_all(root.join("src/live")).unwrap();
        fs::create_dir(root.join("src/hidden")).unwrap();
        fs::write(root.join("src/.gitattributes"), b"*.rs text eol=lf\n").unwrap();
        fs::write(root.join("src/live/a"), b"materialized\n").unwrap();
        fs::write(root.join("src/hidden/a"), b"skipped\n").unwrap();
        fs::write(root.join(".gitattributes"), b"*.rs text\n").unwrap();
        fs::write(hidden.join(".gitignore"), b"*.out\n").unwrap();
        fs::write(root.join("src/deleted"), b"remove\n").unwrap();
        fs::write(&file, b"old\r\n").unwrap();
        fs::write(&staged, b"previous hidden\n").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "previous"]);
        fs::write(&staged, b"old hidden\n").unwrap();
        f.git(&["add", "."]);
        f.git(&["commit", "-qm", "initial"]);
        fs::write(&file, b"staged\r\n").unwrap();
        fs::write(&staged, b"staged hidden\n").unwrap();
        fs::write(hidden.join("new"), b"added\n").unwrap();
        f.git(&["add", "."]);
        f.git(&["sparse-checkout", "set", "--cone", mode, "src/live"]);
        assert!(root.join("src/.gitattributes").is_file());
        assert!(!root.join("src/hidden").exists());
        f.git(&["update-index", "--index-version", version]);
        assert!(!hidden.exists());
        let compressed = mode == "--sparse-index";
        let physical = f.git(&["--no-optional-locks", "ls-files", "--sparse", "--stage"]);
        assert_eq!(
            String::from_utf8(physical)
                .unwrap()
                .lines()
                .any(|line| line.starts_with("040000 ")),
            compressed
        );
        fs::write(&file, b"working\r\n").unwrap();
        fs::remove_file(root.join("src/deleted")).unwrap();
        let index = root.join(".git/index");
        let before = fs::read(&index).unwrap();
        let run = |cwd: &str, text: &str, success| {
            f.execute(
                if cwd == "." { "" } else { cwd },
                Invocation::shell(format!("git {text}")).unwrap(),
                success,
            )
        };
        let check = |cwd: &str, text: &str| {
            let mut args = vec!["--no-optional-locks", "-C", cwd];
            args.extend(text.split_ascii_whitespace());
            let expected = f.git(&args);
            assert_eq!(run(cwd, text, true), expected, "{format} {text}");
            expected
        };
        for cmd in [
            "diff",
            "diff --cached",
            "diff --staged -- hidden",
            "diff --cached HEAD~1 -- hidden",
            "diff --no-renames HEAD~1",
            "diff --cached --name-status HEAD",
            "diff --no-renames HEAD",
            "diff --no-renames --name-status HEAD",
            "status -s",
        ] {
            assert!(!check(".", cmd).is_empty());
        }
        check("src", "diff -- main.rs");
        check("src", "status --porcelain=v1 -uno");
        for cmd in [
            "diff --cached -- hidden/new",
            "diff --cached --name-only -- hidden/new",
            "diff --cached HEAD~1 -- hidden/new",
            "diff --no-renames HEAD~1 -- hidden/new",
            "diff --no-renames HEAD -- hidden/new",
        ] {
            if compressed {
                run(".", cmd, false);
            } else {
                assert!(!check(".", cmd).is_empty());
            }
        }
        assert!(!hidden.exists());
        let rules = root.join("src/.gitattributes");
        let saved = fs::read(&rules).unwrap();
        fs::write(&rules, b"*.rs -text\n").unwrap();
        run(".", "status -s", false);
        fs::write(&rules, saved).unwrap();
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("private.out"), b"ignored\n").unwrap();
        fs::write(hidden.join("test"), b"untracked\n").unwrap();
        let report = String::from_utf8(check(".", "status -s -uall")).unwrap();
        assert!(
            report.contains("?? hidden/test") && !report.contains("private.out"),
            "{report}"
        );
        check("src", "status -s");
        fs::write(&staged, b"unexpected\n").unwrap();
        for cmd in [
            "status -s",
            "diff",
            "diff --cached",
            "diff --no-renames HEAD",
        ] {
            run(".", cmd, false);
        }
        assert_eq!(fs::read(&staged).unwrap(), b"unexpected\n");
        assert_eq!(fs::read(&index).unwrap(), before);
        assert!(!root.join(".git/index.lock").exists());
    }
}
