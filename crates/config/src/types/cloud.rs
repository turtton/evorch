//! `[cloud]` settings for cloud lanes (ADR 0056 §8).
//!
//! The user section is trusted: only the default and user layers set it. A project's
//! `[cloud]` section is read on its own by [`crate::project_cloud_config`], is never merged
//! into [`crate::Config`], and may only narrow the user's values. A project's monthly budget
//! and environment cap are additional per-project ceilings on top of the user-wide values;
//! each must be at most the user's value.

use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// Keychain accounts with this prefix hold cloud provider tokens. A configuration credential
/// reference must not name one.
pub const CLOUD_ACCOUNT_PREFIX: &str = "evorch-cloud-";

/// Longest accepted region name.
const MAX_REGION: usize = 32;

/// Whether `account` is one a cloud provider token is stored under.
#[must_use]
pub fn is_cloud_account(account: &str) -> bool {
    account.starts_with(CLOUD_ACCOUNT_PREFIX)
}

/// A cloud provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CloudProviderKind {
    #[default]
    Fly,
    /// The in-process test provider of the `cloud` crate. No configuration can name it.
    #[serde(skip)]
    #[schemars(skip)]
    Local,
}

/// What a wake does when the environment cap is reached.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CloudAtCap {
    #[default]
    Queue,
    Refuse,
}

/// The user's cloud settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CloudConfig {
    pub provider: CloudProviderKind,
    /// Region to create environments in (`[a-z0-9-]`, at most 32 characters). Unset leaves
    /// the choice to the provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Monthly budget in US dollars.
    pub monthly_budget_usd: u32,
    /// Share of the budget, in percent (1 to 100), at which the user is warned.
    pub budget_warn_percent: u8,
    /// Most environments that run at the same time (at least 1).
    pub max_environments: u32,
    /// What a wake does at the cap.
    pub at_cap: CloudAtCap,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            provider: CloudProviderKind::Fly,
            region: None,
            monthly_budget_usd: 100,
            budget_warn_percent: 80,
            max_environments: 4,
            at_cap: CloudAtCap::Queue,
        }
    }
}

/// A project's `[cloud]` section. An absent value keeps the user's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectCloudConfig {
    /// Whether this project opts in to cloud lanes. Off by default.
    pub enabled: bool,
    pub provider: Option<CloudProviderKind>,
    pub region: Option<String>,
    pub monthly_budget_usd: Option<u32>,
    pub budget_warn_percent: Option<u8>,
    pub max_environments: Option<u32>,
    pub at_cap: Option<CloudAtCap>,
}

/// The cloud settings in effect for one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveCloudSettings {
    pub enabled: bool,
    pub provider: CloudProviderKind,
    pub region: Option<String>,
    pub monthly_budget_usd: u32,
    pub budget_warn_percent: u8,
    pub max_environments: u32,
    pub at_cap: CloudAtCap,
}

impl CloudConfig {
    /// Checks the value ranges. The messages never repeat a value.
    ///
    /// # Errors
    /// A value is outside its range.
    pub fn validate(&self) -> Result<(), ConfigError> {
        check_ranges(
            self.region.as_deref(),
            Some(self.budget_warn_percent),
            Some(self.max_environments),
        )
    }

    /// The settings in effect for a project: the project's values where they narrow the
    /// user's, the user's otherwise.
    ///
    /// # Errors
    /// A project value is outside its range or would widen the user's setting.
    pub fn for_project(
        &self,
        project: &ProjectCloudConfig,
    ) -> Result<EffectiveCloudSettings, ConfigError> {
        check_ranges(
            project.region.as_deref(),
            project.budget_warn_percent,
            project.max_environments,
        )?;
        narrows(
            "cloud.provider",
            project.provider.is_none_or(|value| value == self.provider),
        )?;
        narrows(
            "cloud.region",
            project.region.is_none() || project.region == self.region,
        )?;
        narrows(
            "cloud.monthly_budget_usd",
            project
                .monthly_budget_usd
                .is_none_or(|value| value <= self.monthly_budget_usd),
        )?;
        narrows(
            "cloud.budget_warn_percent",
            project
                .budget_warn_percent
                .is_none_or(|value| value <= self.budget_warn_percent),
        )?;
        narrows(
            "cloud.max_environments",
            project
                .max_environments
                .is_none_or(|value| value <= self.max_environments),
        )?;
        narrows(
            "cloud.at_cap",
            project.at_cap != Some(CloudAtCap::Queue) || self.at_cap == CloudAtCap::Queue,
        )?;
        Ok(EffectiveCloudSettings {
            enabled: project.enabled,
            provider: self.provider,
            region: self.region.clone(),
            monthly_budget_usd: project
                .monthly_budget_usd
                .unwrap_or(self.monthly_budget_usd),
            budget_warn_percent: project
                .budget_warn_percent
                .unwrap_or(self.budget_warn_percent),
            max_environments: project.max_environments.unwrap_or(self.max_environments),
            at_cap: project.at_cap.unwrap_or(self.at_cap),
        })
    }
}

/// Reads the project's `[cloud]` section and applies it to the user's settings.
///
/// An error disables cloud lanes for this project only; loading the configuration is not
/// affected.
///
/// # Errors
/// The project file cannot be read, or its `[cloud]` section is not acceptable.
pub fn project_cloud_settings(
    user: &CloudConfig,
    project_dir: &Path,
) -> Result<EffectiveCloudSettings, ConfigError> {
    user.for_project(&crate::load::project_cloud_config(project_dir)?)
}

fn check_ranges(
    region: Option<&str>,
    warn_percent: Option<u8>,
    max_environments: Option<u32>,
) -> Result<(), ConfigError> {
    let valid_region = |region: &str| {
        (1..=MAX_REGION).contains(&region.len())
            && region
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    if region.is_some_and(|region| !valid_region(region)) {
        return Err(crate::save::invalid_field(
            "cloud.region",
            "must be 1 to 32 characters of lowercase ASCII letters, digits or '-'",
        ));
    }
    if warn_percent.is_some_and(|percent| !(1..=100).contains(&percent)) {
        return Err(crate::save::invalid_field(
            "cloud.budget_warn_percent",
            "must be between 1 and 100",
        ));
    }
    if max_environments == Some(0) {
        return Err(crate::save::invalid_field(
            "cloud.max_environments",
            "must be at least 1",
        ));
    }
    Ok(())
}

fn narrows(path: &str, allowed: bool) -> Result<(), ConfigError> {
    if allowed {
        Ok(())
    } else {
        Err(crate::save::invalid_field(
            path,
            "a project may only narrow the user setting",
        ))
    }
}
