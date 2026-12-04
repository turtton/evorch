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

const IDLE_OVERRIDE: &str = "\n[compaction.idle.providers.work]\ndelay = 7\n\n[compaction.idle.providers.work.models]\n\"gpt-5-codex\" = \"off\"\n";

fn with_idle_override(tmp: &tempfile::TempDir) -> std::path::PathBuf {
    std::fs::create_dir_all(tmp.path().join(".agents/evorch")).expect("config directory");
    let path = tmp.path().join(".agents/evorch/config.toml");
    config::save_codex_provider(&path, &codex("work")).unwrap();
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(IDLE_OVERRIDE);
    std::fs::write(&path, text).unwrap();
    // The strict validation accepts it while the profile exists.
    assert!(
        load(tmp.path())
            .compaction
            .idle
            .providers
            .contains_key("work")
    );
    path
}

#[test]
fn renaming_a_provider_moves_its_idle_compaction_override() {
    // Given: a provider with an idle-compaction override
    let tmp = tempfile::tempdir().unwrap();
    let path = with_idle_override(&tmp);
    // When: it is renamed through the edit path
    config::save_codex_provider_edit(&path, &codex("renamed"), Some("work")).unwrap();
    // Then: the override follows the new name and nothing stays under the old one
    let loaded = load(tmp.path());
    let providers = &loaded.compaction.idle.providers;
    assert!(!providers.contains_key("work"));
    let moved = &providers["renamed"];
    assert_eq!(moved.delay, config::IdleDelay::Minutes(7));
    assert_eq!(moved.models["gpt-5-codex"], config::IdleDelay::Off);
}

#[test]
fn deleting_a_provider_drops_its_override_so_a_new_one_does_not_inherit_it() {
    // Given
    let tmp = tempfile::tempdir().unwrap();
    let path = with_idle_override(&tmp);
    config::save_openai_compatible_provider(&path, &openai("local")).unwrap();
    // When: deleted, then another provider takes the name
    config::delete_provider(&path, "work").unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("compaction.idle.providers.work"));
    config::save_codex_provider(&path, &codex("work")).unwrap();
    // Then: the new provider starts without the old override; the file still loads strictly
    let loaded = load(tmp.path());
    assert!(!loaded.compaction.idle.providers.contains_key("work"));
    assert!(loaded.providers.contains_key("local"));
}

/// A user file with provider `work`, and a drop-in that defines its idle-compaction
/// override: the layer the save cannot move.
fn work_with_a_dropin_override(
    tmp: &tempfile::TempDir,
) -> (config::LoadOptions, std::path::PathBuf) {
    let dir = tmp.path().join(".agents/evorch");
    std::fs::create_dir_all(dir.join("config.d")).expect("config directory");
    let path = dir.join("config.toml");
    config::save_codex_provider(&path, &codex("work")).unwrap();
    let saved = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, format!("include = [\"config.d/*.toml\"]\n{saved}")).unwrap();
    std::fs::write(
        dir.join("config.d/idle.toml"),
        "[compaction.idle.providers.work]\ndelay = 7\n",
    )
    .unwrap();
    let options = config::LoadOptions {
        user_config_dir: Some(dir),
        read_env: false,
        ..config::LoadOptions::default()
    };
    assert!(
        Config::load_strict(&options)
            .unwrap()
            .compaction
            .idle
            .providers
            .contains_key("work")
    );
    (options, path)
}

#[test]
fn a_rename_or_delete_that_strands_an_override_in_another_layer_is_refused() {
    // Given: provider `work` whose idle override lives in a drop-in
    let tmp = tempfile::tempdir().unwrap();
    let (options, path) = work_with_a_dropin_override(&tmp);
    let before = std::fs::read(&path).unwrap();
    let context = config::LayeredSaveContext::new(&options);

    // When: it is renamed, then deleted
    let renamed = context
        .save_codex_provider_edit(
            &path,
            &codex("renamed"),
            Some("work"),
            config::CodexModelIntent::ExplicitModels,
        )
        .unwrap_err();
    let deleted = context.delete_provider(&path, "work").unwrap_err();

    // Then: both name the key to remove and leave the file untouched
    for error in [renamed, deleted] {
        assert!(
            error.to_string().contains("compaction.idle.providers.work"),
            "{error}"
        );
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn removing_the_override_first_lets_the_rename_through() {
    // Given: the same layout, with the drop-in override removed
    let tmp = tempfile::tempdir().unwrap();
    let (options, path) = work_with_a_dropin_override(&tmp);
    std::fs::remove_file(tmp.path().join(".agents/evorch/config.d/idle.toml")).unwrap();

    // When: the provider is renamed
    config::LayeredSaveContext::new(&options)
        .save_codex_provider_edit(
            &path,
            &codex("renamed"),
            Some("work"),
            config::CodexModelIntent::ExplicitModels,
        )
        .unwrap();

    // Then: it is saved
    assert!(
        Config::load_strict(&options)
            .unwrap()
            .providers
            .contains_key("renamed")
    );
}
