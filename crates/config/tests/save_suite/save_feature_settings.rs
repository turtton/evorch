//! The Features sections are edited in place: only the keys of the edit change, and a
//! key that is absent and already effective at the wanted value is not created.

use std::num::NonZeroU32;
use std::path::PathBuf;

use config::{
    BrowserToolsConfig, Config, FeatureSettingsEdit, IdleCompactionEdit, IdleDelay, IdleDelayEdit,
    IssueSubmissionMode, LoadOptions, PullRequestsConfig, RunJsEdit, ThreadRetentionConfig,
    WebEdit, edit_feature_settings_text,
};

fn effective(text: &str) -> Config {
    Config::load_unresolved_with_file_text(
        &LoadOptions {
            user_config_dir: Some(PathBuf::from("/nonexistent/evorch-feature-edit")),
            read_env: false,
            ..Default::default()
        },
        &PathBuf::from("/nonexistent/evorch-feature-edit/config.toml"),
        text,
    )
    .unwrap()
}

fn full_edit() -> FeatureSettingsEdit {
    FeatureSettingsEdit {
        pull_requests: Some(PullRequestsConfig {
            enabled: true,
            auto_fix_enabled: false,
            pending_poll_seconds: 45,
            stable_poll_seconds: 600,
            fetch_timeout_seconds: 30,
            ..Default::default()
        }),
        web_tools_enabled: Some(false),
        browser: Some(BrowserToolsConfig {
            enabled: false,
            executable: Some(PathBuf::from("/opt/chromium")),
            max_pages: NonZeroU32::new(6).unwrap(),
            max_tabs: NonZeroU32::new(2).unwrap(),
            coordinate_actions: true,
        }),
        thread_retention: Some(ThreadRetentionConfig {
            auto_archive_after_days: 0,
            archived_delete_after_days: 30,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn all_four_sections_are_written_and_every_other_key_and_comment_stays() {
    // Given: a file with unrelated keys, comments and one of the keys to change.
    let text = "version = 3\n# keep me\n[core]\nidle_grace_secs = 7 # grace\n\n[sandbox]\n# web before\nweb_tools_enabled = true # web after\nescalation_approval = \"user\"\n\n[tools.run_js]\nenabled = true\n";
    let baseline = effective(text);

    // When: the four sections are edited.
    let edited = edit_feature_settings_text(text, &full_edit(), &baseline).unwrap();

    // Then: they are effective, and the neighbouring settings are untouched.
    let config = effective(&edited);
    assert_eq!(
        full_edit().differing(&config),
        Vec::<&str>::new(),
        "{edited}"
    );
    assert_eq!(config.core.idle_grace_secs, 7);
    assert!(config.tools.run_js.enabled);
    assert_eq!(
        config.sandbox.escalation_approval,
        baseline.sandbox.escalation_approval
    );
    assert!(edited.contains("# keep me\n"), "{edited}");
    assert!(edited.contains("idle_grace_secs = 7 # grace\n"), "{edited}");
    assert!(
        edited.contains("# web before\nweb_tools_enabled = false # web after\n"),
        "{edited}"
    );
    assert!(
        edited.contains("[tools.run_js]\nenabled = true"),
        "{edited}"
    );
}

#[test]
fn a_value_that_is_already_effective_and_absent_is_not_written() {
    // Given: an empty file and an edit that only changes the web tools and one PR key.
    let baseline = Config::default();
    let edit = FeatureSettingsEdit {
        pull_requests: Some(PullRequestsConfig {
            enabled: true,
            ..baseline.pull_requests
        }),
        web_tools_enabled: Some(true),
        browser: Some(baseline.tools.browser.clone()),
        thread_retention: Some(baseline.storage.thread_retention),
        ..Default::default()
    };

    // When: it is applied.
    let edited = edit_feature_settings_text("", &edit, &baseline).unwrap();

    // Then: only the changed key is created.
    assert!(
        edited.contains("[pull_requests]\nenabled = true"),
        "{edited}"
    );
    for untouched in ["sandbox", "tools", "storage", "poll"] {
        assert!(!edited.contains(untouched), "{untouched} in {edited}");
    }
}

#[test]
fn an_unset_executable_is_removed_and_the_other_browser_keys_stay() {
    // Given: a browser section with an executable and a comment.
    let text =
        "version = 3\n[tools.browser]\n# my chrome\nexecutable = \"/opt/chrome\"\nmax_tabs = 3\n";
    let baseline = effective(text);
    let edit = FeatureSettingsEdit {
        browser: Some(BrowserToolsConfig {
            executable: None,
            ..baseline.tools.browser.clone()
        }),
        ..Default::default()
    };

    // When: the executable is unset.
    let edited = edit_feature_settings_text(text, &edit, &baseline).unwrap();

    // Then: the key is gone and the rest of the section is as it was.
    assert!(!edited.contains("executable"), "{edited}");
    assert!(edited.contains("max_tabs = 3"), "{edited}");
    assert_eq!(effective(&edited).tools.browser.executable, None);
}

#[test]
fn a_text_that_is_not_toml_is_refused() {
    let error = edit_feature_settings_text("[pull_requests\n", &full_edit(), &Config::default())
        .unwrap_err();
    assert!(error.to_string().contains("TOML"), "{error}");
}

#[test]
fn a_key_another_layer_overrides_is_not_rewritten_when_it_is_not_edited() {
    // Given: config.toml says 600 for the backoff and the review window, while the effective
    // value (a drop-in layer's) is 1800 and 900, and the file keeps `executable` that a layer
    // above does not set.
    let text = "version = 3\n[pull_requests]\nenabled = false\nbackoff_max_seconds = 600 # mine\nreview_max_age_seconds = 120\n\n[tools.browser]\nexecutable = \"/usr/bin/chromium\"\n";
    let mut baseline = effective(text);
    baseline.pull_requests.backoff_max_seconds = 1800;
    baseline.pull_requests.review_max_age_seconds = 900;
    baseline.tools.browser.executable = None;

    // When: only `enabled` of PR view is changed (the other values are the effective ones)
    // and the browser section is saved with its effective values.
    let edit = FeatureSettingsEdit {
        pull_requests: Some(PullRequestsConfig {
            enabled: true,
            ..baseline.pull_requests
        }),
        browser: Some(baseline.tools.browser.clone()),
        ..Default::default()
    };
    let edited = edit_feature_settings_text(text, &edit, &baseline).unwrap();

    // Then: only `enabled` changed in the text; the overridden keys keep the file's own values.
    assert_eq!(
        edited,
        text.replace("enabled = false", "enabled = true"),
        "{edited}"
    );
}

#[test]
fn the_retention_key_the_screen_does_not_have_stays_as_the_file_has_it() {
    let text = "version = 3\n[storage.thread_retention]\nauto_archive_after_days = 7\ntool_body_delete_after_days = 3\narchived_temp_file_delete_after_days = 2\n";
    let baseline = effective(text);
    assert_eq!(
        baseline
            .storage
            .thread_retention
            .archived_temp_file_delete_after_days,
        2,
        "the screen's edit starts from the file's temporary file grace"
    );
    let edit = FeatureSettingsEdit {
        thread_retention: Some(ThreadRetentionConfig {
            auto_archive_after_days: 0,
            ..baseline.storage.thread_retention
        }),
        ..Default::default()
    };

    let edited = edit_feature_settings_text(text, &edit, &baseline).unwrap();

    assert_eq!(
        edited,
        text.replace("auto_archive_after_days = 7", "auto_archive_after_days = 0")
    );
    assert_eq!(edit.differing(&effective(&edited)), Vec::<&str>::new());
}

fn idle_edit(delays: Vec<IdleDelayEdit>) -> FeatureSettingsEdit {
    FeatureSettingsEdit {
        pull_requests: None,
        web_tools_enabled: None,
        browser: None,
        thread_retention: None,
        idle_compaction: Some(IdleCompactionEdit {
            enabled: None,
            threshold_percent: Some(55),
            delays,
        }),
        ..Default::default()
    }
}

fn delay(profile: &str, model: Option<&str>, delay: IdleDelay) -> IdleDelayEdit {
    IdleDelayEdit {
        profile: profile.to_owned(),
        model: model.map(str::to_owned),
        delay,
    }
}

const PROVIDERS: &str = "version = 3\n# keep me\n[providers.\"claude-api\"]\ntype = \"anthropic\"\nbase_url = \"https://api.anthropic.com\"\nmodels = [\"claude-opus-4-7\", \"claude-haiku-4-5\"]\n\n[providers.\"claude-api\".credential]\ntype = \"env\"\nvar = \"KEY\"\n";

#[test]
fn idle_compaction_rows_are_written_per_profile_and_model_and_nothing_else_changes() {
    // Given: a file with a provider and unrelated keys.
    let text = format!("{PROVIDERS}\n[sandbox]\nweb_tools_enabled = true # keep\n");
    let baseline = effective(&text);

    // When: the threshold, a provider delay and two model rows are saved.
    let edit = idle_edit(vec![
        delay("claude-api", None, IdleDelay::Minutes(30)),
        delay(
            "claude-api",
            Some("claude-opus-4-7"),
            IdleDelay::Minutes(55),
        ),
        delay("claude-api", Some("claude-haiku-4-5"), IdleDelay::Off),
    ]);
    let edited = edit_feature_settings_text(&text, &edit, &baseline).unwrap();

    // Then: they are effective, keyed by the profile name and the exact model id, and the
    // rest of the file, comments included, is as it was.
    let config = effective(&edited);
    let idle = &config.compaction.idle;
    assert_eq!(idle.threshold_percent, 55);
    assert!(!idle.enabled);
    let row = &idle.providers["claude-api"];
    assert_eq!(row.delay, IdleDelay::Minutes(30));
    assert_eq!(row.models["claude-opus-4-7"], IdleDelay::Minutes(55));
    assert_eq!(row.models["claude-haiku-4-5"], IdleDelay::Off);
    assert!(edited.contains("# keep me"), "{edited}");
    assert!(
        edited.contains("web_tools_enabled = true # keep"),
        "{edited}"
    );
    assert!(edited.contains("[providers.\"claude-api\"]"), "{edited}");
}

#[test]
fn putting_a_row_back_to_inherit_removes_it_and_the_tables_it_leaves_empty() {
    // Given: a file that holds a model delay and a provider delay.
    let text = format!(
        "{PROVIDERS}\n[compaction.idle.providers.\"claude-api\"]\ndelay = 30\n\n[compaction.idle.providers.\"claude-api\".models]\n\"claude-opus-4-7\" = 55\n"
    );
    let baseline = effective(&text);

    // When: both go back to inherit.
    let edit = idle_edit(vec![
        delay("claude-api", Some("claude-opus-4-7"), IdleDelay::Inherit),
        delay("claude-api", None, IdleDelay::Inherit),
    ]);
    let edited = edit_feature_settings_text(&text, &edit, &baseline).unwrap();

    // Then: the file names no delay and the tables are gone, the provider is untouched.
    let config = effective(&edited);
    assert!(config.compaction.idle.providers.is_empty(), "{edited}");
    assert!(!edited.contains("claude-opus-4-7\" ="), "{edited}");
    assert!(!edited.contains("compaction.idle.providers"), "{edited}");
    assert!(edited.contains("[providers.\"claude-api\"]"), "{edited}");
}

#[test]
fn an_inherit_row_that_is_already_effective_is_not_written() {
    // Given: a provider with no delay and an edit that keeps it inheriting.
    let baseline = effective(PROVIDERS);
    let mut edit = idle_edit(vec![delay("claude-api", None, IdleDelay::Inherit)]);
    edit.idle_compaction.as_mut().unwrap().threshold_percent = None;

    // When: it is applied. Then: the text is unchanged.
    let edited = edit_feature_settings_text(PROVIDERS, &edit, &baseline).unwrap();
    assert_eq!(edited, PROVIDERS);
}

#[test]
fn a_delay_out_of_range_is_refused_by_the_effective_load() {
    // Given: an edit that asks for more than a day.
    let baseline = effective(PROVIDERS);
    let edit = idle_edit(vec![delay("claude-api", None, IdleDelay::Minutes(1441))]);

    // When: it is applied and the result is loaded. Then: the load refuses it.
    let edited = edit_feature_settings_text(PROVIDERS, &edit, &baseline).unwrap();
    let loaded = Config::load_unresolved_with_file_text(
        &LoadOptions {
            user_config_dir: Some(PathBuf::from("/nonexistent/evorch-feature-edit")),
            read_env: false,
            ..Default::default()
        },
        &PathBuf::from("/nonexistent/evorch-feature-edit/config.toml"),
        &edited,
    );
    assert!(loaded.is_err());
}

#[test]
fn escalation_creates_only_nondefault_named_keys_in_an_absent_sandbox() {
    let text = "# Keep the rest of this document\nversion = 3\n";
    let baseline = effective(text);
    let default = FeatureSettingsEdit {
        escalation_approval: Some(config::EscalationApproval::Auto),
        escalate_to_user_on_deny: Some(false),
        ..Default::default()
    };
    assert_eq!(
        edit_feature_settings_text(text, &default, &baseline).unwrap(),
        text
    );

    let edit = FeatureSettingsEdit {
        escalate_to_user_on_deny: Some(true),
        ..default
    };
    let updated = edit_feature_settings_text(text, &edit, &baseline).unwrap();
    assert_eq!(
        updated,
        format!("{text}\n[sandbox]\nescalate_to_user_on_deny = true\n")
    );
    assert!(edit.differing(&effective(&updated)).is_empty());
}

#[test]
fn the_collection_switch_and_the_report_mode_write_only_their_own_key() {
    // Given: tables that hold other keys, comments and the learning switches.
    let text = "version = 3\n[self_improvement]\n# collect\nenabled = false # off\nmax_candidates = 50\ndaily_limit = 5\nauto_on_boundaries = true\n\n[issue_submission]\nrepository = \"owner/repo\"\nmode = \"disabled\" # no reports\n";
    let baseline = effective(text);
    let edit = FeatureSettingsEdit {
        self_improvement_enabled: Some(true),
        issue_submission_mode: Some(IssueSubmissionMode::Confirm),
        ..Default::default()
    };

    // When: both are switched on.
    let edited = edit_feature_settings_text(text, &edit, &baseline).unwrap();

    // Then: the two keys changed in place and nothing else did.
    let config = effective(&edited);
    assert!(config.self_improvement.enabled);
    assert_eq!(config.issue_submission.mode, IssueSubmissionMode::Confirm);
    assert_eq!(config.self_improvement.max_candidates, 50);
    assert_eq!(config.self_improvement.daily_limit, 5);
    assert!(config.self_improvement.auto_on_boundaries);
    assert!(
        edited.contains("# collect\nenabled = true # off\n"),
        "{edited}"
    );
    assert!(
        edited.contains("mode = \"confirm\" # no reports\n"),
        "{edited}"
    );
    assert!(edited.contains("auto_on_boundaries = true\n"), "{edited}");
    assert_eq!(edit.differing(&config), Vec::<&str>::new());
    assert_eq!(edit.differing(&baseline).len(), 2);
}

#[test]
fn a_collection_switch_or_mode_that_is_already_effective_is_not_written() {
    // Given: an empty file, whose effective mode is already Confirm.
    let baseline = Config::default();
    let edit = FeatureSettingsEdit {
        issue_submission_mode: Some(IssueSubmissionMode::Confirm),
        self_improvement_enabled: Some(baseline.self_improvement.enabled),
        ..Default::default()
    };

    // When / Then: the text is returned as it was.
    let edited = edit_feature_settings_text("version = 3\n", &edit, &baseline).unwrap();
    assert_eq!(edited, "version = 3\n");
}

#[test]
fn web_access_writes_only_the_named_keys_and_keeps_origins_and_comments() {
    // Given: a [web] section with a comment, an origin and a host list.
    let text = "version = 3\n[web]\n# my port\nport = 9000\nallowed_hosts = [\"a.test\"]\nallowed_origins = [\"https://x.test\"]\n";
    let baseline = effective(text);

    // When: enabled and the hosts are saved, the port is not named.
    let edit = FeatureSettingsEdit {
        web: Some(WebEdit {
            enabled: Some(true),
            port: None,
            allowed_hosts: Some(vec!["b.test".into(), "c.test".into()]),
        }),
        ..Default::default()
    };
    let edited = edit_feature_settings_text(text, &edit, &baseline).unwrap();

    // Then: the keys are written, the comment, the port and the origins stay.
    assert!(edited.contains("# my port"), "{edited}");
    let web = effective(&edited).web;
    assert!(web.enabled);
    assert_eq!(web.port, 9000);
    assert_eq!(web.allowed_hosts, ["b.test", "c.test"]);
    assert_eq!(web.allowed_origins, ["https://x.test"]);
    assert_eq!(
        edit.differing(&baseline),
        ["web.enabled", "web.allowed_hosts"]
    );
    assert!(edit.differing(&effective(&edited)).is_empty());
}

#[test]
fn web_access_that_is_already_effective_is_not_written() {
    // Given: an empty file; the edit names the effective values only.
    let baseline = Config::default();
    let edit = FeatureSettingsEdit {
        web: Some(WebEdit {
            enabled: Some(false),
            port: Some(baseline.web.port),
            allowed_hosts: Some(Vec::new()),
        }),
        ..Default::default()
    };
    // When / Then: nothing is created, and nothing differs.
    assert_eq!(
        edit_feature_settings_text("", &edit, &baseline).unwrap(),
        "version = 3\n"
    );
    assert!(edit.differing(&baseline).is_empty());
}

#[test]
fn a_closed_lane_archive_change_writes_only_its_own_key() {
    let text = "version = 3\n[storage.thread_retention]\nauto_archive_after_days = 7\n";
    let baseline = effective(text);
    assert_eq!(
        baseline
            .storage
            .thread_retention
            .closed_lane_archive_after_days,
        1
    );
    let edit = FeatureSettingsEdit {
        thread_retention: Some(ThreadRetentionConfig {
            closed_lane_archive_after_days: 0,
            ..baseline.storage.thread_retention
        }),
        ..Default::default()
    };

    let edited = edit_feature_settings_text(text, &edit, &baseline).unwrap();

    assert_eq!(
        edited,
        format!("{text}closed_lane_archive_after_days = 0\n")
    );
    assert_eq!(edit.differing(&effective(&edited)), Vec::<&str>::new());
}

fn scopes(list: &[&str]) -> Vec<String> {
    list.iter().map(|scope| (*scope).to_owned()).collect()
}

#[test]
fn run_js_enabled_alone_writes_only_the_switch_and_leaves_the_default_scopes_out() {
    let baseline = effective("");
    let edit = FeatureSettingsEdit {
        run_js: Some(RunJsEdit {
            enabled: Some(true),
            scopes: None,
        }),
        ..Default::default()
    };

    let edited = edit_feature_settings_text("", &edit, &baseline).unwrap();

    assert_eq!(edited, "version = 3\n\n[tools.run_js]\nenabled = true\n");
    assert!(edit.differing(&effective(&edited)).is_empty());
}

#[test]
fn run_js_scopes_keep_the_unlisted_entries_their_comments_and_the_other_keys() {
    // Given: scopes with an internal category, a comment and a role without the capability.
    let text = "version = 3\n[tools.run_js]\nenabled = true\nmax_tool_calls = 50\nscopes = [\n  \"worker:conversation\", # keep\n  \"worker:wide\",\n  \"orchestrator\",\n]\n";
    let baseline = effective(text);
    let wanted = scopes(&[
        "worker:conversation",
        "orchestrator",
        "worker:focused",
        "reviewer:plan-review",
    ]);
    let edit = FeatureSettingsEdit {
        run_js: Some(RunJsEdit {
            enabled: None,
            scopes: Some(wanted.clone()),
        }),
        ..Default::default()
    };

    // When: wide is dropped and two scopes are added.
    let edited = edit_feature_settings_text(text, &edit, &baseline).unwrap();

    // Then: the new list is effective; the comment and the other keys stay.
    let config = effective(&edited);
    assert!(edit.differing(&config).is_empty(), "{edited}");
    assert_eq!(config.tools.run_js.scopes, wanted);
    assert_eq!(config.tools.run_js.max_tool_calls, 50);
    assert!(config.tools.run_js.enabled);
    assert!(
        edited.contains("\"worker:conversation\", # keep"),
        "{edited}"
    );
}

#[test]
fn an_unknown_run_js_scope_is_refused_naming_the_key() {
    let baseline = effective("");
    let edit = FeatureSettingsEdit {
        run_js: Some(RunJsEdit {
            enabled: None,
            scopes: Some(scopes(&["worker:deep"])),
        }),
        ..Default::default()
    };

    let error = edit_feature_settings_text("", &edit, &baseline).unwrap_err();

    assert!(error.to_string().contains("tools.run_js.scopes"), "{error}");
}
