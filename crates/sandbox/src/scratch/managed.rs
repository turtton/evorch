//! Opt-in scratch root format. Unmarked roots are never adopted by the collector.
use super::{cleanup, euid};
use rustix::{
    fs::{
        AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags, Stat, flock, fstat, open,
        openat, renameat_with, statat, unlinkat,
    },
    io::Errno,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

pub(super) const MARKER: &str = ".evorch-scratch.json";
// A PATH_MAX-sized Unix path can use four JSON bytes per non-UTF-8 byte.
pub(super) const LIMIT: u64 = 32 * 1024;
pub(super) const TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
pub(super) const FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Fixed,
    Ephemeral,
    Standalone,
    /// `/var/tmp/evo-attachments-<uid>-<sha256 of owner>`, reclaimed with its owner.
    Attachments,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Format {
    version: u8,
    kind: Kind,
    owner: Option<Vec<u8>>,
}
impl Format {
    pub(super) fn new(kind: Kind, owner: Option<&Path>) -> Self {
        Self {
            version: 1,
            kind,
            owner: owner.map(|p| p.as_os_str().as_bytes().to_vec()),
        }
    }
    /// Publish the marker in one step, so a reader never sees a partial or empty one.
    /// An existing marker is never replaced ([`io::ErrorKind::AlreadyExists`]).
    pub(super) fn write(&self, fd: impl AsFd) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let fd = fd.as_fd();
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid());
        }
        // A name left by an interrupted writer with a reused pid and counter is skipped, so
        // only the final rename can report that a marker already exists.
        let (staged, file) = (0..16)
            .find_map(|_| {
                let staged = format!(
                    "{MARKER}.tmp-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                );
                match openat(
                    fd,
                    &staged,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::RUSR | Mode::WUSR,
                ) {
                    Err(Errno::EXIST) => None,
                    other => Some(other.map(|file| (staged, file))),
                }
            })
            .unwrap_or_else(|| Err(Errno::EXIST))?;
        let published = fs::File::from(file).write_all(&bytes).and_then(|()| {
            renameat_with(fd, &staged, fd, MARKER, RenameFlags::NOREPLACE).map_err(io::Error::from)
        });
        if published.is_err() {
            let _ = unlinkat(fd, &staged, AtFlags::empty());
        }
        published
    }
    /// Write the marker unless the directory already has an entry by that name, whatever
    /// it is: an existing marker is judged by the collector, never overwritten here.
    /// Returns whether this call wrote it.
    pub(super) fn ensure(&self, fd: impl AsFd) -> io::Result<bool> {
        let fd = fd.as_fd();
        match statat(fd, MARKER, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Ok(false),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        match self.write(fd) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    }
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "invalid or replaced managed scratch root",
    )
}
pub(super) fn private(s: &Stat) -> bool {
    s.st_uid == euid()
        && s.st_mode & 0o077 == 0
        && FileType::from_raw_mode(s.st_mode) == FileType::Directory
}
pub(super) fn same(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}
#[derive(Debug)]
pub(crate) struct Lease {
    fd: OwnedFd,
}
impl Lease {
    /// Shared lock on the directory: the collector only deletes a root it can lock exclusively.
    pub(crate) fn acquire(path: &Path) -> io::Result<Self> {
        let fd = open(path, FLAGS, Mode::empty())?;
        flock(&fd, FlockOperation::NonBlockingLockShared)?;
        let lease = Self { fd };
        lease.validate(path)?;
        Ok(lease)
    }
    pub(crate) fn validate(&self, path: &Path) -> io::Result<()> {
        let s = fstat(&self.fd)?;
        let current = rustix::fs::statat(rustix::fs::CWD, path, AtFlags::SYMLINK_NOFOLLOW)?;
        if !private(&s) || !same(&s, &current) {
            return Err(invalid());
        }
        Ok(())
    }
    pub(crate) fn fd(&self) -> &OwnedFd {
        &self.fd
    }
}
pub(super) fn owner_digest(owner: &[u8]) -> String {
    Sha256::digest(owner)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn read(fd: &OwnedFd) -> io::Result<(Stat, Vec<u8>, Format, SystemTime)> {
    let file = openat(
        fd,
        MARKER,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    let s = fstat(&file)?;
    if s.st_uid != euid()
        || s.st_mode & 0o077 != 0
        || s.st_nlink != 1
        || s.st_size < 0
        || s.st_size as u64 > LIMIT
        || FileType::from_raw_mode(s.st_mode) != FileType::RegularFile
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    let file = fs::File::from(file);
    let modified = file.metadata()?.modified()?;
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid());
    }
    let format: Format = serde_json::from_slice(&bytes)?;
    if format.version != 1 {
        return Err(invalid());
    }
    Ok((s, bytes, format, modified))
}
fn hex(bytes: &[u8], len: usize) -> bool {
    bytes.len() == len
        && bytes
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}
fn kind(name: &[u8]) -> Option<Kind> {
    if let Some(digest) = name.strip_prefix(format!("evo-attachments-{}-", euid()).as_bytes()) {
        return hex(digest, 64).then_some(Kind::Attachments);
    }
    let suffix = name.strip_prefix(format!("evo-{}-", euid()).as_bytes());
    if let Some(s) = suffix {
        if hex(s, 8) {
            return Some(Kind::Fixed);
        }
        if s.len() == 6 && s.iter().all(u8::is_ascii_alphanumeric) {
            return Some(Kind::Ephemeral);
        }
    }
    let s = name.strip_prefix(b"evo-")?;
    (s.len() == 6 && s.iter().all(u8::is_ascii_alphanumeric)).then_some(Kind::Standalone)
}
fn owner_absent(format: &Format, name: &[u8], fd: &OwnedFd) -> io::Result<bool> {
    if !matches!(format.kind, Kind::Fixed | Kind::Attachments) {
        return Ok(format.owner.is_none());
    }
    let Some(owner) = &format.owner else {
        return Ok(false);
    };
    let path = PathBuf::from(std::ffi::OsString::from_vec(owner.clone()));
    if !path.is_absolute() {
        return Ok(false);
    }
    let digest = owner_digest(owner);
    if format.kind == Kind::Attachments {
        // The name is the owner's full digest; attachments carry no identity marker.
        if name != format!("evo-attachments-{}-{digest}", euid()).as_bytes() {
            return Ok(false);
        }
    } else {
        if name != format!("evo-{}-{}", euid(), &digest[..8]).as_bytes() {
            return Ok(false);
        }
        let marker = openat(
            fd,
            super::IDENTITY_MARKER,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?;
        if super::read_marker_fd(marker)? != digest {
            return Ok(false);
        }
    }
    // Only a definitive ENOENT qualifies; permission/mount lookup errors retain it.
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Ok(_) => Ok(false),
        Err(e) => Err(e),
    }
}
pub(super) struct Candidate {
    pub fd: OwnedFd,
    root: Stat,
    marker: Stat,
    bytes: Vec<u8>,
    /// The owner whose absence made this root collectable; none for roots without one.
    owner: Option<PathBuf>,
}
impl Candidate {
    pub(super) fn open(
        parent: &OwnedFd,
        name: &std::ffi::CStr,
        now: SystemTime,
    ) -> io::Result<Option<Self>> {
        let Some(expected) = kind(name.to_bytes()) else {
            return Ok(None);
        };
        let fd = openat(parent, name, FLAGS, Mode::empty())?;
        let root = fstat(&fd)?;
        if !private(&root) {
            return Ok(None);
        }
        match flock(&fd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let (marker, bytes, format, modified) = read(&fd)?;
        if format.kind != expected
            || !now.duration_since(modified).is_ok_and(|age| age > TTL)
            || !owner_absent(&format, name.to_bytes(), &fd)?
        {
            return Ok(None);
        }
        let candidate = Self {
            fd,
            root,
            marker,
            bytes,
            owner: format
                .owner
                .map(|owner| PathBuf::from(std::ffi::OsString::from_vec(owner))),
        };
        candidate.validate(parent, name)?;
        Ok(Some(candidate))
    }
    /// The cheap, per-entry form of the owner check: the owner must still not exist.
    /// Anything but a definitive "not found" stops the deletion.
    pub(super) fn owner_gone(&self) -> io::Result<()> {
        let Some(owner) = &self.owner else {
            return Ok(());
        };
        match fs::symlink_metadata(owner) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(invalid()),
            Err(e) => Err(e),
        }
    }
    pub(super) fn inode(&self) -> cleanup::Identity {
        cleanup::identity(&self.root)
    }
    /// The root and its marker are still the ones inspected. Says nothing about the owner.
    pub(super) fn intact(&self, parent: &OwnedFd, name: &std::ffi::CStr) -> io::Result<Format> {
        let current = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let (marker, bytes, format, _) = read(&self.fd)?;
        if !same(&current, &self.root)
            || !private(&current)
            || !same(&marker, &self.marker)
            || bytes != self.bytes
            || marker.st_mtime != self.marker.st_mtime
            || marker.st_mtime_nsec != self.marker.st_mtime_nsec
        {
            return Err(invalid());
        }
        Ok(format)
    }
    pub(super) fn validate(&self, parent: &OwnedFd, name: &std::ffi::CStr) -> io::Result<()> {
        let format = self.intact(parent, name)?;
        if !owner_absent(&format, name.to_bytes(), &self.fd)? {
            return Err(invalid());
        }
        Ok(())
    }
}
