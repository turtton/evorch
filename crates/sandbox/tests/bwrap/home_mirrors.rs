use super::*;
use sandbox::ThreadReadDirectory;
use std::path::PathBuf;

fn success(output: Output) {
    assert!(output.status.success(), "{output:?}");
}

fn fixture_home(name: &str) -> Option<PathBuf> {
    const FIXTURE: &str = "EVORCH_BWRAP_HOME_FIXTURE";
    if std::env::var_os(FIXTURE).is_none() {
        // Only the child receives a fixture HOME. Parallel tests never change
        // the process environment, and no test mounts the user's real HOME.
        let home = tempdir().unwrap();
        success(
            Command::new(std::env::current_exe().unwrap())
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
#[ignore = "requires working bwrap namespaces"]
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
        BwrapSandbox::detect(SandboxConfig::from_boundary(b)).unwrap()
    };
    let first = make(scratch1.path(), PathAccess::ReadWrite, true);
    let second = make(scratch2.path(), PathAccess::ReadWrite, false);
    success(sh(
        &first,
        r#"set -eu
        test "$HOME" = /tmp/home
        test "$CARGO_HOME" = /tmp/home/.cargo
        test "$RUSTUP_HOME" = /tmp/home/.rustup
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
        &second,
        r#"test "$(cat "$CARGO_HOME/targets/sentinel")" = shared"#,
    ));
    assert!(
        !scratch1
            .path()
            .join("home/.cargo/targets/sentinel")
            .exists()
    );
    assert!(
        !scratch2
            .path()
            .join("home/.cargo/targets/sentinel")
            .exists()
    );
    assert!(
        !sh(&first, r#"echo forbidden > "$CARGO_HOME/targets/locked/x""#)
            .status
            .success()
    );
    let readonly = make(scratch2.path(), PathAccess::ReadOnly, false);
    assert!(
        !sh(&readonly, r#"echo forbidden > "$CARGO_HOME/targets/x""#)
            .status
            .success()
    );
    let project = targets.join("project");
    fs::create_dir(&project).unwrap();
    let workspace_override = BwrapSandbox::detect(SandboxConfig::from_boundary(
        SandboxBoundary::new(project)
            .without_tool_caches()
            .with_allowed(paths.clone(), PathAccess::ReadOnly),
    ))
    .unwrap();
    success(sh(
        &workspace_override,
        r#"echo project > "$CARGO_HOME/targets/project/sentinel""#,
    ));
    assert!(
        !sh(
            &workspace_override,
            r#"echo forbidden > "$CARGO_HOME/targets/outside-project""#
        )
        .status
        .success()
    );
    let rw_override = BwrapSandbox::detect(SandboxConfig::from_boundary(
        boundary()
            .without_tool_caches()
            .with_allowed(paths.clone(), PathAccess::ReadOnly)
            .read_write(&locked),
    ))
    .unwrap();
    success(sh(
        &rw_override,
        r#"echo writable > "$CARGO_HOME/targets/locked/sentinel""#,
    ));
    let network = first.with_network_access().unwrap();
    success(run(network
        .wrap(CommandSpec {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "test -f \"$CARGO_HOME/targets/sentinel\"".into(),
            ],
            cwd: None,
            extra_env: vec![],
        })
        .unwrap()));

    paths.set(vec![deep.clone()]);
    success(sh(
        &first,
        r#"echo deep > "$CARGO_HOME/registry/src/index/dep/sentinel""#,
    ));
    assert_eq!(fs::read_to_string(deep.join("sentinel")).unwrap(), "deep\n");
    assert!(
        !sh(
            &first,
            r#"echo forbidden > "$CARGO_HOME/registry/src/sibling""#
        )
        .status
        .success()
    );
    success(sh(&first, r#"test ! -f "$CARGO_HOME/targets/sentinel""#));
    paths.set(vec![home.join(".cargo")]);
    success(sh(
        &first,
        r#"set -eu
        test "$(cat "$CARGO_HOME/config.toml")" = "private config"
        echo explicit > "$CARGO_HOME/registry/src/sibling"
    "#,
    ));
    paths.set(vec![]);
    success(sh(
        &first,
        r#"test ! -e "$CARGO_HOME/credentials.toml" && test ! -e "$CARGO_HOME/config.toml""#,
    ));

    // A deep Rustup mirror must override both RO aliases when PID-isolated.
    paths.set(vec![rustup.clone()]);
    let isolated = BwrapSandbox::detect(
        SandboxConfig::from_boundary(boundary().with_allowed(paths.clone(), PathAccess::ReadWrite))
            .isolate_processes(),
    )
    .unwrap();
    success(sh(
        &isolated,
        r#"echo rustup > "$RUSTUP_HOME/toolchains/stable/sentinel""#,
    ));
    assert_eq!(
        fs::read_to_string(rustup.join("sentinel")).unwrap(),
        "rustup\n"
    );

    // A symlinked cache keeps Cargo's different alias, with the same access
    // and thread restriction as the canonical HOME mirror and original path.
    let linked = home.join("shared/index");
    let linked_locked = linked.join("deep/locked");
    fs::create_dir_all(&linked_locked).unwrap();
    std::os::unix::fs::symlink(&linked, home.join(".cargo/registry/index")).unwrap();
    let linked_sandbox = BwrapSandbox::detect(SandboxConfig::from_boundary(
        boundary()
            .with_allowed(paths.clone(), PathAccess::ReadWrite)
            .with_thread_read_directory(ThreadReadDirectory::capture(&linked_locked).unwrap()),
    ))
    .unwrap();
    for allowed in [linked.clone(), home.join("shared"), linked.join("deep")] {
        paths.set(vec![allowed.clone()]);
        success(sh(
            &linked_sandbox,
            r#"set -eu
            echo canonical > "$HOME/shared/index/deep/sentinel"
            test "$(cat "$CARGO_HOME/registry/index/deep/sentinel")" = canonical
            echo cache > "$CARGO_HOME/registry/index/deep/sentinel"
            test "$(cat "$HOME/shared/index/deep/sentinel")" = cache
        "#,
        ));
        for alias in ["$HOME/shared/index", "$CARGO_HOME/registry/index"] {
            assert!(
                !sh(
                    &linked_sandbox,
                    &format!("echo forbidden > \"{alias}/deep/locked/x\"")
                )
                .status
                .success()
            );
        }
        if allowed == linked.join("deep") {
            assert!(
                !sh(
                    &linked_sandbox,
                    r#"echo forbidden > "$CARGO_HOME/registry/index/sibling""#
                )
                .status
                .success()
            );
        }
    }

    paths.set(vec![home.join(".cache/tool/data")]);
    fs::create_dir_all(home.join(".cache/tool/data")).unwrap();
    success(sh(
        &second,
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
#[ignore = "requires bwrap and EVORCH_TEST_CARGO_FORK / EVORCH_TEST_RUSTC store binaries"]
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
        let sandbox = BwrapSandbox::detect(SandboxConfig::from_boundary(boundary)).unwrap();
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
#[ignore = "requires working bwrap namespaces"]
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
            let sandbox = BwrapSandbox::detect(SandboxConfig::from_boundary(boundary)).unwrap();
            success(sh(
                &sandbox,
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
                    &sandbox,
                    r#"echo forbidden > "$CARGO_HOME/registry/src/sub/locked/x""#
                )
                .status
                .success()
            );
            let output = sh(
                &sandbox,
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
#[test]
#[ignore = "requires working bwrap namespaces"]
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
    let sandbox = BwrapSandbox::detect(
        SandboxConfig::from_boundary(
            SandboxBoundary::new(workspace.path().into())
                .with_allowed(paths.clone(), PathAccess::ReadOnly)
                .with_scratch(scratch.path())
                .scratch_only_writes(),
        )
        .isolate_processes(),
    )
    .expect("bwrap 実行環境が必要です");
    let project = workspace.path().display();
    success(sh(
        &sandbox,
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
        let output = sh(&sandbox, &script);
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
        &sandbox,
        &format!("test \"$(cat '{}/seed')\" = seed", later.display()),
    ));
    refused(format!("echo forbidden > '{}/new'", later.display()));
    refused(format!("echo forbidden > '{}/seed'", later.display()));
    assert_eq!(fs::read_to_string(later.join("seed")).unwrap(), "seed\n");
    assert!(!later.join("new").exists());
}
