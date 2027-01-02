//! GitHub PR tracking and bounded CI-notice preparation (ADR 0043).
//!
//! Structured facts come from [`PullRequestSource`]; [`service`] schedules the links of every thread
//! and prepares eligible failure notices in the shared durable outbox. Delivery belongs
//! to the common runtime driver, never to a second PR queue or direct history editing.
//!
//! PR bodies, comments and review texts are never requested. Titles remain display-only.
//! CI logs are fetched separately, only after reservation, and remain bounded data rather
//! than instructions or review evidence.

pub(crate) mod auto_link;
pub mod candidates;
pub mod checkout;
pub mod diff;
pub mod environment;
pub mod fake;
pub mod locator;
pub mod log_source;
pub mod review;
mod runtime;
pub mod service;
pub mod source;

use std::time::Duration;

use async_trait::async_trait;
use storage::pull_requests::{
    FetchErrorKind, FetchFailure, PULL_REQUEST_ERROR_MAX_CHARS, PullRequestDisplay,
    PullRequestFacts, PullRequestKey, sanitize_single_line,
};

pub use checkout::{CheckoutMiss, CheckoutResolution, resolve_checkout};
pub use environment::ThreadEnvironment;
pub use fake::{FakeProcessRunner, FakePullRequestSource, FetchGate};
pub use locator::{LocatorError, parse_locator};
pub use log_source::{
    CiLogBundle, CiLogRun, CiLogSkip, FakePullRequestLogSource, GhLogSource, LogLimits, LogRequest,
    LogSkipKind, LogSkipReason, PullRequestLogSource, minimal_ci_log_data, render_ci_log_data,
};
pub use review::{
    Freshness, ReviewLookup, ReviewPullRequest, ReviewRefresh, ReviewSupply, StaleReason,
};
pub use service::{
    DerivedThreadKind, HeadAttribution, InheritanceScheduling, PrNoticeDelivery, PullRequestError,
    PullRequestService, ServiceParts, SystemWallClock, WallClock,
};
pub use source::{GhSource, ProcessError, ProcessOutput, ProcessRunner, ProcessSpec, ReapedRun};

/// The facts of one successful fetch, as the source reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPullRequest {
    /// The pull request that was asked for.
    pub requested: PullRequestKey,
    /// The pull request GitHub answered with. Differs from `requested` only in the
    /// repository (a renamed or transferred repository is followed by GitHub).
    pub canonical: PullRequestKey,
    /// The pull request's web URL on github.com.
    pub url: String,
    /// The facts in the form [`StorageHandle::commit_pull_request_fetch`] stores.
    ///
    /// [`StorageHandle::commit_pull_request_fetch`]: storage::StorageHandle::commit_pull_request_fetch
    pub facts: PullRequestFacts,
    /// What the same fetch gave for a display only (the cleaned title). Stored with the
    /// facts but never part of them.
    pub display: PullRequestDisplay,
    /// When the fetch ended, in nanoseconds since the Unix epoch.
    pub fetched_at_ns: i64,
}

/// Gets the facts of a pull request. Implementations are cancel-safe: dropping the future
/// ends the fetch and leaves no work behind (the `gh` child is killed).
#[async_trait]
pub trait PullRequestSource: Send + Sync {
    /// Fetches `key`, giving up after `deadline`.
    ///
    /// The service confirms that tracking is on and that the thread still has its link
    /// immediately before this call and waits for nothing after it, so an implementation that
    /// starts a process starts it before its first `await`.
    ///
    /// # Errors
    /// A [`FetchError`]; see its variants. A partial or unrecognized answer is an error,
    /// never a success with less in it.
    async fn fetch(
        &self,
        key: &PullRequestKey,
        deadline: Duration,
    ) -> Result<FetchedPullRequest, FetchError>;

    /// Asks GitHub who opened `key`, when and from which branch, and which account is asking.
    /// Used once for a link the harness would make itself, so an answer is a fact about the
    /// moment of the call. A source that cannot tell says so; the pull request then stays a
    /// candidate.
    ///
    /// # Errors
    /// A [`FetchError`]; [`FetchError::Other`] by default.
    async fn fetch_origin(
        &self,
        key: &PullRequestKey,
        deadline: Duration,
    ) -> Result<PullRequestOrigin, FetchError> {
        let _ = (key, deadline);
        Err(FetchError::other(
            "this source does not report who opened a pull request",
        ))
    }
}

/// What GitHub says about the pull request a thread believes it just opened, and who is asking.
/// Read once, before the link is made, and never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestOrigin {
    /// The pull request GitHub answered with (the base repository it names in its URL).
    pub canonical: PullRequestKey,
    /// The login `gh` is authenticated as.
    pub viewer_login: String,
    /// The login of the pull request's author.
    pub author_login: String,
    /// Open, closed or merged.
    pub state: storage::pull_requests::PullRequestState,
    /// When it was created, in nanoseconds since the Unix epoch.
    pub created_at_ns: i64,
    /// The branch it merges into.
    pub base_branch: String,
    /// The repository its head branch lives in (`owner/name`, lowercase); `None` for a deleted
    /// fork.
    pub head_repository: Option<String>,
    /// Its head branch.
    pub head_branch: String,
}

/// Why a fetch gave no facts. The text of every variant is single-line, bounded and
/// redacted, so it is safe to show and to store.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    /// The `gh` program does not exist (not installed, or not on `PATH`).
    #[error("the gh CLI was not found")]
    GhNotFound,
    /// `gh` is not signed in to github.com, or its token is no longer valid.
    #[error("gh is not authenticated for github.com: {0}")]
    Unauthenticated(String),
    /// The token is valid but not allowed to read this pull request (scope, SAML, or a
    /// private repository).
    #[error("gh is not permitted to read the pull request: {0}")]
    PermissionDenied(String),
    /// The pull request or its repository does not exist (or is hidden from the token).
    #[error("the pull request was not found: {0}")]
    NotFound(String),
    /// GitHub's rate limit was hit.
    #[error("GitHub rate limit: {0}")]
    RateLimited(String),
    /// The network failed before GitHub answered.
    #[error("network error: {0}")]
    Network(String),
    /// The deadline passed.
    #[error("the fetch did not finish in {0:?}")]
    Timeout(Duration),
    /// `gh` answered, but not with something that can be trusted: malformed JSON, an
    /// unknown state or status, a missing field, an inconsistent check, too much output.
    #[error("unusable gh output: {0}")]
    InvalidResponse(String),
    /// The pull request is not on github.com (Enterprise and lookalike hosts are refused).
    #[error("only github.com pull requests are supported: {0}")]
    InvalidHost(String),
    /// The pull request key or locator is malformed.
    #[error("invalid pull request reference: {0}")]
    InvalidReference(String),
    /// `gh` failed in a way that fits no other variant.
    #[error("gh failed: {0}")]
    Other(String),
}

/// A third-party text made safe to keep: the whole text is redacted first (so a credential
/// that crosses the limit is masked before anything is cut), then made single-line and
/// bounded.
pub(crate) fn clean_text(text: &str, max_chars: usize) -> String {
    let redacted = secret_guard::SecretRedactor::from_env().redact(text).text;
    sanitize_single_line(&redacted, max_chars)
}

impl FetchError {
    pub(crate) fn unauthenticated(detail: &str) -> Self {
        Self::Unauthenticated(clean_text(detail, PULL_REQUEST_ERROR_MAX_CHARS))
    }

    pub(crate) fn permission_denied(detail: &str) -> Self {
        Self::PermissionDenied(clean_text(detail, PULL_REQUEST_ERROR_MAX_CHARS))
    }

    pub(crate) fn not_found(detail: &str) -> Self {
        Self::NotFound(clean_text(detail, PULL_REQUEST_ERROR_MAX_CHARS))
    }

    pub(crate) fn rate_limited(detail: &str) -> Self {
        Self::RateLimited(clean_text(detail, PULL_REQUEST_ERROR_MAX_CHARS))
    }

    pub(crate) fn network(detail: &str) -> Self {
        Self::Network(clean_text(detail, PULL_REQUEST_ERROR_MAX_CHARS))
    }

    pub(crate) fn invalid_response(detail: &str) -> Self {
        Self::InvalidResponse(clean_text(detail, PULL_REQUEST_ERROR_MAX_CHARS))
    }

    pub(crate) fn other(detail: &str) -> Self {
        Self::Other(clean_text(detail, PULL_REQUEST_ERROR_MAX_CHARS))
    }

    /// The class stored with a failed fetch.
    #[must_use]
    pub fn kind(&self) -> FetchErrorKind {
        match self {
            Self::Unauthenticated(_) | Self::PermissionDenied(_) => FetchErrorKind::Unauthenticated,
            Self::NotFound(_) | Self::InvalidHost(_) | Self::InvalidReference(_) => {
                FetchErrorKind::NotFound
            }
            Self::RateLimited(_) => FetchErrorKind::RateLimited,
            Self::Network(_) => FetchErrorKind::Network,
            Self::Timeout(_) => FetchErrorKind::Timeout,
            Self::InvalidResponse(_) => FetchErrorKind::InvalidResponse,
            Self::GhNotFound | Self::Other(_) => FetchErrorKind::Other,
        }
    }

    /// The failure as [`StorageHandle::fail_pull_request_fetch`] takes it. The message is
    /// the (already bounded and redacted) text of the error.
    ///
    /// [`StorageHandle::fail_pull_request_fetch`]: storage::StorageHandle::fail_pull_request_fetch
    #[must_use]
    pub fn failure(&self) -> FetchFailure {
        FetchFailure {
            kind: self.kind(),
            message: clean_text(&self.to_string(), PULL_REQUEST_ERROR_MAX_CHARS),
        }
    }

    /// Whether trying again later can succeed (the scheduler backs off on these and stops
    /// on the others until something changes).
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::RateLimited(_) | Self::Network(_) | Self::Timeout(_) | Self::Other(_)
        )
    }
}
