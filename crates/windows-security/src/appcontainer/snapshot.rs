//! A bounded read-only snapshot of one previously selected project root.
//! The source handles stay pinned through the membership check. The child
//! sees only new objects with the stage ACL and no source handles.
use super::stage::Stage;
use crate::{denied, identity, open_private, relative};
use std::{
    ffi::OsString,
    fs::{self, File},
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
    _area: Area,
}

struct Area {
    path: PathBuf,
    id: Object,
    _parents: Vec<File>,
}

impl Drop for Area {
    fn drop(&mut self) {
        // A failed copy has no child. The parent is pinned and only a fresh
        // private directory created by this invocation may be removed.
        if open_private(&self.path).and_then(|f| identity(&f)).ok() == Some(self.id) {
            let _ = fs::remove_dir_all(&self.path);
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
    pub fn prepare(
        parent: &Path,
        source: &Path,
        expected: Object,
        cwd: &Path,
        mut limits: Limits,
        check: Check<'_>,
    ) -> io::Result<Self> {
        check()?;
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
        let area = Area {
            id: identity(&open_private(&path)?)?,
            path,
            _parents: parents,
        };
        let mut stage = Stage::create(&area.path)?;
        let mut buffer = vec![0u8; 64 * 1024];
        let tree = copy_dir(
            source_dir,
            &stage.snapshot,
            &mut limits,
            0,
            &mut buffer,
            check,
        )?;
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
        Ok(Self { stage, _area: area })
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
            let dest = relative::create_directory(destination, path)?;
            Some(copy_dir(
                &handle,
                &dest,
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
            let mut out = relative::create_new(destination, path)?;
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
