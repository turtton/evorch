//! Symlink-free, bounded access to the `.rs` files below a directory.
//!
//! Every directory and file is opened relative to the root descriptor with
//! `O_NOFOLLOW`, so a link swapped in after the listing is refused rather than
//! followed. Files are opened non-blocking and checked on the open descriptor,
//! so a FIFO that replaced a file cannot stall the scan.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};

/// Directory names never entered, besides every entry starting with a dot.
const SKIPPED_DIRECTORY: &str = "target";

pub(super) enum Listing {
    /// Candidate files as root-relative `/`-separated paths in byte order.
    Files(Vec<String>),
    /// More than the allowed number of entries; no candidate set was fixed.
    TooManyEntries,
}

pub(super) fn open_root_directory(path: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY,
        Mode::empty(),
    )?)
}

/// Opens an explicitly named file. The caller named it, and the executor
/// already placed its referent inside the run's boundary.
pub(super) fn open_named_file(path: &Path) -> io::Result<File> {
    Ok(File::from(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?))
}

/// Lists the `.rs` files below `root` in a fixed order.
///
/// Directories are visited in name order and every entry counts toward
/// `max_entries`, whether or not it is skipped, so the outcome depends only on
/// the tree.
pub(super) fn list_rust_files(root: &OwnedFd, max_entries: usize) -> io::Result<Listing> {
    let mut files = Vec::new();
    let mut seen = 0usize;
    let mut pending = vec![String::new()];
    while let Some(relative) = pending.pop() {
        let directory = open_directory(root, &relative).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot list {}: {error}", shown(&relative)),
            )
        })?;
        let mut entries = Vec::new();
        for entry in Dir::read_from(&directory)
            .map_err(|error| io::Error::new(error.kind(), format!("cannot list: {error}")))?
        {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            seen += 1;
            if seen > max_entries {
                return Ok(Listing::TooManyEntries);
            }
            let kind = match entry.file_type() {
                FileType::Unknown => {
                    rustix::fs::statat(&directory, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)
                        .map(|stat| FileType::from_raw_mode(stat.st_mode))
                        .unwrap_or(FileType::Unknown)
                }
                known => known,
            };
            entries.push((name.to_vec(), kind));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut directories = Vec::new();
        for (name, kind) in entries {
            let Ok(name) = String::from_utf8(name) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            match kind {
                FileType::Directory if name != SKIPPED_DIRECTORY => directories.push(path),
                FileType::RegularFile if Path::new(&name).extension() == Some("rs".as_ref()) => {
                    files.push(path);
                }
                _ => {}
            }
        }
        pending.extend(directories.into_iter().rev());
    }
    files.sort();
    Ok(Listing::Files(files))
}

/// Opens a file listed by [`list_rust_files`], refusing any symlink on the way.
pub(super) fn open_listed_file(root: &OwnedFd, relative: &str) -> io::Result<File> {
    let (directory, name) = match relative.rsplit_once('/') {
        Some((directory, name)) => (open_directory(root, directory)?, name),
        None => (root.try_clone()?, relative),
    };
    Ok(File::from(rustix::fs::openat(
        &directory,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?))
}

fn open_directory(root: &OwnedFd, relative: &str) -> io::Result<OwnedFd> {
    let mut current = root.try_clone()?;
    for component in relative.split('/').filter(|part| !part.is_empty()) {
        current = rustix::fs::openat(
            current.as_fd(),
            component,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
    }
    Ok(current)
}

fn shown(relative: &str) -> String {
    if relative.is_empty() {
        "the directory".to_owned()
    } else {
        relative.chars().take(200).collect()
    }
}
