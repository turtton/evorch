//! Directory walk for grep: non-following, descriptor-relative, with ignore
//! rules read through the same descriptors.
//!
//! Every directory is opened with `openat` from its parent's descriptor and
//! without following a link, and every file the same way, so a name that was
//! swapped for a link after it was listed is skipped instead of leading out of
//! the searched tree. Ignore files are read from the directory descriptor of
//! the directory they belong to. They are handed to the `ignore` crate's
//! matcher line by line; the crate never opens a path itself here.

use crate::file_scope::DirectoryHandle;
use std::ffi::OsStr;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

#[cfg(windows)]
use crate::file_scope::listing::{FileType, entry_type};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::Regex;
#[cfg(unix)]
use rustix::fs::{AtFlags, Dir, FileType};
use sandbox::pinned::{Ancestor, open_child_directory, open_child_file};

use super::search::{Flow, Hit, Mode as ScanMode, ScanError, Scanner};

/// An ignore file is read up to this size; the rest is not.
const IGNORE_FILE_LIMIT: u64 = 4 << 20;

/// What the walk reports for each matching line: the shown path, the line
/// number and the hit.
pub(super) type Emit<'a> = dyn FnMut(&str, u64, Hit<'_>) -> Flow + 'a;

/// The rules that apply below one directory, with the precedence ripgrep uses:
/// `.rgignore`, then `.ignore`, then `.gitignore`, then `.git/info/exclude`.
struct Rules {
    custom: Gitignore,
    ignore: Gitignore,
    git: Gitignore,
    exclude: Gitignore,
    has_git: bool,
}

impl Rules {
    /// Reads the rules of the directory `fd` at `path`. A missing, unreadable
    /// or linked file contributes none.
    fn load(fd: &DirectoryHandle, path: &Path) -> Self {
        let git = entry_type(fd, ".git");
        let has_git = git.is_some() || entry_type(fd, ".jj").is_some();
        let exclude = if git == Some(FileType::Directory) {
            read_git_exclude(fd)
        } else {
            None
        };
        Self {
            custom: matcher(path, read_ignore_file(fd, ".rgignore")),
            ignore: matcher(path, read_ignore_file(fd, ".ignore")),
            git: matcher(path, read_ignore_file(fd, ".gitignore")),
            exclude: matcher(path, exclude),
            has_git,
        }
    }
}

#[cfg(unix)]
fn entry_type(fd: &DirectoryHandle, name: &str) -> Option<FileType> {
    rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)
        .ok()
        .map(|stat| FileType::from_raw_mode(stat.st_mode))
}

fn read_git_exclude(fd: &DirectoryHandle) -> Option<Vec<u8>> {
    let git = open_child_directory(fd, OsStr::new(".git")).ok()?;
    let info = open_child_directory(&git, OsStr::new("info")).ok()?;
    read_ignore_file(&info, "exclude")
}

fn read_ignore_file(fd: &DirectoryHandle, name: &str) -> Option<Vec<u8>> {
    let file = open_child_file(fd, OsStr::new(name)).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(IGNORE_FILE_LIMIT).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Builds the matcher of an ignore file the way `GitignoreBuilder::add` does,
/// from bytes that were read through a descriptor: lines end at `\n` or
/// `\r\n`, a leading byte order mark is dropped, and reading stops at the
/// first line that is not UTF-8.
fn matcher(root: &Path, bytes: Option<Vec<u8>>) -> Gitignore {
    let mut builder = GitignoreBuilder::new(root);
    if let Some(bytes) = &bytes {
        let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        for (index, raw) in body.split(|&byte| byte == b'\n').enumerate() {
            let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
            let Ok(line) = std::str::from_utf8(raw) else {
                break;
            };
            let line = if index == 0 {
                line.trim_start_matches('\u{feff}')
            } else {
                line
            };
            let _ = builder.add_line(None, line);
        }
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// Whether `path` is ignored by the rules in `stack`, nearest directory first,
/// with ripgrep's scoping of git rules: they apply only inside a repository and
/// only up to the nearest directory that holds one.
fn ignored(stack: &[Rules], path: &Path, is_dir: bool) -> bool {
    let any_git = stack.iter().any(|rules| rules.has_git);
    let (mut custom, mut ignore, mut git, mut exclude) =
        (Match::None, Match::None, Match::None, Match::None);
    let mut saw_git = false;
    for rules in stack.iter().rev() {
        if custom.is_none() {
            custom = rules.custom.matched(path, is_dir).map(|_| ());
        }
        if ignore.is_none() {
            ignore = rules.ignore.matched(path, is_dir).map(|_| ());
        }
        if any_git && !saw_git {
            if git.is_none() {
                git = rules.git.matched(path, is_dir).map(|_| ());
            }
            if exclude.is_none() {
                exclude = rules.exclude.matched(path, is_dir).map(|_| ());
            }
        }
        saw_git = saw_git || rules.has_git;
    }
    custom.or(ignore).or(git).or(exclude).is_ignore()
}

pub(super) struct Walk<'a> {
    pub regex: &'a Regex,
    pub cancel: &'a AtomicBool,
    /// Called before a listed entry is opened, with its canonical path. A test
    /// changes the filesystem here.
    #[cfg(test)]
    pub probe: Option<&'a (dyn Fn(&Path) + Send + Sync)>,
}

impl Walk<'_> {
    /// Searches the directory `root` (listed through `root`, canonical `at`)
    /// and below it. `ancestors` are the directories of the same region above
    /// it, whose ignore files also apply. `shown` is how the caller named the
    /// directory; hits are reported as `shown/relative/path`.
    pub(super) fn run(
        &self,
        root: DirectoryHandle,
        at: &Path,
        ancestors: &[Ancestor],
        shown: &str,
        emit: &mut Emit<'_>,
    ) -> Result<(), ScanError> {
        let mut stack: Vec<Rules> = ancestors
            .iter()
            .map(|ancestor| Rules::load(ancestor.fd(), ancestor.path()))
            .collect();
        stack.push(Rules::load(&root, at));
        let mut shown = shown.trim_end_matches('/').to_owned();
        let mut state = State {
            scanner: Scanner::new(),
            stack,
            stopped: false,
        };
        self.directory(&root, at, &mut shown, &mut state, emit)
    }

    fn directory(
        &self,
        fd: &DirectoryHandle,
        at: &Path,
        shown: &mut String,
        state: &mut State,
        emit: &mut Emit<'_>,
    ) -> Result<(), ScanError> {
        let mut entries = list(fd)?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, kind) in entries {
            if state.stopped {
                return Ok(());
            }
            if super::search::cancelled(self.cancel) {
                return Err(ScanError::Cancelled);
            }
            if name == b".git" {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&name) else {
                continue;
            };
            let kind = match kind {
                FileType::Unknown => match entry_type(fd, text) {
                    Some(kind) => kind,
                    None => continue,
                },
                kind => kind,
            };
            let is_dir = kind == FileType::Directory;
            if !is_dir && kind != FileType::RegularFile {
                continue;
            }
            let child = at.join(text);
            if ignored(&state.stack, &child, is_dir) {
                continue;
            }
            #[cfg(test)]
            if let Some(probe) = self.probe {
                probe(&child);
            }
            let length = shown.len();
            shown.push('/');
            for character in text.chars() {
                match character {
                    '\n' => shown.push_str("\\n"),
                    '\r' => shown.push_str("\\r"),
                    character => shown.push(character),
                }
            }
            let outcome = if is_dir {
                self.subdirectory(fd, text, &child, shown, state, emit)
            } else {
                self.file(fd, text, shown, state, emit)
            };
            shown.truncate(length);
            outcome?;
        }
        Ok(())
    }

    fn subdirectory(
        &self,
        parent: &DirectoryHandle,
        name: &str,
        at: &Path,
        shown: &mut String,
        state: &mut State,
        emit: &mut Emit<'_>,
    ) -> Result<(), ScanError> {
        let Ok(fd) = open_child_directory(parent, OsStr::new(name)) else {
            return Ok(());
        };
        state.stack.push(Rules::load(&fd, at));
        let outcome = self.directory(&fd, at, shown, state, emit);
        state.stack.pop();
        match outcome {
            Err(ScanError::Io(_)) => Ok(()),
            other => other,
        }
    }

    fn file(
        &self,
        parent: &DirectoryHandle,
        name: &str,
        shown: &str,
        state: &mut State,
        emit: &mut Emit<'_>,
    ) -> Result<(), ScanError> {
        let Ok(mut file) = open_child_file(parent, OsStr::new(name)) else {
            return Ok(());
        };
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Ok(());
        }
        let mut sink = |number: u64, hit: Hit<'_>| {
            let flow = emit(shown, number, hit);
            if flow == Flow::Stop {
                state.stopped = true;
            }
            flow
        };
        let scanned = state.scanner.scan(
            &mut file,
            self.regex,
            ScanMode::Walked,
            self.cancel,
            &mut sink,
        );
        match scanned {
            Ok(()) | Err(ScanError::Io(_) | ScanError::InvalidUtf8) => Ok(()),
            Err(ScanError::Cancelled) => Err(ScanError::Cancelled),
        }
    }
}

struct State {
    scanner: Scanner,
    stack: Vec<Rules>,
    stopped: bool,
}

/// The names in a directory with their types as the listing reports them.
/// Names are bytes; one that is not UTF-8 cannot be shown and is dropped by the
/// caller.
#[cfg(unix)]
fn list(fd: &DirectoryHandle) -> Result<Vec<(Vec<u8>, FileType)>, ScanError> {
    let mut dir = Dir::read_from(fd).map_err(std::io::Error::from)?;
    let mut entries = Vec::new();
    while let Some(entry) = dir.read() {
        let Ok(entry) = entry else {
            break;
        };
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        entries.push((
            OsStr::from_bytes(name).as_bytes().to_vec(),
            entry.file_type(),
        ));
    }
    Ok(entries)
}

#[cfg(windows)]
fn list(fd: &DirectoryHandle) -> Result<Vec<(Vec<u8>, FileType)>, ScanError> {
    Ok(sandbox::pinned::list_directory_names(fd)?
        .into_iter()
        .map(|name| (name.into_encoded_bytes(), FileType::Unknown))
        .collect())
}
