use gui::model::role_settings::{ROLES, RoleInfo, RoleSettingsModel};

#[test]
fn picker_uses_route_keys_and_explicit_bindings_only() {
    // Given: provider profile with enabled/disabled concrete model ids and one explicit binding.
    let mut config = config::Config::default();
    let mut disabled = config::ModelEntryConfig::enabled("disabled");
    disabled.enabled = false;
    config.providers.insert(
        "local".into(),
        config::ProviderProfileConfig {
            models: vec![config::ModelEntryConfig::enabled("enabled"), disabled],
            ..Default::default()
        },
    );
    config.agents.roles.web_researcher.models =
        vec![config::ChainEntryConfig::route("explicit-binding")];
    config.routing.routes.insert(
        "declared-route".into(),
        vec![config::RouteCandidateConfig {
            profile: "local".into(),
            model: None,
            auto: false,
        }],
    );
    // When: seeding picker options.
    let editor = RoleSettingsModel::seed_from_config(&config);
    // Then: options come from route keys plus explicit bindings, never raw provider model ids.
    assert!(
        editor
            .logical_models
            .iter()
            .any(|name| name == "declared-route")
    );
    assert!(
        editor
            .logical_models
            .iter()
            .any(|name| name == "explicit-binding")
    );
    assert!(!editor.logical_models.iter().any(|name| name == "enabled"));
    assert!(!editor.logical_models.iter().any(|name| name == "disabled"));
}

fn role(key: &str) -> &'static RoleInfo {
    ROLES
        .iter()
        .find(|role| role.key == key)
        .expect("a listed role")
}

// Given: a compactor binding with a non-finite or out-of-range temperature, a zero token
// limit or a blank route, and a worker binding that is invalid
// When: the compactor is checked before it is saved
// Then: each is refused with the field that is wrong, a valid binding passes, and the other
// role's invalid edit does not stop the compactor
#[test]
fn a_roles_generation_and_routes_are_checked_before_it_is_saved() {
    let compactor = role("compactor");
    for temperature in [f64::NAN, 2.1] {
        let mut editor = RoleSettingsModel::default();
        editor.agents.roles.compactor.generation.temperature = Some(temperature);
        assert!(matches!(
            editor.validate_role(compactor),
            Err(config::ConfigError::InvalidField { path, .. })
                if path == "agents.roles.compactor.generation.temperature"
        ));
    }
    let mut editor = RoleSettingsModel::default();
    editor.agents.roles.compactor.generation.max_tokens = Some(0);
    assert!(editor.validate_role(compactor).is_err());
    editor.agents.roles.compactor.generation.max_tokens = Some(4096);
    editor.agents.roles.compactor.generation.temperature = Some(0.25);
    editor.agents.roles.compactor.models = vec![config::ChainEntryConfig::route("   ")];
    assert!(editor.validate_role(compactor).is_err());
    editor.agents.roles.compactor.models = vec![config::ChainEntryConfig::with_effort(
        "summary-route",
        "high",
    )];
    assert!(editor.validate_role(compactor).is_ok());

    editor.agents.worker.base.models = vec![config::ChainEntryConfig::route(" ")];
    assert!(editor.validate_role(role("worker")).is_err());
    assert!(editor.validate_role(compactor).is_ok());
}

// Given: reviewer categories (and a worker one) of every kind a role may own
// When: each role is checked
// Then: a category passes only for the role that owns it; a reviewer category with a blank
// route or an invalid generation is refused with its own path
#[test]
fn a_category_is_checked_against_its_owning_role_and_its_own_fields() {
    let (reviewer, worker) = (role("reviewer"), role("worker"));
    let mut editor = RoleSettingsModel::default();
    for category in ["plan-review", "tool-execution", "lesson_review"] {
        editor
            .agents
            .reviewer
            .categories
            .insert(category.into(), Default::default());
    }
    editor
        .agents
        .worker
        .categories
        .insert("lesson".into(), Default::default());
    assert!(editor.validate_role(reviewer).is_ok());
    assert!(editor.validate_role(worker).is_ok());

    editor
        .agents
        .reviewer
        .categories
        .insert("quick".into(), Default::default());
    assert!(editor.validate_role(reviewer).is_err());
    editor.agents.reviewer.categories.remove("quick");
    editor
        .agents
        .worker
        .categories
        .insert("plan-review".into(), Default::default());
    assert!(editor.validate_role(worker).is_err());
    editor.agents.worker.categories.remove("plan-review");
    editor
        .agents
        .reviewer
        .categories
        .insert("unknown".into(), Default::default());
    assert!(editor.validate_role(reviewer).is_err());
    editor.agents.reviewer.categories.remove("unknown");

    for category in ["plan-review", "tool-execution", "lesson_review"] {
        let binding = editor.agents.reviewer.categories.get_mut(category).unwrap();
        binding.models = vec![config::ChainEntryConfig::route("   ")];
        let message = editor.validate_role(reviewer).unwrap_err().to_string();
        assert!(
            message.contains(&format!("agents.reviewer.categories.{category}.models")),
            "{message}"
        );
        let binding = editor.agents.reviewer.categories.get_mut(category).unwrap();
        binding.models = Vec::new();
        binding.generation.temperature = Some(3.0);
        let message = editor.validate_role(reviewer).unwrap_err().to_string();
        assert!(
            message.contains(&format!(
                "agents.reviewer.categories.{category}.generation.temperature"
            )),
            "{message}"
        );
        let binding = editor.agents.reviewer.categories.get_mut(category).unwrap();
        binding.generation.temperature = None;
        binding.generation.max_tokens = Some(0);
        assert!(editor.validate_role(reviewer).is_err());
        let binding = editor.agents.reviewer.categories.get_mut(category).unwrap();
        binding.generation.max_tokens = None;
        assert!(editor.validate_role(reviewer).is_ok());
    }
}

// Given: roles and categories with overrides, and a role bound to a route no profile declares
// When: the editor is seeded and a role is checked
// Then: nothing is lost or invented, and an unknown route name is accepted (the form warns)
#[test]
fn seeding_keeps_every_binding_and_an_unrouted_name_is_allowed() {
    let mut config = config::Config::default();
    config.agents.roles.advisor.preset = Some("advisor-preset".into());
    config.agents.roles.compactor = config::RoleBindingConfig {
        models: vec![config::ChainEntryConfig::with_effort(
            "summary-route",
            "high",
        )],
        preset: Some("compactor-preset".into()),
        generation: config::GenerationOverridesConfig {
            max_tokens: Some(4096),
            ..Default::default()
        },
    };
    config.agents.worker.categories.insert(
        "quick".into(),
        config::CategoryBindingConfig {
            generation: config::GenerationOverridesConfig {
                temperature: Some(0.25),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config.agents.roles.web_researcher.models =
        vec![config::ChainEntryConfig::route("research-model")];
    config.agents.reviewer.categories.insert(
        "plan-review".into(),
        config::CategoryBindingConfig {
            models: vec![config::ChainEntryConfig::route("category-model")],
            ..Default::default()
        },
    );
    let mut editor = RoleSettingsModel::seed_from_config(&config);
    assert_eq!(editor.agents, config.agents);
    for route in ["summary-route", "research-model", "category-model"] {
        assert!(editor.logical_models.iter().any(|name| name == route));
    }
    for listed in &ROLES {
        assert!(editor.validate_role(listed).is_ok(), "{}", listed.key);
    }

    editor.agents.roles.web_researcher.models = vec![config::ChainEntryConfig::route("unknown")];
    assert!(editor.validate_role(role("web_researcher")).is_ok());
    assert!(!editor.route_names.contains("unknown"));
}
