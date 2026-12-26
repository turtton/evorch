//! Model-entry `reasoning_replay` setting: parsing, strict validation, aggregation and saving.

use std::path::{Path, PathBuf};

use config::save::save_openai_compatible_provider_edit;
use config::types::provider::ModelEntryConfig;
use config::{
    Config, ConfigError, LoadOptions, OpenAiCompatibleProviderInput, ProviderCredentialInput,
    ProviderProfileConfig, ProviderTypeConfig, ReasoningReplay,
};

fn config_path(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir.join(".agents/evorch")).expect("config directory");
    dir.join(".agents/evorch/config.toml")
}

fn options(dir: &Path) -> LoadOptions {
    LoadOptions {
        user_config_dir: Some(dir.join(".agents/evorch")),
        read_env: false,
        ..LoadOptions::default()
    }
}

fn load_text(content: &str, strict: bool) -> Result<Config, ConfigError> {
    let tmp = tempfile::tempdir().expect("temporary directory");
    std::fs::write(config_path(tmp.path()), content).expect("write config");
    if strict {
        Config::load_strict(&options(tmp.path()))
    } else {
        Config::load(&options(tmp.path()))
    }
}

#[test]
fn model_entry_values_load_strictly_and_tolerantly() {
    for strict in [true, false] {
        // Given: inline-table and array-of-tables model entries carrying the setting
        let config = load_text(
            r#"
[providers.compat]
type = "openai-compatible"
base_url = "https://example.com/v1"
default_model = "deepseek-v4-pro"
models = [
  { id = "deepseek-v4-pro", enabled = true, reasoning_replay = "omit" },
  { id = "kimi-k3", enabled = true, reasoning_replay = "preserve" },
  "plain",
]
"#,
            strict,
        )
        .expect("reasoning_replay is a known model-entry field");

        // Then: each position keeps its own value
        let models = &config.providers["compat"].models;
        assert_eq!(models[0].reasoning_replay, Some(ReasoningReplay::Omit));
        assert_eq!(models[1].reasoning_replay, Some(ReasoningReplay::Preserve));
        assert_eq!(models[2].reasoning_replay, None);
    }
}

#[test]
fn invalid_values_and_profile_level_keys_are_rejected_with_their_paths() {
    let cases = [
        (
            "[providers.oa]\ntype = 'openai-compatible'\nbase_url = 'https://example.com/v1'\nmodels = [{ id = 'm', enabled = true, reasoning_replay = 'keep' }]\ndefault_model = 'm'\n",
            "providers.oa.models[0].reasoning_replay",
        ),
        (
            "[providers.oa]\ntype = 'openai-compatible'\nbase_url = 'https://example.com/v1'\nmodels = [{ id = 'm', enabled = true, reasoning_replay = true }]\ndefault_model = 'm'\n",
            "providers.oa.models[0].reasoning_replay",
        ),
        (
            "[providers.oa]\ntype = 'openai-compatible'\nbase_url = 'https://example.com/v1'\nreasoning_replay = 'omit'\nmodels = ['m']\ndefault_model = 'm'\n",
            "providers.oa.reasoning_replay",
        ),
    ];
    for (document, expected) in cases {
        // When: strict validation reads an invalid value or a profile-level key
        let error = load_text(document, true).expect_err("rejected");

        // Then: the error names the full config path
        assert!(
            matches!(&error, ConfigError::InvalidField { path, .. } if path == expected)
                || error.to_string().contains(expected),
            "{expected}: {error}"
        );
    }
}

#[test]
fn overrides_use_the_first_set_value_of_duplicate_entries() {
    // Given: duplicate entries where the first leaves the setting unset
    let profile: ProviderProfileConfig = toml::from_str(
        r#"
type = "openai-compatible"
base_url = "https://example.com/v1"
default_model = "a"
models = [
  { id = "a", enabled = true },
  { id = "a", enabled = true, reasoning_replay = "omit" },
  { id = "b", enabled = true, reasoning_replay = "preserve" },
  { id = "b", enabled = true, reasoning_replay = "omit" },
  "c",
]
"#,
    )
    .expect("profile parses");

    // When / Then: the first set value wins per ID, like `edit_tool_for`, and unset IDs are absent
    let overrides = profile.reasoning_replay_overrides();
    assert_eq!(overrides.get("a"), Some(&ReasoningReplay::Omit));
    assert_eq!(overrides.get("b"), Some(&ReasoningReplay::Preserve));
    assert_eq!(overrides.get("c"), None);
}

#[test]
fn model_entry_setting_is_saved_as_a_table_and_round_trips() {
    // Given: a model with only the setting, and a plain one
    let tmp = tempfile::tempdir().expect("temporary directory");
    let path = config_path(tmp.path());
    let input = OpenAiCompatibleProviderInput {
        name: "compat".into(),
        provider_type: ProviderTypeConfig::OpenAiCompatible,
        base_url: "https://example.com/v1".into(),
        credential: ProviderCredentialInput::Env {
            var: "API_KEY".into(),
        },
        models: vec![
            ModelEntryConfig {
                reasoning_replay: Some(ReasoningReplay::Preserve),
                ..ModelEntryConfig::enabled("deepseek-v4-pro")
            },
            ModelEntryConfig::enabled("plain"),
        ],
        excluded_models: vec![],
        default_model: "plain".into(),
    };

    // When: saving
    save_openai_compatible_provider_edit(&path, &input, None).expect("save");

    // Then: the setting forces the table form, the plain one stays a string, and it reloads equal
    let text = std::fs::read_to_string(&path).expect("read config");
    assert!(
        text.contains(
            r#"{ id = "deepseek-v4-pro", enabled = true, reasoning_replay = "preserve" }"#
        ),
        "{text}"
    );
    assert!(text.contains(r#""plain""#), "{text}");
    let config = Config::load_strict(&options(tmp.path())).expect("saved config loads");
    assert_eq!(config.providers["compat"].models, input.models);
}
