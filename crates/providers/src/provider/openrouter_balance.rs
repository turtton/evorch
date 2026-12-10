//! Read an OpenRouter balance for the quota display and a stop rule.
//!
//! With a Management key the account balance comes from the official `/credits` endpoint, and
//! only from there: the Management key is never sent to the profile's `base_url`. Without one the
//! profile's own key reads the key's remaining limit from `{base_url}/key`. A failed Management
//! read is a failure; it never falls back to the key endpoint. Only parsed amounts and classified
//! errors leave this module, and neither the key nor a response body is ever carried in an error.

use std::time::Duration;

use serde_json::Value;

use super::api_key_quota::{
    ApiKeyQuotaHttp, ApiKeyQuotaWindow, format_usd_cents, typed, usd_cents,
};
use super::codex::quota::QuotaError;
use crate::ProviderAuth;

/// Where a Management key is sent. It is fixed on purpose: no profile setting changes it.
pub const OPENROUTER_MANAGEMENT_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
/// [`OPENROUTER_MANAGEMENT_CREDITS_URL`] without its final path segment.
const MANAGEMENT_BASE_URL: &str = "https://openrouter.ai/api/v1";

const FIELD: &str = "invalid OpenRouter quota field";

/// Which amount this client reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// The account balance (`total_credits - total_usage`), read with a Management key.
    AccountBalance,
    /// The remaining limit of the key that serves inference.
    KeyLimit,
}

/// A reader of one OpenRouter amount.
pub struct OpenRouterBalanceClient {
    http: ApiKeyQuotaHttp,
    reading: Reading,
}

impl OpenRouterBalanceClient {
    /// A reader of the account balance. The destination is the official `/credits` endpoint.
    ///
    /// # Errors
    /// HTTP client configuration failures.
    pub fn account_balance(timeout: Duration) -> Result<Self, QuotaError> {
        Self::at_management(MANAGEMENT_BASE_URL, timeout)
    }

    /// A reader of the remaining limit of the inference key, at `{base_url}/key`.
    ///
    /// # Errors
    /// Rejects an invalid base URL and HTTP client configuration failures.
    pub fn key_limit(base_url: &str, timeout: Duration) -> Result<Self, QuotaError> {
        Ok(Self {
            http: ApiKeyQuotaHttp::new(base_url, "/key", timeout, "invalid OpenRouter base URL")?,
            reading: Reading::KeyLimit,
        })
    }

    /// Like [`Self::account_balance`], with the Management endpoint's base replaced. Tests only.
    ///
    /// # Errors
    /// Rejects an invalid base URL and HTTP client configuration failures.
    #[cfg(any(test, feature = "test-support"))]
    pub fn account_balance_at(base_url: &str, timeout: Duration) -> Result<Self, QuotaError> {
        Self::at_management(base_url, timeout)
    }

    fn at_management(base_url: &str, timeout: Duration) -> Result<Self, QuotaError> {
        Ok(Self {
            http: ApiKeyQuotaHttp::new(
                base_url,
                "/credits",
                timeout,
                "invalid OpenRouter Management URL",
            )?,
            reading: Reading::AccountBalance,
        })
    }

    /// The URL every request of this client goes to.
    pub fn endpoint(&self) -> &str {
        self.http.endpoint()
    }

    /// `auth` is the Management key for [`Self::account_balance`] and the inference key for
    /// [`Self::key_limit`].
    ///
    /// # Errors
    /// Returns sanitized credential, transport, status, or wire-format errors.
    pub async fn fetch_quota(
        &self,
        auth: &ProviderAuth,
    ) -> Result<Vec<ApiKeyQuotaWindow>, QuotaError> {
        let raw = self
            .http
            .get_json(
                auth,
                "OpenRouter quota response too large",
                "invalid OpenRouter quota JSON",
            )
            .await?;
        match self.reading {
            Reading::AccountBalance => parse_credits(&raw),
            Reading::KeyLimit => parse_key(&raw),
        }
    }
}

fn data(raw: &Value) -> Result<&serde_json::Map<String, Value>, QuotaError> {
    raw.as_object()
        .and_then(|root| root.get("data"))
        .and_then(Value::as_object)
        .ok_or(QuotaError::Protocol("invalid OpenRouter quota JSON"))
}

fn amount_window(
    id: &'static str,
    label: &'static str,
    cents: Option<i64>,
) -> Vec<ApiKeyQuotaWindow> {
    cents
        .map(|cents| ApiKeyQuotaWindow {
            id,
            label,
            remaining_basis_points: None,
            resets_at: None,
            duration_seconds: None,
            usage_label: Some(format!("{} remaining", format_usd_cents(cents))),
            // An amount has no usage ratio; only the balance is judged.
            routing_basis: false,
            balance_cents: Some(cents),
        })
        .into_iter()
        .collect()
}

/// `/credits`: the balance is the difference taken in `f64` and rounded to cents once. A value
/// that is missing or not finite, or a difference out of range, gives no window.
fn parse_credits(raw: &Value) -> Result<Vec<ApiKeyQuotaWindow>, QuotaError> {
    let data = data(raw)?;
    let credits = typed(data, "total_credits", Value::is_number, FIELD)?.and_then(Value::as_f64);
    let usage = typed(data, "total_usage", Value::is_number, FIELD)?.and_then(Value::as_f64);
    let cents = credits
        .zip(usage)
        .and_then(|(credits, usage)| usd_cents(credits - usage));
    Ok(amount_window("balance", "Balance", cents))
}

/// `/key`: `limit_remaining` is `null` for a key without a limit, which is no window.
fn parse_key(raw: &Value) -> Result<Vec<ApiKeyQuotaWindow>, QuotaError> {
    let data = data(raw)?;
    let remaining = typed(data, "limit_remaining", Value::is_number, FIELD)?
        .and_then(Value::as_f64)
        .and_then(usd_cents);
    Ok(amount_window("key_limit", "Key limit", remaining))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn balance(total: f64, usage: f64) -> Option<i64> {
        parse_credits(&json!({"data": {"total_credits": total, "total_usage": usage}}))
            .unwrap()
            .first()
            .and_then(|window| window.balance_cents)
    }

    // Given: balances whose difference is not exact in binary / Then: the difference is rounded
    // once, so 10.20 - 5.20 is $5.00 and 10.006 - 5.012 is $4.99 (rounding each term first would
    // make both $5.00)
    #[test]
    fn the_balance_is_rounded_once_after_the_difference() {
        assert_eq!(balance(10.20, 5.20), Some(500));
        assert_eq!(balance(10.006, 5.012), Some(499));
        assert_eq!(balance(1.0, 4.0), Some(-300));
    }

    // Given: a balance / Then: it is the "Balance" window, carries cents and is not a ratio
    #[test]
    fn the_balance_window_shows_cents_and_is_not_a_usage_ratio() {
        let windows =
            parse_credits(&json!({"data": {"total_credits": 110, "total_usage": 92.5}})).unwrap();
        assert_eq!(windows.len(), 1);
        let window = &windows[0];
        assert_eq!((window.id, window.label), ("balance", "Balance"));
        assert_eq!(window.balance_cents, Some(1750));
        assert_eq!(window.usage_label.as_deref(), Some("$17.50 remaining"));
        assert_eq!(window.remaining_basis_points, None);
        assert!(!window.routing_basis);
    }

    // Given: a missing, null or out-of-range value / Then: no window (unknown, never zero)
    #[test]
    fn a_value_that_is_not_an_amount_gives_no_balance() {
        for body in [
            json!({"data": {"total_credits": 5}}),
            json!({"data": {"total_usage": 5}}),
            json!({"data": {"total_credits": null, "total_usage": 1}}),
            json!({"data": {"total_credits": 2e9, "total_usage": 0}}),
            json!({"data": {}}),
        ] {
            assert_eq!(parse_credits(&body).unwrap(), [], "{body}");
        }
    }

    // Given: a key limit / Then: it is the "Key limit" window; null has no window
    #[test]
    fn the_key_limit_is_a_window_and_null_has_none() {
        let windows = parse_key(&json!({"data": {"limit": 10, "limit_remaining": 3.8}})).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(
            (windows[0].id, windows[0].label),
            ("key_limit", "Key limit")
        );
        assert_eq!(windows[0].balance_cents, Some(380));
        assert_eq!(windows[0].usage_label.as_deref(), Some("$3.80 remaining"));
        assert_eq!(
            parse_key(&json!({"data": {"limit": null, "limit_remaining": null}})).unwrap(),
            []
        );
        assert_eq!(parse_key(&json!({"data": {}})).unwrap(), []);
    }

    // Given: a response of another shape or a value of the wrong type / Then: protocol error
    #[test]
    fn an_unrecognised_shape_is_a_protocol_error() {
        for body in [
            json!({}),
            json!([]),
            json!({"data": 1}),
            json!({"data": []}),
        ] {
            assert!(matches!(parse_credits(&body), Err(QuotaError::Protocol(_))));
            assert!(matches!(parse_key(&body), Err(QuotaError::Protocol(_))));
        }
        for bad in [json!("3"), json!(true), json!({"usd": 1})] {
            assert!(matches!(
                parse_credits(&json!({"data": {"total_credits": bad, "total_usage": 1}})),
                Err(QuotaError::Protocol(_))
            ));
            assert!(matches!(
                parse_key(&json!({"data": {"limit_remaining": bad}})),
                Err(QuotaError::Protocol(_))
            ));
        }
    }

    // Given: the production constructors / Then: the Management key goes to the constant URL,
    // and the key reader to the profile's own `/key`
    #[test]
    fn production_destinations_are_the_constant_and_the_profile_key_route() {
        let timeout = Duration::from_secs(1);
        assert_eq!(
            OPENROUTER_MANAGEMENT_CREDITS_URL,
            format!("{MANAGEMENT_BASE_URL}/credits")
        );
        assert_eq!(
            OpenRouterBalanceClient::account_balance(timeout)
                .unwrap()
                .endpoint(),
            OPENROUTER_MANAGEMENT_CREDITS_URL
        );
        assert_eq!(
            OpenRouterBalanceClient::key_limit("https://proxy.example/or/v1/", timeout)
                .unwrap()
                .endpoint(),
            "https://proxy.example/or/v1/key"
        );
    }

    // Given: a Management destination and the inference base / Then: each key reaches only its
    // own destination, and a failed Management read does not fall back to `/key`
    #[tokio::test]
    async fn each_key_reaches_only_its_own_destination() {
        let management = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/credits"))
            .and(header("authorization", "Bearer management-fixture"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": {"total_credits": 10.20, "total_usage": 5.20}})),
            )
            .expect(1)
            .mount(&management)
            .await;
        let inference = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/key"))
            .and(header("authorization", "Bearer inference-fixture"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": {"limit_remaining": 3.8}})),
            )
            .expect(1)
            .mount(&inference)
            .await;
        let timeout = Duration::from_secs(5);

        let account = OpenRouterBalanceClient::account_balance_at(&management.uri(), timeout)
            .unwrap()
            .fetch_quota(&ProviderAuth::new("management-fixture"))
            .await
            .unwrap();
        let key = OpenRouterBalanceClient::key_limit(&inference.uri(), timeout)
            .unwrap()
            .fetch_quota(&ProviderAuth::new("inference-fixture"))
            .await
            .unwrap();

        assert_eq!(account[0].balance_cents, Some(500));
        assert_eq!(key[0].balance_cents, Some(380));
        for (server, name) in [(&management, "management"), (&inference, "inference")] {
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1, "{name}");
        }
    }

    // Given: a Management endpoint that redirects / Then: it is not followed and is an error
    // without the key or a body in it
    #[tokio::test]
    async fn a_redirect_is_not_followed_and_errors_carry_nothing() {
        let elsewhere = MockServer::start().await;
        let management = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/credits"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/credits", elsewhere.uri())),
            )
            .mount(&management)
            .await;
        let timeout = Duration::from_secs(5);

        let error = OpenRouterBalanceClient::account_balance_at(&management.uri(), timeout)
            .unwrap()
            .fetch_quota(&ProviderAuth::new("management-fixture"))
            .await
            .unwrap_err();

        assert!(matches!(error, QuotaError::HttpStatus(302)));
        assert!(!format!("{error:?}{error}").contains("management-fixture"));
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }
}
