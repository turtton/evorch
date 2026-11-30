use super::view_fixture::{candidate, category, chain, provider, role, route, view};
use gui::model::role_settings::{ChainEntry, ROLES, RoleInfo, RoleSettingsModel, parts, parts_mut};
use workbench_protocol::namespaces::settings::{ModelKind, ProviderKind};

#[test]
fn picker_uses_route_keys_and_explicit_bindings_only() {
    // Given: a provider with enabled models, one declared route and one explicit binding.
    let providers = vec![provider(
        "local",
        ProviderKind::OpenaiCompatible,
        "enabled",
        &[("enabled", ModelKind::Chat)],
        false,
    )];
    let routes = vec![route(
        "declared-route",
        vec![candidate("local", None, ModelKind::Chat)],
    )];
    let roles = vec![role("roles.web_researcher", &["explicit-binding"])];
    // When: seeding picker options.
    let editor = RoleSettingsModel::seed_from_view(&view(providers, routes, roles));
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
}

fn role_info(key: &str) -> &'static RoleInfo {
    ROLES
        .iter()
        .find(|role| role.key == key)
        .expect("a listed role")
}

fn compactor_editor() -> RoleSettingsModel {
    RoleSettingsModel::seed_from_view(&view(vec![], vec![], vec![role("roles.compactor", &[])]))
}

// Given: a compactor binding with a non-finite or out-of-range temperature, a zero token
// limit or a blank route, and a worker binding that is invalid
// When: the compactor is checked before it is saved
// Then: each is refused with the field that is wrong, a valid binding passes, and the other
// role's invalid edit does not stop the compactor
#[test]
fn a_roles_generation_and_routes_are_checked_before_it_is_saved() {
    let compactor = role_info("compactor");
    for temperature in [f64::NAN, 2.1] {
        let mut editor = compactor_editor();
        parts_mut(&mut editor.agents, compactor.address)
            .0
            .generation
            .temperature = Some(temperature);
        let error = editor.validate_role(compactor).unwrap_err();
        assert!(
            error.contains("agents.roles.compactor.generation.temperature"),
            "{error}"
        );
    }
    let mut editor = compactor_editor();
    let binding = parts_mut(&mut editor.agents, compactor.address).0;
    binding.generation.max_tokens = Some(0);
    assert!(editor.validate_role(compactor).is_err());
    let binding = parts_mut(&mut editor.agents, compactor.address).0;
    binding.generation.max_tokens = Some(4096);
    binding.generation.temperature = Some(0.25);
    binding.models = vec![ChainEntry::route("   ")];
    assert!(editor.validate_role(compactor).is_err());
    let binding = parts_mut(&mut editor.agents, compactor.address).0;
    binding.models = vec![ChainEntry::with_effort("summary-route", "high")];
    assert!(editor.validate_role(compactor).is_ok());

    parts_mut(&mut editor.agents, "worker").0.models = vec![ChainEntry::route(" ")];
    assert!(editor.validate_role(role_info("worker")).is_err());
    assert!(editor.validate_role(compactor).is_ok());
}

// Given: reviewer categories the core offers
// When: a category's chain or generation is edited into something invalid
// Then: the role is refused with the path of that category, and passes again once it is valid
#[test]
fn a_category_is_checked_with_its_own_fields() {
    let reviewer = role_info("reviewer");
    let mut binding = role("reviewer", &[]);
    binding.categories = ["plan-review", "tool-execution"]
        .map(|name| category(name, &["kept"]))
        .to_vec();
    let mut editor = RoleSettingsModel::seed_from_view(&view(vec![], vec![], vec![binding]));
    assert!(editor.validate_role(reviewer).is_ok());

    for name in ["plan-review", "tool-execution"] {
        let set = |editor: &mut RoleSettingsModel| {
            parts_mut(&mut editor.agents, "reviewer")
                .1
                .and_then(|categories| categories.get_mut(name))
                .expect("an overridden category")
                .clone()
        };
        let mut edited = set(&mut editor);
        let write = |editor: &mut RoleSettingsModel, value: gui::model::role_settings::Binding| {
            *parts_mut(&mut editor.agents, "reviewer")
                .1
                .and_then(|categories| categories.get_mut(name))
                .expect("an overridden category") = value;
        };
        let original = edited.clone();
        edited.models = vec![ChainEntry::route("   ")];
        write(&mut editor, edited.clone());
        let message = editor.validate_role(reviewer).unwrap_err();
        assert!(
            message.contains(&format!("agents.reviewer.categories.{name}.models")),
            "{message}"
        );
        edited.models = original.models.clone();
        edited.generation.temperature = Some(3.0);
        write(&mut editor, edited.clone());
        let message = editor.validate_role(reviewer).unwrap_err();
        assert!(
            message.contains(&format!(
                "reviewer.categories.{name}.generation.temperature"
            )),
            "{message}"
        );
        write(&mut editor, original);
        assert!(editor.validate_role(reviewer).is_ok());
    }
}

// Given: roles and categories with overrides, and a role bound to a route no profile declares
// When: the editor is seeded and a role is checked
// Then: nothing is lost or invented, a role is sent as the view held it, and an unknown route
// name is accepted (the form warns)
#[test]
fn seeding_keeps_every_binding_and_an_unrouted_name_is_allowed() {
    let mut compactor = role("roles.compactor", &["summary-route"]);
    compactor.binding.models[0].reasoning_effort = Some("high".into());
    compactor.binding.preset = Some("compactor-preset".into());
    compactor.binding.generation.max_tokens = Some(4096);
    let mut worker = role("worker", &[]);
    worker.categories = vec![category("quick", &[]), category("wide", &[])];
    worker.categories[0].binding.generation.temperature = Some("0.25".into());
    let roles = vec![
        compactor.clone(),
        worker.clone(),
        role("roles.web_researcher", &["research-model"]),
    ];
    let mut editor = RoleSettingsModel::seed_from_view(&view(vec![], vec![], roles));
    for route in ["summary-route", "research-model"] {
        assert!(editor.logical_models.iter().any(|name| name == route));
    }
    for listed in &ROLES {
        assert!(editor.validate_role(listed).is_ok(), "{}", listed.key);
    }
    // What a save sends is what the view held: the unset category included.
    let (binding, categories) = editor.role_wire(role_info("compactor"));
    assert_eq!(binding, compactor.binding);
    assert!(categories.is_empty());
    let (binding, categories) = editor.role_wire(role_info("worker"));
    assert_eq!(binding, worker.binding);
    assert_eq!(categories, worker.categories);

    parts_mut(&mut editor.agents, "roles.web_researcher")
        .0
        .models = vec![ChainEntry::route("unknown")];
    assert!(editor.validate_role(role_info("web_researcher")).is_ok());
    assert!(!editor.route_names.contains("unknown"));
    assert_eq!(parts(&editor.agents, "roles.advisor").0.models, []);
    let _ = chain(&[]);
}

// Given: a draft temperature too small for the plain text to fit the wire bound
// When: the binding is turned into what the save sends
// Then: it is the exponent text the core shows, which reads back as the same number
#[test]
fn a_tiny_temperature_is_sent_in_the_form_the_core_shows() {
    let mut editor = compactor_editor();
    let binding = parts_mut(&mut editor.agents, "roles.compactor").0;
    binding.generation.temperature = Some(1e-50);
    let wire = binding.to_wire();
    assert_eq!(wire.generation.temperature.as_deref(), Some("1e-50"));
    assert_eq!(wire.generation.temperature_value().unwrap(), Some(1e-50));
}
