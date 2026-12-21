//! A bounded, privately staged snapshot of one previously selected project root.
//! The source handles stay pinned through the membership check. The child
//! sees only new objects with the stage ACL and no source handles.
use super::stage::{ImageSlots, Stage};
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
/// Cumulative ceilings for a staged project. Callers preparing a separate
/// benchmark fixture use the same defaults before allocating buffers.
pub struct Limits {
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

pub(super) type Inventory = std::collections::BTreeMap<PathBuf, Option<[u8; 32]>>;

pub(super) struct Layout<'a> {
    pub expected: Option<&'a Inventory>,
    pub cwd: &'a Path,
    pub images: ImageSlots<&'a Path>,
    pub edit_data: bool,
    pub data_only: bool,
    pub create: Option<&'a Path>,
    /// Reserve sibling directories for verified loader images.
    pub nested: bool,
    pub scope: Scope<'a>,
    pub linked: Option<&'a Linked>,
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
mod linked;
pub(super) use linked::Linked;
mod edits;
pub(super) use edits::Manifest;
pub use edits::PendingEdit;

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
            Layout {
                cwd,
                images: ImageSlots::default(),
                expected: None,
                edit_data: false,
                data_only: false,
                create: None,
                nested: false,
                scope: Scope::Full,
                linked: None,
            },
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
        let consumer = layout.images[1..].iter().any(Option::is_some);
        let has_images = layout.images[0].is_some() || consumer;
        if limits.depth > ceiling.depth
            || limits.entries > ceiling.entries
            || limits.bytes > ceiling.bytes
            || (layout.data_only && (!layout.nested || layout.edit_data))
            || layout.expected.is_some() && (!layout.data_only || layout.images[0].is_none())
            || layout.data_only && has_images && layout.expected.is_none()
            || consumer
                && (!layout.nested
                    || layout.edit_data
                    || layout.data_only
                    || layout.create.is_some())
            || !matches!(layout.scope, Scope::Full) && (layout.edit_data || has_images)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let linked = layout.linked;
        if linked.is_some() && (!layout.nested || layout.edit_data || has_images) {
            return Err(denied());
        }
        let root_scope = linked.map(|link| Scope::Linked {
            marker: &link.marker,
            inner: &layout.scope,
        });
        let scope = root_scope.as_ref().unwrap_or(&layout.scope);
        let roots = relative::pin_directory(source)?;
        let source_dir = roots.last().ok_or_else(denied)?;
        if identity(source_dir)? != expected || !relative::local_ntfs(source, source_dir)? {
            return Err(denied());
        }
        relative::require_unnamed_stream(source_dir)?;
        Self::build(parent, package, Some((&roots, expected)), linked, |stage| {
            let grant = super::stage::read_grant(&stage.package)?;
            let (tree, metadata) = relative::StagedObjects::with_acl(&grant, |objects| {
                // A separate read-only subtree keeps imported project
                // files out of the worker's loader directory.
                let nested;
                let selection = has_images.then(|| {
                    layout
                        .images
                        .map(|image| image.map(|name| layout.cwd.join(name)))
                });
                let (destination, depth) = if layout.nested {
                    nested = objects.create(&stage.snapshot, Path::new("source"), true)?;
                    stage.cwd.push("source");
                    (&nested, 1)
                } else {
                    (&stage.snapshot, 0)
                };
                let mut copy =
                    |writable: Option<&relative::StagedObjects<'_>>,
                     files: &relative::StagedObjects<'_>| {
                        let mut import = Import {
                            remaining: limits,
                            buffer: vec![0u8; 64 * 1024],
                            selected: ImageSlots::default(),
                            objects,
                            files,
                            expected: layout.expected,
                            verified: 0,
                            writable,
                            path: PathBuf::new(),
                            edits: writable.map(|_| Manifest::new(source, expected)),
                            create: layout.create.map(|name| layout.cwd.join(name)),
                        };
                        let metadata = linked
                            .map(|link| link.project(&mut import, destination, depth, check))
                            .transpose()?;
                        let tree = import.copy_dir(
                            source_dir,
                            destination,
                            depth,
                            selection
                                .as_ref()
                                .map(|paths| paths.each_ref().map(Option::as_deref)),
                            scope,
                            check,
                        )?;
                        #[cfg(test)]
                        if matches!(layout.scope, Scope::Worktree(_)) {
                            eprintln!(
                                "Git snapshot copied {} bytes and charged {} entries",
                                limits.bytes - import.remaining.bytes,
                                limits.entries - import.remaining.entries
                            );
                        }
                        if layout
                            .expected
                            .is_some_and(|tree| tree.len() != import.verified)
                        {
                            return Err(denied());
                        }
                        if layout.images.map(|path| path.is_some())
                            != import.selected.map(|id| id.is_some())
                        {
                            return Err(denied());
                        }
                        stage.selected_images = import.selected;
                        if let Some(manifest) = import.edits {
                            stage.edits = Some((manifest, destination.try_clone()?));
                        }
                        Ok((tree, metadata))
                    };
                if layout.edit_data {
                    let grant = format!("(A;;GRGW;;;{})S:(ML;;NW;;;LW)", stage.package.string()?);
                    relative::StagedObjects::with_acl(&grant, |edit| copy(Some(edit), objects))
                } else if layout.data_only {
                    // Permit directory traversal, but never load code from the
                    // working directory. Only separately pinned code gets GX.
                    let grant = format!("(A;;GR;;;{})", stage.package.string()?);
                    relative::StagedObjects::with_acl(&grant, |files| copy(None, files))
                } else {
                    copy(None, objects)
                }
            })?;
            let mut remaining = limits.entries;
            verify(source_dir, &tree, scope, &mut remaining, check)?;
            if let Some((link, copied)) = linked.zip(metadata.as_ref()) {
                link.verify(copied, &mut remaining, check)?;
            }
            relative::require_unnamed_stream(source_dir)?;
            // Reject aliases, absolute paths and short-name spellings. Do not
            // resolve the working directory again through the live host path.
            let mut entries = tree.as_slice();
            for part in layout.cwd.components() {
                let Component::Normal(name) = part else {
                    return Err(denied());
                };
                let selected = entries
                    .iter()
                    .find(|item| item.name == name)
                    .ok_or_else(denied)?;
                entries = selected.children.as_deref().ok_or_else(denied)?;
                if linked.is_some()
                    && entries
                        .iter()
                        .any(|item| item.name.eq_ignore_ascii_case(".git"))
                {
                    // A nearer repository appeared after discovery.
                    return Err(denied());
                }
                stage.cwd.push(name);
            }
            check()?;
            Ok(())
        })
    }

    /// For stdin-only tools the read-only stage contains the verified
    /// executable alone. Never import files from the caller's workspace.
    pub(super) fn empty(parent: &Path, package: super::token::Package) -> io::Result<Self> {
        Self::build(parent, package, None, None, |_| Ok(()))
    }

    fn build(
        parent: &Path,
        package: super::token::Package,
        source: Option<(&[File], Object)>,
        linked: Option<&Linked>,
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
        if let Some(linked) = linked {
            linked.exclude_stage(&parents, parent_id)?;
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

// This error is produced only while copying the exact root target
// directory. Project::build preserves the type only after successful cleanup.
#[derive(Debug)]
pub(super) struct BuildOutput {
    pub pin: File,
    source: io::Error,
}

impl std::fmt::Display for BuildOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not stage target ({})", self.source)
    }
}
impl std::error::Error for BuildOutput {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
struct Capacity;
impl std::fmt::Display for Capacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("snapshot entry or byte limit exceeded")
    }
}
impl std::error::Error for Capacity {}

fn capacity() -> io::Error {
    io::Error::new(io::ErrorKind::FileTooLarge, Capacity)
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
        return Err(capacity());
    }
    names.sort_unstable();
    Ok(names)
}

mod scope;
pub(super) use scope::{Scope, SearchRoots};

struct Import<'a> {
    objects: &'a relative::StagedObjects<'a>,
    files: &'a relative::StagedObjects<'a>,
    expected: Option<&'a Inventory>,
    verified: usize,
    writable: Option<&'a relative::StagedObjects<'a>>,
    path: PathBuf,
    edits: Option<Manifest>,
    create: Option<PathBuf>,
    remaining: Limits,
    buffer: Vec<u8>,
    selected: ImageSlots<Object>,
}

impl Import<'_> {
    fn copy_dir(
        &mut self,
        source: &File,
        destination: &File,
        depth: usize,
        selected: Option<ImageSlots<&Path>>,
        scope: &Scope<'_>,
        check: Check<'_>,
    ) -> io::Result<Vec<Item>> {
        if depth > self.remaining.depth {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // A hidden or system directory makes the entire subtree immutable.
        let inherited = self.writable;
        if inherited.is_some() && !edits::visible(&source.metadata()?) {
            self.writable = None;
        }
        let names = scope.select(source, &mut self.remaining.entries, check)?;
        let mut items = Vec::with_capacity(names.len());
        for name in names {
            check()?;
            let path = Path::new(&name);
            // Only follow the exact enumerated spelling, never a Win32 short
            // name or case alias. Remember the *copy* while its creation
            // handle is still open. A later name lookup cannot select a peer.
            // Stop comparing selectors when the subtree cannot contain a
            // requested image. Repeated stages share one copy, not a walk.
            let tail = selected.and_then(|paths| {
                let next = paths.map(|p| p.and_then(|path| path.strip_prefix(&name).ok()));
                next.iter().any(Option::is_some).then_some(next)
            });
            let mut handle = relative::open_source(source, path)?;
            let meta = handle.metadata()?;
            if scope.requires_directory(&name) && !meta.is_dir() {
                return Err(denied());
            }
            let modified = meta.modified()?;
            let bytes = meta.len();
            let track_path = self.edits.is_some() || self.expected.is_some();
            if track_path {
                self.path.push(path);
            }
            let expected = if let Some(tree) = self.expected {
                let digest = *tree.get(&self.path).ok_or_else(denied)?;
                if digest.is_some() != meta.is_file() {
                    return Err(denied());
                }
                self.verified += 1;
                digest
            } else {
                None
            };
            let children = if meta.is_dir() {
                if depth == self.remaining.depth {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let dest = self.objects.create(destination, path, true)?;
                let child = scope.child(&name)?;
                match self.copy_dir(&handle, &dest, depth + 1, tail, &child, check) {
                    Ok(children) => Some(children),
                    Err(source)
                        if scope.can_retry_target()
                            && name == "target"
                            && source.get_ref().is_some_and(|e| {
                                e.is::<Capacity>() || e.is::<crate::MultipleLinks>()
                            }) =>
                    {
                        #[cfg(test)]
                        eprintln!(
                            "Build output stopped the first snapshot with {} bytes and {} entries left",
                            self.remaining.bytes, self.remaining.entries
                        );
                        return Err(io::Error::new(
                            source.kind(),
                            BuildOutput {
                                pin: handle,
                                source,
                            },
                        ));
                    }
                    Err(error) => return Err(error),
                }
            } else if meta.is_file() {
                self.remaining.bytes = self
                    .remaining
                    .bytes
                    .checked_sub(bytes)
                    .ok_or_else(capacity)?;
                use sha2::{Digest, Sha256};
                let writable = self.writable.filter(|_| {
                    self.edits
                        .as_ref()
                        .is_some_and(|edits| edits.eligible(&self.path, &meta))
                });
                let mut out = writable
                    .unwrap_or(self.files)
                    .create(destination, path, false)?;
                let mut digest = (writable.is_some() || expected.is_some()).then(Sha256::new);
                let mut left = bytes;
                while left > 0 {
                    check()?;
                    let chunk = left.min(self.buffer.len() as u64) as usize;
                    handle.read_exact(&mut self.buffer[..chunk])?;
                    out.write_all(&self.buffer[..chunk])?;
                    if let Some(hash) = &mut digest {
                        hash.update(&self.buffer[..chunk]);
                    }
                    left -= chunk as u64;
                }
                if let Some(digest) = digest {
                    let digest = digest.finalize().into();
                    if let Some(expected) = expected {
                        if digest != expected {
                            return Err(denied());
                        }
                    } else {
                        self.edits.as_mut().ok_or_else(denied)?.record(
                            self.path.clone(),
                            (source, &handle),
                            (destination, &out),
                            digest,
                        )?;
                    }
                }
                if let Some(paths) = tail {
                    let id = identity(&out)?;
                    for (slot, rest) in self.selected.iter_mut().zip(paths) {
                        if rest.is_some_and(|path| path.as_os_str().is_empty()) {
                            *slot = Some(id);
                        }
                    }
                }
                None
            } else {
                return Err(denied());
            };
            if track_path {
                self.path.pop();
            }
            items.push(Item {
                name,
                handle,
                modified,
                bytes,
                children,
            });
        }
        if let (Some(output), Some(writable), Some(edits)) =
            (&self.create, self.writable, &mut self.edits)
            && output.parent() == Some(self.path.as_path())
        {
            check()?;
            if edits.reserve(output, source, destination, writable)? {
                self.remaining.entries = self
                    .remaining
                    .entries
                    .checked_sub(1)
                    .ok_or(io::ErrorKind::FileTooLarge)?;
            }
        }
        self.writable = inherited;
        Ok(items)
    }
}

fn verify(
    dir: &File,
    items: &[Item],
    scope: &Scope<'_>,
    remaining: &mut usize,
    check: Check<'_>,
) -> io::Result<()> {
    let current = scope.select(dir, remaining, check)?;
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
        if meta.is_dir() != item.children.is_some()
            || identity(&file)? != identity(&item.handle)?
            || meta.modified()? != item.modified
            || meta.len() != item.bytes
        {
            return Err(denied());
        }
        if let Some(children) = &item.children {
            verify(&file, children, &scope.child(name)?, remaining, check)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
