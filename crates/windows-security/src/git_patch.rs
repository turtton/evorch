//! The comparison requested by an isolated Git diff. Both the launcher
//! and worker use the same fixed mode markers. Paths are separate arguments.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Worktree { no_renames: bool },
    Index { no_renames: bool },
    IndexIgnoringSubmodules { no_renames: bool },
    Head { no_renames: bool },
}

/// Internal request. The staged root contains an empty target directory.
/// The worker must prove that no index entry could have been omitted.
pub(crate) const OMIT_TARGET: &str = "--worktree-with-empty-target";

const WORKTREE_SEPARATE: &str = "--no-renames";
const HEAD: &str = "--diff-head";
const HEAD_SEPARATE: &str = "--diff-head --no-renames";
const STAGED: &str = "--cached";
const SEPARATE: &str = "--cached --no-renames";
const IGNORE_LINKS: &str = "--cached --ignore-submodules=all";
const SEPARATE_IGNORE_LINKS: &str = "--cached --no-renames --ignore-submodules=all";

impl Source {
    /// Both sides of a cached name comparison are stored in .git.
    /// Patches still need the working tree's presentation rules.
    pub(crate) fn names_from_index(self, output: Output) -> bool {
        matches!(
            self,
            Self::Index { .. } | Self::IndexIgnoringSubmodules { .. }
        ) && matches!(output, Output::NameOnly | Output::NameStatus)
    }

    pub(crate) fn marker(self) -> Option<&'static str> {
        match self {
            Self::Worktree { no_renames: false } => None,
            Self::Worktree { no_renames: true } => Some(WORKTREE_SEPARATE),
            Self::Head { no_renames: false } => Some(HEAD),
            Self::Head { no_renames: true } => Some(HEAD_SEPARATE),
            Self::Index { no_renames: false } => Some(STAGED),
            Self::Index { no_renames: true } => Some(SEPARATE),
            Self::IndexIgnoringSubmodules { no_renames: false } => Some(IGNORE_LINKS),
            Self::IndexIgnoringSubmodules { no_renames: true } => Some(SEPARATE_IGNORE_LINKS),
        }
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_marker(marker: &std::ffi::OsStr) -> Self {
        if marker == HEAD {
            Self::Head { no_renames: false }
        } else if marker == HEAD_SEPARATE {
            Self::Head { no_renames: true }
        } else if marker == IGNORE_LINKS {
            Self::IndexIgnoringSubmodules { no_renames: false }
        } else if marker == SEPARATE_IGNORE_LINKS {
            Self::IndexIgnoringSubmodules { no_renames: true }
        } else if marker == STAGED {
            Self::Index { no_renames: false }
        } else if marker == SEPARATE {
            Self::Index { no_renames: true }
        } else {
            Self::Worktree {
                no_renames: marker == WORKTREE_SEPARATE,
            }
        }
    }
}

/// A display format changes only the rendering of verified differences.
/// Replay patches and status never accept these request markers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Output {
    Patch,
    NameOnly,
    NameStatus,
}

impl Output {
    pub(crate) fn marker(self) -> Option<&'static str> {
        match self {
            Self::Patch => None,
            Self::NameOnly => Some("--diff-name-only"),
            Self::NameStatus => Some("--diff-name-status"),
        }
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_marker(marker: &std::ffi::OsStr) -> Self {
        [Self::NameOnly, Self::NameStatus]
            .into_iter()
            .find(|o| o.marker().is_some_and(|m| marker == m))
            .unwrap_or(Self::Patch)
    }
}
