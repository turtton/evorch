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

impl Area {
    fn remove(&mut self) -> io::Result<()> {
        use crate::relative::Removal;
        // A failed cleanup must never retry a lookup against a replacement.
        let Some(id) = self.id.take() else {
            return Ok(());
        };
        let parent = self.parents.last().ok_or_else(denied)?;
        let name = Path::new(self.path.file_name().ok_or_else(denied)?);
        let root = Removal::open(parent, name)?;
        crate::verify_private(root.file())?;
        if !root.file().metadata()?.is_dir() || identity(root.file())? != id {
            return Err(denied());
        }
        // Account for workspace, its maximum tree, scratch and an equally
        // large set of child-created scratch entries.
        let mut left = 2 * Limits::default().entries + 2;
        clear(root.file(), 0, &mut left)?;
        root.remove()
    }
}

fn clear(dir: &File, depth: usize, left: &mut usize) -> io::Result<()> {
    if depth > Limits::default().depth + 1 {
        return Err(denied());
    }
    let entries = relative::enumerate_from_start(dir, *left + 1)?;
    *left = left.checked_sub(entries.len()).ok_or_else(denied)?;
    for name in entries {
        let entry = relative::Removal::open(dir, Path::new(&name))?;
        if entry.file().metadata()?.is_dir() {
            clear(entry.file(), depth + 1, left)?;
        }
        entry.remove()?;
    }
    Ok(())
}

impl Drop for Area {
    fn drop(&mut self) {
        // Unwinding is the only path that does not report an error to the
        // caller. Normal preparation failure and retirement use remove().
        if let Err(error) = self.remove() {
            eprintln!("could not retire isolated workspace: {error}");
        }
    }
}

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
            cwd,
            limits,
            check,
            super::token::Package::new()?,
        )
    }

    pub(super) fn for_package(
        parent: &Path,
        source: &Path,
        expected: Object,
        cwd: &Path,
        mut limits: Limits,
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
        let parents = relative::pin_directory(parent)?;
        let dest = parents.last().ok_or_else(denied)?;
        let parent_id = identity(&open_private(parent)?)?;
        if identity(dest)? != parent_id || !relative::local_ntfs(parent, dest)? {
            return Err(denied());
        }
        excludes(&roots, parent_id)?;
        excludes(&parents, expected)?;
        relative::require_unnamed_stream(source_dir)?;
        let path = parent.join(format!("isolated-{}", uuid::Uuid::new_v4().simple()));
        crate::create_private(&path)?;
        let mut area = Area {
            id: Some(identity(&open_private(&path)?)?),
            path,
            parents,
        };
        let prepared = (|| {
            let mut stage = Stage::with_package(&area.path, package)?;
            let mut buffer = vec![0u8; 64 * 1024];
            let grant = super::stage::read_grant(&stage.package)?;
            let tree = relative::StagedObjects::with_acl(&grant, |objects| {
                copy_dir(
                    source_dir,
                    &stage.snapshot,
                    objects,
                    &mut limits,
                    0,
                    &mut buffer,
                    check,
                )
            })?;
            verify(source_dir, &tree, check)?;
            relative::require_unnamed_stream(source_dir)?;
            // Reject aliases, absolute paths and short-name spellings. Do not
            // resolve the working directory again through the live host path.
            let mut entries = tree.as_slice();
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

    pub fn close(self) -> io::Result<()> {
        let Self { stage, mut area } = self;
        drop(stage);
        area.remove()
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

fn copy_dir(
    source: &File,
    destination: &File,
    objects: &relative::StagedObjects<'_>,
    remaining: &mut Limits,
    depth: usize,
    buffer: &mut [u8],
    check: Check<'_>,
) -> io::Result<Vec<Item>> {
    if depth > remaining.depth {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let names = names(source, remaining.entries, check)?;
    remaining.entries -= names.len();
    let mut items = Vec::with_capacity(names.len());
    for name in names {
        check()?;
        let path = Path::new(&name);
        let mut handle = relative::open_source(source, path)?;
        let meta = handle.metadata()?;
        let modified = meta.modified()?;
        let bytes = meta.len();
        let children = if meta.is_dir() {
            if depth == remaining.depth {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let dest = objects.create(destination, path, true)?;
            Some(copy_dir(
                &handle,
                &dest,
                objects,
                remaining,
                depth + 1,
                buffer,
                check,
            )?)
        } else if meta.is_file() {
            remaining.bytes = remaining
                .bytes
                .checked_sub(bytes)
                .ok_or(io::ErrorKind::FileTooLarge)?;
            let mut out = objects.create(destination, path, false)?;
            let mut left = bytes;
            while left > 0 {
                check()?;
                let chunk = left.min(buffer.len() as u64) as usize;
                handle.read_exact(&mut buffer[..chunk])?;
                out.write_all(&buffer[..chunk])?;
                left -= chunk as u64;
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
