//! Historical file names need no corresponding file on the host.
use super::*;

#[test]
fn object_labels_keep_alias_and_checkout_validation_separate() {
    let mut objects = index::Names::new(index::Labels::CommitFiles);
    for leaf in [
        "aux.sh",
        "NUL.txt",
        "CON",
        "com1.pdf",
        "LPT².csv",
        "CONOUT$",
    ] {
        let path = format!("pod/{leaf}");
        crate::relative::check_git_label(leaf).unwrap();
        assert!(crate::relative::check_long_name(leaf).is_err());
        assert!(index::Names::default().insert(&path).is_err());
        assert!(crate::git_head::check_blob_path(&path).is_err());
    }
    objects.insert("pod/aux.sh").unwrap();
    for path in [
        "pod/AUX.sh",
        "Pod/NUL",
        "pod",
        "aux.sh/name",
        "pod/.git",
        "pod/.GitAttributes",
        "pod/aux.sh:stream",
        "pod/x~1.txt",
        "pod/nul.",
        "pod/aux ",
        "pod/../aux",
        "pod/aux\\x",
        "pod/\nNUL",
    ] {
        assert!(objects.insert(path).is_err(), "{path:?}");
    }
}

#[test]
fn commit_comparisons_report_device_labels_without_opening_them() {
    let base = crate::git_head::Revision::parse("HEAD~1").unwrap();
    let pair = Source::Commits {
        base: base.into(),
        no_renames: true,
    };
    for (format, hash) in [("sha1", Kind::Sha1), ("sha256", Kind::Sha256)] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |args: &[&str]| git(root, args, &[]);
        run(&[
            "init",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        let blob = |data| git(root, &["hash-object", "-w", "--stdin"], data);
        let old = blob(b"old\n");
        let new = blob(b"new\n");
        // Only create Git objects. Neither endpoint is checked out.
        let tree = |s: String| git(root, &["mktree"], s.as_bytes());
        let pod = tree(format!(
            "100755 blob {old}\taux.sh\n100644 blob {old}\tNUL.txt\n"
        ));
        let after = tree(format!(
            "100644 blob {new}\tcon.txt\n100644 blob {new}\tNUL.txt\n"
        ));
        let top = |dir: &str, data: &str| {
            tree(format!(
                "040000 tree {dir}\tpod\n100644 blob {data}\tregular\n"
            ))
        };
        let left = top(&pod, &old);
        let right = top(&after, &new);
        let parent = run(&["commit-tree", &left, "-m", "base"]);
        let commit = |id: &str| {
            let tip = run(&["commit-tree", id, "-p", &parent, "-m", "tip"]);
            run(&["update-ref", "HEAD", &tip]);
        };
        commit(&right);
        let compare = |output, flag: &str, path: Option<&str>| {
            let mut args = vec!["diff", "--no-renames"];
            if !flag.is_empty() {
                args.push(flag);
            }
            args.extend(["HEAD~1", "HEAD"]);
            if let Some(path) = path {
                args.extend(["--", path]);
            }
            assert_eq!(
                query(root, Query::Diff(pair, path, output)).unwrap(),
                git_bytes(root, &args, &[]),
                "{format} {args:?}"
            );
        };
        compare(Output::Patch, "", None);
        compare(Output::NameOnly, "--name-only", None);
        compare(Output::NameStatus, "--name-status", None);
        compare(Output::Patch, "", Some("pod"));
        compare(Output::NameStatus, "--name-status", Some("regular"));
        for (kind, flag) in [
            (Stat::Graph, "--stat"),
            (Stat::Numbers, "--numstat"),
            (Stat::Summary, "--shortstat"),
        ] {
            compare(
                Output::Stats {
                    kind,
                    minimal: false,
                },
                flag,
                None,
            );
        }
        assert!(!root.join("pod").exists());
        for path in ["pod/aux.sh", "pod/NUL.txt", "pod/con.txt"] {
            assert!(query(root, Query::Diff(pair, Some(path), Output::NameOnly)).is_err());
        }
        for source in [
            Source::Head { no_renames: true },
            Source::Index { no_renames: true },
            Source::Against {
                base,
                cached: false,
                no_renames: true,
            },
        ] {
            assert!(query(root, Query::Diff(source, None, Output::Patch)).is_err());
        }
        let store = objects(&root.join(".git"), hash).unwrap();
        let id = ObjectId::from_hex(pod.as_bytes()).unwrap();
        assert!(tree::flatten(&store, id, &mut Budget(1 << 20), tree::Gitlinks::Reject).is_err());
        assert!(
            expand_index(
                &store,
                vec![index::Entry {
                    path: "pod/".into(),
                    mode: 0o040000,
                    stat_size: 0,
                    id,
                    stage: 0,
                    skip_worktree: true
                }]
            )
            .is_err()
        );
        // Even a filter that excludes the bad entry may not hide aliases,
        // directory/file transitions, symlinks, or a reserved parent.
        let changed_case = tree(format!("100644 blob {new}\tAUX.sh\n"));
        for wrong in [
            top(&changed_case, &new),
            tree(format!("100644 blob {new}\tpod\n")),
            tree(format!("120000 blob {new}\taux.sh\n")),
            tree(format!("040000 tree {pod}\tPRN\n")),
        ] {
            commit(&wrong);
            assert!(query(root, Query::Diff(pair, Some("regular"), Output::NameOnly)).is_err());
        }
    }
}
