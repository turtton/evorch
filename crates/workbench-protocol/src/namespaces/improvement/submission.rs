//! The producer-specific report command and the common, scope-bound submission
//! protocol. No client supplies the content being confirmed or the destination.
use serde::{Deserialize, Serialize};

use crate::{
    ids::{ImprovementCandidateId, OperationId, ProjectId},
    validation::{ValidationError, check_bytes, check_line, check_text},
    wire::Revision,
};

/// The reserved ledger scope of free-text reports. It is not a project of the
/// user and needs neither a project root nor the Settings assistant's workspace.
pub const REPORT_SCOPE_ID: &str = "evorch-report";
/// Longest title of a free-text report, in bytes.
pub const MAX_MANUAL_TITLE_BYTES: usize = 160;
/// Longest "What happened" text of a free-text report, in bytes.
pub const MAX_MANUAL_BODY_BYTES: usize = 4096;
/// Longest GitHub login `gh` may show as the signed-in account, in bytes.
pub const MAX_GH_ACCOUNT_BYTES: usize = 64;

/// Prepare a confirmation-only GitHub draft from text the person wrote. The
/// client passes the original text; the core renders the public report itself
/// (it adds only what the person asked for) and shows the full text back for
/// confirmation. `operation_id` doubles as the draft reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareManualIssue {
    pub operation_id: OperationId,
    /// One line, not empty once trimmed.
    pub title: String,
    /// Not empty once trimmed.
    pub body: String,
    /// Add the evorch version and the OS to the report.
    pub include_environment: bool,
    /// A summary reference returned by `get_setup_summary` to attach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_summary: Option<OperationId>,
    /// Quote the reporting settings (`IssueReportingStatus::reporting`) the form showed.
    pub expected_settings: String,
}

impl PrepareManualIssue {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("title", &self.title, MAX_MANUAL_TITLE_BYTES, false)?;
        if self.title.trim().is_empty() {
            return Err(ValidationError::Empty { field: "title" });
        }
        check_text("body", &self.body, MAX_MANUAL_BODY_BYTES, false)?;
        if self.body.trim().is_empty() {
            return Err(ValidationError::Empty { field: "body" });
        }
        validate_digest("expected_settings", &self.expected_settings)
    }
}

/// Whether and as whom `gh` can create an issue, as the core last found out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum GhState {
    /// Nobody asked `gh` yet.
    NotChecked,
    /// A check is running.
    Checking,
    /// `gh` is not on the PATH.
    Missing,
    /// `gh` is older than the oldest version this check supports.
    Outdated,
    /// `gh` runs and has no usable login for github.com.
    SignedOut,
    /// `gh` ran but could not confirm the sign-in (token not accepted, GitHub
    /// unreachable, an unreadable answer).
    Unconfirmed,
    SignedIn {
        /// The login, when `gh` reported one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
}

/// Ask for the state of free-text reporting. `check_gh` asks the core to run
/// `gh` now; otherwise the last answer (or the PATH check) is returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetIssueReporting {
    pub check_gh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueReportingStatus {
    /// The settings free-text reports follow (`[issue_submission]` only). Absent
    /// when the settings cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporting: Option<IssueReporting>,
    pub gh: GhState,
}

impl IssueReportingStatus {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if let Some(reporting) = &self.reporting {
            reporting.validate()?;
        }
        if let GhState::SignedIn {
            account: Some(account),
        } = &self.gh
        {
            validate_account(account)?;
        }
        Ok(())
    }
}

/// A GitHub login: letters, digits, `-` and `_` (the core accepts nothing else).
pub fn validate_account(account: &str) -> Result<(), ValidationError> {
    check_line("account", account, MAX_GH_ACCOUNT_BYTES, false)?;
    if !account
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ValidationError::InvalidChars { field: "account" });
    }
    Ok(())
}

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
    /// The GitHub login the confirmation screen showed as the sender. The core
    /// sends nothing unless `gh` is signed in as this account just before it
    /// creates the issue. Absent when `gh` did not report a login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_account: Option<String>,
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
