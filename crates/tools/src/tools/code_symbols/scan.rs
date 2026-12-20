//! Symlink-free, bounded access to the `.rs` files below a directory.
//!
//! Every directory and file is opened relative to the root descriptor with
//! `O_NOFOLLOW`, so a link swapped in after the listing is refused rather than
//! followed. Files are opened non-blocking and checked on the open descriptor,
//! so a FIFO that replaced a file cannot stall the scan.

use crate::file_scope::DirectoryHandle;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;

#[cfg(windows)]
use crate::file_scope::listing::{FileType, entry_type};
#[cfg(unix)]
use rustix::fs::{AtFlags, Dir, FileType};
use sandbox::pinned;

/// Directory names never entered, besides every entry starting with a dot.
const SKIPPED_DIRECTORY: &str = "target";

pub(super) enum Listing {
    /// Candidate files as root-relative `/`-separated paths in byte order.
    Files(Vec<String>),
    /// More than the allowed number of entries; no candidate set was fixed.
    TooManyEntries,
}

/// Lists the `.rs` files below `root` in a fixed order.
///
/// Directories are visited in name order and every entry counts toward
/// `max_entries`, whether or not it is skipped, so the outcome depends only on
/// the tree.
pub(super) fn list_rust_files(root: &DirectoryHandle, max_entries: usize) -> io::Result<Listing> {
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
        #[cfg(unix)]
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
        #[cfg(windows)]
        for name in pinned::list_directory_names_bounded(
            &directory,
            (max_entries - seen).saturating_add(1),
        )? {
            seen += 1;
            if seen > max_entries {
                return Ok(Listing::TooManyEntries);
            }
            if let Some(name) = name.to_str()
                && let Some(kind) = entry_type(&directory, name)
            {
                entries.push((name.as_bytes().to_vec(), kind));
            }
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
pub(super) fn open_listed_file(root: &DirectoryHandle, relative: &str) -> io::Result<File> {
    let (directory, name) = match relative.rsplit_once('/') {
        Some((directory, name)) => (open_directory(root, directory)?, name),
        None => (root.try_clone()?, relative),
    };
    pinned::open_child_file(&directory, OsStr::new(name))
}

fn open_directory(root: &DirectoryHandle, relative: &str) -> io::Result<DirectoryHandle> {
    let mut current = root.try_clone()?;
    for component in relative.split('/').filter(|part| !part.is_empty()) {
        current = pinned::open_child_directory(&current, OsStr::new(component))?;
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
