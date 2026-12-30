//! agents セクション (ロール・カテゴリ単位のバインディング) の設定型を定義します。

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ConfigError;
use crate::agent_categories::{CATEGORIES, CategoryId, category_for_role};

/// Per-role agent binding settings.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AgentsConfig {
    /// Binding for the orchestrator role.
    pub orchestrator: CategorizedRoleBindingConfig,
    /// Binding for the explorer role.
    pub explorer: RoleBindingConfig,
    /// Binding for the worker role.
    pub worker: WorkerBindingConfig,
    /// Binding for the reviewer role.
    #[schemars(schema_with = "reviewer_binding_schema")]
    pub reviewer: CategorizedRoleBindingConfig,
    pub roles: AdditionalRoleBindings,
}

/// agents 内の明示的な route 参照 (チェーンの要素) を旧名→新名で置き換える。
///
/// 各 role (orchestrator/explorer/worker/reviewer/roles.web_researcher/roles.planner/
/// roles.advisor/roles.multimodal_looker/roles.evaluator) と orchestrator.categories /
/// worker.categories / reviewer.categories / roles.advisor.categories の全 category が対象。
/// `models` が空 (暗黙の role 名参照) のものは変更しない。
/// 変換は元の値に対する1回の map lookup で行い、chain/swap での連続置換誤接続を防ぐ。
pub fn rename_route_refs(agents: &mut AgentsConfig, renames: &BTreeMap<String, String>) {
    if renames.is_empty() {
        return;
    }

    for models in [
        &mut agents.orchestrator.base.models,
        &mut agents.explorer.models,
        &mut agents.worker.base.models,
        &mut agents.worker.review_models,
        &mut agents.reviewer.base.models,
        &mut agents.roles.web_researcher.models,
        &mut agents.roles.planner.models,
        &mut agents.roles.advisor.base.models,
        &mut agents.roles.multimodal_looker.models,
        &mut agents.roles.evaluator.models,
        &mut agents.roles.compactor.models,
        &mut agents.roles.image_generator.models,
    ]
    .into_iter()
    .chain(
        agents
            .orchestrator
            .categories
            .values_mut()
            .map(|binding| &mut binding.models),
    )
    .chain(
        agents
            .worker
            .categories
            .values_mut()
            .flat_map(|category| [&mut category.binding.models, &mut category.review_models]),
    )
    .chain(
        agents
            .reviewer
            .categories
            .values_mut()
            .map(|binding| &mut binding.models),
    )
    .chain(
        agents
            .roles
            .advisor
            .categories
            .values_mut()
            .map(|binding| &mut binding.models),
    ) {
        for entry in models {
            if let Some(new_name) = renames.get(&entry.route) {
                entry.route.clone_from(new_name);
            }
        }
    }
}

/// 指定した route を明示的に使用するロールとカテゴリを返す。
pub fn roles_using(logical: &str, agents: &AgentsConfig) -> Vec<String> {
    explicit_refs(agents)
        .into_iter()
        .filter_map(|(address, name)| (name == logical).then_some(address))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// 明示的な route 参照 (チェーンの各要素) を、ロールまたはカテゴリのアドレスと組にして返す。
///
/// アドレスは [`roles_using`] と同じ表記。暗黙のロール名参照は含めない。
/// 1 つのアドレスがチェーンの要素数だけ現れる。
pub fn explicit_refs(agents: &AgentsConfig) -> Vec<(String, String)> {
    let mut refs: Vec<_> = role_bindings(agents)
        .into_iter()
        .flat_map(|(address, binding)| {
            binding
                .models
                .iter()
                .map(move |entry| (address.to_string(), entry.route.clone()))
        })
        .collect();
    refs.extend(
        agents
            .worker
            .review_models
            .iter()
            .map(|entry| ("worker.review_models".into(), entry.route.clone())),
    );
    for (category, binding) in &agents.worker.categories {
        let address = format!("worker.categories.{category}");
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
                .map(|entry| (format!("{address}.review_models"), entry.route.clone())),
        );
    }
    for (role, categories) in [
        ("orchestrator", &agents.orchestrator.categories),
        ("reviewer", &agents.reviewer.categories),
        ("roles.advisor", &agents.roles.advisor.categories),
    ] {
        for (category, binding) in categories {
            for entry in &binding.models {
                refs.push((format!("{role}.categories.{category}"), entry.route.clone()));
            }
        }
    }
    refs
}

/// [`explicit_refs`] のアドレスが指すチェーン。未知のアドレスは `None`。
/// カテゴリが未設定なら空の既定値を作って返す。
pub fn chain_at_mut<'a>(
    agents: &'a mut AgentsConfig,
    address: &str,
) -> Option<&'a mut Vec<ChainEntryConfig>> {
    if address == "worker.review_models" {
        return Some(&mut agents.worker.review_models);
    }
    if let Some(category) = address.strip_prefix("worker.categories.") {
        if let Some(category) = category.strip_suffix(".review_models") {
            return Some(
                &mut agents
                    .worker
                    .categories
                    .entry(category.to_owned())
                    .or_default()
                    .review_models,
            );
        }
        return Some(
            &mut agents
                .worker
                .categories
                .entry(category.to_owned())
                .or_default()
                .binding
                .models,
        );
    }
    let binding = match address {
        "orchestrator" => &mut agents.orchestrator.base,
        "explorer" => &mut agents.explorer,
        "worker" => &mut agents.worker.base,
        "reviewer" => &mut agents.reviewer.base,
        "roles.web_researcher" => &mut agents.roles.web_researcher,
        "roles.planner" => &mut agents.roles.planner,
        "roles.advisor" => &mut agents.roles.advisor,
        "roles.multimodal_looker" => &mut agents.roles.multimodal_looker,
        "roles.evaluator" => &mut agents.roles.evaluator,
        "roles.compactor" => &mut agents.roles.compactor,
        IMAGE_GENERATOR_ADDRESS => &mut agents.roles.image_generator,
        address => {
            let (categories, category) =
                if let Some(category) = address.strip_prefix("roles.advisor.categories.") {
                    (&mut agents.roles.advisor.categories, category)
                } else if let Some(category) = address.strip_prefix("orchestrator.categories.") {
                    (&mut agents.orchestrator.categories, category)
                } else {
                    (
                        &mut agents.reviewer.categories,
                        address.strip_prefix("reviewer.categories.")?,
                    )
                };
            return Some(&mut categories.entry(category.to_owned()).or_default().models);
        }
    };
    Some(&mut binding.models)
}

/// `models` 未指定のため、ロール名へのフォールバックで指定 route を使うロール。
///
/// アドレスは [`roles_using`] と同じ表記。カテゴリはロールの設定を継承するため含めない。
pub fn implicit_roles_using(logical: &str, agents: &AgentsConfig) -> Vec<String> {
    role_bindings(agents)
        .into_iter()
        .filter(|(address, binding)| {
            // The compactor has no implicit route: without a chain it uses the run's own.
            // The image generator has none either: without a chain image generation is off.
            binding.models.is_empty()
                && !matches!(*address, "roles.compactor" | IMAGE_GENERATOR_ADDRESS)
                && address.strip_prefix("roles.").unwrap_or(address) == logical
        })
        .map(|(address, _)| address.to_string())
        .collect()
}

/// `agents.roles.image_generator` の設定上のアドレス ([`explicit_refs`] と同じ表記)。
pub const IMAGE_GENERATOR_ADDRESS: &str = "roles.image_generator";

/// 設定上のアドレスと全 9 ロール、および agent として起動しない compactor と
/// image_generator のバインディングを列挙する。
pub(crate) fn role_bindings(agents: &AgentsConfig) -> [(&str, &RoleBindingConfig); 11] {
    [
        ("orchestrator", &agents.orchestrator),
        ("explorer", &agents.explorer),
        ("worker", &agents.worker.base),
        ("reviewer", &agents.reviewer),
        ("roles.web_researcher", &agents.roles.web_researcher),
        ("roles.planner", &agents.roles.planner),
        ("roles.advisor", &agents.roles.advisor),
        ("roles.multimodal_looker", &agents.roles.multimodal_looker),
        ("roles.evaluator", &agents.roles.evaluator),
        ("roles.compactor", &agents.roles.compactor),
        (IMAGE_GENERATOR_ADDRESS, &agents.roles.image_generator),
    ]
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AdditionalRoleBindings {
    pub web_researcher: RoleBindingConfig,
    pub planner: RoleBindingConfig,
    #[serde(alias = "oracle")]
    pub advisor: CategorizedRoleBindingConfig,
    pub multimodal_looker: RoleBindingConfig,
    pub evaluator: RoleBindingConfig,
    /// The chain tried, in order, when a summary fails on the running model, before the usual
    /// fallbacks. It is never started as an agent. If `models` is empty nothing changes: the
    /// running role's chain summarizes (ADR 0030).
    #[schemars(schema_with = "specialized_role_binding_schema")]
    pub compactor: RoleBindingConfig,
    /// Chain used only for image generation. It is not started as an agent (ADR 0038).
    /// Every candidate is an `image_generation` model. If `models` is empty, image generation is
    /// disabled and there is no implicit fallback to the route named after the role.
    #[schemars(schema_with = "specialized_role_binding_schema")]
    pub image_generator: RoleBindingConfig,
}

impl AgentsConfig {
    /// 画像生成のチェーン (ADR 0038)。空なら画像生成は無効。
    ///
    /// [`Self::binding_for`] は image_generator を agent のロールとして受け付けないため、
    /// 画像生成のチェーンはこの取得口からだけ解決する。
    pub fn image_generator_chain(&self) -> &[ChainEntryConfig] {
        &self.roles.image_generator.models
    }

    /// ロール名とカテゴリからバインディングを解決する。
    ///
    /// 各フィールドはカテゴリ指定値がロール指定値に優先し、カテゴリが未指定の
    /// フィールドはロール値で補完する。`models` の最終フォールバックは
    /// ロール名そのもの (小文字) の route 1 要素。プリセットは名前の参照のみで、本文は
    /// 設定に含まれない。
    ///
    /// ただし `family_presets` はカテゴリに継承しない。例外は `orchestrator` の `intake` で、
    /// カテゴリ側が空ならロール値を使う。
    ///
    /// # Errors
    /// orchestrator/worker/reviewer/advisor 以外、またはカテゴリの所属ロールと異なる指定は
    /// [`ConfigError::CategoryNotAllowedForRole`] を返す。
    /// 未知のロール・カテゴリは型付きエラーになる。
    pub fn binding_for(
        &self,
        role: &str,
        category: Option<&str>,
    ) -> Result<ResolvedAgentBinding, ConfigError> {
        let role = if role == "oracle" { "advisor" } else { role };
        if let Some(category) = category
            && category_for_role(role, category).is_none()
            && (!matches!(role, "orchestrator" | "worker" | "reviewer" | "advisor")
                || CATEGORIES
                    .iter()
                    .any(|defined| defined.id.as_str() == category))
        {
            return Err(ConfigError::CategoryNotAllowedForRole {
                role: role.to_string(),
                category: category.to_string(),
            });
        }
        let binding = match role {
            "orchestrator" => &self.orchestrator.base,
            "explorer" => &self.explorer,
            "worker" => &self.worker.base,
            "reviewer" => &self.reviewer.base,
            "web_researcher" => &self.roles.web_researcher,
            "planner" => &self.roles.planner,
            "advisor" => &self.roles.advisor.base,
            "multimodal_looker" => &self.roles.multimodal_looker,
            "evaluator" => &self.roles.evaluator,
            other => {
                return Err(ConfigError::UnknownAgentRole {
                    role: other.to_string(),
                });
            }
        };
        if let Some(category) = category
            && category_for_role(role, category).is_none()
        {
            return Err(ConfigError::UnknownCategory {
                role: role.to_string(),
                category: category.to_string(),
            });
        }
        let category_binding = match role {
            "orchestrator" => category.and_then(|name| self.orchestrator.categories.get(name)),
            "worker" => {
                category.and_then(|name| self.worker.categories.get(name).map(|c| &c.binding))
            }
            "reviewer" => category.and_then(|name| self.reviewer.categories.get(name)),
            "advisor" => category.and_then(|name| self.roles.advisor.categories.get(name)),
            _ => None,
        };
        let models = category_binding
            .map(|found| &found.models)
            .filter(|models| !models.is_empty())
            .or_else(|| Some(&binding.models).filter(|models| !models.is_empty()))
            .cloned()
            .unwrap_or_else(|| vec![ChainEntryConfig::route(role)]);
        let preset = category_binding
            .and_then(|found| found.preset.clone())
            .or_else(|| binding.preset.clone());
        let generation = match category_binding {
            Some(found) => merge_generation(&binding.generation, &found.generation),
            None => binding.generation.clone(),
        };
        let category_family_presets = category_binding.map(|found| &found.family_presets);
        let inherits_family_presets = category.is_none_or(|name| {
            role == "orchestrator"
                && name == CategoryId::Intake.as_str()
                && category_family_presets.is_none_or(BTreeMap::is_empty)
        });
        let family_presets = if inherits_family_presets {
            binding.family_presets.clone()
        } else {
            category_family_presets.cloned().unwrap_or_default()
        };
        Ok(ResolvedAgentBinding {
            models,
            preset,
            family_presets,
            generation,
        })
    }
}

/// ロールとカテゴリの生成パラメータ上書きをフィールド単位でマージする。
///
/// カテゴリ側で指定のあるフィールドが優先され、未指定のフィールドはロール側の
/// 値で補完される。
fn merge_generation(
    role: &GenerationOverridesConfig,
    category: &GenerationOverridesConfig,
) -> GenerationOverridesConfig {
    GenerationOverridesConfig {
        temperature: category.temperature.or(role.temperature),
        max_tokens: category.max_tokens.or(role.max_tokens),
    }
}

/// Binding settings for a single role.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RoleBindingConfig {
    /// Chain of routes in priority order. When omitted, a single route named after the role (lowercase).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ChainEntryConfig>,
    /// Name of the preset to use. Only the reference is written here, not the body.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Model-family-specific instruction presets that belong only to the current binding.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(schema_with = "family_presets_schema")]
    pub family_presets: BTreeMap<String, String>,
    /// Overrides for generation parameters.
    pub generation: GenerationOverridesConfig,
}

impl RoleBindingConfig {
    /// チェーンの先頭要素の route 名。`models` 未指定なら `None`。
    pub fn head_route(&self) -> Option<&str> {
        self.models.first().map(|entry| entry.route.as_str())
    }
}

/// Base settings of a role that has categories, plus its per-category bindings.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CategorizedRoleBindingConfig {
    #[serde(flatten)]
    pub base: RoleBindingConfig,
    /// Per-category bindings that belong to the role.
    pub categories: BTreeMap<String, CategoryBindingConfig>,
}

impl std::ops::Deref for CategorizedRoleBindingConfig {
    type Target = RoleBindingConfig;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl std::ops::DerefMut for CategorizedRoleBindingConfig {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.base
    }
}

/// Worker-specific role settings and per-category bindings.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerBindingConfig {
    #[serde(flatten)]
    pub base: RoleBindingConfig,
    /// Ordered final-review candidates; empty means not configured.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub review_models: Vec<ChainEntryConfig>,
    /// Per-category bindings (keys are registered worker category names).
    pub categories: BTreeMap<String, WorkerCategoryBindingConfig>,
}

/// A final-review route that is also in the same category's effective Worker chain.
///
/// This is only advisory: the configuration stays valid and the review chain is used as
/// written. Only identical route names are compared; distinct aliases need not be distinct
/// models and no model family is inferred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRouteOverlap {
    /// Worker category the effective chains were resolved for (`None` for the base).
    pub category: Option<String>,
    /// Setting address of the review chain that supplied the route
    /// (`worker.review_models` or `worker.categories.<c>.review_models`).
    pub address: String,
    /// The first review candidate whose route is also in the Worker chain.
    pub route: String,
}

impl ReviewRouteOverlap {
    /// Config path of the review chain, under `prefix` (`""` or `role_profiles.<name>.`).
    pub fn path(&self, prefix: &str) -> String {
        chain_path(prefix, &self.address)
    }
}

impl AgentsConfig {
    /// The first review route that is also in the effective Worker chain, if any.
    ///
    /// Distinct aliases need not be distinct models, so only identical route names count.
    /// An overlap is not an error; callers decide how to surface it.
    ///
    /// # Errors
    /// The Worker binding for `category` cannot be resolved.
    pub fn review_route_overlap(
        &self,
        category: Option<&str>,
    ) -> Result<Option<ReviewRouteOverlap>, ConfigError> {
        let (review, address) = self.worker.review_chain(category);
        let worker = self.binding_for("worker", category)?;
        Ok(review
            .iter()
            .find(|r| worker.models.iter().any(|w| w.route == r.route))
            .map(|entry| ReviewRouteOverlap {
                category: category.map(str::to_owned),
                address,
                route: entry.route.clone(),
            }))
    }

    /// Every review-route overlap in the base Worker and each public Worker category.
    ///
    /// A category that sets neither `models` nor `review_models` inherits both from the
    /// base and is covered by the base's entry; one that overrides only one side is
    /// reported with its own category.
    pub fn review_route_overlaps(&self) -> Vec<ReviewRouteOverlap> {
        std::iter::once(None)
            .chain(
                crate::agent_categories::public_worker_categories()
                    .map(|category| Some(category.id.as_str().to_owned())),
            )
            .filter(|category| {
                category.as_deref().is_none_or(|name| {
                    self.worker.categories.get(name).is_some_and(|binding| {
                        !binding.models.is_empty() || !binding.review_models.is_empty()
                    })
                })
            })
            .filter_map(|category| {
                self.review_route_overlap(category.as_deref())
                    .ok()
                    .flatten()
            })
            .collect()
    }
}

impl WorkerBindingConfig {
    /// The configured review chain and its setting address, without any implicit route.
    pub fn review_chain(&self, category: Option<&str>) -> (&[ChainEntryConfig], String) {
        if let Some(category) = category
            && let Some(binding) = self.categories.get(category)
            && !binding.review_models.is_empty()
        {
            return (
                &binding.review_models,
                format!("worker.categories.{category}.review_models"),
            );
        }
        (&self.review_models, "worker.review_models".into())
    }
}

/// The address convention keeps existing role-chain references intact.
pub(crate) fn chain_path(prefix: &str, address: &str) -> String {
    if address.ends_with(".review_models") {
        format!("{prefix}agents.{address}")
    } else {
        format!("{prefix}agents.{address}.models")
    }
}

/// 共通フィールドの読み取りは `worker.models` 等でも可能。変更は `base` 経由。
impl std::ops::Deref for WorkerBindingConfig {
    type Target = RoleBindingConfig;

    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

/// Worker category with a final-review chain separate from its execution binding.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerCategoryBindingConfig {
    #[serde(flatten)]
    pub binding: CategoryBindingConfig,
    /// Empty inherits the Worker base review chain.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub review_models: Vec<ChainEntryConfig>,
}

impl From<CategoryBindingConfig> for WorkerCategoryBindingConfig {
    fn from(binding: CategoryBindingConfig) -> Self {
        Self {
            binding,
            ..Self::default()
        }
    }
}

impl std::ops::Deref for WorkerCategoryBindingConfig {
    type Target = CategoryBindingConfig;

    fn deref(&self) -> &Self::Target {
        &self.binding
    }
}

impl std::ops::DerefMut for WorkerCategoryBindingConfig {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.binding
    }
}

/// Binding settings for a single category.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CategoryBindingConfig {
    /// Chain of routes in priority order. When omitted, the role's setting applies.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ChainEntryConfig>,
    /// Name of the preset to use. When omitted, the role's setting applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Model-family-specific instruction presets that belong only to the current binding.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(schema_with = "family_presets_schema")]
    pub family_presets: BTreeMap<String, String>,
    /// Overrides for generation parameters.
    pub generation: GenerationOverridesConfig,
}

impl CategoryBindingConfig {
    /// チェーンの先頭要素の route 名。`models` 未指定 (ロール側に従う) なら `None`。
    pub fn head_route(&self) -> Option<&str> {
        self.models.first().map(|entry| entry.route.as_str())
    }
}

/// A single entry of a role's chain (ADR 0030).
///
/// References a route (a pool of paths to the same model) by name and specifies the
/// reasoning effort sent to the members of that route. A chain never references another chain.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ChainEntryConfig {
    /// Name of the referenced `routing.routes` entry.
    pub route: String,
    /// Reasoning effort sent for this entry. When omitted, the provider default applies. Valid values differ per model, so this is a free-form string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Instruction presets for the members of this route pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// What to do when every candidate of this entry is unavailable (full or stopped by its
    /// quota rule). Ignored on the last entry, which always waits.
    #[serde(skip_serializing_if = "ChainWhenUnavailable::is_wait")]
    pub when_unavailable: ChainWhenUnavailable,
}

/// What a chain entry does when none of its candidates can take a new run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ChainWhenUnavailable {
    /// Wait in this entry for a candidate to become available (the default).
    #[default]
    Wait,
    /// Move on to the next entry (pool).
    NextPool,
}

impl ChainWhenUnavailable {
    /// Whether this is the default, which is not written when saving.
    pub fn is_wait(&self) -> bool {
        matches!(self, Self::Wait)
    }
}

fn properties(schema: &mut schemars::Schema) -> &mut serde_json::Map<String, serde_json::Value> {
    schema
        .ensure_object()
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
        .expect("binding schema has properties")
}

fn without_model_presets(
    mut schema: schemars::Schema,
    generator: &mut schemars::SchemaGenerator,
) -> schemars::Schema {
    let mut entry = ChainEntryConfig::json_schema(generator);
    properties(&mut entry).remove("preset");
    let binding = properties(&mut schema);
    binding.remove("family_presets");
    binding.get_mut("models").expect("binding has models")["items"] =
        serde_json::to_value(entry).expect("chain entry schema serializes");
    schema
}

fn specialized_role_binding_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    without_model_presets(RoleBindingConfig::json_schema(generator), generator)
}

fn reviewer_binding_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = CategorizedRoleBindingConfig::json_schema(generator);
    let internal = without_model_presets(CategoryBindingConfig::json_schema(generator), generator);
    let categories = properties(&mut schema)
        .get_mut("categories")
        .expect("Reviewer binding has categories");
    categories["properties"] = serde_json::json!({
        (CategoryId::ToolExecution.as_str()): internal,
    });
    schema
}

impl ChainEntryConfig {
    /// 推論強度を指定しない要素を作る。
    pub fn route(route: impl Into<String>) -> Self {
        Self {
            route: route.into(),
            ..Self::default()
        }
    }

    /// 推論強度を指定した要素を作る。
    pub fn with_effort(route: impl Into<String>, reasoning_effort: impl Into<String>) -> Self {
        Self {
            route: route.into(),
            reasoning_effort: Some(reasoning_effort.into()),
            ..Self::default()
        }
    }
}

/// Overrides for generation parameters. Only the specified fields take effect.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct GenerationOverridesConfig {
    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Maximum number of output tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// Result of resolving [`AgentsConfig::binding_for`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedAgentBinding {
    /// The chain actually used. Always has at least one entry.
    pub models: Vec<ChainEntryConfig>,
    /// Name of the preset actually used (None if unspecified).
    pub preset: Option<String>,
    /// Model-family-specific instruction presets that belong only to this binding.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub family_presets: BTreeMap<String, String>,
    /// Merged generation parameter overrides.
    pub generation: GenerationOverridesConfig,
}

impl ResolvedAgentBinding {
    /// チェーンの先頭要素の route 名。
    pub fn head_route(&self) -> &str {
        self.models.first().map_or("", |entry| entry.route.as_str())
    }
}

fn family_presets_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "propertyNames": { "enum": crate::prompt_sources::FAMILY_NAMES },
        "additionalProperties": { "type": "string" }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_categories::categories_for_role;
    use crate::{Config, ConfigError};

    #[test]
    fn review_candidates_inherit_by_category_and_route_rewrites_do_not_touch_execution() {
        let mut agents = Config::load_standalone_text(
            r#"
[agents.worker]
review_models = [{route = "opposing", reasoning_effort = "high"}]
[agents.worker.categories.wide]
models = [{route = "implementation"}]
review_models = [{route = "other"}]
"#,
        )
        .unwrap()
        .agents;
        assert_eq!(
            agents.worker.review_chain(Some("wide")).0,
            [ChainEntryConfig::route("other")]
        );
        assert_eq!(
            agents.worker.review_chain(Some("quick")).0,
            [ChainEntryConfig::with_effort("opposing", "high")]
        );
        assert_eq!(
            roles_using("other", &agents),
            ["worker.categories.wide.review_models"]
        );
        rename_route_refs(
            &mut agents,
            &[("other".into(), "implementation".into())].into(),
        );
        let overlap = agents.review_route_overlap(Some("wide")).unwrap().unwrap();
        assert_eq!(overlap.route, "implementation");
        assert_eq!(overlap.category.as_deref(), Some("wide"));
        assert_eq!(overlap.address, "worker.categories.wide.review_models");
        assert_eq!(agents.review_route_overlap(None).unwrap(), None);
        assert_eq!(
            agents
                .binding_for("worker", Some("wide"))
                .unwrap()
                .head_route(),
            "implementation"
        );
        chain_at_mut(&mut agents, "worker.categories.wide.review_models")
            .unwrap()
            .clear();
        assert_eq!(agents.review_route_overlap(Some("wide")).unwrap(), None);
        assert_eq!(
            agents.worker.review_chain(Some("wide")).0,
            agents.worker.review_chain(None).0
        );
    }

    #[test]
    fn explicit_refs_lists_all_roles_and_categories_with_matching_addresses() {
        // Given: every role and category explicitly selects the same logical model.
        let addresses = [
            "orchestrator",
            "explorer",
            "worker",
            "reviewer",
            "roles.web_researcher",
            "roles.planner",
            "roles.advisor",
            "roles.multimodal_looker",
            "roles.evaluator",
        ]
        .into_iter()
        .map(String::from)
        .chain(
            categories_for_role("worker")
                .map(|category| format!("worker.categories.{}", category.id.as_str())),
        )
        .chain(
            categories_for_role("advisor")
                .map(|category| format!("roles.advisor.categories.{}", category.id.as_str())),
        )
        .collect::<Vec<_>>();
        let document = addresses
            .iter()
            .map(|address| format!("[agents.{address}]\nmodels = [{{ route = 'shared' }}]\n"))
            .collect::<String>();
        let agents = toml::from_str::<Config>(&document).expect("agents").agents;
        // When: enumerating explicit references.
        let refs = explicit_refs(&agents);
        let expected: BTreeMap<_, _> = addresses
            .iter()
            .map(|address| (address.clone(), "shared".into()))
            .collect();
        // Then: every address occurs once and matches roles_using's naming.
        assert_eq!(refs.len(), addresses.len());
        assert_eq!(refs.into_iter().collect::<BTreeMap<_, _>>(), expected);
        assert_eq!(
            roles_using("shared", &agents),
            expected.into_keys().collect::<Vec<_>>()
        );
        for logical in ["worker", "web_researcher", "shared"] {
            assert!(implicit_roles_using(logical, &agents).is_empty());
        }
    }

    #[test]
    fn explicit_refs_excludes_implicit_roles_and_categories() {
        // Given: a mixture of explicit and inherited references.
        let mut agents = AgentsConfig::default();
        agents
            .worker
            .categories
            .insert("quick".into(), Default::default());
        agents.explorer.models = vec![ChainEntryConfig::route("explore")];
        agents.worker.categories.insert(
            "wide".into(),
            CategoryBindingConfig {
                models: vec![ChainEntryConfig::route("reason")],
                ..Default::default()
            }
            .into(),
        );
        // When: enumerating explicit references.
        let refs: BTreeMap<_, _> = explicit_refs(&agents).into_iter().collect();
        // Then: no implicit role or category is materialized.
        assert_eq!(
            refs,
            BTreeMap::from([
                ("explorer".into(), "explore".into()),
                ("worker.categories.wide".into(), "reason".into()),
            ])
        );
        assert!(explicit_refs(&AgentsConfig::default()).is_empty());
    }

    #[test]
    fn implicit_roles_using_matches_role_fallback_not_config_address_or_category() {
        // Given: all role names are implicit, and a category inherits worker's fallback.
        let mut agents = AgentsConfig::default();
        agents
            .worker
            .categories
            .insert("quick".into(), Default::default());
        // When: looking up every role's fallback name.
        for (logical, address) in [
            ("orchestrator", "orchestrator"),
            ("explorer", "explorer"),
            ("worker", "worker"),
            ("reviewer", "reviewer"),
            ("web_researcher", "roles.web_researcher"),
            ("planner", "roles.planner"),
            ("advisor", "roles.advisor"),
            ("multimodal_looker", "roles.multimodal_looker"),
            ("evaluator", "roles.evaluator"),
        ] {
            // Then: only the role address is reported (not its inheriting categories).
            assert_eq!(implicit_roles_using(logical, &agents), [address]);
        }
        for logical in [
            "quick",
            "roles.web_researcher",
            "unknown",
            "Worker",
            "compactor",
        ] {
            assert!(implicit_roles_using(logical, &agents).is_empty());
        }
        // Given: an explicit reference equal to the fallback is still not implicit.
        agents.worker.base.models = vec![ChainEntryConfig::route("worker")];
        agents.roles.web_researcher.models = vec![ChainEntryConfig::route("web_researcher")];
        // When/Then: explicit references suppress fallback warnings.
        assert!(implicit_roles_using("worker", &agents).is_empty());
        assert!(implicit_roles_using("web_researcher", &agents).is_empty());
    }

    #[test]
    fn rename_route_refs_updates_all_explicit_roles() {
        // Given: 全 9 ロールと compactor が同じ論理モデルを明示的に指定する。
        let doc = r#"
[agents.orchestrator]
models = [{ route = "old" }]
[agents.explorer]
models = [{ route = "old" }]
preset = "old"
[agents.worker]
models = [{ route = "old" }]
[agents.worker.generation]
max_tokens = 1
[agents.reviewer]
models = [{ route = "old" }]
[agents.roles.web_researcher]
models = [{ route = "old" }]
[agents.roles.planner]
models = [{ route = "old" }]
[agents.roles.advisor]
models = [{ route = "old" }]
[agents.roles.multimodal_looker]
models = [{ route = "old" }]
[agents.roles.evaluator]
models = [{ route = "old" }]
[agents.roles.compactor]
models = [{ route = "old" }]
"#;
        let mut agents = toml::from_str::<Config>(doc)
            .expect("agents fixture")
            .agents;
        let expected = toml::from_str::<Config>(&doc.replace(
            "models = [{ route = \"old\" }]",
            "models = [{ route = \"new\" }]",
        ))
        .expect("expected agents")
        .agents;

        rename_route_refs(&mut agents, &[("old".into(), "new".into())].into());

        // Then: route 参照のみ変更し、preset や generation は保持する。
        assert_eq!(agents, expected);
    }

    #[test]
    fn rename_route_refs_updates_all_categories() {
        let mut agents = AgentsConfig::default();
        for category in categories_for_role("worker") {
            agents.worker.categories.insert(
                category.id.as_str().into(),
                CategoryBindingConfig {
                    models: vec![ChainEntryConfig::route("old")],
                    preset: Some("old".into()),
                    ..Default::default()
                }
                .into(),
            );
        }
        for category in categories_for_role("advisor") {
            agents.roles.advisor.categories.insert(
                category.id.as_str().into(),
                CategoryBindingConfig {
                    models: vec![ChainEntryConfig::route("old")],
                    ..Default::default()
                },
            );
        }
        let mut expected = agents.clone();
        for binding in expected
            .worker
            .categories
            .values_mut()
            .map(|c| &mut c.binding)
            .chain(expected.roles.advisor.categories.values_mut())
        {
            binding.models = vec![ChainEntryConfig::route("new")];
        }

        rename_route_refs(&mut agents, &[("old".into(), "new".into())].into());

        assert_eq!(agents, expected);
    }

    #[test]
    fn rename_route_refs_leaves_implicit_refs_untouched() {
        // Given: 全ロールとカテゴリで models が未指定。
        let mut agents = AgentsConfig::default();
        agents.worker.categories.insert(
            "quick".into(),
            CategoryBindingConfig {
                preset: Some("quick-preset".into()),
                ..Default::default()
            }
            .into(),
        );
        let original = agents.clone();
        let renames = [
            "orchestrator",
            "explorer",
            "worker",
            "reviewer",
            "web_researcher",
            "planner",
            "advisor",
            "multimodal_looker",
            "evaluator",
            "quick",
        ]
        .into_iter()
        .map(|name| (name.into(), "renamed".into()))
        .collect();

        rename_route_refs(&mut agents, &renames);

        assert_eq!(agents, original);

        // 明示的な worker 参照が変わっても、それを継承するカテゴリは未指定のまま。
        agents.worker.base.models = vec![ChainEntryConfig::route("worker")];
        let mut expected = agents.clone();
        expected.worker.base.models = vec![ChainEntryConfig::route("renamed")];
        rename_route_refs(&mut agents, &renames);
        assert_eq!(agents, expected);
    }

    fn agents_with_a_and_b_refs() -> AgentsConfig {
        toml::from_str::<Config>(
            r#"
[agents.explorer]
models = [{ route = "A" }]
[agents.reviewer]
models = [{ route = "B" }]
[agents.worker.categories.quick]
models = [{ route = "A" }]
[agents.worker.categories.wide]
models = [{ route = "B" }]
"#,
        )
        .expect("agents fixture")
        .agents
    }

    #[test]
    fn rename_route_refs_maps_chain_once() {
        let mut agents = agents_with_a_and_b_refs();
        let mut expected = agents.clone();
        expected.explorer.models = vec![ChainEntryConfig::route("B")];
        expected.reviewer.models = vec![ChainEntryConfig::route("C")];
        expected.worker.categories.get_mut("quick").unwrap().models =
            vec![ChainEntryConfig::route("B")];
        expected.worker.categories.get_mut("wide").unwrap().models =
            vec![ChainEntryConfig::route("C")];

        rename_route_refs(
            &mut agents,
            &[("A".into(), "B".into()), ("B".into(), "C".into())].into(),
        );

        assert_eq!(agents, expected);
    }

    #[test]
    fn rename_route_refs_swaps_original_refs() {
        let mut agents = agents_with_a_and_b_refs();
        let mut expected = agents.clone();
        expected.explorer.models = vec![ChainEntryConfig::route("B")];
        expected.reviewer.models = vec![ChainEntryConfig::route("A")];
        expected.worker.categories.get_mut("quick").unwrap().models =
            vec![ChainEntryConfig::route("B")];
        expected.worker.categories.get_mut("wide").unwrap().models =
            vec![ChainEntryConfig::route("A")];

        rename_route_refs(
            &mut agents,
            &[("A".into(), "B".into()), ("B".into(), "A".into())].into(),
        );

        assert_eq!(agents, expected);
    }

    #[test]
    fn rename_route_refs_empty_map_is_noop() {
        let mut agents = agents_with_a_and_b_refs();
        let original = agents.clone();

        rename_route_refs(&mut agents, &BTreeMap::new());

        assert_eq!(agents, original);
    }

    #[test]
    fn rename_route_refs_leaves_unmapped_refs_untouched() {
        let mut agents = agents_with_a_and_b_refs();
        let original = agents.clone();

        rename_route_refs(&mut agents, &[("other".into(), "new".into())].into());

        assert_eq!(agents, original);
    }

    #[test]
    fn binding_for_rejects_category_when_role_is_not_categorized() {
        // Given: worker 以外のロールと既知のカテゴリ。
        let agents = AgentsConfig::default();
        // When: explorer のカテゴリを解決する。
        let result = agents.binding_for("explorer", Some("quick"));
        // Then: ロールの既定値へ黙ってフォールバックしない。
        match result {
            Err(error @ ConfigError::CategoryNotAllowedForRole { .. }) => {
                assert_eq!(
                    error.to_string(),
                    "category `quick` is not allowed for role `explorer`; categories are only \
                     allowed on worker, reviewer, advisor and orchestrator"
                );
            }
            other => panic!("CategoryNotAllowedForRole を期待した: {other:?}"),
        }
        assert!(matches!(
            agents.binding_for("orchestrator", Some("wide")),
            Err(ConfigError::CategoryNotAllowedForRole { .. })
        ));
        assert!(matches!(
            agents.binding_for("orchestrator", Some("nope")),
            Err(ConfigError::UnknownCategory { .. })
        ));
    }

    /// An orchestrator binding with every field set, followed by `intake`.
    fn orchestrator_with(intake: &str) -> AgentsConfig {
        let base = r#"
[agents.orchestrator]
models = [{ route = "base" }]
preset = "base-preset"
family_presets = { claude = "base-claude" }
[agents.orchestrator.generation]
temperature = 0.5
max_tokens = 100
"#;
        toml::from_str::<Config>(&format!("{base}{intake}"))
            .expect("agents fixture")
            .agents
    }

    #[test]
    fn intake_unset_inherits_orchestrator_including_nonempty_family_presets() {
        for intake in ["", "[agents.orchestrator.categories.intake]\n"] {
            let agents = orchestrator_with(intake);
            let role = agents.binding_for("orchestrator", None).unwrap();
            assert_eq!(role.family_presets["claude"], "base-claude");

            assert_eq!(
                agents.binding_for("orchestrator", Some("intake")).unwrap(),
                role
            );
        }
    }

    #[test]
    fn intake_partial_binding_inherits_only_missing_fields() {
        let agents = orchestrator_with(
            r#"
[agents.orchestrator.categories.intake]
preset = "intake-preset"
[agents.orchestrator.categories.intake.generation]
max_tokens = 7
"#,
        );
        let mut expected = agents.binding_for("orchestrator", None).unwrap();
        expected.preset = Some("intake-preset".into());
        expected.generation.max_tokens = Some(7);

        assert_eq!(
            agents.binding_for("orchestrator", Some("intake")).unwrap(),
            expected
        );
    }

    #[test]
    fn intake_explicit_binding_overrides_and_only_changes_intake() {
        let agents = orchestrator_with(
            r#"
[agents.orchestrator.categories.intake]
models = [{ route = "triage" }]
preset = "intake-preset"
family_presets = { gpt = "intake-gpt" }
[agents.orchestrator.categories.intake.generation]
temperature = 0.1
max_tokens = 7
"#,
        );

        assert_eq!(
            agents.binding_for("orchestrator", Some("intake")).unwrap(),
            ResolvedAgentBinding {
                models: vec![ChainEntryConfig::route("triage")],
                preset: Some("intake-preset".into()),
                family_presets: [("gpt".into(), "intake-gpt".into())].into(),
                generation: GenerationOverridesConfig {
                    temperature: Some(0.1),
                    max_tokens: Some(7),
                },
            }
        );
        assert_eq!(
            agents.binding_for("orchestrator", None).unwrap(),
            orchestrator_with("")
                .binding_for("orchestrator", None)
                .unwrap()
        );
    }

    #[test]
    fn existing_category_resolution_unchanged() {
        let agents = toml::from_str::<Config>(
            r#"
[agents.worker]
family_presets = { claude = "w" }
[agents.worker.categories.wide]
preset = "p"
[agents.reviewer]
family_presets = { claude = "r" }
[agents.reviewer.categories.plan-review]
preset = "p"
[agents.roles.advisor]
family_presets = { claude = "a" }
[agents.roles.advisor.categories.requirements]
preset = "p"
"#,
        )
        .expect("agents fixture")
        .agents;

        // A category that is set and one that is unset: neither inherits the family presets.
        for (role, category) in [
            ("worker", "wide"),
            ("worker", "quick"),
            ("reviewer", "plan-review"),
            ("reviewer", "tool-execution"),
            ("advisor", "requirements"),
            ("advisor", "optimization"),
        ] {
            let binding = agents.binding_for(role, Some(category)).unwrap();
            assert!(binding.family_presets.is_empty(), "{role}/{category}");
        }
    }

    #[test]
    fn rename_route_refs_covers_orchestrator_categories() {
        let mut agents = toml::from_str::<Config>(
            "[agents.orchestrator.categories.intake]\nmodels = [{ route = 'old' }]\n",
        )
        .expect("agents fixture")
        .agents;
        let address = "orchestrator.categories.intake";
        assert_eq!(explicit_refs(&agents), [(address.into(), "old".into())]);
        assert_eq!(roles_using("old", &agents), [address]);

        rename_route_refs(&mut agents, &[("old".into(), "new".into())].into());

        assert_eq!(
            chain_at_mut(&mut agents, address).cloned(),
            Some(vec![ChainEntryConfig::route("new")])
        );
        assert!(agents.reviewer.categories.is_empty());
    }

    #[test]
    fn private_lesson_categories_route_only_to_their_roles() {
        let agents = AgentsConfig::default();
        assert_eq!(
            agents
                .binding_for("worker", Some("lesson"))
                .unwrap()
                .head_route(),
            "worker"
        );
        assert_eq!(
            agents
                .binding_for("reviewer", Some("lesson_review"))
                .unwrap()
                .head_route(),
            "reviewer"
        );
        assert!(matches!(
            agents.binding_for("worker", Some("lesson_review")),
            Err(ConfigError::CategoryNotAllowedForRole { .. })
        ));
        assert!(matches!(
            agents.binding_for("reviewer", Some("lesson")),
            Err(ConfigError::CategoryNotAllowedForRole { .. })
        ));
    }

    #[test]
    fn agents_binding_rejects_categories_when_role_is_not_categorized() {
        // Given: explorer にカテゴリを設定した TOML。
        let doc = "[agents.explorer.categories.quick]\nmodels = [{ route = \"fast\" }]\n";
        // When: 設定をパースする。
        let result = toml::from_str::<Config>(doc);
        // Then: categories は未知フィールドとして拒否される。
        let error = result.expect_err("worker/reviewer 以外に categories は設定できない");
        assert!(error.to_string().contains("unknown field `categories`"));
    }

    // Given: ロール直下と categories.quick の両方に models / preset を含む設定 TOML
    // When: Config にパースする
    // Then: 各値が意図どおり読み取れる
    #[test]
    fn agents_binding_parses_role_category_models_and_preset() {
        let doc = r#"
[agents.worker]
models = [{ route = "worker" }]
preset = "worker-appendix"

[agents.worker.generation]
temperature = 0.7
max_tokens = 4096

[agents.worker.categories.quick]
models = [{ route = "worker-quick" }]
preset = "quick-appendix"
"#;

        let config: Config = toml::from_str(doc).expect("agents 設定をパースできる");
        let agents = &config.agents;

        assert_eq!(agents.worker.head_route(), Some("worker"));
        assert_eq!(agents.worker.preset.as_deref(), Some("worker-appendix"));
        assert_eq!(agents.worker.generation.temperature, Some(0.7));
        assert_eq!(agents.worker.generation.max_tokens, Some(4096));
        let quick = agents
            .worker
            .categories
            .get("quick")
            .expect("quick カテゴリが存在する");
        assert_eq!(quick.head_route(), Some("worker-quick"));
        assert_eq!(quick.preset.as_deref(), Some("quick-appendix"));
    }

    // Given: [agents.worker] 直下に prompt 本文や system 本文を含む設定 TOML
    // When: Config にパースする
    // Then: いずれも unknown field として拒否される (preset は参照のみ許可)
    #[test]
    fn agents_binding_rejects_prompt_body_field() {
        let prompt_doc = "[agents.worker]\nprompt = \"あなたは worker です\"\n";
        let system_doc = "[agents.worker]\nsystem = \"あなたは worker です\"\n";

        let prompt_error =
            toml::from_str::<Config>(prompt_doc).expect_err("prompt 本文は拒否される");
        let system_error =
            toml::from_str::<Config>(system_doc).expect_err("system 本文は拒否される");

        assert!(
            prompt_error.to_string().contains("`prompt`"),
            "prompt 本文フィールドの拒否エラー: {prompt_error}"
        );
        assert!(
            system_error.to_string().contains("`system`"),
            "system 本文フィールドの拒否エラー: {system_error}"
        );
    }

    // Given: generation の全フィールドを含む設定 TOML
    // When: GenerationOverridesConfig にパースする
    // Then: 型付きの値として読み取れる
    #[test]
    fn generation_overrides_parse_typed_fields() {
        let doc = r#"
temperature = 0.2
max_tokens = 8192
"#;

        let generation: GenerationOverridesConfig =
            toml::from_str(doc).expect("generation 上書きをパースできる");

        assert_eq!(generation.temperature, Some(0.2));
        assert_eq!(generation.max_tokens, Some(8192));
    }

    // Given: generation に未知のキーを含む設定 TOML / When: パースする
    // Then: エラーとして拒否される
    #[test]
    fn generation_overrides_reject_unknown_field() {
        let doc = "temperature = 0.2\nseed = 42\n";

        let result = toml::from_str::<GenerationOverridesConfig>(doc);

        assert!(
            result.is_err(),
            "generation の未知キーは拒否される: {result:?}"
        );
    }

    // Given: ロールとカテゴリの両方にフィールド単位で値がある設定
    // When: binding_for("worker", Some("quick")) を呼ぶ
    // Then: カテゴリ値がロール値にフィールド単位で優先する (未指定はロール値で補完)
    #[test]
    fn binding_for_prefers_category_over_role_per_field() {
        let doc = r#"
[agents.worker]
models = [{ route = "worker" }]
preset = "worker-appendix"

[agents.worker.generation]
temperature = 0.2
max_tokens = 4096

[agents.worker.categories.quick]
models = [{ route = "worker-quick" }]

[agents.worker.categories.quick.generation]
temperature = 0.9
"#;
        let config: Config = toml::from_str(doc).expect("agents 設定をパースできる");

        let resolved = config
            .agents
            .binding_for("worker", Some("quick"))
            .expect("カテゴリバインディングを解決できる");

        assert_eq!(resolved.head_route(), "worker-quick");
        assert_eq!(resolved.preset.as_deref(), Some("worker-appendix"));
        assert_eq!(resolved.generation.temperature, Some(0.9));
        assert_eq!(resolved.generation.max_tokens, Some(4096));
    }

    #[test]
    fn reviewer_category_bindings_merge_per_field_and_fall_back_to_base() {
        let config: Config = toml::from_str(
            r#"
[agents.reviewer]
models = [{ route = "review-base" }]
preset = "base-appendix"
[agents.reviewer.generation]
temperature = 0.2
max_tokens = 4096
[agents.reviewer.categories.plan-review]
models = [{ route = "plan-model" }]
[agents.reviewer.categories.plan-review.generation]
temperature = 0.6
[agents.reviewer.categories.tool-execution]
preset = "tool-appendix"
[agents.reviewer.categories.tool-execution.generation]
max_tokens = 2048
"#,
        )
        .unwrap();
        let agents = config.agents;
        let plan = agents.binding_for("reviewer", Some("plan-review")).unwrap();
        assert_eq!(plan.head_route(), "plan-model");
        assert_eq!(plan.preset.as_deref(), Some("base-appendix"));
        assert_eq!(plan.generation.temperature, Some(0.6));
        assert_eq!(plan.generation.max_tokens, Some(4096));
        let tool = agents
            .binding_for("reviewer", Some("tool-execution"))
            .unwrap();
        assert_eq!(tool.head_route(), "review-base");
        assert_eq!(tool.preset.as_deref(), Some("tool-appendix"));
        assert_eq!(tool.generation.temperature, Some(0.2));
        assert_eq!(tool.generation.max_tokens, Some(2048));
        assert_eq!(
            agents
                .binding_for("reviewer", Some("lesson_review"))
                .unwrap(),
            agents.binding_for("reviewer", None).unwrap()
        );
        let defaults = AgentsConfig::default();
        for category in ["plan-review", "tool-execution"] {
            assert_eq!(
                defaults.binding_for("reviewer", Some(category)).unwrap(),
                defaults.binding_for("reviewer", None).unwrap()
            );
        }
    }

    #[test]
    fn category_bindings_reject_wrong_roles_and_unknown_names() {
        let agents = AgentsConfig::default();
        for (role, category) in [
            ("reviewer", "quick"),
            ("worker", "plan-review"),
            ("worker", "tool-execution"),
            ("planner", "plan-review"),
            ("advisor", "quick"),
            ("advisor", "plan-review"),
            ("worker", "requirements"),
            ("reviewer", "optimization"),
            ("planner", "requirements"),
        ] {
            assert!(matches!(
                agents.binding_for(role, Some(category)),
                Err(ConfigError::CategoryNotAllowedForRole { .. })
            ));
        }
        for role in ["worker", "reviewer", "advisor", "oracle"] {
            assert!(matches!(
                agents.binding_for(role, Some("unknown")),
                Err(ConfigError::UnknownCategory { .. })
            ));
        }
        // Retired names are unknown: no alias, so they never resolve to a new category.
        for category in ["deep", "high-reasoning"] {
            assert!(matches!(
                agents.binding_for("worker", Some(category)),
                Err(ConfigError::UnknownCategory { .. })
            ));
        }
    }

    #[test]
    fn advisor_category_bindings_merge_per_field_and_fall_back_to_base() {
        let config: Config = toml::from_str(
            r#"
[agents.roles.advisor]
models = [{ route = "base" }]
preset = "base-preset"
[agents.roles.advisor.generation]
temperature = 0.2
max_tokens = 100

[agents.roles.advisor.categories.optimization]
models = [{ route = "tuned", reasoning_effort = "high" }]
[agents.roles.advisor.categories.optimization.generation]
max_tokens = 200
"#,
        )
        .unwrap();
        let tuned = config
            .agents
            .binding_for("advisor", Some("optimization"))
            .unwrap();
        assert_eq!(
            tuned.models,
            [ChainEntryConfig::with_effort("tuned", "high")]
        );
        assert_eq!(tuned.preset.as_deref(), Some("base-preset"));
        assert_eq!(tuned.generation.temperature, Some(0.2));
        assert_eq!(tuned.generation.max_tokens, Some(200));
        for (role, category) in [("advisor", Some("requirements")), ("oracle", None)] {
            let inherited = config.agents.binding_for(role, category).unwrap();
            assert_eq!(inherited.models, [ChainEntryConfig::route("base")]);
            assert_eq!(inherited.generation.max_tokens, Some(100));
        }
        assert_eq!(
            config
                .agents
                .binding_for("oracle", Some("optimization"))
                .unwrap(),
            tuned
        );
    }

    #[test]
    fn reviewer_category_model_refs_are_explicit_and_renamed() {
        let mut agents = AgentsConfig::default();
        for category in ["plan-review", "tool-execution", "lesson_review"] {
            agents.reviewer.categories.insert(
                category.into(),
                CategoryBindingConfig {
                    models: vec![ChainEntryConfig::route("old")],
                    preset: Some("old".into()),
                    ..Default::default()
                },
            );
        }
        let expected_addresses = vec![
            "reviewer.categories.lesson_review",
            "reviewer.categories.plan-review",
            "reviewer.categories.tool-execution",
        ];
        assert_eq!(roles_using("old", &agents), expected_addresses);
        assert_eq!(explicit_refs(&agents).len(), 3);
        rename_route_refs(&mut agents, &[("old".into(), "new".into())].into());
        assert!(roles_using("old", &agents).is_empty());
        assert_eq!(roles_using("new", &agents), expected_addresses);
        assert!(agents.reviewer.models.is_empty());
        for binding in agents.reviewer.categories.values() {
            assert_eq!(binding.preset.as_deref(), Some("old"));
        }
    }

    #[test]
    fn reviewer_bindings_reject_unknown_fields() {
        for doc in [
            "[agents.reviewer]\nprompt = 'not allowed'",
            "[agents.reviewer.categories.plan-review]\nweight = 0.5",
            "[agents.reviewer.categories.plan-review.generation]\nseed = 42",
        ] {
            assert!(toml::from_str::<Config>(doc).is_err(), "{doc}");
        }
    }

    // Given: 既知カテゴリ以外のカテゴリ名 / When: binding_for を呼ぶ
    // Then: UnknownCategory の型付きエラーになる
    #[test]
    fn binding_for_unknown_category_is_typed_error() {
        let agents = AgentsConfig::default();

        let result = agents.binding_for("worker", Some("typo"));

        match result {
            Err(ConfigError::UnknownCategory { role, category }) => {
                assert_eq!(role, "worker");
                assert_eq!(category, "typo");
            }
            other => panic!("UnknownCategory を期待した: {other:?}"),
        }
    }

    // Given: 何も設定していない既定の AgentsConfig / When: binding_for("worker", None) を呼ぶ
    // Then: チェーンはロール名 "worker" の 1 要素になり、preset は None
    #[test]
    fn binding_for_defaults_chain_to_role_name() {
        let agents = AgentsConfig::default();

        let resolved = agents
            .binding_for("worker", None)
            .expect("既定バインディングを解決できる");

        assert_eq!(resolved.head_route(), "worker");
        assert_eq!(resolved.preset, None);
        assert_eq!(resolved.generation, GenerationOverridesConfig::default());
    }

    // Given: 固定 4 ロール以外のロール名 / When: binding_for を呼ぶ
    // Then: UnknownAgentRole の型付きエラーになる
    #[test]
    fn binding_for_unknown_role_is_typed_error() {
        let agents = AgentsConfig::default();

        let result = agents.binding_for("typo", None);

        match result {
            Err(ConfigError::UnknownAgentRole { role }) => assert_eq!(role, "typo"),
            other => panic!("UnknownAgentRole を期待した: {other:?}"),
        }
    }

    #[test]
    fn roles_using_finds_base_roles_and_worker_categories() {
        // Given: 複数の固定ロールと worker カテゴリが同じ論理モデルを明示的に指定する。
        let doc = r#"
[agents.orchestrator]
models = [{ route = "shared" }]
[agents.explorer]
models = [{ route = "shared" }]
[agents.worker]
models = [{ route = "shared" }]
[agents.worker.categories.quick]
models = [{ route = "shared" }]
[agents.reviewer]
models = [{ route = "shared" }]
[agents.roles.web_researcher]
models = [{ route = "shared" }]
[agents.roles.planner]
models = [{ route = "shared" }]
[agents.roles.advisor]
models = [{ route = "shared" }]
[agents.roles.multimodal_looker]
models = [{ route = "shared" }]
[agents.roles.evaluator]
models = [{ route = "shared" }]
"#;
        let config: Config = toml::from_str(doc).expect("agents 設定をパースできる");

        // When: 論理モデルを使用する明示的なロールとカテゴリを検索する。
        let result = roles_using("shared", &config.agents);

        // Then: 表示名がソート済みで重複なく返る。
        assert_eq!(
            result,
            vec![
                "explorer",
                "orchestrator",
                "reviewer",
                "roles.advisor",
                "roles.evaluator",
                "roles.multimodal_looker",
                "roles.planner",
                "roles.web_researcher",
                "worker",
                "worker.categories.quick",
            ]
        );
    }

    #[test]
    fn roles_using_returns_empty_for_unused_logical() {
        // Given: 論理モデルを明示的に指定していない既定の agents 設定。
        let agents = AgentsConfig::default();

        // When: 未使用の論理モデルを検索する。
        let result = roles_using("unused", &agents);

        // Then: binding_for のロール名フォールバックを数えず空を返す。
        assert!(result.is_empty());
    }

    // Given: image_generator のチェーンを持つ設定と、持たない設定
    // When: 明示参照・暗黙参照・binding_for・リネームで扱う
    // Then: 明示参照としてだけ現れ、暗黙のフォールバックも agent のロールとしての解決も持たない
    #[test]
    fn image_generator_is_an_explicit_chain_without_implicit_route_or_agent_role() {
        let mut agents = toml::from_str::<Config>(
            "[agents.roles.image_generator]\nmodels = [{ route = 'codex-image' }, { route = 'openai-image' }]\n",
        )
        .expect("image generator chain parses")
        .agents;

        assert_eq!(
            agents
                .image_generator_chain()
                .iter()
                .map(|entry| entry.route.as_str())
                .collect::<Vec<_>>(),
            ["codex-image", "openai-image"]
        );
        assert_eq!(
            explicit_refs(&agents),
            [
                ("roles.image_generator".to_owned(), "codex-image".to_owned()),
                (
                    "roles.image_generator".to_owned(),
                    "openai-image".to_owned()
                ),
            ]
        );
        assert_eq!(
            roles_using("codex-image", &agents),
            ["roles.image_generator"]
        );
        assert!(matches!(
            agents.binding_for("image_generator", None),
            Err(ConfigError::UnknownAgentRole { role }) if role == "image_generator"
        ));
        rename_route_refs(
            &mut agents,
            &[("codex-image".into(), "image".into())].into(),
        );
        assert_eq!(agents.image_generator_chain()[0].route, "image");
        chain_at_mut(&mut agents, IMAGE_GENERATOR_ADDRESS)
            .expect("image generator address")
            .clear();
        assert!(agents.image_generator_chain().is_empty());

        // Without a chain, image generation is off: no role-name route is implied.
        let defaults = AgentsConfig::default();
        assert!(defaults.image_generator_chain().is_empty());
        for logical in ["image_generator", "roles.image_generator"] {
            assert!(implicit_roles_using(logical, &defaults).is_empty());
        }
        assert!(explicit_refs(&defaults).is_empty());
    }
}
