//! Output-limit catalog generations pinned per run.
//!
//! A run's `max_tokens` is part of its request settings, so it must not change after the
//! run started (prompt cache contract). Refreshing models.dev therefore publishes a new
//! *generation* for runs admitted afterwards, while every admitted run keeps resolving
//! limits from the generation it was pinned to.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::sync::OnceCell;

use super::RoutedModel;

#[path = "anthropic_output_limits.rs"]
mod anthropic;

pub(super) fn checkpoint_limit(protocol: model::ApiProtocol, saved: Option<u64>) -> Option<u64> {
    saved.or_else(|| {
        (protocol == model::ApiProtocol::AnthropicMessages).then_some(anthropic::LEGACY_DEFAULT)
    })
}

/// One loaded (or lazily loadable) view of the models.dev data.
struct Generation {
    /// `None` inside means the catalog was unavailable when this generation loaded.
    catalog: OnceCell<Option<Arc<catalog::ModelCatalog>>>,
}

impl Generation {
    fn lazy() -> Arc<Self> {
        Arc::new(Self {
            catalog: OnceCell::new(),
        })
    }

    fn loaded(catalog: Arc<catalog::ModelCatalog>) -> Arc<Self> {
        Arc::new(Self {
            catalog: OnceCell::new_with(Some(Some(catalog))),
        })
    }

    /// Concurrent callers share one load; no lock is held while it runs.
    async fn catalog(
        &self,
        load: impl std::future::Future<Output = Option<Arc<catalog::ModelCatalog>>>,
    ) -> Option<Arc<catalog::ModelCatalog>> {
        self.catalog.get_or_init(|| load).await.clone()
    }

    fn unavailable(&self) -> bool {
        matches!(self.catalog.get(), Some(None))
    }
}

struct State {
    /// Generation for runs that have not been pinned yet.
    current: Arc<Generation>,
    /// Generation each admitted run resolves against, for as long as the run is known.
    pinned: BTreeMap<String, Arc<Generation>>,
}

/// Shared output-limit catalog state: the generation new runs start with, and the
/// generation every known run is pinned to. Clones share the same state, so a
/// reconfigured [`RoutedModel`] keeps serving runs of the model it replaces.
#[derive(Clone)]
pub struct OutputLimitCatalogs(Arc<Mutex<State>>);

impl Default for OutputLimitCatalogs {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputLimitCatalogs {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            current: Generation::lazy(),
            pinned: BTreeMap::new(),
        })))
    }

    /// Makes `catalog` the generation of runs pinned from now on. Runs already pinned,
    /// including those whose first request has not been sent, keep their generation.
    pub fn publish(&self, catalog: Arc<catalog::ModelCatalog>) {
        self.lock().current = Generation::loaded(catalog);
    }

    /// The catalog new runs will resolve against, once it has been loaded or published.
    pub fn current_catalog(&self) -> Option<Arc<catalog::ModelCatalog>> {
        self.lock().current.catalog.get().cloned().flatten()
    }

    /// The catalog `run_id` resolves against, without pinning or loading: that of its pinned
    /// generation once that has loaded (`None` if the load failed), otherwise the current one,
    /// if loaded.
    pub(super) fn loaded_catalog_for(
        &self,
        run_id: Option<&str>,
    ) -> Option<Arc<catalog::ModelCatalog>> {
        let state = self.lock();
        run_id
            .and_then(|run_id| state.pinned.get(run_id))
            .and_then(|pinned| pinned.catalog.get())
            .or_else(|| state.current.catalog.get())
            .cloned()
            .flatten()
    }

    /// Reconfiguration carries this state over. A generation that failed to load is
    /// replaced for future runs so the new model retries, as a fresh model would.
    pub fn retry_unavailable(&self) {
        let mut state = self.lock();
        if state.current.unavailable() {
            state.current = Generation::lazy();
        }
    }

    /// Returns the run's generation, pinning it to the current one on first sight.
    fn pin(&self, run_id: &str) -> Arc<Generation> {
        let mut state = self.lock();
        if let Some(pinned) = state.pinned.get(run_id) {
            return Arc::clone(pinned);
        }
        let current = Arc::clone(&state.current);
        state.pinned.insert(run_id.to_owned(), Arc::clone(&current));
        current
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn is_pinned_to_current(&self, run_id: &str) -> Option<bool> {
        let state = self.lock();
        state
            .pinned
            .get(run_id)
            .map(|pinned| Arc::ptr_eq(pinned, &state.current))
    }
}

impl RoutedModel {
    /// The shared output-limit state; clone it to hand to a replacement model.
    pub(super) fn output_limit_state(&self) -> OutputLimitCatalogs {
        self.output_limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn adopt_output_limit_state(&self, shared: &OutputLimitCatalogs) {
        shared.retry_unavailable();
        *self
            .output_limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = shared.clone();
    }

    pub(super) async fn metadata_catalog(&self) -> Option<&Arc<catalog::ModelCatalog>> {
        self.metadata_catalog
            .get_or_init(|| async {
                if self.provider_configs.is_empty() {
                    None
                } else {
                    let directory = self
                        .metadata_catalog_dir
                        .clone()
                        .unwrap_or_else(catalog::default_cache_dir);
                    crate::model_resolve::load_catalog(&directory)
                        .await
                        .map(Arc::new)
                }
            })
            .await
            .as_ref()
    }

    /// Reads models.dev from the local cache once, without a lock, fetch or refresh, so the
    /// context window of a side-question snapshot resolves without waiting on the network.
    /// A catalog the shared cell already holds is used as is; this cell is not consulted by
    /// the image-input decision or the output-limit generations.
    pub(super) async fn load_cached_metadata_catalog(&self) {
        if self.provider_configs.is_empty() || self.metadata_catalog.get().is_some() {
            return;
        }
        self.cached_metadata_catalog
            .get_or_init(|| async {
                let directory = self
                    .metadata_catalog_dir
                    .clone()
                    .unwrap_or_else(catalog::default_cache_dir);
                catalog::ModelCatalog::load_cached(&directory)
                    .await
                    .ok()
                    .map(Arc::new)
            })
            .await;
    }

    /// Pins `run_id` to the current generation unless it is pinned already.
    pub(super) fn pin_output_limits(&self, run_id: &str) {
        self.output_limit_state().pin(run_id);
    }

    /// Pins `run_id` to a generation (if not yet pinned) and returns its catalog.
    pub(super) async fn pinned_catalog(&self, run_id: &str) -> Option<Arc<catalog::ModelCatalog>> {
        let generation = self.output_limit_state().pin(run_id);
        generation
            .catalog(async { self.metadata_catalog().await.cloned() })
            .await
    }

    /// Metadata resolution shared by live requests and pure recovery validation.
    fn configured_output_metadata(
        &self,
        route: &routing::ResolvedRoute,
        catalog: Option<&catalog::ModelCatalog>,
    ) -> Option<u64> {
        let profile = self.provider_configs.get(&route.profile)?;
        let entry = profile
            .models
            .iter()
            .filter(|entry| entry.enabled)
            .find(|entry| entry.id == route.model_id)
            .cloned()
            .unwrap_or_else(|| config::ModelEntryConfig::enabled(&route.model_id));
        crate::model_resolve::resolve_model_output_limit(
            &entry,
            &self.model_presets,
            catalog,
            Some(&route.profile),
            profile.provider_type,
        )
    }

    fn anthropic_default(&self, route: &routing::ResolvedRoute) -> Option<u64> {
        self.providers
            .get(&route.profile)
            .filter(|provider| {
                provider.profile.api_protocol == model::ApiProtocol::AnthropicMessages
            })
            .map(|_| anthropic::default_limit(&route.model_id))
    }

    fn uses_output_limit_catalog(&self, route: &routing::ResolvedRoute) -> bool {
        self.provider_configs.contains_key(&route.profile)
            && self.providers.get(&route.profile).is_some_and(|provider| {
                matches!(
                    provider.profile.api_protocol,
                    model::ApiProtocol::AnthropicMessages
                        | model::ApiProtocol::OpenAiCompletions
                        | model::ApiProtocol::OpenAiResponses
                )
            })
    }

    /// Read-only metadata resolution: never loads a catalog or pins a generation.
    pub(super) fn checkpoint_output_limit(
        &self,
        run_id: &str,
        route: &routing::ResolvedRoute,
        explicit: Option<u32>,
        saved: Option<u64>,
    ) -> Result<Option<u64>, crate::RuntimeError> {
        if let Some(value) = explicit {
            return Ok(Some(u64::from(value)));
        }
        if self.anthropic_default(route).is_some() {
            // Catalog/docs defaults are frozen in the checkpoint, not recomputed
            // from today's catalog. None in legacy Anthropic checkpoints meant 4096.
            return Ok(self
                .configured_output_metadata(route, None)
                .or(saved)
                .or(Some(anthropic::LEGACY_DEFAULT)));
        }
        if !self.uses_output_limit_catalog(route) {
            return Ok(None);
        }
        if let Some(limit) = self.configured_output_metadata(route, None) {
            return Ok(Some(limit));
        }
        let catalogs = self.output_limit_state();
        let state = catalogs.lock();
        let generation = state.pinned.get(run_id).unwrap_or(&state.current);
        let catalog = generation
            .catalog
            .get()
            .cloned()
            .or_else(|| self.metadata_catalog.get().cloned())
            .ok_or_else(|| super::model_error("recovery output-limit catalog not loaded"))?;
        Ok(self.configured_output_metadata(route, catalog.as_deref()))
    }

    pub(super) async fn output_limit(
        &self,
        run_id: &str,
        route: &routing::ResolvedRoute,
        explicit: Option<u32>,
    ) -> Option<u64> {
        // Pin even when an explicit limit is set, preserving the live contract.
        let generation = self.output_limit_state().pin(run_id);
        if let Some(saved) = self
            .recovery_output_limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(run_id)
            && saved.profile == route.profile
            && saved.model == route.model_id
        {
            return saved.limit;
        }
        if let Some(value) = explicit {
            return Some(u64::from(value));
        }
        if !self.uses_output_limit_catalog(route) {
            return self.anthropic_default(route);
        }
        if let Some(limit) = self.configured_output_metadata(route, None) {
            return Some(limit);
        }
        let catalog = generation
            .catalog(async { self.metadata_catalog().await.cloned() })
            .await;
        self.configured_output_metadata(route, catalog.as_deref())
            .or_else(|| self.anthropic_default(route))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn catalog() -> Arc<catalog::ModelCatalog> {
        let directory = tempfile::tempdir().unwrap();
        let fetched_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        std::fs::write(
            directory.path().join("models-dev.json"),
            serde_json::json!({"fetched_at": fetched_at, "api": {}}).to_string(),
        )
        .unwrap();
        Arc::new(
            catalog::ModelCatalog::load_or_refresh(directory.path())
                .await
                .unwrap(),
        )
    }

    // Given: a run pinned to the initial generation whose load is still in flight
    // When: a refresh is published before that load completes
    // Then: the late load finishes for its own run only; it does not replace the published
    // generation, and runs pinned afterwards get the published one.
    #[tokio::test]
    async fn a_slow_initial_load_never_overwrites_a_later_publish() {
        let shared = OutputLimitCatalogs::new();
        let initial = catalog().await;
        let published = catalog().await;
        let generation = shared.pin("run-a");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let load = tokio::spawn({
            let initial = Arc::clone(&initial);
            async move {
                generation
                    .catalog(async move {
                        started_tx.send(()).unwrap();
                        release_rx.await.unwrap();
                        Some(initial)
                    })
                    .await
            }
        });
        started_rx.await.unwrap();

        shared.publish(Arc::clone(&published));
        release_tx.send(()).unwrap();
        let loaded = load.await.unwrap().unwrap();

        assert!(Arc::ptr_eq(&loaded, &initial));
        assert!(Arc::ptr_eq(&shared.current_catalog().unwrap(), &published));
        assert_eq!(shared.is_pinned_to_current("run-a"), Some(false));
        shared.pin("run-b");
        assert_eq!(shared.is_pinned_to_current("run-b"), Some(true));
    }
}
