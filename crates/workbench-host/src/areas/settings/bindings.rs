//! The Routing, Agent roles and role profile screens of the `settings` area: the view of one
//! role profile of the saved file, and the typed saves that change it: every unsaved route in
//! one write, or one role.
//!
//! * The view is answered from what the last read of the file found (the revision, the file's
//!   own text composed over the built-in layer): the query handler never reads the disk, and
//!   the revision it quotes is the hash of the very bytes the view was made from. The image
//!   input warnings sent beside it use the models.dev data already in memory.
//! * A save edits the text of `config.toml` as the file holds it, not the effective
//!   configuration: what an included file or the environment says is never written into the file.
//!   The layered configuration the edit composes is then checked by [`ConfigStore::save_edited`]
//!   as for every settings save (revision, restart targets, strict load); this module adds no
//!   rule of its own to that check, so an edit that a higher layer outranks still saves, and
//!   one that makes the layered configuration invalid is refused.
use super::image_input_check;
use super::store::{SaveError, provider_kind};
use super::*;
use config::{
    AgentsConfig, CategoryBindingConfig, ChainEntryConfig, ChainPurpose, Config,
    DEFAULT_ROLE_PROFILE, GenerationOverridesConfig, ProviderProfileConfig, ProviderTypeConfig,
    RoleBindingConfig, RoleProfileBindings, RoleProfileConfig, RouteCandidateConfig, RoutingConfig,
    is_valid_role_profile_name,
};
use std::collections::{BTreeMap, BTreeSet};
use workbench_protocol::namespaces::settings::{
    BindingModel, BindingProvider, BindingSettingsView, BindingValue, CategoryBinding, ChainEntry,
    ChainWhenUnavailable, CreateRoleProfile, DeleteRoleProfile, DeleteRoute, GenerationOverrides,
    MAX_DOCUMENT_BYTES, MAX_MODELS, ModelKind, RoleBinding, RouteCandidate, RouteCandidateView,
    RouteView, SaveRoleBinding, SaveRouting, SettingsProblem, SettingsSnapshot,
};

/// The most the serialized view may weigh, so it fits a frame with room to spare.
pub(super) const MAX_VIEW_BYTES: usize = 512 * 1024;

/// What the Claude subscription accepts is the transport's, and the other kinds accept the
/// levels written for the model, or this common set.
const DEFAULT_EFFORT_LEVELS: [&str; 7] =
    ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

fn role_key(address: &str) -> Option<&'static str> {
    config::agent_roles::role_by_address(address).map(|entry| entry.key)
}

type RoleParts<'a> = (
    &'a RoleBindingConfig,
    Option<&'a BTreeMap<String, CategoryBindingConfig>>,
);

fn parts<'a>(agents: &'a AgentsConfig, address: &str) -> Option<RoleParts<'a>> {
    Some(match address {
        "orchestrator" => (
            &agents.orchestrator.base,
            Some(&agents.orchestrator.categories),
        ),
        "explorer" => (&agents.explorer, None),
        "worker" => (&agents.worker.base, None),
        "reviewer" => (&agents.reviewer.base, Some(&agents.reviewer.categories)),
        "roles.web_researcher" => (&agents.roles.web_researcher, None),
        "roles.planner" => (&agents.roles.planner, None),
        "roles.advisor" => (
            &agents.roles.advisor.base,
            Some(&agents.roles.advisor.categories),
        ),
        "roles.multimodal_looker" => (&agents.roles.multimodal_looker, None),
        "roles.evaluator" => (&agents.roles.evaluator, None),
        "roles.compactor" => (&agents.roles.compactor, None),
        "roles.image_generator" => (&agents.roles.image_generator, None),
        _ => return None,
    })
}

type RolePartsMut<'a> = (
    &'a mut RoleBindingConfig,
    Option<&'a mut BTreeMap<String, CategoryBindingConfig>>,
);

fn parts_mut<'a>(agents: &'a mut AgentsConfig, address: &str) -> Option<RolePartsMut<'a>> {
    Some(match address {
        "orchestrator" => (
            &mut agents.orchestrator.base,
            Some(&mut agents.orchestrator.categories),
        ),
        "explorer" => (&mut agents.explorer, None),
        "worker" => (&mut agents.worker.base, None),
        "reviewer" => (
            &mut agents.reviewer.base,
            Some(&mut agents.reviewer.categories),
        ),
        "roles.web_researcher" => (&mut agents.roles.web_researcher, None),
        "roles.planner" => (&mut agents.roles.planner, None),
        "roles.advisor" => (
            &mut agents.roles.advisor.base,
            Some(&mut agents.roles.advisor.categories),
        ),
        "roles.multimodal_looker" => (&mut agents.roles.multimodal_looker, None),
        "roles.evaluator" => (&mut agents.roles.evaluator, None),
        "roles.compactor" => (&mut agents.roles.compactor, None),
        "roles.image_generator" => (&mut agents.roles.image_generator, None),
        _ => return None,
    })
}

fn visible_categories(role: &str) -> impl Iterator<Item = &'static str> + use<'_> {
    config::agent_categories::settings_categories()
        .filter(move |category| category.role == role)
        .map(|category| category.id.as_str())
}

fn kind_of(kind: config::ModelKind) -> ModelKind {
    match kind {
        config::ModelKind::Chat => ModelKind::Chat,
        config::ModelKind::ImageGeneration => ModelKind::ImageGeneration,
    }
}

/// What the last read of the file found, for the view to be made from.
#[derive(Clone)]
pub(super) struct SavedBindings {
    revision: SettingsRevision,
    config: Result<Arc<Config>, SettingsProblem>,
    /// The providers whose layered `supports_fast` is on, from the snapshot of the same read (the
    /// value the provider screen shows). The only part of the view that is not the file alone.
    fast_enabled: BTreeSet<String>,
}

impl SavedBindings {
    /// The revision of the bytes this was made from.
    #[cfg(test)]
    pub(super) fn revision(&self) -> &SettingsRevision {
        &self.revision
    }

    /// The view's source from a file read once by [`ConfigStore::saved_text`], the read the
    /// snapshot of the same moment is made from. A snapshot that has a problem names no provider as
    /// having Fast enabled, so Fast is held back rather than offered.
    pub(super) fn of(
        saved: &(SettingsRevision, Result<String, SettingsProblem>),
        snapshot: &SettingsSnapshot,
    ) -> Self {
        let (revision, text) = saved;
        let fast_enabled = if snapshot.problem.is_some() {
            BTreeSet::new()
        } else {
            snapshot
                .providers
                .iter()
                .filter(|provider| provider.supports_fast)
                .map(|provider| provider.name.clone())
                .collect()
        };
        let config = match text {
            Ok(text) => Config::load_standalone_text(text)
                .map(Arc::new)
                .map_err(|_| SettingsProblem::InvalidConfig),
            Err(problem) => Err(*problem),
        };
        Self {
            revision: revision.clone(),
            config,
            fast_enabled,
        }
    }
}

// ---- the view ---------------------------------------------------------------

/// The Claude subscription offers the levels the SDK's `effort` option can express, bounded by what
/// the profile writes for the model. Which of them the model takes is what the launched Claude Code
/// reports at the session's start, so a level offered here may still be refused there (naming the
/// levels the model takes); `effort_levels` of the profile narrows what is offered. Every other kind
/// takes the levels written for the model or the common set.
fn candidate_efforts(profile: &ProviderProfileConfig, model: &str) -> Vec<String> {
    let written = profile.effort_levels_by_model();
    let levels = written.get(model).map(Vec::as_slice);
    if profile.provider_type == ProviderTypeConfig::AnthropicSubscription {
        let supported = providers::provider::claude_agent_sdk::SDK_EFFORTS;
        return levels.map_or_else(
            || supported.iter().map(|level| (*level).to_owned()).collect(),
            |levels| {
                levels
                    .iter()
                    .filter(|level| supported.contains(&level.as_str()))
                    .cloned()
                    .collect()
            },
        );
    }
    levels.map_or_else(
        || DEFAULT_EFFORT_LEVELS.map(str::to_owned).into(),
        <[String]>::to_vec,
    )
}

/// The levels a chain entry naming the route can pick: the union over the candidates, in
/// order. The Claude API and Cursor profiles accept no general effort and add nothing.
fn route_efforts(config: &Config, candidates: &[RouteCandidateConfig]) -> Vec<String> {
    let mut choices: Vec<String> = Vec::new();
    for candidate in candidates {
        let Some(profile) = config.providers.get(&candidate.profile) else {
            continue;
        };
        if matches!(
            profile.provider_type,
            ProviderTypeConfig::Anthropic | ProviderTypeConfig::Cursor
        ) {
            continue;
        }
        let model = candidate.model.as_ref().unwrap_or(&profile.default_model);
        for effort in candidate_efforts(profile, model) {
            if !choices.contains(&effort) {
                choices.push(effort);
            }
        }
    }
    choices
}

/// The levels each model of a Claude subscription profile offers, for the chat model picker: the
/// levels the SDK's `effort` option can express, bounded by the levels the profile writes for the
/// model (the model's own support is judged when its session starts).
/// Models are taken in the order the default model, the listed models, the models the profile
/// writes levels for, and only as many as a reply may list. A model that accepts none is left
/// out, as a model with nothing written is.
pub(crate) fn claude_subscription_effort_levels(
    models: &[String],
    default_model: Option<&str>,
    configured: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    let mut resolved = BTreeMap::new();
    let candidates = default_model
        .into_iter()
        .map(str::to_owned)
        .chain(models.iter().cloned())
        .chain(configured.keys().cloned());
    for model in candidates {
        if resolved.len() >= MAX_MODELS {
            break;
        }
        if resolved.contains_key(&model) {
            continue;
        }
        let supported = providers::provider::claude_agent_sdk::SDK_EFFORTS;
        let levels: Vec<String> = match configured.get(&model) {
            None => supported.iter().map(|level| (*level).to_owned()).collect(),
            Some(written) => written
                .iter()
                .filter(|level| supported.contains(&level.as_str()))
                .cloned()
                .collect(),
        };
        if !levels.is_empty() {
            resolved.insert(model, levels);
        }
    }
    resolved
}

fn generation_view(generation: &GenerationOverridesConfig) -> GenerationOverrides {
    GenerationOverrides {
        temperature: generation
            .temperature
            .map(GenerationOverrides::temperature_text),
        max_tokens: generation.max_tokens,
    }
}

fn chain_view(models: &[ChainEntryConfig]) -> Vec<ChainEntry> {
    models
        .iter()
        .map(|entry| ChainEntry {
            route: entry.route.clone(),
            reasoning_effort: entry.reasoning_effort.clone(),
            preset: entry.preset.clone(),
            when_unavailable: match entry.when_unavailable {
                config::ChainWhenUnavailable::Wait => ChainWhenUnavailable::Wait,
                config::ChainWhenUnavailable::NextPool => ChainWhenUnavailable::NextPool,
            },
        })
        .collect()
}

fn role_value(binding: &RoleBindingConfig) -> BindingValue {
    BindingValue {
        models: chain_view(&binding.models),
        review_models: Vec::new(),
        preset: binding.preset.clone(),
        family_presets: binding.family_presets.clone(),
        generation: generation_view(&binding.generation),
    }
}

fn category_value(binding: &CategoryBindingConfig) -> BindingValue {
    BindingValue {
        models: chain_view(&binding.models),
        review_models: Vec::new(),
        preset: binding.preset.clone(),
        family_presets: binding.family_presets.clone(),
        generation: generation_view(&binding.generation),
    }
}

/// The provider list a candidate picks from: the subscription kinds first, then the keyed
/// ones, each by name.
fn providers_view(config: &Config, fast_enabled: &BTreeSet<String>) -> Vec<BindingProvider> {
    let mut profiles: Vec<_> = config.providers.iter().collect();
    profiles.sort_by_key(|(name, profile)| {
        let group = match profile.provider_type {
            ProviderTypeConfig::AnthropicSubscription
            | ProviderTypeConfig::OpenAiCodex
            | ProviderTypeConfig::KimiSubscription
            | ProviderTypeConfig::Cursor => 0,
            ProviderTypeConfig::Anthropic
            | ProviderTypeConfig::OpenAi
            | ProviderTypeConfig::GithubCopilot
            | ProviderTypeConfig::Openrouter
            | ProviderTypeConfig::OpenAiCompatible
            | ProviderTypeConfig::OpenCodeGo
            | ProviderTypeConfig::Neuralwatt => 1,
        };
        (group, *name)
    });
    profiles
        .into_iter()
        .map(|(name, profile)| BindingProvider {
            name: name.clone(),
            kind: provider_kind(profile.provider_type),
            supports_image_generation: profile.provider_type.supports_image_generation(),
            default_model: profile.default_model.clone(),
            default_model_kind: kind_of(profile.model_kind(&profile.default_model)),
            models: profile
                .models
                .iter()
                .map(|model| BindingModel {
                    id: model.id.clone(),
                    enabled: model.enabled,
                    kind: kind_of(model.effective_kind()),
                })
                .collect(),
            attributes: crate::model_attributes::reach(
                profile.api_protocol,
                profile.provider_type == ProviderTypeConfig::OpenAiCompatible,
                fast_enabled.contains(name),
            ),
        })
        .collect()
}

fn view_of(
    revision: SettingsRevision,
    config: &Config,
    profile_name: &str,
    profile: &RoleProfileConfig,
    fast_enabled: &BTreeSet<String>,
) -> BindingSettingsView {
    let routes = profile
        .routing
        .routes
        .iter()
        .map(|(name, candidates)| RouteView {
            name: name.clone(),
            candidates: candidates
                .iter()
                .map(|candidate| RouteCandidateView {
                    provider_profile: candidate.profile.clone(),
                    model: candidate.model.clone(),
                    auto: candidate.auto,
                    kind: candidate.kind(&config.providers).map(kind_of),
                    speed: crate::model_attributes::speed_to_wire(candidate.speed),
                    daybreak: crate::model_attributes::daybreak_to_wire(candidate.daybreak),
                })
                .collect(),
            efforts: route_efforts(config, candidates),
            explicit_users: config::types::agents::roles_using(name, &profile.agents),
            implicit_users: config::types::agents::implicit_roles_using(name, &profile.agents),
            fits_conversation: ChainPurpose::Conversation
                .accepts_route(candidates, &config.providers),
            fits_image_generation: ChainPurpose::ImageGeneration
                .accepts_route(candidates, &config.providers),
        })
        .collect();
    let roles = config::agent_roles::ROLES
        .iter()
        .map(|config::agent_roles::AgentRole { address, key, .. }| {
            let (binding, categories) =
                parts(&profile.agents, address).expect("every listed role has parts");
            let worker = (*address == "worker").then_some(&profile.agents.worker);
            let mut binding = role_value(binding);
            if let Some(worker) = worker {
                binding.review_models = chain_view(&worker.review_models);
            }
            RoleBinding {
                role: (*address).to_owned(),
                binding,
                categories: visible_categories(key)
                    .map(|category| {
                        let binding = if let Some(worker) = worker {
                            worker
                                .categories
                                .get(category)
                                .map(|binding| BindingValue {
                                    review_models: chain_view(&binding.review_models),
                                    ..category_value(&binding.binding)
                                })
                                .unwrap_or_default()
                        } else {
                            categories
                                .and_then(|saved| saved.get(category))
                                .map(category_value)
                                .unwrap_or_default()
                        };
                        CategoryBinding {
                            category: category.to_owned(),
                            binding,
                        }
                    })
                    .collect(),
            }
        })
        .collect();
    BindingSettingsView {
        revision,
        profile: profile_name.to_owned(),
        profiles: config.role_profile_names(),
        providers: providers_view(config, fast_enabled),
        routes,
        roles,
        problem: None,
        image_input: None,
    }
}

fn fits(view: &BindingSettingsView, max_bytes: usize) -> bool {
    view.validate().is_ok() && serde_json::to_vec(view).is_ok_and(|bytes| bytes.len() <= max_bytes)
}

/// Whether the Routing and Agent roles screens can show `profile` of the file `text` within
/// `max_bytes`. Fast is left off, which is never the shorter value.
pub(super) fn view_fits(text: &str, profile: &str, max_bytes: usize) -> bool {
    let Ok(config) = Config::load_standalone_text(text) else {
        return false;
    };
    config
        .role_profile_config(Some(profile))
        .is_some_and(|selected| {
            let view = view_of(
                super::store::revision_of(text.as_bytes()),
                &config,
                profile,
                &selected,
                &BTreeSet::new(),
            );
            fits(&view, max_bytes)
        })
}

impl SettingsArea {
    /// One role profile of the saved file. `None` is `default`. Answered from the last read
    /// of the file; nothing blocks.
    ///
    /// # Errors
    /// `NotFound` for a named profile the file does not have; the unwired form refuses.
    pub fn binding_settings(
        &self,
        profile: Option<&str>,
    ) -> Result<BindingSettingsView, WorkbenchError> {
        let inner = self.inner()?;
        let saved = lock(&inner.state).bindings.clone();
        let name = profile.unwrap_or(DEFAULT_ROLE_PROFILE);
        let config = match saved.config {
            Ok(config) => config,
            Err(problem) => {
                return Ok(BindingSettingsView::unavailable(
                    saved.revision,
                    name.to_owned(),
                    problem,
                ));
            }
        };
        let Some(selected) = config.role_profile_config(Some(name)) else {
            return Err(error(
                ErrorCode::NotFound,
                "the saved configuration has no such role profile",
                RetryAdvice::Never,
            ));
        };
        let mut view = view_of(
            saved.revision.clone(),
            &config,
            name,
            &selected,
            &saved.fast_enabled,
        );
        let fits = fits(&view, MAX_VIEW_BYTES);
        Ok(if fits {
            // The lock is held only to take the handle of the data.
            let catalog = inner.image_catalog.get().and_then(|pricing| {
                pricing
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .catalog()
            });
            // Attached after the size check: the warnings neither count against the view's
            // bound nor decide whether it can be edited.
            view.image_input =
                image_input_check::check(&config, &selected, &view, catalog.as_deref());
            view
        } else {
            BindingSettingsView::unavailable(
                saved.revision,
                name.to_owned(),
                SettingsProblem::DocumentTooLarge,
            )
        })
    }
}

// ---- the saves --------------------------------------------------------------

fn invalid(message: impl Into<String>) -> SaveError {
    SaveError::Invalid(message.into())
}

/// The text of the file as the screens edit it: the profile in the file's own layer.
struct Target {
    text: String,
    config: Config,
    profile: String,
    selected: RoleProfileConfig,
}

impl Target {
    fn new(current: &str, profile: &str) -> Result<Self, SaveError> {
        if current.len() > MAX_DOCUMENT_BYTES {
            return Err(invalid("the configuration file is too large to edit here"));
        }
        let config = Config::load_standalone_text(current)?;
        let selected = config
            .role_profile_config(Some(profile))
            .ok_or_else(|| invalid(format!("Role profile '{profile}' does not exist")))?;
        Ok(Self {
            text: current.to_owned(),
            config,
            profile: profile.to_owned(),
            selected,
        })
    }

    /// The file's text with the profile's routing and/or agents replaced.
    fn bindings_text(
        &self,
        routing: Option<&RoutingConfig>,
        agents: Option<&AgentsConfig>,
    ) -> Result<String, SaveError> {
        let text = config::role_profiles_bindings_text(
            &self.text,
            &[RoleProfileBindings {
                profile: Some(&self.profile),
                routing,
                agents,
            }],
        )?;
        within_bounds(text)
    }
}

fn within_bounds(text: String) -> Result<String, SaveError> {
    if text.len() > MAX_DOCUMENT_BYTES {
        return Err(invalid(
            "the edited configuration is too large to save here",
        ));
    }
    Ok(text)
}

fn candidates_of(
    target: &Target,
    name: &str,
    candidates: &[RouteCandidate],
) -> Result<Vec<RouteCandidateConfig>, SaveError> {
    if candidates.is_empty() {
        return Err(invalid(format!(
            "Route '{name}' needs at least one candidate"
        )));
    }
    candidates
        .iter()
        .map(|candidate| {
            if !target
                .config
                .providers
                .contains_key(&candidate.provider_profile)
            {
                return Err(invalid(format!(
                    "routing.routes.{name}.profile: select an existing provider profile"
                )));
            }
            Ok(RouteCandidateConfig {
                profile: candidate.provider_profile.clone(),
                model: candidate
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_owned),
                auto: candidate.auto,
                speed: crate::model_attributes::speed_from_wire(candidate.speed),
                daybreak: crate::model_attributes::daybreak_from_wire(candidate.daybreak),
            })
        })
        .collect()
}

/// The file's own agents of the profile, as the raw text holds them: what is written there and
/// nothing the built-in layer adds.
fn file_agents(text: &str, profile: &str) -> Result<AgentsConfig, SaveError> {
    let raw: toml::Table = toml::from_str(text).map_err(|error| invalid(error.to_string()))?;
    let target = if profile == DEFAULT_ROLE_PROFILE {
        Some(&raw)
    } else {
        raw.get("role_profiles")
            .and_then(toml::Value::as_table)
            .and_then(|profiles| profiles.get(profile))
            .and_then(toml::Value::as_table)
    };
    Ok(target
        .and_then(|table| table.get("agents"))
        .cloned()
        .map(toml::Value::try_into)
        .transpose()
        .map_err(|error| invalid(error.to_string()))?
        .unwrap_or_default())
}

/// The profile's agents with the renamed routes written into the file's own chains. A chain
/// that names a renamed route is written in full, so the rename also reaches a chain the file
/// inherits from the built-in layer.
fn renamed_file_agents(
    target: &Target,
    renames: &BTreeMap<String, String>,
) -> Result<AgentsConfig, SaveError> {
    use config::types::agents::{chain_at_mut, explicit_refs, rename_route_refs};
    let mut renamed = target.selected.agents.clone();
    rename_route_refs(&mut renamed, renames);
    let mut file = file_agents(&target.text, &target.profile)?;
    rename_route_refs(&mut file, renames);
    for (address, old_name) in explicit_refs(&target.selected.agents) {
        if renames.contains_key(&old_name) {
            let unknown = || invalid(format!("Unknown agent binding address: {address}"));
            let chain = chain_at_mut(&mut renamed, &address)
                .ok_or_else(unknown)?
                .clone();
            *chain_at_mut(&mut file, &address).ok_or_else(unknown)? = chain;
        }
    }
    Ok(file)
}

fn first_problem(
    target: &Target,
    agents: &AgentsConfig,
    alone: &RoutingConfig,
) -> Option<SaveError> {
    config::route_mixing_problems("", alone, &target.config.providers)
        .into_iter()
        .chain(config::chain_kind_problems(
            "",
            agents,
            alone,
            &target.config.providers,
        ))
        .next()
        .map(|problem| invalid(problem.to_string()))
}

/// The text that saves every route of `save` in one write: the routes added, changed or
/// renamed, with the explicit bindings of the profile that name a renamed one moved along.
/// Every route is checked against the saved state before the text is made, so a batch with one
/// route that cannot be saved makes no text at all: the file never holds part of it.
pub(super) fn save_routing_text(current: &str, save: &SaveRouting) -> Result<String, SaveError> {
    let target = Target::new(current, &save.profile)?;
    let saved = &target.selected.routing.routes;
    let mut originals = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut renames = BTreeMap::new();
    let mut changed = BTreeMap::new();
    for edit in &save.edits {
        let name = edit.name.trim().to_owned();
        let original = edit.original_name.as_deref();
        if let Some(original) = original {
            if !saved.contains_key(original) {
                return Err(invalid(format!("Route '{original}' no longer exists")));
            }
            if !originals.insert(original) {
                return Err(invalid(format!("Route '{original}' is saved twice")));
            }
        }
        if name.is_empty() {
            return Err(invalid(format!(
                "routing.routes: enter a non-blank, unique logical model name{}",
                original.map_or_else(String::new, |original| format!(" (route '{original}')"))
            )));
        }
        if original != Some(name.as_str()) && saved.contains_key(&name) {
            return Err(invalid(format!(
                "routing.routes: enter a non-blank, unique logical model name: '{name}' is already used by another saved route"
            )));
        }
        if !names.insert(name.clone()) {
            return Err(invalid(format!(
                "routing.routes: enter a non-blank, unique logical model name: '{name}' is used by more than one route in this save"
            )));
        }
        let candidates = candidates_of(&target, &name, &edit.candidates)?;
        if let Some(original) = original.filter(|original| *original != name) {
            renames.insert(original.to_owned(), name.clone());
        }
        changed.insert(name, candidates);
    }
    let mut routes = saved.clone();
    for original in &originals {
        routes.remove(*original);
    }
    routes.extend(changed.clone());
    let routing = RoutingConfig {
        routes,
        ..target.selected.routing.clone()
    };
    let alone = RoutingConfig {
        routes: changed,
        ..RoutingConfig::default()
    };
    let mut agents = target.selected.agents.clone();
    config::types::agents::rename_route_refs(&mut agents, &renames);
    if let Some(problem) = first_problem(&target, &agents, &alone) {
        return Err(problem);
    }
    if renames.is_empty() {
        return target.bindings_text(Some(&routing), None);
    }
    let file = renamed_file_agents(&target, &renames)?;
    target.bindings_text(Some(&routing), Some(&file))
}

/// The text that deletes one saved route and nothing else: the bindings that name it stay.
pub(super) fn delete_route_text(current: &str, delete: &DeleteRoute) -> Result<String, SaveError> {
    let target = Target::new(current, &delete.profile)?;
    let mut routing = target.selected.routing.clone();
    if routing.routes.remove(&delete.name).is_none() {
        return Err(invalid(format!("Route '{}' no longer exists", delete.name)));
    }
    target.bindings_text(Some(&routing), None)
}

fn chain_of(models: &[ChainEntry], path: &str) -> Result<Vec<ChainEntryConfig>, SaveError> {
    models
        .iter()
        .map(|entry| {
            let route = entry.route.trim();
            if route.is_empty() {
                return Err(invalid(format!(
                    "{path}: enter a non-blank route or inherit the default"
                )));
            }
            Ok(ChainEntryConfig {
                when_unavailable: match entry.when_unavailable {
                    ChainWhenUnavailable::Wait => config::ChainWhenUnavailable::Wait,
                    ChainWhenUnavailable::NextPool => config::ChainWhenUnavailable::NextPool,
                },
                route: route.to_owned(),
                reasoning_effort: entry.reasoning_effort.clone(),
                preset: entry.preset.clone(),
            })
        })
        .collect()
}

fn generation_of(
    generation: &GenerationOverrides,
    path: &str,
) -> Result<GenerationOverridesConfig, SaveError> {
    Ok(GenerationOverridesConfig {
        temperature: generation
            .temperature_value()
            .map_err(|_| invalid(format!("{path}: generation override is out of range")))?,
        max_tokens: match generation.max_tokens {
            Some(0) => {
                return Err(invalid(format!(
                    "{path}: generation override is out of range"
                )));
            }
            tokens => tokens,
        },
    })
}

fn role_binding_of(value: &BindingValue, path: &str) -> Result<RoleBindingConfig, SaveError> {
    Ok(RoleBindingConfig {
        models: chain_of(&value.models, &format!("{path}.models"))?,
        preset: value.preset.clone(),
        family_presets: value.family_presets.clone(),
        generation: generation_of(&value.generation, &format!("{path}.generation"))?,
    })
}

fn category_binding_of(
    value: &BindingValue,
    path: &str,
) -> Result<CategoryBindingConfig, SaveError> {
    let RoleBindingConfig {
        models,
        preset,
        family_presets,
        generation,
    } = role_binding_of(value, path)?;
    Ok(CategoryBindingConfig {
        models,
        preset,
        family_presets,
        generation,
    })
}

fn review_chain_of(
    key: &str,
    value: &BindingValue,
    path: &str,
) -> Result<Vec<ChainEntryConfig>, SaveError> {
    if key != "worker" && !value.review_models.is_empty() {
        return Err(invalid(format!(
            "{path}.review_models is only allowed on Worker bindings"
        )));
    }
    chain_of(&value.review_models, &format!("{path}.review_models"))
}

/// The text that saves one role: its binding and the categories the request names. A visible
/// category the request leaves out, or names without anything set, is removed; the categories
/// the screens do not offer stay as they are.
pub(super) fn save_role_text(current: &str, save: &SaveRoleBinding) -> Result<String, SaveError> {
    let target = Target::new(current, &save.profile)?;
    let address = save.role.as_str();
    let key = role_key(address).ok_or_else(|| invalid(format!("Unknown agent role: {address}")))?;
    let path = format!("agents.{address}");
    let binding = role_binding_of(&save.binding, &path)?;
    let visible: Vec<&str> = visible_categories(key).collect();
    let review_models = review_chain_of(key, &save.binding, &path)?;
    let mut categories = BTreeMap::new();
    for entry in &save.categories {
        let category = entry.category.as_str();
        if !visible.contains(&category) {
            return Err(invalid(format!(
                "Category '{category}' is not allowed for role '{key}'"
            )));
        }
        let path = format!("agents.{address}.categories.{category}");
        let binding = config::WorkerCategoryBindingConfig {
            binding: category_binding_of(&entry.binding, &path)?,
            review_models: review_chain_of(key, &entry.binding, &path)?,
        };
        if categories.insert(category.to_owned(), binding).is_some() {
            return Err(invalid(format!("Category '{category}' is listed twice")));
        }
    }
    let problems = |agents: &AgentsConfig| {
        config::chain_kind_problems(
            "",
            agents,
            &target.selected.routing,
            &target.config.providers,
        )
        .into_iter()
        .map(|problem| problem.to_string())
        .collect::<Vec<_>>()
    };
    let before = problems(&target.selected.agents);
    let mut agents = target.selected.agents.clone();
    let (slot, slot_categories) = parts_mut(&mut agents, address).expect("a known role has parts");
    *slot = binding;
    if key == "worker" {
        agents.worker.review_models = review_models;
        let saved = &mut agents.worker.categories;
        saved.retain(|category, _| !visible.contains(&category.as_str()));
        saved.extend(
            categories
                .into_iter()
                .filter(|(_, binding)| *binding != config::WorkerCategoryBindingConfig::default()),
        );
    } else {
        match slot_categories {
            Some(saved) => {
                saved.retain(|category, _| !visible.contains(&category.as_str()));
                saved.extend(
                    categories
                        .into_iter()
                        .map(|(key, binding)| (key, binding.binding))
                        .filter(|(_, binding)| *binding != CategoryBindingConfig::default()),
                );
            }
            None if !categories.is_empty() => {
                return Err(invalid(format!("Role '{key}' has no categories")));
            }
            None => {}
        }
    }
    // A mismatch the file already has is not this role's to report.
    if let Some(problem) = problems(&agents)
        .into_iter()
        .find(|problem| !before.contains(problem))
    {
        return Err(invalid(problem));
    }
    target.bindings_text(None, Some(&agents))
}

/// The text with the saved profile `source` copied under `name`.
pub(super) fn create_profile_text(
    current: &str,
    create: &CreateRoleProfile,
) -> Result<String, SaveError> {
    let name = create.name.trim();
    if name == DEFAULT_ROLE_PROFILE || !is_valid_role_profile_name(name) {
        return Err(invalid(
            "Profile names use 1-64 lowercase letters, digits, '-' or '_' and cannot be \"default\"",
        ));
    }
    let target = Target::new(current, &create.source)
        .map_err(|_| invalid(format!("Role profile '{}' no longer exists", create.source)))?;
    if target
        .config
        .role_profile_names()
        .iter()
        .any(|known| known == name)
    {
        return Err(invalid(format!("Role profile '{name}' already exists")));
    }
    within_bounds(config::role_profile_text(current, name, &target.selected)?)
}

/// The text without the named profile.
pub(super) fn delete_profile_text(
    current: &str,
    delete: &DeleteRoleProfile,
) -> Result<String, SaveError> {
    if delete.name == DEFAULT_ROLE_PROFILE {
        return Err(invalid("The default role profile cannot be deleted"));
    }
    let target = Target::new(current, &delete.name)?;
    within_bounds(config::without_role_profile_text(
        &target.text,
        &delete.name,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    // Given: Claude subscription models, one with levels written, one with an empty list written,
    // one with none written, and a model no table of the host knows
    // When: the levels the chat picker offers are resolved
    // Then: a model with nothing written (whatever its name) is offered the levels the SDK's option
    // can express, written levels can only narrow that (`none` has no option), and an empty list
    // offers none
    #[test]
    fn claude_levels_are_the_sdk_efforts_bounded_by_what_is_written() {
        let supported = providers::provider::claude_agent_sdk::SDK_EFFORTS;
        let configured: BTreeMap<String, Vec<String>> = [
            (
                "claude-sonnet-4-6".to_owned(),
                strings(&["low", "none", "not-a-level"]),
            ),
            ("claude-haiku-4-5".to_owned(), vec![]),
        ]
        .into();
        let resolved = claude_subscription_effort_levels(
            &strings(&[
                "claude-opus-4-6",
                "claude-sonnet-4-6",
                "claude-haiku-4-5",
                "mystery",
            ]),
            Some("claude-opus-4-6"),
            &configured,
        );
        assert_eq!(resolved["claude-opus-4-6"], strings(&supported));
        assert_eq!(resolved["mystery"], strings(&supported));
        assert_eq!(resolved["claude-sonnet-4-6"], strings(&["low"]));
        assert!(
            !resolved.contains_key("claude-haiku-4-5"),
            "an explicit empty list offers none"
        );
    }

    // Given: more models than a reply may list / When: they are resolved / Then: the default
    // model is kept first and the reply stays within its bound
    #[test]
    fn the_resolved_levels_stay_within_what_a_reply_may_list() {
        let models: Vec<String> = (0..=MAX_MODELS)
            .map(|n| format!("claude-opus-4-6-{n}"))
            .collect();
        let resolved =
            claude_subscription_effort_levels(&models, Some("claude-opus-4-6"), &BTreeMap::new());
        assert!(resolved.len() <= MAX_MODELS);
        assert!(resolved.contains_key("claude-opus-4-6"));
    }
}
