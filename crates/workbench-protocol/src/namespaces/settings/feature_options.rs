//! Feature settings are saved with a revision-checked, atomic partial edit of config.toml.
//! The view distinguishes saved values from the running core's. Model application is separate.
use super::{SettingsProblem, SettingsRevision};
use crate::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    namespaces::improvement::submission::ReportingMode,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};

const MAX_EXECUTABLE_BYTES: usize = 2048;
/// Longest polling or timeout interval a client may ask for, in seconds (one day).
pub const MAX_INTERVAL_SECONDS: u64 = 86_400;
/// Most days a retention value may hold (a hundred years).
pub const MAX_RETENTION_DAYS: u32 = 36_500;
/// Most browser tabs a client may ask for.
pub const MAX_BROWSER_TABS: u32 = 1024;
/// Sections a Features view can list.
pub const MAX_FEATURE_SECTIONS: usize = 10;
/// Most `[tools.run_js] scopes` a patch or a saved view may carry.
pub const MAX_RUN_JS_SCOPES: usize = 1024;
/// Most roles, and most categories of one role, a run_js options list may name.
pub const MAX_RUN_JS_ROLES: usize = 16;
const MAX_RUN_JS_CATEGORIES: usize = 64;
/// Most allowed host names a Web access patch or a saved view may carry.
pub const MAX_WEB_HOSTS: usize = 1024;
/// Most bytes the allowed host names of a Web access patch or a saved view may total.
pub const MAX_WEB_HOSTS_BYTES: usize = 64 * 1024;
/// Longest allowed host name (a DNS name).
pub const MAX_WEB_HOST_BYTES: usize = 253;
/// Most delay rows one save may change.
pub const MAX_IDLE_DELAY_CHANGES: usize = 1024;
/// The minutes a Custom delay may hold, and the percent of the context window an idle
/// compaction may start from. The core refuses a value outside them; a screen offers the same.
pub const IDLE_DELAY_MINUTES: std::ops::RangeInclusive<u32> = 1..=1440;
pub const IDLE_THRESHOLD_PERCENT: std::ops::RangeInclusive<u32> = 1..=70;
const MAX_IDLE_NAME_BYTES: usize = 256;

fn invalid(field: &'static str, reason: &'static str) -> ValidationError {
    ValidationError::OutOfRange { field, reason }
}

/// The PR view settings the screen edits. The other `[pull_requests]` keys are
/// kept as they are in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequestFeature {
    pub enabled: bool,
    pub auto_fix_enabled: bool,
    pub include_in_review: bool,
    pub pending_poll_seconds: u64,
    pub stable_poll_seconds: u64,
    /// `pull_requests.fetch_timeout_seconds`.
    pub timeout_seconds: u64,
}

/// The agent browser settings (`[tools.browser]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserFeature {
    pub enabled: bool,
    /// The browser to launch; `None` uses `CHROME`, then auto-detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    pub max_pages: u32,
    pub max_tabs: u32,
    pub coordinate_actions: bool,
}

/// Thread cleanup (`[storage.thread_retention]`). `0` turns a step off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadCleanupFeature {
    pub auto_archive_after_days: u32,
    pub closed_lane_archive_after_days: u32,
    pub archived_delete_after_days: u32,
}

/// The delay of one row of the idle compaction table: how long after the last request the
/// compaction is planned, as the file holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum IdleDelayChoice {
    /// The row above decides: the provider for a model, the provider kind's default for a
    /// provider.
    Inherit,
    /// This many minutes.
    Minutes(u32),
    /// Never, for this row.
    Off,
}

/// A model's own delay inside a provider's row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleModelDelay {
    pub model: String,
    pub delay: IdleDelayChoice,
}

/// The explicit delays of one provider profile. A profile or model without an entry
/// inherits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleProviderDelay {
    pub profile: String,
    pub delay: IdleDelayChoice,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<IdleModelDelay>,
}

/// `[compaction.idle]`: compacting a conversation that waits for input before its prompt
/// cache expires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleCompactionFeature {
    /// The switch of the whole feature.
    pub enabled: bool,
    /// Context use (percent of the window) from which an idle conversation is compacted.
    pub threshold_percent: u32,
    /// `compaction.enabled`, which this feature cannot override: while it is off nothing is
    /// compacted, whatever `enabled` says. Read only.
    pub compaction_enabled: bool,
    pub providers: Vec<IdleProviderDelay>,
}

/// The delay a provider profile inherits when it names none: its kind's default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleProfileDefault {
    pub profile: String,
    /// `None`: no delay is assumed for this kind of provider, so inheriting means Off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_minutes: Option<u32>,
}

/// One row's new delay. `model: None` is the provider profile's own delay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleDelayChange {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub delay: IdleDelayChoice,
}

/// What a save changes of `[compaction.idle]`; nothing else of it is touched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdleCompactionPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delays: Vec<IdleDelayChange>,
}

/// The global review route for operations subject to escalation policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxEscalationMode {
    #[default]
    Auto,
    User,
    Off,
    Yolo,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxEscalationFeature {
    pub mode: SandboxEscalationMode,
    pub escalate_to_user_on_deny: bool,
}

/// Only named keys in `[sandbox]` are edited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxEscalationPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SandboxEscalationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate_to_user_on_deny: Option<bool>,
}

impl SandboxEscalationPatch {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none() && self.escalate_to_user_on_deny.is_none()
    }
}

/// `[self_improvement]`: collecting problem candidates from this core's own diagnostics.
/// Only `enabled` can be changed from a screen; the others describe what the file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelfImprovementFeature {
    /// Collect candidates. Read at startup, so a change needs a core restart.
    pub enabled: bool,
    /// Whether, with these values, automatic learning also runs when a lane closes or a
    /// conversation stays idle (`collect_lessons`, `auto_on_boundaries` and a learning model
    /// route that resolves). It uses a model and tokens. Read only.
    pub boundary_learning: bool,
    /// `max_candidates`: candidates kept per project. Read only.
    pub max_candidates: u32,
    /// `daily_limit`: new candidates per project per day. Read only.
    pub daily_limit: u32,
}

/// The core's Web access (`[web]`). `origins` are edited in the Config file only, so a view carries just
/// their count, and `running` carries only the count of the allowed hosts as well.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebAccessFeature {
    pub enabled: bool,
    pub port: u16,
    /// `running`: always `None`. `saved`: `None` when the list is over [`MAX_WEB_HOSTS`] or
    /// [`MAX_WEB_HOSTS_BYTES`]; a client then sends no `allowed_hosts` (a save keeps the list as it is).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    pub allowed_hosts_count: u32,
    pub allowed_origins_count: u32,
}

/// What a save changes of `[web]`: a `None` key keeps its effective value. `allowed_origins` is not
/// editable here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebAccessPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    /// An explicit Retry: apply the saved values to the running core even when the core was started
    /// with `--web` and only `enabled` is sent. Not a change by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry: bool,
}

impl WebAccessPatch {
    /// Names no key to change (`retry` alone changes nothing).
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.port.is_none() && self.allowed_hosts.is_none()
    }
}

/// Whether a list of allowed host names is within the wire bounds.
///
/// # Errors
/// Too many names or bytes, or a name that is empty, too long or has a control character.
pub fn check_web_hosts(hosts: &[String]) -> Result<(), ValidationError> {
    check_count("web_access.allowed_hosts", hosts.len(), MAX_WEB_HOSTS)?;
    let mut total = 0usize;
    for host in hosts {
        check_line("web_access.allowed_hosts", host, MAX_WEB_HOST_BYTES, false)?;
        total += host.len();
    }
    if total > MAX_WEB_HOSTS_BYTES {
        return Err(invalid("web_access", "the allowed hosts are too long"));
    }
    Ok(())
}

/// Whether the saved hosts fit the wire bounds, i.e. whether a view may carry them.
pub fn web_hosts_fit(hosts: &[String]) -> bool {
    check_web_hosts(hosts).is_ok()
}

/// `[tools.run_js]` as a screen shows it (ADR 0039). The limits stay in the Config file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunJsFeature {
    pub enabled: bool,
    /// `saved`: the scopes in file order, including ones no screen lists; `None` when over
    /// [`MAX_RUN_JS_SCOPES`] or [`MAX_NAME_BYTES`] each (a client then sends no `scopes`, and a
    /// save keeps the list as it is). `running`: always `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    pub scopes_count: u32,
}

/// What a save changes of `[tools.run_js]`: a `None` key keeps its value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunJsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
}

impl RunJsPatch {
    /// Names no key to change.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.scopes.is_none()
    }
}

/// The categories one role may be offered `run_js` for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunJsRoleOption {
    pub role: String,
    /// The listed categories; internal ones are left out.
    pub categories: Vec<String>,
}

/// What a screen may offer `run_js` to on this core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunJsOptions {
    /// `false`: this core's platform never runs `run_js` (Windows).
    pub available: bool,
    /// Roles with the capability, in list order.
    pub roles: Vec<RunJsRoleOption>,
}

/// Whether a list of `run_js` scopes is within the wire bounds.
///
/// # Errors
/// Too many scopes, or a scope that is too long or has a control character.
pub fn check_run_js_scopes(scopes: &[String]) -> Result<(), ValidationError> {
    check_count("run_js.scopes", scopes.len(), MAX_RUN_JS_SCOPES)?;
    for scope in scopes {
        check_line("run_js.scopes", scope, MAX_NAME_BYTES, true)?;
    }
    Ok(())
}

/// Whether the scopes fit the wire bounds, i.e. whether a view or a patch may carry them.
pub fn run_js_scopes_fit(scopes: &[String]) -> bool {
    check_run_js_scopes(scopes).is_ok()
}

/// All sections, as saved or as the running core has them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureValues {
    pub pull_requests: PullRequestFeature,
    pub agent_web_tools: bool,
    pub sandbox_escalation: SandboxEscalationFeature,
    pub browser: BrowserFeature,
    pub thread_cleanup: ThreadCleanupFeature,
    pub idle_compaction: IdleCompactionFeature,
    pub self_improvement: SelfImprovementFeature,
    /// `[issue_submission] mode`. Read for every report, so a change needs no restart.
    pub issue_reporting: ReportingMode,
    pub web_access: WebAccessFeature,
    pub run_js: RunJsFeature,
}

/// One of the feature settings sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureSection {
    PullRequests,
    AgentWebTools,
    SandboxEscalation,
    Browser,
    ThreadCleanup,
    IdleCompaction,
    SelfImprovement,
    IssueReporting,
    WebAccess,
    RunJs,
}

/// The sections a save replaces; `None` leaves a section as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureSettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_requests: Option<PullRequestFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_web_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_escalation: Option<SandboxEscalationPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<BrowserFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_cleanup: Option<ThreadCleanupFeature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_compaction: Option<IdleCompactionPatch>,
    /// `[self_improvement] enabled` and nothing else of the section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_improvement: Option<bool>,
    /// `[issue_submission] mode`. `Auto` is refused: no screen may switch off the confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_reporting: Option<ReportingMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_access: Option<WebAccessPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_js: Option<RunJsPatch>,
}

impl FeatureSettingsPatch {
    pub fn is_empty(&self) -> bool {
        self.pull_requests.is_none()
            && self.agent_web_tools.is_none()
            && self
                .sandbox_escalation
                .as_ref()
                .is_none_or(SandboxEscalationPatch::is_empty)
            && self.browser.is_none()
            && self.thread_cleanup.is_none()
            && self.idle_compaction.as_ref().is_none_or(|idle| {
                idle.enabled.is_none() && idle.threshold_percent.is_none() && idle.delays.is_empty()
            })
            && self.self_improvement.is_none()
            && self.issue_reporting.is_none()
            && self
                .web_access
                .as_ref()
                .is_none_or(WebAccessPatch::is_empty)
            && self.run_js.as_ref().is_none_or(RunJsPatch::is_empty)
    }

    /// The sections the patch replaces.
    pub fn sections(&self) -> Vec<FeatureSection> {
        let mut sections = Vec::new();
        if self.pull_requests.is_some() {
            sections.push(FeatureSection::PullRequests);
        }
        if self.agent_web_tools.is_some() {
            sections.push(FeatureSection::AgentWebTools);
        }
        if self
            .sandbox_escalation
            .is_some_and(|patch| !patch.is_empty())
        {
            sections.push(FeatureSection::SandboxEscalation);
        }
        if self.browser.is_some() {
            sections.push(FeatureSection::Browser);
        }
        if self.thread_cleanup.is_some() {
            sections.push(FeatureSection::ThreadCleanup);
        }
        if self.idle_compaction.is_some() {
            sections.push(FeatureSection::IdleCompaction);
        }
        if self.self_improvement.is_some() {
            sections.push(FeatureSection::SelfImprovement);
        }
        if self.issue_reporting.is_some() {
            sections.push(FeatureSection::IssueReporting);
        }
        if self
            .web_access
            .as_ref()
            .is_some_and(|patch| !patch.is_empty())
        {
            sections.push(FeatureSection::WebAccess);
        }
        if self.run_js.as_ref().is_some_and(|patch| !patch.is_empty()) {
            sections.push(FeatureSection::RunJs);
        }
        sections
    }

    /// Wire bounds only; the ranges and the relations between values are the
    /// configuration's, checked by the core when it saves.
    ///
    /// # Errors
    /// An empty patch, or a value outside the wire bounds.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.is_empty() {
            return Err(invalid("changes", "names no section to save"));
        }
        if self.issue_reporting == Some(ReportingMode::Auto) {
            return Err(invalid(
                "issue_reporting",
                "sending without a confirmation cannot be switched on here",
            ));
        }
        if let Some(pr) = &self.pull_requests {
            for seconds in [
                pr.pending_poll_seconds,
                pr.stable_poll_seconds,
                pr.timeout_seconds,
            ] {
                if seconds > MAX_INTERVAL_SECONDS {
                    return Err(invalid("pull_requests", "an interval is too long"));
                }
            }
        }
        if let Some(browser) = &self.browser {
            if let Some(executable) = &browser.executable {
                check_line(
                    "browser.executable",
                    executable,
                    MAX_EXECUTABLE_BYTES,
                    false,
                )?;
            }
            for tabs in [browser.max_pages, browser.max_tabs] {
                if !(1..=MAX_BROWSER_TABS).contains(&tabs) {
                    return Err(invalid("browser", "tab limits are out of range"));
                }
            }
        }
        if let Some(cleanup) = &self.thread_cleanup
            && (cleanup.auto_archive_after_days > MAX_RETENTION_DAYS
                || cleanup.closed_lane_archive_after_days > MAX_RETENTION_DAYS
                || cleanup.archived_delete_after_days > MAX_RETENTION_DAYS)
        {
            return Err(invalid("thread_cleanup", "a number of days is too large"));
        }
        if let Some(hosts) = self
            .web_access
            .as_ref()
            .and_then(|patch| patch.allowed_hosts.as_deref())
        {
            check_web_hosts(hosts)?;
        }
        if let Some(scopes) = self
            .run_js
            .as_ref()
            .and_then(|patch| patch.scopes.as_deref())
        {
            check_run_js_scopes(scopes)?;
        }
        if let Some(idle) = &self.idle_compaction {
            if idle.delays.len() > MAX_IDLE_DELAY_CHANGES {
                return Err(invalid("idle_compaction", "too many delay rows"));
            }
            if idle
                .threshold_percent
                .is_some_and(|percent| !IDLE_THRESHOLD_PERCENT.contains(&percent))
            {
                return Err(invalid("idle_compaction", "the threshold is out of range"));
            }
            if idle.delays.iter().any(|change| {
                matches!(change.delay, IdleDelayChoice::Minutes(minutes) if !IDLE_DELAY_MINUTES.contains(&minutes))
            }) {
                return Err(invalid("idle_compaction", "a delay is out of range"));
            }
            for change in &idle.delays {
                check_line(
                    "idle_compaction.profile",
                    &change.profile,
                    MAX_IDLE_NAME_BYTES,
                    false,
                )?;
                if let Some(model) = &change.model {
                    check_line("idle_compaction.model", model, MAX_IDLE_NAME_BYTES, false)?;
                }
            }
        }
        Ok(())
    }
}

/// Save the sections of `changes` in one write of `config.toml`. The file must
/// still be `expected_revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveFeatureSettings {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub changes: FeatureSettingsPatch,
}

/// How the running core's Web access stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebAccessStatus {
    /// The port the core listens on now (loopback), if it listens.
    pub listening_port: Option<u16>,
    /// Why the saved values could not be applied. Only a failure of the saved values is reported.
    pub failure: Option<String>,
    /// The core was started with `--web`, which wins over `[web].enabled`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forced: bool,
}

/// What the Features screen reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureSettingsView {
    /// The revision of the file `saved` was read from; a save quotes it.
    pub revision: SettingsRevision,
    /// What the files hold.
    pub saved: FeatureValues,
    /// What the running core uses, including the live global escalation policy.
    pub running: FeatureValues,
    /// The sections where `saved` and `running` differ: they take effect after
    /// a core restart.
    pub restart_pending: Vec<FeatureSection>,
    /// The delay each configured provider profile inherits, from its kind: what the
    /// Effective column shows for a row that names none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub idle_defaults: Vec<IdleProfileDefault>,
    /// Why `saved` is not read from the file (it then repeats `running`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<SettingsProblem>,
    /// The state of the Web access listener; `None` when this core cannot report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_access: Option<WebAccessStatus>,
    /// What a screen may offer `run_js` to on this core.
    pub run_js: RunJsOptions,
}

impl FeatureSettingsView {
    /// The `run_js` part of a view: the saved scopes, when carried, are within the bounds, the
    /// running ones are never carried (only counted), and the options are small.
    ///
    /// # Errors
    /// A list over the bounds, a running list, or an options list over its bounds.
    pub fn validate_run_js(&self) -> Result<(), ValidationError> {
        if let Some(scopes) = &self.saved.run_js.scopes {
            check_run_js_scopes(scopes)?;
        }
        if self.running.run_js.scopes.is_some() {
            return Err(invalid("run_js", "the running scopes are only counted"));
        }
        check_count("run_js.roles", self.run_js.roles.len(), MAX_RUN_JS_ROLES)?;
        for role in &self.run_js.roles {
            check_line("run_js.role", &role.role, MAX_NAME_BYTES, false)?;
            check_count(
                "run_js.categories",
                role.categories.len(),
                MAX_RUN_JS_CATEGORIES,
            )?;
            for category in &role.categories {
                check_line("run_js.category", category, MAX_NAME_BYTES, false)?;
            }
        }
        Ok(())
    }

    /// The Web access part of a view: the saved hosts, when carried, are within the bounds, and
    /// the running ones are never carried (only counted).
    ///
    /// # Errors
    /// A list over the bounds, or any list in `running`.
    pub fn validate_web_access(&self) -> Result<(), ValidationError> {
        if let Some(hosts) = &self.saved.web_access.allowed_hosts {
            check_web_hosts(hosts)?;
        }
        if self.running.web_access.allowed_hosts.is_some() {
            return Err(invalid("web_access", "the running hosts are only counted"));
        }
        if let Some(status) = &self.web_access
            && let Some(failure) = &status.failure
        {
            check_line("web_access.failure", failure, MAX_EXECUTABLE_BYTES, false)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escalation_patch_is_strict_partial_and_cannot_be_empty() {
        let decode = |patch| serde_json::from_value::<FeatureSettingsPatch>(patch);
        assert!(
            decode(serde_json::json!({"sandbox_escalation": {}}))
                .unwrap()
                .validate()
                .is_err()
        );
        for denied in [
            serde_json::json!({"mode": "quick"}),
            serde_json::json!({"mode": "auto", "extra": true}),
            serde_json::json!({"escalate_to_user_on_deny": "true"}),
        ] {
            assert!(decode(serde_json::json!({"sandbox_escalation": denied})).is_err());
        }
        let fallback_only =
            serde_json::json!({"sandbox_escalation": {"escalate_to_user_on_deny": true}});
        let patch = decode(fallback_only.clone()).unwrap();
        assert!(patch.validate().is_ok());
        assert_eq!(patch.sections(), [FeatureSection::SandboxEscalation]);
        assert_eq!(serde_json::to_value(patch).unwrap(), fallback_only);
    }

    fn browser() -> BrowserFeature {
        BrowserFeature {
            enabled: true,
            executable: None,
            max_pages: 8,
            max_tabs: 4,
            coordinate_actions: false,
        }
    }

    #[test]
    fn an_empty_patch_and_out_of_range_numbers_are_refused() {
        assert!(FeatureSettingsPatch::default().validate().is_err());
        let patch = |browser: BrowserFeature| FeatureSettingsPatch {
            browser: Some(browser),
            ..Default::default()
        };
        assert!(patch(browser()).validate().is_ok());
        for bad in [
            BrowserFeature {
                max_tabs: 0,
                ..browser()
            },
            BrowserFeature {
                max_pages: MAX_BROWSER_TABS + 1,
                ..browser()
            },
            BrowserFeature {
                executable: Some("two\nlines".into()),
                ..browser()
            },
        ] {
            assert!(patch(bad).validate().is_err());
        }
        assert!(
            FeatureSettingsPatch {
                thread_cleanup: Some(ThreadCleanupFeature {
                    auto_archive_after_days: MAX_RETENTION_DAYS + 1,
                    closed_lane_archive_after_days: 0,
                    archived_delete_after_days: 0,
                }),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            FeatureSettingsPatch {
                thread_cleanup: Some(ThreadCleanupFeature {
                    auto_archive_after_days: 0,
                    closed_lane_archive_after_days: MAX_RETENTION_DAYS + 1,
                    archived_delete_after_days: 0,
                }),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn a_web_access_patch_names_changed_keys_only_and_retry_alone_changes_nothing() {
        let decode = |patch| serde_json::from_value::<FeatureSettingsPatch>(patch);
        let retry_only = decode(serde_json::json!({"web_access": {"retry": true}})).unwrap();
        assert!(retry_only.is_empty() && retry_only.sections().is_empty());
        assert!(retry_only.validate().is_err());
        let retry = serde_json::json!({"web_access": {"enabled": false, "retry": true}});
        let patch = decode(retry.clone()).unwrap();
        assert!(patch.validate().is_ok());
        assert_eq!(patch.sections(), [FeatureSection::WebAccess]);
        assert_eq!(serde_json::to_value(patch).unwrap(), retry);
        let plain = decode(serde_json::json!({"web_access": {"port": 9000}})).unwrap();
        assert_eq!(
            serde_json::to_value(plain).unwrap(),
            serde_json::json!({"web_access": {"port": 9000}}),
            "a plain save does not send retry"
        );
        for denied in [
            serde_json::json!({"allowed_origins": []}),
            serde_json::json!({"port": 70000}),
            serde_json::json!({"enabled": 1}),
        ] {
            assert!(decode(serde_json::json!({"web_access": denied})).is_err());
        }
    }

    #[test]
    fn only_the_hosts_a_patch_sends_are_checked_against_the_bounds() {
        let patch = |hosts: Vec<String>| FeatureSettingsPatch {
            web_access: Some(WebAccessPatch {
                allowed_hosts: Some(hosts),
                ..Default::default()
            }),
            ..Default::default()
        };
        let host = |n: usize| format!("h{n}.example.test");
        assert!(
            patch((0..MAX_WEB_HOSTS).map(host).collect())
                .validate()
                .is_ok()
        );
        assert!(
            patch((0..=MAX_WEB_HOSTS).map(host).collect())
                .validate()
                .is_err()
        );
        assert!(
            patch(vec!["a".repeat(MAX_WEB_HOST_BYTES + 1)])
                .validate()
                .is_err()
        );
        assert!(patch(vec!["bad\nhost".into()]).validate().is_err());
        // 400 names of 200 bytes pass the count and the per-name bound but not the byte total.
        assert!(patch(vec!["a".repeat(200); 400]).validate().is_err());
        let enabled_only = FeatureSettingsPatch {
            web_access: Some(WebAccessPatch {
                enabled: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(enabled_only.validate().is_ok());
    }

    fn run_js_patch(patch: RunJsPatch) -> FeatureSettingsPatch {
        FeatureSettingsPatch {
            run_js: Some(patch),
            ..Default::default()
        }
    }

    fn scopes(count: usize) -> Vec<String> {
        vec!["worker:wide".to_owned(); count]
    }

    #[test]
    fn a_run_js_patch_names_changed_keys_only_and_is_bounded() {
        let switch_only = run_js_patch(RunJsPatch {
            enabled: Some(true),
            scopes: None,
        });
        assert!(switch_only.validate().is_ok());
        assert_eq!(switch_only.sections(), [FeatureSection::RunJs]);
        let wire = serde_json::to_value(&switch_only).unwrap();
        assert_eq!(wire, serde_json::json!({"run_js": {"enabled": true}}));
        assert_eq!(
            serde_json::from_value::<FeatureSettingsPatch>(wire).unwrap(),
            switch_only
        );

        let empty = run_js_patch(RunJsPatch::default());
        assert!(empty.is_empty() && empty.sections().is_empty());
        assert!(empty.validate().is_err());

        let with_scopes = |scopes| {
            run_js_patch(RunJsPatch {
                enabled: None,
                scopes: Some(scopes),
            })
        };
        assert!(with_scopes(scopes(MAX_RUN_JS_SCOPES)).validate().is_ok());
        assert!(
            with_scopes(scopes(MAX_RUN_JS_SCOPES + 1))
                .validate()
                .is_err()
        );
        assert!(with_scopes(vec!["bad\nscope".into()]).validate().is_err());
        assert!(
            with_scopes(vec!["a".repeat(MAX_NAME_BYTES + 1)])
                .validate()
                .is_err()
        );
        assert!(
            serde_json::from_value::<FeatureSettingsPatch>(
                serde_json::json!({"run_js": {"timeout": 5}})
            )
            .is_err()
        );
    }

    #[test]
    fn the_scopes_fit_check_matches_the_patch_bound() {
        assert!(run_js_scopes_fit(&scopes(MAX_RUN_JS_SCOPES)));
        assert!(!run_js_scopes_fit(&scopes(MAX_RUN_JS_SCOPES + 1)));
        assert!(!run_js_scopes_fit(&["tab\t".to_owned()]));
        assert!(run_js_scopes_fit(&[String::new()]));
    }

    #[test]
    fn a_patch_names_the_sections_it_replaces_and_omits_the_others_on_the_wire() {
        let patch = FeatureSettingsPatch {
            agent_web_tools: Some(false),
            browser: Some(browser()),
            ..Default::default()
        };
        assert_eq!(
            patch.sections(),
            [FeatureSection::AgentWebTools, FeatureSection::Browser]
        );
        let wire = serde_json::to_value(&patch).unwrap();
        assert!(wire.get("pull_requests").is_none() && wire.get("thread_cleanup").is_none());
        assert_eq!(
            serde_json::from_value::<FeatureSettingsPatch>(wire).unwrap(),
            patch
        );
    }
}
