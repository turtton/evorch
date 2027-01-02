use super::*;
use std::fs;
use std::os::unix::fs::symlink;

fn boundary(home: &Path) -> SandboxBoundary {
    SandboxBoundary {
        host_home: canonical_home(Some(home)),
        cargo_home: Some(home.join(".cargo")),
        rustup_home: Some(home.join(".rustup")),
        ..SandboxBoundary::new(home.join("project"))
    }
}

fn aliases(boundary: &SandboxBoundary) -> Vec<(PathBuf, PathBuf, PathAccess)> {
    boundary
        .mount_plan(None, false)
        .mounts
        .into_iter()
        .filter(|m| m.home_alias)
        .map(|m| (m.host, m.sandbox, m.access))
        .collect()
}

#[test]
fn home_requires_an_absolute_existing_directory_other_than_root() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("file");
    fs::write(&file, "").unwrap();
    for home in [
        None,
        Some(Path::new("")),
        Some(Path::new("relative")),
        Some(Path::new("/")),
        Some(file.as_path()),
        Some(temp.path().join("missing").as_path()),
    ] {
        assert_eq!(canonical_home(home), None, "{home:?}");
    }
    let link = temp.path().join("link");
    let real = temp.path().join("real");
    fs::create_dir(&real).unwrap();
    symlink(&real, &link).unwrap();
    assert_eq!(
        canonical_home(Some(&link)),
        Some(real.canonicalize().unwrap())
    );
}

#[test]
fn only_strict_canonical_home_descendants_are_mirrored() {
    let dir = tempfile::tempdir().unwrap();
    // Canonical, as the host canonicalizes declarations (`/var` is `/private/var` on macOS).
    let temp = dir.path().canonicalize().unwrap();
    let temp = temp.as_path();
    let home = temp.join("user");
    let child = home.join(".cache/tool/data");
    let sibling = temp.join("userX/data");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    symlink(&sibling, home.join("out")).unwrap();
    symlink(&child, temp.join("in")).unwrap();
    symlink(&home, temp.join("home-link")).unwrap();
    let declared = vec![
        home.clone(),
        temp.into(),
        sibling.clone(),
        home.join("out").canonicalize().unwrap(),
        temp.join("in").canonicalize().unwrap(),
    ];
    for access in [PathAccess::ReadOnly, PathAccess::ReadWrite] {
        let mut boundary = boundary(&temp.join("home-link"))
            .without_tool_caches()
            .with_allowed(LivePaths::new(declared.clone()), access);
        // A workspace outside HOME avoids a deliberate final workspace alias.
        boundary.workspace_root = temp.join("project");
        assert_eq!(
            aliases(&boundary),
            [(
                child.clone(),
                PathBuf::from("/tmp/home/.cache/tool/data"),
                access
            )]
        );
        let plan = boundary.mount_plan(None, false);
        for original in &declared {
            assert!(
                plan.mounts
                    .iter()
                    .any(|m| m.host == *original && m.sandbox == *original && m.access == access)
            );
        }
        boundary.host_home = None;
        assert!(aliases(&boundary).is_empty());
    }
}

#[test]
fn parent_first_mirrors_and_originals_use_one_live_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let paths = LivePaths::new(vec![home.join("a/deep"), home.join("a"), home.join("a")]);
    let boundary = boundary(&home).with_allowed(paths.clone(), PathAccess::ReadWrite);
    let plan = boundary.mount_plan(None, false);
    let mirrors: Vec<_> = plan.mounts.iter().filter(|m| m.home_alias).collect();
    assert_eq!(mirrors.len(), 2);
    assert_eq!(mirrors[0].sandbox, Path::new("/tmp/home/a"));
    assert_eq!(mirrors[1].sandbox, Path::new("/tmp/home/a/deep"));
    paths.set(vec![home.join("other")]);
    assert!(plan.mounts.iter().any(|m| m.host == home.join("a")));
    let next = boundary.mount_plan(None, false);
    assert!(!next.mounts.iter().any(|m| m.host == home.join("a")));
    let other: Vec<_> = next
        .mounts
        .iter()
        .filter(|m| m.host == home.join("other"))
        .collect();
    assert_eq!(other.len(), 2);
    assert_eq!(other[0].access, other[1].access);
}

#[test]
fn cache_overlap_and_runtime_overrides_agree_at_originals_and_aliases() {
    use PathAccess::{ReadOnly, ReadWrite};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    for relative in [
        ".cargo",
        ".cargo/targets",
        ".cargo/registry/src/deep",
        ".cargo/registry/src/deep/locked",
        ".rustup",
        ".rustup/toolchains/stable",
        ".cargo/registry/src/deep/project",
    ] {
        fs::create_dir_all(home.join(relative)).unwrap();
    }
    for allowed in [
        ".cargo",
        ".cargo/targets",
        ".cargo/registry/src/deep",
        ".rustup",
        ".rustup/toolchains/stable",
    ] {
        for access in [ReadOnly, ReadWrite] {
            let allowed = home.join(allowed);
            let mut boundary =
                boundary(&home).with_allowed(LivePaths::new(vec![allowed.clone()]), access);
            boundary.workspace_root = home.join(".cargo/registry/src/deep/project");
            boundary = boundary.read_only(home.join(".cargo/registry/src/deep/locked"));
            let plan = boundary.mount_plan(None, true);
            for relative in [
                ".cargo/targets",
                ".cargo/registry/src/deep",
                ".cargo/registry/src/deep/locked",
                ".cargo/registry/src/deep/project",
                ".rustup/toolchains/stable",
            ] {
                let host = home.join(relative);
                if !host.starts_with(&allowed) {
                    continue;
                }
                let alias = Path::new("/tmp/home").join(relative);
                let effective = plan
                    .mounts
                    .iter()
                    .rev()
                    .find(|m| alias.starts_with(&m.sandbox))
                    .map(|m| m.access);
                assert_eq!(effective, boundary.access(&host), "{host:?}");
            }
            for cache in plan.mounts.iter().filter(|m| m.cache) {
                let mirror = Path::new("/tmp/home").join(allowed.strip_prefix(&home).unwrap());
                assert!(!cache.sandbox.starts_with(&mirror));
                if mirror.starts_with(&cache.sandbox) {
                    let position =
                        |path: &Path| plan.mounts.iter().position(|m| m.sandbox == path).unwrap();
                    assert!(position(&cache.sandbox) < position(&mirror));
                }
            }
        }
    }
    // No host permission for a shell-only alias.
    let b = boundary(&home).with_allowed(LivePaths::new(vec![home.join(".cargo")]), ReadWrite);
    assert_eq!(b.access(Path::new("/tmp/home/.cargo/targets/x")), None);
}

#[test]
fn parent_ro_and_later_rw_only_project_the_allowed_intersection() {
    use PathAccess::{ReadOnly, ReadWrite};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let root = home.join("shared");
    let allowed = root.join("data");
    let child = allowed.join("child");
    fs::create_dir_all(&child).unwrap();
    let mut b = boundary(&home)
        .with_allowed(LivePaths::new(vec![allowed.clone()]), ReadWrite)
        .read_only(&root)
        .read_write(&child);
    b.workspace_root = root.join("project");
    let aliases = aliases(&b);
    assert_eq!(
        aliases
            .iter()
            .map(|(_, p, a)| (p.as_path(), *a))
            .collect::<Vec<_>>(),
        [
            (Path::new("/tmp/home/shared/data"), ReadWrite),
            (Path::new("/tmp/home/shared/data"), ReadOnly),
            (Path::new("/tmp/home/shared/data/child"), ReadWrite),
        ]
    );
    assert_eq!(b.access(&allowed.join("x")), Some(ReadOnly));
    assert_eq!(b.access(&child.join("x")), Some(ReadWrite));
}

#[test]
fn thread_ro_identity_is_rechecked_before_alias_projection() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let allowed = home.join("data");
    let child = allowed.join("locked");
    fs::create_dir_all(&child).unwrap();
    let b = boundary(&home)
        .with_allowed(LivePaths::new(vec![allowed]), PathAccess::ReadWrite)
        .with_thread_read_directory(ThreadReadDirectory::capture(&child).unwrap());
    assert!(
        aliases(&b)
            .iter()
            .any(|(_, _, a)| *a == PathAccess::ReadOnly)
    );
    fs::rename(&child, home.join("old")).unwrap();
    symlink(home.join("old"), &child).unwrap();
    assert!(
        !aliases(&b)
            .iter()
            .any(|(_, _, a)| *a == PathAccess::ReadOnly)
    );
}

#[test]
fn cache_alias_classification_covers_destination_and_canonical_source_relationships() {
    use PathAccess::{ReadOnly, ReadWrite};
    for different_destination in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let cache = home.join(".cargo/registry/src");
        let source = if different_destination {
            home.join("shared/src")
        } else {
            cache.clone()
        };
        fs::create_dir_all(source.join("deep/locked")).unwrap();
        fs::create_dir_all(source.join("deep/writable")).unwrap();
        fs::create_dir_all(source.join("deep/project")).unwrap();
        if different_destination {
            fs::create_dir_all(cache.parent().unwrap()).unwrap();
            symlink(&source, &cache).unwrap();
        }
        for relation in ["same", "child", "ancestor"] {
            let allowed = match relation {
                "same" => source.clone(),
                "child" => source.parent().unwrap().into(),
                _ => source.join("deep"),
            };
            for access in [ReadOnly, ReadWrite] {
                let b = boundary(&home).with_allowed(LivePaths::new(vec![allowed.clone()]), access);
                let plan = b.mount_plan(None, false);
                if different_destination {
                    // The cache is a link: the plan never resolves it, and the wrap refuses it.
                    assert!(
                        !plan
                            .mounts
                            .iter()
                            .any(|m| m.cache && m.host.starts_with(&source)),
                        "relation={relation}, access={access:?}"
                    );
                    continue;
                }
                let cache_at = plan.mounts.iter().position(|m| {
                    m.cache && m.sandbox == Path::new("/tmp/home/.cargo/registry/src")
                });
                assert_eq!(
                    cache_at.is_some(),
                    different_destination || relation == "ancestor",
                    "different={different_destination}, relation={relation}, access={access:?}"
                );
                if let Some(at) = cache_at {
                    let allowed_at = plan
                        .mounts
                        .iter()
                        .position(|m| m.sandbox == allowed)
                        .unwrap();
                    assert!(at < allowed_at);
                }
                let mut constrained = b
                    .clone()
                    .read_only(source.join("deep/locked"))
                    .read_write(source.join("deep/writable"));
                constrained.workspace_root = source.join("deep/project");
                for b in [&constrained, &constrained.clone().read_only(&allowed)] {
                    let plan = b.mount_plan(None, false);
                    for relative in ["deep", "deep/locked", "deep/writable", "deep/project"] {
                        let host = source.join(relative);
                        let paths = [
                            Path::new("/tmp/home").join(host.strip_prefix(&home).unwrap()),
                            Path::new("/tmp/home/.cargo/registry/src").join(relative),
                        ];
                        for path in paths {
                            let effective = plan
                                .mounts
                                .iter()
                                .rev()
                                .find(|m| path.starts_with(&m.sandbox))
                                .map(|m| m.access);
                            assert_eq!(effective, b.access(&host), "{relation}, {path:?}");
                        }
                    }
                }
                let effective = |path: &Path| {
                    plan.mounts
                        .iter()
                        .rev()
                        .find(|m| path.starts_with(&m.sandbox))
                        .map(|m| m.access)
                };
                assert_eq!(
                    effective(Path::new("/tmp/home/.cargo/registry/src/deep")),
                    Some(access)
                );
                assert_eq!(b.access(&source.join("deep")), Some(access));
                if relation == "ancestor" {
                    assert_eq!(
                        effective(Path::new("/tmp/home/.cargo/registry/src/sibling")),
                        Some(ReadOnly)
                    );
                    assert_eq!(b.access(&source.join("sibling")), Some(ReadOnly));
                }
            }
        }
    }
}

#[test]
fn explicit_mirror_identity_survives_custom_cache_and_runtime_projections() {
    use PathAccess::{ReadOnly, ReadWrite};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let custom = home.join("custom");
    let source = custom.join("registry/src");
    let a = home.join(".cargo/registry/src/sub");
    let b = source.join("sub/deep");
    fs::create_dir_all(a.join("deep")).unwrap();
    fs::create_dir_all(a.join("locked")).unwrap();
    fs::create_dir_all(&b).unwrap();
    for broad in [false, true] {
        for action in ["none", "ro", "rw", "workspace"] {
            fs::write(a.join("deep/x"), "A").unwrap();
            fs::write(b.join("x"), "B").unwrap();
            let mut boundary = boundary(&home)
                .cargo_cache(&custom)
                .with_allowed(
                    LivePaths::new(vec![
                        a.clone(),
                        if broad { source.clone() } else { b.clone() },
                    ]),
                    ReadWrite,
                )
                .read_only(a.join("locked"));
            boundary = match action {
                "ro" => boundary.read_only(&source),
                "rw" => boundary.read_only(&source).read_write(&source),
                "workspace" => {
                    boundary.workspace_root = source.clone();
                    boundary
                }
                _ => boundary,
            };
            let plan = boundary.mount_plan(None, false);
            let resolve = |path: &Path| {
                let mount = plan
                    .mounts
                    .iter()
                    .rev()
                    .find(|m| path.starts_with(&m.sandbox))
                    .unwrap();
                (
                    mount.host.join(path.strip_prefix(&mount.sandbox).unwrap()),
                    mount.access,
                )
            };
            let a_alias = Path::new("/tmp/home/.cargo/registry/src/sub/deep/x");
            let b_alias = Path::new("/tmp/home/custom/registry/src/sub/deep/x");
            assert_eq!(
                resolve(a_alias),
                (a.join("deep/x"), ReadWrite),
                "{broad} {action}"
            );
            assert_eq!(resolve(b_alias).0, b.join("x"));
            assert_eq!(Some(resolve(b_alias).1), boundary.access(&b.join("x")));
            assert_eq!(
                resolve(Path::new("/tmp/home/.cargo/registry/src/sub/locked/x")),
                (a.join("locked/x"), ReadOnly)
            );
            assert_eq!(fs::read_to_string(resolve(a_alias).0).unwrap(), "A");
            assert_eq!(fs::read_to_string(resolve(b_alias).0).unwrap(), "B");
            fs::write(resolve(a_alias).0, "updated-A").unwrap();
            assert_eq!(fs::read_to_string(a.join("deep/x")).unwrap(), "updated-A");
            assert_eq!(fs::read_to_string(b.join("x")).unwrap(), "B");
        }
    }
}

// Given: a boundary that declares read-write allowed directories (one of them under HOME, so it
//        is mirrored), a read-write bind, thread and read-only regions, and a scratch
// When: its writes are confined to the scratch, also after the live declaration changed
// Then: every writable mount, host path or alias, is the scratch, and the project root is the
//       last mount and read-only
#[test]
fn scratch_only_writes_leaves_the_scratch_as_the_only_writable_mount() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let scratch = home.join("scratch/r.run");
    let in_home = home.join(".cache/data");
    let outside = temp.path().join("outside");
    let (project, bind) = (home.join("project"), home.join("bind"));
    for dir in [&scratch, &in_home, &outside, &project, &bind] {
        fs::create_dir_all(dir).unwrap();
    }
    let allowed = LivePaths::new(vec![in_home.clone()]);
    let mut boundary = boundary(&home)
        .with_allowed(allowed.clone(), PathAccess::ReadWrite)
        .read_write(&bind)
        .with_scratch(&scratch)
        .scratch_only_writes();
    boundary.workspace_root = project.clone();
    let writable = |boundary: &SandboxBoundary| -> Vec<PathBuf> {
        boundary
            .mount_plan(Some(&scratch), true)
            .mounts
            .iter()
            .filter(|mount| mount.access == PathAccess::ReadWrite)
            .map(|mount| mount.host.clone())
            .collect()
    };
    let only_scratch =
        |mounts: Vec<PathBuf>| !mounts.is_empty() && mounts.iter().all(|host| *host == scratch);
    assert!(only_scratch(writable(&boundary)));
    let plan = boundary.mount_plan(Some(&scratch), true);
    let last = plan.mounts.last().unwrap();
    assert_eq!((&last.host, last.access), (&project, PathAccess::ReadOnly));
    assert!(
        plan.mounts
            .iter()
            .any(|m| m.home_alias && m.host == in_home && m.access == PathAccess::ReadOnly),
        "the HOME alias of the allowed directory stays, read-only"
    );

    allowed.set(vec![outside.clone(), home.join("scratch")]);
    assert!(only_scratch(writable(&boundary)));
    for region in boundary.regions() {
        if region.access.is_none() {
            assert!(boundary.excluded.contains(&region.path));
            continue;
        }
        let expected = if region.path == scratch {
            PathAccess::ReadWrite
        } else {
            PathAccess::ReadOnly
        };
        assert_eq!(region.access, Some(expected), "{}", region.path.display());
    }
    assert_eq!(
        boundary.access(&scratch.join("file")),
        Some(PathAccess::ReadWrite)
    );
    assert_eq!(
        boundary.access(&project.join("file")),
        Some(PathAccess::ReadOnly)
    );
    assert_eq!(boundary.access(&bind.join("file")), None);
}

// Given: a project root that contains the scratch
// When: writes are confined to the scratch
// Then: the last-mounted read-only project root wins for file tools and covers the scratch at
//       its host path; the only writable mounts name the scratch
#[test]
fn scratch_only_writes_makes_a_project_root_containing_the_scratch_win_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().canonicalize().unwrap();
    let scratch = project.join("tmp/r.run");
    fs::create_dir_all(&scratch).unwrap();
    let boundary = SandboxBoundary::new(project.clone())
        .with_scratch(&scratch)
        .scratch_only_writes();
    let plan = boundary.mount_plan(Some(&scratch), false);
    let writable: Vec<_> = plan
        .mounts
        .iter()
        .filter(|mount| mount.access == PathAccess::ReadWrite)
        .map(|mount| mount.host.clone())
        .collect();
    assert!(writable.iter().all(|host| *host == scratch));
    let last = plan.mounts.last().unwrap();
    assert_eq!((&last.host, last.access), (&project, PathAccess::ReadOnly));
    assert_eq!(
        boundary.access(&scratch.join("file")),
        Some(PathAccess::ReadOnly)
    );
}

// Given: a project under HOME inside an allowed directory, and a read-write bind
// When: the project flag is off, and then on
// Then: off plans exactly what no flag plans; on, the project and its HOME alias are read-only,
//       the allowed directory and the bind keep their access, and the project wins where they
//       overlap
#[test]
fn a_read_only_project_changes_only_the_project_mounts() {
    use crate::boundary::LiveFlag;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let parent = home.join("work");
    let project = parent.join("project");
    let bind = home.join("bind");
    for directory in [&project, &bind] {
        fs::create_dir_all(directory).unwrap();
    }
    let mut plain = boundary(&home)
        .with_allowed(LivePaths::new(vec![parent.clone()]), PathAccess::ReadWrite)
        .read_write(&bind);
    plain.workspace_root = project.clone();
    let flag = LiveFlag::new(false);
    let flagged = plain.clone().with_read_only_project(flag.clone());
    assert_eq!(flagged.regions(), plain.regions());
    assert_eq!(aliases(&flagged), aliases(&plain));
    assert!(!flagged.mount_plan(None, false).read_only_project);
    assert!(!flagged.snapshot().read_only_project());

    flag.set(true);
    let plan = flagged.mount_plan(None, false);
    assert!(plan.read_only_project);
    assert!(flagged.snapshot().read_only_project());
    let effective = |sandbox: &Path| {
        plan.mounts
            .iter()
            .rev()
            .find(|mount| sandbox.starts_with(&mount.sandbox))
            .map(|mount| mount.access)
    };
    for read_only in [
        project.join(".git"),
        Path::new("/tmp/home/work/project/.git").to_path_buf(),
    ] {
        assert_eq!(
            effective(&read_only),
            Some(PathAccess::ReadOnly),
            "{read_only:?}"
        );
    }
    for writable in [
        parent.join("other"),
        Path::new("/tmp/home/work/other").to_path_buf(),
        bind.join("file"),
    ] {
        assert_eq!(
            effective(&writable),
            Some(PathAccess::ReadWrite),
            "{writable:?}"
        );
    }
    assert_eq!(
        flagged.access(&project.join("file")),
        Some(PathAccess::ReadOnly)
    );
    assert_eq!(
        flagged.access(&bind.join("file")),
        Some(PathAccess::ReadWrite)
    );
}

// Given: a live flag / When: its value changes, changes back, and is set to itself
// Then: the generation advances only on a change, so a change and back is visible
#[test]
fn a_live_flag_observation_sees_every_change() {
    use crate::boundary::LiveFlag;
    let flag = LiveFlag::new(false);
    let shared = flag.clone();
    let first = flag.observe();
    shared.set(false);
    assert_eq!(flag.observe(), first);
    shared.set(true);
    assert!(flag.get());
    shared.set(false);
    assert!(!flag.get());
    assert_ne!(flag.observe(), first);
}
