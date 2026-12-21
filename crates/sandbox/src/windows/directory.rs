//! Select a project or a single read-only source using the common mount precedence.
//! Never import an external grant's siblings or expose the host path to a job.
use super::{Object, Workspace, unavailable};
use crate::{LivePaths, SandboxError, SnapshotRegion, upload::normalized_root};
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf, Prefix},
    sync::{Arc, RwLockReadGuard},
};
use windows_security::{identity, overlap, relative};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

// A canonical Windows path often has a verbatim prefix while the caller
// supplies a DOS path. Compare components exactly, including their case.
fn local(path: &Path) -> Option<(u8, &Path)> {
    let mut parts = path.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        return None;
    };
    if parts.next()? != Component::RootDir {
        return None;
    }
    let rest = parts.as_path();
    if rest.as_os_str().is_empty() || !parts.all(|p| matches!(p, Component::Normal(_))) {
        return None;
    }
    Some((drive, rest))
}

/// Compare exact components across DOS and verbatim local drive spellings.
/// This lexical check confers no authority. Callers still have to verify
/// the directory and opened object identities before using the result.
pub fn below<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    let (drive, tail) = local(path)?;
    let (volume, base) = local(root)?;
    if drive != volume {
        return None;
    }
    tail.strip_prefix(base).ok()
}

#[derive(Debug)]
pub(super) enum Directory {
    Project(PathBuf),
    External(Request),
}

#[derive(Debug)]
pub(super) struct Request {
    path: PathBuf,
    generation: Option<Generation>,
}

#[derive(Debug)]
pub(super) struct Generation {
    paths: LivePaths,
    expected: Arc<[PathBuf]>,
}

impl Generation {
    pub(super) fn capture(workspace: &Workspace) -> Option<Self> {
        workspace.boundary.allowed().map(|a| Self {
            paths: a.paths.clone(),
            expected: a.paths.get(),
        })
    }

    pub(super) fn hold(&self) -> io::Result<RwLockReadGuard<'_, Arc<[PathBuf]>>> {
        self.paths.hold(&self.expected)
    }
}

/// A path in a worktree record is untrusted. Only ordinary host grants
/// can admit it, never an attachment, an implicit home or a tool cache.
fn ordinary_grant(workspace: &Workspace, generation: Option<&Generation>, path: &Path) -> bool {
    let boundary = &workspace.boundary;
    generation
        .into_iter()
        .flat_map(|g| g.expected.iter())
        .chain(&boundary.read_only)
        .chain(
            boundary
                .read_write
                .iter()
                .filter(|_| !boundary.is_scratch_only_writes()),
        )
        .any(|root| below(path, root).is_some())
}

#[derive(Debug)]
pub(super) struct GitAccess(Option<Generation>);

impl GitAccess {
    pub(super) fn capture(workspace: &Workspace) -> Self {
        Self(Generation::capture(workspace))
    }

    pub(super) fn pin(self, workspace: &Workspace, path: &Path) -> io::Result<External> {
        if path.file_name().is_none_or(|n| n != ".git")
            || !ordinary_grant(workspace, self.0.as_ref(), path)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "This linked worktree needs read access to the primary repository's .git directory",
            ));
        }
        if let Some(g) = &self.0 {
            drop(g.hold()?);
        }
        // Verify fixed-drive and long-name requirements before taking a
        // snapshot. Keep the full original path pinned during selection.
        let selected = windows_security::installation::Directory::pin(path)?;
        if below(path, selected.path()) != Some(Path::new("")) {
            return Err(denied());
        }
        let grant = Request {
            path: path.into(),
            generation: self.0,
        }
        .pin(workspace)?;
        if grant.region.identity.is_some() || grant.id != identity(selected.handle())? {
            return Err(denied());
        }
        let boundary = &workspace.boundary;
        for root in boundary.cargo_home.iter().chain(&boundary.rustup_home) {
            if overlap(&grant.root, &normalized_root(root)?)? {
                return Err(denied());
            }
        }
        Ok(grant)
    }
}

impl Directory {
    pub(super) fn shell(workspace: &Workspace, cwd: Option<&Path>) -> Result<Self, SandboxError> {
        if let Ok(relative) = workspace.relative_cwd(cwd) {
            return Ok(Self::Project(relative));
        }
        let rejected =
            || unavailable("cwd must be in the selected workspace or an allowed local directory");
        let path = cwd.ok_or_else(rejected)?;
        let boundary = &workspace.boundary;
        let generation = Generation::capture(workspace);
        // Cheap lexical rejection only. Selection and every filesystem
        // operation, including validation of a private root, run on the owner.
        if !ordinary_grant(workspace, generation.as_ref(), path)
            && !boundary
                .thread_read_only
                .iter()
                .any(|d| below(path, d.path()).is_some())
        {
            return Err(rejected());
        }
        Ok(Self::External(Request {
            path: path.into(),
            generation,
        }))
    }
}

impl Request {
    pub(super) fn pin(self, workspace: &Workspace) -> io::Result<External> {
        let mut view = workspace.boundary.clone().without_tool_caches();
        view.system.clear();
        view.host_home = None;
        view.scratch = None;
        if let Some(g) = &self.generation {
            drop(g.hold()?);
            view.allowed.as_mut().ok_or_else(denied)?.paths = LivePaths::new(g.expected.to_vec());
        }
        // Walk the original, lexically admitted path without following links.
        // Keep it pinned while resolving the frozen set of declarations.
        let pins = relative::pin_directory(&self.path)?;
        let snapshot = view.snapshot();
        snapshot.require_complete().map_err(io::Error::other)?;
        let region = snapshot
            .regions()
            .iter()
            .rev()
            .find(|r| below(&self.path, &r.root).is_some())
            .cloned()
            .ok_or_else(denied)?;
        let relative = below(&self.path, &region.root).ok_or_else(denied)?;
        let selected = pins.last().ok_or_else(denied)?;
        let grant = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&region.root)?;
        let root = self.path.canonicalize()?;
        let id = identity(selected)?;
        if identity(&relative::open_directory(&grant, relative)?)? != id
            || !relative::local_ntfs(&root, selected)?
            || overlap(&workspace.root, &root)?
        {
            return Err(denied());
        }
        let external = External {
            root,
            id,
            grant,
            region,
            generation: self.generation,
            pins,
        };
        external.validate(workspace)?;
        Ok(external)
    }
}

pub(super) struct External {
    pub root: PathBuf,
    pub id: Object,
    grant: File,
    region: SnapshotRegion,
    generation: Option<Generation>,
    pins: Vec<File>,
}

impl External {
    pub(super) fn hold(&self) -> io::Result<Option<RwLockReadGuard<'_, Arc<[PathBuf]>>>> {
        self.generation.as_ref().map(Generation::hold).transpose()
    }

    pub(super) fn validate(&self, workspace: &Workspace) -> io::Result<()> {
        drop(self.hold()?);
        if identity(&relative::open_root(&self.root)?)? != self.id
            || identity(self.pins.last().ok_or_else(denied)?)? != self.id
            || identity(&relative::open_root(&self.region.root)?)? != identity(&self.grant)?
        {
            return Err(denied());
        }
        if let Some(expected) = self.region.identity
            && !expected.matches_file(&self.grant)?
        {
            return Err(denied());
        }
        if let Some(scratch) = workspace.boundary.scratch()
            && overlap(&self.root, &normalized_root(scratch)?)?
        {
            return Err(denied());
        }
        // Stale thread roots are omitted from the shared mount plan. A
        // broader declaration must never substitute for the missing pin.
        for dir in &workspace.boundary.thread_read_only {
            if overlap(&self.root, &normalized_root(dir.path())?)?
                && (self.region.root != dir.path() || self.region.identity != Some(dir.identity()))
            {
                return Err(denied());
            }
        }
        Ok(())
    }
}
