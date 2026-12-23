use config::Config;

#[test]
fn defaults_when_budget_is_missing() {
    // Given: a config without a budget table.
    let document = "version = 3";
    // When: parsed and serialized through the public configuration type.
    let config: Config = toml::from_str(document).unwrap();
    let value = serde_json::to_value(config).unwrap();
    // Then: existing defaults and the repeat limit are present.
    assert_eq!(
        value["budget"],
        serde_json::json!({
            "max_tool_calls": 1000, "max_no_progress_rounds": 100,
            "max_file_rereads": 20, "max_identical_tool_call_repeats": 10
        })
    );
}

#[test]
fn defaults_merge_when_budget_is_partial() {
    // Given: one overridden budget.
    let document = "[budget]\nmax_tool_calls = 17";
    // When: parsed as the root config.
    let config: Config = toml::from_str(document).unwrap();
    let value = serde_json::to_value(config).unwrap();
    // Then: omitted settings retain their defaults.
    assert_eq!(
        value["budget"],
        serde_json::json!({
            "max_tool_calls": 17, "max_no_progress_rounds": 100,
            "max_file_rereads": 20, "max_identical_tool_call_repeats": 10
        })
    );
}

#[test]
fn rejects_unknown_budget_key() {
    // Given: a misspelled key in the budget table.
    let document = "[budget]\nmax_identical_tool_call_repeat = 2";
    // When: parsed as the root config.
    let error = toml::from_str::<Config>(document).unwrap_err();
    // Then: rejection identifies the nested key, not the budget section.
    assert!(
        error
            .to_string()
            .contains("unknown field `max_identical_tool_call_repeat`")
    );
}

#[test]
fn parses_identical_repeat_limit() {
    // Given: an explicit repeat threshold.
    let document = "[budget]\nmax_identical_tool_call_repeats = 2";
    // When: parsed as the root config.
    let config: Config = toml::from_str(document).unwrap();
    // Then: the configured value survives parsing.
    assert_eq!(
        serde_json::to_value(config).unwrap()["budget"]["max_identical_tool_call_repeats"],
        2
    );
}

#[test]
fn loads_budget_from_config_file() {
    // Given: an isolated config file with budget overrides.
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join(".agents/evorch")).unwrap();
    std::fs::write(
        project.path().join(".agents/evorch/config.toml"),
        "version = 3\n[budget]\nmax_tool_calls = 37\nmax_identical_tool_call_repeats = 2",
    )
    .unwrap();
    // When: the real layered loader applies strict validation and defaults.
    let config = Config::load(&config::LoadOptions {
        user_config_dir: Some(project.path().join(".agents/evorch")),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    // Then: both overrides and omitted defaults survive the loading path.
    assert_eq!(
        config.budget,
        config::BudgetConfig {
            max_tool_calls: 37,
            max_identical_tool_call_repeats: 2,
            ..Default::default()
        }
    );
}

#[test]
fn loads_explicit_cumulative_token_and_elapsed_limits() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(project.path().join(".agents/evorch")).unwrap();
    std::fs::write(project.path().join(".agents/evorch/config.toml"),
        "version = 3\n[budget]\nmax_tokens = 7654321\nmax_elapsed_secs = 1234\n[compaction]\nsummary_idle_timeout_secs = 45\nsummary_timeout_secs = 180\nfailure_cooldown_turns = 6").unwrap();
    let config = Config::load(&config::LoadOptions {
        user_config_dir: Some(project.path().join(".agents/evorch")),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(config.budget.max_tokens, Some(7_654_321));
    assert_eq!(config.budget.max_elapsed_secs, Some(1234));
    assert_eq!(config.compaction.summary_idle_timeout_secs, 45);
    assert_eq!(config.compaction.summary_timeout_secs, 180);
    assert_eq!(config.compaction.failure_cooldown_turns, 6);
}

#[test]
fn elapsed_limit_is_unset_unless_configured() {
    // Given: layered configs with no key, an explicit 7200 and an explicit 0.
    let load = |budget: &str| {
        let project = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(project.path().join(".agents/evorch")).unwrap();
        std::fs::write(
            project.path().join(".agents/evorch/config.toml"),
            format!("version = 3\n{budget}"),
        )
        .unwrap();
        Config::load(&config::LoadOptions {
            user_config_dir: Some(project.path().join(".agents/evorch")),
            read_env: false,
            ..Default::default()
        })
        .unwrap()
    };
    // Then: only an explicit key yields a cap, including values equal to the old default or zero.
    assert_eq!(load("").budget.max_elapsed_secs, None);
    assert_eq!(
        load("[budget]\nmax_elapsed_secs = 7200")
            .budget
            .max_elapsed_secs,
        Some(7_200)
    );
    assert_eq!(
        load("[budget]\nmax_elapsed_secs = 0")
            .budget
            .max_elapsed_secs,
        Some(0)
    );
    // And: the default config omits the key but keeps the evaluation budget's deadline.
    let value = serde_json::to_value(Config::default()).unwrap();
    assert!(value["budget"].get("max_elapsed_secs").is_none());
    assert_eq!(value["eval"]["budget"]["max_elapsed_secs"], 3_600);
}
