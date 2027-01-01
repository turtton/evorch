//! Whether the image targets of `delegate` can be served by a configured model (issue #1956).

use config::{CategoryBindingConfig, ChainEntryConfig, ModelEntryConfig};

use super::image_input_capability::models_dev_cache;
use super::output_limits::models_catalog;
use super::*;

const NONE: FrozenImageTargets = FrozenImageTargets {
    multimodal_looker: false,
    worker_visual: false,
};
const LOOKER: FrozenImageTargets = FrozenImageTargets {
    multimodal_looker: true,
    worker_visual: false,
};
const VISUAL: FrozenImageTargets = FrozenImageTargets {
    multimodal_looker: false,
    worker_visual: true,
};
const BOTH: FrozenImageTargets = FrozenImageTargets {
    multimodal_looker: true,
    worker_visual: true,
};

/// A provider profile by name with its model entries; disabled entries are not listed.
type Profile<'a> = (&'a str, Vec<ModelEntryConfig>);
/// A route by name with its `(profile, model)` candidates.
type Route<'a> = (&'a str, &'a [(&'a str, &'a str)]);

fn entry(id: &str, image_input: Option<bool>) -> ModelEntryConfig {
    ModelEntryConfig {
        image_input,
        ..ModelEntryConfig::enabled(id)
    }
}

fn capable(id: &str) -> ModelEntryConfig {
    entry(id, Some(true))
}

fn incapable(id: &str) -> ModelEntryConfig {
    entry(id, Some(false))
}

fn unlisted(entry: ModelEntryConfig) -> ModelEntryConfig {
    ModelEntryConfig {
        enabled: false,
        ..entry
    }
}

/// The models of `no_tools` are known not to call tools.
fn build(
    profiles: &[Profile],
    routes: &[Route],
    agents: config::AgentsConfig,
    no_tools: &[&str],
) -> RoutedModel {
    let listed = |entries: &[ModelEntryConfig]| -> Vec<String> {
        entries
            .iter()
            .filter(|entry| entry.enabled)
            .map(|entry| entry.id.clone())
            .collect()
    };
    let composed: Vec<ProviderProfile> = profiles
        .iter()
        .map(|(name, entries)| {
            let models = listed(entries);
            let models: Vec<&str> = models.iter().map(String::as_str).collect();
            ProviderProfile {
                name: (*name).to_owned(),
                ..profile(models.first().copied().unwrap_or("none"), &models)
            }
        })
        .collect();
    let mut catalog = ModelCatalog::new();
    catalog.merge_models_dev(
        no_tools
            .iter()
            .map(|id| model::CatalogEntry {
                model_id: (*id).to_owned(),
                provider: ProviderType::OpenAi,
                context_window: 64_000,
                max_output_tokens: 8_000,
                capabilities: model::CatalogCapabilities {
                    tool_calling: false,
                    reasoning: false,
                    prompt_cache: false,
                },
                price: None,
                availability: model::Availability::Available,
                source: model::CatalogSource::ModelsDev,
                attributes_confirmed: true,
            })
            .collect(),
    );
    catalog.merge_discovered(
        composed
            .iter()
            .flat_map(|profile| profile.models.clone())
            .collect(),
    );
    let routing = RoutingConfig {
        cooldown: Default::default(),
        fallback: Default::default(),
        routes: routes
            .iter()
            .map(|(name, candidates)| {
                let candidates = candidates
                    .iter()
                    .map(|(profile, model)| RouteCandidateConfig {
                        profile: (*profile).to_owned(),
                        model: Some((*model).to_owned()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    })
                    .collect();
                ((*name).to_owned(), candidates)
            })
            .collect(),
    };
    let router = Router::new(composed.clone(), &routing, catalog).unwrap();
    let providers = composed
        .into_iter()
        .map(|profile| {
            let provider = ComposedProvider {
                profile: profile.clone(),
                client: Arc::new(StubClient {
                    result: Ok(response()),
                    requests: Arc::default(),
                }),
                auth: ProviderAuth::new("secret-never-rendered"),
                subscription: None,
            };
            (profile.name, provider)
        })
        .collect();
    let mut model = RoutedModel::new(ComposedProviders { router, providers }, agents);
    model.provider_configs = profiles
        .iter()
        .map(|(name, entries)| {
            let config = config::ProviderProfileConfig {
                provider_type: config::ProviderTypeConfig::OpenAi,
                models: entries.clone(),
                ..Default::default()
            };
            ((*name).to_owned(), config)
        })
        .collect();
    model
}

/// The base Worker on route `base`, `visual` on route `visual` when it has its own binding, and
/// `multimodal_looker` on route `looker`.
fn agents(dedicated_visual: bool) -> config::AgentsConfig {
    let mut agents = config::AgentsConfig::default();
    agents.worker.base.models = vec![ChainEntryConfig::route("base")];
    if dedicated_visual {
        agents.worker.categories.insert(
            "visual".into(),
            CategoryBindingConfig {
                models: vec![ChainEntryConfig::route("visual")],
                ..Default::default()
            }
            .into(),
        );
    }
    agents.roles.multimodal_looker.models = vec![ChainEntryConfig::route("looker")];
    agents
}

/// Both image targets on one chain of `candidates`.
fn shared_chain(
    profiles: &[Profile],
    candidates: &[(&str, &str)],
    no_tools: &[&str],
) -> RoutedModel {
    build(
        profiles,
        &[
            ("base", candidates),
            ("visual", candidates),
            ("looker", candidates),
        ],
        agents(true),
        no_tools,
    )
}

/// What a new run is not offered. On the same facts, dispatch refuses exactly those.
fn hidden(model: &RoutedModel) -> FrozenImageTargets {
    let hidden = model.hidden_image_targets(None).unwrap();
    let refused = |role, category| model.image_target_refusal(role, category).is_some();
    assert_eq!(
        refused(Role::MultimodalLooker, None),
        hidden.multimodal_looker
    );
    assert_eq!(refused(Role::Worker, Some("visual")), hidden.worker_visual);
    assert!(!refused(Role::Worker, None));
    hidden
}

#[test]
fn visual_follows_its_own_chain_and_without_one_the_base_worker_chain() {
    let profiles = [("p", vec![capable("sees"), incapable("blind")])];
    let cases = [
        // (visual's own model, base Worker's model, visual hidden)
        (Some("sees"), "sees", false),
        (Some("sees"), "blind", false),
        (Some("blind"), "sees", true),
        (Some("blind"), "blind", true),
        (None, "sees", false),
        (None, "blind", true),
    ];
    for (visual, base, expected) in cases {
        let visual_candidates = [("p", visual.unwrap_or("sees"))];
        let model = build(
            &profiles,
            &[
                ("base", &[("p", base)]),
                ("visual", &visual_candidates),
                ("looker", &[("p", "sees")]),
            ],
            agents(visual.is_some()),
            &[],
        );

        assert_eq!(
            hidden(&model),
            if expected { VISUAL } else { NONE },
            "visual {visual:?}, base {base}"
        );
    }
}

#[test]
fn the_looker_follows_its_own_chain() {
    let profiles = [("p", vec![capable("sees"), incapable("blind")])];
    let model = build(
        &profiles,
        &[("base", &[("p", "sees")]), ("looker", &[("p", "blind")])],
        agents(false),
        &[],
    );

    assert_eq!(hidden(&model), LOOKER);
}

#[test]
fn a_target_without_a_binding_is_judged_by_the_route_of_its_role() {
    let profiles = [("p", vec![incapable("blind")])];
    let model = build(
        &profiles,
        &[
            ("worker", &[("p", "blind")]),
            ("multimodal_looker", &[("p", "blind")]),
        ],
        config::AgentsConfig::default(),
        &[],
    );

    assert_eq!(hidden(&model), BOTH);
}

#[test]
fn only_members_that_could_serve_a_run_are_asked_about_images() {
    // X sees no images, y is not listed by profile A, and B serves y.
    let chain = [("x", "x"), ("a", "y"), ("b", "y")];
    let profiles = |a_y: ModelEntryConfig, b_y: ModelEntryConfig| {
        [
            ("x", vec![incapable("x")]),
            ("a", vec![capable("other"), unlisted(a_y)]),
            ("b", vec![b_y]),
        ]
    };

    let as_configured = shared_chain(&profiles(incapable("y"), capable("y")), &chain, &[]);
    assert_eq!(hidden(&as_configured), NONE);

    let b_sees_nothing = shared_chain(&profiles(capable("y"), incapable("y")), &chain, &[]);
    assert_eq!(hidden(&b_sees_nothing), BOTH);

    let only_the_unlisted_sees =
        shared_chain(&profiles(capable("y"), capable("y")), &chain[..2], &[]);
    assert_eq!(hidden(&only_the_unlisted_sees), BOTH);

    let nothing_could_serve =
        shared_chain(&profiles(incapable("y"), capable("y")), &chain[1..2], &[]);
    assert_eq!(hidden(&nothing_could_serve), NONE);

    let empty_chain = shared_chain(&profiles(incapable("y"), capable("y")), &[], &[]);
    assert_eq!(hidden(&empty_chain), NONE);
}

#[test]
fn a_model_without_tool_calls_does_not_keep_a_target_offered() {
    let profiles = [("p", vec![incapable("blind"), capable("sees-without-tools")])];
    let model = shared_chain(
        &profiles,
        &[("p", "blind"), ("p", "sees-without-tools")],
        &["sees-without-tools"],
    );

    assert_eq!(hidden(&model), BOTH);
}

#[test]
fn a_chain_that_cannot_be_used_hides_nothing() {
    let profiles = [("p", vec![incapable("blind"), incapable("gpt-image-1")])];

    let missing_route = build(&profiles, &[], agents(true), &[]);
    assert_eq!(hidden(&missing_route), NONE);

    let image_generation_member =
        shared_chain(&profiles, &[("p", "blind"), ("p", "gpt-image-1")], &[]);
    assert_eq!(hidden(&image_generation_member), NONE);
}

#[test]
fn cooldowns_and_stops_do_not_change_what_is_offered() {
    let profiles = [("p", vec![incapable("blind"), capable("sees")])];
    let mut model = shared_chain(&profiles, &[("p", "blind"), ("p", "sees")], &[]);
    let stopped = Arc::new(routing::ProviderHealth::new(Default::default()));
    stopped.record_member_stop(&routing::member_key("p", "sees", Default::default()));
    let cooling = Arc::new(routing::ProviderHealth::new(Default::default()));
    cooling.record_candidate_failure(
        "p",
        "sees",
        std::time::Duration::from_secs(3600),
        std::time::Instant::now(),
    );
    for health in [stopped, cooling] {
        model.tool_router = model.tool_router.clone().with_health(health);
        assert_eq!(hidden(&model), NONE);
    }
}

#[test]
fn a_model_of_unknown_image_input_keeps_a_target_offered() {
    let profiles = [("p", vec![entry("unknown", None)])];
    let model = shared_chain(&profiles, &[("p", "unknown")], &[]);

    assert_eq!(hidden(&model), NONE);
}

#[tokio::test]
async fn the_setting_applies_while_no_catalog_is_loaded_or_its_load_failed() {
    for (image_input, expected) in [(Some(false), BOTH), (Some(true), NONE), (None, NONE)] {
        let profiles = [("p", vec![entry("m", image_input)])];
        let unloaded = shared_chain(&profiles, &[("p", "m")], &[]);
        assert_eq!(
            unloaded.hidden_image_targets(Some("run")).unwrap(),
            expected,
            "{image_input:?}"
        );

        let mut failed = shared_chain(&profiles, &[("p", "m")], &[]);
        failed.metadata_catalog = tokio::sync::OnceCell::new_with(Some(None));
        assert!(failed.pinned_catalog("run").await.is_none());
        assert_eq!(
            failed.hidden_image_targets(Some("run")).unwrap(),
            expected,
            "{image_input:?}"
        );
    }
}

#[tokio::test]
async fn a_run_is_judged_by_its_pinned_catalog_and_a_refusal_by_the_current_one() {
    let profiles = [("p", vec![entry("gpt-4o-text", None)])];
    let model = shared_chain(&profiles, &[("p", "gpt-4o-text")], &[]);
    let cache = models_dev_cache();
    let text_only = catalog::ModelCatalog::load_cached(cache.path())
        .await
        .unwrap();
    model.publish_model_catalog(Arc::new(text_only));
    model.pinned_catalog("pinned").await;

    assert_eq!(hidden(&model), BOTH);
    assert_eq!(
        model.image_target_refusal(Role::MultimodalLooker, None),
        Some(
            "multimodal_looker is unavailable: no configured model of its route accepts image input"
                .to_owned()
        )
    );
    assert!(
        model
            .image_target_refusal(Role::Worker, Some("visual"))
            .is_some()
    );

    // The refreshed catalog says nothing about the model's inputs.
    model.publish_model_catalog(models_catalog(&[("gpt-4o-text", 16_000)]).await);

    assert_eq!(model.hidden_image_targets(Some("pinned")).unwrap(), BOTH);
    assert_eq!(model.hidden_image_targets(Some("unpinned")).unwrap(), NONE);
    assert_eq!(hidden(&model), NONE);
    assert_eq!(
        model.image_target_refusal(Role::MultimodalLooker, None),
        None
    );
}

#[test]
fn a_target_without_an_image_requirement_is_never_refused() {
    let profiles = [("p", vec![incapable("blind")])];
    let mut agents = agents(true);
    agents.explorer.models = vec![ChainEntryConfig::route("base")];
    let model = build(
        &profiles,
        &[
            ("base", &[("p", "blind")]),
            ("visual", &[("p", "blind")]),
            ("looker", &[("p", "blind")]),
        ],
        agents,
        &[],
    );

    assert_eq!(model.image_target_refusal(Role::Explorer, None), None);
    assert_eq!(model.image_target_refusal(Role::Worker, None), None);
    assert_eq!(
        model.image_target_refusal(Role::Worker, Some("quick")),
        None
    );
}

#[test]
fn a_replaceable_model_answers_with_its_current_model() {
    let profiles = |sees: bool| [("p", vec![entry("m", Some(sees))])];
    let switchable =
        SwitchableModel::new(Arc::new(shared_chain(&profiles(false), &[("p", "m")], &[])));
    assert_eq!(switchable.hidden_image_targets(None), Some(BOTH));
    assert!(
        switchable
            .image_target_refusal(Role::MultimodalLooker, None)
            .is_some()
    );

    switchable.replace(Arc::new(shared_chain(&profiles(true), &[("p", "m")], &[])));

    assert_eq!(switchable.hidden_image_targets(None), Some(NONE));
    assert_eq!(
        switchable.image_target_refusal(Role::MultimodalLooker, None),
        None
    );
}

// S is judged with the tool-calling router because runs of both targets have tools.
#[test]
fn the_roles_of_the_image_targets_have_tools() {
    let read = providers::ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: "read".into(),
        description: String::new(),
        input_schema: serde_json::json!({}),
    };
    for role in [Role::MultimodalLooker, Role::Worker] {
        let offered = crate::ExecutionPolicy::for_role(role).filter_tool_specs(vec![read.clone()]);
        assert_eq!(offered.len(), 1, "{}", role.name());
    }
}
