//! The one place that talks HTTP to Discord (ADR 0047 §2, §3, §5; D-04, D-10).
//!
//! The transport talks to one fixed origin, never follows a redirect, bounds the time
//! and the size of every response, and sorts every outcome into a [`RestError`] kind that
//! carries no URL, header, token or response body. It keeps Discord's rate-limit state so
//! that a limited route or a global limit is not hit again before it is allowed to be,
//! and a `401` stops every later request of this credential. It never retries and never
//! waits: when to try again is the caller's decision, with the [`RestError::RateLimited`]
//! value in hand.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use reqwest::redirect::Policy;
use reqwest::{Method, StatusCode};
use tokio::time::Instant;

use super::credential::BotToken;

/// The only Discord origin production traffic goes to.
pub const API_ORIGIN: &str = "https://discord.com";
const API_PREFIX: &str = "/api/v10";
const USER_AGENT_VALUE: &str = "DiscordBot (https://github.com/turtton/evorch, 0.1)";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait honoured from a limit: a larger value is clamped, never trusted.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3_600);
/// Used when Discord limits a request without saying for how long.
const UNSPECIFIED_RETRY_AFTER: Duration = Duration::from_secs(60);
/// A rate-limit body is a few dozen bytes; anything larger is not read.
const LIMIT_BODY_BYTES: usize = 16 * 1024;
const MAX_BUCKET_LEN: usize = 128;

/// How a request ended, without anything Discord or the network said in words.
///
/// The fields are numbers and durations only, so neither `Display` nor `Debug` can carry
/// a token, a URL or a response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RestError {
    /// `401`: Discord does not accept the credential. Every later request of this
    /// transport fails the same way without being sent.
    #[error("Discord does not accept the bot credential")]
    Unauthorized,
    /// `403`: the bot may not do this. The caller stops this operation and rechecks the
    /// bot's permissions; nothing else is affected.
    #[error("Discord denied the operation")]
    Forbidden,
    /// `404`.
    #[error("Discord has no such resource")]
    NotFound,
    /// `429`, or a limit Discord announced earlier. Nothing was sent, or Discord did not
    /// act on it. Try again after `retry_after`.
    #[error("Discord rate limit: retry after {retry_after:?} (global: {global})")]
    RateLimited { retry_after: Duration, global: bool },
    /// Another `4xx`: Discord refused the request itself.
    #[error("Discord rejected the request (status {0})")]
    Rejected(u16),
    /// `5xx`.
    #[error("Discord failed to handle the request (status {0})")]
    Server(u16),
    /// A `3xx`. Redirects are never followed.
    #[error("Discord answered with a redirect, which is not followed")]
    Redirected,
    /// The response was larger than the limit of the call.
    #[error("the Discord response is larger than allowed")]
    TooLarge,
    /// A success status with a body that is not what the call expects.
    #[error("the Discord response is malformed")]
    Malformed,
    /// The request never left this machine: no connection was made.
    #[error("Discord could not be reached")]
    NotSent,
    /// The request may have reached Discord, which did not answer in time.
    #[error("Discord did not answer in time")]
    TimedOut,
    /// The request may have reached Discord and the connection broke.
    #[error("the connection to Discord broke")]
    Interrupted,
    /// The request could not be built, or the client could not be created.
    #[error("the Discord request could not be built")]
    InvalidRequest,
    /// The credential stored now is not the one this transport was made with (the entry is
    /// gone, locked or replaced). Nothing was sent, and this transport never sends again.
    #[error("the stored Discord credential is no longer the one this connection was made with")]
    CredentialLost,
    /// The caller's last authorization (Stop, expiry, a changed binding) refused the send, which
    /// was the last thing asked before the request would have left. Nothing was sent.
    #[error("the send was no longer authorized")]
    NotAuthorized,
    /// Discord answers the history of a channel the bot may not read with an empty list,
    /// so an empty answer proves nothing. This says the bot lacks `VIEW_CHANNEL` or
    /// `READ_MESSAGE_HISTORY` there, or that the permission could not be confirmed. The
    /// caller changes no stored position and reports an incomplete sync.
    #[error("the bot cannot read the channel history, or that could not be confirmed")]
    HistoryUnavailable,
}

impl RestError {
    /// Whether Discord may have acted on the request even though no success came back.
    /// For a POST this is the "outcome unknown" case; a limit, a refusal or a failed
    /// connection is not.
    pub fn may_have_been_applied(self) -> bool {
        matches!(
            self,
            Self::TimedOut | Self::Interrupted | Self::Server(_) | Self::Redirected
        )
    }
}

/// One call to Discord. The path and the query are built from validated snowflakes by the
/// adapter, never from agent text.
pub(crate) struct Call {
    /// Which rate-limit route the call belongs to (method and templated path).
    pub route: String,
    pub method: Method,
    pub path: String,
    pub query: Vec<(&'static str, String)>,
    pub body: Option<serde_json::Value>,
    pub max_response: usize,
    /// A POST that Discord accepted must stay a success even when its answer cannot be
    /// read: the message exists, so reporting an error would invite a second one.
    pub success_body_optional: bool,
}

/// Says whether the credential stored now is the one a transport was made with. It reads the
/// keyring afresh on every call and keeps nothing: no value, no earlier answer.
#[async_trait::async_trait]
pub trait CredentialGuard: Send + Sync + 'static {
    async fn holds(&self) -> bool;
}

pub(crate) struct DiscordRest {
    client: reqwest::Client,
    base: String,
    token: BotToken,
    limits: Mutex<RateLimits>,
    unauthorized: AtomicBool,
    /// The production transport cannot be made without a guard. Once a check fails the
    /// transport stays failed: a later success (the entry came back) revives nothing, a new
    /// connection verifies the bot and the channel again.
    guard: Option<std::sync::Arc<dyn CredentialGuard>>,
    credential_lost: AtomicBool,
}

impl fmt::Debug for DiscordRest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DiscordRest")
            .finish_non_exhaustive()
    }
}

impl DiscordRest {
    /// The production transport: HTTPS to [`API_ORIGIN`] only.
    pub(crate) fn new(
        token: BotToken,
        guard: std::sync::Arc<dyn CredentialGuard>,
    ) -> Result<Self, RestError> {
        let client = base_builder()
            .https_only(true)
            .build()
            .map_err(|_| RestError::InvalidRequest)?;
        Ok(Self::with_client(client, API_ORIGIN, token, Some(guard)))
    }

    /// A transport for a mock Discord on the loopback interface. Only test builds have
    /// this, and it refuses any other address: no setting, environment variable or
    /// command line reaches it, and it cannot point at a real host.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn for_loopback_mock(
        origin: &str,
        token: BotToken,
        timeout: Duration,
        guard: Option<std::sync::Arc<dyn CredentialGuard>>,
    ) -> Result<Self, RestError> {
        let is_loopback = origin
            .strip_prefix("http://127.0.0.1:")
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
        if !is_loopback {
            return Err(RestError::InvalidRequest);
        }
        let client = base_builder()
            .no_proxy()
            .timeout(timeout)
            .build()
            .map_err(|_| RestError::InvalidRequest)?;
        Ok(Self::with_client(client, origin, token, guard))
    }

    fn with_client(
        client: reqwest::Client,
        origin: &str,
        token: BotToken,
        guard: Option<std::sync::Arc<dyn CredentialGuard>>,
    ) -> Self {
        Self {
            client,
            base: format!("{origin}{API_PREFIX}"),
            token,
            limits: Mutex::new(RateLimits::default()),
            unauthorized: AtomicBool::new(false),
            guard,
            credential_lost: AtomicBool::new(false),
        }
    }

    pub(crate) fn token(&self) -> &BotToken {
        &self.token
    }

    /// Send one call and return the body of a success.
    pub(crate) async fn execute(&self, call: Call) -> Result<Vec<u8>, RestError> {
        self.execute_gated(call, None).await
    }

    /// [`Self::execute`] that also asks `gate` once more, synchronously, right before the
    /// request leaves and after every wait this call makes (the keyring check included): a
    /// `false` sends nothing. A caller that must not send after a Stop or a lapse puts its
    /// last authorization here.
    pub(crate) async fn execute_gated(
        &self,
        call: Call,
        gate: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<Vec<u8>, RestError> {
        if self.unauthorized.load(Ordering::Acquire) {
            return Err(RestError::Unauthorized);
        }
        // The credential of this very request: read from the keyring now and compared with the
        // one this transport was made with. Every request passes here, the first call of
        // `verify` and an approved reply included; nothing is cached.
        if self.credential_lost.load(Ordering::Acquire) {
            return Err(RestError::CredentialLost);
        }
        if let Some(guard) = &self.guard
            && !guard.holds().await
        {
            self.credential_lost.store(true, Ordering::Release);
            return Err(RestError::CredentialLost);
        }
        if self.credential_lost.load(Ordering::Acquire) {
            return Err(RestError::CredentialLost);
        }
        if let Some(error) = self.limits().blocked(&call.route, Instant::now()) {
            return Err(error);
        }
        let mut authorization = HeaderValue::from_str(&format!("Bot {}", self.token.expose()))
            .map_err(|_| RestError::InvalidRequest)?;
        authorization.set_sensitive(true);
        let mut request = self
            .client
            .request(call.method.clone(), format!("{}{}", self.base, call.path))
            .header(AUTHORIZATION, authorization)
            .header(USER_AGENT, USER_AGENT_VALUE);
        if !call.query.is_empty() {
            request = request.query(&call.query);
        }
        if let Some(body) = &call.body {
            let bytes = serde_json::to_vec(body).map_err(|_| RestError::InvalidRequest)?;
            request = request.header(CONTENT_TYPE, "application/json").body(bytes);
        }
        if gate.is_some_and(|gate| !gate()) {
            return Err(RestError::NotAuthorized);
        }
        let response = request
            .send()
            .await
            .map_err(|error| classify_send_error(&error))?;
        let status = response.status();
        tracing::debug!(route = %call.route, status = status.as_u16(), "Discord REST response");
        let headers = HeaderLimits::parse(response.headers());

        if status == StatusCode::TOO_MANY_REQUESTS {
            // The body only says how long to wait; whatever else it holds is dropped.
            let body = read_limited(response, LIMIT_BODY_BYTES)
                .await
                .unwrap_or_default();
            let observed = headers.limited(&body);
            return Err(self
                .limits()
                .observe(&call.route, Instant::now(), &observed));
        }
        self.limits()
            .observe_success(&call.route, Instant::now(), &headers);
        match status.as_u16() {
            200..=299 => match read_limited(response, call.max_response).await {
                Ok(body) => Ok(body),
                Err(_) if call.success_body_optional => Ok(Vec::new()),
                Err(error) => Err(error),
            },
            300..=399 => Err(RestError::Redirected),
            401 => {
                self.unauthorized.store(true, Ordering::Release);
                Err(RestError::Unauthorized)
            }
            403 => Err(RestError::Forbidden),
            404 => Err(RestError::NotFound),
            code @ 400..=499 => Err(RestError::Rejected(code)),
            code @ 500..=599 => Err(RestError::Server(code)),
            _ => Err(RestError::Malformed),
        }
    }

    fn limits(&self) -> std::sync::MutexGuard<'_, RateLimits> {
        self.limits
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

fn base_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(Policy::none())
        // reqwest re-sends a request that the protocol says was not processed. One POST
        // must stay one request on the wire (D-03), so nothing is retried implicitly.
        .retry(reqwest::retry::never())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
}

fn classify_send_error(error: &reqwest::Error) -> RestError {
    if error.is_builder() {
        RestError::InvalidRequest
    } else if error.is_connect() {
        RestError::NotSent
    } else if error.is_timeout() {
        RestError::TimedOut
    } else {
        RestError::Interrupted
    }
}

/// Read at most `max` bytes. The declared length is checked first, and the bytes actually
/// received are counted either way.
async fn read_limited(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>, RestError> {
    if response
        .content_length()
        .is_some_and(|length| length > max as u64)
    {
        return Err(RestError::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > max {
                    return Err(RestError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(error) if error.is_timeout() => return Err(RestError::TimedOut),
            Err(_) => return Err(RestError::Interrupted),
        }
    }
}

/// What the rate-limit headers of one response say.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct HeaderLimits {
    remaining: Option<u64>,
    reset_after: Option<Duration>,
    bucket: Option<String>,
    global: bool,
    retry_after: Option<Duration>,
}

/// What a `429` says once its body is read too.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LimitedResponse {
    bucket: Option<String>,
    global: bool,
    retry_after: Duration,
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn seconds(text: &str) -> Option<Duration> {
    let value: f64 = text.parse().ok()?;
    seconds_f64(value)
}

fn seconds_f64(value: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(value)
        .ok()
        .map(|wait| wait.min(MAX_RETRY_AFTER))
}

impl HeaderLimits {
    pub(crate) fn parse(headers: &HeaderMap) -> Self {
        Self {
            remaining: header_text(headers, "x-ratelimit-remaining").and_then(|v| v.parse().ok()),
            reset_after: header_text(headers, "x-ratelimit-reset-after").and_then(seconds),
            bucket: header_text(headers, "x-ratelimit-bucket")
                .filter(|bucket| {
                    !bucket.is_empty()
                        && bucket.len() <= MAX_BUCKET_LEN
                        && bucket.bytes().all(|byte| byte.is_ascii_graphic())
                })
                .map(str::to_owned),
            global: header_text(headers, "x-ratelimit-global") == Some("true")
                || header_text(headers, "x-ratelimit-scope") == Some("global"),
            retry_after: header_text(headers, "retry-after").and_then(seconds),
        }
    }

    /// Combine with the body of a `429`. The body's numbers win over the headers'; with
    /// neither, the wait is [`UNSPECIFIED_RETRY_AFTER`].
    fn limited(&self, body: &[u8]) -> LimitedResponse {
        let parsed: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let from_body = parsed
            .get("retry_after")
            .and_then(serde_json::Value::as_f64)
            .and_then(seconds_f64);
        let global = self.global
            || parsed
                .get("global")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
        LimitedResponse {
            bucket: self.bucket.clone(),
            global,
            retry_after: from_body
                .or(self.retry_after)
                .or(self.reset_after)
                .unwrap_or(UNSPECIFIED_RETRY_AFTER),
        }
    }
}

/// Discord's announced limits: a global one, and one per route and per bucket. Time is
/// passed in, so the rules are checked without a clock.
#[derive(Debug, Default)]
pub(crate) struct RateLimits {
    global_until: Option<Instant>,
    until: HashMap<String, Instant>,
    bucket_of_route: HashMap<String, String>,
}

impl RateLimits {
    fn route_key(route: &str) -> String {
        format!("route:{route}")
    }

    fn bucket_key(bucket: &str) -> String {
        format!("bucket:{bucket}")
    }

    /// The limit that forbids sending to `route` at `now`, if any. Expired entries go.
    pub(crate) fn blocked(&mut self, route: &str, now: Instant) -> Option<RestError> {
        self.until.retain(|_, until| *until > now);
        if self.global_until.is_some_and(|until| until <= now) {
            self.global_until = None;
        }
        if let Some(until) = self.global_until {
            return Some(RestError::RateLimited {
                retry_after: until - now,
                global: true,
            });
        }
        let route_until = self.until.get(&Self::route_key(route)).copied();
        let bucket_until = self
            .bucket_of_route
            .get(route)
            .and_then(|bucket| self.until.get(&Self::bucket_key(bucket)))
            .copied();
        route_until
            .into_iter()
            .chain(bucket_until)
            .max()
            .map(|until| RestError::RateLimited {
                retry_after: until - now,
                global: false,
            })
    }

    /// Record a `429` and return the error to report.
    fn observe(&mut self, route: &str, now: Instant, limited: &LimitedResponse) -> RestError {
        let until = now + limited.retry_after;
        if limited.global {
            self.global_until = Some(self.global_until.map_or(until, |old| old.max(until)));
        } else {
            self.block(route, limited.bucket.as_deref(), until);
        }
        RestError::RateLimited {
            retry_after: limited.retry_after,
            global: limited.global,
        }
    }

    /// Record the headers of a response that was not a `429`: a route whose budget is
    /// spent stays closed until Discord says it reopens.
    fn observe_success(&mut self, route: &str, now: Instant, headers: &HeaderLimits) {
        if let Some(bucket) = &headers.bucket {
            self.bucket_of_route
                .insert(route.to_owned(), bucket.clone());
        }
        if headers.remaining == Some(0)
            && let Some(reset) = headers.reset_after
        {
            self.block(route, headers.bucket.as_deref(), now + reset);
        }
    }

    fn block(&mut self, route: &str, bucket: Option<&str>, until: Instant) {
        for key in std::iter::once(Self::route_key(route)).chain(bucket.map(Self::bucket_key)) {
            let slot = self.until.entry(key).or_insert(until);
            *slot = (*slot).max(until);
        }
        if let Some(bucket) = bucket {
            self.bucket_of_route
                .insert(route.to_owned(), bucket.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn a_429_body_wins_over_headers_and_an_unspecified_limit_waits_a_minute() {
        let with_headers = HeaderLimits::parse(&headers(&[
            ("retry-after", "7"),
            ("x-ratelimit-bucket", "abc123"),
        ]));
        let limited =
            with_headers.limited(br#"{"message":"slow down","retry_after":1.5,"global":false}"#);
        assert_eq!(limited.retry_after, Duration::from_millis(1_500));
        assert!(!limited.global);
        assert_eq!(limited.bucket.as_deref(), Some("abc123"));

        assert_eq!(
            with_headers.limited(b"<html>Cloudflare</html>").retry_after,
            Duration::from_secs(7)
        );
        assert_eq!(
            HeaderLimits::default().limited(b"").retry_after,
            UNSPECIFIED_RETRY_AFTER
        );
        let global = HeaderLimits::default().limited(br#"{"retry_after":2,"global":true}"#);
        assert!(global.global);
        let by_scope = HeaderLimits::parse(&headers(&[("x-ratelimit-scope", "global")]));
        assert!(by_scope.limited(b"{}").global);
    }

    #[test]
    fn hostile_numbers_are_clamped_or_ignored_never_trusted() {
        for text in ["-1", "NaN", "inf", "1e400", "abc", ""] {
            let parsed = HeaderLimits::parse(&headers(&[("retry-after", text)]));
            let limited = parsed.limited(b"");
            assert!(limited.retry_after <= MAX_RETRY_AFTER, "{text}");
        }
        let huge = HeaderLimits::default().limited(br#"{"retry_after":99999999999}"#);
        assert_eq!(huge.retry_after, MAX_RETRY_AFTER);
        let odd_bucket = HeaderLimits::parse(&headers(&[("x-ratelimit-bucket", &"b".repeat(500))]));
        assert_eq!(odd_bucket.bucket, None);
    }

    #[test]
    fn a_limited_route_stays_closed_until_its_time_and_other_routes_are_free() {
        let now = Instant::now();
        let mut limits = RateLimits::default();
        let limited = LimitedResponse {
            bucket: Some("b1".into()),
            global: false,
            retry_after: Duration::from_secs(10),
        };
        assert_eq!(
            limits.observe("GET /channels/1/messages", now, &limited),
            RestError::RateLimited {
                retry_after: Duration::from_secs(10),
                global: false
            }
        );
        assert_eq!(
            limits.blocked("GET /channels/1/messages", now + Duration::from_secs(4)),
            Some(RestError::RateLimited {
                retry_after: Duration::from_secs(6),
                global: false
            })
        );
        // Another route that Discord put in the same bucket is closed with it.
        limits.observe_success(
            "GET /channels/1/messages/{id}",
            now,
            &HeaderLimits {
                bucket: Some("b1".into()),
                ..Default::default()
            },
        );
        assert!(
            limits
                .blocked(
                    "GET /channels/1/messages/{id}",
                    now + Duration::from_secs(1)
                )
                .is_some()
        );
        // An unrelated route is free.
        assert_eq!(limits.blocked("GET /users/@me", now), None);
        // At the announced time the route opens again, and the entry is gone.
        assert_eq!(
            limits.blocked("GET /channels/1/messages", now + Duration::from_secs(10)),
            None
        );
        assert!(limits.until.is_empty());
    }

    #[test]
    fn a_global_limit_closes_every_route_and_a_spent_budget_closes_its_route() {
        let now = Instant::now();
        let mut limits = RateLimits::default();
        limits.observe(
            "POST /channels/1/messages",
            now,
            &LimitedResponse {
                bucket: None,
                global: true,
                retry_after: Duration::from_secs(3),
            },
        );
        for route in ["GET /users/@me", "POST /channels/1/messages"] {
            assert_eq!(
                limits.blocked(route, now + Duration::from_secs(1)),
                Some(RestError::RateLimited {
                    retry_after: Duration::from_secs(2),
                    global: true
                })
            );
        }
        assert_eq!(
            limits.blocked("GET /users/@me", now + Duration::from_secs(3)),
            None
        );

        limits.observe_success(
            "GET /guilds/1/members/{id}",
            now,
            &HeaderLimits {
                remaining: Some(0),
                reset_after: Some(Duration::from_millis(900)),
                ..Default::default()
            },
        );
        assert!(limits.blocked("GET /guilds/1/members/{id}", now).is_some());
        limits.observe_success(
            "GET /users/@me",
            now,
            &HeaderLimits {
                remaining: Some(4),
                reset_after: Some(Duration::from_secs(1)),
                ..Default::default()
            },
        );
        assert_eq!(limits.blocked("GET /users/@me", now), None);
    }

    #[test]
    fn errors_name_a_kind_and_never_a_value() {
        assert!(RestError::Server(502).may_have_been_applied());
        assert!(RestError::TimedOut.may_have_been_applied());
        assert!(RestError::Interrupted.may_have_been_applied());
        for settled in [
            RestError::NotSent,
            RestError::Forbidden,
            RestError::Rejected(400),
            RestError::RateLimited {
                retry_after: Duration::ZERO,
                global: false,
            },
        ] {
            assert!(!settled.may_have_been_applied());
        }
        let transport = DiscordRest::for_loopback_mock(
            "http://127.0.0.1:1",
            BotToken::for_test("secret-token-value-1234"),
            Duration::from_secs(1),
            None,
        )
        .unwrap();
        assert!(!format!("{transport:?}").contains("secret-token-value-1234"));
    }

    #[test]
    fn the_test_transport_refuses_any_origin_but_the_loopback_mock() {
        for origin in [
            "https://discord.com",
            "http://discord.com",
            "http://127.0.0.1.evil.example:80",
            "http://127.0.0.1:",
            "http://127.0.0.1:80@evil.example",
            "http://localhost:80",
            "http://[::1]:80",
        ] {
            assert!(
                DiscordRest::for_loopback_mock(
                    origin,
                    BotToken::for_test("a.b.c"),
                    Duration::from_secs(1),
                    None
                )
                .is_err(),
                "{origin}"
            );
        }
    }
}
