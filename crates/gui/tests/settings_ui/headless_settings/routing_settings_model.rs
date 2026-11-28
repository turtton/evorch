use config::{Config, RouteCandidateConfig};
use gui::model::routing_settings::{RoutingSettingsModel, route_effort_choices};

fn fixture() -> Config {
    let mut config = Config::default();
    config.providers.insert("local".into(), Default::default());
    config.routing.routes.insert(
        "worker".into(),
        vec![
            RouteCandidateConfig {
                profile: "local".into(),
                model: Some("custom".into()),
                auto: false,
            },
            RouteCandidateConfig {
                profile: "local".into(),
                model: None,
                auto: false,
            },
        ],
    );
    config.routing.routes.insert(
        "other".into(),
        vec![RouteCandidateConfig {
            profile: "local".into(),
            model: Some("external".into()),
            auto: false,
        }],
    );
    config
}

#[test]
fn seed_profile_models_excludes_disabled_entries() {
    // Given: a profile declaring an enabled model followed by a disabled model.
    let mut config = fixture();
    config.providers.get_mut("local").expect("profile").models = vec![
        config::ModelEntryConfig::enabled("enabled-model"),
        config::ModelEntryConfig {
            enabled: false,
            ..config::ModelEntryConfig::enabled("disabled-model")
        },
    ];
    // When: seeding the routing editor choices.
    let model = RoutingSettingsModel::seed_from_config(&config);
    // Then: only enabled IDs remain in declaration order.
    assert_eq!(model.profile_models["local"], ["enabled-model"]);
}

#[test]
fn route_effort_choices_follow_override_or_profile_default_model() {
    // Given: the profile default model has restricted levels, the override model has none.
    let mut config = fixture();
    let profile = config.providers.get_mut("local").expect("profile");
    profile.provider_type = config::ProviderTypeConfig::OpenAiCompatible;
    profile.default_model = "base".into();
    let mut base = config::ModelEntryConfig::enabled("base");
    base.effort_levels = Some(vec!["minimal".into(), "high".into()]);
    profile.models = vec![base, config::ModelEntryConfig::enabled("custom")];
    let [overridden, inherited] = config.routing.routes["worker"].clone().try_into().unwrap();
    config
        .routing
        .routes
        .insert("overridden".into(), vec![overridden]);
    config
        .routing
        .routes
        .insert("inherited".into(), vec![inherited]);
    // When/Then: the inherited default uses its levels, the override falls back to defaults.
    assert_eq!(
        route_effort_choices(&config, "inherited"),
        ["minimal", "high"]
    );
    assert_eq!(
        route_effort_choices(&config, "overridden"),
        gui::model::effort::DEFAULT_EFFORT_LEVELS.map(str::to_owned)
    );
    assert!(route_effort_choices(&config, "missing").is_empty());
}

#[test]
fn claude_routes_use_model_capabilities_and_restrict_configured_efforts() {
    let config: Config = toml::from_str(
        r#"
[providers.claude]
type = "anthropic-subscription"
default_model = "claude-sonnet-4-5"
models = [
  "claude-sonnet-4-5",
  { id = "claude-sonnet-5-5", effort_levels = ["max", "high", "none", "minimal", "xhigh"] },
  "claude-mythos-preview",
  { id = "claude-opus-4-7", effort_levels = [] },
  { id = "unknown", effort_levels = ["high"] },
]
[providers.local]
type = "openai-compatible"
default_model = "base"
models = [{ id = "base", effort_levels = ["minimal", "high"] }]
[routing.routes]
inherited = [{ profile = "claude" }]
overridden = [{ profile = "claude", model = "claude-sonnet-5-5" }]
required = [{ profile = "claude", model = "claude-mythos-preview" }]
empty = [{ profile = "claude", model = "claude-opus-4-7" }]
unknown = [{ profile = "claude", model = "unknown" }]
mixed = [{ profile = "claude" }, { profile = "claude", model = "claude-sonnet-5-5" }, { profile = "local" }]
"#,
    )
    .unwrap();
    assert_eq!(
        route_effort_choices(&config, "inherited"),
        ["none", "low", "medium", "high"]
    );
    assert_eq!(
        route_effort_choices(&config, "overridden"),
        ["max", "high", "xhigh"]
    );
    assert_eq!(
        route_effort_choices(&config, "required"),
        ["low", "medium", "high", "max"]
    );
    for route in ["empty", "unknown"] {
        assert!(route_effort_choices(&config, route).is_empty(), "{route}");
    }
    assert_eq!(
        route_effort_choices(&config, "mixed"),
        ["none", "low", "medium", "high", "max", "xhigh", "minimal"]
    );
}

#[test]
fn duplicate_add_and_rename_never_overwrite_candidates() {
    // Given: 既存の異なるルート。
    let mut model = RoutingSettingsModel::seed_from_config(&fixture());
    let before = model.routes.clone();
    // When: 衝突する名前を指定する。
    assert!(model.add_route("worker").is_err());
    assert!(model.rename_route("other", "worker").is_err());
    assert!(model.add_route("  ").is_err());
    // Then: 既存データを上書きしない。
    assert_eq!(model.routes, before);
}

#[test]
fn seed_tracks_implicit_users_only_for_role_name_fallbacks() {
    // Given: worker falls back to its role name while other has no implicit users.
    let mut config = fixture();
    // When: seeding the routing editor.
    let model = RoutingSettingsModel::seed_from_config(&config);
    // Then: every existing route has an entry, independent of explicit route users.
    assert_eq!(model.implicit_route_users["worker"], ["worker"]);
    assert!(model.implicit_route_users["other"].is_empty());
    assert!(model.route_users["worker"].is_empty());
    config.agents.worker.base.models = vec![config::ChainEntryConfig::route("worker")];
    let explicit = RoutingSettingsModel::seed_from_config(&config);
    assert!(explicit.implicit_route_users["worker"].is_empty());
    assert_eq!(explicit.route_users["worker"], ["worker"]);
}

fn candidate(profile: &str) -> RouteCandidateConfig {
    RouteCandidateConfig {
        profile: profile.into(),
        model: None,
        auto: false,
    }
}

// Given: route drafts with a blank name, no candidate, an unknown profile or an empty one
// When: a draft is validated for saving
// Then: each is refused, a valid one is saved as it stands, and an invalid draft elsewhere does
// not stop another route
#[test]
fn a_route_draft_is_refused_when_it_cannot_be_saved() {
    let saved = fixture().routing.routes;
    for (name, candidates) in [
        (" ", vec![candidate("local")]),
        ("worker", vec![]),
        ("worker", vec![candidate("unknown")]),
        ("worker", vec![RouteCandidateConfig::default()]),
    ] {
        let mut model = RoutingSettingsModel::seed_from_config(&fixture());
        model.routes = [(name.into(), candidates)].into();
        assert!(model.validated_route(name, &saved).is_err(), "{name:?}");
    }

    let mut model = RoutingSettingsModel::seed_from_config(&fixture());
    assert_eq!(
        model.validated_route("worker", &saved).expect("valid"),
        ("worker".to_owned(), saved["worker"].clone())
    );
    model.routes.get_mut("other").unwrap().clear();
    assert!(model.validated_route("other", &saved).is_err());
    assert!(model.validated_route("worker", &saved).is_ok());
}

// Given: a saved route whose candidates are reordered and whose model override is blank
// When: it is validated for saving
// Then: the order is kept, the blank override becomes none and a typed model stays
#[test]
fn reordered_candidates_and_a_blank_override_are_saved_as_typed() {
    let saved = fixture().routing.routes;
    let mut model = RoutingSettingsModel::seed_from_config(&fixture());
    let candidates = model.routes.get_mut("worker").expect("worker");
    candidates.swap(0, 1);
    candidates[0].model = Some("  ".into());
    let (_, candidates) = model.validated_route("worker", &saved).expect("valid");
    assert_eq!(candidates[0].model, None);
    assert_eq!(candidates[1].model.as_deref(), Some("custom"));
}

// Given: a rename typed for a route, to a new name and to the name of another route
// When: the draft is validated
// Then: the new name keeps the candidates in their order, the old name is not used, and a name
// another route holds, saved or drafted, is refused; renaming twice keeps only the latest
#[test]
fn a_renamed_route_keeps_its_candidates_and_cannot_take_another_routes_name() {
    let saved = fixture().routing.routes;
    let mut model = RoutingSettingsModel::seed_from_config(&fixture());
    model.expanded.insert("worker".into());
    let expanded = model.expanded.clone();
    model.rename_route("worker", "first").expect("first");
    model.rename_route("worker", "latest").expect("latest");
    assert_eq!(model.routes, saved, "a rename is a draft until it is saved");
    let (name, candidates) = model.validated_route("worker", &saved).expect("valid");
    assert_eq!((name.as_str(), &candidates), ("latest", &saved["worker"]));
    assert_eq!(model.shown_name("worker"), "latest");
    assert_eq!(
        model.expanded, expanded,
        "a rename does not move the open card"
    );

    assert!(model.rename_route("worker", " ").is_err());
    assert!(model.rename_route("worker", "other").is_err());
    assert!(
        model.rename_route("other", "latest").is_err(),
        "another route cannot take a name that is only drafted"
    );
    assert!(model.rename_route("worker", "worker").is_ok());
    assert_eq!(model.shown_name("worker"), "latest");
    assert!(model.validated_route("worker", &saved).is_ok());
}

// Given: a model that is seeded from a file with two routes and one profile
// When: nothing is edited
// Then: every route and its candidate order are held as read and nothing is marked as edited
#[test]
fn seeding_keeps_every_route_and_candidate_unedited() {
    let config = fixture();
    let model = RoutingSettingsModel::seed_from_config(&config);
    assert_eq!(model.routes, config.routing.routes);
    assert_eq!(model.profile_names, ["local"]);
    assert!(model.dirty_routes().is_empty());
    assert!(!model.route_is_dirty("worker"));
}

// Given: a role binding that names a route which does not exist yet, and a first provider profile
// When: role settings open routing settings with that name through `add_prefill_route`
// Then: the route is added with one candidate on the first profile and the default model, it is
// the pending new route, the role that names it is its user, and it validates as it stands
#[test]
fn a_prefilled_route_starts_on_the_first_profile_and_names_the_roles_that_use_it() {
    let mut config = Config::default();
    config
        .providers
        .insert("first".into(), config::ProviderProfileConfig::default());
    config.agents.explorer.models = vec![config::ChainEntryConfig::route("role-model")];
    let mut model = RoutingSettingsModel::seed_from_config(&config);
    model.add_prefill_route("role-model", &config.agents);
    let expected = vec![RouteCandidateConfig {
        profile: "first".into(),
        model: None,
        auto: false,
    }];
    assert_eq!(model.routes["role-model"], expected);
    assert_eq!(model.pending_new_route.as_deref(), Some("role-model"));
    assert_eq!(model.route_users["role-model"], ["explorer"]);
    assert!(model.validation_error.is_none());
    assert_eq!(
        model
            .validated_route("role-model", &config.routing.routes)
            .expect("the prefilled route can be saved"),
        ("role-model".to_owned(), expected)
    );
}

// Given: a route that already exists and a role binding that names it, and a blank name
// When: each is prefilled through `add_prefill_route`
// Then: the existing route is shown opened and keeps its candidates, no new route is pending,
// and a blank name adds nothing and says why
#[test]
fn a_prefill_keeps_an_existing_route_and_refuses_a_blank_name() {
    let mut config = Config::default();
    config
        .providers
        .insert("original".into(), Default::default());
    let existing = vec![RouteCandidateConfig {
        profile: "original".into(),
        model: Some("custom".into()),
        auto: false,
    }];
    config
        .routing
        .routes
        .insert("worker".into(), existing.clone());
    let mut model = RoutingSettingsModel::seed_from_config(&config);
    let implicit_users = model.implicit_route_users.clone();
    assert_eq!(implicit_users["worker"], ["worker"]);
    model.add_prefill_route("worker", &config.agents);
    assert_eq!(
        model.implicit_route_users, implicit_users,
        "a prefill keeps the users a route has by its role name"
    );
    assert_eq!(model.routes, config.routing.routes);
    assert_eq!(model.routes["worker"], existing);
    assert!(model.expanded.contains("worker"));
    assert_eq!(model.pending_new_route, None);
    assert!(model.validation_error.is_none());

    model.add_prefill_route("  ", &config.agents);
    assert_eq!(
        model.routes, config.routing.routes,
        "a blank name adds no route"
    );
    assert_eq!(model.pending_new_route, None);
    assert!(
        model
            .validation_error
            .as_deref()
            .is_some_and(|error| error.contains("Enter a non-blank, unique logical model name")),
        "{:?}",
        model.validation_error
    );
}
