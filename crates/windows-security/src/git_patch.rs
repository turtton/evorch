//! The comparison requested by an isolated Git diff. Both the launcher
//! and worker use the same fixed mode markers. Paths are separate arguments.

use crate::git_head::Revision;

/// Only a two-commit diff can take a final step to a merge's second
/// parent. All other queries construct a first-parent endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CommitBase {
    pub first: Revision,
    pub second_parent: bool,
}

impl From<Revision> for CommitBase {
    fn from(first: Revision) -> Self {
        Self {
            first,
            second_parent: false,
        }
    }
}

impl CommitBase {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        let merge = name.strip_suffix("^2");
        let first = Revision::parse(merge.unwrap_or(name))?;
        let steps = first.depth() + u8::from(merge.is_some());
        (1..=Revision::MAX_DEPTH).contains(&steps).then_some(Self {
            first,
            second_parent: merge.is_some(),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Source {
    Worktree {
        no_renames: bool,
    },
    Index {
        no_renames: bool,
    },
    IndexIgnoringSubmodules {
        no_renames: bool,
    },
    Head {
        no_renames: bool,
    },
    Commits {
        base: CommitBase,
        no_renames: bool,
    },
    Against {
        base: Revision,
        cached: bool,
        no_renames: bool,
    },
}

/// Internal request. The staged root contains an empty target directory.
/// The worker must prove that no index entry could have been omitted.
pub(crate) const OMIT_TARGET: &str = "--worktree-with-empty-target";

const WORKTREE_SEPARATE: &str = "--no-renames";
const HEAD: &str = "--diff-head";
const COMMITS: &str = "--diff-commits";
const CACHED_FROM: &str = "--cached-from";
const WORKING_FROM: &str = "--worktree-from";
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
            Self::Index { .. }
                | Self::IndexIgnoringSubmodules { .. }
                | Self::Commits { .. }
                | Self::Against { cached: true, .. }
        ) && output.names()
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
                let parent = if base.second_parent { "^2" } else { "" };
                let flag = if no_renames { " --no-renames" } else { "" };
                return Some(format!("{COMMITS} {}{parent}{flag}", base.first));
            }
            Self::Against {
                base,
                no_renames,
                cached,
            } => {
                let mode = if cached { CACHED_FROM } else { WORKING_FROM };
                let flag = if no_renames { " --no-renames" } else { "" };
                return Some(format!("{mode} {base}{flag}"));
            }
        };
        Some(marker.to_owned())
    }

    #[cfg(feature = "diff-worker")]
    fn with_revision(marker: &str) -> Option<Self> {
        let (mode, value) = marker.split_once(' ')?;
        let revision = value.strip_suffix(" --no-renames");
        let no_renames = revision.is_some();
        let name = revision.unwrap_or(value);
        if mode == COMMITS {
            return Some(Self::Commits {
                base: CommitBase::parse(name)?,
                no_renames,
            });
        }
        let base = Revision::parse(name)?;
        match mode {
            CACHED_FROM | WORKING_FROM if mode == CACHED_FROM || base != Revision::HEAD => {
                Some(Self::Against {
                    base,
                    cached: mode == CACHED_FROM,
                    no_renames,
                })
            }
            _ => None,
        }
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_marker(marker: &std::ffi::OsStr) -> Self {
        if let Some(source) = marker.to_str().and_then(Self::with_revision) {
            return source;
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Stat {
    Numbers,
    Summary,
    Graph,
}

/// A display format changes only the rendering of verified differences.
/// Replay patches and status never accept these request markers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Output {
    Patch,
    NameOnly,
    NameStatus,
    Stats { kind: Stat, minimal: bool },
}

impl Output {
    pub(crate) fn names(self) -> bool {
        matches!(self, Self::NameOnly | Self::NameStatus)
    }

    pub(crate) fn marker(self) -> Option<&'static str> {
        match self {
            Self::Patch => None,
            Self::NameOnly => Some("--diff-name-only"),
            Self::NameStatus => Some("--diff-name-status"),
            Self::Stats { kind, minimal } => Some(match (kind, minimal) {
                (Stat::Numbers, false) => "--diff-numstat",
                (Stat::Summary, false) => "--diff-shortstat",
                (Stat::Graph, false) => "--diff-stat",
                (Stat::Numbers, true) => "--diff-numstat --minimal",
                (Stat::Summary, true) => "--diff-shortstat --minimal",
                (Stat::Graph, true) => "--diff-stat --minimal",
            }),
        }
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn statistics() -> impl Iterator<Item = Self> {
        [Stat::Numbers, Stat::Summary, Stat::Graph]
            .into_iter()
            .flat_map(|kind| [false, true].map(|minimal| Self::Stats { kind, minimal }))
    }

    #[cfg(feature = "diff-worker")]
    pub(crate) fn from_marker(marker: &std::ffi::OsStr) -> Self {
        [Self::NameOnly, Self::NameStatus]
            .into_iter()
            .chain(Self::statistics())
            .find(|o| o.marker().is_some_and(|m| marker == m))
            .unwrap_or(Self::Patch)
    }
}

#[cfg(all(test, feature = "diff-worker"))]
#[test]
fn tree_comparison_markers_only_select_bounded_ancestors() {
    for name in ["HEAD~1", "HEAD~100", "HEAD^2", "HEAD~1^2", "HEAD~99^2"] {
        let base = CommitBase::parse(name).unwrap();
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
        "HEAD^",
        "HEAD^1",
        "HEAD^3",
        "HEAD^02",
        "HEAD~01^2",
        "HEAD~100^2",
        "HEAD^2^2",
        "HEAD^2~1",
        "HEAD^2 HEAD",
        "HEAD~1 --no-renames --no-renames",
    ] {
        let marker = format!("{COMMITS} {name}");
        assert!(!matches!(
            Source::from_marker(marker.as_ref()),
            Source::Commits { .. }
        ));
    }
}

#[cfg(all(test, feature = "diff-worker"))]
#[test]
fn only_cached_ancestor_name_comparisons_are_metadata_only() {
    for marker in [
        "--worktree-from HEAD^2",
        "--cached-from HEAD~1^2 --no-renames",
    ] {
        assert!(Source::with_revision(marker).is_none());
    }
    for name in ["HEAD", "HEAD~1", "HEAD~100"] {
        let base = Revision::parse(name).unwrap();
        for cached in [false, true] {
            if !cached && base == Revision::HEAD {
                assert!(Source::with_revision("--worktree-from HEAD").is_none());
                continue;
            }
            for no_renames in [false, true] {
                let source = Source::Against {
                    base,
                    cached,
                    no_renames,
                };
                let marker = source.marker().unwrap();
                assert_eq!(Source::with_revision(&marker), Some(source));
                for suffix in [" HEAD", " --cached", " --no-renames --no-renames"] {
                    assert!(Source::with_revision(&format!("{marker}{suffix}")).is_none());
                }
                assert_eq!(source.metadata_names(Output::NameOnly), cached);
                assert_eq!(source.metadata_names(Output::NameStatus), cached);
                assert!(!source.metadata_names(Output::Patch));
            }
        }
    }
}

#[cfg(all(test, feature = "diff-worker"))]
#[test]
fn statistic_formats_need_both_blobs_and_their_attributes() {
    for output in Output::statistics() {
        let marker = output.marker().unwrap();
        assert_eq!(Output::from_marker(marker.as_ref()), output);
        assert_eq!(
            Output::from_marker(format!("{marker} --cached").as_ref()),
            Output::Patch
        );
        assert!(!output.names());
        for source in [
            Source::Index { no_renames: false },
            Source::Commits {
                base: CommitBase::parse("HEAD~1").unwrap(),
                no_renames: true,
            },
            Source::Against {
                base: Revision::HEAD,
                cached: true,
                no_renames: true,
            },
        ] {
            assert!(!source.metadata_names(output));
        }
    }
}
