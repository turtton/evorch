//! A writable bind whose source the plan resolved is pinned by descriptor (`--bind-fd`), so a
//! source swapped for a link after the command was wrapped cannot redirect it.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::Command;

use sandbox::owned::OwnedSession;
use sandbox::{
    BwrapSandbox, CommandSpec, LivePaths, PathAccess, Sandbox, SandboxBoundary, SandboxConfig,
};

const FIXTURE: &str = "EVORCH_BWRAP_PINNED_FIXTURE";

// Given: a Cargo cache inside a writable allowed HOME subtree, wrapped while its source was a
// directory / When: the source is swapped for a link to a directory outside before the command
// runs / Then: the write through the cache lands in the original source, not outside.
#[test]
fn a_cache_source_swapped_after_wrapping_still_binds_the_original() {
    let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        // Only the child gets a fixture HOME; the test process keeps its environment.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_cache_source_swapped_after_wrapping_still_binds_the_original",
                "--nocapture",
            ])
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
    let spec = CommandSpec {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            "echo pinned > /tmp/home/.cargo/registry/src/written".into(),
        ],
        cwd: None,
        extra_env: Vec::new(),
    };
    // A bubblewrap that cannot bind descriptors refuses this wrap as unavailable. The sandbox
    // owns the scratch the command binds, so it lives until the command has run.
    let wrapped = BwrapSandbox::detect(SandboxConfig::from_boundary(boundary))
        .and_then(|sandbox| Ok((sandbox.wrap(spec)?, sandbox)));
    let (wrapped, _sandbox) = match wrapped {
        Ok(wrapped) => wrapped,
        Err(error @ sandbox::SandboxError::Unavailable { .. }) => {
            assert!(
                std::env::var_os("EVORCH_REQUIRE_BWRAP").is_none(),
                "EVORCH_REQUIRE_BWRAP: {error}"
            );
            eprintln!("SKIP: bwrap unavailable: {error}");
            return;
        }
        Err(error) => panic!("{error}"),
    };
    assert!(!wrapped.fds.0.is_empty(), "{:?}", wrapped.args);

    let moved = root.join("moved");
    std::fs::rename(&source, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &source).unwrap();

    let output = OwnedSession::spawn(&mut wrapped.to_owned_command())
        .unwrap()
        .output(None)
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!outside.join("written").exists());
    assert_eq!(
        std::fs::read_to_string(Path::new(&moved).join("written")).unwrap(),
        "pinned\n"
    );
}
