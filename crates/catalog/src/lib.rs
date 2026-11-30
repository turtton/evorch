mod cache;
mod metadata;

pub use metadata::{Modalities, ModePricing, ModelMetadata, PriceTier, Prices};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;

const ENDPOINT: &str = "https://models.dev/api.json";
const TTL: Duration = Duration::from_secs(24 * 60 * 60);
type Api = BTreeMap<String, metadata::Provider>;

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("catalog cache I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid catalog JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("catalog task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("another process is refreshing the catalog")]
    RefreshBusy,
}

/// Result of [`ModelCatalog::force_refresh`]. Callers apply new data only for
/// [`Self::Refreshed`]; the retained cache is what they already had.
#[derive(Debug)]
pub enum RefreshOutcome {
    /// Fetched from models.dev and saved atomically.
    Refreshed(ModelCatalog),
    /// The fetch failed or the refresh lock was busy; the readable cache is served.
    CacheRetained {
        catalog: ModelCatalog,
        reason: CatalogError,
    },
}

impl RefreshOutcome {
    pub fn catalog(&self) -> &ModelCatalog {
        match self {
            Self::Refreshed(catalog) | Self::CacheRetained { catalog, .. } => catalog,
        }
    }

    pub fn into_catalog(self) -> ModelCatalog {
        match self {
            Self::Refreshed(catalog) | Self::CacheRetained { catalog, .. } => catalog,
        }
    }
}

#[derive(Debug)]
pub struct ModelCatalog {
    api: Api,
    fetched_at: u64,
    refresh: Option<JoinHandle<Result<Self, CatalogError>>>,
}

impl ModelCatalog {
    /// Returns cached data; stale data schedules one refresh on the current Tokio runtime.
    pub async fn load_or_refresh(cache_dir: &Path) -> Result<Self, CatalogError> {
        Self::load_with(cache_dir, ENDPOINT).await
    }

    /// Reads the local cache only, however stale: no lock, no fetch and no scheduled
    /// refresh, so it never waits on the network. Without a readable cache it is an error.
    pub async fn load_cached(cache_dir: &Path) -> Result<Self, CatalogError> {
        cache::read(cache_dir).await
    }

    /// Fetches immediately. When the fetch fails or another process holds the refresh
    /// lock, readable cached data keeps being served and the outcome says so; only a
    /// failure without any readable cache is an error.
    pub async fn force_refresh(cache_dir: &Path) -> Result<RefreshOutcome, CatalogError> {
        Self::refresh_with(cache_dir, ENDPOINT).await
    }

    /// When the data was fetched from models.dev, which a stale cache keeps.
    pub fn fetched_at(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(self.fetched_at)
    }

    pub fn find(&self, provider: &str, model: &str) -> Option<&ModelMetadata> {
        self.api.get(provider)?.models.get(model)
    }

    /// For duplicate model IDs, the lexicographically first provider ID wins.
    pub fn find_by_model_id(&self, model: &str) -> Option<&ModelMetadata> {
        self.api
            .values()
            .find_map(|provider| provider.models.get(model))
    }

    /// Returns the first exact model entry when all providers agree on both limits.
    ///
    /// A single carrier trivially agrees. Provider choice is irrelevant for agreed limits;
    /// pricing still follows the first provider as a best-effort choice.
    pub fn find_agreeing_model(&self, model: &str) -> Option<&ModelMetadata> {
        let mut matches = self
            .api
            .values()
            .filter_map(|provider| provider.models.get(model));
        let first = matches.next()?;
        let limits = (first.context_window, first.max_output_tokens);
        matches
            .all(|candidate| (candidate.context_window, candidate.max_output_tokens) == limits)
            .then_some(first)
    }

    /// Matches exact IDs first, then slash-delimited suffixes; rejects ambiguous candidates.
    pub fn find_unique_model(&self, model: &str) -> Option<&ModelMetadata> {
        if model.is_empty() {
            return None;
        }
        if self.find_by_model_id(model).is_some() {
            let mut matches = self
                .api
                .values()
                .filter_map(|provider| provider.models.get(model));
            let first = matches.next()?;
            return matches.next().is_none().then_some(first);
        }
        let mut matches = self
            .api
            .values()
            .flat_map(|provider| &provider.models)
            .filter(|(id, _)| {
                id.strip_suffix(model)
                    .is_some_and(|prefix| prefix.ends_with('/'))
            })
            .map(|(_, metadata)| metadata);
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// Takes the scheduled refresh handle; dropping it does not cancel the refresh.
    pub fn take_refresh(&mut self) -> Option<JoinHandle<Result<Self, CatalogError>>> {
        self.refresh.take()
    }

    fn is_fresh(&self) -> bool {
        now()
            .checked_sub(self.fetched_at)
            .is_some_and(|age| age < TTL.as_secs())
    }

    async fn load_with(dir: &Path, endpoint: &str) -> Result<Self, CatalogError> {
        let cached = match cache::read(dir).await.ok() {
            Some(catalog) if catalog.is_fresh() => return Ok(catalog),
            other => other,
        };
        let lock = match cache::lock(dir).await {
            Ok(lock) => lock,
            Err(error) => return cached.ok_or(error),
        };
        let current = cache::read(dir).await.ok();
        if let Some(current) = current.filter(Self::is_fresh) {
            return Ok(current);
        }
        if let Some(mut stale) = cached {
            let dir = dir.to_owned();
            let endpoint = endpoint.to_owned();
            stale.refresh = Some(tokio::spawn(async move {
                Self::fetch(&dir, &endpoint, lock).await
            }));
            return Ok(stale);
        }
        Self::fetch(dir, endpoint, lock).await
    }

    async fn refresh_with(dir: &Path, endpoint: &str) -> Result<RefreshOutcome, CatalogError> {
        let cached = cache::read(dir).await.ok();
        let lock = match cache::lock(dir).await {
            Ok(lock) => lock,
            Err(reason) => return Self::retain(cached, reason),
        };
        match Self::fetch(dir, endpoint, lock).await {
            Ok(catalog) => Ok(RefreshOutcome::Refreshed(catalog)),
            Err(reason) => Self::retain(cached, reason),
        }
    }

    fn retain(cached: Option<Self>, reason: CatalogError) -> Result<RefreshOutcome, CatalogError> {
        match cached {
            Some(catalog) => Ok(RefreshOutcome::CacheRetained { catalog, reason }),
            None => Err(reason),
        }
    }

    async fn fetch(dir: &Path, endpoint: &str, lock: std::fs::File) -> Result<Self, CatalogError> {
        let bytes = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .build()?
            .get(endpoint)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || {
            let api: Api = serde_json::from_slice(&bytes)?;
            let fetched_at = now();
            cache::write(&dir, fetched_at, &bytes)?;
            drop(lock);
            Ok(Self {
                api,
                fetched_at,
                refresh: None,
            })
        })
        .await?
    }
}

/// Returns XDG_CACHE_HOME/evorch, HOME/.cache/evorch, or a temporary fallback.
pub fn default_cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })
        .unwrap_or_else(std::env::temp_dir)
        .join("evorch")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod edge_tests;
