//! The platform harness of the shared sandbox suites (ADR 0052, step 8b).
//!
//! The real-process suites build their sandbox here, so one test runs against
//! bubblewrap on Linux and against Seatbelt on macOS. Where the backends differ
//! on purpose, the tests read the expectation from [`Contract`], which is written
//! here and never asked of the backend under test. A backend that is unavailable
//! fails the test instead of skipping it: these suites run only where their
//! backend must work (`--run-ignored`).
#![allow(dead_code)]

use std::{path::Path, sync::Arc};

use sandbox::{Sandbox, SandboxConfig, SandboxError, SpawnLedger};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Bubblewrap,
    Seatbelt,
}

/// The expectations that differ between the backends on purpose (ADR 0052).
#[derive(Debug, Clone, Copy)]
pub struct Contract {
    pub backend: Backend,
    /// The sandboxed `HOME` is `/tmp/home` with bubblewrap; with Seatbelt it is
    /// `home` below the scratch, as no path can be remounted.
    pub fixed_home: Option<&'static str>,
    /// bubblewrap mounts the scratch at `/tmp` too; Seatbelt has no private `/tmp`.
    pub scratch_at_tmp: bool,
    /// bubblewrap gives the isolated sandbox a loopback of its own; Seatbelt
    /// cannot, so its isolated sandbox denies all loopback (ADR 0052, owner decision).
    pub private_loopback: bool,
    /// A Unix socket inside the boundary is a file in a bound directory with
    /// bubblewrap; Seatbelt denies every Unix socket but name resolution's.
    pub boundary_unix_sockets: bool,
    /// A PID namespace (`isolate_processes`) exists only with bubblewrap.
    pub process_isolation: bool,
    /// bubblewrap mounts each HOME mirror; Seatbelt links it from the private HOME
    /// in the scratch to the host path, so the scratch holds a link, not a copy.
    pub home_links: bool,
    /// bubblewrap can mount one alias over another from a different source;
    /// Seatbelt refuses such a wrap, as a link cannot overlay a subtree.
    pub subtree_overlays: bool,
    /// The error a write to a read-only region reports: a read-only mount, or a
    /// Seatbelt denial.
    pub read_only_error: &'static str,
}

#[cfg(target_os = "linux")]
pub const CONTRACT: Contract = Contract {
    backend: Backend::Bubblewrap,
    fixed_home: Some("/tmp/home"),
    scratch_at_tmp: true,
    private_loopback: true,
    boundary_unix_sockets: true,
    process_isolation: true,
    home_links: false,
    subtree_overlays: true,
    read_only_error: "Read-only file system",
};

#[cfg(target_os = "macos")]
pub const CONTRACT: Contract = Contract {
    backend: Backend::Seatbelt,
    fixed_home: None,
    scratch_at_tmp: false,
    private_loopback: false,
    boundary_unix_sockets: false,
    process_isolation: false,
    home_links: true,
    subtree_overlays: false,
    read_only_error: "Operation not permitted",
};

pub fn try_detect(config: SandboxConfig) -> Result<Arc<dyn Sandbox>, SandboxError> {
    sandbox::platform::detect(config)
}

pub fn detect(config: SandboxConfig) -> Arc<dyn Sandbox> {
    try_detect(config).unwrap_or_else(|error| panic!("{}", unavailable(&error)))
}

pub fn detect_owned(config: SandboxConfig, ledger: &SpawnLedger) -> Arc<dyn Sandbox> {
    sandbox::platform::detect_owned(config, ledger)
        .unwrap_or_else(|error| panic!("{}", unavailable(&error)))
}

pub fn detect_at(root: &Path) -> Arc<dyn Sandbox> {
    detect(SandboxConfig::new(root.to_path_buf()))
}

fn unavailable(error: &SandboxError) -> String {
    format!(
        "the {:?} backend must be available where this suite runs; it fails instead of skipping: {error}",
        CONTRACT.backend
    )
}

/// A workspace below the crate's manifest directory: bubblewrap gives `/tmp` a
/// private mount, so a fixture there would not be the host's. Canonical, as the
/// sandbox names canonical paths (`/var` is `/private/var` on macOS).
pub struct Workspace {
    dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl Workspace {
    pub fn new() -> Self {
        let dir = tempfile::tempdir_in(
            std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"),
        )
        .expect("a workspace below the manifest directory");
        let path = dir.path().canonicalize().unwrap();
        Self { dir, path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Set in a child test process that [`in_child`] started.
pub const CHILD_ENV: &str = "EVORCH_SANDBOX_CHILD";

/// Whether this process is the child test; otherwise runs the test `name` again
/// in a child with `env` and asserts that it passed.
pub fn in_child(name: &str, env: &[(&str, &str)]) -> bool {
    if std::env::var_os(CHILD_ENV).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args(["--exact", name, "--nocapture", "--include-ignored"])
        .env(CHILD_ENV, "1")
        .envs(env.iter().copied())
        .output()
        .expect("the child test starts");
    assert_one_test_passed(&output);
    false
}

/// A child test run passed and ran exactly one test, so a filter that names no
/// test cannot pass silently.
pub fn assert_one_test_passed(output: &std::process::Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("running 1 test\n") && stdout.contains("test result: ok. 1 passed;"),
        "the child must run exactly one test: {stdout}"
    );
}
