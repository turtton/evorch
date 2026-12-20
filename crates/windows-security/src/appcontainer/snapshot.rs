//! A bounded read-only snapshot of one previously selected project root.
//! The source handles stay pinned through the membership check. The child
//! sees only new objects with the stage ACL and no source handles.
use super::stage::Stage;
use crate::{denied, identity, open_private, relative};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

type Object = (u64, u64);
type Check<'a> = &'a mut dyn FnMut() -> io::Result<()>;

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub entries: usize,
    pub bytes: u64,
    pub depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            entries: 32_768,
            bytes: 512 * 1024 * 1024,
            depth: 64,
        }
    }
}

pub(super) enum Layout<'a> {
    Workspace(&'a Path),
    Executable { cwd: &'a Path, image: &'a Path },
    Repository(&'a Path),
}

pub(super) struct Project {
    pub stage: Stage,
    // Drop the stage leases before its temporary directory.
    area: Area,
}

struct Area {
    path: PathBuf,
    id: Option<Object>,
    parents: Vec<File>,
}

mod cleanup;

fn excludes(pins: &[File], forbidden: Object) -> io::Result<()> {
    for pin in pins {
        if identity(pin)? == forbidden {
            return Err(denied());
        }
    }
    Ok(())
}

impl Project {
    /// The caller supplies the identity captured by the workspace policy.
    /// The destination must be separate, private and on fixed NTFS storage.
    #[cfg(test)]
    pub fn prepare(
        parent: &Path,
        source: &Path,
        expected: Object,
        cwd: &Path,
        limits: Limits,
        check: Check<'_>,
    ) -> io::Result<Self> {
        Self::for_package(
            parent,
            source,
            expected,
            Layout::Workspace(cwd),
            limits,
            check,
            super::token::Package::new()?,
        )
    }

    pub(super) fn for_package(
        parent: &Path,
        source: &Path,
        expected: Object,
        layout: Layout<'_>,
        limits: Limits,
        check: Check<'_>,
        package: super::token::Package,
    ) -> io::Result<Self> {
        check()?;
        let ceiling = Limits::default();
        if limits.depth > ceiling.depth
            || limits.entries > ceiling.entries
            || limits.bytes > ceiling.bytes
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let roots = relative::pin_directory(source)?;
        let source_dir = roots.last().ok_or_else(denied)?;
        if identity(source_dir)? != expected || !relative::local_ntfs(source, source_dir)? {
            return Err(denied());
        }
        relative::require_unnamed_stream(source_dir)?;
        Self::build(parent, package, Some((&roots, expected)), |stage| {
            let mut import = Import {
                remaining: limits,
                buffer: vec![0u8; 64 * 1024],
                selected: None,
            };
            let grant = super::stage::read_grant(&stage.package)?;
            let tree = relative::StagedObjects::with_acl(&grant, |objects| {
                // A separate read-only subtree keeps imported project
                // files out of the Git loader and synthetic metadata.
                let nested;
                let (destination, depth, selection) = match layout {
                    Layout::Workspace(_) => (&stage.snapshot, 0, None),
                    Layout::Executable { cwd, image } => {
                        (&stage.snapshot, 0, Some(cwd.join(image)))
                    }
                    Layout::Repository(_) => {
                        nested = objects.create(&stage.snapshot, Path::new("source"), true)?;
                        stage.cwd.push("source");
                        (&nested, 1, None)
                    }
                };
                import.copy_dir(
                    source_dir,
                    destination,
                    objects,
                    depth,
                    selection.as_deref(),
                    check,
                )
            })?;
            if matches!(layout, Layout::Executable { .. }) {
                stage.selected_image = Some(import.selected.ok_or_else(denied)?);
            }
            verify(source_dir, &tree, check)?;
            relative::require_unnamed_stream(source_dir)?;
            // Reject aliases, absolute paths and short-name spellings. Do not
            // resolve the working directory again through the live host path.
            let mut entries = tree.as_slice();
            let (Layout::Workspace(cwd) | Layout::Repository(cwd) | Layout::Executable { cwd, .. }) =
                layout;
            for part in cwd.components() {
                let Component::Normal(name) = part else {
                    return Err(denied());
                };
                let selected = entries
                    .iter()
                    .find(|item| item.name == name)
                    .ok_or_else(denied)?;
                entries = selected.children.as_deref().ok_or_else(denied)?;
                stage.cwd.push(name);
            }
            check()?;
            Ok(())
        })
    }

    /// For stdin-only tools the read-only stage contains the verified
    /// executable alone. Never import files from the caller's workspace.
    pub(super) fn empty(parent: &Path, package: super::token::Package) -> io::Result<Self> {
        Self::build(parent, package, None, |_| Ok(()))
    }

    fn build(
        parent: &Path,
        package: super::token::Package,
        source: Option<(&[File], Object)>,
        populate: impl FnOnce(&mut Stage) -> io::Result<()>,
    ) -> io::Result<Self> {
        let parents = relative::pin_directory(parent)?;
        let dest = parents.last().ok_or_else(denied)?;
        let parent_id = identity(&open_private(parent)?)?;
        if identity(dest)? != parent_id || !relative::local_ntfs(parent, dest)? {
            return Err(denied());
        }
        if let Some((roots, expected)) = source {
            excludes(roots, parent_id)?;
            excludes(&parents, expected)?;
        }
        let path = parent.join(format!("isolated-{}", uuid::Uuid::new_v4().simple()));
        crate::create_private(&path)?;
        let mut area = Area {
            id: Some(identity(&open_private(&path)?)?),
            path,
            parents,
        };
        let prepared = (|| {
            let mut stage = Stage::with_package(&area.path, package)?;
            populate(&mut stage)?;
            Ok::<_, io::Error>(stage)
        })();
        match prepared {
            Ok(stage) => Ok(Self { stage, area }),
            Err(error) => {
                if let Err(cleanup) = area.remove() {
                    return Err(io::Error::other(format!(
                        "workspace preparation failed ({error}) and cleanup failed ({cleanup})"
                    )));
                }
                Err(error)
            }
        }
    }

    pub fn defer(mut self) {
        self.area.id = None;
    }

    #[cfg(test)]
    pub fn close(self) -> io::Result<()> {
        self.retire(None)
    }

    pub(super) fn retire(self, owner: Option<&super::ScratchOwner>) -> io::Result<()> {
        let Self { stage, mut area } = self;
        let roots = stage.roots;
        drop(stage);
        area.retire(Some((roots, owner)))
    }
}

struct Item {
    name: OsString,
    handle: File,
    modified: SystemTime,
    bytes: u64,
    children: Option<Vec<Item>>,
}

fn names(dir: &File, max: usize, check: Check<'_>) -> io::Result<Vec<OsString>> {
    let cursor = relative::enumeration_cursor(dir)?;
    if identity(&cursor)? != identity(dir)? {
        return Err(denied());
    }
    let mut names = relative::enumerate_checked(&cursor, max.saturating_add(1), check)?;
    if names.len() > max {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    names.sort_unstable();
    Ok(names)
}

struct Import {
    remaining: Limits,
    buffer: Vec<u8>,
    selected: Option<Object>,
}

impl Import {
    fn copy_dir(
        &mut self,
        source: &File,
        destination: &File,
        objects: &relative::StagedObjects<'_>,
        depth: usize,
        selected: Option<&Path>,
        check: Check<'_>,
    ) -> io::Result<Vec<Item>> {
        if depth > self.remaining.depth {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let names = names(source, self.remaining.entries, check)?;
        self.remaining.entries -= names.len();
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            check()?;
            let path = Path::new(&name);
            // Only follow the exact enumerated spelling, never a Win32 short
            // name or case alias. Remember the *copy* while its creation
            // handle is still open. A later name lookup cannot select a peer.
            let tail = selected.and_then(|path| path.strip_prefix(&name).ok());
            let mut handle = relative::open_source(source, path)?;
            let meta = handle.metadata()?;
            let modified = meta.modified()?;
            let bytes = meta.len();
            let children = if meta.is_dir() {
                if depth == self.remaining.depth {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let dest = objects.create(destination, path, true)?;
                Some(self.copy_dir(&handle, &dest, objects, depth + 1, tail, check)?)
            } else if meta.is_file() {
                self.remaining.bytes = self
                    .remaining
                    .bytes
                    .checked_sub(bytes)
                    .ok_or(io::ErrorKind::FileTooLarge)?;
                let mut out = objects.create(destination, path, false)?;
                let mut left = bytes;
                while left > 0 {
                    check()?;
                    let chunk = left.min(self.buffer.len() as u64) as usize;
                    handle.read_exact(&mut self.buffer[..chunk])?;
                    out.write_all(&self.buffer[..chunk])?;
                    left -= chunk as u64;
                }
                if tail.is_some_and(|rest| rest.as_os_str().is_empty()) {
                    self.selected = Some(identity(&out)?);
                }
                None
            } else {
                return Err(denied());
            };
            items.push(Item {
                name,
                handle,
                modified,
                bytes,
                children,
            });
        }
        Ok(items)
    }
}

fn verify(dir: &File, items: &[Item], check: Check<'_>) -> io::Result<()> {
    let current = names(dir, items.len(), check)?;
    if current.len() != items.len() {
        return Err(denied());
    }
    for (name, item) in current.iter().zip(items) {
        check()?;
        if *name != item.name {
            return Err(denied());
        }
        let file = relative::open_source(dir, Path::new(name))?;
        let meta = file.metadata()?;
        if identity(&file)? != identity(&item.handle)?
            || meta.modified()? != item.modified
            || meta.len() != item.bytes
        {
            return Err(denied());
        }
        if let Some(children) = &item.children {
            verify(&file, children, check)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
