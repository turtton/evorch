//! The references a lane's report or a question group names, with what the core verified about
//! them at one read.
use crate::{
    ids::{RunId, ThreadId},
    limits::MAX_TITLE_BYTES,
    namespaces::{
        artifacts::ArtifactMetadata,
        execution::plan::PlanTaskStatus,
        lanes::{LaneReportRefView, LaneReportStatus, MAX_LANE_REPORT_REFS},
        pull_requests::{
            ChecksVerdict, DiffTotalsView, PullRequestRef, PullRequestState, ReviewDecision,
        },
    },
    validation::{ValidationError, check_bytes, check_count, check_line},
    wire::{Revision, Sequence, UnixMillis},
};
use serde::{Deserialize, Serialize};

/// Longest title or branch name of a [`PullRequestCardView`], and longest plan task title, in
/// bytes.
pub const MAX_REF_LABEL_BYTES: usize = 256;
/// The most references the asker of one question group may name.
pub const MAX_QUESTION_REFS: usize = 8;
/// The most wake sources one question group lists beside them.
pub const MAX_WAKE_REFS: usize = 8;
/// The most references of one group one read reports, shown and unreadable together: both
/// lists and one count for unreadable wake counts.
const MAX_GROUP_REFS: usize = MAX_QUESTION_REFS + MAX_WAKE_REFS + 1;
/// Longest lane or plan task id a question reference may name, in bytes.
const MAX_LANE_ID_BYTES: usize = 128;
const MAX_TASK_ID_BYTES: usize = 256;

/// Why a reference could not be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefUnavailableReason {
    /// The owning thread has no such artifact, pull request, report, task or run.
    NotFound,
    /// The owning thread holds no active link to the pull request.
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
    /// The pull request of the owning thread's active link.
    PullRequest {
        card: PullRequestCardView,
    },
    /// A report of a lane. Only a question reference names one.
    LaneReport {
        lane_thread: ThreadId,
        status: LaneReportStatus,
        summary: String,
        created_at: UnixMillis,
    },
    /// A task of the conversation plan. Only a question reference names one.
    PlanTask {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<PlanTaskStatus>,
    },
    /// The conversation thread of a run. Only a question reference names one.
    Run {
        thread: ThreadId,
    },
    /// A delivered reminder of the asking conversation. Only a wake reference names one.
    Reminder {
        due_at: UnixMillis,
        /// The first line of its text.
        summary: String,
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
                if !card_matches(repo, *number, card) {
                    return Err(inconsistent("another pull request than the claim"));
                }
                card.validate()
            }
            Some(
                RefResolution::LaneReport { .. }
                | RefResolution::PlanTask { .. }
                | RefResolution::Reminder { .. }
                | RefResolution::Run { .. },
            ) => Err(inconsistent("not a resolution of a report reference")),
        }
    }
}

/// Whether `card` is the pull request `repo#number` names.
fn card_matches(repo: &str, number: u64, card: &PullRequestCardView) -> bool {
    let named = &card.pull_request;
    named.provider == "github"
        && named.host == "github.com"
        && named.repository == repo.trim().to_ascii_lowercase()
        && named.number == number
}

/// What a question group refers to, as it was asked. A claim says where to look and is not a
/// permission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuestionRefClaim {
    LaneReport {
        lane_id: String,
        seq: Sequence,
    },
    Artifact {
        id: String,
    },
    PullRequest {
        repo: String,
        #[serde(with = "crate::wire")]
        number: u64,
    },
    PlanTask {
        task_id: String,
    },
    Run {
        run: RunId,
    },
    /// A delivered reminder; only ever a wake source.
    Reminder {
        id: String,
    },
}

impl QuestionRefClaim {
    /// The wire's rule for a claim: the identifier is well formed for its kind.
    pub fn check(&self) -> Result<(), ValidationError> {
        let malformed = |reason| ValidationError::OutOfRange {
            field: "claim",
            reason,
        };
        match self {
            Self::LaneReport { lane_id, seq } => {
                check_bytes("claim.lane_id", lane_id, MAX_LANE_ID_BYTES, false)?;
                if !lane_id.is_ascii() || seq.0 == 0 {
                    return Err(malformed("expected a lane id and a report from 1"));
                }
                Ok(())
            }
            Self::Artifact { id } => {
                let valid = id.strip_prefix("artifact-").is_some_and(|hex| {
                    hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
                });
                if !valid {
                    return Err(malformed("expected an artifact id"));
                }
                Ok(())
            }
            Self::PullRequest { repo, number } => {
                if !is_repository(repo) || !(1..=u64::from(u32::MAX)).contains(number) {
                    return Err(malformed("expected owner/name and a pull request number"));
                }
                Ok(())
            }
            Self::PlanTask { task_id } => {
                check_line("claim.task_id", task_id, MAX_TASK_ID_BYTES, false)?;
                if task_id.chars().any(char::is_whitespace) {
                    return Err(malformed("a task id has no whitespace"));
                }
                Ok(())
            }
            Self::Run { .. } => Ok(()),
            Self::Reminder { id } => check_line("claim.id", id, MAX_REF_LABEL_BYTES, false),
        }
    }
}

/// `owner/name` in GitHub's characters.
fn is_repository(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let owner_ok = !owner.is_empty()
        && owner.len() <= 39
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let name_ok = !name.is_empty()
        && name.len() <= 100
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    owner_ok && name_ok
}

/// Who added a question reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionRefOrigin {
    /// Named by the agent that asked.
    Lead,
    /// Added by the core: it woke the asker since its last turn end.
    Wake,
    /// Named by the agent that asked, and it also woke it.
    LeadAndWake,
}

/// One reference of a question group: what was claimed, and what it resolved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionRefView {
    pub claim: QuestionRefClaim,
    pub origin: QuestionRefOrigin,
    pub resolution: RefResolution,
}

impl QuestionRefView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.claim.check()?;
        self.check_origin()?;
        let inconsistent = |reason| ValidationError::Inconsistent {
            field: "resolution",
            reason,
        };
        match (&self.claim, &self.resolution) {
            (_, RefResolution::Unavailable { .. }) => Ok(()),
            (QuestionRefClaim::Artifact { id }, RefResolution::Artifact { metadata }) => {
                if metadata.reference.artifact_id != *id {
                    return Err(inconsistent("another artifact than the claim"));
                }
                crate::namespaces::artifacts::metadata(metadata)
            }
            (
                QuestionRefClaim::PullRequest { repo, number },
                RefResolution::PullRequest { card },
            ) => {
                if !card_matches(repo, *number, card) {
                    return Err(inconsistent("another pull request than the claim"));
                }
                card.validate()
            }
            (QuestionRefClaim::LaneReport { .. }, RefResolution::LaneReport { summary, .. }) => {
                check_bytes("summary", summary, MAX_TITLE_BYTES, true)
            }
            (QuestionRefClaim::PlanTask { .. }, RefResolution::PlanTask { title, .. }) => {
                check_line("title", title, MAX_REF_LABEL_BYTES, true)
            }
            (QuestionRefClaim::Run { .. }, RefResolution::Run { .. }) => Ok(()),
            (QuestionRefClaim::Reminder { .. }, RefResolution::Reminder { summary, .. }) => {
                check_line("summary", summary, MAX_REF_LABEL_BYTES, true)
            }
            _ => Err(inconsistent("a resolution of another kind than the claim")),
        }
    }

    /// Which kinds of claim each origin can carry.
    fn check_origin(&self) -> Result<(), ValidationError> {
        use QuestionRefClaim as Claim;
        let carried = match self.origin {
            QuestionRefOrigin::Lead => !matches!(self.claim, Claim::Reminder { .. }),
            QuestionRefOrigin::Wake => matches!(
                self.claim,
                Claim::LaneReport { .. } | Claim::Run { .. } | Claim::Reminder { .. }
            ),
            QuestionRefOrigin::LeadAndWake => {
                matches!(self.claim, Claim::LaneReport { .. } | Claim::Run { .. })
            }
        };
        if carried {
            Ok(())
        } else {
            Err(ValidationError::Inconsistent {
                field: "origin",
                reason: "a claim of a kind the origin cannot carry",
            })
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

/// What woke the asker of a question group since its last turn end, beyond the references that
/// list it: the sources counted but not listed, and how complete the record is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionWakeView {
    /// Recorded sources that no reference lists.
    pub omitted: u32,
    /// Distinct sources: the listed, the named and the omitted ones together. A lower bound
    /// when `overflow` or `incomplete` is set.
    pub total: u32,
    /// Some sources could not be recorded or read: there are at least `total`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub overflow: bool,
    /// The core restarted in this period: sources from before are missing, and `total` counts
    /// those since.
    #[serde(default, skip_serializing_if = "is_false")]
    pub incomplete: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The references of one question group: the named and the wake ones each stay within their
/// limit, and all of them with those counted as unreadable within what one read reports.
/// References to sources that woke the asker come with wake counts that account for them.
pub(crate) fn check_question_refs(
    refs: &[QuestionRefView],
    unreadable: u32,
    wake: Option<&QuestionWakeView>,
) -> Result<(), ValidationError> {
    let count = |wanted| refs.iter().filter(|r| r.origin == wanted).count();
    let listed = count(QuestionRefOrigin::Wake);
    let both = count(QuestionRefOrigin::LeadAndWake);
    check_count(
        "refs",
        count(QuestionRefOrigin::Lead) + both,
        MAX_QUESTION_REFS,
    )?;
    check_count("refs", listed, MAX_WAKE_REFS)?;
    check_count(
        "refs",
        refs.len().saturating_add(unreadable as usize),
        MAX_GROUP_REFS,
    )?;
    let inconsistent = |reason| ValidationError::Inconsistent {
        field: "wake",
        reason,
    };
    match wake {
        None if listed + both > 0 => return Err(inconsistent("wake references without counts")),
        None => {}
        Some(wake) => {
            let accounted = u32::try_from(listed + both)
                .ok()
                .and_then(|shown| shown.checked_add(wake.omitted));
            if accounted.is_none_or(|accounted| accounted > wake.total) {
                return Err(inconsistent("fewer sources in all than are accounted for"));
            }
        }
    }
    refs.iter().try_for_each(QuestionRefView::validate)
}
