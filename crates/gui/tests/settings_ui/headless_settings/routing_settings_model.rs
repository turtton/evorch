//! The routing draft over views the core would send.

use super::view_fixture::{candidate, provider, role, route, view};
use gui::model::routing_settings::{RouteCandidate, RoutingSettingsModel};
use workbench_protocol::namespaces::settings::{BindingSettingsView, ModelKind, ProviderKind};

fn local() -> workbench_protocol::namespaces::settings::BindingProvider {
    provider(
        "local",
        ProviderKind::OpenaiCompatible,
        "base",
        &[
            ("base", ModelKind::Chat),
            ("custom", ModelKind::Chat),
            ("external", ModelKind::Chat),
        ],
        false,
    )
}

fn fixture() -> BindingSettingsView {
    let mut worker = route(
        "worker",
        vec![
            candidate("local", Some("custom"), ModelKind::Chat),
            candidate("local", None, ModelKind::Chat),
        ],
    );
    worker.implicit_users = vec!["worker".into()];
    worker.efforts = vec!["minimal".into(), "high".into()];
    let other = route(
        "other",
        vec![candidate("local", Some("external"), ModelKind::Chat)],
    );
    view(vec![local()], vec![worker, other], vec![])
}

fn wire(profile: &str, model: Option<&str>) -> RouteCandidate {
    RouteCandidate {
        profile: profile.into(),
        model: model.map(Into::into),
        auto: false,
        ..Default::default()
    }
}

#[test]
fn seed_profile_models_come_from_the_view_in_its_order() {
    // Given: a profile listing an enabled model followed by a disabled model.
    let mut view = fixture();
    view.providers[0].models.truncate(2);
    view.providers[0].models[1].enabled = false;
    // When: seeding the routing editor choices.
    let model = RoutingSettingsModel::seed_from_view(&view);
    // Then: only enabled IDs remain, in the order the view lists them.
    assert_eq!(model.profile_models["local"], ["base"]);
}

#[test]
fn a_routes_effort_choices_are_what_the_core_resolved() {
    // Given: a view whose route lists the levels the core resolved for its candidates.
    let model = RoutingSettingsModel::seed_from_view(&fixture());
    // Then: the screen shows exactly those, and none for a route without any.
    assert_eq!(model.route_efforts["worker"], ["minimal", "high"]);
    assert!(model.route_efforts["other"].is_empty());
    assert!(!model.route_efforts.contains_key("missing"));
}

#[test]
fn duplicate_add_and_rename_never_overwrite_candidates() {
    // Given: 既存の異なるルート。
    let mut model = RoutingSettingsModel::seed_from_view(&fixture());
    let before = model.routes.clone();
    // When: 衝突する名前を指定する。
    assert!(model.add_route("worker").is_err());
    assert!(model.rename_route("other", "worker").is_err());
    assert!(model.add_route("  ").is_err());
    // Then: 既存データを上書きしない。
    assert_eq!(model.routes, before);
}

#[test]
fn seed_tracks_implicit_users_as_the_core_reports_them() {
    // Given: a view where worker is reached by its role name and other by nothing.
    let mut view = fixture();
    // When: seeding the routing editor.
    let model = RoutingSettingsModel::seed_from_view(&view);
    // Then: every existing route has an entry, independent of explicit route users.
    assert_eq!(model.implicit_route_users["worker"], ["worker"]);
    assert!(model.implicit_route_users["other"].is_empty());
    assert!(model.route_users["worker"].is_empty());
    view.routes[0].implicit_users.clear();
    view.routes[0].explicit_users = vec!["worker".into()];
    let explicit = RoutingSettingsModel::seed_from_view(&view);
    assert!(explicit.implicit_route_users["worker"].is_empty());
    assert_eq!(explicit.route_users["worker"], ["worker"]);
}

// Given: route drafts with a blank name, no candidate, an unknown profile or an empty one
// When: a draft is validated for saving
// Then: each is refused, a valid one is saved as it stands, and an invalid draft elsewhere does
// not stop another route
#[test]
fn a_route_draft_is_refused_when_it_cannot_be_saved() {
    for (name, candidates) in [
        (" ", vec![wire("local", None)]),
        ("worker", vec![]),
        ("worker", vec![wire("unknown", None)]),
        ("worker", vec![RouteCandidate::default()]),
    ] {
        let mut model = RoutingSettingsModel::seed_from_view(&fixture());
        model.routes = [(name.into(), candidates)].into();
        assert!(model.validated_route(name).is_err(), "{name:?}");
    }

    let mut model = RoutingSettingsModel::seed_from_view(&fixture());
    let saved = model.routes["worker"].clone();
    assert_eq!(
        model.validated_route("worker").expect("valid"),
        ("worker".to_owned(), saved)
    );
    model.routes.get_mut("other").unwrap().clear();
    assert!(model.validated_route("other").is_err());
    assert!(model.validated_route("worker").is_ok());
}

// Given: a saved route whose candidates are reordered and whose model override is blank
// When: it is validated for saving
// Then: the order is kept, the blank override becomes none and a typed model stays
#[test]
fn reordered_candidates_and_a_blank_override_are_saved_as_typed() {
    let mut model = RoutingSettingsModel::seed_from_view(&fixture());
    let candidates = model.routes.get_mut("worker").expect("worker");
    candidates.swap(0, 1);
    candidates[0].model = Some("  ".into());
    let (_, candidates) = model.validated_route("worker").expect("valid");
    assert_eq!(candidates[0].model, None);
    assert_eq!(candidates[1].model.as_deref(), Some("custom"));
}

// Given: a rename typed for a route, to a new name and to the name of another route
// When: the draft is validated
// Then: the new name keeps the candidates in their order, the old name is not used, and a name
// another route holds, saved or drafted, is refused; renaming twice keeps only the latest
#[test]
fn a_renamed_route_keeps_its_candidates_and_cannot_take_another_routes_name() {
    let mut model = RoutingSettingsModel::seed_from_view(&fixture());
    let saved = model.routes.clone();
    model.expanded.insert("worker".into());
    let expanded = model.expanded.clone();
    model.rename_route("worker", "first").expect("first");
    model.rename_route("worker", "latest").expect("latest");
    assert_eq!(model.routes, saved, "a rename is a draft until it is saved");
    let (name, candidates) = model.validated_route("worker").expect("valid");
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
    assert!(model.validated_route("worker").is_ok());
}

// Given: a model that is seeded from a view with two routes and one profile
// When: nothing is edited
// Then: every route and its candidate order are held as read and nothing is marked as edited
#[test]
fn seeding_keeps_every_route_and_candidate_unedited() {
    let view = fixture();
    let model = RoutingSettingsModel::seed_from_view(&view);
    assert_eq!(
        model.routes["worker"],
        [wire("local", Some("custom")), wire("local", None)]
    );
    assert_eq!(model.routes["other"], [wire("local", Some("external"))]);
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
    use gui::model::role_settings::RoleSettingsModel;
    let view = view(
        vec![local()],
        vec![],
        vec![role("explorer", &["role-model"])],
    );
    let agents = RoleSettingsModel::seed_from_view(&view).agents;
    let mut model = RoutingSettingsModel::seed_from_view(&view);
    model.add_prefill_route("role-model", &agents);
    let expected = vec![wire("local", None)];
    assert_eq!(model.routes["role-model"], expected);
    assert_eq!(model.pending_new_route.as_deref(), Some("role-model"));
    assert_eq!(model.route_users["role-model"], ["explorer"]);
    assert!(model.validation_error.is_none());
    assert_eq!(
        model
            .validated_route("role-model")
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
    use gui::model::role_settings::RoleSettingsModel;
    let view = fixture();
    let agents = RoleSettingsModel::seed_from_view(&view).agents;
    let mut model = RoutingSettingsModel::seed_from_view(&view);
    let routes = model.routes.clone();
    let implicit_users = model.implicit_route_users.clone();
    assert_eq!(implicit_users["worker"], ["worker"]);
    model.add_prefill_route("worker", &agents);
    assert_eq!(
        model.implicit_route_users, implicit_users,
        "a prefill keeps the users a route has by its role name"
    );
    assert_eq!(model.routes, routes);
    assert!(model.expanded.contains("worker"));
    assert_eq!(model.pending_new_route, None);
    assert!(model.validation_error.is_none());

    model.add_prefill_route("  ", &agents);
    assert_eq!(model.routes, routes, "a blank name adds no route");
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
