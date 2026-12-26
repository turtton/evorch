use std::{collections::BTreeMap, num::NonZeroU32};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum EscalationApproval {
    /// `quick` is a load-time migration alias only; the generated schema intentionally
    /// lists only `auto`, `user`, `off`, and `yolo`. Runtime compatibility is not schema compatibility.
    #[default]
    #[serde(alias = "quick")]
    Auto,
    User,
    Off,
    /// Skips execution review for shell escalation, out-of-boundary file operations,
    /// web_fetch, browser_navigate, and browser_upload_file. Agent shell commands run
    /// without the sandbox or its CPU quota, and web_fetch and web_search without
    /// NetworkGuard's HTTPS and link-local/CGNAT/fe80 address checks. Tool policy Deny,
    /// the browser and MCP network checks, upload checks, size limits, credential checks
    /// and independent consent requirements remain.
    Yolo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    /// Aggregate CPU quota in logical cores for sandbox shells. Omission uses a host default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_limit: Option<NonZeroU32>,
    /// Enables Web tools exposed by a role; each call still follows its tool policy.
    pub web_tools_enabled: bool,
    #[serde(default)]
    pub escalation_approval: EscalationApproval,
    #[serde(default)]
    pub escalate_to_user_on_deny: bool,
    /// Free-form guidance the `auto` reviewer of shell, file, web and upload calls receives after
    /// its fixed instruction (at most 4096 bytes). Only the main user `config.toml` sets it; the
    /// same key in an included file, the project configuration, the environment or the command
    /// line is discarded. It cannot relax the rules on secrets, on changes to the escalation or
    /// review settings, or on lead-thread evidence, and it is not applied when the file lies in a
    /// location an agent can write.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_review_prompt: Option<String>,
    /// Required status checks per repository, for the `auto` review of a `gh pr merge`. Each key is
    /// a repository exactly as the merge command's `--repo` names it (`owner/name`); each value
    /// lists check names. For such a merge the reviewer is shown, for each listed name, the state
    /// the run's own `gh pr checks` reported (or `missing`). Names read from `gh` output are never
    /// shown. Only the built-in defaults and the user layers set it; the project configuration,
    /// the environment and the command line are discarded. Default: none (counts only). A name is
    /// 1 to 100 characters of ASCII letters, digits, space and `_ . / : ( ) [ ] + @ , = # -`, not
    /// starting or ending with a space; at most 64 names per repository and 64 repositories.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub merge_required_checks: BTreeMap<String, Vec<String>>,
    /// Settings of the macOS tool sandbox (Seatbelt); other platforms ignore them.
    #[serde(default)]
    pub macos: SandboxMacosConfig,
}

const MAX_REQUIRED_CHECK_REPOS: usize = 64;
const MAX_REQUIRED_CHECKS_PER_REPO: usize = 64;
const MAX_REQUIRED_CHECK_NAME_CHARS: usize = 100;
const MAX_REQUIRED_CHECK_REPO_BYTES: usize = 256;

fn invalid_required_checks(path: String, message: &str) -> crate::ConfigError {
    crate::ConfigError::InvalidField {
        path,
        message: message.to_owned(),
    }
}

/// Whether `repo` is a repository selector the merge gate can match: up to 256 bytes of ASCII
/// letters, digits and `. _ -`, starting with a letter or digit, with one or two `/`.
fn required_checks_repo_is_valid(repo: &str) -> bool {
    repo.len() <= MAX_REQUIRED_CHECK_REPO_BYTES
        && repo.starts_with(|c: char| c.is_ascii_alphanumeric())
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
        && (1..=2).contains(&repo.bytes().filter(|b| *b == b'/').count())
}

fn required_check_name_is_valid(name: &str) -> bool {
    (1..=MAX_REQUIRED_CHECK_NAME_CHARS).contains(&name.chars().count())
        && !name.starts_with(' ')
        && !name.ends_with(' ')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " _./:()[]+@,=#-".contains(c))
}

impl SandboxConfig {
    /// Checks `merge_required_checks`. The messages name the offending entry by position and never
    /// echo a value.
    ///
    /// # Errors
    /// A repository key or a check name outside the documented form, or more entries than allowed.
    pub fn validate(&self) -> Result<(), crate::ConfigError> {
        let path = "sandbox.merge_required_checks";
        if self.merge_required_checks.len() > MAX_REQUIRED_CHECK_REPOS {
            return Err(invalid_required_checks(
                path.to_owned(),
                "has more than 64 repositories",
            ));
        }
        for (index, (repo, names)) in self.merge_required_checks.iter().enumerate() {
            let entry = format!("{path}.<repository #{index}>");
            if !required_checks_repo_is_valid(repo) {
                return Err(invalid_required_checks(
                    entry,
                    "the repository must be `owner/name` (ASCII letters, digits, `.`, `_`, `-`)",
                ));
            }
            if names.len() > MAX_REQUIRED_CHECKS_PER_REPO {
                return Err(invalid_required_checks(
                    entry,
                    "lists more than 64 check names",
                ));
            }
            if let Some(position) = names
                .iter()
                .position(|name| !required_check_name_is_valid(name))
            {
                return Err(invalid_required_checks(
                    format!("{entry}[{position}]"),
                    "a check name must be 1 to 100 characters of ASCII letters, digits, space \
                     and `_ . / : ( ) [ ] + @ , = # -`, without a leading or trailing space",
                ));
            }
        }
        Ok(())
    }
}

/// Settings of the macOS tool sandbox (Seatbelt, ADR 0052).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxMacosConfig {
    /// Lets sandboxed commands and file tools read and run what Homebrew installed (its prefix,
    /// without `var/`). `false` removes the prefix; declare the parts you need as allowed
    /// directories instead. Read when the core starts.
    pub homebrew: bool,
}

impl Default for SandboxMacosConfig {
    fn default() -> Self {
        Self { homebrew: true }
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            cpu_limit: None,
            web_tools_enabled: true,
            escalation_approval: EscalationApproval::default(),
            escalate_to_user_on_deny: false,
            auto_review_prompt: None,
            merge_required_checks: BTreeMap::new(),
            macos: SandboxMacosConfig::default(),
        }
    }
}
