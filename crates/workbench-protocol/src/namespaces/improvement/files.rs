//! Review of instruction files (skills, `AGENTS.md`): the manual start, the proposals an
//! independent reviewer approved, and a person's decision on them.
//!
//! No client supplies a path, a patch or replacement text. A proposal is named by the id the
//! core issued; a confirmation quotes the digest of what the person saw, and the core
//! resolves the file again, compares every byte with the file the proposal was made from and
//! writes only what it previewed. An advisory has no edit: it can be read and closed, and a
//! confirmation naming one is refused.
use serde::{Deserialize, Serialize};

use crate::{
    ids::{FileProposalId, OperationId, ProjectId},
    validation::{ValidationError, check_bytes, check_count, check_line},
};

pub const MAX_REVIEW_FILES: usize = 16;
pub const MAX_PROPOSALS: usize = 200;
pub const MAX_HUNKS: usize = 16;
pub const MAX_DIFF_LINES: usize = 600;
pub const MAX_LINE_BYTES: usize = 2048;
pub const MAX_REASON_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileScope {
    Project,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    AgentsMd,
    Skill,
}

/// A user-scope file a person chose to have reviewed, by the key `list_review_targets` gave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFileRef {
    pub key: String,
}

/// Ask for a review of what is in use. The project's own files are named by two switches;
/// a user file is reviewed only when it is listed here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartInstructionReview {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub memory: bool,
    pub project_instructions: bool,
    pub project_skills: bool,
    #[serde(default)]
    pub user_files: Vec<ReviewFileRef>,
}

impl StartInstructionReview {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("user_files", self.user_files.len(), MAX_REVIEW_FILES)?;
        self.user_files
            .iter()
            .try_for_each(|file| check_line("key", &file.key, 128, false))
    }
}

/// Confirm a pending file edit exactly as previewed, or close one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideFileProposal {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub proposal: FileProposalId,
    /// The digest of the proposal as the person saw it.
    pub expected_digest: String,
    /// The `preview_digest` of the detail the person saw. A confirmation without it, or with
    /// one the file no longer gives, writes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_digest: Option<String>,
}

/// What a confirmation or a closing left the proposal as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDecision {
    pub proposal: FileProposalId,
    pub state: ProposalState,
    /// Whether this call changed anything (a repeat of the same operation did not).
    pub changed: bool,
    /// Why nothing was written, when that is the case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl FileDecision {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(message) = &self.message {
            check_line("message", message, 512, false)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListFileProposals {
    pub project: ProjectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetFileProposal {
    pub project: ProjectId,
    pub proposal: FileProposalId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetReviewJob {
    pub project: ProjectId,
    pub job: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewJobState {
    Running,
    /// It ended; `proposals` says how many it published (none when nothing was worth changing).
    Finished,
    Failed,
    /// It was stopped before it ended.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewJobStatus {
    pub state: ReviewJobState,
    pub proposals: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListReviewTargets {
    pub project: ProjectId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewSkip {
    /// Self improvement or lesson collection is off.
    Disabled,
    /// No learning route is configured.
    NoRoute,
    /// Nothing the request chose can be reviewed.
    NothingToReview,
    /// This operation was already accepted.
    Duplicate,
    /// The day's learning quota is spent.
    Quota,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewStart {
    /// The review runs; its approved proposals appear in `list_file_proposals`. `job` names
    /// the learning job, for `get_review_job`.
    Started {
        job: String,
    },
    Skipped {
        reason: ReviewSkip,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalKind {
    FileEdit,
    Advisory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalState {
    Pending,
    Applying,
    Applied,
    Dismissed,
    /// The file is no longer what the proposal was made from.
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileProposalSummary {
    pub proposal: FileProposalId,
    pub kind: ProposalKind,
    pub state: ProposalState,
    pub scope: FileScope,
    pub file_kind: FileKind,
    /// `AGENTS.md`, `skill release`.
    pub target: String,
    /// The first line of the reason.
    pub headline: String,
    /// What a confirmation quotes.
    pub digest: String,
    pub created_ms: u64,
}

impl FileProposalSummary {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("target", &self.target, 256, false)?;
        check_line("headline", &self.headline, 512, true)?;
        validate_digest("digest", &self.digest)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileProposalList {
    pub proposals: Vec<FileProposalSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    /// A line of the file next to the change, shown as it is and not changed.
    Context,
    Removed,
    Added,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// One edit in its place: the lines of the file before it, the lines that go away, the lines
/// that take their place, and the lines of the file after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffHunk {
    /// The line of the file the first removed or added line stands at (1-based). Absent when
    /// the file is no longer the one the proposal was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    /// The nearest heading above the change, so the same sentence under two headings can be
    /// told apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileProposalDetail {
    pub summary: FileProposalSummary,
    pub reason: String,
    pub review_rationale: String,
    /// Where the file is, for a person to open it: the project-relative path, or the
    /// home-relative path of a user file.
    pub location: String,
    pub hunks: Vec<DiffHunk>,
    /// Names the change as shown with its place in the file. Present only when every hunk
    /// has its place and the diff is whole: a change that cannot be shown so cannot be confirmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_digest: Option<String>,
    /// True when a limit of the wire cut the diff: such a proposal cannot be confirmed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Why a proposal could not be applied or is stale, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl FileProposalDetail {
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.summary.validate()?;
        if let Some(digest) = &self.preview_digest {
            validate_digest("preview_digest", digest)?;
        }
        check_bytes("reason", &self.reason, MAX_REASON_BYTES, true)?;
        check_bytes(
            "review_rationale",
            &self.review_rationale,
            MAX_REASON_BYTES,
            true,
        )?;
        check_line("location", &self.location, 512, true)?;
        check_count("hunks", self.hunks.len(), MAX_HUNKS)?;
        let mut lines = 0;
        for hunk in &self.hunks {
            if let Some(heading) = &hunk.heading {
                check_line("heading", heading, MAX_LINE_BYTES, true)?;
            }
            lines += hunk.lines.len();
            for line in &hunk.lines {
                check_bytes("line", &line.text, MAX_LINE_BYTES, true)?;
            }
        }
        check_count("lines", lines, MAX_DIFF_LINES)?;
        if let Some(message) = &self.message {
            check_line("message", message, 512, false)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewTargetView {
    pub scope: FileScope,
    pub kind: FileKind,
    /// What `StartInstructionReview::user_files` names.
    pub key: String,
    pub label: String,
    pub location: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewTargetList {
    /// Whether a review can start at all (self improvement is on and a route is set).
    pub enabled: bool,
    pub targets: Vec<ReviewTargetView>,
}

impl ReviewTargetList {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("targets", self.targets.len(), 256)?;
        self.targets.iter().try_for_each(|target| {
            check_line("key", &target.key, 128, false)?;
            check_line("label", &target.label, 256, false)?;
            check_line("location", &target.location, 512, true)
        })
    }
}

impl FileProposalList {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_count("proposals", self.proposals.len(), MAX_PROPOSALS)?;
        self.proposals
            .iter()
            .try_for_each(FileProposalSummary::validate)
    }
}

pub fn validate_digest(field: &'static str, value: &str) -> Result<(), ValidationError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(ValidationError::Inconsistent {
            field,
            reason: "expected a SHA-256 digest",
        });
    }
    Ok(())
}
