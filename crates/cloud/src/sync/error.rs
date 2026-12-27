//! Why an enumeration is refused.
//!
//! The values carry paths, line numbers, fixed kinds and [`io::ErrorKind`] only, so `Display`
//! and `Debug` never print what a file holds.

use std::io;

use super::LimitKind;

/// A refused enumeration. Nothing partial is returned.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnumerateError {
    #[error("cloud sync enumeration is not supported on this platform")]
    UnsupportedPlatform,
    #[error("the project root cannot be used: {0}")]
    Root(RootError),
    #[error("the project root is inside the git metadata `{metadata}`")]
    RootInsideGitMetadata { metadata: String },
    #[error("the git marker `{marker}` is refused: {problem:?}")]
    GitMarker {
        marker: String,
        problem: MarkerProblem,
    },
    #[error("the project root is excluded by `{pattern_source}`")]
    RootExcludedByRepo { pattern_source: String },
    #[error("`{path}` changed while the project was read")]
    ChangedDuringWalk { path: String },
    #[error("the project is over the limit {limit:?} of {max}")]
    LimitExceeded { limit: LimitKind, max: u64 },
    #[error("`{path}` cannot be read: {kind}")]
    Unreadable { path: String, kind: io::ErrorKind },
    #[error("the ignore file `{path}` is refused: {problem:?}")]
    IgnoreFile {
        path: String,
        problem: IgnoreProblem,
    },
    #[error("the enumeration was cancelled")]
    Cancelled,
}

/// Why the given root is not a project root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RootError {
    #[error("the path is not absolute")]
    NotAbsolute,
    #[error("the path is not UTF-8")]
    NotUtf8,
    #[error("the path is too long")]
    TooLong,
    #[error("the path has a link, `.`, `..`, an empty component or a non-directory")]
    NotPlain,
    #[error("the directory cannot be opened: {0}")]
    Io(io::ErrorKind),
}

/// Why a `.git` entry refuses the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerProblem {
    SymlinkMarker,
    SpecialMarker,
    GitfileMalformed,
    GitfileTooLarge,
    GitdirMissing,
    GitdirNotDirectory,
    CommondirMalformed,
    CommondirTooLarge,
    MetadataInsideProject,
    PathChanged,
    Io(io::ErrorKind),
}

/// Why an ignore file cannot be applied. Lines are counted from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreProblem {
    NotRegular,
    /// The patterns, within the file limits, do not compile into one matcher.
    TooLarge,
    Io(io::ErrorKind),
    NotUtf8 {
        line: u64,
    },
    BadPattern {
        line: u64,
    },
}
