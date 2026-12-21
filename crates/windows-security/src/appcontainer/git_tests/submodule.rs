use super::*;

#[test]
fn cached_name_reports_ignore_only_paired_submodule_pointers_when_requested() {
    if !requested() {
        return;
    }
    for hash in ["sha1", "sha256"] {
        let f = Fixture::with_format(hash);
        let root = &f.workspace;
        fs::write(
            root.join(".gitmodules"),
            b"[submodule \"lib\"]\n\tpath = lib\n\turl = ../unused\n",
        )
        .unwrap();
        fs::write(root.join("sub folder/例"), b"before\n").unwrap();
        f.git(&["add", "."]);
        let blob = String::from_utf8(f.git(&["rev-parse", ":sub folder/例"])).unwrap();
        let width = blob.trim().len();
        let stage = |path: &str, mode: &str, id: &str| {
            f.git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("{mode},{id},{path}"),
            ]);
        };
        // Neither pointer names an object in the superproject.
        stage("lib", "160000", &"1".repeat(width));
        f.git(&["commit", "-qm", "with link"]);
        fs::write(root.join("sub folder/例"), b"staged\n").unwrap();
        f.git(&["add", "sub folder/例"]);
        let invoke = |cmd: &str, ok| {
            f.execute(
                "sub folder",
                Invocation::shell(format!("git {cmd}")).unwrap(),
                ok,
            )
        };
        for cmd in [
            "diff --staged --name-only --ignore-submodules=all",
            "diff --cached --name-status --no-renames --ignore-submodules=all -- 例",
        ] {
            let mut args = vec!["--no-optional-locks", "-C", "sub folder"];
            args.extend(cmd.split_ascii_whitespace());
            assert_eq!(invoke(cmd, true), f.git(&args));
        }
        stage("lib", "160000", &"2".repeat(width));
        let command = "diff --cached --ignore-submodules=all --name-status";
        let mut args = vec!["--no-optional-locks", "-C", "sub folder"];
        args.extend(command.split_ascii_whitespace());
        let expected = f.git(&args);
        assert!(!expected.is_empty());
        let index = root.join(".git/index");
        let before = fs::read(&index).unwrap();
        invoke("diff --cached --name-only", false);
        invoke("diff --cached", false);
        invoke("status -s", false);
        // A full snapshot of either nested repository would fail.
        let outside = f.temp.path().join("not imported");
        fs::write(&outside, b"unchanged").unwrap();
        for path in ["lib", ".git/modules/lib"] {
            fs::create_dir_all(root.join(path)).unwrap();
            fs::hard_link(&outside, root.join(path).join("unrelated")).unwrap();
        }
        assert_eq!(invoke(command, true), expected);
        assert_eq!(
            invoke("show HEAD:./例", true),
            f.git(&["show", "HEAD:sub folder/例"])
        );
        invoke("show HEAD:lib", false);
        invoke("show HEAD:lib/unrelated", false);
        assert_eq!(fs::read(&outside).unwrap(), b"unchanged");
        assert_eq!(fs::read(&index).unwrap(), before);
        // A filter must never hide an unsupported transition elsewhere.
        let scoped = format!("{command} -- 例");
        stage("other", "160000", &"1".repeat(width));
        invoke(&scoped, false);
        f.git(&["update-index", "--force-remove", "other", "lib"]);
        invoke(&scoped, false);
        stage("lib", "100644", blob.trim());
        invoke(&scoped, false);
        stage("lib", "160000", blob.trim());
        f.git(&["commit", "-qm", "gitlink points at real blob"]);
        invoke("show HEAD:lib", false);
        assert_eq!(invoke("show HEAD:./例", true), b"staged\n");
        assert!(!root.join(".git/index.lock").exists());
    }
}
