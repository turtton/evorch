//! Git is an independent oracle here, on disposable test data only.
use super::*;
use std::process::{Command, Stdio};

fn git(repo: &Path, args: &[&str], input: &[u8]) -> String {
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
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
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
