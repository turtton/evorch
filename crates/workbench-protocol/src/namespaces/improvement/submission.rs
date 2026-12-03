//! The producer-specific report command and the common, scope-bound submission
//! protocol. No client supplies the content being confirmed or the destination.
use serde::{Deserialize, Serialize};

use crate::{
    ids::{ImprovementCandidateId, OperationId, ProjectId},
    validation::{ValidationError, check_bytes, check_line},
    wire::Revision,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportImprovement {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub candidate: ImprovementCandidateId,
    pub expected_revision: Revision,
    /// Quote the reporting settings shown on the button, including its mode.
    pub expected_settings: String,
}

/// Prepare a confirmation-only GitHub draft from a setup diagnostic summary the
/// core issued. The project, content, destination and mode are never supplied
/// by the client: the core fixes the reserved setup project and renders the
/// public report itself. `operation_id` doubles as the draft reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareSetupIssue {
    pub operation_id: OperationId,
    /// The summary reference returned by `get_setup_summary`.
    pub summary_ref: OperationId,
    /// Quote the setup reporting settings the summary displayed.
    pub expected_settings: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmIssueSubmission {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub draft_ref: OperationId,
    pub expected_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveIssueSubmission {
    pub operation_id: OperationId,
    pub project: ProjectId,
    pub draft_ref: OperationId,
    pub expected_attempt_id: OperationId,
    pub decision: ResolutionDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResolutionDecision {
    Created { issue_url: String },
    NotCreated,
}

impl ResolveIssueSubmission {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        match &self.decision {
            ResolutionDecision::Created { issue_url } => {
                check_line("issue_url", issue_url, 200, false)
            }
            ResolutionDecision::NotCreated => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetIssueSubmission {
    pub project: ProjectId,
    pub draft_ref: OperationId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportingMode {
    Confirm,
    Auto,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueReporting {
    pub mode: ReportingMode,
    /// Fully qualified destination, e.g. `github.com/owner/repo`.
    pub repository: String,
    pub settings_digest: String,
}

impl IssueReporting {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("repository", &self.repository, 160, false)?;
        validate_digest("settings_digest", &self.settings_digest)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmissionView {
    pub draft_ref: OperationId,
    /// No outcome while the core prepares or confirms the draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<SubmissionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<ResolutionTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolutionTarget {
    pub attempt_id: OperationId,
    pub repository: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubmissionState {
    Disabled,
    Unsupported,
    AwaitingConfirmation {
        preview: IssuePreview,
    },
    Sending,
    Sent {
        issue_url: String,
        issue_number: u64,
    },
    AlreadySent,
    NeedsAttention {
        message: String,
    },
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuePreview {
    pub repository: String,
    pub title: String,
    pub body: String,
    pub digest: String,
}

impl SubmissionView {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(target) = &self.resolution {
            check_line("repository", &target.repository, 160, false)?;
        }
        match &self.state {
            Some(SubmissionState::AwaitingConfirmation { preview }) => {
                check_line("repository", &preview.repository, 160, false)?;
                check_line("title", &preview.title, 200, false)?;
                check_bytes("body", &preview.body, 8 * 1024, false)?;
                validate_digest("digest", &preview.digest)
            }
            Some(SubmissionState::Sent { issue_url, .. }) => {
                check_line("issue_url", issue_url, 200, false)
            }
            Some(SubmissionState::NeedsAttention { message }) => {
                check_line("message", message, 512, false)
            }
            _ => Ok(()),
        }
    }
}

pub(super) fn validate_digest(field: &'static str, value: &str) -> Result<(), ValidationError> {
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
