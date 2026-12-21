//! The comparison requested by an isolated Git diff. Both the launcher
//! and worker use the same fixed mode markers. Paths are separate arguments.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Worktree,
    Index { no_renames: bool },
    Head { no_renames: bool },
}

/// Internal request. The staged root contains an empty target directory.
/// The worker must prove that no index entry could have been omitted.
pub(crate) const OMIT_TARGET: &str = "--worktree-with-empty-target";

const HEAD: &str = "--diff-head";
const HEAD_SEPARATE: &str = "--diff-head --no-renames";
const STAGED: &str = "--cached";
const SEPARATE: &str = "--cached --no-renames";

impl Source {
    pub(crate) fn marker(self) -> Option<&'static str> {
        match self {
            Self::Worktree => None,
            Self::Head { no_renames: false } => Some(HEAD),
            Self::Head { no_renames: true } => Some(HEAD_SEPARATE),
            Self::Index { no_renames: false } => Some(STAGED),
            Self::Index { no_renames: true } => Some(SEPARATE),
        }
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_marker(marker: &std::ffi::OsStr) -> Self {
        if marker == HEAD {
            Self::Head { no_renames: false }
        } else if marker == HEAD_SEPARATE {
            Self::Head { no_renames: true }
        } else if marker == STAGED {
            Self::Index { no_renames: false }
        } else if marker == SEPARATE {
            Self::Index { no_renames: true }
        } else {
            Self::Worktree
        }
    }
}
