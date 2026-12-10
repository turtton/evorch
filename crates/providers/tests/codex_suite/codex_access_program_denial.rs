//! What reaches a caller when the Codex backend refuses a Daybreak program.
//!
//! Provenance of every shape below: **source, not observed.** They come from the Codex client
//! at `rust-v0.171.0` (`codex-api/src/api_bridge.rs`, `codex-api/src/error.rs`, and the tests
//! `app-server/tests/suite/v2/cyber_access_program.rs`, `core/tests/suite/websocket_fallback.rs`);
//! `docs/dev/codex-compatibility.md` records that no real denial was captured for any version. The
//! tests show how evorch reads those shapes, not what the subscription backend sends.

#[allow(dead_code)]
#[path = "../support/codex.rs"]
mod codex_support;
#[allow(dead_code)]
#[path = "../support/codex_contract.rs"]
mod contract_support;
#[allow(dead_code)]
#[path = "../support/mod.rs"]
mod support;

use base64::Engine;
use codex_support::{client, request};
use contract_support::seeded_store;
use providers::{ProviderAuth, ProviderClient, ProviderError};
use serde_json::{Value, json};
use support::sse_response;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CODE: &str = "access_program_not_enabled";

fn header_value(code: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(json!({"error": {"code": code}}).to_string())
}

fn http(status: u16, body: &Value, headers: &[(&str, String)]) -> ResponseTemplate {
    headers.iter().fold(
        ResponseTemplate::new(status).set_body_raw(body.to_string(), "application/json"),
        |response, (name, value)| response.insert_header(*name, value.as_str()),
    )
}

async fn failure_of(response: ResponseTemplate) -> ProviderError {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/backend-api/codex/responses"))
        .respond_with(response)
        .expect(1)
        .mount(&server)
        .await;
    client(&server, seeded_store())
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("the backend refused the request")
}

fn stream_failure_event(error: Value) -> ResponseTemplate {
    let event = json!({"type": "response.failed", "response": {
        "id": "resp-denied", "status": "failed", "error": error}});
    sse_response(&format!("event: response.failed\ndata: {event}\n\n"))
}

fn stream_failure(code: &str) -> ResponseTemplate {
    let event = json!({"type": "response.failed", "response": {
        "id": "resp-denied", "status": "failed",
        "error": {"code": code, "message": "scripted refusal"}}});
    sse_response(&format!("event: response.failed\ndata: {event}\n\n"))
}

#[tokio::test]
async fn every_denial_shape_is_recognised_by_its_exact_code() {
    let message = "not enabled for this account";
    let shapes = [
        (
            "error.code in a 403 body (API-key shape, app-server test)",
            http(
                403,
                &json!({"error": {"type": "invalid_request_error", "code": CODE, "message": message}}),
                &[],
            ),
        ),
        (
            "detail.code in a 403 body (websocket_fallback test)",
            http(403, &json!({"detail": {"code": CODE}}), &[]),
        ),
        (
            "code only in the x-error-json header of a 403",
            http(
                403,
                &json!({"message": message}),
                &[("x-error-json", header_value(CODE))],
            ),
        ),
        (
            "response.failed in the stream, flattened to HTTP 400",
            stream_failure(CODE),
        ),
        (
            "detail.code wins over a different error.code",
            http(
                403,
                &json!({"detail": {"code": CODE}, "error": {"code": "account_deactivated"}}),
                &[],
            ),
        ),
    ];
    for (name, response) in shapes {
        let error = failure_of(response).await;
        assert!(error.is_access_program_not_enabled(), "{name}: {error}");
        assert!(
            !error.is_structured_output_unsupported(),
            "{name} must not read as an unsupported structured output: {error}"
        );
    }
}

#[tokio::test]
async fn a_denial_keeps_the_http_status_the_backend_gave() {
    let error = failure_of(http(403, &json!({"detail": {"code": CODE}}), &[])).await;
    assert!(
        matches!(error, ProviderError::Http { status: 403, .. }),
        "{error}"
    );
    let error = failure_of(stream_failure(CODE)).await;
    assert!(
        matches!(error, ProviderError::Http { status: 400, .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_general_forbidden_stays_an_ordinary_authentication_failure() {
    let near_misses = [
        (
            "plain text",
            ResponseTemplate::new(403).set_body_string("forbidden"),
        ),
        (
            "another code",
            http(403, &json!({"error": {"code": "account_deactivated"}}), &[]),
        ),
        (
            "the word only inside the message",
            http(
                403,
                &json!({"error": {"code": "forbidden", "message": CODE}}),
                &[],
            ),
        ),
        (
            "a longer code that merely starts with it",
            http(
                403,
                &json!({"detail": {"code": format!("{CODE}_extra")}}),
                &[],
            ),
        ),
        (
            "a body code wins over a matching header",
            http(
                403,
                &json!({"error": {"code": "account_deactivated"}}),
                &[("x-error-json", header_value(CODE))],
            ),
        ),
        (
            "an undecodable header",
            http(
                403,
                &json!({"message": "x"}),
                &[("x-error-json", "%%%not-base64%%%".into())],
            ),
        ),
        (
            "a header whose code differs",
            http(
                403,
                &json!({"message": "x"}),
                &[("x-error-json", header_value("other"))],
            ),
        ),
        (
            "the same code on a 401",
            http(401, &json!({"error": {"code": CODE}}), &[]),
        ),
        (
            "detail.code wins over a matching error.code (the code read first decides)",
            http(
                403,
                &json!({"detail": {"code": "account_deactivated"}, "error": {"code": CODE}}),
                &[],
            ),
        ),
        (
            "detail.code wins over a matching top-level code",
            http(
                403,
                &json!({"detail": {"code": "account_deactivated"}, "code": CODE}),
                &[],
            ),
        ),
        (
            "a stream failure without a code whose message starts with it",
            stream_failure_event(json!({"message": format!("{CODE}: not enabled")})),
        ),
        (
            "a stream failure code that only starts with it before a colon",
            stream_failure_event(json!({"code": format!("{CODE}: extra"), "message": "m"})),
        ),
        (
            "the invalid_access_program stream refusal observed for 0.166.0",
            stream_failure("invalid_access_program"),
        ),
    ];
    for (name, response) in near_misses {
        let error = failure_of(response).await;
        assert!(!error.is_access_program_not_enabled(), "{name}: {error}");
    }
    // A general 403 reaches the caller with its own body, untouched.
    let error = failure_of(ResponseTemplate::new(403).set_body_string("forbidden")).await;
    assert!(
        matches!(&error, ProviderError::Http { status: 403, body } if body == "forbidden"),
        "{error}"
    );
}

#[tokio::test]
async fn an_exhausted_retry_is_judged_by_its_last_failure() {
    let denied = || ProviderError::Http {
        status: 403,
        body: format!("{CODE}: the requested access program is not enabled"),
    };
    let exhausted = |last| ProviderError::RetriesExhausted {
        attempts: 3,
        last: Box::new(last),
    };
    assert!(exhausted(denied()).is_access_program_not_enabled());
    assert!(
        !exhausted(ProviderError::Http {
            status: 503,
            body: "unavailable".into()
        })
        .is_access_program_not_enabled()
    );
}
