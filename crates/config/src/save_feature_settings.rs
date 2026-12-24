//! Edits the Features settings inside a configuration text.
//!
//! The edit is a pure text transformation: the caller (the settings area of the
//! core) holds the writer lock, compares the revision, checks the result against
//! the effective configuration and writes it. Only the keys named by the edit are
//! touched; every other key and comment stays, and a key that is absent and
//! already has the wanted effective value is not touched. `[tools.run_js]` is written only
//! through its `enabled` and `scopes` keys (the scopes keep the array's order and comments).

use toml_edit::{DocumentMut, Item, Value};

use crate::{
    BrowserToolsConfig, Config, ConfigError, EscalationApproval, IdleCompactionConfig, IdleDelay,
    IssueSubmissionMode, PullRequestsConfig, ThreadRetentionConfig, save_agent_features::table_at,
};

/// The sections of the Features screen a save may replace. `None` leaves a section alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureSettingsEdit {
    pub pull_requests: Option<PullRequestsConfig>,
    /// `sandbox.web_tools_enabled`.
    pub web_tools_enabled: Option<bool>,
    pub escalation_approval: Option<EscalationApproval>,
    pub escalate_to_user_on_deny: Option<bool>,
    pub browser: Option<BrowserToolsConfig>,
    pub thread_retention: Option<ThreadRetentionConfig>,
    pub idle_compaction: Option<IdleCompactionEdit>,
    /// `self_improvement.enabled`; the other keys of the table are never written.
    pub self_improvement_enabled: Option<bool>,
    /// `issue_submission.mode`; the other keys of the table are never written.
    pub issue_submission_mode: Option<IssueSubmissionMode>,
    pub web: Option<WebEdit>,
    pub run_js: Option<RunJsEdit>,
}

/// The keys of `[tools.run_js]` a save changes; a `None` key is left alone (so are the limits).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunJsEdit {
    pub enabled: Option<bool>,
    pub scopes: Option<Vec<String>>,
}

/// The keys of `[web]` a save changes; a `None` key is left alone (so are `allowed_origins`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebEdit {
    pub enabled: Option<bool>,
    pub port: Option<u16>,
    pub allowed_hosts: Option<Vec<String>>,
}

/// A TOML scalar the edit writes.
enum Scalar {
    Bool(bool),
    Int(i64),
    Text(String),
    Texts(Vec<String>),
}

impl Scalar {
    fn int(value: impl TryInto<i64>) -> Result<Self, ConfigError> {
        value.try_into().map(Self::Int).map_err(|_| {
            crate::save::invalid_field("feature settings", "a number is too large to be saved")
        })
    }

    fn is(&self, value: &Value) -> bool {
        match self {
            Self::Bool(want) => value.as_bool() == Some(*want),
            Self::Int(want) => value.as_integer() == Some(*want),
            Self::Text(want) => value.as_str() == Some(want.as_str()),
            Self::Texts(want) => value.as_array().is_some_and(|array| {
                array.len() == want.len()
                    && array
                        .iter()
                        .zip(want)
                        .all(|(have, want)| have.as_str() == Some(want.as_str()))
            }),
        }
    }

    fn value(&self) -> Value {
        match self {
            Self::Bool(value) => Value::from(*value),
            Self::Int(value) => Value::from(*value),
            Self::Text(value) => Value::from(value.as_str()),
            Self::Texts(values) => Value::Array(values.iter().map(String::as_str).collect()),
        }
    }
}

fn existing<'a>(doc: &'a DocumentMut, tables: &[&str], key: &str) -> Option<&'a Item> {
    let mut table = doc.as_table() as &dyn toml_edit::TableLike;
    for name in tables {
        table = table.get(name)?.as_table_like()?;
    }
    table.get(key)
}

/// Sets `key` to `want`. A key whose effective value is already `want` is not touched, whether
/// or not the text has it (another layer may be what sets it, and the text keeps its own
/// value). Otherwise an existing value is updated in place (its comments stay) and an absent
/// key is created.
fn put(
    doc: &mut DocumentMut,
    tables: &[&str],
    key: &str,
    want: &Scalar,
    already_effective: bool,
) -> Result<(), ConfigError> {
    if already_effective {
        return Ok(());
    }
    let table = table_at(doc, tables)?;
    match table.get_mut(key) {
        Some(Item::Value(value)) => {
            if !want.is(value) {
                let decor = value.decor().clone();
                *value = want.value();
                *value.decor_mut() = decor;
            }
        }
        _ => {
            table.insert(key, Item::Value(want.value()));
        }
    }
    Ok(())
}

/// Removes `key` when it is there (an unset optional value).
fn remove(doc: &mut DocumentMut, tables: &[&str], key: &str) -> Result<(), ConfigError> {
    if existing(doc, tables, key).is_some() {
        table_at(doc, tables)?.remove(key);
    }
    Ok(())
}

/// `text` with the sections of `edit` written. `baseline` is the effective
/// configuration the text is edited from: a key already effective at the wanted
/// value is left as the text has it (or left out).
///
/// # Errors
/// The text is not a configuration document (not TOML, or an unsupported version), a
/// key on the way is not a table, or a number does not fit a TOML integer.
pub fn edit_feature_settings_text(
    text: &str,
    edit: &FeatureSettingsEdit,
    baseline: &Config,
) -> Result<String, ConfigError> {
    let mut doc = crate::save::parse_document(text, "config.toml")?;
    if let Some(pr) = &edit.pull_requests {
        let was = &baseline.pull_requests;
        let table = ["pull_requests"];
        put(
            &mut doc,
            &table,
            "enabled",
            &Scalar::Bool(pr.enabled),
            was.enabled == pr.enabled,
        )?;
        put(
            &mut doc,
            &table,
            "auto_fix_enabled",
            &Scalar::Bool(pr.auto_fix_enabled),
            was.auto_fix_enabled == pr.auto_fix_enabled,
        )?;
        put(
            &mut doc,
            &table,
            "include_in_review",
            &Scalar::Bool(pr.include_in_review),
            was.include_in_review == pr.include_in_review,
        )?;
        for (key, want, was) in [
            (
                "pending_poll_seconds",
                pr.pending_poll_seconds,
                was.pending_poll_seconds,
            ),
            (
                "stable_poll_seconds",
                pr.stable_poll_seconds,
                was.stable_poll_seconds,
            ),
            (
                "review_max_age_seconds",
                pr.review_max_age_seconds,
                was.review_max_age_seconds,
            ),
            (
                "review_refresh_timeout_seconds",
                pr.review_refresh_timeout_seconds,
                was.review_refresh_timeout_seconds,
            ),
            (
                "fetch_timeout_seconds",
                pr.fetch_timeout_seconds,
                was.fetch_timeout_seconds,
            ),
            (
                "backoff_max_seconds",
                pr.backoff_max_seconds,
                was.backoff_max_seconds,
            ),
        ] {
            put(&mut doc, &table, key, &Scalar::int(want)?, want == was)?;
        }
    }
    if let Some(enabled) = edit.web_tools_enabled {
        put(
            &mut doc,
            &["sandbox"],
            "web_tools_enabled",
            &Scalar::Bool(enabled),
            baseline.sandbox.web_tools_enabled == enabled,
        )?;
    }
    if let Some(mode) = edit.escalation_approval {
        let name = match mode {
            EscalationApproval::Auto => "auto",
            EscalationApproval::User => "user",
            EscalationApproval::Off => "off",
            EscalationApproval::Yolo => "yolo",
        };
        put(
            &mut doc,
            &["sandbox"],
            "escalation_approval",
            &Scalar::Text(name.into()),
            baseline.sandbox.escalation_approval == mode,
        )?;
    }
    if let Some(fallback) = edit.escalate_to_user_on_deny {
        put(
            &mut doc,
            &["sandbox"],
            "escalate_to_user_on_deny",
            &Scalar::Bool(fallback),
            baseline.sandbox.escalate_to_user_on_deny == fallback,
        )?;
    }
    if let Some(browser) = &edit.browser {
        let was = &baseline.tools.browser;
        let table = ["tools", "browser"];
        put(
            &mut doc,
            &table,
            "enabled",
            &Scalar::Bool(browser.enabled),
            was.enabled == browser.enabled,
        )?;
        match &browser.executable {
            Some(path) => put(
                &mut doc,
                &table,
                "executable",
                &Scalar::Text(path.to_string_lossy().into_owned()),
                was.executable.as_ref() == Some(path),
            )?,
            None if was.executable.is_some() => remove(&mut doc, &table, "executable")?,
            None => {}
        }
        put(
            &mut doc,
            &table,
            "max_pages",
            &Scalar::int(browser.max_pages.get())?,
            was.max_pages == browser.max_pages,
        )?;
        put(
            &mut doc,
            &table,
            "max_tabs",
            &Scalar::int(browser.max_tabs.get())?,
            was.max_tabs == browser.max_tabs,
        )?;
        put(
            &mut doc,
            &table,
            "coordinate_actions",
            &Scalar::Bool(browser.coordinate_actions),
            was.coordinate_actions == browser.coordinate_actions,
        )?;
    }
    if let Some(retention) = &edit.thread_retention {
        let was = &baseline.storage.thread_retention;
        let table = ["storage", "thread_retention"];
        put(
            &mut doc,
            &table,
            "auto_archive_after_days",
            &Scalar::int(retention.auto_archive_after_days)?,
            was.auto_archive_after_days == retention.auto_archive_after_days,
        )?;
        put(
            &mut doc,
            &table,
            "closed_lane_archive_after_days",
            &Scalar::int(retention.closed_lane_archive_after_days)?,
            was.closed_lane_archive_after_days == retention.closed_lane_archive_after_days,
        )?;
        put(
            &mut doc,
            &table,
            "archived_delete_after_days",
            &Scalar::int(retention.archived_delete_after_days)?,
            was.archived_delete_after_days == retention.archived_delete_after_days,
        )?;
    }
    if let Some(idle) = &edit.idle_compaction {
        put_idle_compaction(&mut doc, idle, baseline)?;
    }
    if let Some(enabled) = edit.self_improvement_enabled {
        put(
            &mut doc,
            &["self_improvement"],
            "enabled",
            &Scalar::Bool(enabled),
            baseline.self_improvement.enabled == enabled,
        )?;
    }
    if let Some(mode) = edit.issue_submission_mode {
        let name = match mode {
            IssueSubmissionMode::Confirm => "confirm",
            IssueSubmissionMode::Auto => "auto",
            IssueSubmissionMode::Disabled => "disabled",
        };
        put(
            &mut doc,
            &["issue_submission"],
            "mode",
            &Scalar::Text(name.into()),
            baseline.issue_submission.mode == mode,
        )?;
    }
    if let Some(web) = &edit.web {
        let was = &baseline.web;
        let table = ["web"];
        if let Some(enabled) = web.enabled {
            put(
                &mut doc,
                &table,
                "enabled",
                &Scalar::Bool(enabled),
                was.enabled == enabled,
            )?;
        }
        if let Some(port) = web.port {
            put(
                &mut doc,
                &table,
                "port",
                &Scalar::int(port)?,
                was.port == port,
            )?;
        }
        if let Some(hosts) = &web.allowed_hosts {
            put(
                &mut doc,
                &table,
                "allowed_hosts",
                &Scalar::Texts(hosts.clone()),
                &was.allowed_hosts == hosts,
            )?;
        }
    }
    if let Some(run_js) = &edit.run_js {
        let was = &baseline.tools.run_js;
        if let Some(enabled) = run_js.enabled {
            put(
                &mut doc,
                &["tools", "run_js"],
                "enabled",
                &Scalar::Bool(enabled),
                was.enabled == enabled,
            )?;
        }
        if let Some(scopes) = &run_js.scopes
            && &was.scopes != scopes
        {
            crate::save_agent_features::set_scopes(&mut doc, scopes, text)?;
        }
    }
    Ok(doc.to_string())
}

impl FeatureSettingsEdit {
    /// The sections this edit names that `config` does not have as named.
    pub fn differing(&self, config: &Config) -> Vec<&'static str> {
        let mut found = Vec::new();
        if self
            .pull_requests
            .is_some_and(|pr| pr != config.pull_requests)
        {
            found.push("pull_requests");
        }
        if self
            .web_tools_enabled
            .is_some_and(|enabled| enabled != config.sandbox.web_tools_enabled)
        {
            found.push("sandbox.web_tools_enabled");
        }
        if self
            .escalation_approval
            .is_some_and(|mode| mode != config.sandbox.escalation_approval)
        {
            found.push("sandbox.escalation_approval");
        }
        if self
            .escalate_to_user_on_deny
            .is_some_and(|fallback| fallback != config.sandbox.escalate_to_user_on_deny)
        {
            found.push("sandbox.escalate_to_user_on_deny");
        }
        if self
            .browser
            .as_ref()
            .is_some_and(|browser| browser != &config.tools.browser)
        {
            found.push("tools.browser");
        }
        if self
            .thread_retention
            .is_some_and(|retention| retention != config.storage.thread_retention)
        {
            found.push("storage.thread_retention");
        }
        if self
            .self_improvement_enabled
            .is_some_and(|enabled| enabled != config.self_improvement.enabled)
        {
            found.push("self_improvement.enabled");
        }
        if self
            .issue_submission_mode
            .is_some_and(|mode| mode != config.issue_submission.mode)
        {
            found.push("issue_submission.mode");
        }
        if let Some(web) = &self.web {
            let held = &config.web;
            if web.enabled.is_some_and(|enabled| enabled != held.enabled) {
                found.push("web.enabled");
            }
            if web.port.is_some_and(|port| port != held.port) {
                found.push("web.port");
            }
            if web
                .allowed_hosts
                .as_ref()
                .is_some_and(|hosts| hosts != &held.allowed_hosts)
            {
                found.push("web.allowed_hosts");
            }
        }
        if let Some(run_js) = &self.run_js {
            let held = &config.tools.run_js;
            if run_js
                .enabled
                .is_some_and(|enabled| enabled != held.enabled)
            {
                found.push("tools.run_js.enabled");
            }
            if run_js
                .scopes
                .as_ref()
                .is_some_and(|scopes| scopes != &held.scopes)
            {
                found.push("tools.run_js.scopes");
            }
        }
        if let Some(idle) = &self.idle_compaction {
            let held = &config.compaction.idle;
            if idle.enabled.is_some_and(|enabled| enabled != held.enabled) {
                found.push("compaction.idle.enabled");
            }
            if idle
                .threshold_percent
                .is_some_and(|percent| percent != held.threshold_percent)
            {
                found.push("compaction.idle.threshold_percent");
            }
            if idle
                .delays
                .iter()
                .any(|change| change.held_by(held) != change.delay)
            {
                found.push("compaction.idle.providers");
            }
        }
        found
    }
}

/// The changes to `[compaction.idle]` a save may make. Only what is named is written: the
/// switch, the threshold and the delay of the provider or model rows that changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdleCompactionEdit {
    pub enabled: Option<bool>,
    pub threshold_percent: Option<u32>,
    pub delays: Vec<IdleDelayEdit>,
}

/// The delay of one provider profile (`model: None`) or one of its models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleDelayEdit {
    pub profile: String,
    pub model: Option<String>,
    pub delay: IdleDelay,
}

impl IdleDelayEdit {
    /// What the configuration holds for this row, with "no entry" as `Inherit`.
    fn held_by(&self, idle: &IdleCompactionConfig) -> IdleDelay {
        let entry = idle.providers.get(&self.profile);
        match &self.model {
            None => entry.map_or(IdleDelay::Inherit, |entry| entry.delay),
            Some(model) => entry
                .and_then(|entry| entry.models.get(model))
                .copied()
                .unwrap_or(IdleDelay::Inherit),
        }
    }
}

/// Removes the table at `tables` when it is there and holds nothing any more.
fn prune_empty(doc: &mut DocumentMut, tables: &[&str]) {
    let Some((last, parents)) = tables.split_last() else {
        return;
    };
    let mut table = doc.as_table_mut() as &mut dyn toml_edit::TableLike;
    for name in parents {
        let Some(next) = table.get_mut(name).and_then(Item::as_table_like_mut) else {
            return;
        };
        table = next;
    }
    if table
        .get(last)
        .and_then(Item::as_table_like)
        .is_some_and(toml_edit::TableLike::is_empty)
    {
        table.remove(last);
    }
}

fn put_idle_delay(
    doc: &mut DocumentMut,
    was: &IdleCompactionConfig,
    change: &IdleDelayEdit,
) -> Result<(), ConfigError> {
    if change.held_by(was) == change.delay {
        return Ok(());
    }
    let profile = change.profile.as_str();
    let row: Vec<&str> = match &change.model {
        None => vec!["compaction", "idle", "providers", profile],
        Some(_) => vec!["compaction", "idle", "providers", profile, "models"],
    };
    let key = change.model.as_deref().unwrap_or("delay");
    match change.delay {
        IdleDelay::Inherit => {
            remove(doc, &row, key)?;
            if change.model.is_some() {
                prune_empty(doc, &row);
            }
            prune_empty(doc, &row[..4]);
            Ok(())
        }
        IdleDelay::Minutes(minutes) => put(doc, &row, key, &Scalar::int(minutes)?, false),
        IdleDelay::Off => put(doc, &row, key, &Scalar::Text("off".to_owned()), false),
    }
}

fn put_idle_compaction(
    doc: &mut DocumentMut,
    edit: &IdleCompactionEdit,
    baseline: &Config,
) -> Result<(), ConfigError> {
    let was = &baseline.compaction.idle;
    let table = ["compaction", "idle"];
    if let Some(enabled) = edit.enabled {
        put(
            doc,
            &table,
            "enabled",
            &Scalar::Bool(enabled),
            was.enabled == enabled,
        )?;
    }
    if let Some(percent) = edit.threshold_percent {
        put(
            doc,
            &table,
            "threshold_percent",
            &Scalar::int(percent)?,
            was.threshold_percent == percent,
        )?;
    }
    for change in &edit.delays {
        put_idle_delay(doc, was, change)?;
    }
    Ok(())
}
