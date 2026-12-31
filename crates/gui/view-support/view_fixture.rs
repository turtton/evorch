//! Views of one role profile as the core sends them, for tests that seed the Routing and Agent
//! roles drafts. The values are the core's to decide in production; a test states them here.
#![allow(dead_code)]

use workbench_protocol::namespaces::settings::{
    BindingModel, BindingProvider, BindingSettingsView, BindingValue, CategoryBinding, ChainEntry,
    ModelKind, ProviderKind, RoleBinding, RouteCandidateView, RouteView, SettingsRevision,
};

pub fn revision(letter: char) -> SettingsRevision {
    SettingsRevision::new(letter.to_string().repeat(64)).expect("a revision")
}

pub fn provider(
    name: &str,
    kind: ProviderKind,
    default_model: &str,
    models: &[(&str, ModelKind)],
    supports_image_generation: bool,
) -> BindingProvider {
    BindingProvider {
        name: name.into(),
        kind,
        supports_image_generation,
        default_model: default_model.into(),
        default_model_kind: models
            .iter()
            .find(|(id, _)| *id == default_model)
            .map_or(ModelKind::Chat, |(_, kind)| *kind),
        models: models
            .iter()
            .map(|(id, kind)| BindingModel {
                id: (*id).into(),
                enabled: true,
                kind: *kind,
            })
            .collect(),
        attributes: Default::default(),
    }
}

pub fn candidate(profile: &str, model: Option<&str>, kind: ModelKind) -> RouteCandidateView {
    RouteCandidateView {
        provider_profile: profile.into(),
        model: model.map(Into::into),
        auto: false,
        kind: Some(kind),
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

/// A route that fits the chains of its candidates' kind: conversation for chat models, the
/// image generator for image models, both when it has no candidate.
pub fn route(name: &str, candidates: Vec<RouteCandidateView>) -> RouteView {
    let all = |wanted: ModelKind| {
        candidates
            .iter()
            .all(|candidate| candidate.kind == Some(wanted))
    };
    RouteView {
        name: name.into(),
        fits_conversation: all(ModelKind::Chat),
        fits_image_generation: all(ModelKind::ImageGeneration),
        candidates,
        efforts: Vec::new(),
        explicit_users: Vec::new(),
        implicit_users: Vec::new(),
    }
}

pub fn chain(routes: &[&str]) -> BindingValue {
    BindingValue {
        models: routes
            .iter()
            .map(|route| ChainEntry {
                when_unavailable: Default::default(),
                preset: None,
                route: (*route).into(),
                reasoning_effort: None,
            })
            .collect(),
        ..BindingValue::default()
    }
}

pub fn role(address: &str, routes: &[&str]) -> RoleBinding {
    RoleBinding {
        role: address.into(),
        binding: chain(routes),
        categories: Vec::new(),
    }
}

pub fn category(name: &str, routes: &[&str]) -> CategoryBinding {
    CategoryBinding {
        category: name.into(),
        binding: chain(routes),
    }
}

pub fn view(
    providers: Vec<BindingProvider>,
    routes: Vec<RouteView>,
    roles: Vec<RoleBinding>,
) -> BindingSettingsView {
    BindingSettingsView {
        revision: revision('a'),
        profile: "default".into(),
        profiles: vec!["default".into()],
        providers,
        routes,
        roles,
        problem: None,
        image_input: None,
    }
}
