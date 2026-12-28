//! The ChatGPT plan reports refusals with its own codes. They stay structured (code, `param`,
//! request id) from the HTTP response or the stream error to the failure row, and they are
//! classified apart from an ordinary rate limit.

use std::sync::Arc;

use event_bus::{EventBus, EventKind, ProviderEvent, ProviderFailureKind};
use futures_util::{FutureExt, StreamExt};
use providers::provider::codex::CodexConfig;
use providers::{
    ProviderAuth, ProviderClient, ProviderError, SubscriptionCode, SubscriptionFailure,
    SubscriptionSource,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../support/codex.rs"]
mod codex_support;
#[allow(dead_code)]
#[path = "../support/codex_contract.rs"]
mod contract_support;

use codex_support::{client, request};
use contract_support::seeded_store;

const USAGE_LIMIT: &str = "subscription_sharing_usage_limit_exceeded";

async fn mount_error(server: &MockServer, response: ResponseTemplate) {
    codex_support::mount_empty_catalog(server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(response)
        .mount(server)
        .await;
}

fn plan_error(code: &str) -> serde_json::Value {
    json!({"error": {"code": code, "message": "raw message that is never shown", "param": "tools[0].strict"}})
}

fn subscription(error: &ProviderError) -> &SubscriptionFailure {
    match error {
        ProviderError::Subscription(failure) => failure,
        other => panic!("not a plan refusal: {other:?}"),
    }
}

// Given: HTTP 429 with the usage-limit code / When: send / Then: a structured plan refusal (not RateLimited) with param, request id and Retry-After
#[tokio::test]
async fn http_usage_limit_is_a_structured_subscription_failure() {
    let server = MockServer::start().await;
    mount_error(
        &server,
        ResponseTemplate::new(429)
            .insert_header("x-request-id", "req_429")
            .insert_header("retry-after", "7")
            .set_body_json(plan_error(USAGE_LIMIT)),
    )
    .await;

    let error = client(&server, seeded_store())
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("limit reached");

    let failure = subscription(&error);
    assert_eq!(failure.code, SubscriptionCode::UsageLimitExceeded);
    assert_eq!(failure.source, SubscriptionSource::Http(429));
    assert_eq!(failure.param.as_deref(), Some("tools[0].strict"));
    assert_eq!(failure.request_id.as_deref(), Some("req_429"));
    assert_eq!(failure.retry_after, Some(std::time::Duration::from_secs(7)));
    assert_eq!(
        error.to_string(),
        "ChatGPT plan: subscription_sharing_usage_limit_exceeded \
         (HTTP 429, param tools[0].strict, request req_429) ChatGPT plan usage limit reached."
    );
    assert_eq!(error.status(), Some(429));
    assert!(!format!("{error:?}").contains("raw message"));
}

// Given: HTTP 429 with another or no code / When: send / Then: the ordinary RateLimited
#[tokio::test]
async fn other_429_bodies_stay_rate_limited() {
    for body in [
        json!({"error": {"code": "rate_limit_exceeded"}}),
        json!({"error": {"code": "subscription_sharing_future_code"}}),
        json!({"detail": "slow down"}),
    ] {
        let server = MockServer::start().await;
        mount_error(&server, ResponseTemplate::new(429).set_body_json(body)).await;

        let error = client(&server, seeded_store())
            .send(&ProviderAuth::new(""), &request())
            .await
            .expect_err("rate limited");

        assert!(
            matches!(error, ProviderError::RateLimited { .. }),
            "{error:?}"
        );
    }
}

// Given: each of the nine codes over HTTP / When: send / Then: the code is kept
#[tokio::test]
async fn every_plan_code_is_kept_over_http() {
    for (code, status) in [
        (USAGE_LIMIT, 429),
        ("subscription_sharing_usage_unavailable", 503),
        ("subscription_sharing_user_unavailable", 503),
        ("subscription_sharing_user_not_eligible", 403),
        ("subscription_sharing_route_not_supported", 403),
        ("chatpass_v2_scope_not_authorized", 403),
        ("chatpass_v2_invalid_authorization_context", 403),
        ("subscription_sharing_invalid_user", 401),
        ("subscription_sharing_unsupported_capability", 400),
    ] {
        let server = MockServer::start().await;
        let response = ResponseTemplate::new(status).set_body_json(plan_error(code));
        mount_error(&server, response).await;

        let error = client(&server, seeded_store())
            .send(&ProviderAuth::new(""), &request())
            .await
            .expect_err("refused");

        assert_eq!(subscription(&error).code.as_str(), code, "{status}");
    }
}

// Given: the usage-limit code arriving as a stream error / When: streamed / Then: the same structured failure, source Stream
#[tokio::test]
async fn stream_errors_carry_the_plan_code() {
    for event in [
        json!({"type": "response.failed", "response": {"error": {"code": USAGE_LIMIT, "message": "raw", "param": "p", "request_id": "req_s"}}}),
        json!({"type": "error", "error": {"code": USAGE_LIMIT, "message": "raw"}, "request_id": "req_s", "param": "p"}),
    ] {
        let server = MockServer::start().await;
        codex_support::mount_empty_catalog(&server).await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(format!("data: {event}\n\n"), "text/event-stream"),
            )
            .mount(&server)
            .await;

        let error = client(&server, seeded_store())
            .stream(&ProviderAuth::new(""), &request())
            .await
            .expect("the stream opens")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .find_map(Result::err)
            .expect("the stream fails");

        let failure = subscription(&error);
        assert_eq!(failure.code, SubscriptionCode::UsageLimitExceeded);
        assert_eq!(failure.source, SubscriptionSource::Stream);
        assert_eq!(failure.param.as_deref(), Some("p"));
        assert_eq!(failure.request_id.as_deref(), Some("req_s"));
        assert_eq!(
            error.to_string(),
            "ChatGPT plan: subscription_sharing_usage_limit_exceeded \
             (in stream, param p, request req_s) ChatGPT plan usage limit reached."
        );
    }
}

// Given: a plan refusal / When: the attempt fails / Then: the failure row is a quota failure whose detail is the agreed text, without any URL
#[tokio::test]
async fn the_failed_attempt_carries_a_quota_kind_and_the_agreed_detail() {
    let server = MockServer::start().await;
    mount_error(
        &server,
        ResponseTemplate::new(429)
            .insert_header("x-request-id", "req_row")
            .set_body_json(json!({"error": {"code": USAGE_LIMIT}})),
    )
    .await;
    let bus = Arc::new(EventBus::new(16));
    let mut events = bus.subscribe();
    let client = codex_support::with_config(
        CodexConfig {
            base_url: server.uri(),
            event_bus: Some(bus),
            ..CodexConfig::default()
        },
        seeded_store(),
    )
    .unwrap();

    let _ = client.send(&ProviderAuth::new(""), &request()).await;

    let mut seen = None;
    while let Some(event) = events.recv().now_or_never() {
        if let EventKind::Provider(ProviderEvent::RequestFailed {
            failure, detail, ..
        }) = event.unwrap().kind
        {
            seen = Some((failure, detail));
        }
    }
    let (kind, detail) = seen.expect("a failed attempt");
    assert_eq!(kind, ProviderFailureKind::Quota);
    let detail = detail.unwrap();
    assert_eq!(
        detail,
        "ChatGPT plan: subscription_sharing_usage_limit_exceeded (HTTP 429, request req_row) \
         ChatGPT plan usage limit reached."
    );
    assert!(!detail.contains("http"), "no URL in the row: {detail}");
}

// Given: a 503 plan code that recovers / When: send_streaming / Then: it is retried; a 403 plan code is not
#[tokio::test]
async fn only_the_two_503_codes_are_retried() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_json(plan_error("subscription_sharing_usage_unavailable")),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_str!("../../fixtures/codex/responses_success.sse"),
            "text/event-stream",
        ))
        .mount(&server)
        .await;
    let bus = EventBus::new(16);

    client(&server, seeded_store())
        .send_streaming(&ProviderAuth::new(""), &request(), &bus)
        .await
        .expect("the 503 is retried");
    assert_eq!(codex_support::response_requests(&server).await.len(), 2);

    let server = MockServer::start().await;
    mount_error(
        &server,
        ResponseTemplate::new(403)
            .set_body_json(plan_error("subscription_sharing_user_not_eligible")),
    )
    .await;
    let error = client(&server, seeded_store())
        .send_streaming(&ProviderAuth::new(""), &request(), &bus)
        .await
        .expect_err("not retried");
    assert_eq!(subscription(&error).code, SubscriptionCode::UserNotEligible);
    assert_eq!(codex_support::response_requests(&server).await.len(), 1);
}
