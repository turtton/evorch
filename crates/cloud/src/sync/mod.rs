//! Cloud sync enumeration (ADR 0056): which files of a project a sync may send, as one
//! deterministic [`Manifest`]. Nothing is transferred, stored or consented to here.
//!
//! [`enumerate`] is the only producer of a manifest. It is a blocking function that needs no
//! runtime; an async caller runs it inside `spawn_blocking`. Its descriptors, buffers and
//! ignore matchers live for one call. It emits no log event, and its errors carry paths, line
//! numbers and fixed kinds, never file content or a pattern.
//!
//! What is sent: regular files that no ignore rule of the project excludes. A `.git` entry and
//! every symbolic link are excluded, links are neither followed nor read, and ignore rules are
//! `.ignore` over `.gitignore`, the nearest directory first in each, then the `info/exclude` of
//! the repository that holds the root. Only Unix is supported.
//!
//! Patterns match names as the volume of the root compares them, as far as that is known from
//! the root itself (macOS `fpathconf`; the casefold flag on ext2, ext3, ext4 and f2fs). Where
//! case is ignored, ASCII letters match without case, in `!` patterns too. Where it is not
//! known, a path is sent only when both readings send it, so more is excluded than on a volume
//! that is known to tell case apart. Volumes mixed below one root, letters outside ASCII and
//! Unicode normalisation are not covered.
//!
//! A project whose git layout would put git metadata into the manifest is refused, even where
//! the entry that shows it is ignored: a `.git` that is a link, a special file or a broken
//! gitfile; a git or common directory inside the project other than below a `.git`; a root
//! inside git metadata. Ordinary repositories, subdirectories of them, linked worktrees and
//! submodules are accepted. Git is not run.
//!
//! The `.git` entry of the root and of every directory above it, up to `/`, is judged this way,
//! and a refusal names the entry; only the nearest one on the filesystem of the root gives the
//! exclude rules. A directory on the way from `/` to the root that is replaced while they are
//! judged refuses the enumeration, as far as a look before the walk can tell.

mod error;
mod excluded;
mod limits;
mod manifest;
#[cfg(test)]
mod tests;
#[cfg(unix)]
mod unix;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub use error::{EnumerateError, IgnoreProblem, MarkerProblem, RootError};
pub use excluded::{ExcludeReason, Excluded, ExcludedEntry};
pub use limits::{LimitKind, Limits};
pub use manifest::{EntryKind, Manifest, ManifestDigest, ManifestEntry};

/// The version of the rules that decide what is sent.
pub const SYNC_RULES_VERSION: u32 = 1;
/// The oldest rules version a consent may have been given under. A change that sends more than
/// before (symbolic links, for one) raises it together with [`SYNC_RULES_VERSION`].
pub const RECONSENT_FLOOR: u32 = 1;

/// The name a project is known by: the absolute path of its root, which is UTF-8, at most
/// 4096 bytes and free of links, `.` and `..`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProjectKey(String);

impl ProjectKey {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The root that was enumerated: its name and the directory that name opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootIdentity {
    pub key: ProjectKey,
    pub dev: u64,
    pub ino: u64,
}

/// The git repository that holds the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub top: PathBuf,
    pub exclude_file: Option<PathBuf>,
}

/// The result of one enumeration.
#[derive(Debug, Clone)]
pub struct Enumeration {
    pub root: RootIdentity,
    /// `None` when no repository holds the root.
    pub repo: Option<RepoInfo>,
    pub manifest: Arc<Manifest>,
    pub excluded: Excluded,
}

/// Enumerates what a sync of the project at `root` would send.
///
/// The walk opens every name below `root` relative to the descriptor of its directory and
/// never follows a link. A limit that is exceeded refuses the whole enumeration; the manifest
/// is never cut short. `cancel` is read before every directory above the root is searched for a
/// `.git` entry, before every name and at least once per MiB of a file.
///
/// # Errors
/// [`EnumerateError`]. On a platform that is not Unix it is always
/// [`EnumerateError::UnsupportedPlatform`], returned without any I/O.
pub fn enumerate(
    root: &Path,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<Enumeration, EnumerateError> {
    #[cfg(unix)]
    {
        unix::enumerate(root, limits, cancel)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, limits, cancel);
        Err(EnumerateError::UnsupportedPlatform)
    }
}
