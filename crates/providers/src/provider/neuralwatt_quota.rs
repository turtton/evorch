//! Read the Neuralwatt account quota (`GET {v1}/quota`) with the account API key.
//!
//! Shown windows are the active subscription's energy allowance, the daily free
//! energy allowance and the USD credit balance. `null` objects have no row. Physical
//! consumption and lifetime purchases are not allowances and never become a ratio.

use std::time::Duration;

use serde_json::Value;

use super::api_key_quota::{
    ApiKeyQuotaHttp, ApiKeyQuotaWindow, basis_points, format_usd_cents, timestamp, typed, usd_cents,
};
use super::codex::quota::QuotaError;
use crate::ProviderAuth;

const DAY_SECONDS: u64 = 86_400;

/// Endpoint overrides are user provider configuration, never model input.
pub struct NeuralwattQuotaClient {
    http: ApiKeyQuotaHttp,
}

impl NeuralwattQuotaClient {
    /// `base_url` is the v1 route.
    ///
    /// # Errors
    /// Rejects invalid base URLs and HTTP client configuration failures.
    pub fn new(base_url: &str, timeout: Duration) -> Result<Self, QuotaError> {
        Ok(Self {
            http: ApiKeyQuotaHttp::new(base_url, "/quota", timeout, "invalid Neuralwatt base URL")?,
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
                "Neuralwatt quota response too large",
                "invalid Neuralwatt quota JSON",
            )
            .await?;
        parse(&raw)
    }
}

const FIELD: &str = "invalid Neuralwatt quota field";

fn parse(raw: &Value) -> Result<Vec<ApiKeyQuotaWindow>, QuotaError> {
    let root = raw
        .as_object()
        .ok_or(QuotaError::Protocol("invalid Neuralwatt quota JSON"))?;
    if !["balance", "subscription", "daily_free_energy"]
        .iter()
        .any(|key| root.contains_key(*key))
    {
        return Err(QuotaError::Protocol("Neuralwatt quota windows unavailable"));
    }
    // Fields that are read for no row are still checked: a value of another type is not this
    // API's answer.
    typed(root, "snapshot_at", Value::is_string, FIELD)?;
    // A window is an object, or null when the account has none. Anything else is not
    // this API's answer, and must not read as "no allowance" over the last good value.
    let window = |key: &str| match root.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(window)) => Ok(Some(window)),
        Some(_) => Err(QuotaError::Protocol("invalid Neuralwatt quota window")),
    };
    let (subscription, daily, balance) = (
        window("subscription")?,
        window("daily_free_energy")?,
        window("balance")?,
    );
    let mut windows = Vec::new();
    if let Some(subscription) = subscription {
        let (start, end) = (
            typed(
                subscription,
                "current_period_start",
                Value::is_string,
                FIELD,
            )?
            .and_then(timestamp),
            typed(subscription, "current_period_end", Value::is_string, FIELD)?.and_then(timestamp),
        );
        let duration = match (start, end) {
            (Some(start), Some(end)) if end > start => u64::try_from((end - start).num_seconds())
                .ok()
                .filter(|s| *s > 0),
            _ => None,
        };
        let overage = typed(subscription, "in_overage", Value::is_boolean, FIELD)?
            .and_then(Value::as_bool)
            == Some(true);
        windows.push(energy_window(
            "subscription",
            "Subscription",
            subscription,
            end,
            duration,
            overage,
        )?);
    }
    if let Some(daily) = daily {
        windows.push(energy_window(
            "daily_free_energy",
            "Daily free",
            daily,
            typed(daily, "reset_at", Value::is_string, FIELD)?.and_then(timestamp),
            Some(DAY_SECONDS),
            false,
        )?);
    }
    let credits = match balance {
        Some(balance) => {
            typed(balance, "total_credits_usd", Value::is_number, FIELD)?;
            typed(balance, "credits_remaining_usd", Value::is_number, FIELD)?
        }
        None => None,
    };
    if let Some(cents) = credits.and_then(Value::as_f64).and_then(usd_cents) {
        windows.push(ApiKeyQuotaWindow {
            id: "balance",
            label: "Balance",
            remaining_basis_points: None,
            resets_at: None,
            duration_seconds: None,
            usage_label: Some(format!("{} remaining", format_usd_cents(cents))),
            routing_basis: false,
            balance_cents: Some(cents),
        });
    }
    Ok(windows)
}

fn energy_window(
    id: &'static str,
    label: &'static str,
    allowance: &serde_json::Map<String, Value>,
    resets_at: Option<chrono::DateTime<chrono::Utc>>,
    duration_seconds: Option<u64>,
    overage: bool,
) -> Result<ApiKeyQuotaWindow, QuotaError> {
    let number = |key: &str| {
        Ok::<_, QuotaError>(
            typed(allowance, key, Value::is_number, FIELD)?
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0),
        )
    };
    let (included, remaining, used) = (
        number("kwh_included")?,
        number("kwh_remaining")?,
        number("kwh_used")?,
    );
    // An explicit overage leaves nothing usable; a remaining amount above the
    // allowance is inconsistent and gives no ratio.
    let remaining_basis_points = if overage {
        Some(0)
    } else {
        included
            .filter(|included| *included > 0.0)
            .zip(remaining)
            .and_then(|(included, remaining)| basis_points(remaining / included))
    };
    let usage_label = if overage {
        match (used, included) {
            (Some(used), Some(included)) => Some(format!(
                "{} / {} kWh used, in overage",
                kwh(used),
                kwh(included)
            )),
            _ => Some("in overage".to_owned()),
        }
    } else {
        match (remaining, included) {
            (Some(remaining), Some(included)) => Some(format!(
                "{} / {} kWh remaining",
                kwh(remaining),
                kwh(included)
            )),
            (Some(remaining), None) => Some(format!("{} kWh remaining", kwh(remaining))),
            _ => None,
        }
    };
    Ok(ApiKeyQuotaWindow {
        id,
        label,
        remaining_basis_points,
        resets_at,
        duration_seconds,
        usage_label,
        // The usage of an energy allowance is shown only. A stop rule on a Neuralwatt profile
        // judges on the balance alone, whatever period an allowance states.
        routing_basis: false,
        balance_cents: None,
    })
}

/// Up to four decimals without trailing zeros: `20`, `0.15`, `6.0977`.
fn kwh(value: f64) -> String {
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn summary(windows: &[ApiKeyQuotaWindow]) -> Vec<(&'static str, Option<u16>, Option<String>)> {
        windows
            .iter()
            .map(|w| (w.id, w.remaining_basis_points, w.usage_label.clone()))
            .collect()
    }

    // Given: 公式例の quota / When: 解釈する / Then: 契約・日次・残高の順に固定 ID で並び、残高には率が付かない
    #[test]
    fn documented_example_maps_three_windows() {
        let windows = parse(&json!({
            "balance": {"credits_remaining_usd": 32.6774, "total_credits_usd": 52.34},
            "subscription": {
                "current_period_start": "2026-04-11T05:05:25Z",
                "current_period_end": "2026-05-11T05:05:25Z",
                "kwh_included": 20.0, "kwh_used": 13.9023, "kwh_remaining": 6.0977,
                "in_overage": false
            },
            "daily_free_energy": {
                "kwh_included": 0.15, "kwh_used": 0.0421, "kwh_remaining": 0.1079,
                "reset_at": "2026-04-17T00:00:00Z"
            }
        }))
        .expect("parse");
        assert_eq!(
            summary(&windows),
            [
                (
                    "subscription",
                    Some(3049),
                    Some("6.0977 / 20 kWh remaining".into())
                ),
                (
                    "daily_free_energy",
                    Some(7193),
                    Some("0.1079 / 0.15 kWh remaining".into())
                ),
                ("balance", None, Some("$32.68 remaining".into())),
            ]
        );
        assert_eq!(windows[0].duration_seconds, Some(30 * 86_400));
        assert_eq!(windows[1].duration_seconds, Some(86_400));
        assert_eq!(windows[2].duration_seconds, None);
        assert_eq!(windows[2].resets_at, None);
        assert_eq!(
            windows[1].resets_at.map(|t| t.timestamp_millis()),
            Some(1_776_384_000_000)
        );
    }

    // Given: 契約なし・日次なし(null) / When: 解釈する / Then: 残高だけの行になる
    #[test]
    fn null_allowances_have_no_row() {
        let windows = parse(&json!({
            "balance": {"credits_remaining_usd": 1.0},
            "subscription": null, "daily_free_energy": null
        }))
        .expect("parse");
        assert_eq!(summary(&windows).len(), 1);
        assert_eq!(windows[0].id, "balance");
    }

    // Given: 分母ゼロ・欠損・超過・矛盾 / When: 解釈する / Then: 率を捏造せず、使い切りだけが Some(0)
    #[test]
    fn unusable_denominators_never_invent_a_ratio() {
        let windows = parse(&json!({
            "subscription": {"kwh_included": 0, "kwh_remaining": 0, "kwh_used": 3.0, "in_overage": false},
            "daily_free_energy": {"kwh_included": 0.15, "kwh_remaining": 0.0}
        }))
        .expect("parse");
        assert_eq!(windows[0].remaining_basis_points, None);
        assert_eq!(windows[1].remaining_basis_points, Some(0));

        let overage = parse(&json!({
            "subscription": {"kwh_included": 20.0, "kwh_used": 25.0, "kwh_remaining": 0.0, "in_overage": true}
        }))
        .expect("parse");
        assert_eq!(
            summary(&overage),
            [(
                "subscription",
                Some(0),
                Some("25 / 20 kWh used, in overage".into())
            )]
        );

        let inconsistent = parse(&json!({
            "subscription": {"kwh_included": 20.0, "kwh_remaining": 25.0, "in_overage": false}
        }))
        .expect("parse");
        assert_eq!(inconsistent[0].remaining_basis_points, None);
        assert_eq!(
            inconsistent[0].usage_label.as_deref(),
            Some("25 / 20 kWh remaining")
        );
    }

    // Given: 期間の開始と終了が同じ・逆転 / When: 解釈する / Then: 期間を推測せず None (protocol の検証を通る)
    #[test]
    fn degenerate_period_has_no_duration() {
        for (start, end) in [
            ("2026-04-11T05:05:25Z", "2026-04-11T05:05:25Z"),
            ("2026-05-11T05:05:25Z", "2026-04-11T05:05:25Z"),
        ] {
            let windows = parse(&json!({"subscription": {
                "current_period_start": start, "current_period_end": end,
                "kwh_included": 1.0, "kwh_remaining": 0.5
            }}))
            .expect("parse");
            assert_eq!(windows[0].duration_seconds, None);
        }
    }

    // Given: 枠の値が null でもオブジェクトでもない応答 / When: 解釈する / Then: 「枠なし」ではなく protocol エラー
    // （前回の値を空の応答で消さない）。null と欠損は従来どおり枠なし
    #[test]
    fn a_window_of_the_wrong_type_is_a_protocol_error_but_null_and_absent_are_not() {
        for bad in [json!([]), json!("x"), json!(3), json!(true)] {
            for key in ["subscription", "daily_free_energy", "balance"] {
                let mut body = json!({"balance": null});
                body[key] = bad.clone();
                assert!(
                    matches!(parse(&body), Err(QuotaError::Protocol(_))),
                    "{key} = {bad}"
                );
            }
        }
        assert_eq!(
            parse(&json!({"subscription": null, "daily_free_energy": null, "balance": null}))
                .unwrap(),
            []
        );
        assert_eq!(parse(&json!({"balance": {}})).unwrap(), []);
        assert_eq!(parse(&json!({"subscription": {}})).unwrap().len(), 1);
    }

    // Given: 枠の既知フィールドが型違い（文字列の kwh、真偽値でない in_overage など） / When: 解釈する
    // Then: protocol エラー。null と欠損は従来どおり率なし・行なし
    #[test]
    fn a_known_field_of_the_wrong_type_is_a_protocol_error_but_null_and_absent_are_not() {
        let good = json!({"kwh_included": 20, "kwh_remaining": 5, "kwh_used": 15,
            "in_overage": false, "current_period_start": "2026-11-01T00:00:00Z",
            "current_period_end": "2026-12-01T00:00:00Z", "reset_at": "2026-12-01T00:00:00Z"});
        for key in ["subscription", "daily_free_energy"] {
            for (field, bad) in [
                ("kwh_included", json!("20")),
                ("kwh_remaining", json!("5")),
                ("kwh_used", json!([15])),
                ("in_overage", json!("false")),
                ("current_period_start", json!(1)),
                ("current_period_end", json!(true)),
                ("reset_at", json!(1)),
            ] {
                let read_by_this_window = match field {
                    "reset_at" => key == "daily_free_energy",
                    "current_period_start" | "current_period_end" | "in_overage" => {
                        key == "subscription"
                    }
                    _ => true,
                };
                if !read_by_this_window {
                    continue;
                }
                let mut window = good.clone();
                window[field] = bad.clone();
                let body = json!({ key: window });
                assert!(
                    matches!(parse(&body), Err(QuotaError::Protocol(_))),
                    "{key}.{field} = {bad}"
                );
            }
        }
        for bad in [json!("52.34"), json!(true), json!({"usd": 1})] {
            assert!(
                matches!(
                    parse(
                        &json!({"balance": {"credits_remaining_usd": 1.0, "total_credits_usd": bad}})
                    ),
                    Err(QuotaError::Protocol(_))
                ),
                "total_credits_usd = {bad}"
            );
        }
        for bad in [json!(1_795_273_200), json!(true), json!({"at": "x"})] {
            assert!(
                matches!(
                    parse(&json!({"snapshot_at": bad, "balance": {"credits_remaining_usd": 1.0}})),
                    Err(QuotaError::Protocol(_))
                ),
                "snapshot_at = {bad}"
            );
        }
        assert_eq!(
            parse(&json!({"snapshot_at": null, "balance": {"credits_remaining_usd": 1.0, "total_credits_usd": null}}))
                .unwrap()
                .len(),
            1
        );
        for bad in [json!("32.68"), json!(true), json!({"usd": 1})] {
            assert!(
                matches!(
                    parse(&json!({"balance": {"credits_remaining_usd": bad}})),
                    Err(QuotaError::Protocol(_))
                ),
                "credits_remaining_usd = {bad}"
            );
        }
        let mut nulled = good.clone();
        for field in [
            "kwh_included",
            "kwh_remaining",
            "kwh_used",
            "in_overage",
            "reset_at",
        ] {
            nulled[field] = json!(null);
        }
        assert_eq!(
            parse(&json!({"subscription": nulled, "balance": {"credits_remaining_usd": null}}))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(parse(&json!({"subscription": {}})).unwrap().len(), 1);
    }

    // Given: quota として認識できない JSON / When: 解釈する / Then: protocol エラー
    #[test]
    fn unrecognized_payload_is_a_protocol_error() {
        assert!(parse(&json!({"unrelated": true})).is_err());
        assert!(parse(&json!([1, 2])).is_err());
    }
}
