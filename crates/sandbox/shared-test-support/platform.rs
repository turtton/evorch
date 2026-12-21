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
    /// The network variant exists only with bubblewrap until ADR 0052 step 9.
    pub network_variant: bool,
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
    network_variant: true,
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
    network_variant: false,
    process_isolation: false,
    home_links: true,
    subtree_overlays: false,
    read_only_error: "Operation not permitted",
};

pub fn try_detect(config: SandboxConfig) -> Result<Arc<dyn Sandbox>, SandboxError> {
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(sandbox::seatbelt::SeatbeltSandbox::detect(
            config,
        )?))
    }
    #[cfg(not(target_os = "macos"))]
    {
        sandbox::platform::detect(config)
    }
}

/// This platform's backend for `config`; an unavailable backend fails the test.
pub fn detect(config: SandboxConfig) -> Arc<dyn Sandbox> {
    try_detect(config).unwrap_or_else(|error| panic!("{}", unavailable(&error)))
}

pub fn detect_owned(config: SandboxConfig, ledger: &SpawnLedger) -> Arc<dyn Sandbox> {
    #[cfg(target_os = "macos")]
    let result = sandbox::seatbelt::SeatbeltSandbox::detect_owned(config, ledger)
        .map(|sandbox| Arc::new(sandbox) as Arc<dyn Sandbox>);
    #[cfg(not(target_os = "macos"))]
    let result = sandbox::platform::detect_owned(config, ledger);
    result.unwrap_or_else(|error| panic!("{}", unavailable(&error)))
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
