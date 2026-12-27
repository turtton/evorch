//! The git layout around and inside the project (ADR 0056): the repository that holds the
//! root, and whether a `.git` entry refuses the project. It does when the entry is a link, a
//! special file or a broken gitfile, when git metadata lies inside the project other than
//! below a `.git` entry, or when the root is part of git metadata. Git is not run, and neither
//! its environment variables nor its configuration are read.
//!
//! A link is followed only to resolve where metadata lies (`canonicalize`, once); what that
//! names is opened again without following one. Nothing is kept between two judgements.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::Dir;
use sandbox::pinned::{
    ChildKind, ChildMeta, PinnedDirectory, is_path_changed, open_absolute_directory,
    open_child_file, stat_child, stat_child_meta, stat_fd_meta,
};

use super::collector::display;
use super::hook;
use super::list::NameBudget;
use super::marker::is_git_marker;
use crate::sync::{EnumerateError, IgnoreProblem, LimitKind, Limits, MarkerProblem};

/// The bound of a gitfile and of a `commondir` file.
const MAX_POINTER_BYTES: u64 = 4096;

/// Where the root is, to judge metadata directories against.
pub(super) struct Layout {
    root: PathBuf,
    /// Every directory above the root, from `/` down, and then the root itself.
    chain: Vec<(u64, u64)>,
}

/// The repository that holds the root.
pub(super) struct Repository {
    /// The nearest directory at or above the root that has a `.git` entry.
    pub(super) top: PathBuf,
    /// The directory that holds `info/exclude`.
    pub(super) common: PathBuf,
    /// The root relative to `top` in the names the filesystem stores, ending in `/` unless
    /// the root is the top.
    pub(super) below: Vec<u8>,
}

impl Layout {
    pub(super) fn new(root: PathBuf, directory: &PinnedDirectory) -> Self {
        Self {
            root,
            chain: chain_of(directory),
        }
    }

    /// Opens the root again and refuses unless every directory from `/` down to it is still
    /// the one the judgements were made against. The `.git` entries are looked at one directory
    /// after another, so one that was replaced meanwhile could have shown another repository
    /// than the one that holds the open root. This is not a snapshot: a replacement that is
    /// undone before this, or made after it, is not seen.
    pub(super) fn revalidate(&self) -> Result<(), EnumerateError> {
        let path = || display(self.root.as_os_str().as_bytes());
        let opened = open_absolute_directory(&self.root).map_err(|error| {
            if is_path_changed(&error) || error.kind() == io::ErrorKind::NotFound {
                EnumerateError::ChangedDuringWalk { path: path() }
            } else {
                EnumerateError::Unreadable {
                    path: path(),
                    kind: error.kind(),
                }
            }
        })?;
        if chain_of(&opened) == self.chain {
            Ok(())
        } else {
            Err(EnumerateError::ChangedDuringWalk { path: path() })
        }
    }

    /// The directory at `relative`, a path below the root.
    pub(super) fn below_root(&self, relative: &[u8]) -> PathBuf {
        if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(OsStr::from_bytes(relative))
        }
    }

    /// Judges every `.git` entry of the root and of the directories above it, up to `/`, the
    /// nearest first, since a repository nearer the root does not show that the root is part of
    /// the metadata of one further up. The repository that holds the root is that of the nearest
    /// entry, unless it lies beyond the first directory on another filesystem.
    pub(super) fn repository(
        &self,
        directory: &PinnedDirectory,
        limits: &Limits,
        cancel: &AtomicBool,
        names: &mut NameBudget,
    ) -> Result<Option<Repository>, EnumerateError> {
        let above = searched_above(
            directory.meta.dev,
            directory.ancestors.iter().rev().map(|meta| meta.dev),
        );
        let mut nearest = None;
        for ((distance, top), &expected) in self
            .root
            .ancestors()
            .enumerate()
            .zip(self.chain.iter().rev())
        {
            let opened;
            let (dir, marker) = if distance == 0 {
                (&directory.fd, PathBuf::from(".git"))
            } else {
                hook::before_open(top.as_os_str().as_bytes());
                if cancel.load(Ordering::Relaxed) {
                    return Err(EnumerateError::Cancelled);
                }
                opened = open_above(top)?;
                if identity(&opened.meta) != expected {
                    return Err(EnumerateError::ChangedDuringWalk {
                        path: display(top.as_os_str().as_bytes()),
                    });
                }
                let marker = top.join(".git");
                hook::before_open(marker.as_os_str().as_bytes());
                (&opened.fd, marker)
            };
            let marker = marker.as_os_str().as_bytes();
            let name = OsStr::new(".git");
            let stat = match stat_child(dir, name) {
                Ok(stat) => stat,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(refused(marker, MarkerProblem::Io(error.kind()))),
            };
            let common = self.judge(dir, top, name, stat.kind, marker)?;
            if nearest.is_none() && distance <= above {
                nearest = Some((distance, top, common));
            }
        }
        let Some((distance, top, common)) = nearest else {
            return Ok(None);
        };
        Ok(Some(Repository {
            top: top.to_path_buf(),
            common,
            below: self.stored_below(distance, limits, cancel, names)?,
        }))
    }

    /// The root relative to the directory `distance` levels above it, as [`Repository::below`]
    /// holds it. The exclude rules match names byte for byte, while a case-insensitive volume
    /// opens the root under other spellings too, so the caller's one is not used.
    fn stored_below(
        &self,
        distance: usize,
        limits: &Limits,
        cancel: &AtomicBool,
        names: &mut NameBudget,
    ) -> Result<Vec<u8>, EnumerateError> {
        let mut stored = Vec::new();
        for (path, &wanted) in self
            .root
            .ancestors()
            .zip(self.chain.iter().rev())
            .take(distance)
        {
            let parent = open_above(path.parent().unwrap_or(path))?;
            stored.push(stored_name(
                &parent.fd, path, wanted, limits, cancel, names,
            )?);
        }
        let mut below = Vec::new();
        for name in stored.iter().rev() {
            below.extend_from_slice(name.as_bytes());
            below.push(b'/');
        }
        Ok(below)
    }

    /// Judges the git entry `name` of `parent`, which is the directory `parent_path`, and
    /// returns the common directory it leads to. `marker` names the entry in errors.
    pub(super) fn judge(
        &self,
        parent: &impl AsFd,
        parent_path: &Path,
        name: &OsStr,
        kind: ChildKind,
        marker: &[u8],
    ) -> Result<PathBuf, EnumerateError> {
        let git_dir = match kind {
            ChildKind::Symlink => return Err(refused(marker, MarkerProblem::SymlinkMarker)),
            ChildKind::Other => return Err(refused(marker, MarkerProblem::SpecialMarker)),
            // A `.git` directory in the project or above it is itself the `.git` entry that
            // keeps its content out, so it needs no containment check.
            ChildKind::Directory => parent_path.join(name),
            ChildKind::File => {
                let git_dir = self.gitfile_target(parent, parent_path, name, marker)?;
                self.contain(&git_dir, marker)?;
                git_dir
            }
        };
        let content = match read_followed(&git_dir.join("commondir"), MAX_POINTER_BYTES) {
            Ok(None) => return Ok(git_dir),
            Ok(Some((_, content))) => content,
            Err(problem) => {
                return Err(refused(
                    marker,
                    match problem {
                        ReadProblem::Changed => MarkerProblem::PathChanged,
                        ReadProblem::NotRegular => MarkerProblem::CommondirMalformed,
                        ReadProblem::TooLarge => MarkerProblem::CommondirTooLarge,
                        ReadProblem::Io(kind) => MarkerProblem::Io(kind),
                    },
                ));
            }
        };
        let target = single_line(&content)
            .ok_or_else(|| refused(marker, MarkerProblem::CommondirMalformed))?;
        let common = directory_at(
            &git_dir,
            target,
            MarkerProblem::CommondirMalformed,
            MarkerProblem::CommondirMalformed,
        )
        .map_err(|problem| refused(marker, problem))?;
        self.contain(&common, marker)?;
        Ok(common)
    }

    /// The directory a gitfile points to.
    fn gitfile_target(
        &self,
        parent: &impl AsFd,
        parent_path: &Path,
        name: &OsStr,
        marker: &[u8],
    ) -> Result<PathBuf, EnumerateError> {
        // The name was just seen as a regular file.
        let content = open_child_file(parent, name)
            .map_err(|error| opening(&error))
            .and_then(|file| read_regular(file, marker, MAX_POINTER_BYTES))
            .map_err(|problem| {
                refused(
                    marker,
                    match problem {
                        ReadProblem::Changed | ReadProblem::NotRegular => {
                            MarkerProblem::PathChanged
                        }
                        ReadProblem::TooLarge => MarkerProblem::GitfileTooLarge,
                        ReadProblem::Io(kind) => MarkerProblem::Io(kind),
                    },
                )
            })?;
        let target = single_line(&content)
            .and_then(|line| line.strip_prefix(b"gitdir: "))
            .filter(|target| !target.is_empty())
            .ok_or_else(|| refused(marker, MarkerProblem::GitfileMalformed))?;
        directory_at(
            parent_path,
            target,
            MarkerProblem::GitdirMissing,
            MarkerProblem::GitdirNotDirectory,
        )
        .map_err(|problem| refused(marker, problem))
    }

    /// Refuses the metadata directory `metadata`, a canonical path, when the root is part of
    /// it, or when it lies inside the project other than below a `.git` entry. Both are decided
    /// by the identity of the directories, however their paths are spelled.
    fn contain(&self, metadata: &Path, marker: &[u8]) -> Result<(), EnumerateError> {
        let open = |path: &Path| {
            open_absolute_directory(path).map_err(|error| {
                refused(
                    marker,
                    if is_path_changed(&error) {
                        MarkerProblem::PathChanged
                    } else {
                        MarkerProblem::Io(error.kind())
                    },
                )
            })
        };
        let opened = open(metadata)?;
        if self.chain.contains(&identity(&opened.meta)) {
            return Err(EnumerateError::RootInsideGitMetadata {
                metadata: display(metadata.as_os_str().as_bytes()),
            });
        }
        let root = self.chain.last();
        let Some(at) = opened
            .ancestors
            .iter()
            .position(|meta| Some(&identity(meta)) == root)
        else {
            return Ok(());
        };
        let names: Vec<&OsStr> = metadata
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        // `ancestors[at]`, the root, is the directory after `at` names.
        let (to_root, below_root) = names.split_at(at);
        let mut parent = PathBuf::from("/");
        parent.extend(to_root);
        for &name in below_root {
            if name.as_bytes() == b".git" {
                return Ok(());
            }
            if name.as_bytes().eq_ignore_ascii_case(b".git")
                && is_git_marker(&open(&parent)?.fd, name)
                    .map_err(|error| refused(marker, MarkerProblem::Io(error.kind())))?
            {
                return Ok(());
            }
            parent.push(name);
        }
        Err(refused(marker, MarkerProblem::MetadataInsideProject))
    }
}

/// The path and content of `info/exclude` of the common directory, or `None` when it is absent.
/// A link is followed, as git does.
pub(super) fn read_exclude(
    common: &Path,
    limits: &Limits,
) -> Result<Option<(PathBuf, Vec<u8>)>, EnumerateError> {
    let path = common.join("info").join("exclude");
    read_followed(&path, limits.max_rule_file_bytes).map_err(|problem| {
        let path = display(path.as_os_str().as_bytes());
        let refused = |problem| EnumerateError::IgnoreFile {
            path: path.clone(),
            problem,
        };
        match problem {
            ReadProblem::Changed => EnumerateError::ChangedDuringWalk { path: path.clone() },
            ReadProblem::NotRegular => refused(IgnoreProblem::NotRegular),
            ReadProblem::TooLarge => EnumerateError::LimitExceeded {
                limit: LimitKind::RuleFileBytes,
                max: limits.max_rule_file_bytes,
            },
            ReadProblem::Io(kind) => refused(IgnoreProblem::Io(kind)),
        }
    })
}

/// Opens the root's ancestor `path`.
fn open_above(path: &Path) -> Result<PinnedDirectory, EnumerateError> {
    open_absolute_directory(path).map_err(|error| {
        let path = display(path.as_os_str().as_bytes());
        if is_path_changed(&error) {
            EnumerateError::ChangedDuringWalk { path }
        } else {
            EnumerateError::Unreadable {
                path,
                kind: error.kind(),
            }
        }
    })
}

/// The name under which `parent` stores the directory `wanted`, reached as `path`: the last
/// name of `path` if an entry has exactly that, else the one other entry that is `wanted`.
/// Refuses when the entry of exactly that name is something else now, or when the listing
/// names no such entry, or more than one. The names it reads count against `names`.
pub(in crate::sync) fn stored_name(
    parent: &impl AsFd,
    path: &Path,
    wanted: (u64, u64),
    limits: &Limits,
    cancel: &AtomicBool,
    names: &mut NameBudget,
) -> Result<OsString, EnumerateError> {
    let shown = || display(path.as_os_str().as_bytes());
    let changed = || EnumerateError::ChangedDuringWalk { path: shown() };
    let unreadable = |kind| EnumerateError::Unreadable {
        path: shown(),
        kind,
    };
    let failed = |error: rustix::io::Errno| unreadable(io::Error::from(error).kind());
    // Whether the listed entry `name`, not following a link, is the directory `wanted`.
    let is_wanted = |name: &OsStr| {
        hook::before_open(path.as_os_str().as_bytes());
        if cancel.load(Ordering::Relaxed) {
            return Err(EnumerateError::Cancelled);
        }
        match stat_child_meta(parent, name) {
            Ok(meta) => Ok(meta.kind == ChildKind::Directory && identity(&meta) == wanted),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(changed()),
            Err(error) => Err(unreadable(error.kind())),
        }
    };
    let spelled = path.file_name().map(OsStr::as_bytes);
    let mut listing = Dir::read_from(parent).map_err(failed)?;
    let mut candidates = Vec::new();
    while let Some(entry) = listing.read() {
        let entry = entry.map_err(failed)?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        names.read(limits, cancel)?;
        if Some(name) == spelled {
            // No other entry stands in for this one: it was replaced if it differs.
            let name = OsStr::from_bytes(name);
            return if is_wanted(name)? {
                Ok(name.to_owned())
            } else {
                Err(changed())
            };
        }
        if entry.ino() == wanted.1 {
            candidates.push(OsStr::from_bytes(name).to_owned());
        }
    }
    let mut found = None;
    for name in candidates {
        if is_wanted(&name)? && found.replace(name).is_some() {
            return Err(changed());
        }
    }
    found.ok_or_else(changed)
}

/// How many directories above the root can hold its repository: those before the first one on
/// another filesystem, where git stops by default. `above` holds the devices from the nearest
/// one up.
pub(in crate::sync) fn searched_above(root: u64, above: impl IntoIterator<Item = u64>) -> usize {
    above
        .into_iter()
        .take_while(|&device| device == root)
        .count()
}

fn identity(meta: &ChildMeta) -> (u64, u64) {
    (meta.dev, meta.ino)
}

/// The identities from `/` down to `directory` itself.
fn chain_of(directory: &PinnedDirectory) -> Vec<(u64, u64)> {
    directory
        .ancestors
        .iter()
        .chain([&directory.meta])
        .map(identity)
        .collect()
}

fn refused(marker: &[u8], problem: MarkerProblem) -> EnumerateError {
    EnumerateError::GitMarker {
        marker: display(marker),
        problem,
    }
}

enum ReadProblem {
    /// The name is no longer what it was when it was looked at.
    Changed,
    NotRegular,
    TooLarge,
    Io(io::ErrorKind),
}

/// What a failed open of a name that was just seen to exist means.
fn opening(error: &io::Error) -> ReadProblem {
    if is_path_changed(error) || error.kind() == io::ErrorKind::NotFound {
        ReadProblem::Changed
    } else {
        ReadProblem::Io(error.kind())
    }
}

/// Resolves the links of `path` once, then reads the file it names without following one.
/// Returns that canonical path with the content, or `None` when there is no such file.
fn read_followed(path: &Path, max: u64) -> Result<Option<(PathBuf, Vec<u8>)>, ReadProblem> {
    let path = match std::fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ReadProblem::Io(error.kind())),
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(ReadProblem::NotRegular);
    };
    let bytes = path.as_os_str().as_bytes();
    hook::before_open(bytes);
    let parent = open_absolute_directory(parent).map_err(|error| opening(&error))?;
    let file = open_child_file(&parent.fd, name).map_err(|error| opening(&error))?;
    let content = read_regular(file, bytes, max)?;
    Ok(Some((path, content)))
}

/// The content of `file` if it is a regular file of at most `max` bytes.
fn read_regular(file: File, path: &[u8], max: u64) -> Result<Vec<u8>, ReadProblem> {
    let failed = |error: io::Error| ReadProblem::Io(error.kind());
    let meta = stat_fd_meta(&file).map_err(failed)?;
    if meta.kind != ChildKind::File {
        return Err(ReadProblem::NotRegular);
    }
    if meta.size > max {
        return Err(ReadProblem::TooLarge);
    }
    hook::read_fault(path).map_err(failed)?;
    let mut content = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut content)
        .map_err(failed)?;
    if content.len() as u64 > max {
        return Err(ReadProblem::TooLarge);
    }
    Ok(content)
}

/// The one line of a pointer file, without its `\n` or `\r\n`.
fn single_line(content: &[u8]) -> Option<&[u8]> {
    let line = match content.strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
        None => content,
    };
    let plain = !line.is_empty() && !line.iter().any(|byte| matches!(byte, b'\n' | b'\r' | 0));
    plain.then_some(line)
}

/// The canonical path of the directory that `target`, as written in a file of `base`, names.
fn directory_at(
    base: &Path,
    target: &[u8],
    missing: MarkerProblem,
    not_directory: MarkerProblem,
) -> Result<PathBuf, MarkerProblem> {
    let path =
        std::fs::canonicalize(base.join(OsStr::from_bytes(target))).map_err(|error| match error
            .kind()
        {
            io::ErrorKind::NotFound => missing,
            io::ErrorKind::NotADirectory => not_directory,
            kind => MarkerProblem::Io(kind),
        })?;
    let metadata =
        std::fs::symlink_metadata(&path).map_err(|error| MarkerProblem::Io(error.kind()))?;
    if metadata.is_dir() {
        Ok(path)
    } else {
        Err(not_directory)
    }
}
