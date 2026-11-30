use config::{CodexProviderInput, Config, CredentialRefConfig, LoadOptions, ProviderTypeConfig};

fn codex(name: &str) -> CodexProviderInput {
    CodexProviderInput {
        name: name.into(),
        account: name.into(),
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        models: vec![config::ModelEntryConfig::enabled("gpt-5-codex")],
        default_model: "gpt-5-codex".into(),
    }
}

fn load(dir: &std::path::Path) -> Config {
    Config::load(&LoadOptions {
        user_config_dir: Some(dir.join(".agents/evorch")),
        read_env: false,
        ..LoadOptions::default()
    })
    .unwrap()
}

fn openai(name: &str) -> config::OpenAiCompatibleProviderInput {
    config::OpenAiCompatibleProviderInput {
        name: name.into(),
        provider_type: config::ProviderTypeConfig::OpenAiCompatible,
        base_url: "https://example.com/v1".into(),
        credential: config::ProviderCredentialInput::Env {
            var: "API_KEY".into(),
        },
        models: vec![config::types::provider::ModelEntryConfig::enabled("model")],
        excluded_models: vec![],
        default_model: "model".into(),
    }
}

#[test]
fn save_codex_provider_round_trips() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    // When
    config::save_codex_provider(
        &tmp.path().join(".agents/evorch/config.toml"),
        &codex("work"),
    )
    .unwrap();
    // Then
    let cfg = load(tmp.path());
    let profile = &cfg.providers["work"];
    assert_eq!(profile.provider_type, ProviderTypeConfig::OpenAiCodex);
    assert_eq!(
        profile.api_protocol,
        config::ApiProtocolConfig::OpenAiCodexResponses
    );
    assert_eq!(
        profile.credential,
        CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "work".into()
        }
    );
    assert_eq!(profile.default_model, "gpt-5-codex");
    assert_eq!(profile.models, ["gpt-5-codex"]);
}

#[test]
fn three_profiles_of_mixed_types_coexist() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    for name in ["local", "remote"] {
        config::save_openai_compatible_provider(&path, &openai(name)).unwrap();
    }
    // When
    config::save_codex_provider(&path, &codex("work")).unwrap();
    // Then
    assert_eq!(
        load(tmp.path())
            .providers
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["local", "remote", "work"]
    );
}

#[test]
fn delete_provider_removes_only_target() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    config::save_openai_compatible_provider(&path, &openai("local")).unwrap();
    config::save_codex_provider(&path, &codex("work")).unwrap();
    // When
    config::delete_provider(&path, "work").unwrap();
    // Then
    assert_eq!(
        load(tmp.path())
            .providers
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["local"]
    );
}

#[test]
fn switching_credential_modes_drops_stale_env_key_on_save() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    config::save_openai_compatible_provider(&path, &openai("work")).unwrap();
    // When
    config::save_codex_provider(&path, &codex("work")).unwrap();
    // Then
    let doc: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(doc["providers"]["work"].get("api_key_env").is_none());
    assert_eq!(
        doc["providers"]["work"]["base_url"].as_str(),
        Some("https://chatgpt.com/backend-api/codex")
    );
    assert_eq!(
        load(tmp.path()).providers["work"].provider_type,
        ProviderTypeConfig::OpenAiCodex
    );
}

#[test]
fn codex_model_override_preserves_other_model_fields() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    let mut input = codex("work");
    let model = &mut input.models[0];
    model.context_window = Some(272_000);
    model.metadata_source = Some(config::MetadataSource::ModelsDev);
    model.metadata_ref = Some("openai/gpt-5-codex".into());
    model.input_price = Some(1.25);
    model.effort_levels = Some(vec!["low".into(), "high".into()]);
    let expected = model.clone();
    config::save_codex_provider(&path, &input).unwrap();
    let saved = &load(tmp.path()).providers["work"].models[0];
    assert_eq!(saved, &expected);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("context_window = 272000"));

    // Clearing only the override keeps the remaining model metadata intact.
    input.models[0].context_window = None;
    config::save_codex_provider(&path, &input).unwrap();
    assert_eq!(
        load(tmp.path()).providers["work"].models[0],
        input.models[0]
    );
    assert!(
        !std::fs::read_to_string(path)
            .unwrap()
            .contains("context_window")
    );
}
