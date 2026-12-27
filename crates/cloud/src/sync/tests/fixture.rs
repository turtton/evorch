use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use tempfile::TempDir;

use crate::sync::{EnumerateError, Enumeration, ExcludeReason, LimitKind, Limits, enumerate};

/// A project root `p` inside its own temporary directory. The path is canonical, as macOS
/// reaches the temporary directory through a link.
pub(super) struct Project {
    _dir: TempDir,
    pub(super) outer: PathBuf,
    pub(super) root: PathBuf,
}

impl Project {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().canonicalize().unwrap();
        let root = outer.join("p");
        std::fs::create_dir(&root).unwrap();
        Self {
            _dir: dir,
            outer,
            root,
        }
    }

    pub(super) fn path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.root.join(relative)
    }

    pub(super) fn write(&self, relative: impl AsRef<Path>, content: impl AsRef<[u8]>) {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    pub(super) fn mkdir(&self, relative: impl AsRef<Path>) {
        std::fs::create_dir_all(self.path(relative)).unwrap();
    }

    pub(super) fn link(&self, target: impl AsRef<Path>, relative: impl AsRef<Path>) {
        std::os::unix::fs::symlink(target, self.path(relative)).unwrap();
    }

    pub(super) fn try_run(&self, limits: &Limits) -> Result<Enumeration, EnumerateError> {
        enumerate(&self.root, limits, &AtomicBool::new(false))
    }

    pub(super) fn run(&self) -> Enumeration {
        self.try_run(&Limits::PROVISIONAL).unwrap()
    }

    pub(super) fn error(&self) -> EnumerateError {
        self.try_run(&Limits::PROVISIONAL).unwrap_err()
    }

    /// The bound that refuses the project under `limits`.
    pub(super) fn over(&self, limits: Limits) -> (LimitKind, u64) {
        match self.try_run(&limits) {
            Err(EnumerateError::LimitExceeded { limit, max }) => (limit, max),
            other => panic!("expected an exceeded limit, got {other:?}"),
        }
    }
}

/// Enumerates `root`, which may be another directory than a [`Project`]'s.
pub(super) fn run_at(root: impl AsRef<Path>) -> Result<Enumeration, EnumerateError> {
    enumerate(root.as_ref(), &Limits::PROVISIONAL, &AtomicBool::new(false))
}

pub(super) fn paths(enumeration: &Enumeration) -> Vec<&str> {
    enumeration
        .manifest
        .entries()
        .iter()
        .map(|entry| entry.path.as_str())
        .collect()
}

pub(super) fn listed(enumeration: &Enumeration) -> Vec<(&str, ExcludeReason, bool)> {
    enumeration
        .excluded
        .listed
        .iter()
        .map(|entry| (entry.display_path.as_str(), entry.reason, entry.is_dir))
        .collect()
}

pub(super) fn count(enumeration: &Enumeration, reason: ExcludeReason) -> u64 {
    enumeration
        .excluded
        .counts
        .get(&reason)
        .copied()
        .unwrap_or(0)
}

pub(super) fn mkfifo(path: &Path) {
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `name` is a NUL-terminated path that outlives the call.
    #[allow(unsafe_code)]
    let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(made, 0);
}

pub(super) fn assert_case_insensitive(dir: &Path) {
    std::fs::write(dir.join("case-probe"), "").unwrap();
    assert!(
        dir.join("CASE-PROBE").exists(),
        "this test needs a case-insensitive volume"
    );
    std::fs::remove_file(dir.join("case-probe")).unwrap();
}
