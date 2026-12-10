//! Read OpenCode Go usage meters (`GET {gateway}/v1/usage`) with the Go API key.
//!
//! The response has one meter per limit: `rolling` (5 hours), `weekly` and `monthly`,
//! each with a used `percent` (0-100) and `resetsAt`. A meter whose `status` is
//! `rate-limited` is still a successful reading.

use std::time::Duration;

use serde_json::Value;

use super::api_key_quota::{ApiKeyQuotaHttp, ApiKeyQuotaWindow, basis_points, timestamp, typed};
use super::codex::quota::QuotaError;
use crate::ProviderAuth;

const METERS: [(&str, &str, Option<u64>); 3] = [
    ("rolling", "5h", Some(5 * 3600)),
    ("weekly", "Weekly", Some(7 * 24 * 3600)),
    ("monthly", "Monthly", None),
];

/// Endpoint overrides are user provider configuration, never model input.
pub struct OpenCodeGoQuotaClient {
    http: ApiKeyQuotaHttp,
}

impl OpenCodeGoQuotaClient {
    /// `base_url` is the Go gateway route.
    ///
    /// # Errors
    /// Rejects invalid base URLs and HTTP client configuration failures.
    pub fn new(base_url: &str, timeout: Duration) -> Result<Self, QuotaError> {
        Ok(Self {
            http: ApiKeyQuotaHttp::new(
                base_url,
                "/v1/usage",
                timeout,
                "invalid OpenCode Go base URL",
            )?,
        })
    }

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
                "OpenCode Go usage response too large",
                "invalid OpenCode Go usage JSON",
            )
            .await?;
        parse(&raw)
    }
}

const FIELD: &str = "invalid OpenCode Go usage field";

fn parse(raw: &Value) -> Result<Vec<ApiKeyQuotaWindow>, QuotaError> {
    let usage = raw
        .get("usage")
        .and_then(Value::as_object)
        .ok_or(QuotaError::Protocol("OpenCode Go usage unavailable"))?;
    let mut windows = Vec::new();
    for (id, label, duration_seconds) in METERS {
        let meter = match usage.get(id) {
            None | Some(Value::Null) => continue,
            Some(Value::Object(meter)) => meter,
            // Not a meter at all: not this API's answer, and not "no meter".
            Some(_) => return Err(QuotaError::Protocol("invalid OpenCode Go usage meter")),
        };
        typed(meter, "status", Value::is_string, FIELD)?;
        let used = typed(meter, "percent", Value::is_number, FIELD)?.and_then(Value::as_f64);
        let resets_at = typed(meter, "resetsAt", Value::is_string, FIELD)?.and_then(timestamp);
        windows.push(ApiKeyQuotaWindow {
            id,
            label,
            remaining_basis_points: used
                .filter(|used| used.is_finite() && (0.0..=100.0).contains(used))
                .and_then(|used| basis_points((100.0 - used) / 100.0)),
            resets_at,
            duration_seconds,
            usage_label: None,
            routing_basis: true,
            balance_cents: None,
        });
    }
    if windows.is_empty() {
        return Err(QuotaError::Protocol("OpenCode Go usage meters unavailable"));
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Given: 公式例の usage / When: 解釈する / Then: 使用率から残率を引き、期間は rolling と weekly だけに付く
    #[test]
    fn documented_example_maps_used_percent_to_remaining() {
        let windows = parse(&json!({"usage": {
            "rolling": {"status": "ok", "percent": 30, "resetsAt": "2026-11-21T15:00:00.000Z"},
            "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-11-23T00:00:00.000Z"},
            "monthly": {"status": "ok", "percent": 50, "resetsAt": "2026-12-01T00:00:00.000Z"}
        }}))
        .expect("parse");
        let view: Vec<_> = windows
            .iter()
            .map(|w| {
                (
                    w.id,
                    w.label,
                    w.remaining_basis_points,
                    w.resets_at.map(|t| t.timestamp_millis()),
                    w.duration_seconds,
                )
            })
            .collect();
        assert_eq!(
            view,
            [
                (
                    "rolling",
                    "5h",
                    Some(7000),
                    Some(1_795_273_200_000),
                    Some(18_000)
                ),
                (
                    "weekly",
                    "Weekly",
                    Some(0),
                    Some(1_795_392_000_000),
                    Some(604_800)
                ),
                (
                    "monthly",
                    "Monthly",
                    Some(5000),
                    Some(1_796_083_200_000),
                    None
                ),
            ]
        );
    }

    // Given: meter が null でもオブジェクトでもない応答 / When: 解釈する / Then: protocol エラー、null は行なし
    #[test]
    fn a_meter_of_the_wrong_type_is_a_protocol_error_but_null_is_no_row() {
        for bad in [json!([]), json!("x"), json!(3), json!(true)] {
            let body = json!({"usage": {"rolling": {"percent": 10}, "weekly": bad}});
            assert!(
                matches!(parse(&body), Err(QuotaError::Protocol(_))),
                "weekly = {bad}"
            );
        }
        let windows = parse(&json!({"usage": {"rolling": {"percent": 10}, "weekly": null}}))
            .expect("null is no meter");
        assert_eq!(windows.len(), 1);
    }

    // Given: meter の既知フィールドが型違い（文字列の percent など） / When: 解釈する / Then: protocol エラー。null と欠損は許す
    #[test]
    fn a_known_field_of_the_wrong_type_is_a_protocol_error_but_null_and_absent_are_not() {
        for (field, bad) in [
            ("percent", json!("30")),
            ("percent", json!(true)),
            ("percent", json!([30])),
            ("resetsAt", json!(1_795_273_200)),
            ("resetsAt", json!({"at": "x"})),
            ("status", json!(1)),
            ("status", json!({"state": "ok"})),
            ("status", json!(["ok"])),
        ] {
            let mut meter = json!({"percent": 30, "resetsAt": "2026-11-21T15:00:00.000Z"});
            meter[field] = bad.clone();
            assert!(
                matches!(
                    parse(&json!({"usage": {"rolling": meter}})),
                    Err(QuotaError::Protocol(_))
                ),
                "{field} = {bad}"
            );
        }
        for meter in [
            json!({"percent": null, "resetsAt": null, "status": null}),
            json!({"status": "ok"}),
        ] {
            let windows = parse(&json!({"usage": {"rolling": meter}})).expect("null and absent");
            assert_eq!(windows[0].remaining_basis_points, None);
            assert_eq!(windows[0].resets_at, None);
        }
        // A string status of any value (here "rate-limited") is read, not rejected.
        let windows =
            parse(&json!({"usage": {"rolling": {"percent": 30, "status": "rate-limited"}}}))
                .expect("string status");
        assert_eq!(windows[0].remaining_basis_points, Some(7000));
    }

    // Given: 範囲外の percent や欠落 / When: 解釈する / Then: 率を作らず None、meter 自体が無ければ行を作らない
    #[test]
    fn invalid_percent_is_unknown_and_absent_meter_has_no_row() {
        let windows = parse(&json!({"usage": {
            "rolling": {"status": "ok", "percent": 130},
            "monthly": {"status": "ok"}
        }}))
        .expect("parse");
        assert_eq!(
            windows
                .iter()
                .map(|w| (w.id, w.remaining_basis_points))
                .collect::<Vec<_>>(),
            [("rolling", None), ("monthly", None)]
        );
        assert!(parse(&json!({"usage": {}})).is_err());
        assert!(parse(&json!({})).is_err());
    }
}
