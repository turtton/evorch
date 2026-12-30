//! The references a lane's report names, with what the core verified about them at one read.
use crate::{
    namespaces::{
        artifacts::ArtifactMetadata,
        lanes::{LaneReportRefView, MAX_LANE_REPORT_REFS},
        pull_requests::{
            ChecksVerdict, DiffTotalsView, PullRequestRef, PullRequestState, ReviewDecision,
        },
    },
    validation::{ValidationError, check_count, check_line},
    wire::Revision,
};
use serde::{Deserialize, Serialize};

/// Longest title or branch name of a [`PullRequestCardView`], in bytes.
pub const MAX_REF_LABEL_BYTES: usize = 256;

/// Why a reference could not be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefUnavailableReason {
    /// The report's lane thread has no such artifact or pull request.
    NotFound,
    /// The lane thread holds no active link to the pull request.
    Unlinked,
    /// The caller may not read artifact metadata.
    Denied,
    /// The stored artifact does not match what was recorded for it.
    Unverified,
    /// What is stored about it cannot be read or shown.
    Unreadable,
}

/// What the core verified at this read. It is never stored: read again to refresh it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum RefResolution {
    /// The artifact as `ArtifactsQuery::Get` describes it.
    Artifact {
        metadata: ArtifactMetadata,
    },
    /// The pull request of the lane thread's active link.
    PullRequest {
        card: PullRequestCardView,
    },
    Unavailable {
        reason: RefUnavailableReason,
    },
}

/// What the core has stored about a linked pull request. A value that was never fetched is
/// absent, not zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequestCardView {
    pub pull_request: PullRequestRef,
    pub link_revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    /// Absent before the first successful fetch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<PullRequestState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewDecision>,
    /// Present for an open pull request whose facts were fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<ChecksVerdict>,
    /// The last attempt to fetch failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fetch_failed: bool,
    /// Diff totals for display only (ADR 0043).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_totals: Option<DiffTotalsView>,
}

impl PullRequestCardView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.pull_request.validate()?;
        for (field, label) in [
            ("title", &self.title),
            ("head_branch", &self.head_branch),
            ("base_branch", &self.base_branch),
        ] {
            if let Some(label) = label {
                check_line(field, label, MAX_REF_LABEL_BYTES, true)?;
            }
        }
        Ok(())
    }
}

/// One reference of a report: what the lane claimed, and what it resolved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportRefView {
    pub claim: LaneReportRefView,
    /// Present exactly for artifact and pull request claims; a path, url or text is never
    /// resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<RefResolution>,
}

impl ReportRefView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.claim.check()?;
        let inconsistent = |reason| ValidationError::Inconsistent {
            field: "resolution",
            reason,
        };
        let resolvable = matches!(
            self.claim,
            LaneReportRefView::Artifact { .. } | LaneReportRefView::PullRequest { .. }
        );
        match &self.resolution {
            None if resolvable => Err(inconsistent("the claim is resolved")),
            None => Ok(()),
            Some(_) if !resolvable => Err(inconsistent("the claim is never resolved")),
            Some(RefResolution::Unavailable { .. }) => Ok(()),
            Some(RefResolution::Artifact { metadata }) => {
                let LaneReportRefView::Artifact { id } = &self.claim else {
                    return Err(inconsistent("an artifact for another kind of claim"));
                };
                if metadata.reference.artifact_id != *id {
                    return Err(inconsistent("another artifact than the claim"));
                }
                crate::namespaces::artifacts::metadata(metadata)
            }
            Some(RefResolution::PullRequest { card }) => {
                let LaneReportRefView::PullRequest { repo, number } = &self.claim else {
                    return Err(inconsistent("a pull request for another kind of claim"));
                };
                let named = &card.pull_request;
                if named.provider != "github"
                    || named.host != "github.com"
                    || named.repository != repo.trim().to_ascii_lowercase()
                    || named.number != *number
                {
                    return Err(inconsistent("another pull request than the claim"));
                }
                card.validate()
            }
        }
    }
}

/// The references of one report: those shown and those counted as unreadable stay within what
/// a report may name.
pub(crate) fn check_report_refs(
    refs: &[ReportRefView],
    unreadable: u32,
) -> Result<(), ValidationError> {
    check_count(
        "artifact_refs",
        refs.len().saturating_add(unreadable as usize),
        MAX_LANE_REPORT_REFS,
    )?;
    refs.iter().try_for_each(ReportRefView::validate)
}
