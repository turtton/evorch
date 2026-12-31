//! Model-entry `image_input` setting: parsing, strict validation and saving.

use std::path::{Path, PathBuf};

use config::save::save_openai_compatible_provider_edit;
use config::types::provider::ModelEntryConfig;
use config::{
    Config, ConfigError, LoadOptions, OpenAiCompatibleProviderInput, ProviderCredentialInput,
    ProviderTypeConfig, ReasoningReplay,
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

fn provider_with(image_input: &str) -> String {
    format!(
        "[providers.oa]\ntype = 'openai-compatible'\nbase_url = 'https://example.com/v1'\n\
         default_model = 'm'\n\
         models = [{{ id = 'm', enabled = true, image_input = {image_input} }}, 'plain']\n"
    )
}

#[test]
fn booleans_load_and_an_unwritten_setting_stays_unset() {
    for strict in [true, false] {
        for value in [true, false] {
            let config = load_text(&provider_with(&value.to_string()), strict)
                .expect("image_input is a known model-entry field");

            let models = &config.providers["oa"].models;
            assert_eq!(models[0].image_input, Some(value));
            assert_eq!(models[1].image_input, None);
        }
    }
}

#[test]
fn values_other_than_a_boolean_are_rejected_with_their_path() {
    for value in ["'true'", "1"] {
        let error = load_text(&provider_with(value), true).expect_err("rejected");

        assert!(
            matches!(
                &error,
                ConfigError::InvalidField { path, .. }
                    if path == "providers.oa.models[0].image_input"
            ),
            "{value}: {error}"
        );
    }
}

#[test]
fn the_setting_is_saved_only_when_set_and_round_trips() {
    // Given: each value, an unset entry in table form and a plain one
    let tmp = tempfile::tempdir().expect("temporary directory");
    let path = config_path(tmp.path());
    let with = |id: &str, image_input| ModelEntryConfig {
        image_input,
        ..ModelEntryConfig::enabled(id)
    };
    let input = OpenAiCompatibleProviderInput {
        name: "compat".into(),
        provider_type: ProviderTypeConfig::OpenAiCompatible,
        base_url: "https://example.com/v1".into(),
        credential: ProviderCredentialInput::Env {
            var: "API_KEY".into(),
        },
        models: vec![
            with("yes", Some(true)),
            with("no", Some(false)),
            ModelEntryConfig {
                reasoning_replay: Some(ReasoningReplay::Omit),
                ..ModelEntryConfig::enabled("other-setting")
            },
            ModelEntryConfig::enabled("plain"),
        ],
        excluded_models: vec![],
        default_model: "plain".into(),
    };

    // When: saving
    save_openai_compatible_provider_edit(&path, &input, None).expect("save");

    // Then: only the set values are written, the plain entry stays a string, and it reloads equal
    let text = std::fs::read_to_string(&path).expect("read config");
    for written in [
        r#"{ id = "yes", enabled = true, image_input = true }"#,
        r#"{ id = "no", enabled = true, image_input = false }"#,
        r#"{ id = "other-setting", enabled = true, reasoning_replay = "omit" }"#,
        r#""plain""#,
    ] {
        assert!(text.contains(written), "{written}: {text}");
    }
    assert_eq!(text.matches("image_input").count(), 2, "{text}");
    let config = Config::load_strict(&options(tmp.path())).expect("saved config loads");
    assert_eq!(config.providers["compat"].models, input.models);
}
