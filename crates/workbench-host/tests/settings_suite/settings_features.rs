//! The Features sections of the `settings` area through the production command path:
//! one atomic save of the four sections, what follows a save at once and what waits for a
//! restart, and the models' applied state staying out of it.
use crate::common;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use workbench_host::{
    CommandHost,
    areas::{
        AreaTasks, Areas,
        settings::{
            SettingsArea, SettingsParts,
            feature_options::{FeatureRuntime, Unwired},
        },
    },
    commands::CommandService,
};
use workbench_protocol::{
    commands::Command,
    errors::ErrorCode,
    ids::{OperationId, SessionId},
    namespaces::settings::*,
    operation::OperationState,
    queries::{Query, QueryReply},
};

const INCLUDE_ALL: &str = "include = [\"config.d/*.toml\"]\n";

const START: &str = "version = 3\n# keep me\n[core]\nidle_grace_secs = 7 # grace\n\n[sandbox]\n# web before\nweb_tools_enabled = true # web after\nescalation_approval = \"user\"\n\n[tools.run_js]\nenabled = true\n";

fn op(id: &str) -> OperationId {
    OperationId::new(id).unwrap()
}

/// The running core's Features as a fake the test can look at: what the settings area
/// reads from it and what it was told to apply.
struct FakeCore {
    pull_requests: Mutex<Option<config::PullRequestsConfig>>,
    web_tools: AtomicBool,
    escalation: Mutex<Option<(config::EscalationApproval, bool)>>,
    escalation_applied: Mutex<Vec<(config::EscalationApproval, bool)>>,
    refuse_escalation: AtomicBool,
    pr_applied: Mutex<Vec<config::PullRequestsConfig>>,
    /// The PR service does not take settings.
    refuse_pull_requests: AtomicBool,
    /// What the core follows of idle compaction, and every configuration it was told to follow.
    idle: Mutex<config::IdleCompactionConfig>,
    idle_applied: Mutex<Vec<config::IdleCompactionConfig>>,
    /// The `run_js` switch and scopes the core follows once told (`None`: the startup ones), and
    /// everything it was told to follow.
    run_js: Mutex<Option<(bool, Vec<String>)>>,
    run_js_applied: Mutex<Vec<(bool, Vec<String>)>>,
}

impl FakeCore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pull_requests: Mutex::new(Some(config::PullRequestsConfig::default())),
            web_tools: AtomicBool::new(true),
            escalation: Mutex::default(),
            escalation_applied: Mutex::default(),
            refuse_escalation: AtomicBool::new(false),
            pr_applied: Mutex::default(),
            refuse_pull_requests: AtomicBool::new(false),
            idle: Mutex::default(),
            idle_applied: Mutex::default(),
            run_js: Mutex::default(),
            run_js_applied: Mutex::default(),
        })
    }
}

impl FeatureRuntime for FakeCore {
    fn pull_requests(&self) -> Option<config::PullRequestsConfig> {
        *self.pull_requests.lock().unwrap()
    }

    fn apply_pull_requests(&self, settings: config::PullRequestsConfig) -> Result<(), String> {
        if self.refuse_pull_requests.load(Ordering::SeqCst) {
            return Err("not started".into());
        }
        self.pr_applied.lock().unwrap().push(settings);
        *self.pull_requests.lock().unwrap() = Some(settings);
        Ok(())
    }

    fn web_tools_enabled(&self) -> Option<bool> {
        Some(self.web_tools.load(Ordering::SeqCst))
    }

    fn set_web_tools_enabled(&self, enabled: bool) {
        self.web_tools.store(enabled, Ordering::SeqCst);
    }

    fn sandbox_escalation(&self) -> Option<(config::EscalationApproval, bool)> {
        *self.escalation.lock().unwrap()
    }

    fn apply_sandbox_escalation(
        &self,
        mode: config::EscalationApproval,
        fallback: bool,
    ) -> Result<(), String> {
        if self.refuse_escalation.load(Ordering::SeqCst) {
            return Err("not available".into());
        }
        self.escalation_applied
            .lock()
            .unwrap()
            .push((mode, fallback));
        *self.escalation.lock().unwrap() = Some((mode, fallback));
        Ok(())
    }

    fn idle_compaction(&self) -> Option<config::IdleCompactionConfig> {
        Some(self.idle.lock().unwrap().clone())
    }

    fn apply_idle_compaction(&self, config: &config::Config) {
        let idle = config.compaction.idle.clone();
        self.idle_applied.lock().unwrap().push(idle.clone());
        *self.idle.lock().unwrap() = idle;
    }

    fn run_js(&self) -> Option<(bool, Vec<String>)> {
        self.run_js.lock().unwrap().clone()
    }

    fn set_run_js(&self, enabled: bool, scopes: Vec<String>) {
        self.run_js_applied
            .lock()
            .unwrap()
            .push((enabled, scopes.clone()));
        *self.run_js.lock().unwrap() = Some((enabled, scopes));
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: CommandHost,
    settings: SettingsArea,
    reloads: Arc<std::sync::atomic::AtomicUsize>,
}

impl Fixture {
    fn new(initial: &str, features: Arc<dyn FeatureRuntime>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), initial).unwrap();
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = reloads.clone();
        let service = CommandService::new(common::runtime(), tokio::runtime::Handle::current());
        let host = CommandHost::new(service);
        let source = host.projection().source("settings").unwrap();
        let settings = SettingsArea::with_parts(SettingsParts {
            config_dir: dir.path().to_path_buf(),
            // The core starts with a file that loads; the test of one that does not starts with
            // the defaults.
            startup: Arc::new(
                config::Config::load_strict(&config::LoadOptions {
                    user_config_dir: Some(dir.path().to_path_buf()),
                    read_env: false,
                    ..Default::default()
                })
                .unwrap_or_default(),
            ),
            reload_models: Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            tasks: AreaTasks::new(tokio::runtime::Handle::current()),
            source,
            features,
            model_fetch: workbench_host::areas::settings::provider_models::ModelFetch::unsupported(
            ),
        });
        let host = host.with_areas(Areas {
            settings: settings.clone(),
            ..Default::default()
        });
        Self {
            dir,
            host,
            settings,
            reloads,
        }
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("config.toml")).unwrap()
    }

    fn query(&self, query: SettingsQuery) -> SettingsReply {
        match self
            .host
            .handle_query(
                &SessionId::new("session").unwrap(),
                &Query::Settings(query),
                &workbench_host::provenance::local_desktop(),
            )
            .unwrap()
        {
            QueryReply::Settings(reply) => reply,
            other => panic!("{other:?}"),
        }
    }

    fn view(&self) -> FeatureSettingsView {
        match self.query(SettingsQuery::GetFeatureSettings {}) {
            SettingsReply::FeatureSettings(view) => *view,
            other => panic!("{other:?}"),
        }
    }

    fn snapshot(&self) -> SettingsSnapshot {
        match self.query(SettingsQuery::GetSettingsSnapshot {}) {
            SettingsReply::Settings(snapshot) => *snapshot,
            other => panic!("{other:?}"),
        }
    }

    async fn run(&mut self, id: &str, command: SettingsCommand) -> SettingsOperationView {
        self.host
            .handle_command(Command::Settings(command), common::web())
            .unwrap();
        self.settings.wait_operation(&op(id)).await.unwrap()
    }

    async fn save_features(
        &mut self,
        id: &str,
        expected: SettingsRevision,
        changes: FeatureSettingsPatch,
    ) -> SettingsOperationView {
        self.run(
            id,
            SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id: op(id),
                expected_revision: expected,
                changes,
            }),
        )
        .await
    }

    async fn reload(&mut self, id: &str) {
        let view = self
            .run(
                id,
                SettingsCommand::ReloadModels(ReloadModels {
                    operation_id: op(id),
                }),
            )
            .await;
        assert_eq!(view.operation.state, OperationState::Ready);
    }
}

fn pr(enabled: bool) -> PullRequestFeature {
    PullRequestFeature {
        enabled,
        auto_fix_enabled: true,
        include_in_review: true,
        pending_poll_seconds: 30,
        stable_poll_seconds: 300,
        timeout_seconds: 20,
    }
}

fn browser(max_tabs: u32) -> BrowserFeature {
    BrowserFeature {
        enabled: true,
        executable: Some("/opt/chromium".into()),
        max_pages: 8,
        max_tabs,
        coordinate_actions: true,
    }
}

fn cleanup(archive: u32) -> ThreadCleanupFeature {
    ThreadCleanupFeature {
        auto_archive_after_days: archive,
        closed_lane_archive_after_days: 1,
        archived_delete_after_days: 7,
    }
}

fn all_sections() -> FeatureSettingsPatch {
    FeatureSettingsPatch {
        pull_requests: Some(pr(true)),
        agent_web_tools: Some(false),
        browser: Some(browser(2)),
        thread_cleanup: Some(cleanup(0)),
        ..Default::default()
    }
}

#[tokio::test]
async fn four_sections_are_saved_in_one_write_and_the_other_keys_stay() {
    // Given: a file with unrelated keys and comments, and a running core.
    let core = FakeCore::new();
    let mut f = Fixture::new(START, core.clone());
    let before = f.view();
    assert!(before.restart_pending.is_empty());

    // When: all four sections are saved at once.
    let done = f
        .save_features("save-all", before.revision.clone(), all_sections())
        .await;

    // Then: the file has every value, and every other key and comment is as it was.
    assert_eq!(done.operation.state, OperationState::Ready);
    assert_eq!(done.message, None);
    let file = f.file();
    let loaded = config::Config::load_strict(&config::LoadOptions {
        user_config_dir: Some(f.dir.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    assert!(loaded.pull_requests.enabled);
    assert!(!loaded.sandbox.web_tools_enabled);
    assert_eq!(loaded.tools.browser.max_tabs.get(), 2);
    assert_eq!(loaded.storage.thread_retention.auto_archive_after_days, 0);
    assert!(file.contains("# keep me\n"), "{file}");
    assert!(file.contains("idle_grace_secs = 7 # grace\n"), "{file}");
    assert!(file.contains("escalation_approval = \"user\""), "{file}");
    assert!(file.contains("[tools.run_js]\nenabled = true"), "{file}");
    assert_eq!(done.revision.as_ref(), Some(&f.view().revision));
}

#[tokio::test]
async fn the_pr_view_and_web_tools_follow_a_save_at_once_and_the_rest_waits_for_a_restart() {
    let core = FakeCore::new();
    let mut f = Fixture::new(START, core.clone());
    let revision = f.view().revision;

    // Nothing reaches the running core before a save.
    assert!(core.pr_applied.lock().unwrap().is_empty());
    assert!(core.web_tools.load(Ordering::SeqCst));

    f.save_features("save-all", revision, all_sections()).await;

    // The PR view and Agent web tools are applied from what was read back.
    assert_eq!(core.pr_applied.lock().unwrap().len(), 1);
    assert!(core.pr_applied.lock().unwrap()[0].enabled);
    assert!(!core.web_tools.load(Ordering::SeqCst));
    let view = f.view();
    assert!(view.running.pull_requests.enabled && view.saved.pull_requests.enabled);
    assert!(!view.running.agent_web_tools && !view.saved.agent_web_tools);
    // The browser and Thread cleanup are what the core started with; saved differs.
    assert_eq!(
        view.restart_pending,
        [FeatureSection::Browser, FeatureSection::ThreadCleanup]
    );
    assert_eq!(view.running.browser.max_tabs, 4);
    assert_eq!(view.saved.browser.max_tabs, 2);
    assert_eq!(view.running.thread_cleanup.auto_archive_after_days, 7);
    assert_eq!(view.saved.thread_cleanup.auto_archive_after_days, 0);
}

#[tokio::test]
async fn a_section_the_save_does_not_name_is_not_applied() {
    let core = FakeCore::new();
    let mut f = Fixture::new(START, core.clone());
    let revision = f.view().revision;

    f.save_features(
        "web-only",
        revision,
        FeatureSettingsPatch {
            agent_web_tools: Some(false),
            ..Default::default()
        },
    )
    .await;

    assert!(!core.web_tools.load(Ordering::SeqCst));
    assert!(core.pr_applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_save_changes_neither_the_file_nor_the_running_core() {
    let core = FakeCore::new();
    let mut f = Fixture::new(START, core.clone());
    let revision = f.view().revision;
    let stale = SettingsRevision::from_bytes(&[7; 32]);

    // A stale revision.
    let stale_save = f.save_features("stale", stale, all_sections()).await;
    assert_eq!(
        stale_save.operation.state,
        OperationState::Failed {
            code: ErrorCode::StaleRevision
        }
    );
    // A value the configuration does not accept: stable polling shorter than pending.
    let invalid = f
        .save_features(
            "invalid",
            revision.clone(),
            FeatureSettingsPatch {
                pull_requests: Some(PullRequestFeature {
                    pending_poll_seconds: 600,
                    stable_poll_seconds: 60,
                    ..pr(true)
                }),
                agent_web_tools: Some(false),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(
        invalid.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );

    assert_eq!(f.file(), START);
    assert!(core.pr_applied.lock().unwrap().is_empty());
    assert!(core.web_tools.load(Ordering::SeqCst));
    assert_eq!(f.view().revision, revision);
}

#[tokio::test]
async fn a_pending_restart_goes_away_when_the_value_is_put_back() {
    let mut f = Fixture::new(START, FakeCore::new());
    let revision = f.view().revision;

    f.save_features(
        "raise",
        revision,
        FeatureSettingsPatch {
            browser: Some(browser(2)),
            ..Default::default()
        },
    )
    .await;
    let waiting = f.view();
    assert_eq!(waiting.restart_pending, [FeatureSection::Browser]);

    // The startup values are the defaults: saving them again leaves nothing waiting.
    let back = f
        .save_features(
            "back",
            waiting.revision,
            FeatureSettingsPatch {
                browser: Some(BrowserFeature {
                    enabled: true,
                    executable: None,
                    max_pages: 8,
                    max_tabs: 4,
                    coordinate_actions: false,
                }),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(back.operation.state, OperationState::Ready);
    assert!(f.view().restart_pending.is_empty());
    assert!(!f.file().contains("executable"), "{}", f.file());
}

#[tokio::test]
async fn reloading_models_neither_clears_nor_creates_a_restart_wait() {
    let mut f = Fixture::new(START, FakeCore::new());
    let revision = f.view().revision;
    f.save_features(
        "cleanup",
        revision,
        FeatureSettingsPatch {
            thread_cleanup: Some(cleanup(14)),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(f.view().restart_pending, [FeatureSection::ThreadCleanup]);

    f.reload("reload").await;

    assert_eq!(f.reloads.load(Ordering::SeqCst), 1);
    assert_eq!(f.view().restart_pending, [FeatureSection::ThreadCleanup]);
}

#[tokio::test]
async fn a_features_save_does_not_make_the_models_wait_for_a_reload() {
    let mut f = Fixture::new(START, FakeCore::new());
    let revision = f.view().revision;
    assert!(!f.snapshot().pending_apply());

    f.save_features("features", revision, all_sections()).await;

    let snapshot = f.snapshot();
    assert!(
        !snapshot.pending_apply(),
        "a save of Features keys leaves nothing for Reload models"
    );
    assert_eq!(snapshot.applied_revision.as_ref(), Some(&snapshot.revision));
    assert_eq!(f.reloads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_reload_that_was_already_waiting_keeps_waiting_after_a_features_save() {
    let mut f = Fixture::new(START, FakeCore::new());
    // A change by another editor that the models have not been reloaded for.
    std::fs::write(
        f.dir.path().join("config.toml"),
        format!("{START}# edited\n"),
    )
    .unwrap();
    let done = f
        .run(
            "document",
            SettingsCommand::RefreshSettings(RefreshSettings {
                operation_id: op("document"),
            }),
        )
        .await;
    assert_eq!(done.operation.state, OperationState::Ready);
    assert!(f.snapshot().pending_apply());

    let revision = f.view().revision;
    f.save_features(
        "features",
        revision,
        escalation(Some(SandboxEscalationMode::Off), None),
    )
    .await;

    assert!(f.snapshot().pending_apply());
    f.reload("reload").await;
    assert!(!f.snapshot().pending_apply());
}

#[tokio::test]
async fn a_failure_to_apply_is_a_saved_file_and_a_restart_wait_not_a_failed_save() {
    let core = FakeCore::new();
    core.refuse_pull_requests.store(true, Ordering::SeqCst);
    let mut f = Fixture::new(START, core);
    let revision = f.view().revision;

    let done = f
        .save_features(
            "pr",
            revision,
            FeatureSettingsPatch {
                pull_requests: Some(pr(true)),
                ..Default::default()
            },
        )
        .await;

    assert_eq!(done.operation.state, OperationState::Ready);
    assert!(done.message.as_deref().unwrap().contains("not applied"));
    let view = f.view();
    assert!(view.saved.pull_requests.enabled && !view.running.pull_requests.enabled);
    assert_eq!(view.restart_pending, [FeatureSection::PullRequests]);
}

#[tokio::test]
async fn a_value_another_layer_overrides_is_refused() {
    let mut f = Fixture::new(&format!("{INCLUDE_ALL}{START}"), FakeCore::new());
    let drop_ins = f.dir.path().join("config.d");
    std::fs::create_dir_all(&drop_ins).unwrap();
    std::fs::write(
        drop_ins.join("10-web.toml"),
        "version = 3\n[sandbox]\nweb_tools_enabled = true\n",
    )
    .unwrap();
    let revision = f.view().revision;

    let done = f
        .save_features(
            "override",
            revision,
            FeatureSettingsPatch {
                agent_web_tools: Some(false),
                ..Default::default()
            },
        )
        .await;

    assert_eq!(
        done.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(done.message.unwrap().contains("overrides"));
    assert_eq!(f.file(), format!("{INCLUDE_ALL}{START}"));
}

#[tokio::test]
async fn restart_targets_are_kept_by_a_features_save() {
    let text = format!("{START}[core.restart.targets.web]\npath = '/usr/bin/true'\n");
    let mut f = Fixture::new(&text, FakeCore::new());
    let revision = f.view().revision;

    let done = f.save_features("keep", revision, all_sections()).await;

    assert_eq!(done.operation.state, OperationState::Ready);
    assert!(
        f.file()
            .contains("[core.restart.targets.web]\npath = '/usr/bin/true'\n"),
        "{}",
        f.file()
    );
}

#[tokio::test]
async fn an_empty_patch_is_refused_before_it_reaches_the_file() {
    let mut f = Fixture::new(START, FakeCore::new());
    let revision = f.view().revision;
    let refused = f
        .host
        .handle_command(
            Command::Settings(SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                operation_id: op("empty"),
                expected_revision: revision,
                changes: FeatureSettingsPatch::default(),
            })),
            common::web(),
        )
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert_eq!(f.file(), START);
}

#[tokio::test]
async fn a_file_that_does_not_load_is_a_problem_of_the_view() {
    let f = Fixture::new("version = 3\n[core\n", Arc::new(Unwired));
    let view = f.view();
    assert_eq!(view.problem, Some(SettingsProblem::InvalidConfig));
    assert_eq!(view.saved, view.running);
    assert!(view.restart_pending.is_empty());
}

#[tokio::test]
async fn the_agent_runtime_follows_the_web_tools_switch_and_says_when_it_has_no_pr_service() {
    let runtime = common::runtime();
    runtime.set_sandbox_escalation(config::EscalationApproval::User, false);
    // A core starts following the `[tools.run_js]` its file holds.
    runtime.set_run_js_settings(config::RunJsConfig {
        enabled: true,
        ..Default::default()
    });
    let mut f = Fixture::new(START, Arc::new(runtime.clone()));
    let revision = f.view().revision;
    assert!(runtime.web_tools_enabled());

    let done = f
        .save_features(
            "runtime",
            revision,
            FeatureSettingsPatch {
                pull_requests: Some(pr(true)),
                agent_web_tools: Some(false),
                ..Default::default()
            },
        )
        .await;

    assert!(!runtime.web_tools_enabled());
    assert_eq!(done.operation.state, OperationState::Ready);
    assert!(done.message.unwrap().contains("not applied"));
    assert!(!f.view().running.agent_web_tools);
    assert_eq!(f.view().restart_pending, [FeatureSection::PullRequests]);
}

#[tokio::test]
async fn keys_the_screen_did_not_edit_keep_the_files_own_values_under_a_drop_in() {
    // Given: the file says 600 and 120 for two PR settings, and a drop-in layer makes the
    // effective values 1800 and 900 (neither is on the screen's list, one is not shown at all).
    let text = "include = [\"config.d/*.toml\"]\nversion = 3\n[pull_requests]\nenabled = false\nbackoff_max_seconds = 600 # mine\nreview_max_age_seconds = 120\n";
    let mut f = Fixture::new(text, FakeCore::new());
    let drop_ins = f.dir.path().join("config.d");
    std::fs::create_dir_all(&drop_ins).unwrap();
    std::fs::write(
        drop_ins.join("10-pr.toml"),
        "version = 3\n[pull_requests]\nbackoff_max_seconds = 1800\nreview_max_age_seconds = 900\n",
    )
    .unwrap();
    let before = f.view();
    let mut changed = before.saved.pull_requests;
    changed.enabled = true;

    // When: only `enabled` is changed and saved.
    let done = f
        .save_features(
            "partial",
            before.revision,
            FeatureSettingsPatch {
                pull_requests: Some(changed),
                ..Default::default()
            },
        )
        .await;

    // Then: the file changed in that one value only.
    assert_eq!(
        done.operation.state,
        OperationState::Ready,
        "{:?}",
        done.message
    );
    assert_eq!(
        f.file(),
        text.replace("enabled = false", "enabled = true"),
        "{}",
        f.file()
    );
}

const WITH_PROVIDERS: &str = "version = 3\n# keep me\n[providers.\"claude-api\"]\ntype = \"anthropic\"\napi_key_env = \"KEY\"\nmodels = [\"claude-opus-4-7\", \"claude-haiku-4-5\"]\ndefault_model = \"claude-opus-4-7\"\n\n[providers.max]\ntype = \"anthropic-subscription\"\ncredential = { type = \"keyring\", service = \"evorch\", account = \"claude\" }\nmodels = [\"claude-opus-4-7\"]\ndefault_model = \"claude-opus-4-7\"\n";

fn idle_patch(patch: IdleCompactionPatch) -> FeatureSettingsPatch {
    FeatureSettingsPatch {
        idle_compaction: Some(patch),
        ..Default::default()
    }
}

#[tokio::test]
async fn idle_compaction_is_saved_in_the_file_and_followed_at_once() {
    // Given: a file with two providers and a running core that follows idle compaction.
    let core = FakeCore::new();
    let mut f = Fixture::new(WITH_PROVIDERS, core.clone());
    let before = f.view();
    assert_eq!(before.problem, None);
    assert!(!before.saved.idle_compaction.enabled);
    // The kind defaults the screen shows come from the core's one table.
    let default_of = |profile: &str| {
        before
            .idle_defaults
            .iter()
            .find(|entry| entry.profile == profile)
            .map(|entry| entry.default_minutes)
    };
    assert_eq!(default_of("claude-api"), Some(Some(4)));
    assert_eq!(default_of("max"), Some(Some(55)));

    // When: it is switched on with a threshold, a provider delay and one model row.
    let done = f
        .save_features(
            "idle-save",
            before.revision.clone(),
            idle_patch(IdleCompactionPatch {
                enabled: Some(true),
                threshold_percent: Some(30),
                delays: vec![
                    IdleDelayChange {
                        profile: "claude-api".into(),
                        model: None,
                        delay: IdleDelayChoice::Minutes(20),
                    },
                    IdleDelayChange {
                        profile: "claude-api".into(),
                        model: Some("claude-haiku-4-5".into()),
                        delay: IdleDelayChoice::Off,
                    },
                ],
            }),
        )
        .await;

    // Then: the file and the running core hold them, nothing waits for a restart, and the
    // rest of the file is as it was.
    assert_eq!(done.operation.state, OperationState::Ready);
    assert_eq!(done.message, None);
    let file = f.file();
    assert!(file.contains("# keep me"), "{file}");
    let loaded = config::Config::load_strict(&config::LoadOptions {
        user_config_dir: Some(f.dir.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let idle = loaded.compaction.idle.clone();
    assert!(idle.enabled);
    assert_eq!(idle.threshold_percent, 30);
    assert_eq!(
        idle.providers["claude-api"].delay,
        config::IdleDelay::Minutes(20)
    );
    assert_eq!(*core.idle.lock().unwrap(), idle);
    assert_eq!(core.idle_applied.lock().unwrap().len(), 1);
    let after = f.view();
    assert!(after.restart_pending.is_empty());
    assert_eq!(after.saved.idle_compaction, after.running.idle_compaction);
    assert!(after.saved.idle_compaction.enabled);
    assert_eq!(after.saved.idle_compaction.providers.len(), 1);
}

#[tokio::test]
async fn a_features_save_that_names_no_idle_section_does_not_touch_the_running_idle_settings() {
    // Given: a running core and a save of the web tools only.
    let core = FakeCore::new();
    let mut f = Fixture::new(WITH_PROVIDERS, core.clone());
    let revision = f.view().revision;

    // When: it is saved. Then: idle compaction is not applied.
    f.save_features(
        "web-only",
        revision,
        FeatureSettingsPatch {
            agent_web_tools: Some(false),
            ..Default::default()
        },
    )
    .await;
    assert!(core.idle_applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_idle_delay_for_a_profile_that_does_not_exist_is_refused() {
    // Given: a file with one provider.
    let core = FakeCore::new();
    let mut f = Fixture::new(WITH_PROVIDERS, core.clone());
    let revision = f.view().revision;

    // When: a delay is saved for a name no profile has.
    let refused = f
        .save_features(
            "ghost",
            revision,
            idle_patch(IdleCompactionPatch {
                delays: vec![IdleDelayChange {
                    profile: "ghost".into(),
                    model: None,
                    delay: IdleDelayChoice::Minutes(5),
                }],
                ..Default::default()
            }),
        )
        .await;

    // Then: it is refused, and neither the file nor the core changed.
    assert!(matches!(
        refused.operation.state,
        OperationState::Failed { .. }
    ));
    assert_eq!(f.file(), WITH_PROVIDERS);
    assert!(core.idle_applied.lock().unwrap().is_empty());
}

#[test]
fn an_idle_threshold_or_delay_out_of_range_does_not_validate() {
    // Given/When/Then: the protocol refuses what the file would refuse.
    for patch in [
        IdleCompactionPatch {
            threshold_percent: Some(71),
            ..Default::default()
        },
        IdleCompactionPatch {
            threshold_percent: Some(0),
            ..Default::default()
        },
        IdleCompactionPatch {
            delays: vec![IdleDelayChange {
                profile: "p".into(),
                model: None,
                delay: IdleDelayChoice::Minutes(1441),
            }],
            ..Default::default()
        },
    ] {
        assert!(idle_patch(patch).validate().is_err());
    }
    assert_eq!(
        (IDLE_DELAY_MINUTES.start(), IDLE_DELAY_MINUTES.end()),
        (
            &config::IDLE_DELAY_MIN_MINUTES,
            &config::IDLE_DELAY_MAX_MINUTES
        )
    );
    assert_eq!(
        (IDLE_THRESHOLD_PERCENT.start(), IDLE_THRESHOLD_PERCENT.end()),
        (
            &config::IDLE_THRESHOLD_PERCENT_MIN,
            &config::IDLE_THRESHOLD_PERCENT_MAX
        )
    );
}

#[tokio::test]
async fn the_agent_runtime_follows_a_saved_idle_compaction_at_once() {
    // Given: the real agent runtime behind the settings area, idle compaction off.
    let runtime = common::runtime();
    let mut f = Fixture::new(WITH_PROVIDERS, Arc::new(runtime.clone()));
    let before = f.view();
    assert!(!runtime.idle_compaction_settings().enabled);

    // When: it is switched on with a threshold and a provider delay.
    let done = f
        .save_features(
            "idle-runtime",
            before.revision.clone(),
            idle_patch(IdleCompactionPatch {
                enabled: Some(true),
                threshold_percent: Some(25),
                delays: vec![IdleDelayChange {
                    profile: "claude-api".into(),
                    model: None,
                    delay: IdleDelayChoice::Minutes(12),
                }],
            }),
        )
        .await;

    // Then: the runtime holds exactly what the file says, so the view shows nothing waiting.
    assert_eq!(done.operation.state, OperationState::Ready);
    let running = runtime.idle_compaction_settings();
    assert!(running.enabled);
    assert_eq!(running.threshold_percent, 25);
    assert_eq!(
        running.providers["claude-api"].delay,
        config::IdleDelay::Minutes(12)
    );
    let after = f.view();
    assert!(after.restart_pending.is_empty());
    assert_eq!(after.running.idle_compaction.threshold_percent, 25);
}

fn escalation(mode: Option<SandboxEscalationMode>, fallback: Option<bool>) -> FeatureSettingsPatch {
    FeatureSettingsPatch {
        sandbox_escalation: Some(SandboxEscalationPatch {
            mode,
            escalate_to_user_on_deny: fallback,
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn escalation_patches_only_the_named_key_and_applies_the_pair_once() {
    use SandboxEscalationMode::{Auto, Off, User, Yolo};
    use config::EscalationApproval;
    const BASE: &str = "version = 3\n\n[sandbox] # policy\ncpu_limit = 2\nweb_tools_enabled = true # web\n  escalation_approval   = 'user' # mode\n  escalate_to_user_on_deny = false # fallback\n\n[tools.run_js]\nenabled = true\n";
    let core = FakeCore::new();
    let mut f = Fixture::new(BASE, core.clone());
    let mut quote = f.view().revision;
    let mut expected = BASE.to_owned();
    let mut previous_spelling = "'user'".to_owned();
    let mut applications = vec![];
    for (mode, runtime, name) in [
        (Auto, EscalationApproval::Auto, "auto"),
        (Off, EscalationApproval::Off, "off"),
        (Yolo, EscalationApproval::Yolo, "yolo"),
        (User, EscalationApproval::User, "user"),
    ] {
        let done = f
            .save_features(name, quote, escalation(Some(mode), None))
            .await;
        assert_eq!(done.operation.state, OperationState::Ready);
        assert_eq!(done.message, None);
        let spelling = format!("\"{name}\"");
        expected = expected.replace(&previous_spelling, &spelling);
        assert_eq!(f.file(), expected);
        previous_spelling = spelling;
        // Write fallback once in Auto; mode-only patches must keep it even outside Auto.
        if mode == Auto {
            applications.push((runtime, false));
            let done = f
                .save_features("fallback", f.view().revision, escalation(None, Some(true)))
                .await;
            assert_eq!(done.operation.state, OperationState::Ready);
            expected = expected.replace("false # fallback", "true # fallback");
            assert_eq!(f.file(), expected);
        }
        applications.push((runtime, true));
        let view = f.view();
        assert_eq!(
            view.saved.sandbox_escalation,
            SandboxEscalationFeature {
                mode,
                escalate_to_user_on_deny: true
            }
        );
        assert_eq!(
            view.running.sandbox_escalation,
            view.saved.sandbox_escalation
        );
        assert!(view.restart_pending.is_empty());
        assert_eq!(*core.escalation_applied.lock().unwrap(), applications);
        quote = view.revision;
    }
    assert!(core.pr_applied.lock().unwrap().is_empty());
    assert!(core.web_tools.load(Ordering::SeqCst));
    assert_eq!(f.reloads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_competing_escalation_save_cannot_overwrite_the_published_choice() {
    use SandboxEscalationMode::{Off, Yolo};
    let core = FakeCore::new();
    let mut f = Fixture::new(START, core.clone());
    let revision = f.view().revision;
    for (id, client, mode) in [
        ("first", common::web(), Off),
        ("second", common::cli(), Yolo),
    ] {
        f.host
            .handle_command(
                Command::Settings(SettingsCommand::SaveFeatureSettings(SaveFeatureSettings {
                    operation_id: op(id),
                    expected_revision: revision.clone(),
                    changes: escalation(Some(mode), None),
                })),
                client,
            )
            .unwrap();
    }
    let first = f.settings.wait_operation(&op("first")).await.unwrap();
    let second = f.settings.wait_operation(&op("second")).await.unwrap();
    let stale = OperationState::Failed {
        code: ErrorCode::StaleRevision,
    };
    let winner = match (first.operation.state, second.operation.state) {
        (OperationState::Ready, state) if state == stale => Off,
        (state, OperationState::Ready) if state == stale => Yolo,
        other => panic!("expected one success and one stale save: {other:?}"),
    };
    let after = f.view();
    assert_eq!(after.saved.sandbox_escalation.mode, winner);
    assert_eq!(after.running.sandbox_escalation.mode, winner);
    assert_eq!(core.escalation_applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_drop_in_override_prevents_escalation_save_and_apply() {
    let core = FakeCore::new();
    let mut f = Fixture::new(&format!("{INCLUDE_ALL}{START}"), core.clone());
    let dir = f.dir.path().join("config.d");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("10-escalation.toml"),
        "version = 3\n[sandbox]\nescalation_approval = 'off'\n",
    )
    .unwrap();
    let done = f
        .save_features(
            "overridden-escalation",
            f.view().revision,
            escalation(Some(SandboxEscalationMode::Yolo), None),
        )
        .await;
    assert_eq!(
        done.operation.state,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest
        }
    );
    assert!(
        done.message
            .unwrap()
            .contains("sandbox.escalation_approval")
    );
    assert_eq!(f.file(), format!("{INCLUDE_ALL}{START}"));
    assert!(core.escalation_applied.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn escalation_write_failure_does_not_reach_the_running_core() {
    use std::os::unix::fs::PermissionsExt;
    let core = FakeCore::new();
    let mut f = Fixture::new(START, core.clone());
    let revision = f.view().revision;
    std::fs::set_permissions(f.dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let done = f
        .save_features(
            "failed-write",
            revision.clone(),
            escalation(Some(SandboxEscalationMode::Off), None),
        )
        .await;
    std::fs::set_permissions(f.dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        done.operation.state,
        OperationState::Failed {
            code: ErrorCode::StorageUnavailable
        }
    );
    assert_eq!(f.file(), START);
    assert_eq!(f.view().revision, revision);
    assert!(core.escalation_applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn escalation_apply_failure_keeps_the_file_but_reports_the_running_mode() {
    let core = FakeCore::new();
    core.refuse_escalation.store(true, Ordering::SeqCst);
    let mut f = Fixture::new(START, core.clone());
    let done = f
        .save_features(
            "not-applied",
            f.view().revision,
            escalation(Some(SandboxEscalationMode::Off), None),
        )
        .await;
    assert_eq!(done.operation.state, OperationState::Ready);
    assert!(done.message.unwrap().contains("Saved, but not applied"));
    let after = f.view();
    assert_eq!(
        after.saved.sandbox_escalation.mode,
        SandboxEscalationMode::Off
    );
    assert_eq!(
        after.running.sandbox_escalation.mode,
        SandboxEscalationMode::User
    );
    assert_eq!(after.restart_pending, [FeatureSection::SandboxEscalation]);
    assert!(core.escalation_applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stale_shield_quote_refreshes_saved_values_after_a_hand_edit_without_applying() {
    let core = FakeCore::new();
    let mut f = Fixture::new(START, core.clone());
    let quoted = f.view().revision;
    let external = START.replace("\"user\"", "\"off\"");
    std::fs::write(f.dir.path().join("config.toml"), &external).unwrap();
    let done = f
        .save_features(
            "hand-edit",
            quoted.clone(),
            escalation(Some(SandboxEscalationMode::Yolo), None),
        )
        .await;
    assert_eq!(
        done.operation.state,
        OperationState::Failed {
            code: ErrorCode::StaleRevision
        }
    );
    let reread = f.view();
    assert_ne!(reread.revision, quoted);
    assert_eq!(
        reread.saved.sandbox_escalation.mode,
        SandboxEscalationMode::Off
    );
    assert_eq!(
        reread.running.sandbox_escalation.mode,
        SandboxEscalationMode::User
    );
    assert_eq!(f.file(), external);
    assert!(core.escalation_applied.lock().unwrap().is_empty());
}

const LEARNING_ROUTE: &str = r#"
[providers.local]
type = "anthropic-subscription"
api_protocol = "anthropic-messages"
base_url = "http://127.0.0.1:1/v1"
credential = { type = "keyring", service = "evorch", account = "unused" }
models = ["test"]
default_model = "test"
[[routing.routes.worker]]
profile = "local"
[agents.worker.categories.quick]
models = [{route = "worker"}]
"#;

#[tokio::test]
async fn automatic_learning_is_reported_only_when_all_three_of_its_conditions_hold() {
    for collect in [false, true] {
        for boundaries in [false, true] {
            for route in [false, true] {
                let text = format!(
                    "version = 3\n[self_improvement]\nenabled = false\nmax_candidates = 50\ndaily_limit = 5\ncollect_lessons = {collect}\nauto_on_boundaries = {boundaries}\n{}",
                    if route { LEARNING_ROUTE } else { "" }
                );
                let f = Fixture::new(&text, FakeCore::new());
                let saved = f.view().saved.self_improvement;
                assert_eq!(
                    saved.boundary_learning,
                    collect && boundaries && route,
                    "collect_lessons={collect} auto_on_boundaries={boundaries} route={route}"
                );
                assert_eq!((saved.max_candidates, saved.daily_limit), (50, 5));
                assert!(!saved.enabled);
            }
        }
    }
}

#[tokio::test]
async fn turning_collection_on_changes_only_enabled_and_waits_for_a_restart() {
    const BASE: &str = "version = 3\n[self_improvement]\n# limits\nenabled = false\nmax_candidates = 40\ncollect_lessons = true\nauto_on_boundaries = true\n";
    let mut f = Fixture::new(BASE, FakeCore::new());
    let revision = f.view().revision;
    let done = f
        .save_features(
            "collect-on",
            revision,
            FeatureSettingsPatch {
                self_improvement: Some(true),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(done.operation.state, OperationState::Ready);
    assert_eq!(f.file(), BASE.replace("enabled = false", "enabled = true"));
    let view = f.view();
    assert!(view.saved.self_improvement.enabled);
    assert!(!view.running.self_improvement.enabled);
    assert_eq!(view.restart_pending, [FeatureSection::SelfImprovement]);
}

#[tokio::test]
async fn the_reporting_mode_is_not_written_from_a_connection_that_is_not_a_verified_local_person() {
    let mut f = Fixture::new(START, FakeCore::new());
    let revision = f.view().revision;
    let done = f
        .save_features(
            "report-off",
            revision,
            FeatureSettingsPatch {
                issue_reporting: Some(workbench_protocol::namespaces::improvement::submission::ReportingMode::Disabled),
                ..Default::default()
            },
        )
        .await;
    assert_ne!(done.operation.state, OperationState::Ready);
    assert_eq!(f.file(), START);
}

// Given: a running core that started with the default Thread cleanup
// When: only the closed-lane archive days are saved
// Then: only that key is written, the section waits for a restart, and the running value stays
#[tokio::test]
async fn a_closed_lane_archive_change_alone_is_saved_and_waits_for_a_restart() {
    let mut f = Fixture::new(START, FakeCore::new());
    let before = f.view();
    assert_eq!(
        before.running.thread_cleanup.closed_lane_archive_after_days,
        1
    );

    f.save_features(
        "closed-lane",
        before.revision,
        FeatureSettingsPatch {
            thread_cleanup: Some(ThreadCleanupFeature {
                closed_lane_archive_after_days: 0,
                ..cleanup(7)
            }),
            ..Default::default()
        },
    )
    .await;

    let file = f.file();
    assert!(
        file.contains("closed_lane_archive_after_days = 0"),
        "{file}"
    );
    assert!(!file.contains("auto_archive_after_days"), "{file}");
    let view = f.view();
    assert_eq!(view.restart_pending, [FeatureSection::ThreadCleanup]);
    assert_eq!(
        view.running.thread_cleanup.closed_lane_archive_after_days,
        1
    );
    assert_eq!(view.saved.thread_cleanup.closed_lane_archive_after_days, 0);
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|scope| (*scope).to_owned()).collect()
}

fn run_js_patch(enabled: Option<bool>, scopes: Option<Vec<String>>) -> FeatureSettingsPatch {
    FeatureSettingsPatch {
        run_js: Some(RunJsPatch { enabled, scopes }),
        ..Default::default()
    }
}

fn loaded(f: &Fixture) -> config::Config {
    config::Config::load_strict(&config::LoadOptions {
        user_config_dir: Some(f.dir.path().to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .unwrap()
}

// Given: a running core and a file without `[tools.run_js]`
// When: the switch and a list of scopes are saved
// Then: the file holds them, the core is told the switch and scopes only, and nothing waits
#[tokio::test]
async fn run_js_follows_a_save_at_once_with_the_switch_and_scopes_only() {
    let core = FakeCore::new();
    let mut f = Fixture::new("version = 3\n", core.clone());
    let before = f.view();
    assert!(!before.saved.run_js.enabled);
    let wanted = strings(&["worker:wide", "worker:focused", "reviewer:plan-review"]);

    let done = f
        .save_features(
            "run-js",
            before.revision,
            run_js_patch(Some(true), Some(wanted.clone())),
        )
        .await;

    assert_eq!(done.operation.state, OperationState::Ready);
    assert_eq!(done.message, None);
    let config = loaded(&f);
    assert!(config.tools.run_js.enabled);
    assert_eq!(config.tools.run_js.scopes, wanted);
    assert_eq!(
        *core.run_js_applied.lock().unwrap(),
        [(true, wanted.clone())]
    );
    let view = f.view();
    assert!(
        view.restart_pending.is_empty(),
        "{:?}",
        view.restart_pending
    );
    assert!(view.saved.run_js.enabled && view.running.run_js.enabled);
    assert_eq!(view.saved.run_js.scopes, Some(wanted));
    assert_eq!(view.running.run_js.scopes, None);
    assert_eq!(view.running.run_js.scopes_count, 3);
    assert!(view.run_js.available);
}

// Given: scopes the screen does not list (an internal category, a role without the capability)
// When: a save sends the list it rebuilt from them
// Then: they stay in the file
#[tokio::test]
async fn run_js_scopes_the_screen_does_not_list_stay_in_the_file() {
    let text = "version = 3\n[tools.run_js]\nenabled = true\nscopes = [\"worker:conversation\", \"orchestrator\", \"worker:wide\"]\n";
    let mut f = Fixture::new(text, FakeCore::new());
    let revision = f.view().revision;

    f.save_features(
        "keep",
        revision,
        run_js_patch(
            None,
            Some(strings(&[
                "worker:conversation",
                "orchestrator",
                "worker:focused",
            ])),
        ),
    )
    .await;

    assert_eq!(
        loaded(&f).tools.run_js.scopes,
        strings(&["worker:conversation", "orchestrator", "worker:focused"])
    );
}

// Given: a drop-in file that sets the scopes after the user file
// When: a save changes them
// Then: the save is refused and the file is as it was
#[tokio::test]
async fn run_js_scopes_another_layer_overrides_are_refused() {
    let text = format!("{INCLUDE_ALL}{START}");
    let core = FakeCore::new();
    let mut f = Fixture::new(&text, core.clone());
    let drop_ins = f.dir.path().join("config.d");
    std::fs::create_dir_all(&drop_ins).unwrap();
    std::fs::write(
        drop_ins.join("10-run-js.toml"),
        "version = 3\n[tools.run_js]\nscopes = ['orchestrator']\n",
    )
    .unwrap();
    let revision = f.view().revision;

    let done = f
        .save_features(
            "override",
            revision,
            run_js_patch(None, Some(strings(&["worker:wide"]))),
        )
        .await;

    assert!(
        matches!(done.operation.state, OperationState::Failed { .. }),
        "{done:?}"
    );
    assert!(done.message.unwrap().contains("would not take effect"));
    assert_eq!(f.file(), text);
    assert!(core.run_js_applied.lock().unwrap().is_empty());
}

// Given: a list of scopes over the wire bound in the file
// When: the view is read, Agent web tools are saved, and then only the switch is saved
// Then: the view counts the scopes without carrying them, the other sections stay usable, and the
//       list in the file is not rewritten
#[tokio::test]
async fn a_run_js_list_over_the_wire_bound_does_not_stop_the_features_screen() {
    let many = vec!["\"worker:wide\""; 1025].join(", ");
    let text = format!("version = 3\n[tools.run_js]\nscopes = [{many}]\n");
    let mut f = Fixture::new(&text, FakeCore::new());
    let view = f.view();
    assert_eq!(view.saved.run_js.scopes, None);
    assert_eq!(view.saved.run_js.scopes_count, 1025);
    assert!(view.restart_pending.is_empty());
    let reply = SettingsReply::FeatureSettings(Box::new(view.clone()));
    assert!(
        reply
            .validate(&workbench_protocol::handshake::WireLimits::default())
            .is_ok()
    );

    let done = f
        .save_features(
            "web",
            view.revision.clone(),
            FeatureSettingsPatch {
                agent_web_tools: Some(false),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(done.operation.state, OperationState::Ready);

    let revision = f.view().revision;
    let done = f
        .save_features("switch", revision, run_js_patch(Some(true), None))
        .await;
    assert_eq!(done.operation.state, OperationState::Ready);
    let file = f.file();
    assert!(
        file.contains("enabled = true"),
        "{}",
        &file[..80.min(file.len())]
    );
    assert_eq!(file.matches("\"worker:wide\"").count(), 1025);
}

// Given: a save of run_js that the file changes underneath before it is read back
// When: the save completes
// Then: the unverified value is not applied, the save says so, and the section waits for a restart
#[tokio::test]
async fn a_run_js_value_that_changed_between_the_write_and_the_read_back_is_not_applied() {
    let text = "version = 3\n[tools.run_js]\nenabled = true\nscopes = [\"worker\"]\n";
    let core = FakeCore::new();
    let mut f = Fixture::new(text, core.clone());
    let dir = f.dir.path().to_path_buf();
    f.settings.after_feature_write(Box::new(move || {
        let path = dir.join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, text.replace("enabled = false", "enabled = true")).unwrap();
    }));
    let revision = f.view().revision;

    let done = f
        .save_features("off", revision, run_js_patch(Some(false), None))
        .await;

    assert_eq!(done.operation.state, OperationState::Ready);
    let message = done.message.unwrap();
    assert!(
        message.contains("not applied") && message.contains("run_js"),
        "{message}"
    );
    assert!(core.run_js_applied.lock().unwrap().is_empty());
    let view = f.view();
    assert!(view.saved.run_js.enabled && view.running.run_js.enabled);
}
