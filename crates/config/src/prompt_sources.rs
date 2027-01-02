//! エージェントプロンプトの必要ソース集合を fail-closed で収集します。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::agent_categories::CATEGORIES;
use crate::presets::{PresetOrigin, PresetStore};
use crate::types::agents::{AgentsConfig, RoleBindingConfig};
use crate::{Config, ConfigError};

/// モデルファミリー名 (固定 6 種、generic を含む)。
pub(crate) const FAMILY_NAMES: &[&str] = &[
    "claude",
    "openai-reasoning",
    "gpt",
    "gemini",
    "kimi",
    "generic",
];

/// 同梱の role×family preset (`role-<role>-<family>`) を持つ (ロール, 検索キー) の組。
///
/// ロール名は `role_bindings`。検索キーは [`FAMILY_NAMES`] のキーか、
/// `deepseek-v4p1-flash` のようなモデル専用キーで、設定キーではない。
/// 組み合わせの適用条件 (カテゴリなしのロールにだけ付く系統層と、カテゴリに
/// よらず付くモデル専用補足) は runtime のカタログが決める。
const ROLE_FAMILY_PRESETS: &[(&str, &str)] =
    &[("reviewer", "gpt"), ("worker", "deepseek-v4p1-flash")];

/// 収集したエージェントプロンプトのソース集合。
#[derive(Debug, Clone, PartialEq)]
pub struct AgentPromptSources {
    /// ロール別ベースライン (キー: ロール名)。
    pub role_baselines: BTreeMap<String, String>,
    /// モデルファミリー別セクション (キー: ファミリー名、generic を含む全 6 種)。
    pub family_sections: BTreeMap<String, String>,
    /// ロール × ファミリー別セクション (キー: (ロール名, 検索キー))。
    ///
    /// 検索キーはファミリー名 ([`FAMILY_NAMES`]) か、モデル専用 preset の内部キー。
    pub role_family_sections: BTreeMap<(String, String), String>,
    /// カテゴリ別オーバーレイ (worker/reviewer 公開カテゴリと内部カテゴリ)。
    pub category_overlays: BTreeMap<String, String>,
    /// agents 設定が参照する appendix プリセット本文 (キー: プリセット名)。
    pub appendices: BTreeMap<String, String>,
    /// Model preset names supplied by user overrides rather than the bundled store.
    pub user_overrides: BTreeSet<String>,
}

/// 設定からエージェントプロンプトに必要な全文ソースをすべて収集する。
///
/// ロール別ベースライン 8 種、モデルファミリー別セクション 6 種 (generic を
/// 含む)、カテゴリ別オーバーレイ、および agents 設定の `preset` 参照が
/// 指す appendix 本文を解決する。1 つでも解決できなければプロバイダに到達
/// 可能になる前にエラーで失敗する (fail-closed)。エラーにプリセット本文は
/// 含まれない。
///
/// `user_config_dir` はユーザー設定ディレクトリ (例: `~/.config/evorch`) で、
/// プリセット上書きはその `presets` サブディレクトリから解決する。
///
/// # Errors
/// 必要なプリセットが 1 つでも解決できなければ [`ConfigError`] を返す。
pub fn resolve_prompt_sources(
    config: &Config,
    user_config_dir: Option<&Path>,
) -> Result<AgentPromptSources, ConfigError> {
    let presets_dir = user_config_dir.map(|dir| dir.join("presets"));
    let mut store = Resolver {
        dir: presets_dir.as_deref(),
        cache: BTreeMap::new(),
    };
    let appendices = resolve_appendices(config, &mut store)?;
    let mut sources = AgentPromptSources {
        role_baselines: resolve_role_baselines(&config.agents, &mut store)?,
        family_sections: resolve_families(&mut store)?,
        role_family_sections: resolve_role_families(&mut store)?,
        category_overlays: resolve_categories(&mut store)?,
        appendices,
        user_overrides: store
            .cache
            .into_iter()
            .filter_map(|(name, (_, origin))| {
                matches!(origin, PresetOrigin::User(_)).then_some(name)
            })
            .collect(),
    };
    // Presets are resolved as usual first, so an unreadable one fails the same
    // with a candidate as without one.
    if let Some(candidate) = &config.eval_candidate {
        candidate.prompts.apply(&mut sources);
    }
    Ok(sources)
}

struct Resolver<'a> {
    dir: Option<&'a Path>,
    cache: BTreeMap<String, (String, PresetOrigin)>,
}

impl Resolver<'_> {
    fn resolve(&mut self, name: &str) -> Result<String, ConfigError> {
        let entry = match self.cache.entry(name.to_owned()) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(PresetStore::resolve_with_origin(name, self.dir)?)
            }
        };
        Ok(entry.0.clone())
    }
}

/// ロールとバインディングの対応表を返す。
fn role_bindings(agents: &AgentsConfig) -> [(&'static str, &RoleBindingConfig); 9] {
    [
        ("orchestrator", &agents.orchestrator),
        ("explorer", &agents.explorer),
        ("worker", &agents.worker),
        ("reviewer", &agents.reviewer),
        ("webresearcher", &agents.roles.web_researcher),
        ("planner", &agents.roles.planner),
        ("advisor", &agents.roles.advisor),
        ("multimodallooker", &agents.roles.multimodal_looker),
        ("evaluator", &agents.roles.evaluator),
    ]
}

/// ロール別ベースライン (`role-<rolename>`) を解決する。
fn resolve_role_baselines(
    agents: &AgentsConfig,
    store: &mut Resolver<'_>,
) -> Result<BTreeMap<String, String>, ConfigError> {
    let mut sources = BTreeMap::new();
    for (role, _) in role_bindings(agents) {
        let name = format!("role-{role}");
        let body = store.resolve(&name)?;
        sources.insert(role.to_string(), body);
    }
    Ok(sources)
}

/// モデルファミリー別セクション (`family-<key>`) を解決する。
fn resolve_families(store: &mut Resolver<'_>) -> Result<BTreeMap<String, String>, ConfigError> {
    let mut sources = BTreeMap::new();
    for family in FAMILY_NAMES {
        let name = format!("family-{family}");
        let body = store.resolve(&name)?;
        sources.insert((*family).to_string(), body);
    }
    Ok(sources)
}

/// ロール × ファミリー別セクション (`role-<role>-<family>`) を解決する。
fn resolve_role_families(
    store: &mut Resolver<'_>,
) -> Result<BTreeMap<(String, String), String>, ConfigError> {
    let mut sources = BTreeMap::new();
    for (role, family) in ROLE_FAMILY_PRESETS {
        let name = format!("role-{role}-{family}");
        let body = store.resolve(&name)?;
        sources.insert(((*role).to_string(), (*family).to_string()), body);
    }
    Ok(sources)
}

/// カテゴリ別オーバーレイ (`category-<name>`) を解決する。
fn resolve_categories(store: &mut Resolver<'_>) -> Result<BTreeMap<String, String>, ConfigError> {
    let mut sources = BTreeMap::new();
    for category in CATEGORIES {
        let body = store.resolve(category.overlay_preset)?;
        sources.insert(category.id.as_str().to_string(), body);
    }
    Ok(sources)
}

/// agents 設定が参照する appendix プリセット本文を重複なく解決する。
fn resolve_appendices(
    config: &Config,
    store: &mut Resolver<'_>,
) -> Result<BTreeMap<String, String>, ConfigError> {
    let agents = &config.agents;
    let mut names = BTreeSet::new();
    for (_, binding) in role_bindings(agents) {
        if let Some(preset) = &binding.preset {
            names.insert(preset.clone());
        }
    }
    for category in agents
        .worker
        .categories
        .values()
        .map(|category| &category.binding)
        .chain(agents.orchestrator.categories.values())
        .chain(agents.reviewer.categories.values())
        .chain(agents.roles.advisor.categories.values())
    {
        if let Some(preset) = &category.preset {
            names.insert(preset.clone());
        }
    }
    let mut sources = BTreeMap::new();
    for name in names {
        let body = store.resolve(&name)?;
        sources.insert(name, body);
    }
    for (prefix, agents) in std::iter::once(("agents".to_owned(), agents)).chain(
        config
            .role_profiles
            .iter()
            .map(|(name, profile)| (format!("role_profiles.{name}.agents"), &profile.agents)),
    ) {
        let mut references = Vec::new();
        for (role, binding) in crate::types::agents::role_bindings(agents) {
            let path = format!("{prefix}.{role}");
            if matches!(role, "roles.compactor" | "roles.image_generator")
                && (!binding.family_presets.is_empty()
                    || binding.models.iter().any(|entry| entry.preset.is_some()))
            {
                return Err(ConfigError::InvalidField {
                    path,
                    message: "model instruction presets are only allowed on conversational roles"
                        .into(),
                });
            }
            binding_preset_refs(
                &path,
                &binding.models,
                &binding.family_presets,
                binding.preset.as_deref(),
                &mut references,
            );
        }
        for (role, category, binding) in agents
            .worker
            .categories
            .iter()
            .map(|(c, b)| ("worker", c, &b.binding))
            .chain(
                agents
                    .reviewer
                    .categories
                    .iter()
                    .map(|(c, b)| ("reviewer", c, b)),
            )
            .chain(
                agents
                    .roles
                    .advisor
                    .categories
                    .iter()
                    .map(|(c, b)| ("roles.advisor", c, b)),
            )
        {
            binding_preset_refs(
                &format!("{prefix}.{role}.categories.{category}"),
                &binding.models,
                &binding.family_presets,
                binding.preset.as_deref(),
                &mut references,
            );
        }
        for (category, binding) in &agents.orchestrator.categories {
            binding_preset_refs(
                &format!("{prefix}.orchestrator.categories.{category}"),
                &binding.models,
                &binding.family_presets,
                binding.preset.as_deref(),
                &mut references,
            );
        }
        chain_preset_refs(
            &format!("{prefix}.worker.review_models"),
            &agents.worker.review_models,
            &mut references,
        );
        for (category, binding) in &agents.worker.categories {
            chain_preset_refs(
                &format!("{prefix}.worker.categories.{category}.review_models"),
                &binding.review_models,
                &mut references,
            );
        }
        for (path, name) in references {
            if !sources.contains_key(name) {
                let body = store
                    .resolve(name)
                    .map_err(|error| ConfigError::InvalidField {
                        path,
                        message: error.to_string(),
                    })?;
                sources.insert(name.to_owned(), body);
            }
        }
    }
    Ok(sources)
}

fn binding_preset_refs<'a>(
    path: &str,
    models: &'a [crate::ChainEntryConfig],
    families: &'a BTreeMap<String, String>,
    common: Option<&'a str>,
    out: &mut Vec<(String, &'a str)>,
) {
    if let Some(name) = common {
        out.push((format!("{path}.preset"), name));
    }
    out.extend(
        families
            .iter()
            .map(|(family, name)| (format!("{path}.family_presets.{family}"), name.as_str())),
    );
    chain_preset_refs(&format!("{path}.models"), models, out);
}

fn chain_preset_refs<'a>(
    path: &str,
    chain: &'a [crate::ChainEntryConfig],
    out: &mut Vec<(String, &'a str)>,
) {
    out.extend(
        chain.iter().enumerate().filter_map(|(i, entry)| {
            Some((format!("{path}[{i}].preset"), entry.preset.as_deref()?))
        }),
    );
}
