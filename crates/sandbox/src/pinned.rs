//! Opens the file a boundary check approved, not the name it was approved under.
//!
//! A check that resolves symlinks and a later `open` of the same string are two
//! separate lookups. Anything that can rename or relink between them (a shell
//! the agent started, another process) makes the second lookup land somewhere
//! the first never judged. [`TargetSelection`] closes that gap: the check keeps
//! the canonical root of the region it chose and the plain names below it, and
//! [`TargetSelection::open`] walks them one `openat` at a time without following
//! a symlink. A name that became a link fails the open; the walk never reads a
//! path as a whole.
//!
//! The canonical path is only used to choose the destination and its access.
//! Nothing here canonicalizes again.
//!
//! Linux holds ancestors the walk only passes through with `O_PATH`, so a
//! directory with search permission but no read permission still lets a known
//! name through. macOS has no `O_PATH` that `openat` accepts for this, so every
//! ancestor is opened for reading there and an ancestor that cannot be read is
//! refused; there is no fallback to a path-based open.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use rustix::fs::{AtFlags, Mode, OFlags};
#[cfg(unix)]
use rustix::io::Errno;

use crate::boundary::{BoundaryRegion, BoundarySnapshot, PathAccess, RegionIdentity, resolve_root};

mod staged;
pub use staged::StagedEntry;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
#[cfg(windows)]
type OwnedFd = File;

#[cfg(unix)]
fn volume(path: &Path) -> io::Result<&Path> {
    path.is_absolute()
        .then(|| Path::new("/"))
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

#[cfg(windows)]
fn volume(path: &Path) -> io::Result<&Path> {
    path.ancestors()
        .last()
        .filter(|root| root.is_absolute())
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

/// An ancestor the walk only passes through.
#[cfg(any(target_os = "linux", target_os = "android"))]
const TRAVERSE: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const TRAVERSE: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// A directory that is listed.
#[cfg(unix)]
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// A file that is read. Non-blocking, so a FIFO swapped in cannot stall the open.
#[cfg(unix)]
const LEAF: OFlags = OFlags::RDONLY
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// What an opened target turned out to be, judged on the open descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    File,
    Directory,
    /// A FIFO, socket, device or link: never read or listed.
    Other,
}

/// A target opened through [`TargetSelection::open`].
#[derive(Debug)]
pub struct OpenedTarget {
    fd: OwnedFd,
    kind: TargetKind,
}

impl OpenedTarget {
    pub fn kind(&self) -> TargetKind {
        self.kind
    }

    pub fn into_fd(self) -> OwnedFd {
        self.fd
    }

    pub fn into_file(self) -> File {
        #[cfg(unix)]
        {
            File::from(self.fd)
        }
        #[cfg(windows)]
        {
            self.fd
        }
    }
}

/// A directory the walk to a target passed through inside the selected region,
/// held as a pass-through descriptor: it can be the base of `openat` and
/// `fstatat` but is not listed.
#[derive(Debug)]
pub struct Ancestor {
    path: PathBuf,
    fd: OwnedFd,
}

impl Ancestor {
    /// The canonical location of this directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn fd(&self) -> &OwnedFd {
        &self.fd
    }
}

/// The directory entry a change is made to: an open parent and one plain name.
/// The parent grants no access to any other entry of that directory.
#[derive(Debug)]
pub struct TargetEntry {
    parent: OwnedFd,
    name: OsString,
}

impl TargetEntry {
    pub fn parent(&self) -> &OwnedFd {
        &self.parent
    }

    pub fn name(&self) -> &OsStr {
        &self.name
    }
}

/// Where one access is made: the canonical root of the region that covers it
/// and the plain names below that root, with the access the region grants.
///
/// A location no region covers (one a reviewer approved) has the filesystem
/// root `/` as its root and no access of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSelection {
    root: PathBuf,
    relative: PathBuf,
    access: Option<PathAccess>,
    identity: Option<RegionIdentity>,
    /// The directories of the regions that take precedence over this one. A walk
    /// from the root down that reaches one of them under another name is refused.
    shadowing: Vec<Entry>,
}

/// A directory as the file system knows it: device and inode.
type Entry = (u64, u64);

/// The directory at `path` itself (a link is not followed), if there is one.
#[cfg(unix)]
fn entry_of(path: &Path) -> Option<Entry> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_dir)
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn entry_of(path: &Path) -> Option<Entry> {
    let directory = windows_security::relative::open_root(path).ok()?;
    windows_security::identity(&directory).ok()
}

/// The regions of one call, each resolved to its canonical root once.
///
/// A selection made through it names a canonical root that stays fixed for the
/// whole call, so a root swapped for a link midway cannot make a later
/// selection of the same call land elsewhere. As in the shell's mount order the
/// last covering region wins, and a region whose path does not resolve covers
/// nothing.
#[derive(Debug, Clone, Default)]
pub struct ResolvedRegions(Vec<ResolvedRegion>);

#[derive(Debug, Clone)]
struct ResolvedRegion {
    root: PathBuf,
    access: PathAccess,
    identity: Option<RegionIdentity>,
    /// The directory found at `root` when the regions were resolved.
    entry: Option<Entry>,
}

impl ResolvedRegions {
    /// Resolves each region path once, with the rules of [`BoundarySnapshot`]:
    /// a pinned root keeps its captured path and counts only while it matches.
    pub fn resolve(regions: &[BoundaryRegion]) -> Self {
        Self(
            regions
                .iter()
                .filter_map(|region| {
                    let root = resolve_root(&region.path, region.identity, region.fixed_root)?;
                    Some(ResolvedRegion {
                        entry: entry_of(&root),
                        root,
                        access: region.access,
                        identity: region.identity,
                    })
                })
                .collect(),
        )
    }

    /// The roots of a snapshot, which were resolved when it was taken; nothing is resolved again.
    pub fn from_snapshot(snapshot: &BoundarySnapshot) -> Self {
        Self(
            snapshot
                .regions()
                .iter()
                .map(|region| ResolvedRegion {
                    root: region.root.clone(),
                    access: region.access,
                    identity: region.identity,
                    entry: entry_of(&region.root),
                })
                .collect(),
        )
    }

    /// A single region at a root the caller already holds as canonical (a
    /// benchmark's recorded workspace); it is not resolved again.
    pub fn single(root: &Path, access: PathAccess) -> Self {
        Self(vec![ResolvedRegion {
            root: root.to_owned(),
            access,
            identity: None,
            entry: None,
        }])
    }

    /// The selection of the canonical `location`: below the last region that
    /// covers it, or below `/` with no access when none does. `None` for a
    /// location that is not absolute.
    ///
    /// Regions are chosen by name only. A location that passes through the
    /// directory of a region with precedence under another name (moved,
    /// relinked or respelled since the regions were resolved) gets no access
    /// at all: an identity match may only take access away, never let a path
    /// borrow the access of a region it is not declared under. Opening such a
    /// selection refuses that directory as well.
    pub fn select(&self, location: &Path) -> Option<TargetSelection> {
        if !location.is_absolute() {
            return None;
        }
        let by_name = self
            .0
            .iter()
            .rposition(|region| location.starts_with(&region.root));
        let later = by_name.map_or(0, |index| index + 1);
        let shadowing: Vec<Entry> = self.0[later..]
            .iter()
            .filter_map(|region| region.entry)
            .collect();
        let refused = !shadowing.is_empty()
            && location
                .ancestors()
                .filter_map(entry_of)
                .any(|entry| shadowing.contains(&entry));
        match by_name {
            Some(index) if !refused => Some(TargetSelection {
                root: self.0[index].root.clone(),
                relative: location.strip_prefix(&self.0[index].root).ok()?.to_owned(),
                access: Some(self.0[index].access),
                identity: self.0[index].identity,
                shadowing,
            }),
            _ => {
                let root = volume(location).ok()?;
                Some(TargetSelection {
                    root: root.to_owned(),
                    relative: location.strip_prefix(root).ok()?.to_owned(),
                    access: None,
                    identity: None,
                    shadowing: self.0.iter().filter_map(|region| region.entry).collect(),
                })
            }
        }
    }

    /// [`Self::select`] for a location whose own directory entry is looked at
    /// or changed. A location that is exactly a region root is selected from
    /// `/`, so that it has a parent directory to be an entry of; the access is
    /// still the region's.
    pub fn select_entry(&self, location: &Path) -> Option<TargetSelection> {
        let selection = self.select(location)?;
        let root = volume(location).ok()?;
        if selection.relative.as_os_str().is_empty() && selection.root != root {
            return Some(TargetSelection {
                root: root.to_owned(),
                relative: location.strip_prefix(root).ok()?.to_owned(),
                access: selection.access,
                identity: None,
                shadowing: selection.shadowing,
            });
        }
        Some(selection)
    }
}

impl TargetSelection {
    /// Chooses the region of `regions` that covers the canonical `location`.
    /// As in the shell's mount order, the last covering region wins, and a
    /// region whose path does not resolve covers nothing. `None` for a
    /// location that is not absolute.
    pub fn select(regions: &[BoundaryRegion], location: &Path) -> Option<Self> {
        ResolvedRegions::resolve(regions).select(location)
    }

    /// Selects `location` below `root` without resolving `root` again.
    ///
    /// For a root the caller already holds as canonical (a benchmark's recorded
    /// workspace, a store directory it just resolved): the region is that very
    /// path, so a link that replaced it since cannot move the selection
    /// elsewhere; opening then refuses the link. `None` when `location` is not
    /// an absolute path below `root` as written.
    pub fn select_within(root: &Path, access: PathAccess, location: &Path) -> Option<Self> {
        if !location.is_absolute() || !root.is_absolute() {
            return None;
        }
        let relative = location.strip_prefix(root).ok()?.to_owned();
        Some(Self {
            root: root.to_owned(),
            relative,
            access: Some(access),
            identity: None,
            shadowing: Vec::new(),
        })
    }

    /// The access the chosen region grants; `None` outside every region.
    pub fn access(&self) -> Option<PathAccess> {
        self.access
    }

    /// The canonical location this selection names.
    pub fn location(&self) -> PathBuf {
        self.root.join(&self.relative)
    }

    /// Opens the selected target without following any link, then judges its
    /// type on the descriptor. A directory is returned opened for listing.
    ///
    /// # Errors
    /// `NotFound` when a name is absent. Any link, or a name that is no longer
    /// a directory where one is needed, is refused as `PermissionDenied`.
    pub fn open(&self) -> io::Result<OpenedTarget> {
        self.open_observed(&mut |_| {})
    }

    /// [`Self::open`], calling `before` with the path of each component just
    /// before it is opened. This is how a test changes the filesystem between
    /// the selection and one specific open; production passes nothing.
    pub fn open_observed(&self, before: &mut dyn FnMut(&Path)) -> io::Result<OpenedTarget> {
        self.open_collecting(before, None)
    }

    /// [`Self::open`], also returning the directories the walk passed through
    /// from the region root down to the parent of the target, in that order.
    /// They are the very descriptors the walk used, so what is read through
    /// them belongs to the same path as the target. Empty when the target is
    /// the region root itself.
    ///
    /// # Errors
    /// As for [`Self::open`].
    pub fn open_with_ancestors(&self) -> io::Result<(OpenedTarget, Vec<Ancestor>)> {
        self.open_with_ancestors_observed(&mut |_| {})
    }

    /// [`Self::open_with_ancestors`] with the observer of [`Self::open_observed`].
    pub fn open_with_ancestors_observed(
        &self,
        before: &mut dyn FnMut(&Path),
    ) -> io::Result<(OpenedTarget, Vec<Ancestor>)> {
        let mut ancestors = Vec::new();
        let opened = self.open_collecting(before, Some(&mut ancestors))?;
        Ok((opened, ancestors))
    }

    #[cfg(unix)]
    fn open_collecting(
        &self,
        before: &mut dyn FnMut(&Path),
        collect: Option<&mut Vec<Ancestor>>,
    ) -> io::Result<OpenedTarget> {
        let (parent, name, mut seen) = self.walk_collecting(before, collect, false)?;
        let Some((parent, name)) = parent.zip(name) else {
            before(Path::new("/"));
            let fd = rustix::fs::open("/", LEAF, Mode::empty())
                .map_err(|e| refusal(e, Path::new("/")))?;
            return classify(fd, None);
        };
        seen.push(&name);
        before(&seen);
        let fd = rustix::fs::openat(&parent, &name, LEAF, Mode::empty())
            .map_err(|error| refusal(error, &seen))?;
        if self.relative.as_os_str().is_empty() {
            self.check_identity(&fd)?;
        }
        self.check_not_shadowed(&fd, &seen)?;
        classify(fd, Some((&parent, &name)))
    }

    /// Opens the selected directory as a pass-through descriptor: it can be the
    /// parent of `openat`, `mkdirat` and `unlinkat` calls but is not listed, so
    /// no read permission on it is needed on Linux (`O_PATH`).
    ///
    /// # Errors
    /// As for [`Self::open`]; a target that is not a directory fails.
    pub fn open_pass_through(&self) -> io::Result<OwnedFd> {
        self.open_pass_through_observed(&mut |_| {})
    }

    /// [`Self::open_pass_through`] with the observer of [`Self::open_observed`].
    #[cfg(unix)]
    pub fn open_pass_through_observed(&self, before: &mut dyn FnMut(&Path)) -> io::Result<OwnedFd> {
        let (parent, name, mut seen) = self.walk_to_parent(before, false)?;
        let Some((parent, name)) = parent.zip(name) else {
            before(Path::new("/"));
            return rustix::fs::open("/", TRAVERSE, Mode::empty())
                .map_err(|error| refusal(error, Path::new("/")));
        };
        seen.push(&name);
        before(&seen);
        let fd = rustix::fs::openat(&parent, &name, TRAVERSE, Mode::empty())
            .map_err(|error| refusal(error, &seen))?;
        if self.relative.as_os_str().is_empty() {
            self.check_identity(&fd)?;
        }
        self.check_not_shadowed(&fd, &seen)?;
        Ok(fd)
    }

    /// Opens the directory that holds the selected entry and returns it with
    /// the entry's name. The entry itself is not opened.
    ///
    /// # Errors
    /// As for [`Self::open`]; also when the selection has no name below its
    /// root to separate from the parent.
    pub fn open_entry(&self) -> io::Result<TargetEntry> {
        self.open_entry_observed(&mut |_| {})
    }

    /// [`Self::open_entry`] with the observer of [`Self::open_observed`].
    pub fn open_entry_observed(&self, before: &mut dyn FnMut(&Path)) -> io::Result<TargetEntry> {
        if self.relative.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the region root has no parent entry to change",
            ));
        }
        let (parent, name, _) = self.walk_to_parent(before, false)?;
        match parent.zip(name) {
            Some((parent, name)) => Ok(TargetEntry { parent, name }),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the filesystem root has no parent entry to change",
            )),
        }
    }

    /// [`Self::open_entry`], creating the directories that are missing between
    /// the region root and the entry. Each is made with `mkdirat` in the
    /// directory already held and opened again without following a link, so a
    /// name that is a link, or becomes one, is refused rather than followed.
    /// The region root and anything above it must exist.
    ///
    /// # Errors
    /// As for [`Self::open_entry`], and the error of a failed creation.
    pub fn open_entry_creating_parents_observed(
        &self,
        before: &mut dyn FnMut(&Path),
    ) -> io::Result<TargetEntry> {
        if self.relative.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the region root has no parent entry to change",
            ));
        }
        let (parent, name, _) = self.walk_to_parent(before, true)?;
        match parent.zip(name) {
            Some((parent, name)) => Ok(TargetEntry { parent, name }),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the filesystem root has no parent entry to change",
            )),
        }
    }

    /// Opens every component but the last as a traversal-only directory,
    /// checking the pinned identity where the region root ends. Returns the
    /// parent of the last component, that name, and the path walked so far.
    /// With `create`, a missing directory below the region root is made.
    fn walk_to_parent(
        &self,
        before: &mut dyn FnMut(&Path),
        create: bool,
    ) -> io::Result<(Option<OwnedFd>, Option<OsString>, PathBuf)> {
        self.walk_collecting(before, None, create)
    }

    /// [`Self::walk_to_parent`], keeping a duplicate of every directory it passes
    /// from the region root on when `collect` is given.
    fn walk_collecting(
        &self,
        before: &mut dyn FnMut(&Path),
        mut collect: Option<&mut Vec<Ancestor>>,
        create: bool,
    ) -> io::Result<(Option<OwnedFd>, Option<OsString>, PathBuf)> {
        let base = volume(&self.root)?;
        let root = plain_names(
            self.root
                .strip_prefix(base)
                .map_err(|_| io::ErrorKind::InvalidInput)?,
        )?;
        let relative = plain_names(&self.relative)?;
        let names: Vec<&OsStr> = root.iter().chain(&relative).copied().collect();
        let mut seen = base.to_owned();
        let Some((last, ancestors)) = names.split_last() else {
            return Ok((None, None, seen));
        };
        before(&seen);
        #[cfg(windows)]
        let mut current = windows_security::relative::open_root(base)?;
        #[cfg(unix)]
        let mut current = rustix::fs::open("/", TRAVERSE, Mode::empty())
            .map_err(|error| refusal(error, &seen))?;
        let mut keep = |path: &Path, fd: &OwnedFd| -> io::Result<()> {
            if let Some(list) = collect.as_deref_mut() {
                list.push(Ancestor {
                    path: path.to_owned(),
                    fd: fd.try_clone()?,
                });
            }
            Ok(())
        };
        self.check_not_shadowed(&current, &seen)?;
        if root.is_empty() {
            keep(&seen, &current)?;
        }
        for (index, name) in ancestors.iter().enumerate() {
            seen.push(name);
            before(&seen);
            #[cfg(windows)]
            {
                current = if create && index >= root.len() {
                    open_or_create_child_directory(&current, name)?
                } else {
                    open_child_directory(&current, name)?
                };
            }
            #[cfg(unix)]
            {
                let opened = match rustix::fs::openat(&current, *name, TRAVERSE, Mode::empty()) {
                    Err(Errno::NOENT) if create && index >= root.len() => {
                        // 0o777 under the umask, as `create_dir_all` makes directories.
                        match rustix::fs::mkdirat(&current, *name, Mode::from_raw_mode(0o777)) {
                            Ok(()) | Err(Errno::EXIST) => {}
                            Err(error) => return Err(io::Error::from(error)),
                        }
                        rustix::fs::openat(&current, *name, TRAVERSE, Mode::empty())
                    }
                    other => other,
                };
                current = opened.map_err(|error| refusal(error, &seen))?;
            }
            if index + 1 == root.len() {
                self.check_identity(&current)?;
            }
            // An ancestor above the selected root can also have been
            // replaced by a higher-priority directory since selection.
            self.check_not_shadowed(&current, &seen)?;
            if index + 1 >= root.len() {
                keep(&seen, &current)?;
            }
        }
        Ok((Some(current), Some((*last).to_owned()), seen))
    }

    /// Refuses a directory from the volume root down to the target that is the
    /// directory of a region with precedence, reached under another name since
    /// the selection was made.
    fn check_not_shadowed(&self, fd: &OwnedFd, path: &Path) -> io::Result<()> {
        if self.shadowing.is_empty() {
            return Ok(());
        }
        #[cfg(unix)]
        let entry = {
            use std::os::unix::fs::MetadataExt;
            let metadata = metadata_of(fd)?;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(windows)]
        let entry = windows_security::identity(fd)?;
        if self.shadowing.contains(&entry) {
            return Err(path_changed(format!(
                "{} is the directory of another sandbox region under a new name; refusing to open it",
                path.display()
            )));
        }
        Ok(())
    }

    fn check_identity(&self, fd: &OwnedFd) -> io::Result<()> {
        let Some(identity) = &self.identity else {
            return Ok(());
        };
        #[cfg(unix)]
        let matches = identity.matches(&metadata_of(fd)?);
        #[cfg(windows)]
        let matches = identity.matches_file(fd)?;
        if matches {
            Ok(())
        } else {
            Err(path_changed(format!(
                "{} is not the directory this thread was given; refusing to open it",
                self.root.display()
            )))
        }
    }
}

/// The type of the opened descriptor. A directory is reopened for listing
/// through its parent and must be the very directory that was found.
#[cfg(unix)]
fn classify(fd: OwnedFd, via: Option<(&OwnedFd, &OsStr)>) -> io::Result<OpenedTarget> {
    let metadata = metadata_of(&fd)?;
    let kind = if metadata.is_file() {
        TargetKind::File
    } else if metadata.is_dir() {
        TargetKind::Directory
    } else {
        TargetKind::Other
    };
    if kind != TargetKind::Directory {
        return Ok(OpenedTarget { fd, kind });
    }
    let Some((parent, name)) = via else {
        return Ok(OpenedTarget { fd, kind });
    };
    let listed = rustix::fs::openat(parent, name, DIRECTORY, Mode::empty())
        .map_err(|error| refusal(error, Path::new(name)))?;
    use std::os::unix::fs::MetadataExt;
    let again = metadata_of(&listed)?;
    if (again.dev(), again.ino()) != (metadata.dev(), metadata.ino()) {
        return Err(changed(Path::new(name)));
    }
    Ok(OpenedTarget {
        fd: listed,
        kind: TargetKind::Directory,
    })
}

#[cfg(unix)]
fn metadata_of(fd: &OwnedFd) -> io::Result<std::fs::Metadata> {
    File::from(fd.try_clone()?).metadata()
}

/// Names of a canonical absolute path. Anything else (`..`, `.`, a prefix) is
/// never part of one and is refused instead of interpreted.
fn plain_names(path: &Path) -> io::Result<Vec<&OsStr>> {
    path.components()
        .filter_map(|component| match component {
            Component::RootDir => None,
            Component::Normal(name) => Some(Ok(name)),
            _ => Some(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a canonical path", path.display()),
            ))),
        })
        .collect()
}

#[cfg(unix)]
fn refusal(error: Errno, at: &Path) -> io::Error {
    if matches!(error, Errno::LOOP | Errno::NOTDIR) {
        changed(at)
    } else {
        io::Error::from(error)
    }
}

fn changed(at: &Path) -> io::Error {
    path_changed(format!(
        "{} is a symbolic link or not a directory where the checked path needs one; the path changed after it was checked, so it was not followed",
        at.display()
    ))
}

/// The error of an open refused because the path no longer is what was
/// checked. It is `PermissionDenied`, and [`is_path_changed`] tells it from a
/// permission the file system itself denied.
#[derive(Debug)]
struct PathChanged(String);

impl std::fmt::Display for PathChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PathChanged {}

fn path_changed(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, PathChanged(message))
}

/// Whether `error` refused to follow a link or a changed name, as opposed to
/// any other failure of the open (a missing name, a denied permission).
pub fn is_path_changed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<PathChanged>())
}

/// Opens the directory `name` below `parent`, refusing a link.
///
/// # Errors
/// The I/O error of the open; a link is `PermissionDenied`.
#[cfg(unix)]
pub fn open_child_directory(parent: &impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    rustix::fs::openat(parent, name, DIRECTORY, Mode::empty())
        .map_err(|error| refusal(error, Path::new(name)))
}

/// Opens the file `name` below `parent` for reading, refusing a link, without
/// blocking on a FIFO. The caller checks the type on the descriptor.
///
/// # Errors
/// The I/O error of the open; a link is `PermissionDenied`.
#[cfg(unix)]
pub fn open_child_file(parent: &impl AsFd, name: &OsStr) -> io::Result<File> {
    rustix::fs::openat(parent, name, LEAF, Mode::empty())
        .map(File::from)
        .map_err(|error| refusal(error, Path::new(name)))
}

/// Opens the directory `name` below `parent` as a pass-through descriptor,
/// creating it first when it is absent. A link is never followed, and a name
/// that is not a directory fails. The descriptor is not for listing, so a
/// directory without read permission is still usable on Linux.
///
/// # Errors
/// The I/O error of the creation or open.
#[cfg(unix)]
pub fn open_or_create_child_directory(parent: &impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    match rustix::fs::mkdirat(parent, name, Mode::from_raw_mode(0o755)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(io::Error::from(error)),
    }
    rustix::fs::openat(parent, name, TRAVERSE, Mode::empty())
        .map_err(|error| refusal(error, Path::new(name)))
}

/// Creates the new file `name` below `parent`, failing when the name exists,
/// even as a link, and giving it the permission bits of `permissions`.
///
/// # Errors
/// The I/O error of the creation.
#[cfg(unix)]
pub fn create_child_file(
    parent: &impl AsFd,
    name: &OsStr,
    permissions: &std::fs::Permissions,
) -> io::Result<File> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = File::from(
        rustix::fs::openat(parent, name, flags, Mode::from_raw_mode(0o600))
            .map_err(io::Error::from)?,
    );
    file.set_permissions(std::fs::Permissions::from_mode(permissions.mode() & 0o777))?;
    Ok(file)
}

/// Removes the file `name` below `parent`, never following a link.
///
/// # Errors
/// The I/O error of the removal.
#[cfg(unix)]
pub fn remove_child_file(parent: &impl AsFd, name: &OsStr) -> io::Result<()> {
    rustix::fs::unlinkat(parent, name, AtFlags::empty()).map_err(io::Error::from)
}

/// What `name` is, judged without following it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildKind {
    File,
    Directory,
    Symlink,
    /// A FIFO, socket or device.
    Other,
}

/// The type, permission bits and size of one directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildStat {
    pub kind: ChildKind,
    /// The whole `st_mode`, which is what `std::fs::Permissions` holds.
    pub mode: u32,
    pub size: u64,
}

/// Looks at the entry `name` below `parent` without following it and without
/// needing any permission on the entry itself.
///
/// # Errors
/// The I/O error of the lookup; `NotFound` for an absent name.
#[cfg(unix)]
pub fn stat_child(parent: &impl AsFd, name: &OsStr) -> io::Result<ChildStat> {
    let stat =
        rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    let kind = match rustix::fs::FileType::from_raw_mode(stat.st_mode) {
        rustix::fs::FileType::RegularFile => ChildKind::File,
        rustix::fs::FileType::Directory => ChildKind::Directory,
        rustix::fs::FileType::Symlink => ChildKind::Symlink,
        _ => ChildKind::Other,
    };
    #[allow(clippy::unnecessary_cast)]
    let mode = stat.st_mode as u32;
    Ok(ChildStat {
        kind,
        mode,
        size: u64::try_from(stat.st_size).unwrap_or_default(),
    })
}

/// Everything the generation and entry rules of a credential store need to know about one
/// entry or directory, read without following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildMeta {
    pub kind: ChildKind,
    /// The whole `st_mode`.
    #[cfg(unix)]
    pub mode: u32,
    pub size: u64,
    #[cfg(unix)]
    pub uid: u32,
    #[cfg(unix)]
    pub nlink: u64,
    pub dev: u64,
    pub ino: u64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
}

#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
#[cfg(unix)]
fn meta_of(stat: &rustix::fs::Stat) -> ChildMeta {
    let kind = match rustix::fs::FileType::from_raw_mode(stat.st_mode) {
        rustix::fs::FileType::RegularFile => ChildKind::File,
        rustix::fs::FileType::Directory => ChildKind::Directory,
        rustix::fs::FileType::Symlink => ChildKind::Symlink,
        _ => ChildKind::Other,
    };
    ChildMeta {
        kind,
        mode: stat.st_mode as u32,
        size: u64::try_from(stat.st_size).unwrap_or_default(),
        uid: stat.st_uid as u32,
        nlink: stat.st_nlink as u64,
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
        ctime_sec: stat.st_ctime as i64,
        ctime_nsec: stat.st_ctime_nsec as i64,
        mtime_sec: stat.st_mtime as i64,
        mtime_nsec: stat.st_mtime_nsec as i64,
    }
}

/// [`stat_child`] with the owner, link count, identity and times as well.
///
/// # Errors
/// The I/O error of the lookup; `NotFound` for an absent name.
#[cfg(unix)]
pub fn stat_child_meta(parent: &impl AsFd, name: &OsStr) -> io::Result<ChildMeta> {
    rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map(|stat| meta_of(&stat))
        .map_err(io::Error::from)
}

/// What an open descriptor is.
///
/// # Errors
/// The I/O error of the `fstat`.
#[cfg(unix)]
pub fn stat_fd_meta(fd: &impl AsFd) -> io::Result<ChildMeta> {
    rustix::fs::fstat(fd)
        .map(|stat| meta_of(&stat))
        .map_err(io::Error::from)
}

/// The names in the directory `dir` (without `.` and `..`), read through the descriptor.
///
/// # Errors
/// The I/O error of the listing.
#[cfg(unix)]
pub fn list_directory_names(dir: &impl AsFd) -> io::Result<Vec<OsString>> {
    use std::os::unix::ffi::OsStringExt;
    let mut listing = rustix::fs::Dir::read_from(dir).map_err(io::Error::from)?;
    let mut names = Vec::new();
    while let Some(entry) = listing.read() {
        let entry = entry.map_err(io::Error::from)?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(OsString::from_vec(name.to_vec()));
        }
    }
    Ok(names)
}

/// A directory opened by walking its absolute path one component at a time from `/`, never
/// following a link: the descriptor, its own metadata and the metadata of every directory
/// above it (from the root down), each read on the very descriptor the walk used.
#[derive(Debug)]
pub struct PinnedDirectory {
    pub fd: OwnedFd,
    pub meta: ChildMeta,
    pub ancestors: Vec<ChildMeta>,
}

/// Opens the directory `path` without a lookup of the path as a whole. The path must be
/// absolute and made of plain names: no `.`, `..`, empty or link component is accepted.
///
/// # Errors
/// `InvalidInput` for a path that is not plain; a link or a non-directory on the way is the
/// path-changed error ([`is_path_changed`]); otherwise the I/O error of the open.
#[cfg(unix)]
pub fn open_absolute_directory(path: &Path) -> io::Result<PinnedDirectory> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path is not absolute",
        ));
    }
    let mut names = Vec::new();
    for component in components {
        match component {
            Component::Normal(name) => names.push(name.to_owned()),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the path has a component that is not a plain name",
                ));
            }
        }
    }
    let mut current = rustix::fs::open("/", DIRECTORY, Mode::empty()).map_err(io::Error::from)?;
    let mut ancestors = Vec::new();
    let mut seen = PathBuf::from("/");
    for name in &names {
        ancestors.push(stat_fd_meta(&current)?);
        seen.push(name);
        current = rustix::fs::openat(&current, name, DIRECTORY, Mode::empty())
            .map_err(|error| refusal(error, &seen))?;
    }
    let meta = stat_fd_meta(&current)?;
    Ok(PinnedDirectory {
        fd: current,
        meta,
        ancestors,
    })
}

/// The target a link `name` below `parent` holds, as written.
///
/// # Errors
/// The I/O error of the read; `InvalidInput` when `name` is not a link.
#[cfg(unix)]
pub fn read_child_link(parent: &impl AsFd, name: &OsStr) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    rustix::fs::readlinkat(parent, name, Vec::new())
        .map(|target| PathBuf::from(OsString::from_vec(target.into_bytes())))
        .map_err(io::Error::from)
}

/// Creates a new temporary file in `parent`, with owner-only permissions and a
/// name nothing else holds. The name is returned for [`rename_child`] and
/// [`remove_child_file`] in the same directory.
///
/// # Errors
/// The I/O error of the creation.
#[cfg(unix)]
pub fn create_temp_file(parent: &impl AsFd) -> io::Result<(File, OsString)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut last = Errno::EXIST;
    for _ in 0..64 {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let name = OsString::from(format!(
            ".tmp{}{:x}",
            &token[..8],
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match rustix::fs::openat(parent, &name, flags, Mode::from_raw_mode(0o600)) {
            Ok(fd) => return Ok((File::from(fd), name)),
            Err(Errno::EXIST) => last = Errno::EXIST,
            Err(error) => return Err(io::Error::from(error)),
        }
    }
    Err(io::Error::from(last))
}

/// Renames `from` to `to`, both entries of `parent`, replacing `to` itself (a
/// link is replaced, not followed).
///
/// # Errors
/// The I/O error of the rename.
#[cfg(unix)]
pub fn rename_child(parent: &impl AsFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
    rustix::fs::renameat(parent, from, parent, to).map_err(io::Error::from)
}

#[cfg(test)]
mod shadowing_tests;
#[cfg(all(test, unix))]
mod tests;
