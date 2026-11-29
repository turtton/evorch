//! OpenCode Go and Neuralwatt quota clients against loopback fixtures: the endpoint
//! and credential on the wire, and every way a response can be unusable.

use std::time::Duration;

use providers::ProviderAuth;
use providers::provider::codex::quota::QuotaError;
use providers::provider::neuralwatt_quota::NeuralwattQuotaClient;
use providers::provider::opencode_go_quota::OpenCodeGoQuotaClient;
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "fixture-quota-key";

async fn serve(route: &str, response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("Authorization", "Bearer fixture-quota-key"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

fn go_client(server: &MockServer) -> OpenCodeGoQuotaClient {
    OpenCodeGoQuotaClient::new(
        &format!("{}/inference/go/", server.uri()),
        Duration::from_secs(2),
    )
    .unwrap()
}

fn nw_client(server: &MockServer) -> NeuralwattQuotaClient {
    NeuralwattQuotaClient::new(&format!("{}/v1", server.uri()), Duration::from_secs(2)).unwrap()
}

fn go_example() -> serde_json::Value {
    json!({"usage": {
        "rolling": {"status": "ok", "percent": 30, "resetsAt": "2026-11-21T15:00:00.000Z"},
        "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-11-23T00:00:00.000Z"},
        "monthly": {"status": "ok", "percent": 50, "resetsAt": "2026-12-01T00:00:00.000Z"}
    }})
}

fn nw_example() -> serde_json::Value {
    json!({
        "snapshot_at": "2026-04-16T18:30:00Z",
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
    })
}

#[tokio::test]
async fn opencode_go_usage_is_read_from_the_gateway_route_with_the_key() {
    let server = serve(
        "/inference/go/v1/usage",
        ResponseTemplate::new(200).set_body_json(go_example()),
    )
    .await;

    let windows = go_client(&server)
        .fetch_quota(&ProviderAuth::new(KEY))
        .await
        .unwrap();

    assert_eq!(
        windows
            .iter()
            .map(|w| (w.id, w.label, w.remaining_basis_points, w.duration_seconds))
            .collect::<Vec<_>>(),
        [
            ("rolling", "5h", Some(7000), Some(18_000)),
            ("weekly", "Weekly", Some(0), Some(604_800)),
            ("monthly", "Monthly", Some(5000), None),
        ]
    );
    assert!(windows.iter().all(|w| w.resets_at.is_some()));
}

#[tokio::test]
async fn neuralwatt_quota_is_read_from_the_v1_route_with_the_key() {
    let server = serve(
        "/v1/quota",
        ResponseTemplate::new(200).set_body_json(nw_example()),
    )
    .await;

    let windows = nw_client(&server)
        .fetch_quota(&ProviderAuth::new(KEY))
        .await
        .unwrap();

    assert_eq!(
        windows
            .iter()
            .map(|w| (w.id, w.label, w.remaining_basis_points))
            .collect::<Vec<_>>(),
        [
            ("subscription", "Subscription", Some(3049)),
            ("daily_free_energy", "Daily free", Some(7193)),
            ("balance", "Balance", None),
        ]
    );
    assert_eq!(windows[2].usage_label.as_deref(), Some("$32.68 remaining"));
}

#[tokio::test]
async fn http_failures_are_reported_by_status_without_the_body() {
    for status in [401_u16, 403, 429, 500, 302] {
        let server = serve(
            "/inference/go/v1/usage",
            ResponseTemplate::new(status)
                .insert_header("location", "https://elsewhere.invalid/")
                .set_body_string("secret-upstream-body"),
        )
        .await;
        let error = go_client(&server)
            .fetch_quota(&ProviderAuth::new(KEY))
            .await
            .unwrap_err();
        assert!(
            matches!(error, QuotaError::HttpStatus(seen) if seen == status),
            "{status}: {error:?}"
        );
        assert!(!error.to_string().contains("secret"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn unusable_bodies_and_credentials_are_protocol_or_credential_errors() {
    let broken = serve(
        "/v1/quota",
        ResponseTemplate::new(200).set_body_string("{not json"),
    )
    .await;
    assert!(matches!(
        nw_client(&broken)
            .fetch_quota(&ProviderAuth::new(KEY))
            .await,
        Err(QuotaError::Protocol(_))
    ));

    let unrecognized = serve(
        "/v1/quota",
        ResponseTemplate::new(200).set_body_json(json!({"hello": "world"})),
    )
    .await;
    assert!(matches!(
        nw_client(&unrecognized)
            .fetch_quota(&ProviderAuth::new(KEY))
            .await,
        Err(QuotaError::Protocol(_))
    ));

    let huge = serve(
        "/inference/go/v1/usage",
        ResponseTemplate::new(200).set_body_bytes(vec![b' '; 1024 * 1024 + 1]),
    )
    .await;
    assert!(matches!(
        go_client(&huge).fetch_quota(&ProviderAuth::new(KEY)).await,
        Err(QuotaError::Protocol(_))
    ));

    let untouched = serve(
        "/v1/quota",
        ResponseTemplate::new(200).set_body_json(nw_example()),
    )
    .await;
    assert!(matches!(
        nw_client(&untouched)
            .fetch_quota(&ProviderAuth::new("  "))
            .await,
        Err(QuotaError::Credentials)
    ));
    assert!(untouched.received_requests().await.unwrap().is_empty());
}

#[test]
fn base_urls_with_credentials_or_queries_are_rejected() {
    for base in [
        "https://user:pw@example.test/v1",
        "https://example.test/v1?token=1",
        "https://example.test/v1#frag",
        "ftp://example.test/v1",
        "not a url",
    ] {
        assert!(OpenCodeGoQuotaClient::new(base, Duration::from_secs(1)).is_err());
        assert!(NeuralwattQuotaClient::new(base, Duration::from_secs(1)).is_err());
    }
}
