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
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;

use crate::boundary::{BoundaryRegion, PathAccess, RegionIdentity};

/// An ancestor the walk only passes through.
#[cfg(any(target_os = "linux", target_os = "android"))]
const TRAVERSE: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const TRAVERSE: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// A directory that is listed.
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// A file that is read. Non-blocking, so a FIFO swapped in cannot stall the open.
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
        File::from(self.fd)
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
}

impl TargetSelection {
    /// Chooses the region of `regions` that covers the canonical `location`.
    /// As in the shell's mount order, the last covering region wins, and a
    /// region whose path does not resolve covers nothing. `None` for a
    /// location that is not absolute.
    pub fn select(regions: &[BoundaryRegion], location: &Path) -> Option<Self> {
        if !location.is_absolute() {
            return None;
        }
        for region in regions.iter().rev() {
            let Ok(root) = region.path.canonicalize() else {
                continue;
            };
            if let Ok(relative) = location.strip_prefix(&root) {
                return Some(Self {
                    relative: relative.to_owned(),
                    root,
                    access: Some(region.access),
                    identity: region.identity,
                });
            }
        }
        let relative = location.strip_prefix("/").ok()?.to_owned();
        Some(Self {
            root: PathBuf::from("/"),
            relative,
            access: None,
            identity: None,
        })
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

    fn open_collecting(
        &self,
        before: &mut dyn FnMut(&Path),
        collect: Option<&mut Vec<Ancestor>>,
    ) -> io::Result<OpenedTarget> {
        let (parent, name, mut seen) = self.walk_collecting(before, collect)?;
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
    pub fn open_pass_through_observed(&self, before: &mut dyn FnMut(&Path)) -> io::Result<OwnedFd> {
        let (parent, name, mut seen) = self.walk_to_parent(before)?;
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
        let (parent, name, _) = self.walk_to_parent(before)?;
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
    fn walk_to_parent(
        &self,
        before: &mut dyn FnMut(&Path),
    ) -> io::Result<(Option<OwnedFd>, Option<OsString>, PathBuf)> {
        self.walk_collecting(before, None)
    }

    /// [`Self::walk_to_parent`], keeping a duplicate of every directory it passes
    /// from the region root on when `collect` is given.
    fn walk_collecting(
        &self,
        before: &mut dyn FnMut(&Path),
        mut collect: Option<&mut Vec<Ancestor>>,
    ) -> io::Result<(Option<OwnedFd>, Option<OsString>, PathBuf)> {
        let root = plain_names(&self.root)?;
        let relative = plain_names(&self.relative)?;
        let names: Vec<&OsStr> = root.iter().chain(&relative).copied().collect();
        let mut seen = PathBuf::from("/");
        let Some((last, ancestors)) = names.split_last() else {
            return Ok((None, None, seen));
        };
        before(&seen);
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
        if root.is_empty() {
            keep(&seen, &current)?;
        }
        for (index, name) in ancestors.iter().enumerate() {
            seen.push(name);
            before(&seen);
            current = rustix::fs::openat(&current, *name, TRAVERSE, Mode::empty())
                .map_err(|error| refusal(error, &seen))?;
            if index + 1 == root.len() {
                self.check_identity(&current)?;
            }
            if index + 1 >= root.len() {
                keep(&seen, &current)?;
            }
        }
        Ok((Some(current), Some((*last).to_owned()), seen))
    }

    fn check_identity(&self, fd: &OwnedFd) -> io::Result<()> {
        let Some(identity) = &self.identity else {
            return Ok(());
        };
        if identity.matches(&metadata_of(fd)?) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is not the directory this thread was given; refusing to open it",
                    self.root.display()
                ),
            ))
        }
    }
}

/// The type of the opened descriptor. A directory is reopened for listing
/// through its parent and must be the very directory that was found.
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

fn refusal(error: Errno, at: &Path) -> io::Error {
    if matches!(error, Errno::LOOP | Errno::NOTDIR) {
        changed(at)
    } else {
        io::Error::from(error)
    }
}

fn changed(at: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} is a symbolic link or not a directory where the checked path needs one; the path changed after it was checked, so it was not followed",
            at.display()
        ),
    )
}

/// Opens the directory `name` below `parent`, refusing a link.
///
/// # Errors
/// The I/O error of the open; a link is `PermissionDenied`.
pub fn open_child_directory(parent: &impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    rustix::fs::openat(parent, name, DIRECTORY, Mode::empty())
        .map_err(|error| refusal(error, Path::new(name)))
}

/// Opens the file `name` below `parent` for reading, refusing a link, without
/// blocking on a FIFO. The caller checks the type on the descriptor.
///
/// # Errors
/// The I/O error of the open; a link is `PermissionDenied`.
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
pub fn remove_child_file(parent: &impl AsFd, name: &OsStr) -> io::Result<()> {
    rustix::fs::unlinkat(parent, name, AtFlags::empty()).map_err(io::Error::from)
}

#[cfg(test)]
mod tests;
