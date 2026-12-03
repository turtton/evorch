use std::path::Path;

use config::types::agents::rename_route_refs;
use config::{
    AgentsConfig, CategoryBindingConfig, Config, ConfigError, GenerationOverridesConfig,
    LoadOptions, RoleBindingConfig, RouteCandidateConfig, RoutingConfig, save_routing_and_agents,
};

const UNRELATED_PREFIX: &str = "# keep header\nversion = 3 # keep version\n\n[providers.local]\n# keep provider\ntype = 'openai-compatible'\nbase_url = 'https://example.invalid/v1'\napi_key_env = 'KEY'\nmodels = ['base']\ndefault_model = 'base' # keep default\n";
const UNRELATED_SUFFIX: &str = "\n# keep panel\n[panel]\nlayout = 'compact' # keep layout\n";
const OLD_SECTIONS: &str = r#"
# original route
[[routing.routes.old]]
profile = "local"

[agents.explorer]
models = [{ route = "old" }]

[agents.worker.categories.quick]
models = [{ route = "old" }]

[agents.worker.categories.wide]
preset = "deep-preset"
"#;

fn load(root: &Path) -> Config {
    Config::load(&LoadOptions {
        user_config_dir: Some(root.join(".agents/evorch")),
        read_env: false,
        ..Default::default()
    })
    .expect("保存結果を読み込める")
}

fn write_fixture(path: &Path) {
    std::fs::write(
        path,
        format!("{UNRELATED_PREFIX}{OLD_SECTIONS}{UNRELATED_SUFFIX}"),
    )
    .expect("fixture");
}

fn assert_unrelated_comments_preserved(path: &Path) {
    let text = std::fs::read_to_string(path).expect("saved text");
    assert!(text.starts_with(UNRELATED_PREFIX));
    assert!(text.contains(UNRELATED_SUFFIX));
}

fn renamed_sections(config: &Config) -> (RoutingConfig, AgentsConfig) {
    let mut routing = config.routing.clone();
    let candidates = routing.routes.remove("old").expect("old route");
    routing.routes.insert("new".into(), candidates);
    let mut agents = config.agents.clone();
    rename_route_refs(&mut agents, &[("old".into(), "new".into())].into());
    (routing, agents)
}

#[test]
fn roundtrip_preserves_both_sections_and_unrelated_comments() {
    // Given: コメント付き他セクションと、置換前の routing / agents。
    let temp = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(temp.path().join(".agents/evorch")).expect("config directory");
    let path = temp.path().join(".agents/evorch/config.toml");
    write_fixture(&path);
    let mut expected = load(temp.path());
    let routing = RoutingConfig {
        cooldown: Default::default(),
        fallback: Default::default(),
        routes: [
            (
                "worker.v2/日本語".into(),
                vec![
                    RouteCandidateConfig {
                        profile: "local".into(),
                        model: Some("custom-model".into()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    },
                    RouteCandidateConfig {
                        profile: "local".into(),
                        model: None,
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    },
                ],
            ),
            ("empty".into(), vec![]),
        ]
        .into(),
    };
    let binding = RoleBindingConfig {
        family_presets: Default::default(),
        models: vec![config::ChainEntryConfig::route("worker.v2/日本語")],
        preset: Some("role-preset".into()),
        generation: GenerationOverridesConfig {
            temperature: Some(0.2),
            max_tokens: Some(4096),
        },
    };
    let mut agents = AgentsConfig::default();
    for role in [
        &mut agents.orchestrator,
        &mut agents.explorer,
        &mut agents.worker.base,
        &mut agents.reviewer.base,
        &mut agents.roles.web_researcher,
        &mut agents.roles.planner,
        &mut agents.roles.advisor,
        &mut agents.roles.multimodal_looker,
        &mut agents.roles.compactor,
    ] {
        *role = binding.clone();
    }
    agents.worker.categories.insert(
        "quick".into(),
        CategoryBindingConfig {
            family_presets: Default::default(),
            models: binding.models.clone(),
            preset: Some("category-preset".into()),
            generation: binding.generation.clone(),
        }
        .into(),
    );
    agents
        .worker
        .categories
        .insert("wide".into(), Default::default());

    for category in ["plan-review", "tool-execution", "lesson_review"] {
        agents.reviewer.categories.insert(
            category.into(),
            CategoryBindingConfig {
                family_presets: Default::default(),
                models: binding.models.clone(),
                preset: Some(format!("{category}-preset")),
                generation: binding.generation.clone(),
            },
        );
    }

    // When: 全ロール・カテゴリと順序付きルート候補を一括保存する。
    save_routing_and_agents(&path, &routing, &agents).expect("combined save");

    // Then: 両セクションが一致し、他セクションの値・TOML 表現は維持する。
    expected.routing = routing;
    expected.agents = agents;
    assert_eq!(load(temp.path()), expected);
    assert_unrelated_comments_preserved(&path);
}

#[test]
fn empty_sections_replace_old_routes_and_bindings() {
    let temp = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(temp.path().join(".agents/evorch")).expect("config directory");
    let path = temp.path().join(".agents/evorch/config.toml");
    write_fixture(&path);
    let mut expected = load(temp.path());
    expected.routing = RoutingConfig::default();
    expected.agents = AgentsConfig::default();

    save_routing_and_agents(&path, &expected.routing, &expected.agents).expect("empty save");

    assert_eq!(load(temp.path()), expected);
    assert_unrelated_comments_preserved(&path);
}

#[test]
fn rename_saves_route_and_explicit_refs_together_without_materializing_implicit_refs() {
    let temp = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(temp.path().join(".agents/evorch")).expect("config directory");
    let path = temp.path().join(".agents/evorch/config.toml");
    write_fixture(&path);
    let mut expected = load(temp.path());
    let (routing, agents) = renamed_sections(&expected);

    save_routing_and_agents(&path, &routing, &agents).expect("rename save");

    let loaded = load(temp.path());
    assert!(loaded.routing.routes.contains_key("new"));
    assert!(!loaded.routing.routes.contains_key("old"));
    assert_eq!(loaded.agents.explorer.head_route(), Some("new"));
    assert_eq!(
        loaded.agents.worker.categories["quick"].head_route(),
        Some("new")
    );
    assert_eq!(loaded.agents.worker.base.head_route(), None);
    assert_eq!(loaded.agents.worker.categories["wide"].head_route(), None);
    expected.routing = routing;
    expected.agents = agents;
    assert_eq!(loaded, expected);
    assert_unrelated_comments_preserved(&path);
}

#[test]
fn invalid_agents_leave_both_sections_and_file_bytes_unchanged() {
    // Given: リネーム対象の設定と、不正なカテゴリを含む更新後の agents。
    let temp = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(temp.path().join(".agents/evorch")).expect("config directory");
    let path = temp.path().join(".agents/evorch/config.toml");
    write_fixture(&path);
    let before = std::fs::read(&path).expect("original bytes");
    let original = load(temp.path());
    let (routing, mut agents) = renamed_sections(&original);
    agents
        .worker
        .categories
        .insert("unknown".into(), Default::default());

    // When: routing 単独なら保存可能だが、agents の検証に失敗する。
    let error = save_routing_and_agents(&path, &routing, &agents).expect_err("invalid category");

    // Then: routing も保存されず、ファイル全体がバイト単位で不変。
    assert!(matches!(
        error,
        ConfigError::InvalidField { path, .. } if path == "agents.worker.categories.unknown"
    ));
    assert_eq!(std::fs::read(&path).expect("unchanged bytes"), before);
    assert_eq!(load(temp.path()), original);
    assert!(!temp.path().join(".agents/evorch/config.toml.tmp").exists());
}

#[test]
fn combined_save_creates_new_config_file() {
    let temp = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(temp.path().join(".agents/evorch")).expect("config directory");
    let path = temp.path().join(".agents/evorch/config.toml");
    let original: Config = toml::from_str(OLD_SECTIONS).expect("sections fixture");
    let (routing, agents) = renamed_sections(&original);

    save_routing_and_agents(&path, &routing, &agents).expect("create config");

    let loaded = load(temp.path());
    assert_eq!(loaded.version, config::CURRENT_VERSION);
    assert_eq!(loaded.routing, routing);
    assert_eq!(loaded.agents, agents);
}

#[test]
fn final_review_chains_roundtrip_and_survive_route_rename_in_a_role_profile() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(".agents/evorch");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "{UNRELATED_PREFIX}\n{}",
            r#"
[[routing.routes.opposing]]
profile = "local"
[agents.worker]
review_models = [{route = "opposing", reasoning_effort = "high"}]
[agents.worker.categories.wide]
review_models = [{route = "opposing"}]
[[role_profiles.named.routing.routes.opposing]]
profile = "local"
[role_profiles.named.agents.worker.categories.quick]
review_models = [{route = "opposing", reasoning_effort = "low"}]
"#
        ),
    )
    .unwrap();
    let options = LoadOptions {
        user_config_dir: Some(dir),
        read_env: false,
        ..Default::default()
    };
    let config = Config::load_strict(&options).unwrap();
    let mut agents = config.agents.clone();
    let mut routing = config.routing.clone();
    let mut profile = config.role_profiles["named"].clone();
    let renames = [("opposing".into(), "alternate".into())].into();
    rename_route_refs(&mut agents, &renames);
    rename_route_refs(&mut profile.agents, &renames);
    let candidates = routing.routes.remove("opposing").unwrap();
    routing.routes.insert("alternate".into(), candidates);
    let candidates = profile.routing.routes.remove("opposing").unwrap();
    profile
        .routing
        .routes
        .insert("alternate".into(), candidates);
    save_routing_and_agents(&path, &routing, &agents).unwrap();
    config::save_role_profile(&path, "named", &profile).unwrap();
    let loaded = Config::load_strict(&options).unwrap();
    assert_eq!(
        loaded.agents.worker.review_chain(None).0,
        [config::ChainEntryConfig::with_effort("alternate", "high")]
    );
    assert_eq!(
        loaded.agents.worker.review_chain(Some("wide")).0,
        [config::ChainEntryConfig::route("alternate")]
    );
    assert_eq!(
        loaded.role_profiles["named"]
            .agents
            .worker
            .review_chain(Some("quick"))
            .0,
        [config::ChainEntryConfig::with_effort("alternate", "low")]
    );
}

// Given: a saved file and a role profile whose Worker chain and final-review chain share a route
// When: they are written with the combined and the role-profile saves
// Then: both writes succeed, and a strict reload keeps the chains as written
#[test]
fn a_review_route_shared_with_the_worker_chain_is_saved_and_reloaded() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(".agents/evorch");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        format!(
            "{UNRELATED_PREFIX}\n{}",
            r#"
[[routing.routes.opposing]]
profile = "local"
[[routing.routes.primary]]
profile = "local"
[[role_profiles.named.routing.routes.opposing]]
profile = "local"
"#
        ),
    )
    .unwrap();
    let options = LoadOptions {
        user_config_dir: Some(dir),
        read_env: false,
        ..Default::default()
    };
    let config = Config::load_strict(&options).unwrap();
    let mut agents = config.agents.clone();
    agents.worker.base.models = vec![
        config::ChainEntryConfig::route("primary"),
        config::ChainEntryConfig::route("opposing"),
    ];
    agents.worker.review_models = vec![config::ChainEntryConfig::with_effort("opposing", "high")];
    assert!(agents.review_route_overlap(None).unwrap().is_some());
    save_routing_and_agents(&path, &config.routing, &agents).unwrap();
    let mut profile = config.role_profiles["named"].clone();
    profile.agents.worker.base.models = vec![config::ChainEntryConfig::route("opposing")];
    profile.agents.worker.review_models = vec![config::ChainEntryConfig::route("opposing")];
    config::save_role_profile(&path, "named", &profile).unwrap();

    let loaded = Config::load_strict(&options).unwrap();
    assert_eq!(loaded.agents.worker.models, agents.worker.models);
    assert_eq!(
        loaded.agents.worker.review_chain(None).0,
        [config::ChainEntryConfig::with_effort("opposing", "high")]
    );
    assert_eq!(
        loaded.role_profiles["named"].agents.worker.review_models,
        [config::ChainEntryConfig::route("opposing")]
    );
}
