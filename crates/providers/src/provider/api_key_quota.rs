//! Shared plumbing for quota endpoints that are read with the profile's API key.
//!
//! Only parsed numbers, timestamps and classified errors leave this module; no
//! response body or credential is ever carried in an error.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::codex::quota::QuotaError;
use crate::ProviderAuth;

const MAX_BODY_BYTES: usize = 1024 * 1024;

/// One reported allowance, already mapped to evorch's fixed window vocabulary.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiKeyQuotaWindow {
    /// Stable window ID.
    pub id: &'static str,
    /// Fixed short label.
    pub label: &'static str,
    /// Remaining share, 10000 meaning unused. `None` is unknown, never zero.
    pub remaining_basis_points: Option<u16>,
    /// When the allowance renews.
    pub resets_at: Option<DateTime<Utc>>,
    /// Length of the allowance period, when the provider states it.
    pub duration_seconds: Option<u64>,
    /// Formatted absolute amount, numbers and fixed units only.
    pub usage_label: Option<String>,
    /// Whether the period and scope of this window are fixed by the response's structure, so a
    /// stop rule may judge on its usage. A shown window may still be left out.
    pub routing_basis: bool,
    /// The balance in whole cents, for a window that is an amount (see [`usd_cents`]).
    pub balance_cents: Option<i64>,
}

/// Whole cents of a USD amount, rounded half away from zero. A value that is not finite, or
/// whose magnitude is above one billion dollars, is not an amount: `None`.
pub fn usd_cents(value: f64) -> Option<i64> {
    (value.is_finite() && value.abs() <= 1e9).then(|| (value * 100.0).round() as i64)
}

/// `$3.20` or `-$1.20`, in integer arithmetic only.
pub fn format_usd_cents(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let magnitude = cents.unsigned_abs();
    format!("{sign}${}.{:02}", magnitude / 100, magnitude % 100)
}

pub(super) struct ApiKeyQuotaHttp {
    endpoint: String,
    http: reqwest::Client,
}

impl ApiKeyQuotaHttp {
    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// `path` is appended to the base URL's path, which keeps any proxy prefix.
    pub(super) fn new(
        base_url: &str,
        path: &str,
        timeout: Duration,
        invalid_base: &'static str,
    ) -> Result<Self, QuotaError> {
        let mut url =
            reqwest::Url::parse(base_url).map_err(|_| QuotaError::Protocol(invalid_base))?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(QuotaError::Protocol(invalid_base));
        }
        url.set_path(&format!("{}{path}", url.path().trim_end_matches('/')));
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .user_agent(concat!("evorch/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| QuotaError::HttpTransport)?;
        Ok(Self {
            endpoint: url.into(),
            http,
        })
    }

    pub(super) async fn get_json(
        &self,
        auth: &ProviderAuth,
        too_large: &'static str,
        invalid_json: &'static str,
    ) -> Result<Value, QuotaError> {
        if auth.api_key.trim().is_empty() {
            return Err(QuotaError::Credentials);
        }
        let mut response = self
            .http
            .get(&self.endpoint)
            .bearer_auth(&auth.api_key)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(QuotaError::HttpStatus(status));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            if bytes.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
                return Err(QuotaError::Protocol(too_large));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| QuotaError::Protocol(invalid_json))
    }
}

fn transport_error(error: reqwest::Error) -> QuotaError {
    if error.is_timeout() {
        QuotaError::Timeout
    } else {
        QuotaError::HttpTransport
    }
}

/// A remaining share in `[0, 1]` as basis points. Anything else is unknown.
pub(super) fn basis_points(fraction: f64) -> Option<u16> {
    (fraction.is_finite() && (0.0..=1.0).contains(&fraction))
        .then(|| (fraction * 10_000.0).round() as u16)
}

/// A known field of a quota object: absent or `null` is `None`; a value of another JSON
/// type than the one `is_type` accepts is not this API's answer, so it is a protocol error
/// rather than a silently missing value.
pub(super) fn typed<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
    is_type: fn(&Value) -> bool,
    error: &'static str,
) -> Result<Option<&'a Value>, QuotaError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) if is_type(value) => Ok(Some(value)),
        Some(_) => Err(QuotaError::Protocol(error)),
    }
}

pub(super) fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

#[cfg(test)]
mod money_tests {
    use super::{format_usd_cents, usd_cents};

    // Given: amounts on and around a cent / Then: they round half away from zero, once
    #[test]
    fn dollars_become_whole_cents_rounded_half_away_from_zero() {
        for (dollars, cents) in [
            (3.2, 320),
            (0.005, 1),
            (-0.005, -1),
            (0.004, 0),
            (-1.2, -120),
            (4.994, 499),
            (4.999_999, 500),
            (1e9, 100_000_000_000),
        ] {
            assert_eq!(usd_cents(dollars), Some(cents), "{dollars}");
        }
    }

    // Given: values that are not an amount / Then: there is no cents value
    #[test]
    fn a_value_that_is_not_an_amount_has_no_cents() {
        for dollars in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e9 + 1.0,
            -1e9 - 1.0,
        ] {
            assert_eq!(usd_cents(dollars), None, "{dollars}");
        }
    }

    #[test]
    fn cents_are_shown_in_integer_arithmetic() {
        assert_eq!(format_usd_cents(320), "$3.20");
        assert_eq!(format_usd_cents(-120), "-$1.20");
        assert_eq!(format_usd_cents(5), "$0.05");
        assert_eq!(format_usd_cents(0), "$0.00");
    }
}
