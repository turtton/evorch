//! The workspace and the private Git database have distinct lifetime pins.
//! Rust and the durable marker use canonical names. Only Git receives DOS paths.

use super::{SnapshotError, SnapshotError::InvalidStore, SnapshotStore};
use sandbox::{SpawnLedger, owned::OwnedCommand};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use windows_security::{
    installation::{self, Directory, MachineGit},
    relative::{self, open_source},
};

const MARKER: &str = "evorch-workspace";

#[derive(Debug)]
pub(super) struct PinnedPaths {
    _workspace: Directory,
    repository: Directory,
    immutable: Vec<File>,
    git: MachineGit,
    work_tree: PathBuf,
}

impl SnapshotStore {
    pub(super) fn open_platform(
        root: &Path,
        directory: &Path,
        ledger: Option<SpawnLedger>,
    ) -> Result<Self, SnapshotError> {
        let workspace = Directory::pin(root)?;
        relative::require_unnamed_stream(workspace.handle())?;
        let work_tree = workspace.dos_path()?.to_owned();
        installation::local_name(directory)?;
        let parent = Directory::pin(directory.parent().ok_or(InvalidStore)?)?;
        let path = parent
            .path()
            .join(directory.file_name().ok_or(InvalidStore)?);
        if workspace.contains_directory(&parent)?
            || windows_security::overlap(workspace.path(), &path)?
        {
            return Err(InvalidStore);
        }

        let git = MachineGit::pin()?;
        let fresh = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Ok(_) => false,
            Err(e) => return Err(e.into()),
        };
        // Hold the same admission through directory creation and spawn.
        // Never re-enter the fence while a closer may be waiting.
        let admission = if fresh {
            let admission =
                SpawnLedger::admit_optional(ledger.as_ref()).map_err(io::Error::from)?;
            windows_security::create_private(&path)?;
            Some(admission)
        } else {
            None
        };
        let metadata = Directory::pin(&path)?;
        if metadata.contains_directory(&workspace)? || workspace.contains_directory(&metadata)? {
            return Err(InvalidStore);
        }
        relative::verify_private_directory(metadata.handle())?;
        let root = workspace.path().to_owned();
        let bytes = root.as_os_str().as_encoded_bytes();
        let repo = path.join("repository");
        if fresh {
            let mut file = relative::create_new(metadata.handle(), Path::new(MARKER))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            windows_security::create_private(&repo)?;
        }
        let marker = open_source(metadata.handle(), Path::new(MARKER))?;
        if read_small(&marker, bytes.len())? != bytes {
            return Err(InvalidStore);
        }
        let repository = Directory::pin(&repo)?;
        relative::verify_private_directory(repository.handle())?;
        let mut store = Self {
            root,
            git_dir: repository.dos_path()?.to_owned(),
            ledger: ledger.clone(),
            windows: PinnedPaths {
                _workspace: workspace,
                repository,
                immutable: vec![marker],
                git,
                work_tree,
            },
        };
        if let Some(admission) = admission {
            // A bare repository with no templates has no inherited hooks,
            // attributes or metadata links. Subsequent commands always
            // specify the external work tree explicitly.
            store.git_admitted(
                admission,
                &[
                    "init",
                    "--quiet",
                    "--bare",
                    "--template=",
                    "--initial-branch=main",
                ],
                None,
                true,
            )?;
        }
        // Keep the exact config and HEAD we validated pinned across all
        // subsequent Git commands, including the first one after a reopen.
        store
            .windows
            .immutable
            .extend(validate_repository(store.windows.repository.handle())?);
        Ok(store)
    }
}

impl PinnedPaths {
    pub(super) fn command(
        &self,
        git_dir: &Path,
        init: bool,
    ) -> io::Result<(OwnedCommand, Option<&PathBuf>)> {
        let system = windows_security::system_directory()?;
        let mut git = OwnedCommand::new(self.git.path());
        // Start in the pinned private directory. Let Git change to the
        // work tree only after its executable and DLLs have been loaded.
        git.env_clear()
            .env(
                "SystemRoot",
                system.parent().ok_or(io::ErrorKind::InvalidData)?,
            )
            .env("PATH", system)
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(git_dir)
            .args([
                "--no-pager",
                "--no-replace-objects",
                "-c",
                "core.protectNTFS=true",
                "-c",
                "core.fsmonitor=false",
            ]);
        if !init {
            git.arg("-C").arg(&self.work_tree);
        }
        Ok((git, (!init).then_some(&self.work_tree)))
    }
}

fn read_small(file: &File, limit: usize) -> Result<Vec<u8>, SnapshotError> {
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(InvalidStore);
    }
    Ok(bytes)
}

// Only the files produced by our template-free init and loose-object
// commands are allowed. Never run Git to validate untrusted Git configuration.
fn validate_repository(repository: &File) -> Result<[File; 2], SnapshotError> {
    fn list(parent: &File) -> io::Result<Vec<std::ffi::OsString>> {
        relative::enumerate_from_start(&relative::enumeration_cursor(parent)?, usize::MAX)
    }
    fn check_entries(dir: &File, prefix: &str) -> Result<(), SnapshotError> {
        for name in list(dir)? {
            let name = name.to_str().ok_or(InvalidStore)?;
            let entry = open_source(dir, Path::new(name))?;
            let path = format!("{prefix}{name}");
            match (path.as_str(), entry.metadata()?.is_dir()) {
                ("index" | "config" | "HEAD", false) => (),
                (
                    "objects" | "refs" | "objects/info" | "objects/pack" | "refs/heads"
                    | "refs/tags",
                    true,
                ) => {
                    check_entries(&entry, &format!("{path}/"))?;
                }
                (_, true) if prefix == "objects/" && hex(name, 2) => {
                    check_entries(&entry, &format!("{path}/"))?;
                }
                (_, false)
                    if prefix.starts_with("objects/")
                        && prefix.len() == "objects/aa/".len()
                        && hex(name, 38) => {}
                _ => return Err(InvalidStore),
            }
        }
        Ok(())
    }

    fn hex(name: &str, len: usize) -> bool {
        name.len() == len
            && name
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }

    check_entries(repository, "")?;
    for name in ["objects", "refs"] {
        relative::open_directory(repository, Path::new(name))?;
    }
    let head = open_source(repository, Path::new("HEAD"))?;
    if read_small(&head, 64)? != b"ref: refs/heads/main\n" {
        return Err(InvalidStore);
    }
    let config = open_source(repository, Path::new("config"))?;
    let data = read_small(&config, 512)?;
    let text = std::str::from_utf8(&data).map_err(|_| InvalidStore)?;
    let mut lines = text.lines();
    if lines.next() != Some("[core]")
        || !text.lines().any(|line| line.trim() == "bare = true")
        || !text
            .lines()
            .any(|line| line.trim() == "repositoryformatversion = 0")
        || lines.any(|line| {
            !matches!(
                line.trim(),
                "repositoryformatversion = 0"
                    | "filemode = false"
                    | "bare = true"
                    | "symlinks = false"
                    | "ignorecase = true"
            )
        })
    {
        return Err(InvalidStore);
    }
    Ok([config, head])
}

/// Windows may otherwise treat a path as a stream, a device or an alias
/// for a different index entry. Check the original text before Path folds
/// repeated separators or embedded dot components.
pub(super) fn validate_entry(path: &Path) -> Result<(), SnapshotError> {
    let text = path.to_str().ok_or(InvalidStore)?;
    for part in text.split(['/', '\\']) {
        let stem = part.split('.').next().unwrap_or_default();
        let short = stem.rsplit_once('~').is_some_and(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
        });
        if short
            || relative::check_name(part).is_err()
            || part.eq_ignore_ascii_case(".git")
            || part.eq_ignore_ascii_case(".gitattributes")
        {
            return Err(SnapshotError::Git(format!(
                "unsupported Windows benchmark entry {}",
                path.display()
            )));
        }
    }
    Ok(())
}
