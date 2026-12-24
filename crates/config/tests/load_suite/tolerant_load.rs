use config::{Config, ConfigError, LoadOptions};

fn load(content: &str, strict: bool) -> Result<Config, ConfigError> {
    let directory = tempfile::tempdir().expect("temporary directory");
    std::fs::create_dir_all(directory.path().join(".agents/evorch")).expect("config directory");
    std::fs::write(directory.path().join(".agents/evorch/config.toml"), content)
        .expect("write config");
    let options = LoadOptions {
        user_config_dir: Some(directory.path().join(".agents/evorch")),
        read_env: false,
        ..Default::default()
    };
    if strict {
        Config::load_strict(&options)
    } else {
        Config::load(&options)
    }
}

#[test]
fn diagnostic_persistence_is_strictly_validated_and_defaults_to_warnings() {
    use config::DiagnosticPersistence;
    assert_eq!(
        load("", true).unwrap().diagnostics.persistence,
        DiagnosticPersistence::Warnings
    );
    for (value, expected) in [
        ("off", DiagnosticPersistence::Off),
        ("warnings", DiagnosticPersistence::Warnings),
        ("all", DiagnosticPersistence::All),
    ] {
        let document = format!("[diagnostics]\npersistence = '{value}'\n");
        assert_eq!(
            load(&document, true).unwrap().diagnostics.persistence,
            expected
        );
        assert_eq!(
            load(&document, false).unwrap().diagnostics.persistence,
            expected
        );
    }
    assert!(load("[diagnostics]\npersistence = 'warnngs'\n", true).is_err());
    assert!(load("[diagnostics]\npersistence = 'warnngs'\n", false).is_err());
}

#[test]
fn unknown_fields_do_not_discard_valid_provider_and_routing() {
    let document = r#"
version = 3
[providers.primary]
type = "openai-compatible"
base_url = "https://example.com/v1"
credential = { type = "env", var = "EXAMPLE_API_KEY", obsolete = true }
models = [{ id = "model-a", enabled = true, old_property = "ignored" }]
default_model = "model-a"
timeout = 30
[agents.roles.librarian]
models = [{ route = "retired" }]
[agents.roles.web_researcher]
models = [{ route = "research" }]
[agents.worker]
models = [{ route = "worker-model" }]
old_property = true
[agents.worker.categories.qucik]
models = [{ route = "ignored" }]
[[routing.routes.worker-model]]
profile = "primary"
model = "model-a"
weight = 2
[diagnostics]
log_level = "debug"
obsolete = "ignored"
"#;

    let config = load(document, false).expect("unknown fields should not abort loading");
    assert!(config.providers.contains_key("primary"));
    assert_eq!(config.providers["primary"].default_model, "model-a");
    assert_eq!(config.routing.routes["worker-model"][0].profile, "primary");
    assert_eq!(config.agents.worker.head_route(), Some("worker-model"));
    assert_eq!(
        config.agents.roles.web_researcher.head_route(),
        Some("research")
    );
    assert!(load(document, true).is_err());
}

#[test]
fn self_improvement_unknown_keys_are_pruned_like_metrics_and_compaction() {
    // Given: ordinary sections contain both supported fields and obsolete keys.
    let document = r#"
[metrics]
retention_days = 7
obsolete = true
[compaction]
keep_recent_tokens = 1234
obsolete = true
[self_improvement]
enabled = true
daily_limit = 8
obsolete = true
"#;

    // When: loading with the same tolerant policy used for existing sections.
    let config = load(document, false).expect("unknown keys are ignored");

    // Then: pruning preserves the supported values in every section.
    assert_eq!(config.metrics.retention_days, 7);
    assert_eq!(config.compaction.keep_recent_tokens, 1234);
    assert!(config.self_improvement.enabled);
    assert_eq!(config.self_improvement.daily_limit, 8);
    let disabled = load("[self_improvement]\nenabld = true\n", false).expect("typo ignored");
    assert!(!disabled.self_improvement.enabled);
}

#[test]
fn known_field_with_wrong_type_still_fails() {
    let error = load("[budget]\nmax_tool_calls = 'many'\n", false).unwrap_err();
    assert!(error.to_string().contains("max_tool_calls"));
}

#[test]
fn plaintext_credential_still_fails() {
    let error = load("[providers.primary]\napi_key = 'secret'\n", false).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidField { path, .. } if path == "providers.primary.api_key")
    );
}

#[test]
fn tolerant_category_pruning_preserves_internal_worker_bindings() {
    let document = r#"
[agents.worker.categories.quick]
models = [{ route = "quick-model" }]
[agents.worker.categories.lesson]
models = [{ route = "lesson-model" }]
[agents.worker.categories.lesson_review]
models = [{ route = "wrong-role-model" }]
[agents.worker.categories.unknown]
models = [{ route = "unknown-model" }]
"#;

    let config = load(document, false).expect("invalid categories are ignored");

    assert_eq!(config.agents.worker.categories.len(), 2);
    assert_eq!(
        config
            .agents
            .binding_for("worker", Some("quick"))
            .unwrap()
            .head_route(),
        "quick-model"
    );
    assert_eq!(
        config
            .agents
            .binding_for("worker", Some("lesson"))
            .unwrap()
            .head_route(),
        "lesson-model"
    );
    assert!(
        !config
            .agents
            .worker
            .categories
            .contains_key("lesson_review")
    );
    assert!(!config.agents.worker.categories.contains_key("unknown"));
}

#[test]
fn tolerant_category_pruning_preserves_reviewer_bindings_and_known_fields() {
    let document = r#"
[agents.reviewer]
models = [{ route = "review-base" }]
[agents.reviewer.categories.plan-review]
models = [{ route = "plan-model" }]
unknown = "ignored"
[agents.reviewer.categories.plan-review.generation]
max_tokens = 1024
seed = 42
[agents.reviewer.categories.tool-execution]
preset = "tool-preset"
[agents.reviewer.categories.lesson_review]
models = [{ route = "lesson-model" }]
[agents.reviewer.categories.quick]
models = [{ route = "wrong-role" }]
[agents.reviewer.categories.unknown]
models = [{ route = "unknown-model" }]
"#;
    let config = load(document, false).expect("invalid category fields are ignored");
    assert_eq!(config.agents.reviewer.categories.len(), 3);
    let plan = config
        .agents
        .binding_for("reviewer", Some("plan-review"))
        .unwrap();
    assert_eq!(plan.head_route(), "plan-model");
    assert_eq!(plan.generation.max_tokens, Some(1024));
    let tool = config
        .agents
        .binding_for("reviewer", Some("tool-execution"))
        .unwrap();
    assert_eq!(tool.head_route(), "review-base");
    assert_eq!(tool.preset.as_deref(), Some("tool-preset"));
    assert_eq!(
        config.agents.reviewer.categories["lesson_review"].head_route(),
        Some("lesson-model")
    );
    assert!(!config.agents.reviewer.categories.contains_key("quick"));
    assert!(!config.agents.reviewer.categories.contains_key("unknown"));
}

// Given: a provider with `supports_fast` (a key an older document does not have)
// When: loaded strictly and tolerantly
// Then: both read it, and a document without it reads as off
#[test]
fn supports_fast_is_a_known_provider_key() {
    let with = "[providers.local]\ntype = \"openai-compatible\"\nsupports_fast = true\n";
    for strict in [true, false] {
        assert!(
            load(with, strict).unwrap().providers["local"].supports_fast,
            "strict={strict}"
        );
        let without = "[providers.local]\ntype = \"openai-compatible\"\n";
        assert!(
            !load(without, strict).unwrap().providers["local"].supports_fast,
            "strict={strict}"
        );
    }
}
