//! Account quota acquisition; call `fetch_quota` repeatedly to poll with caching.

mod cli_credentials;
mod wire;

use chrono::{DateTime, Utc};
pub use cli_credentials::default_auth_path;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindow {
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub window_duration: Duration,
    pub resets_at: DateTime<Utc>,
}

impl QuotaWindow {
    /// Compact window-length label derived from the window itself ("5h", "7d").
    /// Slots are plan-dependent: Pro+ plans return their only (weekly) limit as
    /// `primary`, so labels must come from `window_duration`, not slot position.
    pub fn duration_label(&self) -> String {
        let seconds = self.window_duration.as_secs();
        if seconds.is_multiple_of(86_400) {
            format!("{}d", seconds / 86_400)
        } else if seconds.is_multiple_of(3_600) {
            format!("{}h", seconds / 3_600)
        } else if seconds.is_multiple_of(60) {
            format!("{}m", seconds / 60)
        } else {
            format!("{seconds}s")
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodexQuota {
    pub plan: Option<String>,
    pub primary: Option<QuotaWindow>,
    pub secondary: Option<QuotaWindow>,
    pub code_review: Option<QuotaWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaSource {
    /// The unofficial usage endpoint of ChatGPT, read best-effort with the Codex CLI's login.
    Wham,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum QuotaError {
    #[error("quota request timed out")]
    Timeout,
    #[error("invalid quota protocol: {0}")]
    Protocol(&'static str),
    #[error("the Codex CLI login cannot be read for quota")]
    Credentials,
    #[error("the Codex CLI access token is expired or about to expire; quota never refreshes it")]
    TokenUnavailable,
    #[error("quota authentication expired or rejected; re-login needed")]
    ReauthenticationRequired,
    #[error("quota HTTP transport failed")]
    HttpTransport,
    #[error("quota HTTP status {0}")]
    HttpStatus(u16),
}

#[derive(Debug, Clone)]
pub struct QuotaSnapshot {
    pub quota: CodexQuota,
    pub source: QuotaSource,
    pub stale: bool,
    pub fetched_at: DateTime<Utc>,
    pub last_error: Option<QuotaError>,
}

/// The usage endpoint of ChatGPT. Not the inference endpoint; no config or env reaches it.
pub const CODEX_QUOTA_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// Endpoint overrides are for tests only and never come from config.
#[derive(Debug, Clone)]
pub struct QuotaConfig {
    pub wham_endpoint: String,
    /// The Codex CLI auth file the access token is read from (see [`default_auth_path`]).
    pub cli_auth_path: Option<std::path::PathBuf>,
    pub timeout: Duration,
    pub refresh_interval: Duration,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            wham_endpoint: CODEX_QUOTA_URL.into(),
            cli_auth_path: default_auth_path(),
            timeout: Duration::from_secs(10),
            refresh_interval: Duration::from_secs(60),
        }
    }
}

impl QuotaConfig {
    pub fn retry_delay(&self, failures: u32) -> Duration {
        self.refresh_interval
            .clamp(Duration::from_secs(30), Duration::from_secs(600))
            .saturating_mul(2_u32.saturating_pow(failures.min(10)))
            .min(Duration::from_secs(600))
    }
}

/// One client per poller. Recreate to discard cached data.
/// It reads the Codex CLI's access token only: it never refreshes it, never writes the file and
/// never touches evorch's own sign-in, so polling cannot change what inference uses.
pub struct CodexQuotaClient {
    config: QuotaConfig,
    http: reqwest::Client,
    snapshot: Option<QuotaSnapshot>,
    last_error: Option<QuotaError>,
    attempted_at: Option<Instant>,
    failures: u32,
}

impl CodexQuotaClient {
    /// # Errors
    /// Returns `HttpTransport` if TLS/client setup fails.
    pub fn new(config: QuotaConfig) -> Result<Self, QuotaError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(config.timeout)
            .build()
            .map_err(|_| QuotaError::HttpTransport)?;
        Ok(Self {
            config,
            http,
            snapshot: None,
            last_error: None,
            attempted_at: None,
            failures: 0,
        })
    }

    pub fn poll_interval(&self) -> Duration {
        self.config.retry_delay(self.failures)
    }

    /// Fetch through WHAM with the Codex CLI's access token. Within the polling interval return
    /// cache; after failures retain the last good data as stale.
    /// # Errors
    /// Returns source errors when no good snapshot has ever been acquired.
    pub async fn fetch_quota(&mut self) -> Result<QuotaSnapshot, QuotaError> {
        if self
            .attempted_at
            .is_some_and(|at| at.elapsed() < self.poll_interval())
        {
            if let Some(snapshot) = &self.snapshot {
                return Ok(snapshot.clone());
            }
            if let Some(error) = &self.last_error {
                return Err(error.clone());
            }
        }
        let result = match cli_credentials::read(self.config.cli_auth_path.clone()).await {
            Ok(access) => wire::fetch_authorized(&self.http, &self.config, &access)
                .await
                .map(|quota| (quota, QuotaSource::Wham)),
            Err(error) => Err(error),
        };
        self.attempted_at = Some(Instant::now());
        match result {
            Ok((quota, source)) => {
                self.failures = 0;
                self.last_error = None;
                let snapshot = QuotaSnapshot {
                    quota,
                    source,
                    stale: false,
                    fetched_at: SystemTime::now().into(),
                    last_error: None,
                };
                self.snapshot = Some(snapshot.clone());
                Ok(snapshot)
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                self.last_error = Some(error.clone());
                match &mut self.snapshot {
                    Some(snapshot) => {
                        snapshot.stale = true;
                        snapshot.last_error = Some(error);
                        Ok(snapshot.clone())
                    }
                    None => Err(error),
                }
            }
        }
    }
}
