//! A refusal that the ChatGPT plan (Sign in with ChatGPT) reported with one of its own codes.
//!
//! Only the code, the optional `param`, the request id and `Retry-After` are kept; the raw body
//! is never retained or shown.

use std::fmt;
use std::time::Duration;

/// Longest `param` or request id that is kept.
const MAX_FIELD_LEN: usize = 128;

/// The nine codes SIWC documents in its errors-and-recovery reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionCode {
    /// 429: the plan's usage limit is exhausted.
    UsageLimitExceeded,
    /// 503: plan usage cannot be checked right now.
    UsageUnavailable,
    /// 503: the user's plan state cannot be read right now.
    UserUnavailable,
    /// 403: the account is not eligible for plan usage.
    UserNotEligible,
    /// 403: the route is not supported by plan usage.
    RouteNotSupported,
    /// 403: the token's scope does not allow plan usage.
    ScopeNotAuthorized,
    /// 403: the authorization context is invalid.
    InvalidAuthorizationContext,
    /// 401: the user is invalid.
    InvalidUser,
    /// 400: the request uses a capability the plan does not support (see `param`).
    UnsupportedCapability,
}

impl SubscriptionCode {
    /// Every code with its wire name, the only place the names are written.
    const ALL: [(Self, &'static str); 9] = [
        (
            Self::UsageLimitExceeded,
            "subscription_sharing_usage_limit_exceeded",
        ),
        (
            Self::UsageUnavailable,
            "subscription_sharing_usage_unavailable",
        ),
        (
            Self::UserUnavailable,
            "subscription_sharing_user_unavailable",
        ),
        (
            Self::UserNotEligible,
            "subscription_sharing_user_not_eligible",
        ),
        (
            Self::RouteNotSupported,
            "subscription_sharing_route_not_supported",
        ),
        (Self::ScopeNotAuthorized, "chatpass_v2_scope_not_authorized"),
        (
            Self::InvalidAuthorizationContext,
            "chatpass_v2_invalid_authorization_context",
        ),
        (Self::InvalidUser, "subscription_sharing_invalid_user"),
        (
            Self::UnsupportedCapability,
            "subscription_sharing_unsupported_capability",
        ),
    ];

    /// The code for an exact wire name.
    #[must_use]
    pub fn from_wire(code: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find_map(|(known, name)| (*name == code).then_some(*known))
    }

    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        Self::ALL
            .iter()
            .find_map(|(known, name)| (*known == self).then_some(*name))
            .unwrap_or_default()
    }

    /// The HTTP status the reference documents for this code.
    #[must_use]
    pub fn official_status(self) -> u16 {
        match self {
            Self::UsageLimitExceeded => 429,
            Self::UsageUnavailable | Self::UserUnavailable => 503,
            Self::UserNotEligible
            | Self::RouteNotSupported
            | Self::ScopeNotAuthorized
            | Self::InvalidAuthorizationContext => 403,
            Self::InvalidUser => 401,
            Self::UnsupportedCapability => 400,
        }
    }
}

/// Where the refusal arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionSource {
    /// The HTTP response of the request, with its status.
    Http(u16),
    /// An error event inside an already open stream.
    Stream,
}

/// A plan refusal. The `Display` form is safe to show: code, status or stream, `param`, request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionFailure {
    /// Where it arrived.
    pub source: SubscriptionSource,
    /// The documented code.
    pub code: SubscriptionCode,
    /// The request field the server blames, when it names one.
    pub param: Option<String>,
    /// The request id from the response headers or the error event.
    pub request_id: Option<String>,
    /// `Retry-After`, when the response had one.
    pub retry_after: Option<Duration>,
}

impl SubscriptionFailure {
    /// A failure with `param` and `request_id` reduced to the safe alphabet and length.
    #[must_use]
    pub fn new(
        source: SubscriptionSource,
        code: SubscriptionCode,
        param: Option<&str>,
        request_id: Option<&str>,
        retry_after: Option<Duration>,
    ) -> Self {
        Self {
            source,
            code,
            param: param.and_then(sanitize),
            request_id: request_id.and_then(sanitize),
            retry_after,
        }
    }

    /// The status that decides retries and fallback: the response's own, or for a stream error
    /// the one the reference documents for the code.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self.source {
            SubscriptionSource::Http(status) => status,
            SubscriptionSource::Stream => self.code.official_status(),
        }
    }

    /// Only the two 503 codes are retried.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.code,
            SubscriptionCode::UsageUnavailable | SubscriptionCode::UserUnavailable
        )
    }
}

fn sanitize(value: &str) -> Option<String> {
    (!value.is_empty()
        && value.len() <= MAX_FIELD_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'[' | b']' | b'-')))
    .then(|| value.to_owned())
}

impl fmt::Display for SubscriptionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChatGPT plan: {} (", self.code.as_str())?;
        match self.source {
            SubscriptionSource::Http(status) => write!(f, "HTTP {status}")?,
            SubscriptionSource::Stream => f.write_str("in stream")?,
        }
        if let Some(param) = &self.param {
            write!(f, ", param {param}")?;
        }
        if let Some(request) = &self.request_id {
            write!(f, ", request {request}")?;
        }
        f.write_str(")")?;
        if self.code == SubscriptionCode::UsageLimitExceeded {
            f.write_str(" ChatGPT plan usage limit reached.")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(source: SubscriptionSource, code: SubscriptionCode) -> SubscriptionFailure {
        SubscriptionFailure::new(source, code, None, Some("req_1"), None)
    }

    // Given: the usage-limit code over HTTP and in a stream / When: displayed / Then: the agreed row text without any URL
    #[test]
    fn the_usage_limit_text_names_the_plan_and_has_no_url() {
        assert_eq!(
            failure(
                SubscriptionSource::Http(429),
                SubscriptionCode::UsageLimitExceeded
            )
            .to_string(),
            "ChatGPT plan: subscription_sharing_usage_limit_exceeded (HTTP 429, request req_1) \
             ChatGPT plan usage limit reached."
        );
        assert_eq!(
            failure(
                SubscriptionSource::Stream,
                SubscriptionCode::UsageLimitExceeded
            )
            .to_string(),
            "ChatGPT plan: subscription_sharing_usage_limit_exceeded (in stream, request req_1) \
             ChatGPT plan usage limit reached."
        );
    }

    // Given: another code with a param / When: displayed / Then: code, status, param and request, no extra sentence
    #[test]
    fn other_codes_show_code_param_and_request() {
        let failure = SubscriptionFailure::new(
            SubscriptionSource::Http(400),
            SubscriptionCode::UnsupportedCapability,
            Some("tools[0].strict"),
            Some("req_2"),
            None,
        );
        assert_eq!(
            failure.to_string(),
            "ChatGPT plan: subscription_sharing_unsupported_capability \
             (HTTP 400, param tools[0].strict, request req_2)"
        );
    }

    // Given: every code / When: round-tripped through its wire name / Then: it matches and statuses are the documented ones
    #[test]
    fn the_nine_codes_round_trip_with_their_documented_status() {
        let expected = [
            ("subscription_sharing_usage_limit_exceeded", 429),
            ("subscription_sharing_usage_unavailable", 503),
            ("subscription_sharing_user_unavailable", 503),
            ("subscription_sharing_user_not_eligible", 403),
            ("subscription_sharing_route_not_supported", 403),
            ("chatpass_v2_scope_not_authorized", 403),
            ("chatpass_v2_invalid_authorization_context", 403),
            ("subscription_sharing_invalid_user", 401),
            ("subscription_sharing_unsupported_capability", 400),
        ];
        for (name, status) in expected {
            let code = SubscriptionCode::from_wire(name).expect(name);
            assert_eq!(code.as_str(), name);
            assert_eq!(code.official_status(), status, "{name}");
        }
        assert_eq!(
            SubscriptionCode::from_wire("subscription_sharing_other"),
            None
        );
        assert_eq!(SubscriptionCode::from_wire(""), None);
    }

    // Given: param / request id outside the safe alphabet or too long / When: built / Then: dropped
    #[test]
    fn unsafe_param_and_request_ids_are_dropped() {
        let long = "a".repeat(129);
        for bad in [
            "has space",
            "semi;colon",
            "new\nline",
            "",
            long.as_str(),
            "ünï",
        ] {
            let failure = SubscriptionFailure::new(
                SubscriptionSource::Stream,
                SubscriptionCode::InvalidUser,
                Some(bad),
                Some(bad),
                None,
            );
            assert_eq!((failure.param, failure.request_id), (None, None), "{bad:?}");
        }
    }

    // Given: a stream error and an HTTP one / When: status() / Then: the stream falls back to the documented status
    #[test]
    fn status_of_a_stream_error_is_the_documented_one() {
        assert_eq!(
            failure(
                SubscriptionSource::Stream,
                SubscriptionCode::UserUnavailable
            )
            .status(),
            503
        );
        assert_eq!(
            failure(
                SubscriptionSource::Http(502),
                SubscriptionCode::UserUnavailable
            )
            .status(),
            502
        );
    }
}
