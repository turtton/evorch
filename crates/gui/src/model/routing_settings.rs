//! フォールバック順を保持するルーティング編集状態。

use std::collections::{BTreeMap, BTreeSet};

use super::model_attributes::AttributeOptions;
use workbench_protocol::namespaces::settings::{
    BindingProvider, BindingSettingsView, ModelKind, ProviderKind, RouteCandidate as WireCandidate,
};

/// One candidate of a route as it is drafted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RouteCandidate {
    /// The provider profile used.
    pub profile: String,
    /// The model override; without it the profile's default model is used.
    pub model: Option<String>,
    pub auto: bool,
    /// Sent with this candidate; the same model in another row with other attributes is
    /// another fallback member.
    pub speed: workbench_protocol::model_attributes::ModelSpeed,
    pub daybreak: workbench_protocol::model_attributes::DaybreakAccess,
}

impl RouteCandidate {
    pub fn to_wire(&self) -> WireCandidate {
        WireCandidate {
            provider_profile: self.profile.clone(),
            model: self.model.clone(),
            auto: self.auto,
            speed: self.speed,
            daybreak: self.daybreak,
        }
    }
}

/// The model overrides one route candidate can pick (ADR 0038).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelChoices {
    /// Enabled models of the candidate's profile with the route's kind.
    pub models: Vec<String>,
    /// Whether the profile's default model has the route's kind.
    pub profile_default: bool,
}

#[derive(Debug, Default)]
pub struct RoutingSettingsModel {
    pub routes: BTreeMap<String, Vec<RouteCandidate>>,
    /// The routes as last seeded or saved: edits are the difference from it.
    pub base_routes: BTreeMap<String, Vec<RouteCandidate>>,
    /// Why saving is disabled: an in-app write changed the saved routing under unsaved edits.
    pub conflict: Option<String>,
    pub route_users: BTreeMap<String, Vec<String>>,
    pub implicit_route_users: BTreeMap<String, Vec<String>>,
    pub routes_empty: bool,
    pub pending_new_route: Option<String>,
    pub origin_role_settings: bool,
    pub expanded: BTreeSet<String>,
    /// The routes added in this session, in the order they were added (the last is the newest).
    pub added: Vec<String>,
    /// The route whose card is open, which a save or discard is for (Model Settings shows one).
    pub selected: Option<String>,
    /// Routes whose saved candidates were changed elsewhere while they had unsaved edits:
    /// they are not saved over the newer file, only discarded.
    pub conflicted: BTreeSet<String>,
    /// The routes added in this session and not saved yet, by their temporary key. Set when the
    /// route is added; cleared only when its own save is confirmed or the draft is discarded. A
    /// saved route taking the key meanwhile does not change that: the draft stays a new route
    /// (and an unsaved one), so it is never sent as a change of the route that has the key.
    pub(super) new_routes: BTreeSet<String>,
    /// Submitted edits whose write was not confirmed, kept until explicitly discarded.
    pub(super) unconfirmed: BTreeSet<String>,
    pub profile_names: Vec<String>,
    pub profile_models: BTreeMap<String, Vec<String>>,
    /// The provider profiles a candidate picks from, with the kinds of their models (ADR 0038).
    pub providers: BTreeMap<String, ProviderInfo>,
    /// The kind each saved candidate resolves to, by (profile, model), for models a profile
    /// does not list.
    known_kinds: BTreeMap<(String, String), ModelKind>,
    /// The saved routes' users, by route.
    pub route_efforts: BTreeMap<String, Vec<String>>,
    pub route_name_edits: BTreeMap<String, String>,
    pub validation_error: Option<String>,
    pub profiles: super::role_profiles::RoleProfilePicker,
}

/// A provider profile as a candidate picks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    pub kind: ProviderKind,
    pub supports_image_generation: bool,
    pub default_model: String,
    pub default_kind: ModelKind,
    /// Every model with whether it is enabled and the kind it has.
    pub models: Vec<(String, bool, ModelKind)>,
    /// What the profile's adapter can carry, as the core judges it.
    pub attributes: workbench_protocol::model_attributes::AttributeReach,
}

impl From<&BindingProvider> for ProviderInfo {
    fn from(provider: &BindingProvider) -> Self {
        Self {
            kind: provider.kind,
            supports_image_generation: provider.supports_image_generation,
            default_model: provider.default_model.clone(),
            default_kind: provider.default_model_kind,
            models: provider
                .models
                .iter()
                .map(|model| (model.id.clone(), model.enabled, model.kind))
                .collect(),
            attributes: provider.attributes,
        }
    }
}

impl ProviderInfo {
    fn enabled_models(&self) -> impl Iterator<Item = &str> {
        self.models
            .iter()
            .filter(|(_, enabled, _)| *enabled)
            .map(|(id, _, _)| id.as_str())
    }
}

impl RoutingSettingsModel {
    /// The roles and categories whose saved chains name `route`, as settings addresses.
    pub fn explicit_users(&self, route: &str) -> Vec<String> {
        self.route_users.get(route).cloned().unwrap_or_default()
    }

    /// The roles that only reach `route` because it is named like the role.
    pub fn implicit_users(&self, route: &str) -> Vec<String> {
        self.implicit_route_users
            .get(route)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether the candidates serve both chat and image models.
    pub fn mixes_kinds(&self, candidates: &[RouteCandidate]) -> bool {
        self.candidate_kinds(candidates).len() > 1
    }

    fn candidate_kinds(&self, candidates: &[RouteCandidate]) -> Vec<ModelKind> {
        let mut kinds: Vec<ModelKind> = Vec::new();
        for kind in candidates
            .iter()
            .filter_map(|candidate| self.candidate_kind(candidate))
        {
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds
    }

    /// The kind a candidate resolves to: the model it names (its registration, else the one the
    /// route was saved with, else what its id implies), or the profile's default model. A
    /// candidate of an unknown profile that names no model has none.
    fn candidate_kind(&self, candidate: &RouteCandidate) -> Option<ModelKind> {
        match &candidate.model {
            Some(model) => Some(self.model_kind(&candidate.profile, model)),
            None => self
                .providers
                .get(&candidate.profile)
                .map(|provider| provider.default_kind),
        }
    }

    pub fn seed_from_view(view: &BindingSettingsView) -> Self {
        let routes: BTreeMap<String, Vec<RouteCandidate>> = view
            .routes
            .iter()
            .map(|route| {
                (
                    route.name.clone(),
                    route
                        .candidates
                        .iter()
                        .map(|candidate| RouteCandidate {
                            profile: candidate.provider_profile.clone(),
                            model: candidate.model.clone(),
                            auto: candidate.auto,
                            speed: candidate.speed,
                            daybreak: candidate.daybreak,
                        })
                        .collect(),
                )
            })
            .collect();
        let known_kinds = view
            .routes
            .iter()
            .flat_map(|route| &route.candidates)
            .filter_map(|candidate| {
                Some((
                    (candidate.provider_profile.clone(), candidate.model.clone()?),
                    candidate.kind?,
                ))
            })
            .collect();
        Self {
            routes: routes.clone(),
            base_routes: routes,
            route_users: view
                .routes
                .iter()
                .map(|route| (route.name.clone(), route.explicit_users.clone()))
                .collect(),
            implicit_route_users: view
                .routes
                .iter()
                .map(|route| (route.name.clone(), route.implicit_users.clone()))
                .collect(),
            route_efforts: view
                .routes
                .iter()
                .map(|route| (route.name.clone(), route.efforts.clone()))
                .collect(),
            routes_empty: view.routes.is_empty(),
            profile_names: view
                .providers
                .iter()
                .map(|provider| provider.name.clone())
                .collect(),
            profile_models: view
                .providers
                .iter()
                .map(|provider| {
                    (
                        provider.name.clone(),
                        ProviderInfo::from(provider)
                            .enabled_models()
                            .map(str::to_owned)
                            .collect(),
                    )
                })
                .collect(),
            providers: view
                .providers
                .iter()
                .map(|provider| (provider.name.clone(), ProviderInfo::from(provider)))
                .collect(),
            known_kinds,
            ..Self::default()
        }
    }

    /// Whether the route drafted under `key` is new, changed or renamed. A new route is always
    /// unsaved, whatever the saved routes hold under its key.
    pub fn route_is_dirty(&self, key: &str) -> bool {
        if self.unconfirmed.contains(key) {
            return true;
        }
        if self.routes.contains_key(key) && self.route_is_new(key) {
            return true;
        }
        let renamed = self
            .route_name_edits
            .get(key)
            .is_some_and(|draft| draft != key);
        match (self.routes.get(key), self.base_routes.get(key)) {
            (Some(draft), Some(saved)) => draft != saved || renamed,
            (Some(_), None) => true,
            _ => false,
        }
    }

    /// The keys of the routes with unsaved edits.
    pub fn dirty_routes(&self) -> Vec<String> {
        self.routes
            .keys()
            .filter(|key| self.route_is_dirty(key))
            .cloned()
            .collect()
    }

    /// Whether the route has never been saved: it was added here and not saved since, or the
    /// saved routes do not have it.
    pub fn route_is_new(&self, key: &str) -> bool {
        !self.base_routes.contains_key(key) || self.new_routes.contains(key)
    }

    /// The name `key` has now: the rename typed for it, else itself.
    pub fn shown_name<'a>(&'a self, key: &'a str) -> &'a str {
        self.route_name_edits.get(key).map_or(key, String::as_str)
    }

    /// Puts the route back to what is saved (a new one is dropped), leaving the other
    /// routes' edits alone.
    pub fn discard_route(&mut self, key: &str) {
        self.route_name_edits.remove(key);
        self.conflicted.remove(key);
        self.unconfirmed.remove(key);
        self.new_routes.remove(key);
        if self.pending_new_route.as_deref() == Some(key) {
            self.pending_new_route = None;
        }
        match self.base_routes.get(key) {
            Some(saved) => {
                self.routes.insert(key.into(), saved.clone());
            }
            None => {
                self.routes.remove(key);
            }
        }
        if self.selected.as_deref() == Some(key) && !self.routes.contains_key(key) {
            self.selected = None;
        }
        self.validation_error = None;
    }

    /// Puts every route in `keys` back to what is saved, with the conflicts and unconfirmed
    /// marks that belonged to them, and drops what was typed for a new name.
    pub fn discard_routes(&mut self, keys: &[String]) {
        for key in keys {
            self.discard_route(key);
        }
        self.conflicted.clear();
        self.unconfirmed.clear();
        self.new_routes.clear();
        self.route_name_edits.clear();
        self.pending_new_route = None;
    }

    pub fn retain_unconfirmed(&mut self, key: &str) {
        if self.route_is_dirty(key) {
            self.unconfirmed.insert(key.to_owned());
            self.conflicted.insert(key.to_owned());
        }
    }

    pub fn route_is_unconfirmed(&self, key: &str) -> bool {
        self.unconfirmed.contains(key)
    }

    /// Adds a route under a name that is free, to be renamed and saved. It is the open one.
    pub fn add_draft_route(&mut self) -> String {
        let taken = |name: &str| {
            self.routes.contains_key(name)
                || self.route_name_edits.values().any(|draft| draft == name)
        };
        let mut name = String::from("new-route");
        let mut suffix = 2;
        while taken(&name) {
            name = format!("new-route-{suffix}");
            suffix += 1;
        }
        self.add_route(&name).expect("a free name is valid");
        self.pending_new_route = Some(name.clone());
        self.selected = Some(name.clone());
        name
    }

    /// The name draft of `key`, checked against the other routes and drafts.
    ///
    /// # Errors
    /// The name is blank, or another route or draft has it.
    pub fn set_route_name(&mut self, key: &str, name: &str) -> Result<(), String> {
        let previous = self.route_name_edits.remove(key);
        let name = name.trim();
        if name == key {
            return Ok(());
        }
        let result = self.rename_route(key, name);
        if result.is_err()
            && let Some(previous) = previous
        {
            self.route_name_edits.insert(key.into(), previous);
        }
        result
    }

    /// Takes the saved-state fields of `view` and leaves the draft alone.
    pub fn refresh_references(&mut self, view: &BindingSettingsView) {
        let fresh = Self::seed_from_view(view);
        self.route_users = fresh.route_users;
        self.implicit_route_users = fresh.implicit_route_users;
        self.route_efforts = fresh.route_efforts;
        self.profile_names = fresh.profile_names;
        self.profile_models = fresh.profile_models;
        self.providers = fresh.providers;
        self.known_kinds = fresh.known_kinds;
    }

    /// Adds `logical` as the route a role binding asks for and returns to roles after saving.
    /// An existing route is shown instead of duplicated. `agents` is the role draft.
    pub fn add_prefill_route(&mut self, logical: &str, agents: &super::role_settings::Agents) {
        self.origin_role_settings = true;
        if self.routes.contains_key(logical) {
            self.expanded.insert(logical.into());
            return;
        }
        match self.add_route(logical) {
            Ok(()) => {
                // A route created for the image generator starts on an image model.
                if agents
                    .image_generator_chain()
                    .iter()
                    .any(|entry| entry.route == logical)
                    && let Some(candidate) = self.image_candidate()
                {
                    self.routes.insert(logical.into(), vec![candidate]);
                }
                self.pending_new_route = Some(logical.into());
                self.route_users
                    .insert(logical.into(), agents.explicit_users(logical));
                self.implicit_route_users
                    .insert(logical.into(), agents.implicit_users(logical));
            }
            Err(error) => self.validation_error = Some(error),
        }
    }

    pub fn add_route(&mut self, name: &str) -> Result<(), String> {
        self.validate_name(name)?;
        self.new_routes.insert(name.into());
        self.routes.insert(
            name.into(),
            vec![RouteCandidate {
                profile: self.profile_names.first().cloned().unwrap_or_default(),
                model: None,
                auto: false,
                ..Default::default()
            }],
        );
        self.expanded.insert(name.into());
        self.added.push(name.into());
        Ok(())
    }

    /// The kind of `model` served by `profile`: its registration, the kind a saved candidate
    /// resolved to, else what its id implies (ADR 0038).
    fn model_kind(&self, profile: &str, model: &str) -> ModelKind {
        self.providers
            .get(profile)
            .and_then(|provider| provider.models.iter().find(|(id, ..)| id == model))
            .map(|(_, _, kind)| *kind)
            .or_else(|| {
                self.known_kinds
                    .get(&(profile.to_owned(), model.to_owned()))
                    .copied()
            })
            .unwrap_or_else(|| ModelKind::infer(model))
    }

    /// The kind every candidate of `route` except `skip` shares, when they agree.
    pub fn route_kind(&self, route: &str, skip: Option<usize>) -> Option<ModelKind> {
        let others: Vec<_> = self
            .routes
            .get(route)
            .into_iter()
            .flatten()
            .enumerate()
            .filter(|(index, _)| Some(*index) != skip)
            .map(|(_, candidate)| candidate.clone())
            .collect();
        let kinds = self.candidate_kinds(&others);
        match kinds.len() {
            1 => kinds.first().copied(),
            _ => None,
        }
    }

    /// The model overrides candidate `index` of `route` can pick: enabled models of its
    /// profile with the kind the other candidates share, so a route never mixes kinds.
    pub fn model_choices(&self, route: &str, index: usize) -> ModelChoices {
        let Some(candidate) = self.routes.get(route).and_then(|list| list.get(index)) else {
            return ModelChoices::default();
        };
        self.choices_for_profile(&candidate.profile, self.route_kind(route, Some(index)))
    }

    fn choices_for_profile(&self, profile: &str, kind: Option<ModelKind>) -> ModelChoices {
        let fits = |model: &str| kind.is_none_or(|kind| self.model_kind(profile, model) == kind);
        ModelChoices {
            models: self
                .profile_models
                .get(profile)
                .into_iter()
                .flatten()
                .filter(|model| fits(model))
                .cloned()
                .collect(),
            profile_default: self
                .providers
                .get(profile)
                .is_some_and(|provider| kind.is_none_or(|kind| provider.default_kind == kind)),
        }
    }

    /// The speeds and Daybreak programs `candidate` can be given: what its profile's adapter
    /// carries, and within that what the model list `details` (by profile) says of the model it
    /// names, or of the profile's default. Never another candidate's model: each row is
    /// judged alone. An image model takes none.
    pub fn candidate_options(
        &self,
        candidate: &RouteCandidate,
        details: &BTreeMap<
            String,
            Vec<workbench_protocol::namespaces::settings::ModelCapabilities>,
        >,
    ) -> AttributeOptions {
        let Some(provider) = self.providers.get(&candidate.profile) else {
            return AttributeOptions::default();
        };
        if self.candidate_kind(candidate) == Some(ModelKind::ImageGeneration) {
            return AttributeOptions::default();
        }
        let model = candidate
            .model
            .as_deref()
            .unwrap_or(&provider.default_model);
        AttributeOptions::of(
            provider.attributes,
            Some(provider.kind),
            details
                .get(&candidate.profile)
                .and_then(|models| models.iter().find(|entry| entry.id == model)),
        )
    }

    /// Keeps on candidate `index` of `route` only the speed and Daybreak its own profile and
    /// model offer by `details`: called when the row is given another model or profile, or is
    /// a new copy, so that a value of the model it had (or an unconfirmed one) is not saved for
    /// the new one. The defaults are always offered, so the row can be chosen again.
    pub fn keep_offered_attributes(
        &mut self,
        route: &str,
        index: usize,
        details: &BTreeMap<
            String,
            Vec<workbench_protocol::namespaces::settings::ModelCapabilities>,
        >,
    ) {
        let Some(candidate) = self.routes.get(route).and_then(|list| list.get(index)) else {
            return;
        };
        let options = self.candidate_options(candidate, details);
        let candidate = &mut self.routes.get_mut(route).expect("route exists")[index];
        if !options.speed.offers(candidate.speed) {
            candidate.speed = Default::default();
        }
        if !options.daybreak.offers(candidate.daybreak) {
            candidate.daybreak = Default::default();
        }
    }

    /// Puts a copy of candidate `index` right after it, so the copy can be given other
    /// attributes: the same model in two rows is two fallback members when they differ.
    pub fn duplicate_candidate(&mut self, route: &str, index: usize) {
        if let Some(candidates) = self.routes.get_mut(route)
            && let Some(candidate) = candidates.get(index)
        {
            let copy = RouteCandidate {
                auto: false,
                ..candidate.clone()
            };
            candidates.insert(index + 1, copy);
        }
    }

    /// Changes the profile only if it can serve the route's kind. A missing fitting
    /// override is not `None`: that would silently select an incompatible default.
    /// Returns whether the change was accepted, leaving the candidate intact on failure.
    pub fn change_candidate_profile(&mut self, route: &str, index: usize, profile: &str) -> bool {
        let Some(original) = self.routes.get(route).and_then(|list| list.get(index)) else {
            return false;
        };
        let kind = self
            .route_kind(route, Some(index))
            .or_else(|| self.candidate_kind(original));
        let choices = self.choices_for_profile(profile, kind);
        let model = if original
            .model
            .as_ref()
            .map_or(choices.profile_default, |model| {
                choices.models.contains(model)
            }) {
            original.model.clone()
        } else if choices.profile_default {
            None
        } else if let Some(model) = choices.models.first() {
            Some(model.clone())
        } else {
            return false;
        };
        let candidate = &mut self.routes.get_mut(route).expect("route exists")[index];
        candidate.profile = profile.into();
        candidate.model = model;
        // What the new profile's adapter cannot carry at all would only be refused on save.
        let options = AttributeOptions::of(
            self.providers
                .get(profile)
                .map(|provider| provider.attributes)
                .unwrap_or_default(),
            self.providers.get(profile).map(|provider| provider.kind),
            None,
        );
        let candidate = &mut self.routes.get_mut(route).expect("route exists")[index];
        if options.speed.offer(candidate.speed).is_none() {
            candidate.speed = Default::default();
        }
        if options.daybreak.offer(candidate.daybreak).is_none() {
            candidate.daybreak = Default::default();
        }
        true
    }

    /// The candidate "Add candidate" appends to `route`: the first profile's default, or
    /// an image model when the route already serves image models.
    pub fn new_candidate(&self, route: &str) -> RouteCandidate {
        if self.route_kind(route, None) == Some(ModelKind::ImageGeneration)
            && let Some(candidate) = self.image_candidate()
        {
            return candidate;
        }
        RouteCandidate {
            profile: self.profile_names.first().cloned().unwrap_or_default(),
            model: None,
            auto: false,
            ..Default::default()
        }
    }

    /// The first enabled image model, preferring profiles that can generate images.
    fn image_candidate(&self) -> Option<RouteCandidate> {
        let supported = |profile: &String| {
            self.providers
                .get(profile)
                .is_some_and(|provider| provider.supports_image_generation)
        };
        let (preferred, others): (Vec<_>, Vec<_>) = self
            .profile_names
            .iter()
            .partition(|profile| supported(profile));
        preferred.into_iter().chain(others).find_map(|profile| {
            let model = self
                .profile_models
                .get(profile)?
                .iter()
                .find(|model| self.model_kind(profile, model) == ModelKind::ImageGeneration)?;
            Some(RouteCandidate {
                profile: profile.clone(),
                model: Some(model.clone()),
                auto: false,
                ..Default::default()
            })
        })
    }

    pub fn rename_route(&mut self, old: &str, name: &str) -> Result<(), String> {
        if old == name {
            return Ok(());
        }
        self.validate_name(name)?;
        self.route_name_edits
            .insert(old.to_string(), name.to_string());
        Ok(())
    }

    fn validate_name(&self, name: &str) -> Result<(), String> {
        if name.trim().is_empty()
            || self.routes.contains_key(name)
            || self.route_name_edits.values().any(|draft| draft == name)
        {
            return Err("routing.routes: Enter a non-blank, unique logical model name".into());
        }
        Ok(())
    }

    /// The name and candidates `key` would be saved with: its draft alone, checked against the
    /// saved routes and the names the other drafts have, so another route's unsaved edits cannot
    /// stop this one. The core checks the rest.
    ///
    /// # Errors
    /// The name is blank or taken, there is no candidate, or a candidate has no existing profile.
    pub fn validated_route(&self, key: &str) -> Result<(String, Vec<RouteCandidate>), String> {
        let name = self.shown_name(key).trim().to_owned();
        let draft = self
            .routes
            .get(key)
            .ok_or_else(|| format!("routing.routes.{key}: This route no longer exists"))?;
        let taken = (name != key && self.base_routes.contains_key(&name))
            || self
                .routes
                .keys()
                .any(|other| other != key && self.shown_name(other) == name);
        if name.is_empty() || taken {
            return Err(format!(
                "routing.routes: Enter a non-blank, unique logical model name (route '{key}')"
            ));
        }
        if draft.is_empty() {
            return Err(format!(
                "routing.routes.{name}: Each route needs a logical model name and at least one candidate"
            ));
        }
        let mut candidates = draft.clone();
        for candidate in &mut candidates {
            if candidate.profile.trim().is_empty()
                || !self.profile_names.contains(&candidate.profile)
            {
                return Err(format!(
                    "routing.routes.{name}.profile: Select an existing provider profile"
                ));
            }
            if candidate
                .model
                .as_ref()
                .is_some_and(|model| model.trim().is_empty())
            {
                candidate.model = None;
            }
        }
        Ok((name, candidates))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::settings::ProviderKind;

    use crate::model::view_fixture::{candidate, provider, role, route, view};

    fn two_routes() -> BindingSettingsView {
        let local = provider(
            "local",
            ProviderKind::OpenaiCompatible,
            "base",
            &[("custom", ModelKind::Chat), ("external", ModelKind::Chat)],
            false,
        );
        let routes = [("worker", "custom"), ("other", "external")].map(|(name, model)| {
            route(name, vec![candidate("local", Some(model), ModelKind::Chat)])
        });
        view(vec![local], routes.to_vec(), vec![])
    }

    #[test]
    fn seed_lists_roles_for_existing_routes() {
        // Given: 既存ルートとその論理名を使用するロール。
        let mut view = view(
            vec![],
            vec![route("shared", vec![])],
            vec![role("explorer", &["shared"])],
        );
        view.routes[0].explicit_users = vec!["explorer".into()];
        // When: 設定を初期化する。
        let model = RoutingSettingsModel::seed_from_view(&view);
        // Then: 使用ロールと明示ルートの存在が反映される。
        assert_eq!(model.route_users["shared"], vec!["explorer"]);
        assert!(!model.routes_empty);
    }

    // Given: a route that already has a pending rename
    // When: it is renamed again, another route asks for that name, and a clash is typed
    // Then: only the latest draft is kept, no other route can take it, a refused name leaves the
    // draft as it was, and typing the original name back drops the draft
    #[test]
    fn renaming_the_same_route_again_keeps_only_the_latest_draft() {
        let mut model = RoutingSettingsModel::seed_from_view(&two_routes());
        model.set_route_name("worker", "first").expect("first");
        model.set_route_name("worker", "latest").expect("latest");
        assert_eq!(model.shown_name("worker"), "latest");
        assert_eq!(model.route_name_edits.len(), 1);
        assert!(model.route_is_dirty("worker"));

        assert!(model.set_route_name("other", "latest").is_err());
        assert_eq!(model.shown_name("other"), "other");
        assert_eq!(model.route_name_edits.len(), 1);

        assert!(model.set_route_name("worker", "other").is_err());
        assert_eq!(model.shown_name("worker"), "latest");

        model.set_route_name("worker", "worker").expect("back");
        assert_eq!(model.shown_name("worker"), "worker");
        assert!(model.route_name_edits.is_empty());
        assert!(!model.route_is_dirty("worker"));
    }

    // Given: a model with no edits / When: a route is "renamed" to its own name / Then: nothing is
    // a draft and no route is dirty (an identity rename is not a rename; #888)
    #[test]
    fn an_identity_rename_and_no_edits_leave_no_route_dirty() {
        let mut model = RoutingSettingsModel::seed_from_view(&two_routes());
        assert!(model.route_name_edits.is_empty());
        assert!(model.dirty_routes().is_empty());
        model.set_route_name("worker", "worker").expect("identity");
        assert!(model.route_name_edits.is_empty());
        assert!(!model.route_is_dirty("worker"));
        assert!(model.dirty_routes().is_empty());
    }

    // Given: a new route added here, whose temporary key another client then saves, and views that
    //        hold the key with the same candidates, with other ones, and not at all
    // When: the views are adopted one after the other, with the route still unnamed, renamed, and
    //       renamed and then renamed back
    // Then: after every view the route is a new route and an unsaved one, and once the key has been
    //       in the file it stays in conflict, whatever the next view holds
    #[test]
    fn a_new_route_the_file_took_the_key_of_stays_new_unsaved_and_in_conflict() {
        use crate::model::bindings::Bindings;
        let file = |theirs: Option<Vec<WireView>>| {
            let mut view = two_routes();
            if let Some(candidates) = theirs {
                view.routes.push(route("new-route", candidates));
            }
            Bindings::new(view)
        };
        type WireView = workbench_protocol::namespaces::settings::RouteCandidateView;
        let same = || Some(vec![candidate("local", None, ModelKind::Chat)]);
        let other = || Some(vec![candidate("local", Some("custom"), ModelKind::Chat)]);
        for rename in [None, Some("quick"), Some("back")] {
            let mut model = RoutingSettingsModel::seed_from_view(&two_routes());
            let key = model.add_draft_route();
            assert_eq!(key, "new-route");
            if let Some(name) = rename {
                model.set_route_name(&key, "quick").expect("a free name");
                if name == "back" {
                    model.set_route_name(&key, &key).expect("the key again");
                }
            }
            let mut in_file = false;
            for (step, theirs) in [None, same(), same(), other(), None, same()]
                .into_iter()
                .enumerate()
            {
                in_file |= theirs.is_some();
                file(theirs).adopt_routing(&mut model, &[], None);
                let case = format!("{rename:?} step {step}");
                assert!(model.route_is_new(&key), "{case}");
                assert!(model.route_is_dirty(&key), "{case}");
                assert!(model.dirty_routes().contains(&key), "{case}");
                assert_eq!(model.conflicted.contains(&key), in_file, "{case}");
            }
        }
    }
}
