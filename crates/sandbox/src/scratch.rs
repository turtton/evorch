//! Disk-backed temporary command directories.
//!
//! A [`ScratchRoot`] keeps one private directory per name under a fixed parent,
//! so a caller can give shells the same `TMPDIR` across sandboxes and restarts.
//! Sandboxes without a configured directory fall back to a private one of their own.
//!
//! Neither path scans or recursively deletes on the caller's thread. Removal
//! renames the tree aside, which frees its path at once. One process-wide,
//! stoppable worker discovers pending work from validated roots' `.trash-*`
//! entries; notifications are only rescan hints, never the deletion inventory.

use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod cleanup;
#[cfg(target_os = "macos")]
mod generation;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows::ensure_layout;
#[cfg(windows)]
use windows::{cleanup, is_private, managed, private_dir, read_marker};
#[cfg(unix)]
mod managed;
mod marker;
pub use cleanup::{request_orphan_scratch_cleanup, resume_scratch_cleanup, stop_scratch_cleanup};
pub(crate) use managed::Lease;

/// Shared parent for managed scratch and attachment roots. The orphan
/// collector scans this same location. Only the per-owner children are private.
pub fn base() -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from("/var/tmp")
    }
    #[cfg(windows)]
    {
        std::env::temp_dir()
    }
}

#[cfg(unix)]
pub(crate) fn scope_path(base: &Path, scope: &str) -> PathBuf {
    base.join(format!("evo-{}-{scope}", euid()))
}
#[cfg(windows)]
pub(crate) fn scope_path(base: &Path, scope: &str) -> PathBuf {
    base.join(format!("evo-user-{scope}"))
}

#[cfg(unix)]
fn temporary(base: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(base)
}
#[cfg(windows)]
use windows::temporary;

const TRASH_PREFIX: &str = ".trash-";
/// Records which ownership root a fixed parent belongs to. Dot-prefixed, so
/// [`ScratchRoot::dir`] never names it and sweeps never treat it as a directory.
const IDENTITY_MARKER: &str = ".owner";

/// What [`ScratchRoot::remove_bounded`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedRemoval {
    /// Entries actually unlinked by this call.
    pub removed_entries: usize,
    /// The directory is gone from disk.
    pub complete: bool,
}

fn with_path(error: io::Error, path: &Path) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// Unlink one entry, counting it. An entry that vanished meanwhile is not an error
/// and not counted; any other failure is.
fn unlink(
    path: &Path,
    remove: impl FnOnce(&Path) -> io::Result<()>,
    progress: &mut BoundedRemoval,
) -> io::Result<()> {
    match remove(path) {
        Ok(()) => {
            progress.removed_entries += 1;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(with_path(error, path)),
    }
}

/// A failed [`ScratchRoot::remove_bounded`]: what it had unlinked when it stopped.
#[derive(Debug)]
pub struct BoundedError {
    /// Entries unlinked before the failure; they are gone and count against a budget.
    pub removed_entries: usize,
    pub source: io::Error,
}

impl std::fmt::Display for BoundedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} (after removing {} entries)",
            self.source, self.removed_entries
        )
    }
}

impl std::error::Error for BoundedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Private per-name scratch directories under one parent directory.
#[derive(Debug)]
pub struct ScratchRoot {
    parent: PathBuf,
    ephemeral: Option<cleanup::Identity>,
    /// The full identity a fixed parent's marker must hold. The parent name carries
    /// only a short prefix of it, so two identities can share a parent.
    identity: Option<String>,
    managed: Option<marker::Format>,
    lease: std::sync::Mutex<Option<managed::Lease>>,
}

impl ScratchRoot {
    /// `/var/tmp/evo-<uid>-<scope>`. Nothing is created before [`Self::prepare`].
    ///
    /// `scope` is a short, path-safe prefix of `identity`. The first `prepare` writes
    /// `identity` into the parent; every later use fails closed when the parent holds a
    /// different one, so two identities whose scopes collide never share a parent.
    ///
    /// # Errors
    /// Rejects a `scope` that is not a short ASCII alphanumeric name.
    pub fn fixed(scope: &str, identity: &str) -> io::Result<Self> {
        check_scope(scope)?;
        Ok(Self::at(scope_path(&base(), scope)).identified(identity))
    }

    /// A fixed root whose directory can be reclaimed after its owner disappears.
    /// [`Self::prepare`] marks the directory, also when it already existed unmarked.
    pub fn fixed_for_owner(scope: &str, identity: &str, owner: &Path) -> io::Result<Self> {
        Self::fixed_for_owner_in(&base(), scope, identity, owner)
    }

    /// [`Self::fixed_for_owner`] under a caller-chosen base instead of `/var/tmp`,
    /// such as a test's temporary directory.
    pub fn fixed_for_owner_in(
        base: &Path,
        scope: &str,
        identity: &str,
        owner: &Path,
    ) -> io::Result<Self> {
        check_scope(scope)?;
        let digest = marker::owner_digest(owner.as_os_str().as_encoded_bytes());
        if identity != digest || !digest.starts_with(scope) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a marked scratch root's scope and identity must derive from its owner",
            ));
        }
        let mut root = Self::at(scope_path(base, scope)).identified(identity);
        root.managed = Some(marker::Format::new(marker::Kind::Fixed, Some(owner)));
        Ok(root)
    }

    fn identified(mut self, identity: &str) -> Self {
        self.identity = Some(identity.to_owned());
        self
    }

    /// A caller-chosen parent, such as a test's temporary directory.
    pub fn at(parent: PathBuf) -> Self {
        Self {
            parent,
            ephemeral: None,
            identity: None,
            managed: None,
            lease: std::sync::Mutex::default(),
        }
    }

    /// A new randomly named parent under `/var/tmp`, removed when this value drops.
    ///
    /// # Errors
    /// Propagates directory creation failures.
    pub fn ephemeral() -> io::Result<Self> {
        Self::ephemeral_in(&base())
    }

    fn ephemeral_in(base: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        let directory = temporary(base, &format!("evo-{}-", euid()))?;
        #[cfg(windows)]
        let directory = temporary(base, "evo-user-")?;
        let lease = managed::Lease::acquire(directory.path())?;
        lease.mark(
            directory.path(),
            &marker::Format::new(marker::Kind::Ephemeral, None),
        )?;
        let identity = cleanup::created_identity(directory.path())?;
        Ok(Self {
            parent: directory.keep(),
            ephemeral: Some(identity),
            identity: None,
            managed: None,
            lease: std::sync::Mutex::new(Some(lease)),
        })
    }

    pub fn parent(&self) -> &Path {
        &self.parent
    }

    /// The directory for `name`, whether or not it exists.
    ///
    /// On macOS the path carries this process's ownership generation of `name`
    /// (ADR 0052): the first call reserves one newer than any on disk, and
    /// [`Self::prepare`] keeps it unless a later owner took over meanwhile.
    ///
    /// # Errors
    /// Rejects names that are not one plain, visible path component.
    pub fn dir(&self, name: &str) -> io::Result<PathBuf> {
        check_name(name)?;
        #[cfg(target_os = "macos")]
        return generation::current(&self.parent, name);
        #[cfg(not(target_os = "macos"))]
        Ok(self.parent.join(name))
    }

    /// The scratch name a directory entry of the parent holds: the entry itself,
    /// or on macOS the entry without its ownership generation.
    pub fn name_of_entry(entry: &str) -> &str {
        #[cfg(target_os = "macos")]
        return generation::base(entry);
        #[cfg(not(target_os = "macos"))]
        entry
    }

    /// Every directory entry that holds `name`: the one path elsewhere, and on
    /// macOS each generation on disk. A listed path need not exist.
    fn entries(&self, name: &str) -> io::Result<Vec<PathBuf>> {
        check_name(name)?;
        #[cfg(target_os = "macos")]
        return Ok(generation::existing(&self.parent, name)?
            .into_iter()
            .map(|(_, path)| path)
            .collect());
        #[cfg(not(target_os = "macos"))]
        Ok(vec![self.parent.join(name)])
    }

    /// Whether a directory of `name` exists, without following a link.
    ///
    /// # Errors
    /// Fails when the path cannot be examined (a loop, a permission error, ...).
    pub fn exists(&self, name: &str) -> io::Result<bool> {
        for entry in self.entries(name)? {
            match entry.symlink_metadata() {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    /// Create `name`'s directory, with the private HOME layout sandboxes mount.
    ///
    /// # Errors
    /// Fails when the parent is not a private directory owned by the current user.
    pub fn prepare(&self, name: &str) -> io::Result<PathBuf> {
        check_name(name)?;
        // Serialize first creation and hold the shared directory-FD lock for this value's life.
        let mut lease = self
            .lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        private_dir(&self.parent)?;
        if lease.is_none() {
            *lease = Some(managed::Lease::acquire(&self.parent)?);
        }
        let held = lease.as_ref().expect("lease acquired");
        held.validate(&self.parent)?;
        self.check_identity(true)?;
        // Reaching here proves the parent is this owner's: this call created or
        // initialized it, or its identity marker was already there and matched.
        if let Some(format) = &self.managed {
            held.mark(&self.parent, format)?;
        }
        #[cfg(target_os = "macos")]
        let (dir, detached) = self.take_generation(name)?;
        #[cfg(not(target_os = "macos"))]
        let (dir, detached) = (self.parent.join(name), false);
        private_dir(&dir)?;
        ensure_layout(&dir)?;
        drop(lease);
        // The collector takes the lease itself.
        if detached {
            self.wake_cleanup();
        }
        Ok(dir)
    }

    /// This process's generation of `name`, cloned from an earlier owner's when
    /// it is taken now; the earlier generations are detached for deletion.
    /// Returns the directory and whether an earlier generation was detached.
    #[cfg(target_os = "macos")]
    fn take_generation(&self, name: &str) -> io::Result<(PathBuf, bool)> {
        let stage = self.parent.join(format!(
            ".stage-{}-{}",
            std::process::id(),
            generation::entry(name, 0)
        ));
        let taken = match generation::take(&self.parent, name, &stage) {
            Ok(taken) => taken,
            Err(error) => {
                let _ = self.detach(&stage);
                return Err(error);
            }
        };
        let mut detached = false;
        for earlier in &taken.earlier {
            detached |= self.detach(earlier)?;
        }
        Ok((taken.dir, detached))
    }

    /// Free `name`'s path now and delete its contents in the background.
    /// Returns whether a directory existed.
    ///
    /// # Errors
    /// Fails when the parent is not a private directory owned by the current user.
    pub fn discard(&self, name: &str) -> io::Result<bool> {
        let removed = self.discard_deferred(name)?;
        if removed {
            self.wake_cleanup();
        }
        Ok(removed)
    }

    /// Detach only; the caller must call purge_trash after releasing its gates.
    pub fn discard_deferred(&self, name: &str) -> io::Result<bool> {
        let entries = self.entries(name)?;
        if !self.owned_parent()? {
            return Ok(false);
        }
        let mut removed = false;
        for entry in entries {
            removed |= self.detach(&entry)?;
        }
        Ok(removed)
    }

    /// Moves the entry `dir` of the parent into a trash name, freeing its path.
    /// Returns whether it existed.
    fn detach(&self, dir: &Path) -> io::Result<bool> {
        match dir.symlink_metadata() {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        #[cfg(windows)]
        let trash = self
            .parent
            .join(format!("{TRASH_PREFIX}{}", uuid::Uuid::new_v4()));
        #[cfg(unix)]
        let trash = tempfile::Builder::new()
            .prefix(TRASH_PREFIX)
            .tempdir_in(&self.parent)?
            .keep();
        match fs::rename(dir, &trash) {
            Ok(()) => Ok(true),
            Err(error) => {
                #[cfg(unix)]
                let _ = fs::remove_dir(&trash);
                if error.kind() == io::ErrorKind::NotFound {
                    Ok(false)
                } else {
                    Err(error)
                }
            }
        }
    }

    /// Delete `name`'s tree in place, entry by entry, without following links, and
    /// report what was actually removed. At most `max_entries` entries (files,
    /// links, directories) are unlinked; a tree that does not fit stays on disk, partly
    /// emptied, and the next call continues with what is left. `complete` is true only
    /// after the directory itself was unlinked (or never existed).
    ///
    /// Unlike [`Self::discard`], nothing is handed to a background worker: the answer
    /// is the state of the disk. Use it where a caller must know a deletion happened.
    ///
    /// # Errors
    /// Fails when the parent is not a private directory of this user, or on the first
    /// unlink / read error other than "not found" (the path is in the message). The
    /// entries removed before it stay removed, and [`BoundedError::removed_entries`]
    /// says how many, so the caller can charge them to its budget.
    pub fn remove_bounded(
        &self,
        name: &str,
        max_entries: usize,
    ) -> Result<BoundedRemoval, BoundedError> {
        let mut progress = BoundedRemoval {
            removed_entries: 0,
            complete: true,
        };
        match self.remove_bounded_into(name, max_entries, &mut progress) {
            Ok(()) => Ok(progress),
            Err(source) => Err(BoundedError {
                removed_entries: progress.removed_entries,
                source,
            }),
        }
    }

    fn remove_bounded_into(
        &self,
        name: &str,
        max_entries: usize,
        progress: &mut BoundedRemoval,
    ) -> io::Result<()> {
        let entries = self.entries(name)?;
        if !self.owned_parent()? {
            return Ok(());
        }
        for dir in entries {
            self.remove_entry_bounded(dir, max_entries, progress)?;
            if !progress.complete {
                return Ok(());
            }
        }
        Ok(())
    }

    fn remove_entry_bounded(
        &self,
        dir: PathBuf,
        max_entries: usize,
        progress: &mut BoundedRemoval,
    ) -> io::Result<()> {
        #[cfg(windows)]
        if let Err(error) = windows::reject_reparse(&dir)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error);
        }
        match dir.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(with_path(error, &dir)),
            // A link or file where the directory belongs: remove that entry itself.
            Ok(meta) if !meta.is_dir() => {
                if progress.removed_entries >= max_entries {
                    progress.complete = false;
                    return Ok(());
                }
                unlink(&dir, |path| fs::remove_file(path), progress)?;
                return Ok(());
            }
            Ok(_) => {}
        }
        #[cfg(windows)]
        let mut pins = vec![windows_security::open_private(&dir)?];
        let mut stack = vec![(
            dir.clone(),
            fs::read_dir(&dir).map_err(|e| with_path(e, &dir))?,
        )];
        while let Some((path, entries)) = stack.last_mut() {
            match entries.next() {
                Some(Ok(entry)) => {
                    if progress.removed_entries >= max_entries {
                        progress.complete = false;
                        return Ok(());
                    }
                    let child = entry.path();
                    // `file_type` does not follow links: a link is removed, never entered.
                    let kind = entry.file_type().map_err(|e| with_path(e, &child))?;
                    #[cfg(windows)]
                    windows::reject_reparse(&child)?;
                    if kind.is_dir() {
                        #[cfg(windows)]
                        pins.push(windows_security::open_private(&child)?);
                        let reader = fs::read_dir(&child).map_err(|e| with_path(e, &child))?;
                        stack.push((child, reader));
                    } else {
                        unlink(&child, |path| fs::remove_file(path), progress)?;
                    }
                }
                Some(Err(error)) => return Err(with_path(error, path)),
                None => {
                    if progress.removed_entries >= max_entries {
                        progress.complete = false;
                        return Ok(());
                    }
                    let path = path.clone();
                    stack.pop();
                    #[cfg(windows)]
                    pins.pop();
                    unlink(&path, |path| fs::remove_dir(path), progress)?;
                }
            }
        }
        Ok(())
    }

    /// Names of the existing directories, excluding trees already discarded.
    ///
    /// # Errors
    /// Propagates directory read failures other than a missing parent.
    pub fn names(&self) -> io::Result<Vec<String>> {
        if !self.owned_parent()? {
            return Ok(Vec::new());
        }
        let mut names: Vec<String> = fs::read_dir(&self.parent)?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|entry| !entry.starts_with(TRASH_PREFIX))
            .map(|entry| Self::name_of_entry(&entry).to_owned())
            .filter(|name| check_name(name).is_ok())
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Queue deletion of trees discarded by processes that exited before deleting them.
    ///
    /// # Errors
    /// Propagates directory read failures other than a missing parent.
    pub fn purge_trash(&self) -> io::Result<()> {
        if !self.owned_parent()? {
            return Ok(());
        }
        self.wake_cleanup();
        Ok(())
    }

    fn wake_cleanup(&self) {
        if let Err(error) = cleanup::service().wake_root(self) {
            tracing::warn!(%error, parent = %self.parent.display(), "scratch collector wake failed");
        }
    }

    fn owned_parent(&self) -> io::Result<bool> {
        match fs::symlink_metadata(&self.parent) {
            Ok(meta) if is_private(&meta) => {
                let mut lease = self
                    .lease
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if lease.is_none() {
                    *lease = Some(managed::Lease::acquire(&self.parent)?);
                }
                lease
                    .as_ref()
                    .expect("lease acquired")
                    .validate(&self.parent)?;
                self.check_identity(false)
            }
            Ok(_) => Err(not_private()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl ScratchRoot {
    fn has_visible_entries(&self) -> io::Result<bool> {
        for entry in fs::read_dir(&self.parent)? {
            if !entry?.file_name().as_encoded_bytes().starts_with(b".") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the parent is this root's, failing when it is another identity's.
    /// `create` claims a parent without an identity marker (atomically, so concurrent
    /// first users agree); otherwise such a parent is not this root's yet and reads as
    /// absent. A directory only appears under a parent after its marker, so an unmarked
    /// parent holds nothing, and a colliding root can never delete what its owner is
    /// about to create. The one exception is a collector-managed parent that already
    /// holds visible entries: it predates the markers, so `create` refuses it instead of
    /// claiming it, and every other call reads it as absent. The parent is private to this user, so only
    /// this user's processes write the marker.
    fn check_identity(&self, create: bool) -> io::Result<bool> {
        let Some(identity) = &self.identity else {
            return Ok(true);
        };
        let marker = self.parent.join(IDENTITY_MARKER);
        let matches = |found: &str| -> io::Result<bool> {
            if found == identity {
                Ok(true)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} belongs to another ownership root (scratch scope collision)",
                        self.parent.display()
                    ),
                ))
            }
        };
        match read_marker(&marker) {
            Ok(found) => return matches(&found),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(false);
                }
                // A collector-managed parent holding contents without an identity marker
                // is older than the markers: nothing proves whose they are, so it is
                // neither claimed nor marked, and is refused rather than used.
                let managed = self.managed.is_some();
                if managed && self.has_visible_entries()? {
                    // A concurrent first user writes its marker before any entry, so
                    // the entries may be its own: read the marker once more first.
                    match read_marker(&marker) {
                        Ok(found) => return matches(&found),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(with_path(error, &marker)),
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "{} holds entries but no ownership marker; remove it to start afresh",
                            self.parent.display()
                        ),
                    ));
                }
            }
            Err(error) => return Err(with_path(error, &marker)),
        }
        let mut staged = crate::private_temp_file(&self.parent)?;
        io::Write::write_all(&mut staged, identity.as_bytes())?;
        match staged.persist_noclobber(&marker) {
            Ok(_) => Ok(true),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                matches(&read_marker(&marker).map_err(|error| with_path(error, &marker))?)
            }
            Err(error) => Err(with_path(error.error, &marker)),
        }
    }
}

#[cfg(unix)]
fn read_marker(path: &Path) -> io::Result<String> {
    use rustix::fs::{Mode, OFlags, open};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    read_marker_fd(fd)
}

#[cfg(unix)]
fn read_marker_fd(fd: std::os::fd::OwnedFd) -> io::Result<String> {
    let metadata = rustix::fs::fstat(&fd)?;
    if metadata.st_uid != euid()
        || rustix::fs::FileType::from_raw_mode(metadata.st_mode)
            != rustix::fs::FileType::RegularFile
    {
        return Err(not_private());
    }
    io::read_to_string(io::Read::take(fs::File::from(fd), 4096))
}

impl Drop for ScratchRoot {
    fn drop(&mut self) {
        if let Some(expected) = self.ephemeral {
            #[cfg(windows)]
            self.lease
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            cleanup::service().request_exact(&self.parent, expected);
        }
    }
}

#[cfg(unix)]
#[derive(Debug)]
pub(super) struct Scratch {
    path: PathBuf,
    identity: cleanup::Identity,
    _lease: managed::Lease,
    /// Declared last so the directory outlives the lease and the exact-removal request.
    #[cfg(test)]
    _base: Option<tempfile::TempDir>,
}

#[cfg(unix)]
impl Scratch {
    pub(super) fn new() -> io::Result<Self> {
        Self::new_in(&base())
    }

    fn new_in(base: &Path) -> io::Result<Self> {
        let directory = temporary(base, "evo-")?;
        let lease = managed::Lease::acquire(directory.path())?;
        lease.mark(
            directory.path(),
            &marker::Format::new(marker::Kind::Standalone, None),
        )?;
        ensure_layout(directory.path())?;
        let identity = cleanup::created_identity(directory.path())?;
        let path = directory.keep();
        Ok(Self {
            path,
            identity,
            _lease: lease,
            #[cfg(test)]
            _base: None,
        })
    }

    /// A scratch under a temporary directory that goes away with it, instead of `/var/tmp`.
    #[cfg(test)]
    pub(super) fn in_temporary_base() -> io::Result<Self> {
        let base = tempfile::tempdir()?;
        let mut scratch = Self::new_in(base.path())?;
        scratch._base = Some(base);
        Ok(scratch)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for Scratch {
    fn drop(&mut self) {
        cleanup::service().request_exact(&self.path, self.identity);
    }
}

/// Let the orphan collector reclaim an attachments root once `owner` is gone. `directory`
/// is an already validated private directory; an existing marker is left as it is.
#[cfg(unix)]
pub(crate) fn mark_attachments(directory: impl std::os::fd::AsFd, owner: &Path) -> io::Result<()> {
    marker::Format::new(marker::Kind::Attachments, Some(owner)).ensure(directory)?;
    Ok(())
}

/// Keep HOME and Cargo's lock directory on disk.
#[cfg(unix)]
pub(super) fn ensure_layout(dir: &Path) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = open(dir, flags, Mode::empty())?;
    // Shells can replace HOME entries between commands. Never let layout
    // preparation create host directories through such a link.
    for name in ["home", ".cargo"] {
        match mkdirat(&fd, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        fd = openat(&fd, name, flags, Mode::empty())?;
    }
    Ok(())
}

/// Accepts only a name that is one plain, visible path component.
fn check_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 128
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "scratch directory names must be plain ASCII path components",
        ));
    }
    #[cfg(windows)]
    windows::component(name)?;
    Ok(())
}

fn check_scope(scope: &str) -> io::Result<()> {
    if scope.is_empty()
        || scope.len() > 64
        || !scope.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "scratch scope must be 1-64 ASCII alphanumeric characters",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<bool> {
    let created = match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error),
    };
    if is_private(&fs::symlink_metadata(path)?) {
        Ok(created)
    } else {
        Err(not_private())
    }
}

#[cfg(unix)]
fn is_private(meta: &fs::Metadata) -> bool {
    meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o077 == 0
}

fn not_private() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "scratch directory must be private and owned by the current user",
    )
}

#[cfg(all(test, unix))]
thread_local! {
    /// Lets a test see the directories it created as another user's.
    static EUID_OVERRIDE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

#[cfg(unix)]
pub(crate) fn euid() -> u32 {
    #[cfg(test)]
    if let Some(uid) = EUID_OVERRIDE.with(std::cell::Cell::get) {
        return uid;
    }
    rustix::process::geteuid().as_raw()
}

/// Run `f` on this thread as if the effective uid were `uid`.
#[cfg(all(test, unix))]
pub(crate) fn as_euid<T>(uid: u32, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<u32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            EUID_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(EUID_OVERRIDE.with(|cell| cell.replace(Some(uid))));
    f()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn scratch_is_private_disk_backed_and_cleanup_never_follows_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let scratch = Scratch::new().unwrap();
        assert!(scratch.path().starts_with("/var/tmp"));
        assert_eq!(
            fs::metadata(scratch.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let outside = tempfile::tempdir().unwrap();
        let protected = outside.path().join("keep");
        fs::write(&protected, "keep").unwrap();
        fs::create_dir(scratch.path().join("nested")).unwrap();
        fs::write(scratch.path().join("nested/file"), "remove").unwrap();
        symlink(outside.path(), scratch.path().join("external")).unwrap();
        cleanup::remove_for_test(scratch.path()).unwrap();
        assert!(!scratch.path().exists());
        assert_eq!(fs::read_to_string(protected).unwrap(), "keep");
    }

    // Given: a fixed scope / When: deriving the parent / Then: it is per-user, per-scope and lazy
    #[test]
    fn fixed_parent_is_derived_from_uid_and_scope_without_creating_it() {
        let root = ScratchRoot::fixed("abc123", "abc123full").unwrap();
        assert_eq!(
            root.parent(),
            Path::new(&format!("/var/tmp/evo-{}-abc123", euid()))
        );
        assert_ne!(
            root.parent(),
            ScratchRoot::fixed("other", "otherfull").unwrap().parent()
        );
        for scope in ["", "../x", "a/b", "dot.ted"] {
            assert!(ScratchRoot::fixed(scope, "id").is_err(), "{scope}");
        }
        for name in ["", ".hidden", "a/b", "..", "white space"] {
            assert!(root.dir(name).is_err(), "{name}");
        }
    }

    // Given: a prepared directory with files / When: discarding it / Then: the path is free
    // at once, a later prepare starts empty, and the parent stays private
    #[test]
    fn discard_frees_the_path_immediately_and_prepare_recreates_it_empty() {
        let base = tempfile::tempdir().unwrap();
        let root = ScratchRoot::at(base.path().join("scratch"));
        let dir = root.prepare("t-thread").unwrap();
        assert!(dir.join("home/.cargo").is_dir());
        assert_eq!(
            fs::metadata(root.parent()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(dir.join("file"), "old").unwrap();
        assert_eq!(root.names().unwrap(), vec!["t-thread".to_owned()]);
        assert!(root.discard("t-thread").unwrap());
        assert!(!dir.exists());
        assert!(root.names().unwrap().is_empty());
        assert!(!root.discard("t-thread").unwrap());
        let again = root.prepare("t-thread").unwrap();
        assert_eq!(again, dir);
        assert!(!again.join("file").exists());
    }

    // Given: two identities whose scopes (and so parents) collide / When: the second uses
    // the parent / Then: it fails closed and never touches the first one's directories;
    // the same identity keeps sharing, and the marker is not a directory name
    #[test]
    fn parent_shared_by_colliding_identities_is_refused() {
        let base = tempfile::tempdir().unwrap();
        let parent = base.path().join("scratch");
        let root = |identity: &str| ScratchRoot::at(parent.clone()).identified(identity);
        let (first, same, other) = (root("first"), root("first"), root("other"));
        assert!(first.names().unwrap().is_empty(), "no parent yet is fine");
        let dir = first.prepare("thread").unwrap();
        fs::write(dir.join("file"), "keep").unwrap();
        assert_eq!(same.prepare("thread").unwrap(), dir);
        assert_eq!(same.names().unwrap(), vec!["thread".to_owned()]);

        assert!(other.prepare("thread").is_err());
        assert!(other.prepare("elsewhere").is_err());
        assert!(other.names().is_err());
        assert!(other.discard("thread").is_err());
        assert!(other.remove_bounded("thread", usize::MAX).is_err());
        assert!(other.purge_trash().is_err());
        assert_eq!(fs::read_to_string(dir.join("file")).unwrap(), "keep");
        assert!(!parent.join("elsewhere").exists());

        let marker = parent.join(IDENTITY_MARKER);
        fs::remove_file(&marker).unwrap();
        std::os::unix::fs::symlink(base.path(), &marker).unwrap();
        assert!(
            first.prepare("thread").is_err(),
            "a linked marker is refused"
        );
    }

    // Given: root A created the parent but has not published its marker yet / When: a
    // colliding root B cleans up, then A finishes preparing / Then: B changes nothing
    // while the parent is unmarked, and is refused once A owns it, so A's directory
    // survives every interleaving
    #[test]
    fn cleanup_by_a_colliding_root_cannot_precede_the_owners_marker() {
        let base = tempfile::tempdir().unwrap();
        let parent = base.path().join("scratch");
        let root = |identity: &str| ScratchRoot::at(parent.clone()).identified(identity);
        let (a, b) = (root("a"), root("b"));

        private_dir(&parent).unwrap();
        assert!(!parent.join(IDENTITY_MARKER).exists());
        // Even a directory that appears in the unmarked parent is out of B's reach.
        private_dir(&parent.join("thread")).unwrap();
        fs::write(parent.join("thread/early"), "keep").unwrap();
        assert!(!b.owned_parent().unwrap());
        assert!(!b.discard("thread").unwrap());
        assert!(b.names().unwrap().is_empty());
        assert!(b.remove_bounded("thread", usize::MAX).unwrap().complete);
        b.purge_trash().unwrap();
        assert_eq!(
            fs::read_to_string(parent.join("thread/early")).unwrap(),
            "keep"
        );

        let dir = a.prepare("thread").unwrap();
        assert!(a.owned_parent().unwrap());
        fs::write(dir.join("file"), "keep").unwrap();
        assert!(b.owned_parent().is_err());
        assert!(b.discard("thread").is_err());
        assert!(b.prepare("thread").is_err());
        assert_eq!(fs::read_to_string(dir.join("file")).unwrap(), "keep");
        assert!(a.discard("thread").unwrap());
    }

    // Given: a parent that is group-readable / When: preparing / Then: it fails closed
    #[test]
    fn non_private_parent_is_rejected() {
        let base = tempfile::tempdir().unwrap();
        let parent = base.path().join("scratch");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        let root = ScratchRoot::at(parent);
        assert!(root.prepare("t-thread").is_err());
        assert!(root.discard("t-thread").is_err());
        let link = base.path().join("link");
        std::os::unix::fs::symlink(base.path(), &link).unwrap();
        assert!(ScratchRoot::at(link).prepare("t-thread").is_err());
    }
}
