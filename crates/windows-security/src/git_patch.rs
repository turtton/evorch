//! The comparison requested by an isolated Git diff. Both the launcher
//! and worker use the same fixed mode markers. Paths are separate arguments.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Worktree,
    Index { no_renames: bool },
}

const STAGED: &str = "--cached";
const SEPARATE: &str = "--cached --no-renames";

impl Source {
    pub(crate) fn marker(self) -> Option<&'static str> {
        match self {
            Self::Worktree => None,
            Self::Index { no_renames: false } => Some(STAGED),
            Self::Index { no_renames: true } => Some(SEPARATE),
        }
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_marker(marker: &std::ffi::OsStr) -> Self {
        if marker == STAGED {
            Self::Index { no_renames: false }
        } else if marker == SEPARATE {
            Self::Index { no_renames: true }
        } else {
            Self::Worktree
        }
    }
}
