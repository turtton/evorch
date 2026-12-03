//! Local setup diagnostics. These replies are not events or operation receipts.
use serde::{Deserialize, Serialize};

use crate::{
    ids::{OperationId, ProjectId, RunId, ThreadId},
    namespaces::improvement::submission::IssueReporting,
    validation::{ValidationError, check_bytes, check_count, check_line},
};

pub const MAX_SETUP_FAILURES: usize = 20;
pub const MAX_SETUP_SUMMARY_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupFailureScope {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub run: RunId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupFailureSelection {
    pub scope: SetupFailureScope,
    pub list_ref: OperationId,
    pub failure_ref: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetSetupSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<SetupFailureSelection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupFailureClass {
    Auth,
    Transport,
    Timeout,
    RateLimited,
    Quota,
    InvalidResponse,
    Server,
    Http,
    Other,
}

impl SetupFailureClass {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auth => "Authentication",
            Self::Transport => "Transport",
            Self::Timeout => "Timeout",
            Self::RateLimited => "Rate limited",
            Self::Quota => "Quota",
            Self::InvalidResponse => "Invalid response",
            Self::Server => "Provider server error",
            Self::Http => "HTTP error",
            Self::Other => "Other provider failure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupFailureCandidate {
    pub failure_ref: OperationId,
    pub class: SetupFailureClass,
    /// RFC 3339 UTC, omitted if the stored timestamp is out of range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_utc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupFailureList {
    pub list_ref: OperationId,
    pub candidates: Vec<SetupFailureCandidate>,
}

impl SetupFailureList {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_count("candidates", self.candidates.len(), MAX_SETUP_FAILURES)?;
        for entry in &self.candidates {
            if let Some(at) = &entry.at_utc {
                check_line("at_utc", at, 32, false)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupSummaryView {
    pub summary_ref: OperationId,
    /// Host-rendered text, identical for display, copy and explicit consultation.
    pub text: String,
    /// The user's setup reporting settings as the core read them. Absent when
    /// they cannot be read, in which case no report can be prepared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_reporting: Option<IssueReporting>,
}

impl SetupSummaryView {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_bytes("text", &self.text, MAX_SETUP_SUMMARY_BYTES, false)?;
        self.issue_reporting
            .as_ref()
            .map_or(Ok(()), IssueReporting::validate)
    }
}
