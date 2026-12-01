//! GUI model contracts for model kinds and the image generator chain (ADR 0038). The kind of
//! every model and the routes each chain may use are the core's to say; these tests give the
//! screen a view that says them.

use super::view_fixture::{candidate, provider, role, route, view};
use gui::model::role_settings::{ChainPurpose, RoleSettingsModel};
use gui::model::routing_settings::{RouteCandidate, RoutingSettingsModel};
use workbench_protocol::namespaces::settings::{BindingSettingsView, ModelKind, ProviderKind};

fn fixture(image_chain: &[&str], other_chain: &[&str]) -> BindingSettingsView {
    use ModelKind::{Chat, ImageGeneration as Image};
    let providers = vec![
        provider(
            "openai",
            ProviderKind::Openai,
            "gpt-5",
            &[("gpt-5", Chat), ("gpt-image-1", Image), ("dall-e-3", Image)],
            true,
        ),
        provider(
            "local",
            ProviderKind::OpenaiCompatible,
            "local-chat",
            &[("local-chat", Chat), ("gpt-image-1", Image)],
            false,
        ),
    ];
    let mut local_image = route(
        "local-image",
        vec![candidate("local", Some("gpt-image-1"), Image)],
    );
    // The profile cannot generate images, and the route is no chat route either.
    local_image.fits_image_generation = false;
    let mut mixed = route(
        "mixed",
        vec![
            candidate("openai", None, Chat),
            candidate("openai", Some("dall-e-3"), Image),
        ],
    );
    mixed.fits_conversation = false;
    let routes = vec![
        route("chat", vec![candidate("openai", None, Chat)]),
        route(
            "image",
            vec![candidate("openai", Some("gpt-image-1"), Image)],
        ),
        local_image,
        mixed,
        route("empty", vec![]),
    ];
    let mut roles = vec![role("roles.image_generator", image_chain)];
    roles.push(role("explorer", other_chain));
    view(providers, routes, roles)
}

#[test]
fn chains_offer_only_routes_of_their_kind() {
    // Given: chat, image, mixed, empty and unsupported-provider image routes, plus a
    // chain naming a route that does not exist yet.
    let model = RoleSettingsModel::seed_from_view(&fixture(&[], &["planned"]));
    // When
    let conversation = model.chain_routes(ChainPurpose::Conversation);
    let image = model.chain_routes(ChainPurpose::ImageGeneration);
    // Then: empty and undefined routes fit both; mixed routes fit neither.
    assert_eq!(conversation.heads, ["chat", "empty", "planned"]);
    assert_eq!(
        conversation.existing,
        ["chat", "empty"].map(String::from).into()
    );
    assert_eq!(
        conversation.misfits,
        ["image", "local-image", "mixed"].map(String::from).into()
    );
    assert_eq!(image.heads, ["empty", "image", "planned"]);
    assert_eq!(
        image.misfits,
        ["chat", "local-image", "mixed"].map(String::from).into()
    );
}

#[test]
fn route_candidates_offer_only_models_of_the_route_kind() {
    // Given
    let mut model = RoutingSettingsModel::seed_from_view(&fixture(&["image"], &[]));
    // When / Then: a candidate of an image route sees image models only, without the
    // chat profile default; a lone candidate sees every model.
    model
        .routes
        .get_mut("image")
        .expect("route")
        .push(RouteCandidate {
            profile: "openai".into(),
            model: Some("dall-e-3".into()),
            auto: false,
            ..Default::default()
        });
    let choices = model.model_choices("image", 1);
    assert_eq!(choices.models, ["gpt-image-1", "dall-e-3"]);
    assert!(!choices.profile_default);
    let lone = model.model_choices("chat", 0);
    assert_eq!(lone.models, ["gpt-5", "gpt-image-1", "dall-e-3"]);
    assert!(lone.profile_default);
    // Adding a candidate to an image route starts on an image model of a profile that
    // can generate images.
    assert_eq!(
        model.new_candidate("image"),
        RouteCandidate {
            profile: "openai".into(),
            model: Some("gpt-image-1".into()),
            auto: false,
            ..Default::default()
        }
    );
    assert_eq!(model.new_candidate("chat").model, None);
    // Moving a candidate to a profile keeps the route's kind.
    model.routes.get_mut("image").expect("route")[1].model = None;
    assert!(model.change_candidate_profile("image", 1, "local"));
    assert_eq!(
        model.routes["image"][1].model.as_deref(),
        Some("gpt-image-1")
    );
}

#[test]
fn changing_to_a_chat_only_profile_never_inserts_an_incompatible_default() {
    // Given: the profile the route would move to lists chat models only.
    let mut view = fixture(&[], &[]);
    view.providers[1]
        .models
        .retain(|model| model.kind == ModelKind::Chat);
    for count in [1, 2] {
        let mut model = RoutingSettingsModel::seed_from_view(&view);
        let original = model.routes["image"][0].clone();
        model
            .routes
            .insert("image".into(), vec![original.clone(); count]);
        assert!(!model.change_candidate_profile("image", count - 1, "local"));
        assert_eq!(model.routes["image"][count - 1], original);
        assert!(!model.change_candidate_profile("image", count - 1, "unknown"));
        assert_eq!(model.routes["image"][count - 1], original);
    }
}

// Given: the image generator names a route that does not exist yet
// When: role settings open routing settings to create it
// Then: its first candidate is an image model of a profile that can generate images
#[test]
fn a_route_created_for_the_image_generator_starts_on_an_image_model() {
    let view = fixture(&["new-image"], &[]);
    let roles = RoleSettingsModel::seed_from_view(&view);
    let mut model = RoutingSettingsModel::seed_from_view(&view);
    model.add_prefill_route("new-image", &roles.agents);
    assert_eq!(
        model.routes["new-image"],
        [RouteCandidate {
            profile: "openai".into(),
            model: Some("gpt-image-1".into()),
            auto: false,
            ..Default::default()
        }]
    );
    model
        .validated_route("new-image")
        .expect("the new route fits its chain");
}
