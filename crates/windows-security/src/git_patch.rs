//! The comparison requested by an isolated Git diff. Both the launcher
//! and worker use the same fixed mode markers. Paths are separate arguments.

use crate::git_head::Revision;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Worktree { no_renames: bool },
    Index { no_renames: bool },
    IndexIgnoringSubmodules { no_renames: bool },
    Head { no_renames: bool },
    Commits { base: Revision, no_renames: bool },
}

/// Internal request. The staged root contains an empty target directory.
/// The worker must prove that no index entry could have been omitted.
pub(crate) const OMIT_TARGET: &str = "--worktree-with-empty-target";

const WORKTREE_SEPARATE: &str = "--no-renames";
const HEAD: &str = "--diff-head";
const COMMITS: &str = "--diff-commits ";
const HEAD_SEPARATE: &str = "--diff-head --no-renames";
const STAGED: &str = "--cached";
const SEPARATE: &str = "--cached --no-renames";
const IGNORE_LINKS: &str = "--cached --ignore-submodules=all";
const SEPARATE_IGNORE_LINKS: &str = "--cached --no-renames --ignore-submodules=all";

impl Source {
    /// Both sides of these name comparisons are stored in .git.
    /// Patches still need the working tree's presentation rules.
    pub(crate) fn metadata_names(self, output: Output) -> bool {
        matches!(
            self,
            Self::Index { .. } | Self::IndexIgnoringSubmodules { .. } | Self::Commits { .. }
        ) && matches!(output, Output::NameOnly | Output::NameStatus)
    }

    pub(crate) fn marker(self) -> Option<String> {
        let marker = match self {
            Self::Worktree { no_renames: false } => return None,
            Self::Worktree { no_renames: true } => WORKTREE_SEPARATE,
            Self::Head { no_renames: false } => HEAD,
            Self::Head { no_renames: true } => HEAD_SEPARATE,
            Self::Index { no_renames: false } => STAGED,
            Self::Index { no_renames: true } => SEPARATE,
            Self::IndexIgnoringSubmodules { no_renames: false } => IGNORE_LINKS,
            Self::IndexIgnoringSubmodules { no_renames: true } => SEPARATE_IGNORE_LINKS,
            Self::Commits { base, no_renames } => {
                let flag = if no_renames { " --no-renames" } else { "" };
                return Some(format!("{COMMITS}{base}{flag}"));
            }
        };
        Some(marker.to_owned())
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_marker(marker: &std::ffi::OsStr) -> Self {
        if let Some(value) = marker.to_str().and_then(|text| text.strip_prefix(COMMITS)) {
            let revision = value.strip_suffix(" --no-renames");
            if let Some(base) = Revision::parse(revision.unwrap_or(value))
                && base != Revision::HEAD
            {
                return Self::Commits {
                    base,
                    no_renames: revision.is_some(),
                };
            }
            // The caller can only use an unrecognized marker as an
            // absolute root. This prefix can never name such a path.
        }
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

#[cfg(all(test, feature = "diff-worker"))]
#[test]
fn tree_comparison_markers_only_select_bounded_ancestors() {
    for name in ["HEAD~1", "HEAD~100"] {
        let base = Revision::parse(name).unwrap();
        for no_renames in [true, false] {
            let source = Source::Commits { base, no_renames };
            assert_eq!(
                Source::from_marker(source.marker().unwrap().as_ref()),
                source
            );
            assert!(source.metadata_names(Output::NameOnly));
            assert!(source.metadata_names(Output::NameStatus));
            assert!(!source.metadata_names(Output::Patch));
        }
    }
    for name in [
        "HEAD",
        "HEAD~01",
        "HEAD~101",
        "HEAD~1 HEAD",
        "HEAD~1 --no-renames --no-renames",
    ] {
        let marker = format!("{COMMITS}{name}");
        assert!(!matches!(
            Source::from_marker(marker.as_ref()),
            Source::Commits { .. }
        ));
    }
}
