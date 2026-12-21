use super::*;
use std::fs;

struct Fixture {
    _temp: tempfile::TempDir,
    parent: PathBuf,
    root: PathBuf,
    id: Object,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("stages");
        crate::create_private(&parent).unwrap();
        let root = temp.path().join("試行 project");
        fs::create_dir_all(root.join("sub folder")).unwrap();
        fs::write(root.join("sub folder").join("日本語.txt"), "確認").unwrap();
        fs::write(root.join("data"), "file").unwrap();
        let id = identity(&relative::open_root(&root).unwrap()).unwrap();
        Self {
            _temp: temp,
            parent,
            root,
            id,
        }
    }
    fn prepare(&self, cwd: &str, limits: Limits, check: Check<'_>) -> io::Result<Project> {
        Project::prepare(
            &self.parent,
            &self.root,
            self.id,
            Path::new(cwd),
            limits,
            check,
        )
    }
    fn command(
        &self,
        cmd: &str,
        cwd: &str,
        limits: Limits,
        check: Check<'_>,
    ) -> io::Result<Project> {
        use crate::appcontainer::{Invocation, token::Package};
        let plan = Invocation::parse(cmd.into())?;
        Project::for_package(
            &self.parent,
            &self.root,
            self.id,
            plan.layout(Path::new(cwd))?.unwrap(),
            limits,
            check,
            Package::new()?,
        )
    }
    fn clean(&self) {
        assert_eq!(
            fs::read_dir(&self.parent).unwrap().count(),
            0,
            "no partial stage survives"
        );
    }
}

#[test]
fn nested_path_is_selected_inside_new_read_only_objects() {
    let f = Fixture::new();
    let project = f
        .prepare("sub folder", Limits::default(), &mut || Ok(()))
        .unwrap();
    let stage = &project.stage;
    assert_eq!(stage.cwd, stage.workspace.join("sub folder"));
    let nested = relative::open_source(&stage.snapshot, Path::new("sub folder")).unwrap();
    crate::verify_owner(&nested).unwrap();
    crate::verify_owner(&relative::open_file(&nested, Path::new("日本語.txt")).unwrap()).unwrap();
    drop(nested);
    assert_eq!(
        fs::read_to_string(stage.cwd.join("日本語.txt")).unwrap(),
        "確認"
    );
    fs::write(f.root.join("data"), "next").unwrap();
    assert_eq!(
        fs::read_to_string(stage.workspace.join("data")).unwrap(),
        "file"
    );
    project.close().unwrap();
    f.clean();
}

#[test]
fn per_tree_budgets_and_relative_cwd_are_enforced_without_residue() {
    let f = Fixture::new();
    for limit in [
        Limits {
            entries: 2,
            ..Limits::default()
        },
        Limits {
            bytes: 9,
            ..Limits::default()
        },
        Limits {
            depth: 0,
            ..Limits::default()
        },
    ] {
        assert!(f.prepare("", limit, &mut || Ok(())).is_err());
        f.clean();
    }
    for path in [r"..\stages", r"C:\", "data", "missing", "sub folder:alt"] {
        assert!(f.prepare(path, Limits::default(), &mut || Ok(())).is_err());
        f.clean();
    }
}

#[test]
fn pins_reject_overlapping_roots_and_replaced_source() {
    let f = Fixture::new();
    let nested = f.root.join("private");
    crate::create_private(&nested).unwrap();
    assert!(
        Project::prepare(
            &nested,
            &f.root,
            f.id,
            Path::new(""),
            Limits::default(),
            &mut || Ok(())
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&nested).unwrap().count(), 0);
    fs::rename(&f.root, f.root.with_extension("old")).unwrap();
    fs::create_dir(&f.root).unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn active_writers_hard_links_and_alternate_streams_are_refused() {
    let f = Fixture::new();
    let data = f.root.join("data");
    let writer = File::options().write(true).open(&data).unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
    drop(writer);
    let alias = f.root.join("alias");
    fs::hard_link(&data, &alias).unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
    fs::remove_file(alias).unwrap();
    fs::write(f.root.join("data:private"), "unrelated stream").unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn concurrent_tree_change_is_detected_and_copy_cancellation_is_bounded() {
    let f = Fixture::new();
    let path = f.root.join("data");
    fs::write(&path, vec![0u8; 1024 * 1024]).unwrap();
    let mut visited = 0;
    let interrupted = f.prepare("", Limits::default(), &mut || {
        visited += 1;
        if visited == 8 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert!(matches!(interrupted,Err(error) if error.kind()==io::ErrorKind::Interrupted));
    f.clean();
    let mut changed = false;
    let stale = f.prepare("", Limits::default(), &mut || {
        if !changed && File::options().write(true).open(&path).is_err() {
            changed = true;
            fs::write(f.root.join("added"), "unexpected")?;
        }
        Ok(())
    });
    assert!(changed && stale.is_err());
    f.clean();
}

#[test]
fn alternate_stream_on_a_directory_is_not_silently_stripped() {
    let f = Fixture::new();
    fs::write(f.root.join("sub folder:private"), "extra").unwrap();
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn a_nested_junction_cannot_import_or_remove_a_sibling() {
    let f = Fixture::new();
    let outside = f.root.parent().unwrap().join("elsewhere");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("kept"), "unchanged").unwrap();
    let link = f.root.join("sub folder").join("alias");
    let result = std::process::Command::new(crate::system_powershell().unwrap())
        .args(["-NoLogo","-NoProfile","-NonInteractive","-Command"])
        .arg("New-Item -ItemType Junction -Path $env:TEST_LINK -Target $env:TEST_TARGET -ErrorAction Stop | Out-Null")
        .env("TEST_LINK",&link)
        .env("TEST_TARGET",&outside)
        .output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        link.canonicalize().unwrap(),
        outside.canonicalize().unwrap()
    );
    assert!(f.prepare("", Limits::default(), &mut || Ok(())).is_err());
    f.clean();
    assert_eq!(
        fs::read_to_string(outside.join("kept")).unwrap(),
        "unchanged"
    );
}

#[test]
fn cleanup_rejects_replacement_and_never_retries_against_another_directory() {
    let f = Fixture::new();
    let Project { stage, mut area } = f.prepare("", Limits::default(), &mut || Ok(())).unwrap();
    drop(stage);
    let saved = f.parent.join("saved");
    fs::rename(&area.path, &saved).unwrap();
    crate::create_private(&area.path).unwrap();
    let sentinel = area.path.join("sentinel");
    fs::write(&sentinel, "keep").unwrap();
    assert!(area.remove().is_err());
    drop(area);
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
    assert!(saved.join("workspace").join("data").exists());
}

#[test]
fn a_failed_preparation_reports_an_unconfirmed_cleanup() {
    let f = Fixture::new();
    let mut blocker = None;
    let result = f.prepare("", Limits::default(), &mut || {
        if let Some(entry) = fs::read_dir(&f.parent)?.next() {
            blocker = Some(open_private(&entry?.path())?);
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert!(matches!(result,Err(error) if error.to_string().contains("cleanup failed")));
    drop(blocker);
}

#[test]
fn substituted_scratch_directory_is_not_cleaned() {
    for replacement in ["scratch", "Scratch", "new-dir"] {
        let f = Fixture::new();
        let Project { stage, mut area } = f.prepare("", Limits::default(), &mut || Ok(())).unwrap();
        let roots = stage.roots;
        let path = stage.scratch.clone();
        let original = stage.workspace.join("data");
        drop(stage);
        fs::rename(&path, f.parent.join("detached")).unwrap();
        let substitute = area.path.join(replacement);
        crate::create_private(&substitute).unwrap();
        let sentinel = substitute.join("keep");
        fs::write(&sentinel, "keep").unwrap();
        assert!(area.retire(Some((roots, None))).is_err());
        drop(area);
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "keep");
        assert_eq!(fs::read_to_string(original).unwrap(), "file");
    }
}

#[test]
fn scratch_cleanup_rejects_a_hard_link_to_an_existing_file() {
    let f = Fixture::new();
    let project = f.prepare("", Limits::default(), &mut || Ok(())).unwrap();
    let original = f.root.join("data");
    fs::hard_link(&original, project.stage.scratch.join("alias")).unwrap();
    assert!(project.close().is_err());
    assert_eq!(fs::read_to_string(original).unwrap(), "file");
}

#[test]
fn metadata_queries_check_each_repository_but_skip_unrelated_worktree_files() {
    let f = Fixture::new();
    let cwd = "sub folder/対象";
    let sub = f.root.join(cwd);
    fs::create_dir_all(sub.join(".git")).unwrap();
    fs::create_dir(f.root.join(".git")).unwrap();
    fs::create_dir(f.root.join("target")).unwrap();
    fs::write(f.root.join(".git/HEAD"), b"outer").unwrap();
    fs::write(sub.join(".git/HEAD"), b"here").unwrap();
    File::create(f.root.join("target/output"))
        .unwrap()
        .set_len(1 << 20)
        .unwrap();
    fs::write(sub.join("other"), b"not part of this query").unwrap();
    fs::hard_link(f.root.join("data"), f.root.join(".gitattributes")).unwrap();
    // Five root names, two in each cwd component and one in each .git.
    let limit = Limits {
        entries: 11,
        depth: 4,
        bytes: 9,
    };
    for cmd in [
        "git branch --show-current",
        "git rev-parse HEAD",
        "git log -5 --oneline",
        "git show HEAD:name",
        "git rev-parse --short HEAD~100",
        "git diff --name-only HEAD~1 HEAD",
        "git diff --staged --name-status HEAD~2",
        "git show HEAD~1:./name",
        "git ls-files",
    ] {
        let start = std::time::Instant::now();
        let project = f.command(cmd, cwd, limit, &mut || Ok(())).unwrap();
        eprintln!(
            "{cmd}, eleven names and nine bytes in {:?}",
            start.elapsed()
        );
        let view = project.stage.workspace.join("source");
        assert_eq!(project.stage.cwd, view.join(cwd));
        assert_eq!(fs::read(view.join(".git/HEAD")).unwrap(), b"outer");
        assert_eq!(
            fs::read(project.stage.cwd.join(".git/HEAD")).unwrap(),
            b"here"
        );
        assert_eq!(fs::read_dir(&view).unwrap().count(), 2);
        assert_eq!(fs::read_dir(view.join("sub folder")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&project.stage.cwd).unwrap().count(), 1);
        project.close().unwrap();
        f.clean();
    }
    let cmd = "git ls-files";
    for (command, selected, bounds) in [
        (
            cmd,
            cwd,
            Limits {
                entries: 10,
                ..limit
            },
        ),
        (cmd, cwd, Limits { depth: 3, ..limit }),
        (cmd, cwd, Limits { bytes: 8, ..limit }),
        (cmd, "Sub folder/対象", Limits::default()),
        (cmd, ".git", Limits::default()),
        (cmd, "sub folder/日本語.txt", Limits::default()),
        (cmd, "sub folder/missing", Limits::default()),
        ("git status -s", cwd, Limits::default()),
        ("git diff --cached", cwd, Limits::default()),
        ("git diff HEAD", cwd, Limits::default()),
        ("git diff HEAD~1 HEAD", cwd, Limits::default()),
        ("git diff --name-status HEAD~1", cwd, Limits::default()),
    ] {
        assert!(
            f.command(command, selected, bounds, &mut || Ok(()))
                .is_err(),
            "{command} {selected}"
        );
        f.clean();
    }

    // Once the deepest HEAD is pinned, the parent has already been
    // enumerated. A new marker must invalidate the second pass.
    let marker = f.root.join("sub folder/.git");
    let mut changed = false;
    let result = f.command(cmd, cwd, Limits::default(), &mut || {
        if !changed
            && File::options()
                .write(true)
                .open(sub.join(".git/HEAD"))
                .is_err()
        {
            assert!(fs::rename(sub.join(".git/HEAD"), sub.join("moved")).is_err());
            fs::write(&marker, "gitdir: outside")?;
            changed = true;
        }
        Ok(())
    });
    assert!(changed && result.is_err());
    f.clean();
    assert!(
        f.command(cmd, cwd, Limits::default(), &mut || Ok(()))
            .is_err()
    );
    f.clean();
    fs::remove_file(marker).unwrap();
    fs::hard_link(sub.join(".git/HEAD"), f.root.join("alias")).unwrap();
    assert!(
        f.command(cmd, cwd, Limits::default(), &mut || Ok(()))
            .is_err()
    );
    f.clean();
}

#[test]
fn scoped_search_pins_the_exact_cwd_and_limits_the_entire_walk() {
    let f = Fixture::new();
    let dir = f.root.join("sub folder").join("対象");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("input"), b"found").unwrap();
    fs::hard_link(f.root.join("data"), f.root.join("sibling")).unwrap();
    let prepare = |cmd, cwd, limits, check: Check<'_>| f.command(cmd, cwd, limits, check);
    let cwd = "sub folder/対象";
    // Three names at root, two under sub folder, one under the selected cwd.
    let limits = Limits {
        entries: 6,
        depth: 3,
        bytes: 5,
    };
    // The other file in "sub folder" alone exceeds the five-byte cap.
    let start = std::time::Instant::now();
    let stage = prepare("fd | rg input -", cwd, limits, &mut || Ok(())).unwrap();
    eprintln!(
        "Scoped search snapshot, six names and five bytes: {:?}",
        start.elapsed()
    );
    let view = stage.stage.workspace.join("source");
    assert_eq!(stage.stage.cwd, view.join(cwd));
    assert_eq!(fs::read(stage.stage.cwd.join("input")).unwrap(), b"found");
    assert_eq!(fs::read_dir(view.join("sub folder")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(view).unwrap().count(), 1);
    stage.close().unwrap();
    for (command, path, cap) in [
        ("rg found", "Sub folder/対象", limits),
        ("fd", "sub folder/../対象", limits),
        ("fd", "sub folder/日本語.txt", limits),
        (
            "rg found",
            cwd,
            Limits {
                entries: 5,
                ..limits
            },
        ),
        ("rg found", cwd, Limits { bytes: 4, ..limits }),
        ("rg found", cwd, Limits { depth: 2, ..limits }),
        ("rg found", "", Limits::default()),
        ("type input | rg found -", cwd, Limits::default()),
    ] {
        assert!(
            prepare(command, path, cap, &mut || Ok(())).is_err(),
            "{command} {path}"
        );
        f.clean();
    }
    let mut visited = 0;
    let mut check = || {
        visited += 1;
        if visited == 5 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    };
    assert!(
        matches!(prepare("rg found",cwd,limits,&mut check), Err(e) if e.kind()==io::ErrorKind::Interrupted)
    );
    f.clean();
    let mut held = false;
    let prepared = prepare("rg found", cwd, limits, &mut || {
        if !held && File::options().write(true).open(dir.join("input")).is_err() {
            assert!(fs::rename(&dir, f.root.join("moved")).is_err());
            held = true;
        }
        Ok(())
    })
    .unwrap();
    assert!(held);
    prepared.close().unwrap();
    f.clean();
    fs::hard_link(dir.join("input"), f.root.join("alias")).unwrap();
    assert!(prepare("fd", cwd, Limits::default(), &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn explicit_searches_select_only_exact_roots_and_check_each_ancestor() {
    let f = Fixture::new();
    let sub = f.root.join("sub folder");
    let target = f.root.join("target");
    fs::create_dir(&target).unwrap();
    let outside = f._temp.path().join("unrelated");
    fs::write(&outside, "other").unwrap();
    fs::hard_link(outside, target.join("build-artifact")).unwrap();
    fs::write(sub.join("sibling"), [1; 64]).unwrap();
    let cmd = r#"rg -g *.txt --files -- "./sub folder/日本語.txt" data data | sort"#;
    let limits = Limits {
        entries: 5,
        depth: 2,
        bytes: 10,
    };
    let start = std::time::Instant::now();
    let mut held = false;
    let project = f
        .command(cmd, "", limits, &mut || {
            if !held
                && File::options()
                    .write(true)
                    .open(f.root.join("data"))
                    .is_err()
            {
                assert!(fs::rename(f.root.join("data"), f.root.join("moved")).is_err());
                held = true;
            }
            Ok(())
        })
        .unwrap();
    assert!(held);
    eprintln!(
        "Selected two files, five enumerated names, ten bytes in {:?}",
        start.elapsed()
    );
    let view = &project.stage.cwd;
    assert_eq!(fs::read_to_string(view.join("data")).unwrap(), "file");
    assert_eq!(
        fs::read_to_string(view.join("sub folder/日本語.txt")).unwrap(),
        "確認"
    );
    assert!(!view.join("sub folder/sibling").exists());
    assert!(!view.join("target").exists());
    project.close().unwrap();
    let all = Limits::default();
    // Include the whole selected directory even with a redundant child operand.
    let overlapping = r#"rg --files "sub folder" "sub folder\日本語.txt""#;
    let project = f.command(overlapping, "", all, &mut || Ok(())).unwrap();
    assert!(project.stage.cwd.join("sub folder/sibling").is_file());
    project.close().unwrap();
    f.command("rg needle 日本語.txt", "sub folder", limits, &mut || {
        Ok(())
    })
    .unwrap()
    .close()
    .unwrap();
    for (command, cwd, cap) in [
        (
            cmd,
            "",
            Limits {
                entries: 4,
                ..limits
            },
        ),
        (cmd, "", Limits { bytes: 9, ..limits }),
        (cmd, "", Limits { depth: 1, ..limits }),
        ("rg --files . data", "", all),
        ("rg --files", "", all),
        ("rg x DATA", "", all),
        ("rg x missing data", "", all),
        ("fd x data/child", "", all),
        (r#"fd . "sub folder" "sub folder/日本語.TXT""#, "", all),
        (r#"fd . "sub folder" "sub folder/missing""#, "", all),
        ("rg x . missing", "sub folder", all),
        ("rg x 日本語.txt", "Sub folder", all),
        ("rg x target", "", all),
    ] {
        assert!(
            f.command(command, cwd, cap, &mut || Ok(())).is_err(),
            "{command} {cwd}"
        );
        f.clean();
    }
    let cancelled = f.command(cmd, "", limits, &mut || {
        if File::options()
            .write(true)
            .open(f.root.join("data"))
            .is_err()
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    });
    assert!(matches!(cancelled, Err(e) if e.kind()==io::ErrorKind::Interrupted));
    f.clean();
    fs::hard_link(sub.join("日本語.txt"), target.join("alias")).unwrap();
    assert!(f.command(cmd, "", all, &mut || Ok(())).is_err());
    f.clean();
}

#[test]
fn only_target_capacity_errors_offer_a_smaller_unstaged_snapshot() {
    use crate::appcontainer::{Invocation, token::Package};
    let f = Fixture::new();
    let target = f.root.join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("output"), [0; 4096]).unwrap();
    // Three root entries plus one in "sub folder", ten ordinary bytes.
    let limits = Limits {
        entries: 4,
        bytes: 10,
        depth: 3,
    };
    for limits in [
        limits,
        Limits {
            entries: 5,
            ..limits
        },
    ] {
        let original = f
            .command("git diff", "", limits, &mut || Ok(()))
            .err()
            .unwrap();
        assert_eq!(original.kind(), io::ErrorKind::FileTooLarge);
        let failed = original.downcast::<BuildOutput>().unwrap();
        f.clean();
        let mut cmd = Invocation::git_diff(None);
        cmd.omit_target(failed.pin).unwrap();
        let project = Project::for_package(
            &f.parent,
            &f.root,
            f.id,
            cmd.layout(Path::new("")).unwrap().unwrap(),
            limits,
            &mut || Ok(()),
            Package::new().unwrap(),
        )
        .unwrap();
        assert_eq!(
            fs::read_dir(project.stage.cwd.join("target"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(fs::read(project.stage.cwd.join("data")).unwrap(), b"file");
        project.close().unwrap();
        f.clean();
    }
    for limits in [
        Limits {
            entries: 3,
            ..limits
        },
        Limits { bytes: 9, ..limits },
    ] {
        let failure = f
            .command("git diff", "", limits, &mut || Ok(()))
            .err()
            .unwrap();
        assert!(failure.downcast::<BuildOutput>().is_err());
        f.clean();
    }
}
