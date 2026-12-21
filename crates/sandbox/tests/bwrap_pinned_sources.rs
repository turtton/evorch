//! A writable bind whose source the plan resolved is pinned by descriptor (`--bind-fd`), so a
//! source swapped for a link, or renamed away, after the command was wrapped cannot redirect it.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sandbox::owned::OwnedSession;
use sandbox::{
    BwrapSandbox, CommandSpec, LivePaths, PathAccess, Sandbox, SandboxBoundary, SandboxConfig,
    WrappedCommand,
};

const FIXTURE: &str = "EVORCH_BWRAP_PINNED_FIXTURE";

/// In the test process: runs the test `name` again in a child whose HOME and CARGO_HOME are a
/// fixture, and returns `None`. In that child: returns the fixture root. Only the child gets the
/// fixture HOME; the test process keeps its environment.
fn fixture_root(name: &str) -> Option<PathBuf> {
    if let Some(root) = std::env::var_os(FIXTURE) {
        return Some(PathBuf::from(root));
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(FIXTURE, &root)
        .env("HOME", &home)
        .env("CARGO_HOME", home.join("shared/cargo"))
        .env("RUSTUP_HOME", home.join(".rustup"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{output:?}"
    );
    None
}

/// Wraps `script` for `boundary`, with the sandbox that owns the scratch the command binds, or
/// `None` when bubblewrap is unavailable here. A bubblewrap that cannot bind descriptors refuses
/// this wrap as unavailable. With `EVORCH_REQUIRE_BWRAP` set, unavailable fails the test.
fn wrap(boundary: SandboxBoundary, script: &str) -> Option<(WrappedCommand, BwrapSandbox)> {
    let spec = CommandSpec {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        extra_env: Vec::new(),
    };
    match BwrapSandbox::detect(SandboxConfig::from_boundary(boundary))
        .and_then(|sandbox| Ok((sandbox.wrap(spec)?, sandbox)))
    {
        Ok(wrapped) => Some(wrapped),
        Err(error @ sandbox::SandboxError::Unavailable { .. }) => {
            assert!(
                std::env::var_os("EVORCH_REQUIRE_BWRAP").is_none(),
                "EVORCH_REQUIRE_BWRAP: {error}"
            );
            eprintln!("SKIP: bwrap unavailable: {error}");
            None
        }
        Err(error) => panic!("{error}"),
    }
}

fn run(wrapped: &WrappedCommand) -> Output {
    OwnedSession::spawn(&mut wrapped.to_owned_command())
        .unwrap()
        .output(None)
        .unwrap()
}

// Given: a Cargo cache inside a writable allowed HOME subtree, wrapped while its source was a
// directory / When: the source is swapped for a link to a directory outside before the command
// runs / Then: the write through the cache lands in the original source, not outside.
#[test]
fn a_cache_source_swapped_after_wrapping_still_binds_the_original() {
    let Some(root) = fixture_root("a_cache_source_swapped_after_wrapping_still_binds_the_original")
    else {
        return;
    };
    let shared = root.join("home/shared");
    let source = shared.join("cargo/registry/src");
    let outside = root.join("outside");
    let project = root.join("project");
    for dir in [&source, &outside, &project] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let boundary = SandboxBoundary::new(project)
        .with_allowed(LivePaths::new(vec![shared]), PathAccess::ReadWrite);
    let Some((wrapped, _sandbox)) = wrap(
        boundary,
        "echo pinned > /tmp/home/.cargo/registry/src/written",
    ) else {
        return;
    };
    assert!(!wrapped.fds.0.is_empty(), "{:?}", wrapped.args);

    let moved = root.join("moved");
    std::fs::rename(&source, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &source).unwrap();

    let output = run(&wrapped);
    assert!(output.status.success(), "{output:?}");
    assert!(!outside.join("written").exists());
    assert_eq!(
        std::fs::read_to_string(Path::new(&moved).join("written")).unwrap(),
        "pinned\n"
    );
}

// Given: a writable Cargo cache with a read-only child region, wrapped while both were in place /
// When: the cache source is renamed out of the allowed subtree and replaced by an empty directory
// before the command runs / Then: the command still writes beside the child in the original
// source, but cannot write into the child, which stays read-only. The child is also bound, from
// the original, at its declared path, so the replacement gets at most an empty mount point there.
#[test]
fn a_read_only_child_stays_read_only_after_its_writable_parent_is_renamed_away() {
    let Some(root) =
        fixture_root("a_read_only_child_stays_read_only_after_its_writable_parent_is_renamed_away")
    else {
        return;
    };
    let shared = root.join("home/shared");
    let source = shared.join("cargo/registry/src");
    let locked = source.join("locked");
    let project = root.join("project");
    for dir in [&locked, &project] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let boundary = SandboxBoundary::new(project)
        .with_allowed(LivePaths::new(vec![shared]), PathAccess::ReadWrite)
        .read_only(&locked);
    let Some((wrapped, _sandbox)) = wrap(
        boundary,
        "echo beside > /tmp/home/.cargo/registry/src/beside; \
         if echo inside > /tmp/home/.cargo/registry/src/locked/inside; then exit 9; fi",
    ) else {
        return;
    };

    let moved = root.join("moved");
    std::fs::rename(&source, &moved).unwrap();
    std::fs::create_dir(&source).unwrap();

    let output = run(&wrapped);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(moved.join("beside")).unwrap(),
        "beside\n"
    );
    assert!(!moved.join("locked/inside").exists());
    assert!(!source.join("locked/inside").exists());
}

// Given: a Cargo cache inside a writable allowed HOME subtree, wrapped and run once / When: the
// cache is replaced by a link to a directory outside, as a sandboxed command could do, and a fresh
// sandbox is wrapped from the same configuration / Then: that wrap leaves the cache out instead of
// following the link: nothing it binds is the outside directory, and a write at the cache's place
// does not reach it.
#[test]
fn a_cache_replaced_by_a_link_is_not_followed_by_the_next_fresh_wrap() {
    let Some(root) =
        fixture_root("a_cache_replaced_by_a_link_is_not_followed_by_the_next_fresh_wrap")
    else {
        return;
    };
    let shared = root.join("home/shared");
    let source = shared.join("cargo/registry/src");
    let outside = root.join("outside");
    let project = root.join("project");
    for dir in [&source, &outside, &project] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let boundary = || {
        SandboxBoundary::new(project.clone())
            .with_allowed(LivePaths::new(vec![shared.clone()]), PathAccess::ReadWrite)
    };
    let script =
        "mkdir -p /tmp/home/.cargo/registry/src && echo x > /tmp/home/.cargo/registry/src/written";
    let Some((wrapped, _sandbox)) = wrap(boundary(), script) else {
        return;
    };
    let output = run(&wrapped);
    assert!(output.status.success(), "{output:?}");
    assert!(
        source.join("written").exists(),
        "the first wrap shares the cache"
    );
    std::fs::remove_file(source.join("written")).unwrap();

    std::fs::remove_dir(&source).unwrap();
    std::os::unix::fs::symlink(&outside, &source).unwrap();

    let Some((fresh, _sandbox)) = wrap(boundary(), script) else {
        return;
    };
    let real_outside = outside.canonicalize().unwrap();
    for fd in &fresh.fds.0 {
        use std::os::fd::AsRawFd;
        let named = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
        assert!(!named.starts_with(&real_outside), "{named:?} is bound");
    }
    let output = run(&fresh);
    assert!(output.status.success(), "{output:?}");
    assert!(!outside.join("written").exists());
}

// Given: the supported configuration where CARGO_HOME lies in a writable allowed HOME subtree,
// wrapped once / When: the command in that sandbox replaces the tool home with a link to an
// outside directory holding cache-named directories, and a new boundary is constructed and
// wrapped / Then: the tool home keeps the resolution and identity this process took first, so
// nothing from the outside directory is mounted.
#[test]
fn a_tool_home_replaced_from_inside_the_sandbox_is_not_followed_by_a_new_boundary() {
    let Some(root) = fixture_root(
        "a_tool_home_replaced_from_inside_the_sandbox_is_not_followed_by_a_new_boundary",
    ) else {
        return;
    };
    let shared = root.join("home/shared");
    let cargo = shared.join("cargo");
    let outside = root.join("outside");
    let project = root.join("project");
    for dir in [&cargo.join("registry/src"), &project] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for cache in [
        "registry/src",
        "registry/index",
        "git/checkouts",
        "git/db",
        "bin",
    ] {
        let dir = outside.join(cache);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker"), "outside\n").unwrap();
    }
    let boundary = || {
        SandboxBoundary::new(project.clone())
            .with_allowed(LivePaths::new(vec![shared.clone()]), PathAccess::ReadWrite)
    };
    let replace = format!(
        "/bin/mv {cargo} {cargo}.old && /bin/ln -s {outside} {cargo}",
        cargo = cargo.display(),
        outside = outside.display()
    );
    let Some((wrapped, _sandbox)) = wrap(boundary(), &replace) else {
        return;
    };
    let output = run(&wrapped);
    assert!(output.status.success(), "{output:?}");
    assert!(std::fs::symlink_metadata(&cargo).unwrap().is_symlink());

    let Some((fresh, _sandbox)) = wrap(boundary(), "true") else {
        return;
    };
    let real_outside = outside.canonicalize().unwrap();
    for fd in &fresh.fds.0 {
        use std::os::fd::AsRawFd;
        let named = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
        assert!(!named.starts_with(&real_outside), "{named:?} is bound");
    }
    let output = run(&fresh);
    assert!(output.status.success(), "{output:?}");
}
