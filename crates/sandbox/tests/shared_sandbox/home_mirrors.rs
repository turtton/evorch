use super::*;
use sandbox::ThreadReadDirectory;
use std::path::PathBuf;

fn fixture_home(name: &str) -> Option<PathBuf> {
    const FIXTURE: &str = "EVORCH_SANDBOX_HOME_FIXTURE";
    if std::env::var_os(FIXTURE).is_none() {
        // Only the child receives a fixture HOME. Parallel tests never change
        // the process environment, and no test mounts the user's real HOME.
        let home = tempdir().unwrap();
        platform::assert_one_test_passed(
            &Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    &format!("home_mirrors::{name}"),
                    "--nocapture",
                ])
                .env(FIXTURE, home.path())
                .env("HOME", home.path())
                .env("CARGO_HOME", home.path().join(".cargo"))
                .env("RUSTUP_HOME", home.path().join(".rustup"))
                .output()
                .unwrap(),
        );
        return None;
    }
    Some(
        PathBuf::from(std::env::var_os(FIXTURE).unwrap())
            .canonicalize()
            .unwrap(),
    )
}

#[test]
#[ignore = "needs the platform sandbox backend"]
fn home_mirrors_share_targets_and_enforce_overrides() {
    let Some(home) = fixture_home("home_mirrors_share_targets_and_enforce_overrides") else {
        return;
    };
    let targets = home.join(".cargo/targets");
    let locked = targets.join("locked");
    let deep = home.join(".cargo/registry/src/index/dep");
    let rustup = home.join(".rustup/toolchains/stable");
    for path in [&locked, &deep, &rustup] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(home.join(".cargo/credentials.toml"), "private credential").unwrap();
    fs::write(home.join(".cargo/config.toml"), "private config").unwrap();
    let workspace = workspace();
    let boundary = || SandboxBoundary::new(workspace.path().into());
    let paths = LivePaths::new(vec![targets.clone()]);
    let scratch1 = tempdir().unwrap();
    let scratch2 = tempdir().unwrap();
    let make = |scratch: &Path, access, caches: bool| {
        let mut b = boundary()
            .with_allowed(paths.clone(), access)
            .with_thread_read_directory(ThreadReadDirectory::capture(&locked).unwrap())
            .with_scratch(scratch);
        if !caches {
            b = b.without_tool_caches();
        }
        platform::detect(SandboxConfig::from_boundary(b))
    };
    let first = make(scratch1.path(), PathAccess::ReadWrite, true);
    let second = make(scratch2.path(), PathAccess::ReadWrite, false);
    if let Some(fixed) = CONTRACT.fixed_home {
        success(sh(first.as_ref(), &format!(r#"test "$HOME" = {fixed}"#)));
    }
    success(sh(
        first.as_ref(),
        r#"set -eu
        test "$CARGO_HOME" = "$HOME/.cargo"
        test "$RUSTUP_HOME" = "$HOME/.rustup"
        test ! -e "$CARGO_HOME/credentials.toml"
        test ! -e "$CARGO_HOME/config.toml"
        echo shared > "$CARGO_HOME/targets/sentinel"
    "#,
    ));
    assert_eq!(
        fs::read_to_string(targets.join("sentinel")).unwrap(),
        "shared\n"
    );
    success(sh(
        second.as_ref(),
        r#"test "$(cat "$CARGO_HOME/targets/sentinel")" = shared"#,
    ));
    for scratch in [&scratch1, &scratch2] {
        let private = scratch.path().join("home/.cargo/targets");
        if CONTRACT.home_links {
            assert_eq!(
                private.canonicalize().unwrap(),
                targets.canonicalize().unwrap()
            );
        } else {
            assert!(!private.join("sentinel").exists());
        }
    }
    assert!(
        !sh(
            first.as_ref(),
            r#"echo forbidden > "$CARGO_HOME/targets/locked/x""#
        )
        .status
        .success()
    );
    let readonly = make(scratch2.path(), PathAccess::ReadOnly, false);
    assert!(
        !sh(
            readonly.as_ref(),
            r#"echo forbidden > "$CARGO_HOME/targets/x""#
        )
        .status
        .success()
    );
    let project = targets.join("project");
    fs::create_dir(&project).unwrap();
    let workspace_override = platform::detect(SandboxConfig::from_boundary(
        SandboxBoundary::new(project)
            .without_tool_caches()
            .with_allowed(paths.clone(), PathAccess::ReadOnly),
    ));
    success(sh(
        workspace_override.as_ref(),
        r#"echo project > "$CARGO_HOME/targets/project/sentinel""#,
    ));
    assert!(
        !sh(
            workspace_override.as_ref(),
            r#"echo forbidden > "$CARGO_HOME/targets/outside-project""#
        )
        .status
        .success()
    );
    let rw_override = platform::detect(SandboxConfig::from_boundary(
        boundary()
            .without_tool_caches()
            .with_allowed(paths.clone(), PathAccess::ReadOnly)
            .read_write(&locked),
    ));
    success(sh(
        rw_override.as_ref(),
        r#"echo writable > "$CARGO_HOME/targets/locked/sentinel""#,
    ));
    let network = first.with_network_access().unwrap();
    success(sh(
        network.as_ref(),
        r#"test -f "$CARGO_HOME/targets/sentinel""#,
    ));

    paths.set(vec![deep.clone()]);
    success(sh(
        first.as_ref(),
        r#"echo deep > "$CARGO_HOME/registry/src/index/dep/sentinel""#,
    ));
    assert_eq!(fs::read_to_string(deep.join("sentinel")).unwrap(), "deep\n");
    assert!(
        !sh(
            first.as_ref(),
            r#"echo forbidden > "$CARGO_HOME/registry/src/sibling""#
        )
        .status
        .success()
    );
    success(sh(
        first.as_ref(),
        r#"test ! -f "$CARGO_HOME/targets/sentinel""#,
    ));
    paths.set(vec![home.join(".cargo")]);
    // Seatbelt links the Cargo home in place of the private one only while the scratch has none:
    // earlier wraps of `first` made it a directory holding their links, which the host does not
    // replace, so the wrap fails closed and a fresh scratch takes the link (ADR 0052).
    let fresh = tempdir().unwrap();
    let explicit = if CONTRACT.home_links {
        let refused = first.wrap(shell("true"));
        assert!(
            matches!(refused, Err(sandbox::SandboxError::InvalidSpec { .. })),
            "{refused:?}"
        );
        make(fresh.path(), PathAccess::ReadWrite, true)
    } else {
        first.clone()
    };
    success(sh(
        explicit.as_ref(),
        r#"set -eu
        test "$(cat "$CARGO_HOME/config.toml")" = "private config"
        echo explicit > "$CARGO_HOME/registry/src/sibling"
    "#,
    ));
    paths.set(vec![]);
    success(sh(
        first.as_ref(),
        r#"test ! -e "$CARGO_HOME/credentials.toml" && test ! -e "$CARGO_HOME/config.toml""#,
    ));

    // A deep Rustup mirror must override both RO aliases, also when PID-isolated.
    paths.set(vec![rustup.clone()]);
    let config =
        SandboxConfig::from_boundary(boundary().with_allowed(paths.clone(), PathAccess::ReadWrite));
    let isolated = platform::detect(if CONTRACT.process_isolation {
        config.isolate_processes()
    } else {
        config
    });
    success(sh(
        isolated.as_ref(),
        r#"echo rustup > "$RUSTUP_HOME/toolchains/stable/sentinel""#,
    ));
    assert_eq!(
        fs::read_to_string(rustup.join("sentinel")).unwrap(),
        "rustup\n"
    );

    // A tool cache that is itself a link is not projected by either backend: the
    // cache is reached through the allowed directory it points to, with that
    // directory's access and thread restriction, and the link's alias reaches
    // nothing (ADR 0052).
    let linked = home.join("shared/index");
    let linked_locked = linked.join("deep/locked");
    fs::create_dir_all(&linked_locked).unwrap();
    std::os::unix::fs::symlink(&linked, home.join(".cargo/registry/index")).unwrap();
    for allowed in [linked.clone(), home.join("shared"), linked.join("deep")] {
        paths.set(vec![allowed.clone()]);
        // Seatbelt refuses a HOME mirror where an earlier wrap of the same
        // sandbox created a directory (ADR 0052), so each declaration gets a
        // fresh scratch.
        let linked_scratch = tempdir().unwrap();
        let linked_sandbox = platform::detect(SandboxConfig::from_boundary(
            boundary()
                .with_allowed(paths.clone(), PathAccess::ReadWrite)
                .with_thread_read_directory(ThreadReadDirectory::capture(&linked_locked).unwrap())
                .with_scratch(linked_scratch.path()),
        ));
        success(sh(
            linked_sandbox.as_ref(),
            r#"set -eu
            echo canonical > "$HOME/shared/index/deep/sentinel"
            test "$(cat "$HOME/shared/index/deep/sentinel")" = canonical
            if cat "$CARGO_HOME/registry/index/deep/sentinel" 2>/dev/null; then exit 1; fi
            echo cache > "$CARGO_HOME/registry/index/deep/sentinel" 2>/dev/null || true
            test "$(cat "$HOME/shared/index/deep/sentinel")" = canonical
        "#,
        ));
        assert_eq!(
            fs::read_to_string(linked.join("deep/sentinel")).unwrap(),
            "canonical\n"
        );
        assert!(
            !sh(
                linked_sandbox.as_ref(),
                r#"echo forbidden > "$HOME/shared/index/deep/locked/x""#
            )
            .status
            .success()
        );
        if allowed == linked.join("deep") {
            sh(
                linked_sandbox.as_ref(),
                r#"echo forbidden > "$HOME/shared/index/sibling""#,
            );
            assert!(!linked.join("sibling").exists());
        }
    }

    paths.set(vec![home.join(".cache/tool/data")]);
    fs::create_dir_all(home.join(".cache/tool/data")).unwrap();
    success(sh(
        second.as_ref(),
        r#"echo deep > "$HOME/.cache/tool/data/sentinel""#,
    ));
    assert_eq!(
        fs::read_to_string(home.join(".cache/tool/data/sentinel")).unwrap(),
        "deep\n"
    );
    // A sandbox-created symlink or file must not redirect parent preparation.
    for collision in ["symlink", "file"] {
        let scratch = tempdir().unwrap();
        let sandbox = make(scratch.path(), PathAccess::ReadWrite, false);
        let conflict = scratch.path().join("home/.cache");
        if collision == "symlink" {
            std::os::unix::fs::symlink(&home, conflict).unwrap();
        } else {
            fs::write(conflict, "").unwrap();
        }
        assert!(
            sandbox
                .wrap(CommandSpec {
                    program: "true".into(),
                    args: vec![],
                    cwd: None,
                    extra_env: vec![],
                })
                .is_err()
        );
        assert!(!home.join("tool").exists());
    }
}

#[test]
#[ignore = "needs the platform sandbox backend and EVORCH_TEST_CARGO_FORK / EVORCH_TEST_RUSTC store binaries"]
fn cargo_fork_reuses_one_pool_from_two_private_homes() {
    let Some(home) = fixture_home("cargo_fork_reuses_one_pool_from_two_private_homes") else {
        return;
    };
    let cargo = std::env::var("EVORCH_TEST_CARGO_FORK").expect("fork cargo store path");
    let rustc = std::env::var("EVORCH_TEST_RUSTC").expect("rustc store path");
    let workspace = workspace();
    fs::create_dir(workspace.path().join("src")).unwrap();
    fs::write(
        workspace.path().join("Cargo.toml"),
        "[package]\nname = 'home_pool_probe'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        workspace.path().join("src/lib.rs"),
        "pub fn probe() -> u8 { 42 }\n",
    )
    .unwrap();
    let targets = home.join(".cargo/targets");
    fs::create_dir_all(&targets).unwrap();
    let scratch1 = tempdir().unwrap();
    let scratch2 = tempdir().unwrap();
    let build = |scratch: &Path| {
        let boundary = SandboxBoundary::new(workspace.path().into())
            .without_tool_caches()
            .with_allowed(LivePaths::new(vec![targets.clone()]), PathAccess::ReadWrite)
            .with_scratch(scratch);
        let sandbox = platform::detect(SandboxConfig::from_boundary(boundary));
        let output = run(sandbox
            .wrap(CommandSpec {
                program: cargo.clone(),
                args: vec!["build".into(), "--offline".into(), "--verbose".into()],
                cwd: None,
                extra_env: vec![
                    ("RUSTC".into(), rustc.clone()),
                    ("RUSTC_WRAPPER".into(), "".into()),
                    ("CARGO_FORK_AUTO_UPDATE".into(), "0".into()),
                ],
            })
            .unwrap());
        let diagnostics = String::from_utf8_lossy(&output.stderr).into_owned();
        success(output);
        assert_eq!(
            fs::read_dir(scratch.join("home/.cargo/targets"))
                .unwrap()
                .count(),
            0
        );
        diagnostics
    };
    build(scratch1.path());
    let before = pool_artifacts(&targets);
    assert!(
        !before.is_empty(),
        "fork must write intermediate artifacts in shared targets"
    );
    let second = build(scratch2.path());
    assert!(
        second
            .lines()
            .any(|line| line.trim_start().starts_with("Fresh home_pool_probe ")),
        "{second}"
    );
    assert_eq!(pool_artifacts(&targets), before);
}

fn pool_artifacts(root: &Path) -> Vec<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else if entry
                .file_name()
                .to_string_lossy()
                .contains("home_pool_probe")
                && entry
                    .path()
                    .extension()
                    .is_some_and(|e| e == "rlib" || e == "rmeta")
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    files
}

#[test]
#[ignore = "needs the platform sandbox backend"]
fn explicit_mirrors_win_over_custom_cache_aliases() {
    let Some(home) = fixture_home("explicit_mirrors_win_over_custom_cache_aliases") else {
        return;
    };
    let workspace = workspace();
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
            let mut boundary = SandboxBoundary::new(workspace.path().into())
                .cargo_cache(&custom)
                .with_allowed(
                    LivePaths::new(vec![
                        a.clone(),
                        if broad { source.clone() } else { b.clone() },
                    ]),
                    PathAccess::ReadWrite,
                )
                .with_thread_read_directory(
                    ThreadReadDirectory::capture(&a.join("locked")).unwrap(),
                );
            boundary = match action {
                "ro" => boundary.read_only(&source),
                "rw" => boundary.read_only(&source).read_write(&source),
                "workspace" => SandboxBoundary::new(source.clone())
                    .cargo_cache(&custom)
                    .with_allowed(
                        LivePaths::new(vec![
                            a.clone(),
                            if broad { source.clone() } else { b.clone() },
                        ]),
                        PathAccess::ReadWrite,
                    )
                    .with_thread_read_directory(
                        ThreadReadDirectory::capture(&a.join("locked")).unwrap(),
                    ),
                _ => boundary,
            };
            let sandbox = platform::detect(SandboxConfig::from_boundary(boundary));
            if !CONTRACT.subtree_overlays {
                let refused = sandbox.wrap(shell("true"));
                assert!(
                    matches!(refused, Err(sandbox::SandboxError::InvalidSpec { .. })),
                    "{broad} {action}: {refused:?}"
                );
                continue;
            }
            success(sh(
                sandbox.as_ref(),
                r#"set -eu
                test "$(cat "$CARGO_HOME/registry/src/sub/deep/x")" = A
                test "$(cat "$HOME/custom/registry/src/sub/deep/x")" = B
                echo updated-A > "$CARGO_HOME/registry/src/sub/deep/x"
            "#,
            ));
            assert_eq!(fs::read_to_string(a.join("deep/x")).unwrap(), "updated-A\n");
            assert_eq!(fs::read_to_string(b.join("x")).unwrap(), "B");
            assert!(
                !sh(
                    sandbox.as_ref(),
                    r#"echo forbidden > "$CARGO_HOME/registry/src/sub/locked/x""#
                )
                .status
                .success()
            );
            let output = sh(
                sandbox.as_ref(),
                r#"echo updated-B > "$HOME/custom/registry/src/sub/deep/x""#,
            );
            assert_eq!(
                output.status.success(),
                action != "ro",
                "{broad} {action}: {output:?}"
            );
            if action != "ro" {
                assert_eq!(fs::read_to_string(b.join("x")).unwrap(), "updated-B\n");
            }
            assert_eq!(fs::read_to_string(a.join("deep/x")).unwrap(), "updated-A\n");
        }
    }
}

// Given: a boundary shaped like a Planner's (project root with `.git`, allowed directories
//        both under HOME, so aliased as `$HOME/...`, and outside it, a shared Cargo cache and a
//        scratch), with its writes confined to the scratch and processes isolated
// When: real commands create, run, modify and delete files, also after the live declaration
//       gained a directory
// Then: everything in the scratch (at `$TMPDIR` and `/tmp`) works, including running a program
//       written there; every other path is readable and unchanged on the host
// Linux-only: the Planner's confinement needs process isolation, which Seatbelt cannot give, so
// the role is unavailable on macOS (ADR 0052, gap 2).
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs the platform sandbox backend"]
fn scratch_only_writes_confines_every_write_to_the_scratch() {
    let Some(home) = fixture_home("scratch_only_writes_confines_every_write_to_the_scratch") else {
        return;
    };
    let in_home = home.join(".cache/tool/data");
    let targets = home.join(".cargo/targets");
    let outside_dir = tempdir().unwrap();
    let outside = outside_dir.path().canonicalize().unwrap();
    let later_dir = tempdir().unwrap();
    let later = later_dir.path().canonicalize().unwrap();
    for dir in [&in_home, &targets] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("seed"), "seed\n").unwrap();
    }
    fs::write(outside.join("seed"), "seed\n").unwrap();
    fs::write(later.join("seed"), "seed\n").unwrap();
    let workspace = workspace();
    fs::create_dir(workspace.path().join(".git")).unwrap();
    fs::write(workspace.path().join(".git/HEAD"), "ref: main\n").unwrap();
    fs::write(workspace.path().join("tracked.txt"), "tracked\n").unwrap();
    let scratch = tempdir().unwrap();
    let paths = LivePaths::new(vec![in_home.clone(), targets.clone(), outside.clone()]);
    let sandbox = platform::detect(
        SandboxConfig::from_boundary(
            SandboxBoundary::new(workspace.path().into())
                .with_allowed(paths.clone(), PathAccess::ReadOnly)
                .with_scratch(scratch.path())
                .scratch_only_writes(),
        )
        .isolate_processes(),
    );
    let project = workspace.path().display();
    success(sh(
        sandbox.as_ref(),
        &format!(
            r#"set -eu
            test "$(cat '{project}/tracked.txt')" = tracked
            test "$(cat '{project}/.git/HEAD')" = "ref: main"
            for dir in "$HOME/.cache/tool/data" '{}' '{}' "$CARGO_HOME/targets"; do
              test "$(cat "$dir/seed")" = seed
            done
            echo made > "$TMPDIR/note"
            echo viaTmp > /tmp/other
            test "$(cat "$TMPDIR/other")" = viaTmp
            printf '#!/bin/sh\necho ran-from-scratch\n' > "$TMPDIR/prog"
            chmod +x "$TMPDIR/prog"
            test "$("$TMPDIR/prog")" = ran-from-scratch
            echo modified >> "$TMPDIR/note"
            rm "$TMPDIR/other"
            "#,
            outside.display(),
            targets.display(),
        ),
    ));
    assert_eq!(
        fs::read_to_string(scratch.path().join("note")).unwrap(),
        "made\nmodified\n"
    );
    assert!(!scratch.path().join("other").exists());

    let snapshot = || {
        [
            workspace.path().join("tracked.txt"),
            workspace.path().join(".git/HEAD"),
            in_home.join("seed"),
            targets.join("seed"),
            outside.join("seed"),
        ]
        .map(|path| fs::read_to_string(path).unwrap())
    };
    let before = snapshot();
    let refused = |script: String| {
        let output = sh(sandbox.as_ref(), &script);
        assert!(!output.status.success(), "{script}: {output:?}");
    };
    for target in [
        format!("'{project}/new.txt'"),
        format!("'{project}/tracked.txt'"),
        format!("'{project}/.git/new'"),
        format!("'{project}/.git/HEAD'"),
        format!("'{}/new'", outside.display()),
        format!("'{}/seed'", outside.display()),
        format!("'{}/new'", in_home.display()),
        format!("'{}/new'", targets.display()),
        "\"$HOME/.cache/tool/data/new\"".to_owned(),
        "\"$CARGO_HOME/targets/new\"".to_owned(),
        "\"$CARGO_HOME/registry/src/new\"".to_owned(),
    ] {
        refused(format!("echo forbidden > {target}"));
    }
    refused(format!("rm '{project}/tracked.txt'"));
    refused(format!("mv '{project}/tracked.txt' '{project}/moved.txt'"));
    refused(format!("mkdir '{project}/dir'"));
    assert_eq!(snapshot(), before);
    assert!(!workspace.path().join("new.txt").exists());
    assert!(!workspace.path().join(".git/new").exists());
    assert!(!workspace.path().join("moved.txt").exists());

    // The next command sees a directory declared after the sandbox was built, read-only.
    paths.set(vec![later.clone()]);
    success(sh(
        sandbox.as_ref(),
        &format!("test \"$(cat '{}/seed')\" = seed", later.display()),
    ));
    refused(format!("echo forbidden > '{}/new'", later.display()));
    refused(format!("echo forbidden > '{}/seed'", later.display()));
    assert_eq!(fs::read_to_string(later.join("seed")).unwrap(), "seed\n");
    assert!(!later.join("new").exists());
}

// Given: a project that is not approved, under HOME inside a writable allowed directory
// When: real commands write through its host path, its HOME alias, its `.git` and elsewhere,
//       and then again after it is approved
// Then: every spelling of the project is read-only, the scratch and the rest of the allowed
//       directory stay writable, no host process is visible, and approval reaches the next wrap
// Linux-only: hiding host processes needs bubblewrap.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs the platform sandbox backend"]
fn an_unapproved_project_is_read_only_through_every_spelling() {
    let Some(home) = fixture_home("an_unapproved_project_is_read_only_through_every_spelling")
    else {
        return;
    };
    let parent = home.join("work");
    let project = parent.join("project");
    fs::create_dir_all(project.join(".git")).unwrap();
    fs::write(project.join("tracked.txt"), "tracked\n").unwrap();
    fs::write(project.join(".git/HEAD"), "ref: main\n").unwrap();
    let scratch = tempdir().unwrap();
    let flag = sandbox::LiveFlag::new(true);
    let sandbox = platform::detect(SandboxConfig::from_boundary(
        SandboxBoundary::new(project.clone())
            .with_allowed(LivePaths::new(vec![parent.clone()]), PathAccess::ReadWrite)
            .with_scratch(scratch.path())
            .with_read_only_project(flag.clone()),
    ));
    let host_pid = std::process::id();
    let root = project.display();
    for target in [
        format!("'{root}/new'"),
        format!("'{root}/tracked.txt'"),
        format!("'{root}/.git/HEAD'"),
        "\"$HOME/work/project/new\"".to_owned(),
        "\"$HOME/work/project/.git/new\"".to_owned(),
    ] {
        let output = sh(sandbox.as_ref(), &format!("echo forbidden > {target}"));
        assert!(!output.status.success(), "{target}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Read-only file system"),
            "{target}: {output:?}"
        );
    }
    assert_eq!(
        fs::read_to_string(project.join("tracked.txt")).unwrap(),
        "tracked\n"
    );
    assert!(!project.join("new").exists());
    success(sh(
        sandbox.as_ref(),
        &format!(
            "set -eu
             test ! -e /proc/{host_pid}/root
             echo ok > \"$TMPDIR/written\"
             echo ok > '{}/beside'
             echo ok > \"$HOME/work/beside-alias\"",
            parent.display()
        ),
    ));

    flag.set(false);
    success(sh(
        sandbox.as_ref(),
        &format!("echo ok > '{root}/new' && echo ok > \"$HOME/work/project/.git/new\""),
    ));
    assert_eq!(fs::read_to_string(project.join("new")).unwrap(), "ok\n");
}
