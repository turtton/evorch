use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use workbench_protocol::namespaces::settings::{
    BindingSettingsView, BindingValue, CategoryBinding, ChainEntry as WireChainEntry,
    ChainWhenUnavailable, GenerationOverrides, ImageInputStatus, ImageInputWarning,
    MAX_TEMPERATURE, RouteCandidateView,
};

/// One entry of a chain: a route and the effort sent to it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChainEntry {
    pub route: String,
    pub reasoning_effort: Option<String>,
    pub preset: Option<String>,
    /// What the stage does when none of its candidates can take a new run. The last stage
    /// always waits.
    pub when_unavailable: ChainWhenUnavailable,
}

impl ChainEntry {
    pub fn route(route: impl Into<String>) -> Self {
        Self {
            route: route.into(),
            reasoning_effort: None,
            preset: None,
            when_unavailable: ChainWhenUnavailable::Wait,
        }
    }

    pub fn with_effort(route: impl Into<String>, reasoning_effort: impl Into<String>) -> Self {
        Self {
            route: route.into(),
            reasoning_effort: Some(reasoning_effort.into()),
            preset: None,
            when_unavailable: ChainWhenUnavailable::Wait,
        }
    }
}

/// The generation overrides of a binding; unset is not zero.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Generation {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
}

/// What a role or one of its categories is bound to.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Binding {
    /// The chain; empty means inherited.
    pub models: Vec<ChainEntry>,
    pub review_models: Vec<ChainEntry>,
    pub preset: Option<String>,
    pub family_presets: BTreeMap<String, String>,
    pub generation: Generation,
}

impl Binding {
    pub fn head_route(&self) -> Option<&str> {
        self.models.first().map(|entry| entry.route.as_str())
    }

    fn from_wire(value: &BindingValue) -> Self {
        Self {
            models: value
                .models
                .iter()
                .map(|entry| ChainEntry {
                    route: entry.route.clone(),
                    reasoning_effort: entry.reasoning_effort.clone(),
                    preset: entry.preset.clone(),
                    when_unavailable: entry.when_unavailable,
                })
                .collect(),
            review_models: value
                .review_models
                .iter()
                .map(|entry| ChainEntry {
                    route: entry.route.clone(),
                    reasoning_effort: entry.reasoning_effort.clone(),
                    preset: entry.preset.clone(),
                    when_unavailable: entry.when_unavailable,
                })
                .collect(),
            preset: value.preset.clone(),
            family_presets: value.family_presets.clone(),
            generation: Generation {
                temperature: value.generation.temperature_value().ok().flatten(),
                max_tokens: value.generation.max_tokens,
            },
        }
    }

    pub fn to_wire(&self) -> BindingValue {
        BindingValue {
            models: chain_to_wire(&self.models),
            review_models: chain_to_wire(&self.review_models),
            preset: self.preset.clone(),
            family_presets: self.family_presets.clone(),
            generation: GenerationOverrides {
                temperature: self
                    .generation
                    .temperature
                    .map(GenerationOverrides::temperature_text),
                max_tokens: self.generation.max_tokens,
            },
        }
    }
}

/// The wire form of a chain. The last entry always waits, whatever it was set to.
fn chain_to_wire(entries: &[ChainEntry]) -> Vec<WireChainEntry> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| WireChainEntry {
            route: entry.route.clone(),
            reasoning_effort: entry.reasoning_effort.clone(),
            preset: entry.preset.clone(),
            when_unavailable: if index + 1 < entries.len() {
                entry.when_unavailable
            } else {
                ChainWhenUnavailable::Wait
            },
        })
        .collect()
}

/// The chain's purpose decides which routes it may use (ADR 0038); the core says which routes
/// fit each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainPurpose {
    Conversation,
    ImageGeneration,
}

/// The role bindings of one profile, by the settings address of the role.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Agents {
    roles: BTreeMap<String, Binding>,
    /// The category overrides of the roles that have categories, as set (an override that is
    /// all default is not kept).
    categories: BTreeMap<String, BTreeMap<String, Binding>>,
}

impl Agents {
    /// The roles and categories whose chains name `route`, as settings addresses.
    pub fn explicit_users(&self, route: &str) -> Vec<String> {
        self.explicit_refs()
            .into_iter()
            .filter_map(|(address, name)| (name == route).then_some(address))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// The roles without a chain that reach `route` only by being named like it. The
    /// compactor and the image generator have no such fallback.
    pub fn implicit_users(&self, route: &str) -> Vec<String> {
        ROLES
            .iter()
            .filter(|role| {
                !(role.is_compactor() || role.is_image_generator())
                    && role.key == route
                    && parts(self, role.address).0.models.is_empty()
            })
            .map(|role| role.address.to_owned())
            .collect()
    }

    fn explicit_refs(&self) -> Vec<(String, String)> {
        let mut refs = Vec::new();
        for (address, binding) in &self.roles {
            refs.extend(
                binding
                    .models
                    .iter()
                    .map(|entry| (address.clone(), entry.route.clone())),
            );
            refs.extend(
                binding
                    .review_models
                    .iter()
                    .map(|e| (format!("{address}.review_models"), e.route.clone())),
            );
        }
        for (address, categories) in &self.categories {
            for (category, binding) in categories {
                refs.extend(binding.models.iter().map(|entry| {
                    (
                        format!("{address}.categories.{category}"),
                        entry.route.clone(),
                    )
                }));
                refs.extend(binding.review_models.iter().map(|e| {
                    (
                        format!("{address}.categories.{category}.review_models"),
                        e.route.clone(),
                    )
                }));
            }
        }
        refs
    }

    /// The chain of the image generator.
    pub fn image_generator_chain(&self) -> &[ChainEntry] {
        &parts(self, "roles.image_generator").0.models
    }

    /// Carries the route renames into every chain, the draft's own edits otherwise untouched.
    pub fn rename_routes(&mut self, renames: &BTreeMap<String, String>) {
        if renames.is_empty() {
            return;
        }
        let categories = self.categories.values_mut().flat_map(BTreeMap::values_mut);
        for binding in self.roles.values_mut().chain(categories) {
            for entry in binding.models.iter_mut().chain(&mut binding.review_models) {
                if let Some(name) = renames.get(&entry.route) {
                    entry.route.clone_from(name);
                }
            }
        }
    }
}

/// What the Agent Roles screen knows of a saved route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRef {
    /// What the route resolves to: its first candidate, as `profile · model`.
    pub target: Option<String>,
    pub fits_conversation: bool,
    pub fits_image_generation: bool,
}

#[derive(Debug, Default)]
pub struct RoleSettingsModel {
    pub agents: Agents,
    /// The agents as last seeded or saved: edits are the difference from it.
    pub base_agents: Agents,
    pub logical_models: Vec<String>,
    pub route_names: BTreeSet<String>,
    /// route ごとに、チェーン要素で選べる推論強度。
    pub route_efforts: BTreeMap<String, Vec<String>>,
    /// The saved routes: what each resolves to and which chains may use it (ADR 0038).
    pub routes: BTreeMap<String, RouteRef>,
    /// The categories the screen offers for each role (by address).
    pub category_ids: BTreeMap<String, Vec<String>>,
    pub routes_empty: bool,
    /// The image input warnings of the saved view, shared with each frame that draws them.
    pub image_input: Option<Arc<ImageInputNotes>>,
    pub error: Option<String>,
    /// The role (see [`ROLES`]) whose detail is shown, and the one a save or discard is for.
    pub selected: Option<&'static str>,
    /// Roles whose saved bindings were changed elsewhere while they had unsaved edits: they
    /// are not saved over the newer file, only discarded.
    pub conflicted: BTreeSet<&'static str>,
    /// Submitted edits whose write was not confirmed, kept until explicitly discarded.
    pub(super) unconfirmed: BTreeSet<&'static str>,
    pub profiles: super::role_profiles::RoleProfilePicker,
}

/// What the saved view warns about the image input of the bound models, worded for the screen.
/// The names are taken from that view, so editing a draft does not change them.
#[derive(Debug, PartialEq, Eq)]
pub struct ImageInputNotes {
    /// Which settings and which models.dev data the check read.
    pub source: String,
    pub multimodal_looker: Vec<String>,
    /// The worker's `visual` category.
    pub visual: Vec<String>,
}

fn image_input_notes(view: &BindingSettingsView) -> Option<Arc<ImageInputNotes>> {
    let check = view.image_input.as_ref()?;
    let fetched = check
        .catalog_fetched_at
        .and_then(|seconds| i64::try_from(seconds).ok())
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0));
    let read = format!(
        "Image input check of role profile \"{}\" in this file",
        view.profile
    );
    let source = match fetched {
        Some(at) => format!(
            "{read}, using models.dev data fetched {}",
            crate::format::utc_timestamp(at)
        ),
        None => format!("{read}; models.dev data not loaded"),
    };
    let lines = |warnings: &[ImageInputWarning]| {
        warnings
            .iter()
            .filter_map(|warning| {
                let candidate = view
                    .routes
                    .get(usize::from(warning.route))?
                    .candidates
                    .get(usize::from(warning.candidate))?;
                let profile = &candidate.provider_profile;
                let name = candidate_model(view, candidate)
                    .map_or_else(|| profile.clone(), |model| format!("{profile}/{model}"));
                let status = match warning.status {
                    ImageInputStatus::Unknown => "image input unknown",
                    ImageInputStatus::ModelsDevNoImage => "models.dev lists no image input",
                    ImageInputStatus::SettingFalse => "image_input = false in this file",
                };
                Some(format!("{name}: {status}"))
            })
            .collect()
    };
    Some(Arc::new(ImageInputNotes {
        source,
        multimodal_looker: lines(&check.multimodal_looker),
        visual: lines(&check.visual),
    }))
}

/// The model `candidate` sends: its own, or the default of its provider.
fn candidate_model<'a>(
    view: &'a BindingSettingsView,
    candidate: &'a RouteCandidateView,
) -> Option<&'a str> {
    candidate
        .model
        .as_deref()
        .or_else(|| {
            view.providers
                .iter()
                .find(|provider| provider.name == candidate.provider_profile)
                .map(|provider| provider.default_model.as_str())
        })
        .filter(|model| !model.is_empty())
}

fn resolved_target(
    view: &BindingSettingsView,
    route: &workbench_protocol::namespaces::settings::RouteView,
) -> Option<String> {
    let candidate = route.candidates.first()?;
    Some(match candidate_model(view, candidate) {
        Some(model) => format!("{} · {model}", candidate.provider_profile),
        None => candidate.provider_profile.clone(),
    })
}

impl RoleSettingsModel {
    pub fn seed_from_view(view: &BindingSettingsView) -> Self {
        let mut agents = Agents::default();
        let mut category_ids = BTreeMap::new();
        for role in &view.roles {
            agents
                .roles
                .insert(role.role.clone(), Binding::from_wire(&role.binding));
            if !role.categories.is_empty() {
                category_ids.insert(
                    role.role.clone(),
                    role.categories
                        .iter()
                        .map(|category: &CategoryBinding| category.category.clone())
                        .collect(),
                );
                let set: BTreeMap<String, Binding> = role
                    .categories
                    .iter()
                    .map(|category| {
                        (
                            category.category.clone(),
                            Binding::from_wire(&category.binding),
                        )
                    })
                    .filter(|(_, binding)| *binding != Binding::default())
                    .collect();
                agents.categories.insert(role.role.clone(), set);
            }
        }
        let route_names: BTreeSet<String> =
            view.routes.iter().map(|route| route.name.clone()).collect();
        let mut model = Self {
            route_names,
            routes: view
                .routes
                .iter()
                .map(|route| {
                    (
                        route.name.clone(),
                        RouteRef {
                            target: resolved_target(view, route),
                            fits_conversation: route.fits_conversation,
                            fits_image_generation: route.fits_image_generation,
                        },
                    )
                })
                .collect(),
            route_efforts: view
                .routes
                .iter()
                .map(|route| (route.name.clone(), route.efforts.clone()))
                .collect(),
            routes_empty: view.routes.is_empty(),
            image_input: image_input_notes(view),
            category_ids,
            base_agents: agents.clone(),
            agents,
            ..Self::default()
        };
        model.logical_models = model.referenced_names();
        model
    }

    fn referenced_names(&self) -> Vec<String> {
        self.route_names
            .iter()
            .cloned()
            .chain(
                self.agents
                    .explicit_refs()
                    .into_iter()
                    .map(|(_, name)| name),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Whether `role`'s chain, preset, generation or categories differ from the saved ones.
    pub fn role_is_dirty(&self, role: &RoleInfo) -> bool {
        self.unconfirmed.contains(role.address)
            || !role_eq(&self.agents, &self.base_agents, role.address)
    }

    pub fn retain_unconfirmed(&mut self, address: &'static str) {
        self.unconfirmed.insert(address);
        self.conflicted.insert(address);
    }

    pub fn dirty_roles(&self) -> Vec<&'static RoleInfo> {
        ROLES
            .iter()
            .filter(|role| self.role_is_dirty(role))
            .collect()
    }

    /// Puts `role` back to what is saved, leaving every other role's edits alone.
    pub fn discard_role(&mut self, role: &RoleInfo) {
        copy_role(&mut self.agents, &self.base_agents, role.address);
        self.conflicted.remove(role.address);
        self.unconfirmed.remove(role.address);
        self.error = None;
    }

    /// The route a chain head names, or the role's own name when it has no chain (the
    /// implicit lookup).
    pub fn effective_route<'a>(&'a self, role: &'a RoleInfo) -> &'a str {
        parts(&self.agents, role.address)
            .0
            .head_route()
            .unwrap_or(role.key)
    }

    /// What a route resolves to now: its first candidate, as `profile · model`.
    pub fn resolved_target(&self, route: &str) -> Option<String> {
        self.routes.get(route)?.target.clone()
    }

    /// The categories the screen offers for the role at `address`.
    pub fn categories_of(&self, address: &str) -> &[String] {
        self.category_ids.get(address).map_or(&[], Vec::as_slice)
    }

    /// The binding of `role` and its offered categories as a save sends them: a category that
    /// is not overridden goes as an empty binding, which the core takes as "not set".
    pub fn role_wire(&self, role: &RoleInfo) -> (BindingValue, Vec<CategoryBinding>) {
        let (binding, set) = parts(&self.agents, role.address);
        let categories = self
            .categories_of(role.address)
            .iter()
            .map(|category| CategoryBinding {
                category: category.clone(),
                binding: set
                    .and_then(|set| set.get(category))
                    .map(Binding::to_wire)
                    .unwrap_or_default(),
            })
            .collect();
        (binding.to_wire(), categories)
    }

    /// Takes the route and provider fields of `view` and leaves the agent draft alone.
    pub fn refresh_references(&mut self, view: &BindingSettingsView) {
        let fresh = Self::seed_from_view(view);
        self.route_names = fresh.route_names;
        self.routes = fresh.routes;
        self.route_efforts = fresh.route_efforts;
        self.routes_empty = fresh.routes_empty;
        self.image_input = fresh.image_input;
        self.category_ids = fresh.category_ids;
        self.logical_models = self.referenced_names();
    }

    /// Whether the chains of `purpose` can use `route`. Undefined and empty routes fit every
    /// purpose.
    pub fn route_fits(&self, route: &str, purpose: ChainPurpose) -> bool {
        self.routes.get(route).is_none_or(|known| match purpose {
            ChainPurpose::Conversation => known.fits_conversation,
            ChainPurpose::ImageGeneration => known.fits_image_generation,
        })
    }

    /// The routes a chain of `purpose` offers, and the configured routes it rejects.
    pub fn chain_routes(&self, purpose: ChainPurpose) -> ChainRoutes {
        ChainRoutes {
            heads: self
                .logical_models
                .iter()
                .filter(|route| self.route_fits(route, purpose))
                .cloned()
                .collect(),
            existing: self
                .route_names
                .iter()
                .filter(|route| self.route_fits(route, purpose))
                .cloned()
                .collect(),
            misfits: self
                .routes
                .keys()
                .filter(|route| !self.route_fits(route, purpose))
                .cloned()
                .collect(),
        }
    }

    /// The checks the screen can make while typing, for the binding of `role` and its
    /// categories only, so an invalid edit of another role does not stop this one from being
    /// saved. What the values mean is for the core to say.
    ///
    /// # Errors
    /// A blank route in a chain, or a generation value out of range.
    pub fn validate_role(&self, role: &RoleInfo) -> Result<(), String> {
        let (binding, categories) = parts(&self.agents, role.address);
        validate_chain(&format!("agents.{}.models", role.address), &binding.models)?;
        validate_chain(
            &format!("agents.{}.review_models", role.address),
            &binding.review_models,
        )?;
        validate_generation(&binding.generation, role.address)?;
        for (category, binding) in categories.into_iter().flatten() {
            validate_chain(
                &format!("agents.{}.categories.{category}.models", role.key),
                &binding.models,
            )?;
            validate_chain(
                &format!(
                    "agents.{}.categories.{category}.review_models",
                    role.address
                ),
                &binding.review_models,
            )?;
            validate_generation(
                &binding.generation,
                &format!("{}.categories.{category}", role.key),
            )?;
        }
        Ok(())
    }
}

fn validate_chain(path: &str, models: &[ChainEntry]) -> Result<(), String> {
    if models.iter().any(|entry| entry.route.trim().is_empty()) {
        return Err(format!(
            "{path}: Enter a non-blank route or inherit the default"
        ));
    }
    Ok(())
}

/// How the Agent Roles list groups the roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleGroup {
    Core,
    Specialist,
    System,
}

impl RoleGroup {
    pub const ALL: [Self; 3] = [Self::Core, Self::Specialist, Self::System];

    pub const fn title(self) -> &'static str {
        match self {
            Self::Core => "Core agents",
            Self::Specialist => "Specialists",
            Self::System => "System",
        }
    }

    pub const fn singular(self) -> &'static str {
        match self {
            Self::Core => "Core agent",
            Self::Specialist => "Specialist",
            Self::System => "System",
        }
    }
}

/// One role of the Agent Roles list.
#[derive(Debug, PartialEq, Eq)]
pub struct RoleInfo {
    /// Where its binding is in the settings file (the address `explicit_refs` uses).
    pub address: &'static str,
    /// Its name as a route and a category owner.
    pub key: &'static str,
    pub label: &'static str,
    pub group: RoleGroup,
    pub blurb: &'static str,
}

impl RoleInfo {
    pub fn is_compactor(&self) -> bool {
        self.key == "compactor"
    }

    pub fn is_image_generator(&self) -> bool {
        self.key == "image_generator"
    }
}

const fn role(
    address: &'static str,
    key: &'static str,
    label: &'static str,
    group: RoleGroup,
    blurb: &'static str,
) -> RoleInfo {
    RoleInfo {
        address,
        key,
        label,
        group,
        blurb,
    }
}

/// Every role, in the order the list shows them within a group.
pub const ROLES: [RoleInfo; 11] = [
    role(
        "orchestrator",
        "orchestrator",
        "Orchestrator",
        RoleGroup::Core,
        "Plans the work and hands it to the other agents.",
    ),
    role(
        "explorer",
        "explorer",
        "Explorer",
        RoleGroup::Core,
        "Reads and searches the project without changing it.",
    ),
    role(
        "worker",
        "worker",
        "Worker",
        RoleGroup::Core,
        "Carries out the implementation. A category override takes precedence over this chain.",
    ),
    role(
        "reviewer",
        "reviewer",
        "Reviewer",
        RoleGroup::Core,
        "Checks the result against the request. A category override takes precedence over this chain.",
    ),
    role(
        "roles.web_researcher",
        "web_researcher",
        "WebResearcher",
        RoleGroup::Specialist,
        "Looks things up on the web.",
    ),
    role(
        "roles.planner",
        "planner",
        "Planner",
        RoleGroup::Specialist,
        "Writes the plan before the work starts.",
    ),
    role(
        "roles.advisor",
        "advisor",
        "Advisor",
        RoleGroup::Specialist,
        "A read-only consultant before a decision.",
    ),
    role(
        "roles.multimodal_looker",
        "multimodal_looker",
        "Multimodal Looker",
        RoleGroup::Specialist,
        "Reads images and other inputs that are not text.",
    ),
    role(
        "roles.evaluator",
        "evaluator",
        "Evaluator",
        RoleGroup::Specialist,
        "Scores a result against what was asked.",
    ),
    role(
        "roles.compactor",
        "compactor",
        "Compactor",
        RoleGroup::System,
        "Summarises long conversations. If the running model fails, tries this chain in order before the usual fallbacks.",
    ),
    role(
        "roles.image_generator",
        "image_generator",
        "Image generator",
        RoleGroup::System,
        "Generates images. Only image routes can be chosen; without a chain image generation is off.",
    ),
];

static NO_BINDING: Binding = Binding {
    family_presets: BTreeMap::new(),
    review_models: Vec::new(),
    models: Vec::new(),
    preset: None,
    generation: Generation {
        temperature: None,
        max_tokens: None,
    },
};

/// A role's own binding and, for the roles that have them, its category overrides.
type RoleParts<'a> = (&'a Binding, Option<&'a BTreeMap<String, Binding>>);

pub fn parts<'a>(agents: &'a Agents, address: &str) -> RoleParts<'a> {
    (
        agents.roles.get(address).unwrap_or(&NO_BINDING),
        agents.categories.get(address),
    )
}

/// The mutable binding of `address` and its category overrides.
pub fn parts_mut<'a>(
    agents: &'a mut Agents,
    address: &str,
) -> (&'a mut Binding, Option<&'a mut BTreeMap<String, Binding>>) {
    (
        agents.roles.entry(address.to_owned()).or_default(),
        agents.categories.get_mut(address),
    )
}

/// Whether `address` is bound the same way in `a` and `b`, categories included.
pub fn role_eq(a: &Agents, b: &Agents, address: &str) -> bool {
    parts(a, address) == parts(b, address)
}

/// Copies the binding of `address` (categories included) from `src` into `dst`.
pub fn copy_role(dst: &mut Agents, src: &Agents, address: &str) {
    let (binding, categories) = parts(src, address);
    let (target, target_categories) = parts_mut(dst, address);
    target.clone_from(binding);
    if let (Some(target), Some(categories)) = (target_categories, categories) {
        target.clone_from(categories);
    }
}

/// The first final-review route that is also in the Worker's effective model chain, for
/// the draft in front of the user. `category` is the category's own binding when one is
/// being looked at; every empty part falls back to `base` (and an empty Worker chain to the
/// implicit route named `worker`), as the core resolves them. This is advice for the editor
/// only: it never blocks a save.
pub fn review_route_overlap(base: &Binding, category: Option<&Binding>) -> Option<String> {
    let review = category
        .map(|binding| binding.review_models.as_slice())
        .filter(|models| !models.is_empty())
        .unwrap_or(&base.review_models);
    let worker = category
        .map(|binding| binding.models.as_slice())
        .filter(|models| !models.is_empty())
        .unwrap_or(&base.models);
    review
        .iter()
        .find(|entry| {
            if worker.is_empty() {
                entry.route == "worker"
            } else {
                worker.iter().any(|w| w.route == entry.route)
            }
        })
        .map(|entry| entry.route.clone())
}

/// The routes one chain editor offers (ADR 0038).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainRoutes {
    /// Names the head may pick, including routes not created yet.
    pub heads: Vec<String>,
    /// Configured routes a fallback entry may pick.
    pub existing: BTreeSet<String>,
    /// Configured routes whose candidates do not fit the chain; an entry naming one is
    /// shown as an error.
    pub misfits: BTreeSet<String>,
}

fn validate_generation(value: &Generation, path: &str) -> Result<(), String> {
    for (name, valid) in [
        (
            "temperature",
            value
                .temperature
                .is_none_or(|v| v.is_finite() && (0.0..=MAX_TEMPERATURE).contains(&v)),
        ),
        ("max_tokens", value.max_tokens != Some(0)),
    ] {
        if !valid {
            return Err(format!(
                "agents.{path}.generation.{name}: Generation override is out of range"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(route: &str, when_unavailable: ChainWhenUnavailable) -> ChainEntry {
        ChainEntry {
            when_unavailable,
            ..ChainEntry::route(route)
        }
    }

    // Given: a chain whose stages are set to move on, last stage included
    // When: it is turned into the wire form and read back
    // Then: a stage that is not last keeps its choice, the last one always waits, and the
    //       default is left out of the wire form
    #[test]
    fn a_stage_keeps_its_choice_and_the_last_stage_always_waits() {
        use ChainWhenUnavailable::{NextPool, Wait};
        let binding = Binding {
            models: vec![entry("a", NextPool), entry("b", Wait), entry("c", NextPool)],
            review_models: vec![entry("r", NextPool)],
            ..Binding::default()
        };
        let wire = binding.to_wire();
        let stages: Vec<_> = wire
            .models
            .iter()
            .map(|entry| entry.when_unavailable)
            .collect();
        assert_eq!(stages, [NextPool, Wait, Wait]);
        assert_eq!(wire.review_models[0].when_unavailable, Wait);
        let json = serde_json::to_value(&wire.models).unwrap();
        assert_eq!(json[0]["when_unavailable"], "next_pool");
        assert!(json[1].get("when_unavailable").is_none());
        assert_eq!(
            Binding::from_wire(&wire).models[0].when_unavailable,
            NextPool
        );
    }
}
