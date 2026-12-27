//! The walk: every name below the root is judged in one order and opened relative to the
//! descriptor of its directory, without following a link. A directory that is excluded as a
//! whole is still searched for `.git` entries, since one there can put the metadata of a
//! repository inside the project.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::FileType;
use sandbox::pinned::{
    ChildKind, ChildStat, is_path_changed, open_child_directory, open_child_file, stat_child,
    stat_fd_meta,
};
use sha2::{Digest, Sha256};

use super::collector::{Collector, display};
use super::git::Layout;
use super::hook;
use super::list::{ListError, NameBudget};
use super::marker::is_git_marker;
use super::rules::RuleStack;
use crate::RelPath;
use crate::sync::{
    EntryKind, EnumerateError, ExcludeReason, Excluded, LimitKind, Limits, ManifestEntry,
};

const CHUNK: usize = 64 * 1024;
const BYTES_PER_CANCEL_CHECK: u64 = 1024 * 1024;

pub(super) struct Walk<'a> {
    limits: &'a Limits,
    cancel: &'a AtomicBool,
    git: &'a Layout,
    names: NameBudget,
    rules: RuleStack,
    entries: Vec<ManifestEntry>,
    path_bytes: u64,
    total_bytes: u64,
    excluded: Collector,
    buffer: Vec<u8>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(
        limits: &'a Limits,
        cancel: &'a AtomicBool,
        git: &'a Layout,
        rules: RuleStack,
        names: NameBudget,
    ) -> Self {
        Self {
            limits,
            cancel,
            git,
            names,
            rules,
            entries: Vec::new(),
            path_bytes: 0,
            total_bytes: 0,
            excluded: Collector::new(),
            buffer: vec![0; CHUNK],
        }
    }

    pub(super) fn run(
        mut self,
        root: &OwnedFd,
    ) -> Result<(Vec<ManifestEntry>, Excluded), EnumerateError> {
        self.check_cancelled()?;
        self.directory(root, &mut Vec::new(), 0)?;
        Ok((self.entries, self.excluded.finish()))
    }

    /// Walks the directory `dir` at `path`, `depth` directories below the root.
    fn directory(
        &mut self,
        dir: &OwnedFd,
        path: &mut Vec<u8>,
        depth: u64,
    ) -> Result<(), EnumerateError> {
        self.rules.push(dir, path, self.limits)?;
        let names = self.list(dir, path)?;
        let count = names.len() as u64;
        let parent = path.len();
        for (name, _) in names {
            self.check_cancelled()?;
            push_name(path, &name);
            self.entry(dir, &name, path, depth)?;
            path.truncate(parent);
        }
        self.names.release(count);
        self.rules.pop();
        Ok(())
    }

    /// Searches the excluded directory `name` of `parent` for `.git` entries. Nothing in it
    /// is read otherwise, counted or listed, and no link is followed.
    fn search_markers(
        &mut self,
        parent: &OwnedFd,
        name: &OsStr,
        path: &mut Vec<u8>,
        depth: u64,
    ) -> Result<(), EnumerateError> {
        let Some(dir) = self.open_directory(parent, name, path, depth)? else {
            return Ok(());
        };
        let names = self.list(&dir, path)?;
        let count = names.len() as u64;
        let end = path.len();
        for (name, listed) in names {
            self.check_cancelled()?;
            push_name(path, &name);
            let git = is_git_marker(&dir, &name).map_err(|error| unreadable(path, error.kind()))?;
            // The type of the listing spares a lookup of every other name.
            if git || listed == FileType::Unknown {
                if let Some(stat) = look_at(&dir, &name, path)? {
                    if git {
                        self.judge(&dir, &name, path, stat)?;
                    } else if stat.kind == ChildKind::Directory {
                        self.search_markers(&dir, &name, path, depth + 1)?;
                    }
                }
            } else if listed == FileType::Directory {
                self.search_markers(&dir, &name, path, depth + 1)?;
            }
            path.truncate(end);
        }
        self.names.release(count);
        Ok(())
    }

    fn list(
        &mut self,
        dir: &OwnedFd,
        path: &[u8],
    ) -> Result<Vec<(OsString, FileType)>, EnumerateError> {
        self.names
            .list(dir, self.limits, self.cancel)
            .map_err(|error| match error {
                ListError::Refused(error) => error,
                ListError::Io(kind) => unreadable(path, kind),
            })
    }

    /// Opens the directory `name` of `parent`, `depth` directories below the root, or
    /// returns `None` when it is gone.
    fn open_directory(
        &self,
        parent: &OwnedFd,
        name: &OsStr,
        path: &[u8],
        depth: u64,
    ) -> Result<Option<OwnedFd>, EnumerateError> {
        if depth > self.limits.max_depth {
            return Err(over(LimitKind::Depth, self.limits.max_depth));
        }
        hook::before_open(path);
        match open_child_directory(parent, name) {
            Ok(dir) => Ok(Some(dir)),
            Err(error) => vanished_or(path, &error).map(|()| None),
        }
    }

    /// Refuses the project if the `.git` entry `name` of `dir`, whose path is `path`, does.
    fn judge(
        &self,
        dir: &OwnedFd,
        name: &OsStr,
        path: &[u8],
        stat: ChildStat,
    ) -> Result<(), EnumerateError> {
        let parent = &path[..path.len().saturating_sub(name.len() + 1)];
        let parent = self.git.below_root(parent);
        self.git.judge(dir, &parent, name, stat.kind, path)?;
        Ok(())
    }

    /// Judges the entry `name` of `dir`, whose path is `path`. The order matters: git metadata
    /// before everything, and a link before the rules and the name.
    fn entry(
        &mut self,
        dir: &OwnedFd,
        name: &OsStr,
        path: &mut Vec<u8>,
        depth: u64,
    ) -> Result<(), EnumerateError> {
        let git = is_git_marker(dir, name).map_err(|error| unreadable(path, error.kind()))?;
        let Some(stat) = look_at(dir, name, path)? else {
            return Ok(());
        };
        let is_dir = stat.kind == ChildKind::Directory;
        let left_out = if git {
            self.judge(dir, name, path, stat)?;
            Some(ExcludeReason::GitEntry)
        } else if stat.kind == ChildKind::Symlink {
            Some(ExcludeReason::Symlink)
        } else if self.rules.ignored(path, is_dir) {
            Some(ExcludeReason::Ignored)
        } else if name.to_str().is_none() {
            Some(ExcludeReason::Unrepresentable)
        } else {
            None
        };
        if let Some(reason) = left_out {
            self.exclude(path, reason, is_dir);
            // A `.git` directory is metadata itself; any other directory may hold a `.git`.
            if is_dir && !git {
                self.search_markers(dir, name, path, depth + 1)?;
            }
        } else {
            match stat.kind {
                ChildKind::Directory => self.subdirectory(dir, name, path, depth + 1)?,
                ChildKind::File => self.file(dir, name, path, stat)?,
                ChildKind::Symlink | ChildKind::Other => {
                    self.exclude(path, ExcludeReason::Special, false);
                }
            }
        }
        Ok(())
    }

    fn subdirectory(
        &mut self,
        parent: &OwnedFd,
        name: &OsStr,
        path: &mut Vec<u8>,
        depth: u64,
    ) -> Result<(), EnumerateError> {
        let Some(dir) = self.open_directory(parent, name, path, depth)? else {
            return Ok(());
        };
        let before = self.entries.len();
        self.directory(&dir, path, depth)?;
        if self.entries.len() == before {
            self.exclude(path, ExcludeReason::EmptyDirectory, true);
        }
        Ok(())
    }

    fn file(
        &mut self,
        parent: &OwnedFd,
        name: &OsStr,
        path: &[u8],
        stat: ChildStat,
    ) -> Result<(), EnumerateError> {
        let limits = self.limits;
        if stat.size > limits.max_file_bytes {
            return Err(over(LimitKind::FileBytes, limits.max_file_bytes));
        }
        if self.entries.len() as u64 >= limits.max_entries {
            return Err(over(LimitKind::Entries, limits.max_entries));
        }
        if path.len() as u64 > limits.max_path_bytes {
            return Err(over(LimitKind::PathBytes, limits.max_path_bytes));
        }
        // Counted only once the file is listed, as one that vanishes is left out.
        if self.path_bytes + path.len() as u64 > limits.max_path_bytes_total {
            return Err(over(LimitKind::PathBytesTotal, limits.max_path_bytes_total));
        }
        // Names are UTF-8 and plain here, so the path is one.
        let relative = std::str::from_utf8(path)
            .ok()
            .and_then(|path| RelPath::new(path).ok())
            .ok_or_else(|| unreadable(path, io::ErrorKind::InvalidData))?;

        hook::before_open(path);
        let mut file = match open_child_file(parent, name) {
            Ok(file) => file,
            Err(error) => return vanished_or(path, &error),
        };
        let meta = stat_fd_meta(&file).map_err(|error| unreadable(path, error.kind()))?;
        if meta.kind != ChildKind::File {
            return Err(changed(path));
        }
        let mut hasher = Sha256::new();
        let mut size = 0;
        let mut next_check = BYTES_PER_CANCEL_CHECK;
        loop {
            if size >= next_check {
                self.check_cancelled()?;
                next_check = size + BYTES_PER_CANCEL_CHECK;
            }
            let read = hook::read_fault(path)
                .and_then(|()| file.read(&mut self.buffer))
                .map_err(|error| unreadable(path, error.kind()))?;
            if read == 0 {
                break;
            }
            size += read as u64;
            if size > limits.max_file_bytes {
                return Err(over(LimitKind::FileBytes, limits.max_file_bytes));
            }
            if self.total_bytes + size > limits.max_total_bytes {
                return Err(over(LimitKind::TotalBytes, limits.max_total_bytes));
            }
            hasher.update(&self.buffer[..read]);
        }
        self.total_bytes += size;
        self.path_bytes += path.len() as u64;
        self.entries.push(ManifestEntry {
            path: relative,
            kind: EntryKind::File,
            mode: if meta.mode & 0o100 == 0 { 0o644 } else { 0o755 },
            size,
            sha256: hasher.finalize().into(),
        });
        Ok(())
    }

    fn exclude(&mut self, path: &[u8], reason: ExcludeReason, is_dir: bool) {
        self.excluded.add(path, reason, is_dir, self.limits);
    }

    fn check_cancelled(&self) -> Result<(), EnumerateError> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(EnumerateError::Cancelled)
        } else {
            Ok(())
        }
    }
}

fn push_name(path: &mut Vec<u8>, name: &OsStr) {
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name.as_bytes());
}

/// What `name` of `dir` is, or `None` when it is gone.
fn look_at(dir: &OwnedFd, name: &OsStr, path: &[u8]) -> Result<Option<ChildStat>, EnumerateError> {
    match stat_child(dir, name) {
        Ok(stat) => Ok(Some(stat)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(unreadable(path, error.kind())),
    }
}

fn over(limit: LimitKind, max: u64) -> EnumerateError {
    EnumerateError::LimitExceeded { limit, max }
}

fn unreadable(path: &[u8], kind: io::ErrorKind) -> EnumerateError {
    EnumerateError::Unreadable {
        path: display(path),
        kind,
    }
}

fn changed(path: &[u8]) -> EnumerateError {
    EnumerateError::ChangedDuringWalk {
        path: display(path),
    }
}

/// What a failed open of a name that was just looked at means: a name that is gone is left
/// out, and one that is no longer what it was refuses the enumeration.
fn vanished_or(path: &[u8], error: &io::Error) -> Result<(), EnumerateError> {
    if error.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else if is_path_changed(error) {
        Err(changed(path))
    } else {
        Err(unreadable(path, error.kind()))
    }
}
