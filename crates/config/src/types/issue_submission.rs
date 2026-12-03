//! Trusted user settings for the explicit issue submission action.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum IssueSubmissionMode {
    #[default]
    Confirm,
    Auto,
    Disabled,
}

/// A normalized GitHub.com repository. The host never infers the destination
/// from a checkout, remote or environment variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct IssueRepository(String);

impl IssueRepository {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for IssueRepository {
    fn default() -> Self {
        Self("turtton/evorch".into())
    }
}

impl TryFrom<String> for IssueRepository {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        const INVALID: &str = "repository must be a GitHub.com owner/repo (without a host or URL)";
        let (owner, repo) = value.split_once('/').ok_or(INVALID)?;
        if owner.is_empty()
            || owner.len() > 39
            || owner.starts_with('-')
            || owner.ends_with('-')
            || owner.contains("--")
            || !owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || repo.is_empty()
            || repo.len() > 100
            || matches!(repo, "." | "..")
            || repo.to_ascii_lowercase().ends_with(".git")
            || !repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(INVALID);
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct IssueSubmissionConfig {
    /// `confirm` (default) requires a preview and explicit consent. `auto` sends
    /// a manual self-improvement report without a preview; setup reports always
    /// require a preview and consent. `disabled` forbids sending.
    pub mode: IssueSubmissionMode,
    /// GitHub.com destination as `owner/repo`. User configuration only.
    pub repository: IssueRepository,
}
