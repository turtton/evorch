//! The Features sections of the `settings` area: the one save of the PR view,
//! Agent web tools, Agent browser and Thread cleanup, and the view that tells the
//! saved values from the ones the running core uses.
//!
//! * A save edits the text of `config.toml` and goes through the same checks as a
//!   whole-text save (revision, restart targets, strict and effective load) in one
//!   atomic write. Its work runs under the writer lock end to end: write, read the
//!   effective configuration again, apply, announce.
//! * The PR view and Agent web tools follow the effective configuration read after the
//!   write, at once, and only for the sections the save names. A save that failed
//!   changed nothing, and a failure to apply is not a failure of the save: the file
//!   is saved and the view shows the difference.
//! * The browser tools and Thread cleanup are built when the core starts, so their
//!   running values are the startup ones. A saved value that differs from the running
//!   one waits for a core restart, and goes back to not waiting when the value is put
//!   back. Neither depends on `reload_models`.
//! * `applied_revision` is about the models. A save of these keys cannot change what the
//!   models use, so when nothing was waiting for a reload before the save, the new
//!   revision is applied as well; when something was, it stays waiting.
use super::*;
use config::{
    BrowserToolsConfig, Config, EscalationApproval, FeatureSettingsEdit, IdleCompactionConfig,
    IdleCompactionEdit, IdleDelay, IdleDelayEdit, IssueSubmissionMode, PullRequestsConfig,
    ThreadRetentionConfig, edit_feature_settings_text,
};
use std::num::NonZeroU32;
use workbench_protocol::namespaces::{
    improvement::submission::ReportingMode,
    settings::{
        BrowserFeature, FeatureSection, FeatureSettingsPatch, FeatureSettingsView, FeatureValues,
        IdleCompactionFeature, IdleDelayChoice, IdleModelDelay, IdleProfileDefault,
        IdleProviderDelay, PullRequestFeature, SandboxEscalationFeature, SandboxEscalationMode,
        SaveFeatureSettings, SelfImprovementFeature, SettingsProblem, ThreadCleanupFeature,
    },
};

/// What the running core lets the settings area read and change of the Features it can
/// follow at once. `None` from a getter: the running core has nothing of its own for it,
/// and the values it started with are shown.
pub trait FeatureRuntime: Send + Sync {
    fn pull_requests(&self) -> Option<PullRequestsConfig>;
    /// # Errors
    /// The core has no PR service to apply them to (nothing changed).
    fn apply_pull_requests(&self, settings: PullRequestsConfig) -> Result<(), String>;
    fn web_tools_enabled(&self) -> Option<bool>;
    fn set_web_tools_enabled(&self, enabled: bool);
    fn sandbox_escalation(&self) -> Option<(EscalationApproval, bool)>;
    /// # Errors
    /// The core has no running escalation policy to apply the settings to.
    fn apply_sandbox_escalation(
        &self,
        mode: EscalationApproval,
        fallback: bool,
    ) -> Result<(), String>;
    /// The idle compaction settings the running core follows.
    fn idle_compaction(&self) -> Option<IdleCompactionConfig> {
        None
    }
    /// Follows `config` at once: a reservation the new settings no longer allow is
    /// withdrawn, and a conversation that already waits is looked at again.
    fn apply_idle_compaction(&self, _config: &Config) {}
}

impl FeatureRuntime for runtime::AgentRuntime {
    fn pull_requests(&self) -> Option<PullRequestsConfig> {
        runtime::AgentRuntime::pull_requests(self).map(|service| service.settings())
    }

    fn apply_pull_requests(&self, settings: PullRequestsConfig) -> Result<(), String> {
        let service = runtime::AgentRuntime::pull_requests(self)
            .ok_or_else(|| "pull request tracking has not started in this core".to_owned())?;
        service
            .update_settings(settings)
            .map_err(|error| error.to_string())
    }

    fn web_tools_enabled(&self) -> Option<bool> {
        Some(runtime::AgentRuntime::web_tools_enabled(self))
    }

    fn set_web_tools_enabled(&self, enabled: bool) {
        runtime::AgentRuntime::set_web_tools_enabled(self, enabled);
    }

    fn sandbox_escalation(&self) -> Option<(EscalationApproval, bool)> {
        let policy = self.execution_policy(runtime::Role::Worker);
        Some((policy.escalation_approval, policy.escalate_to_user_on_deny))
    }

    fn apply_sandbox_escalation(
        &self,
        mode: EscalationApproval,
        fallback: bool,
    ) -> Result<(), String> {
        self.set_sandbox_escalation(mode, fallback);
        Ok(())
    }

    fn idle_compaction(&self) -> Option<IdleCompactionConfig> {
        Some(runtime::AgentRuntime::idle_compaction_settings(self))
    }

    fn apply_idle_compaction(&self, config: &Config) {
        runtime::AgentRuntime::set_idle_compaction(self, config);
    }
}

/// A core with nothing running behind the settings area (the unwired form).
pub struct Unwired;

impl FeatureRuntime for Unwired {
    fn pull_requests(&self) -> Option<PullRequestsConfig> {
        None
    }

    fn apply_pull_requests(&self, _: PullRequestsConfig) -> Result<(), String> {
        Err("pull request tracking has not started in this core".into())
    }

    fn web_tools_enabled(&self) -> Option<bool> {
        None
    }

    fn set_web_tools_enabled(&self, _: bool) {}

    fn sandbox_escalation(&self) -> Option<(EscalationApproval, bool)> {
        None
    }

    fn apply_sandbox_escalation(&self, _: EscalationApproval, _: bool) -> Result<(), String> {
        Err("no running escalation policy".into())
    }
}

/// What the files held when they were last read.
#[derive(Clone)]
pub(super) struct SavedFeatures {
    revision: SettingsRevision,
    values: Result<FeatureValues, SettingsProblem>,
    /// What a profile that names no delay inherits, from the configuration the values were
    /// read from.
    defaults: Vec<IdleProfileDefault>,
}

impl SavedFeatures {
    pub(super) fn read(store: &ConfigStore) -> Self {
        match store.effective() {
            Ok((revision, config)) => Self {
                revision,
                values: Ok(values_of(&config)),
                defaults: defaults_of(&config),
            },
            Err(error) => Self {
                revision: store.revision().unwrap_or_else(|_| revision_of(&[])),
                values: Err(match error {
                    SaveError::Io(_) => SettingsProblem::Unreadable,
                    _ => SettingsProblem::InvalidConfig,
                }),
                defaults: defaults_of(store.startup()),
            },
        }
    }
}

fn delay_choice(delay: IdleDelay) -> IdleDelayChoice {
    match delay {
        IdleDelay::Inherit => IdleDelayChoice::Inherit,
        IdleDelay::Minutes(minutes) => IdleDelayChoice::Minutes(minutes),
        IdleDelay::Off => IdleDelayChoice::Off,
    }
}

fn idle_feature_of(idle: &IdleCompactionConfig, compaction_enabled: bool) -> IdleCompactionFeature {
    IdleCompactionFeature {
        enabled: idle.enabled,
        threshold_percent: idle.threshold_percent,
        compaction_enabled,
        providers: idle
            .providers
            .iter()
            .map(|(profile, entry)| IdleProviderDelay {
                profile: profile.clone(),
                delay: delay_choice(entry.delay),
                models: entry
                    .models
                    .iter()
                    .map(|(model, delay)| IdleModelDelay {
                        model: model.clone(),
                        delay: delay_choice(*delay),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// The delay each provider profile inherits from its kind: the one table the runtime
/// resolves from, so the screen and the timer agree.
fn defaults_of(config: &Config) -> Vec<IdleProfileDefault> {
    config
        .providers
        .iter()
        .map(|(profile, entry)| IdleProfileDefault {
            profile: profile.clone(),
            default_minutes: config::idle_default_delay_minutes(entry.provider_type),
        })
        .collect()
}

fn idle_delay(choice: IdleDelayChoice) -> IdleDelay {
    match choice {
        IdleDelayChoice::Inherit => IdleDelay::Inherit,
        IdleDelayChoice::Minutes(minutes) => IdleDelay::Minutes(minutes),
        IdleDelayChoice::Off => IdleDelay::Off,
    }
}

fn pull_requests_of(pr: &PullRequestsConfig) -> PullRequestFeature {
    PullRequestFeature {
        enabled: pr.enabled,
        auto_fix_enabled: pr.auto_fix_enabled,
        include_in_review: pr.include_in_review,
        pending_poll_seconds: pr.pending_poll_seconds,
        stable_poll_seconds: pr.stable_poll_seconds,
        timeout_seconds: pr.fetch_timeout_seconds,
    }
}

fn escalation_of(mode: EscalationApproval, fallback: bool) -> SandboxEscalationFeature {
    SandboxEscalationFeature {
        mode: match mode {
            EscalationApproval::Auto => SandboxEscalationMode::Auto,
            EscalationApproval::User => SandboxEscalationMode::User,
            EscalationApproval::Off => SandboxEscalationMode::Off,
            EscalationApproval::Yolo => SandboxEscalationMode::Yolo,
        },
        escalate_to_user_on_deny: fallback,
    }
}

fn escalation_mode(mode: SandboxEscalationMode) -> EscalationApproval {
    match mode {
        SandboxEscalationMode::Auto => EscalationApproval::Auto,
        SandboxEscalationMode::User => EscalationApproval::User,
        SandboxEscalationMode::Off => EscalationApproval::Off,
        SandboxEscalationMode::Yolo => EscalationApproval::Yolo,
    }
}

pub(super) fn values_of(config: &Config) -> FeatureValues {
    let browser = &config.tools.browser;
    let retention = &config.storage.thread_retention;
    FeatureValues {
        pull_requests: pull_requests_of(&config.pull_requests),
        agent_web_tools: config.sandbox.web_tools_enabled,
        sandbox_escalation: escalation_of(
            config.sandbox.escalation_approval,
            config.sandbox.escalate_to_user_on_deny,
        ),
        browser: BrowserFeature {
            enabled: browser.enabled,
            executable: browser
                .executable
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            max_pages: browser.max_pages.get(),
            max_tabs: browser.max_tabs.get(),
            coordinate_actions: browser.coordinate_actions,
        },
        thread_cleanup: ThreadCleanupFeature {
            auto_archive_after_days: retention.auto_archive_after_days,
            archived_delete_after_days: retention.archived_delete_after_days,
        },
        idle_compaction: idle_feature_of(&config.compaction.idle, config.compaction.enabled),
        self_improvement: SelfImprovementFeature {
            enabled: config.self_improvement.enabled,
            // Automatic learning at a lane close or an idle conversation needs all three; the
            // route is resolved from the same configuration the running core would use.
            boundary_learning: config.self_improvement.collect_lessons
                && config.self_improvement.auto_on_boundaries
                && crate::bootstrap::learning::learning_route(config).is_some(),
            max_candidates: config.self_improvement.max_candidates,
            daily_limit: config.self_improvement.daily_limit,
        },
        issue_reporting: match config.issue_submission.mode {
            IssueSubmissionMode::Confirm => ReportingMode::Confirm,
            IssueSubmissionMode::Auto => ReportingMode::Auto,
            IssueSubmissionMode::Disabled => ReportingMode::Disabled,
        },
    }
}

fn differing(saved: &FeatureValues, running: &FeatureValues) -> Vec<FeatureSection> {
    let mut sections = Vec::new();
    if saved.pull_requests != running.pull_requests {
        sections.push(FeatureSection::PullRequests);
    }
    if saved.agent_web_tools != running.agent_web_tools {
        sections.push(FeatureSection::AgentWebTools);
    }
    if saved.sandbox_escalation != running.sandbox_escalation {
        sections.push(FeatureSection::SandboxEscalation);
    }
    if saved.browser != running.browser {
        sections.push(FeatureSection::Browser);
    }
    if saved.thread_cleanup != running.thread_cleanup {
        sections.push(FeatureSection::ThreadCleanup);
    }
    if saved.idle_compaction != running.idle_compaction {
        sections.push(FeatureSection::IdleCompaction);
    }
    // `issue_reporting` is read for every report, so it never waits for a restart.
    if saved.self_improvement != running.self_improvement {
        sections.push(FeatureSection::SelfImprovement);
    }
    sections
}

/// The edit a patch asks for, over the effective configuration it starts from: the keys the
/// screen does not show keep the values they have.
fn edit_of(
    patch: &FeatureSettingsPatch,
    baseline: &Config,
) -> Result<FeatureSettingsEdit, SaveError> {
    let tabs = |value: u32, field: &str| {
        NonZeroU32::new(value)
            .ok_or_else(|| SaveError::Invalid(format!("{field} must be 1 or more")))
    };
    Ok(FeatureSettingsEdit {
        pull_requests: patch.pull_requests.map(|pr| PullRequestsConfig {
            enabled: pr.enabled,
            auto_fix_enabled: pr.auto_fix_enabled,
            include_in_review: pr.include_in_review,
            pending_poll_seconds: pr.pending_poll_seconds,
            stable_poll_seconds: pr.stable_poll_seconds,
            fetch_timeout_seconds: pr.timeout_seconds,
            ..baseline.pull_requests
        }),
        web_tools_enabled: patch.agent_web_tools,
        escalation_approval: patch
            .sandbox_escalation
            .and_then(|patch| patch.mode)
            .map(escalation_mode),
        escalate_to_user_on_deny: patch
            .sandbox_escalation
            .and_then(|patch| patch.escalate_to_user_on_deny),
        browser: patch
            .browser
            .as_ref()
            .map(|browser| {
                Ok::<_, SaveError>(BrowserToolsConfig {
                    enabled: browser.enabled,
                    executable: browser.executable.as_ref().map(std::path::PathBuf::from),
                    max_pages: tabs(browser.max_pages, "tools.browser.max_pages")?,
                    max_tabs: tabs(browser.max_tabs, "tools.browser.max_tabs")?,
                    coordinate_actions: browser.coordinate_actions,
                })
            })
            .transpose()?,
        thread_retention: patch.thread_cleanup.map(|cleanup| ThreadRetentionConfig {
            auto_archive_after_days: cleanup.auto_archive_after_days,
            archived_delete_after_days: cleanup.archived_delete_after_days,
            ..baseline.storage.thread_retention
        }),
        idle_compaction: patch
            .idle_compaction
            .as_ref()
            .map(|idle| {
                let delays = idle
                    .delays
                    .iter()
                    .map(|change| {
                        // A delay is keyed by the profile's name, so one for a name no
                        // profile has would wait for whichever profile takes it later.
                        if change.delay != IdleDelayChoice::Inherit
                            && !baseline.providers.contains_key(&change.profile)
                        {
                            return Err(SaveError::Invalid(format!(
                                "compaction.idle.providers.{}: no such provider profile",
                                change.profile
                            )));
                        }
                        Ok(IdleDelayEdit {
                            profile: change.profile.clone(),
                            model: change.model.clone(),
                            delay: idle_delay(change.delay),
                        })
                    })
                    .collect::<Result<Vec<_>, SaveError>>()?;
                Ok::<_, SaveError>(IdleCompactionEdit {
                    enabled: idle.enabled,
                    threshold_percent: idle.threshold_percent,
                    delays,
                })
            })
            .transpose()?,
        self_improvement_enabled: patch.self_improvement,
        issue_submission_mode: patch.issue_reporting.map(|mode| match mode {
            ReportingMode::Confirm => IssueSubmissionMode::Confirm,
            ReportingMode::Auto => IssueSubmissionMode::Auto,
            ReportingMode::Disabled => IssueSubmissionMode::Disabled,
        }),
    })
}

impl SettingsArea {
    /// The Features settings: what the files hold, what the running core uses and the
    /// sections waiting for a restart. Answered from what the last read of the files
    /// found; nothing blocks.
    ///
    /// # Errors
    /// Only the unwired form refuses.
    pub fn feature_settings(&self) -> Result<FeatureSettingsView, WorkbenchError> {
        let inner = self.inner()?;
        let saved = lock(&inner.state).features.clone();
        let running = inner.running_features();
        Ok(match saved.values {
            Ok(values) => {
                let mut running = running;
                // Read from the file for every report, so what is saved is what is in force.
                running.issue_reporting = values.issue_reporting;
                FeatureSettingsView {
                    revision: saved.revision,
                    restart_pending: differing(&values, &running),
                    saved: values,
                    running,
                    idle_defaults: saved.defaults,
                    problem: None,
                }
            }
            Err(problem) => FeatureSettingsView {
                revision: saved.revision,
                saved: running.clone(),
                running,
                restart_pending: Vec::new(),
                idle_defaults: saved.defaults,
                problem: Some(problem),
            },
        })
    }
}

impl Inner {
    /// The values the running core uses.
    fn running_features(&self) -> FeatureValues {
        let mut values = values_of(self.store.startup());
        if let Some(pr) = self.features.pull_requests() {
            values.pull_requests = pull_requests_of(&pr);
        }
        if let Some(enabled) = self.features.web_tools_enabled() {
            values.agent_web_tools = enabled;
        }
        if let Some((mode, fallback)) = self.features.sandbox_escalation() {
            values.sandbox_escalation = escalation_of(mode, fallback);
        }
        if let Some(idle) = self.features.idle_compaction() {
            // `compaction.enabled` is read from the file: the switch is not this feature's.
            let compaction_enabled = values.idle_compaction.compaction_enabled;
            values.idle_compaction = idle_feature_of(&idle, compaction_enabled);
        }
        values
    }

    pub(super) async fn save_feature_settings(
        &self,
        save: SaveFeatureSettings,
        verified: Option<crate::issue_submission::VerifiedLocal>,
    ) -> Result<Done, Failure> {
        // Held to the end: the write, the effective configuration read after it, what is
        // applied from that and the announcement are one step for every other save.
        let _writer = self.writer.clone().lock_owned().await;
        let SaveFeatureSettings {
            expected_revision,
            changes,
            ..
        } = save;
        let sections = changes.sections();
        let store = self.store.clone();
        let quoted = expected_revision.clone();
        let check_escalation = sections.contains(&FeatureSection::SandboxEscalation);
        let saved = Self::blocking(move || {
            let verify = |effective: &Config| {
                let overridden = edit_of(&changes, effective)?.differing(effective);
                if overridden.is_empty() {
                    Ok(())
                } else {
                    Err(SaveError::Invalid(format!(
                        "{} would not take effect: another configuration layer overrides it",
                        overridden.join(", ")
                    )))
                }
            };
            let revision = store.save_edited(
                &quoted,
                verified.as_ref(),
                |text, baseline| {
                    let edit = edit_of(&changes, baseline)?;
                    edit_feature_settings_text(text, &edit, baseline).map_err(SaveError::from)
                },
                verify,
            )?;
            let effective = store.effective_strict().and_then(|config| {
                // A hand edit or an included file can race the write, outside the core's writer lock.
                if check_escalation {
                    if store.revision()? != revision {
                        return Err(SaveError::Stale);
                    }
                    verify(&config)?;
                }
                Ok(config)
            });
            Ok::<_, SaveError>((revision, effective))
        })
        .await?;
        if check_escalation && matches!(saved, Err(SaveError::Stale)) {
            // A stale quote can also be caused by a hand edit. Publish the new saved
            // projection before reporting the conflict, without applying anything.
            self.reread().await?;
        }
        let (revision, effective) = saved.map_err(Failure::from)?;
        let message = self.apply_features(&sections, effective);
        // Applied from the moment the new file is published, as for a save of the quota switch:
        // the same step that makes the snapshot is the one that advances what is applied.
        self.reread_applying(Some((expected_revision, revision.clone())))
            .await?;
        Ok(Done {
            revision: Some(revision),
            message,
        })
    }

    /// Follow the saved values with the sections that can be followed at once. `None`: all
    /// that was named was applied. Otherwise the sentence that says the file is saved and
    /// the running core is not following it.
    fn apply_features(
        &self,
        sections: &[FeatureSection],
        effective: Result<Config, SaveError>,
    ) -> Option<String> {
        let live = [
            FeatureSection::PullRequests,
            FeatureSection::AgentWebTools,
            FeatureSection::SandboxEscalation,
            FeatureSection::IdleCompaction,
        ];
        if !sections.iter().any(|section| live.contains(section)) {
            return None;
        }
        let config = match effective {
            Ok(config) => config,
            Err(_) => {
                return Some(
                    "Saved, but the running core could not read the saved settings back to apply them."
                        .into(),
                );
            }
        };
        let mut failed = Vec::new();
        if sections.contains(&FeatureSection::PullRequests)
            && let Err(reason) = self.features.apply_pull_requests(config.pull_requests)
        {
            failed.push(format!("PR view: {}", sanitize(&reason)));
        }
        if sections.contains(&FeatureSection::AgentWebTools) {
            self.features
                .set_web_tools_enabled(config.sandbox.web_tools_enabled);
        }
        if sections.contains(&FeatureSection::SandboxEscalation)
            && let Err(reason) = self.features.apply_sandbox_escalation(
                config.sandbox.escalation_approval,
                config.sandbox.escalate_to_user_on_deny,
            )
        {
            failed.push(format!("Sandbox escalation: {}", sanitize(&reason)));
        }
        if sections.contains(&FeatureSection::IdleCompaction) {
            self.features.apply_idle_compaction(&config);
        }
        (!failed.is_empty()).then(|| {
            format!(
                "Saved, but not applied to the running core ({}). A core restart applies it.",
                failed.join("; ")
            )
        })
    }
}
