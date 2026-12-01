use config::{
    AgentsConfig, CategoryBindingConfig, Config, GenerationOverridesConfig, LoadOptions,
    RoleBindingConfig, WorkerBindingConfig, save_agent_bindings,
};

fn load(directory: &std::path::Path) -> Config {
    Config::load(&LoadOptions {
        // The saved file is read as the user layer; projects may only select a role profile.
        user_config_dir: Some(directory.join(".agents/evorch")),
        read_env: false,
        ..LoadOptions::default()
    })
    .expect("保存結果を読み込める")
}

#[test]
fn save_role_binding_roundtrips_models_and_category_overrides() {
    // Given: worker role と quick category に異なる binding を設定する
    let directory = tempfile::tempdir().expect("temporary directory");
    std::fs::create_dir_all(directory.path().join(".agents/evorch")).expect("config directory");
    let path = directory.path().join(".agents/evorch/config.toml");
    let agents = AgentsConfig {
        worker: WorkerBindingConfig {
            base: RoleBindingConfig {
                models: vec![config::ChainEntryConfig::route("worker-model")],
                preset: Some("worker-preset".into()),
                family_presets: [("gpt".into(), "worker-gpt".into())].into(),
                generation: GenerationOverridesConfig {
                    temperature: Some(0.2),
                    ..GenerationOverridesConfig::default()
                },
            },
            categories: [(
                "quick".into(),
                CategoryBindingConfig {
                    models: vec![config::ChainEntryConfig {
                        preset: Some("quick-entry".into()),
                        ..config::ChainEntryConfig::route("quick-model")
                    }],
                    preset: Some("quick-preset".into()),
                    family_presets: [("claude".into(), "quick-claude".into())].into(),
                    generation: GenerationOverridesConfig {
                        max_tokens: Some(4096),
                        ..GenerationOverridesConfig::default()
                    },
                }
                .into(),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        ..AgentsConfig::default()
    };

    // When: agents section を保存してロードする
    save_agent_bindings(&path, &agents).expect("agent bindings save succeeds");
    let loaded = load(directory.path());

    // Then: role と category の各 override が binding_for に反映される
    let role = loaded
        .agents
        .binding_for("worker", None)
        .expect("worker binding");
    assert_eq!(role.head_route(), "worker-model");
    assert_eq!(role.preset.as_deref(), Some("worker-preset"));
    assert_eq!(role.family_presets["gpt"], "worker-gpt");
    assert_eq!(role.generation.temperature, Some(0.2));

    let quick = loaded
        .agents
        .binding_for("worker", Some("quick"))
        .expect("worker quick binding");
    assert_eq!(quick.head_route(), "quick-model");
    assert_eq!(quick.preset.as_deref(), Some("quick-preset"));
    assert_eq!(quick.models[0].preset.as_deref(), Some("quick-entry"));
    assert_eq!(
        quick.family_presets,
        [("claude".into(), "quick-claude".into())].into()
    );
    assert_eq!(quick.generation.temperature, Some(0.2));
    assert_eq!(quick.generation.max_tokens, Some(4096));
}

#[test]
fn save_agent_bindings_preserves_existing_unrelated_config_sections() {
    // Given: providers を含む既存設定
    let directory = tempfile::tempdir().expect("temporary directory");
    std::fs::create_dir_all(directory.path().join(".agents/evorch")).expect("config directory");
    let path = directory.path().join(".agents/evorch/config.toml");
    std::fs::write(
        &path,
        "version = 3\n\n[providers.other]\ntype = 'openai-compatible'\nbase_url = 'https://example.com/v1'\napi_key_env = 'OTHER_KEY'\nmodels = ['model-a']\ndefault_model = 'model-a'\n",
    )
    .expect("write initial config");
    let agents = AgentsConfig {
        worker: WorkerBindingConfig {
            base: RoleBindingConfig {
                models: vec![config::ChainEntryConfig::route("worker-model")],
                ..RoleBindingConfig::default()
            },
            ..WorkerBindingConfig::default()
        },
        ..AgentsConfig::default()
    };

    // When: agents section だけを保存する
    save_agent_bindings(&path, &agents).expect("agent bindings save succeeds");
    let loaded = load(directory.path());

    // Then: provider は変更されず agents だけ更新される
    assert_eq!(loaded.providers["other"].default_model, "model-a");
    assert_eq!(
        loaded
            .agents
            .binding_for("worker", None)
            .expect("worker")
            .head_route(),
        "worker-model"
    );
}

// Given: 廃止された agents.worker.generation.reasoning_effort を含む既存設定
// When: ロードしてから agents を保存し直す
// Then: ロードは失敗せず、保存結果から旧キーが消え、他の generation 値は残る
#[test]
fn legacy_role_reasoning_effort_is_ignored_and_dropped_on_save() {
    let directory = tempfile::tempdir().expect("temporary directory");
    std::fs::create_dir_all(directory.path().join(".agents/evorch")).expect("config directory");
    let path = directory.path().join(".agents/evorch/config.toml");
    std::fs::write(
        &path,
        "version = 3\n[agents.worker.generation]\ntemperature = 0.2\nreasoning_effort = 'xhigh'\n",
    )
    .expect("fixture");

    let loaded = load(directory.path());
    assert_eq!(loaded.agents.worker.generation.temperature, Some(0.2));
    save_agent_bindings(&path, &loaded.agents).expect("agent bindings save succeeds");

    let text = std::fs::read_to_string(&path).expect("saved text");
    assert!(!text.contains("reasoning_effort"), "{text}");
    assert_eq!(load(directory.path()).agents, loaded.agents);
}
