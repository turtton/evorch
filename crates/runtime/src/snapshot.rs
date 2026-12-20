//! Benchmark workspace snapshots stored outside the user's repository metadata.

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

#[cfg(not(windows))]
use sandbox::owned::OwnedCommand;
use sandbox::owned::OwnedSession;
use sandbox::{ChildKind, SpawnLedger};

mod benchmark;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::validate_entry as validate_benchmark_entry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotId(String);

impl SnapshotId {
    pub fn from_hex(value: String) -> Result<Self, SnapshotError> {
        if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(SnapshotError::Git("invalid snapshot object id".into()));
        }
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("snapshot io: {0}")]
    Io(#[from] std::io::Error),
    #[error("snapshot git: {0}")]
    Git(String),
    #[error("snapshot store must be outside the workspace and owned by this workspace")]
    InvalidStore,
}

#[derive(Debug)]
pub struct SnapshotStore {
    root: PathBuf,
    git_dir: PathBuf,
    ledger: Option<SpawnLedger>,
    #[cfg(windows)]
    windows: windows::PinnedPaths,
}

impl SnapshotStore {
    pub fn open(root: &Path, directory: &Path) -> Result<Self, SnapshotError> {
        Self::open_owned(root, directory, None)
    }

    /// [`open`](Self::open) whose every git process, the repository
    /// initialization included, is registered in `ledger`. Once the ledger's
    /// spawn fence is closed the store is not created.
    ///
    /// # Errors
    /// As [`open`](Self::open), or the fence is closed.
    pub fn open_owned(
        root: &Path,
        directory: &Path,
        ledger: Option<SpawnLedger>,
    ) -> Result<Self, SnapshotError> {
        Self::open_platform(root, directory, ledger)
    }

    #[cfg(not(windows))]
    fn open_platform(
        root: &Path,
        directory: &Path,
        ledger: Option<SpawnLedger>,
    ) -> Result<Self, SnapshotError> {
        let root = root.canonicalize()?;
        let parent = directory
            .parent()
            .ok_or(SnapshotError::InvalidStore)?
            .canonicalize()?;
        let name = directory.file_name().ok_or(SnapshotError::InvalidStore)?;
        let directory = parent.join(name);
        if directory.starts_with(&root) || root.starts_with(&directory) {
            return Err(SnapshotError::InvalidStore);
        }
        let marker = directory.join("evorch-workspace");
        if directory.exists() {
            if directory.is_symlink()
                || std::fs::read(&marker)? != root.as_os_str().as_encoded_bytes()
            {
                return Err(SnapshotError::InvalidStore);
            }
        } else {
            std::fs::create_dir(&directory)?;
            std::fs::write(&marker, root.as_os_str().as_encoded_bytes())?;
        }
        let store = Self {
            root,
            git_dir: directory.join("repository"),
            ledger,
        };
        if store.git_dir.is_symlink() {
            return Err(SnapshotError::InvalidStore);
        }
        if !store.git_dir.exists() {
            store.git(&["init", "--quiet"])?;
        }
        Ok(store)
    }

    pub fn diff(&self, before: &SnapshotId, after: &SnapshotId) -> Result<String, SnapshotError> {
        let before_tree = self.file_tree(before)?;
        let after_tree = self.file_tree(after)?;
        let benchmark = &before_tree != before || &after_tree != after;
        let arguments = [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            before_tree.as_str(),
            after_tree.as_str(),
            "--",
        ];
        let output = if benchmark {
            self.benchmark_git(&arguments, None)?
        } else {
            self.git(&arguments)?
        };
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn git(&self, arguments: &[&str]) -> Result<Output, SnapshotError> {
        self.git_input(arguments, None)
    }

    fn git_input(&self, arguments: &[&str], input: Option<&[u8]>) -> Result<Output, SnapshotError> {
        self.git_options(arguments, input, false)
    }

    fn benchmark_git(
        &self,
        arguments: &[&str],
        input: Option<&[u8]>,
    ) -> Result<Output, SnapshotError> {
        self.git_options(arguments, input, true)
    }

    fn git_options(
        &self,
        arguments: &[&str],
        input: Option<&[u8]>,
        benchmark: bool,
    ) -> Result<Output, SnapshotError> {
        let admission =
            SpawnLedger::admit_optional(self.ledger.as_ref()).map_err(std::io::Error::from)?;
        self.git_admitted(admission, arguments, input, benchmark)
    }

    fn git_admitted(
        &self,
        admission: sandbox::Admission<'_>,
        arguments: &[&str],
        input: Option<&[u8]>,
        benchmark: bool,
    ) -> Result<Output, SnapshotError> {
        #[cfg(not(windows))]
        let (mut command, work_tree) = {
            let mut git = OwnedCommand::new("git");
            git.current_dir(&self.root);
            (git, Some(&self.root))
        };
        #[cfg(windows)]
        let (mut command, work_tree) = self
            .windows
            .command(&self.git_dir, arguments.first() == Some(&"init"))?;
        // Inherited GIT_INDEX_FILE/GIT_COMMON_DIR must never redirect writes to user metadata.
        command.remove_inherited_git_environment();
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("--git-dir")
            .arg(&self.git_dir);
        if let Some(work_tree) = work_tree {
            command.arg("--work-tree").arg(work_tree);
        }
        command.args(["-c", "core.hooksPath=/dev/null"]);
        if benchmark {
            command.env("GIT_ATTR_NOSYSTEM", "1").args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.attributesFile=/dev/null",
            ]);
        }
        command.args(arguments);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = OwnedSession::spawn_in(
            &admission,
            ChildKind::Other,
            Some("snapshot-git"),
            &mut command,
        )?;
        drop(admission);
        let output = child.output(input)?;
        if output.status.success() {
            Ok(output)
        } else {
            Err(SnapshotError::Git(
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests;
