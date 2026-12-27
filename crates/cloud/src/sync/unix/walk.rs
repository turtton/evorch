//! The walk: every name below the root is judged in one order and opened relative to the
//! descriptor of its directory, without following a link.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};

use sandbox::pinned::{
    ChildKind, ChildStat, is_path_changed, open_child_directory, open_child_file, stat_child,
    stat_fd_meta,
};
use sha2::{Digest, Sha256};

use super::collector::{Collector, display};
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
    names: NameBudget,
    rules: RuleStack,
    entries: Vec<ManifestEntry>,
    path_bytes: u64,
    total_bytes: u64,
    excluded: Collector,
    buffer: Vec<u8>,
}

impl<'a> Walk<'a> {
    pub(super) fn new(limits: &'a Limits, cancel: &'a AtomicBool) -> Self {
        Self {
            limits,
            cancel,
            names: NameBudget::default(),
            rules: RuleStack::default(),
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
        let names =
            self.names
                .list(dir, self.limits, self.cancel)
                .map_err(|error| match error {
                    ListError::Refused(error) => error,
                    ListError::Io(kind) => unreadable(path, kind),
                })?;
        let count = names.len() as u64;
        let parent = path.len();
        for name in names {
            self.check_cancelled()?;
            if parent != 0 {
                path.push(b'/');
            }
            path.extend_from_slice(name.as_bytes());
            self.entry(dir, &name, path, depth)?;
            path.truncate(parent);
        }
        self.names.release(count);
        self.rules.pop();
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
        let stat = match stat_child(dir, name) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(unreadable(path, error.kind())),
        };
        let is_dir = stat.kind == ChildKind::Directory;
        if git {
            self.exclude(path, ExcludeReason::GitEntry, is_dir);
        } else if stat.kind == ChildKind::Symlink {
            self.exclude(path, ExcludeReason::Symlink, false);
        } else if self.rules.ignored(path, is_dir) {
            self.exclude(path, ExcludeReason::Ignored, is_dir);
        } else if name.to_str().is_none() {
            self.exclude(path, ExcludeReason::Unrepresentable, is_dir);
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
        if depth > self.limits.max_depth {
            return Err(over(LimitKind::Depth, self.limits.max_depth));
        }
        let dir = match open_child_directory(parent, name) {
            Ok(dir) => dir,
            Err(error) => return vanished_or(path, &error),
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
        self.path_bytes += path.len() as u64;
        if self.path_bytes > limits.max_path_bytes_total {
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
