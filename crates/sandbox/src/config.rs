//! The backend-neutral tool sandbox configuration (ADR 0052).

use std::path::{Path, PathBuf};

use crate::boundary::SandboxBoundary;

/// The backend-neutral configuration of one tool sandbox: the boundary it shows, and whether
/// it has the network and private processes. Every backend reads the same value (ADR 0052).
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub(crate) boundary: SandboxBoundary,
    #[cfg(unix)]
    pub(crate) allow_network: bool,
    #[cfg(unix)]
    pub(crate) isolate_processes: bool,
}

impl SandboxConfig {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self::from_boundary(SandboxBoundary::new(workspace_root))
    }

    /// Mount exactly `boundary`; file tools check paths against the same value.
    pub const fn from_boundary(boundary: SandboxBoundary) -> Self {
        Self {
            boundary,
            #[cfg(unix)]
            allow_network: false,
            #[cfg(unix)]
            isolate_processes: false,
        }
    }

    pub const fn boundary(&self) -> &SandboxBoundary {
        &self.boundary
    }

    /// Workspace used for relative file paths as well as sandbox commands.
    pub fn workspace_root(&self) -> &Path {
        self.boundary.workspace_root()
    }

    /// Automatic sharing mounts only registry / git caches and tool binaries,
    /// not credentials/config. Explicit allowed directories are an exception.
    pub fn cargo_cache(mut self, path: impl Into<PathBuf>) -> Self {
        self.boundary = self.boundary.cargo_cache(path);
        self
    }

    /// See [`SandboxBoundary::without_tool_caches`].
    pub fn without_tool_caches(mut self) -> Self {
        self.boundary = self.boundary.without_tool_caches();
        self
    }

    #[cfg(unix)]
    pub const fn allow_network(mut self, allow: bool) -> Self {
        self.allow_network = allow;
        self
    }

    /// No backend reads the setting here.
    #[cfg(not(unix))]
    pub const fn allow_network(self, _allow: bool) -> Self {
        self
    }

    /// Hide host processes and terminate sandbox descendants when its PID
    /// namespace exits. Required when host-side files must remain inaccessible
    /// through `/proc/<pid>/root` or `/proc/<pid>/cwd`.
    #[cfg(unix)]
    pub const fn isolate_processes(mut self) -> Self {
        self.isolate_processes = true;
        self
    }

    /// No backend reads the setting here.
    #[cfg(not(unix))]
    pub const fn isolate_processes(self) -> Self {
        self
    }

    pub fn ro_bind(mut self, path: impl Into<PathBuf>) -> Self {
        self.boundary = self.boundary.read_only(path);
        self
    }

    pub fn rw_bind(mut self, path: impl Into<PathBuf>) -> Self {
        self.boundary = self.boundary.read_write(path);
        self
    }

    /// Use `path` as this sandbox's `TMPDIR`, visible at the same path and at `/tmp`.
    /// Without one, each sandbox gets a private directory removed when it drops.
    pub fn scratch_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.boundary = self.boundary.with_scratch(path);
        self
    }
}
