use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use sandbox::CredentialStore;

use catalog::{ModelCatalog, ModelMetadata};
use config::model_capabilities::{self, Capability, ModelsDevFacts, Overrides, Resolved, Support};
use config::{Config, MetadataSource, ModelEntryConfig, ModelPresetConfig};

use crate::compaction::policy::CompactionSettings;

/// Highest-priority source contributing the resolved context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataOrigin {
    Manual,
    Preset,
    Catalog,
    /// models.dev's entry for the API model a Cursor model ID is a variant of.
    ApiEquivalent,
    /// Cursor's own docs table, which only backs up models.dev for models it lacks.
    ProviderDocs,
    Default,
}

/// Model limits; absent values retain the caller's defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelMetadata {
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub origin: MetadataOrigin,
}

/// How a catalog entry was matched to a configured model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogMatch {
    /// The entry the profile itself names, or the same model ID.
    Direct,
    /// The public API model a Cursor model ID is a variant of, found by stripping its
    /// effort, lane and thinking suffixes. Cursor bills a subscription, so the entry's
    /// prices only approximate what the same usage costs through the API.
    ApiEquivalent,
}

fn explicit_entry<'a>(
    entry: &ModelEntryConfig,
    catalog: &'a ModelCatalog,
) -> Option<&'a ModelMetadata> {
    let reference = match entry.metadata_source {
        Some(MetadataSource::ModelsDev) | None => entry.metadata_ref.as_deref(),
        Some(MetadataSource::Manual | MetadataSource::ProviderDefault) => None,
    }?;
    reference
        .split_once('/')
        .and_then(|(provider, model)| {
            catalog
                .find(provider, model)
                .or_else(|| catalog.find(provider, reference))
        })
        .or_else(|| catalog.find_unique_model(reference))
}

/// Whether `entry` names a catalog model explicitly, which then outranks Cursor's own
/// docs table.
pub fn has_explicit_reference(entry: &ModelEntryConfig, catalog: Option<&ModelCatalog>) -> bool {
    catalog.is_some_and(|catalog| explicit_entry(entry, catalog).is_some())
}

/// Cursor model IDs carry effort, lane and thinking suffixes that models.dev does not
/// list; the base model's family names the provider whose API prices it.
fn cursor_api_equivalent<'a>(
    model_id: &str,
    catalog: &'a ModelCatalog,
) -> Option<&'a ModelMetadata> {
    use config::types::cursor_model::{cursor_api_providers, cursor_id_aliases, cursor_lookup_ids};
    let exact = cursor_lookup_ids(model_id);
    // Spellings the catalog may use for the same models; they only rank after every
    // exact ID, so a model whose own name carries a suffix still beats its base.
    let aliases: Vec<String> = exact.iter().flat_map(|id| cursor_id_aliases(id)).collect();
    exact
        .into_iter()
        .chain(aliases.iter().map(String::as_str))
        .find_map(|id| {
            cursor_api_providers(id)
                .iter()
                .find_map(|provider| catalog.find(provider, id))
        })
}

/// A name already spelled `<slug>/<model>` is looked up under `slug` without the prefix,
/// so it is never prefixed twice.
pub(crate) fn without_provider_prefix<'a>(slug: &str, model_id: &'a str) -> &'a str {
    model_id
        .strip_prefix(slug)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(model_id)
}

/// Like [`resolve_catalog_entry`], also reporting whether the entry is only the
/// API-equivalent of a Cursor model.
pub fn resolve_catalog_match<'a>(
    entry: &ModelEntryConfig,
    catalog: &'a ModelCatalog,
    provider_id: Option<&str>,
    provider_type: Option<config::ProviderTypeConfig>,
) -> Option<(&'a ModelMetadata, CatalogMatch)> {
    let model_id = entry.id.as_str();
    explicit_entry(entry, catalog)
        .or_else(|| {
            provider_type
                .map(config::ProviderTypeConfig::models_dev_provider_candidates)
                .unwrap_or(&[])
                .iter()
                .find_map(|slug| catalog.find(slug, without_provider_prefix(slug, model_id)))
                .or_else(|| provider_id.and_then(|provider| catalog.find(provider, model_id)))
                .or_else(|| catalog.find_unique_model(model_id))
                .or_else(|| catalog.find_agreeing_model(model_id))
        })
        .map(|metadata| (metadata, CatalogMatch::Direct))
        .or_else(|| {
            (provider_type == Some(config::ProviderTypeConfig::Cursor))
                .then(|| cursor_api_equivalent(model_id, catalog))
                .flatten()
                .map(|metadata| (metadata, CatalogMatch::ApiEquivalent))
        })
}

/// Shared catalog selection for runtime limits and GUI prices, without modifying configuration.
pub fn resolve_catalog_entry<'a>(
    entry: &ModelEntryConfig,
    catalog: &'a ModelCatalog,
    provider_id: Option<&str>,
    provider_type: Option<config::ProviderTypeConfig>,
) -> Option<&'a ModelMetadata> {
    resolve_catalog_match(entry, catalog, provider_id, provider_type).map(|(metadata, _)| metadata)
}

/// Output-only lookup: the explicit reference first, then the shared catalog selection.
/// Native Anthropic profiles resolve through the `anthropic` provider slug there.
pub(crate) fn resolve_model_output_limit(
    entry: &ModelEntryConfig,
    presets: &BTreeMap<String, ModelPresetConfig>,
    catalog: Option<&ModelCatalog>,
    provider_id: Option<&str>,
    provider_type: config::ProviderTypeConfig,
) -> Option<u64> {
    entry
        .preset
        .as_ref()
        .and_then(|name| presets.get(name))
        .and_then(|preset| preset.max_output_tokens)
        .filter(|limit| *limit > 0)
        .or_else(|| {
            let catalog = catalog?;
            explicit_entry(entry, catalog)
                .or_else(|| resolve_catalog_entry(entry, catalog, provider_id, Some(provider_type)))
                .and_then(|model| model.max_output_tokens)
                .filter(|limit| *limit > 0)
        })
}

/// Cursor's own docs prices for `entry`, unless the entry names a catalog model.
pub fn cursor_docs_pricing(
    entry: &ModelEntryConfig,
    catalog: Option<&ModelCatalog>,
    provider_type: Option<config::ProviderTypeConfig>,
) -> Option<config::types::provider::PriceSchedule> {
    if provider_type != Some(config::ProviderTypeConfig::Cursor)
        || has_explicit_reference(entry, catalog)
    {
        return None;
    }
    let model_id = entry.id.as_str();
    config::types::cursor_model::cursor_docs_pricing(model_id)
}

/// Cursor's own docs figure for `entry`, unless the entry names a catalog model.
pub fn cursor_docs_context_window(
    entry: &ModelEntryConfig,
    catalog: Option<&ModelCatalog>,
    provider_type: Option<config::ProviderTypeConfig>,
) -> Option<u64> {
    if provider_type != Some(config::ProviderTypeConfig::Cursor)
        || has_explicit_reference(entry, catalog)
    {
        return None;
    }
    let model_id = entry.id.as_str();
    config::types::cursor_model::cursor_docs_context_window(model_id)
}

/// Resolves each limit from manual overrides, presets, then the optional catalog.
/// Cursor's docs table only backs up the models the catalog does not resolve.
pub fn resolve_model_metadata(
    entry: &ModelEntryConfig,
    presets: &BTreeMap<String, ModelPresetConfig>,
    catalog: Option<&ModelCatalog>,
    provider_id: Option<&str>,
    provider_type: Option<config::ProviderTypeConfig>,
) -> ResolvedModelMetadata {
    let preset = entry.preset.as_ref().and_then(|name| presets.get(name));
    let matched = catalog
        .and_then(|catalog| resolve_catalog_match(entry, catalog, provider_id, provider_type));
    let catalog_entry = matched.map(|(metadata, _)| metadata);
    let (context_window, origin) = if let Some(window) = entry.context_window {
        (Some(window), MetadataOrigin::Manual)
    } else if let Some(window) = preset.and_then(|preset| preset.context_window) {
        (Some(window), MetadataOrigin::Preset)
    } else if let Some((window, kind)) =
        matched.and_then(|(model, kind)| Some((model.context_window?, kind)))
    {
        (
            Some(window),
            match kind {
                CatalogMatch::Direct => MetadataOrigin::Catalog,
                CatalogMatch::ApiEquivalent => MetadataOrigin::ApiEquivalent,
            },
        )
    } else if let Some(window) = cursor_docs_context_window(entry, catalog, provider_type) {
        (Some(window), MetadataOrigin::ProviderDocs)
    } else {
        (None, MetadataOrigin::Default)
    };
    ResolvedModelMetadata {
        context_window,
        max_output_tokens: preset
            .and_then(|preset| preset.max_output_tokens)
            .filter(|limit| *limit > 0)
            .or_else(|| {
                catalog_entry
                    .and_then(|model| model.max_output_tokens)
                    .filter(|limit| *limit > 0)
            }),
        origin,
    }
}

pub(crate) fn apply_model_windows(
    config: &Config,
    catalog: Option<&ModelCatalog>,
    provider_windows: &BTreeMap<String, u64>,
    settings: &mut CompactionSettings,
) {
    let mut configured = BTreeMap::new();
    let mut discovered = BTreeMap::new();
    for (name, profile) in &config.providers {
        for entry in profile.models.iter().filter(|entry| entry.enabled) {
            let resolved = resolve_model_metadata(
                entry,
                &config.model_presets,
                catalog,
                Some(name),
                Some(profile.provider_type),
            );
            let key = format!("{name}/{}", entry.id);
            let provider_window = provider_windows
                .get(&key)
                .copied()
                .filter(|window| *window > 0);
            // Manual and preset values win. Otherwise the provider's own limit is
            // more specific than models.dev's general metadata.
            let window = match resolved.origin {
                MetadataOrigin::Manual | MetadataOrigin::Preset => resolved.context_window,
                MetadataOrigin::Catalog
                | MetadataOrigin::ApiEquivalent
                | MetadataOrigin::ProviderDocs
                | MetadataOrigin::Default => provider_window.or(resolved.context_window),
            };
            if let Some(window) = window.filter(|window| *window > 0) {
                let target = match resolved.origin {
                    MetadataOrigin::Manual | MetadataOrigin::Preset => &mut configured,
                    MetadataOrigin::Catalog
                    | MetadataOrigin::ApiEquivalent
                    | MetadataOrigin::ProviderDocs
                    | MetadataOrigin::Default => &mut discovered,
                };
                target.entry(entry.id.clone()).or_insert(window);
                target.insert(key, window);
            }
        }
    }
    // Explicit [compaction.model_overrides] takes precedence over model settings.
    for (model, window) in configured {
        settings.model_overrides.entry(model).or_insert(window);
    }
    settings.catalog_windows.extend(discovered);
}

/// What the models.dev entry of `entry` says about image input; `None` without an entry.
fn models_dev_image_facts(
    entry: &ModelEntryConfig,
    catalog: &ModelCatalog,
    profile: Option<&str>,
    provider_type: Option<config::ProviderTypeConfig>,
) -> Option<ModelsDevFacts> {
    let metadata = resolve_catalog_entry(entry, catalog, profile, provider_type)?;
    let input = &metadata.modalities.input;
    Some(ModelsDevFacts {
        image_input: (!input.is_empty()).then(|| input.iter().any(|modality| modality == "image")),
    })
}

/// Whether `entry` takes image input and which layer says so: its `image_input` setting over
/// models.dev. How images in history are sent does not use this answer.
pub fn image_input_of(
    entry: &ModelEntryConfig,
    profile: Option<&str>,
    provider_type: Option<config::ProviderTypeConfig>,
    catalog: Option<&ModelCatalog>,
) -> Resolved {
    let facts =
        catalog.and_then(|catalog| models_dev_image_facts(entry, catalog, profile, provider_type));
    let overrides = Overrides {
        image_input: entry.image_input,
        ..Overrides::default()
    };
    model_capabilities::resolve(
        Capability::ImageInput,
        &entry.id,
        facts.as_ref(),
        &overrides,
    )
}

/// Whether each enabled `profile/model` takes image input, for the models whose
/// catalog entry lists input modalities. Absent models are unknown. The entry's `image_input`
/// setting is not applied here.
pub(crate) fn image_input_models(
    providers: &BTreeMap<String, config::ProviderProfileConfig>,
    catalog: &ModelCatalog,
) -> BTreeMap<String, bool> {
    let mut models = BTreeMap::new();
    for (name, profile) in providers {
        for entry in profile.models.iter().filter(|entry| entry.enabled) {
            let Some(facts) =
                models_dev_image_facts(entry, catalog, Some(name), Some(profile.provider_type))
            else {
                continue;
            };
            let resolved = model_capabilities::resolve(
                Capability::ImageInput,
                &entry.id,
                Some(&facts),
                &Overrides::default(),
            );
            let supported = match resolved.support {
                Support::Supported => true,
                Support::Unsupported => false,
                Support::Unknown => continue,
            };
            models.insert(format!("{name}/{}", entry.id), supported);
        }
    }
    models
}

pub(crate) async fn load_catalog(cache_dir: &Path) -> Option<ModelCatalog> {
    match ModelCatalog::load_or_refresh(cache_dir).await {
        Ok(catalog) => Some(catalog),
        Err(error) => {
            tracing::warn!(%error, "model catalog unavailable; retaining configured defaults");
            None
        }
    }
}

/// Read Codex-specific limits from the same /models endpoint used by the settings UI.
/// Network or credential failures leave models.dev/configuration as the fallback.
async fn load_codex_windows(
    config: &Config,
    store: &Arc<dyn CredentialStore>,
    cache: &providers::CodexCatalogCache,
    base_url: &str,
) -> BTreeMap<String, u64> {
    let mut windows = BTreeMap::new();
    let codex_profiles: Vec<_> = config
        .providers
        .iter()
        .filter(|(_, profile)| profile.provider_type == config::ProviderTypeConfig::OpenAiCodex)
        .collect();
    if codex_profiles.is_empty() {
        return windows;
    }
    for (name, profile) in codex_profiles {
        let config::CredentialRefConfig::Keyring { account, .. } = &profile.credential else {
            continue;
        };
        // Metadata only reads the saved token: it never refreshes it or writes the store.
        let account = match routing::factory::FactoryOptions::default()
            .codex_account(Arc::clone(store), account)
        {
            Ok(account) => account,
            Err(error) => {
                tracing::warn!(profile = %name, %error, "Codex model metadata credentials unavailable");
                continue;
            }
        };
        let access = match account.quota_access_token().await {
            Ok(access) => access,
            Err(error) => {
                tracing::warn!(profile = %name, ?error, "Codex model metadata credentials unavailable");
                continue;
            }
        };
        match providers::list_codex_models_with_cache(
            cache,
            base_url,
            &providers::ProviderAuth::new(access.bearer()),
            access.scope_identity(),
        )
        .await
        {
            Ok(models) => {
                for model in models {
                    if let Some(window) = model.context_window.filter(|window| *window > 0) {
                        windows.insert(format!("{name}/{}", model.slug), window);
                    }
                }
            }
            Err(providers::ProviderError::Http { status, .. }) => {
                tracing::warn!(profile = %name, status, "Codex model metadata unavailable")
            }
            Err(error) => {
                tracing::warn!(profile = %name, %error, "Codex model metadata unavailable")
            }
        }
    }
    windows
}

pub(crate) struct ModelResolution {
    pub(crate) catalog_cache: Arc<providers::CodexCatalogCache>,
    config: Config,
    catalog: tokio::sync::OnceCell<Option<ModelCatalog>>,
    credential_store: Option<Arc<dyn CredentialStore>>,
    provider_windows: tokio::sync::OnceCell<BTreeMap<String, u64>>,
    /// models.dev cache directory; `None` uses [`catalog::default_cache_dir`].
    catalog_dir: Option<std::path::PathBuf>,
}

impl ModelResolution {
    pub(crate) fn new(
        config: &Config,
        credential_store: Option<Arc<dyn CredentialStore>>,
        catalog_dir: Option<std::path::PathBuf>,
        catalog_cache: Arc<providers::CodexCatalogCache>,
    ) -> Self {
        Self {
            config: config.clone(),
            catalog_cache,
            catalog: tokio::sync::OnceCell::new(),
            credential_store,
            provider_windows: tokio::sync::OnceCell::new(),
            catalog_dir,
        }
    }

    pub(crate) async fn apply(&self, settings: &mut CompactionSettings) {
        let needs_catalog = self
            .config
            .providers
            .values()
            .any(|profile| profile.models.iter().any(|entry| entry.enabled));
        let (catalog, provider_windows) = tokio::join!(
            self.catalog.get_or_init(|| async {
                if needs_catalog {
                    let directory = self
                        .catalog_dir
                        .clone()
                        .unwrap_or_else(catalog::default_cache_dir);
                    load_catalog(&directory).await
                } else {
                    None
                }
            }),
            self.provider_windows.get_or_init(|| async {
                match &self.credential_store {
                    Some(store)
                        if self.config.providers.values().any(|profile| {
                            profile.provider_type == config::ProviderTypeConfig::OpenAiCodex
                        }) =>
                    {
                        load_codex_windows(
                            &self.config,
                            store,
                            &self.catalog_cache,
                            providers::provider::codex::CODEX_API_BASE_URL,
                        )
                        .await
                    }
                    Some(_) | None => BTreeMap::new(),
                }
            })
        );
        apply_model_windows(&self.config, catalog.as_ref(), provider_windows, settings);
    }

    /// [`Self::apply`] when the lookups it finishes with were already made, and `false` when
    /// they were not. Never starts one: no catalog is loaded, no provider asked, no credential
    /// read, so a screen can state the windows without costing anything.
    pub(crate) fn apply_if_resolved(&self, settings: &mut CompactionSettings) -> bool {
        let (Some(catalog), Some(provider_windows)) =
            (self.catalog.get(), self.provider_windows.get())
        else {
            return false;
        };
        apply_model_windows(&self.config, catalog.as_ref(), provider_windows, settings);
        true
    }

    pub(crate) fn reconfigured(&self, config: &Config) -> Self {
        Self::new(
            config,
            self.credential_store.clone(),
            self.catalog_dir.clone(),
            self.catalog_cache.clone(),
        )
    }
}

#[cfg(test)]
mod tests;
