//! The usage report and the spend limit.

use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer};

use super::super::rest::FlyClient;
use super::support::*;
use crate::{EnvironmentId, SpendLimit, UsageEntry, UsageQuery, UsageReport};

/// The organization usage at `/v1/usage`, and a list of the sprites `a` and `b`.
async fn organization(usage: Value) -> (MockServer, FlyClient) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/usage"))
        .respond_with(reply(200, usage.to_string()))
        .mount(&server)
        .await;
    let list = json!({"sprites": [record("a"), record("b")], "has_more": false});
    Mock::given(method("GET"))
        .and(path("/v1/sprites"))
        .respond_with(reply(200, list.to_string()))
        .mount(&server)
        .await;
    let client = FlyClient::for_test(&server.uri());
    (server, client)
}

fn query(environment: Option<&str>) -> UsageQuery {
    UsageQuery {
        environment: environment.map(EnvironmentId::new),
        start: UNIX_EPOCH,
    }
}

fn report(names: &[&str], partial: bool) -> UsageReport {
    UsageReport {
        entries: names
            .iter()
            .map(|name| UsageEntry {
                environment: env(name),
                awake_seconds: None,
                cost_usd_micros: None,
            })
            .collect(),
        partial,
    }
}

#[tokio::test]
async fn organization_rows_are_merged_by_sprite_and_named_from_the_list() {
    let rows = json!([
        {"sprite_ref": "spr-b", "bucket": 1},
        {"sprite_ref": "spr-a", "bucket": 1},
        {"sprite_ref": "spr-b", "bucket": 2},
    ]);
    for partial in [false, true] {
        let (server, client) = organization(json!({"usage": rows, "partial": partial})).await;
        let got = client.usage(&token(), &query(None)).await;
        assert_eq!(got.ok(), Some(report(&["b", "a"], partial)));

        let received = server.received_requests().await.expect("recording");
        let usage = received
            .iter()
            .find(|request| request.url.path() == "/v1/usage")
            .expect("usage request");
        assert!(usage.url.query() == Some("start=1970-01-01T00%3A00%3A00Z&group_by=sprite"));
        assert_eq!(received.len(), 2);
    }
}

#[tokio::test]
async fn a_row_of_an_unlisted_sprite_makes_the_report_partial() {
    let rows = json!([{"sprite_ref": "spr-gone"}, {"sprite_ref": "spr-a"}]);
    let (_server, client) = organization(json!({"usage": rows, "partial": false})).await;
    let got = client.usage(&token(), &query(None)).await;
    assert_eq!(got.ok(), Some(report(&["a"], true)));
}

#[tokio::test]
async fn the_report_of_one_sprite_is_one_entry_and_keeps_partial() {
    for (rows, partial) in [
        (json!([]), false),
        (json!([{"bucket": 1}, {"bucket": 2}]), true),
    ] {
        let body = json!({"usage": rows, "partial": partial});
        let (_server, client) = answering(reply(200, body.to_string())).await;
        let got = client.usage(&token(), &query(Some("a"))).await;
        assert_eq!(got.ok(), Some(report(&["a"], partial)));
    }
}

#[tokio::test]
async fn a_start_before_the_epoch_sends_neither_request() {
    let (server, client) = organization(json!({"usage": [], "partial": false})).await;
    let early = UsageQuery {
        environment: None,
        start: UNIX_EPOCH - Duration::from_secs(1),
    };
    let got = client.usage(&token(), &early).await;
    assert_eq!(outcome(&got), "InvalidInput { what: \"usage start\" }");
    assert_eq!(request_count(&server).await, 0);
}

#[tokio::test]
async fn a_usage_answer_without_a_required_field_fails() {
    const MALFORMED: &str = "Provider { op: Usage, status: None }";
    for body in [
        json!({"usage": []}),
        json!({"partial": false}),
        json!({"usage": [], "partial": "false"}),
        json!({"usage": {}, "partial": false}),
    ] {
        for environment in [None, Some("a")] {
            let (_server, client) = organization(body.clone()).await;
            // The sprite's own report is at another path.
            let (_one, single) = answering(reply(200, body.to_string())).await;
            let client = if environment.is_some() {
                single
            } else {
                client
            };
            let got = client.usage(&token(), &query(environment)).await;
            assert_eq!(outcome(&got), MALFORMED, "{body}");
        }
    }
    for row in [json!({}), json!({"sprite_ref": 1}), json!(["spr-a"])] {
        let (_server, client) = organization(json!({"usage": [row], "partial": false})).await;
        let got = client.usage(&token(), &query(None)).await;
        assert_eq!(outcome(&got), MALFORMED, "{row}");
    }
}

#[tokio::test]
async fn a_failure_of_the_list_behind_usage_is_a_usage_error() {
    let server = MockServer::start().await;
    Mock::given(path("/v1/usage"))
        .respond_with(reply(
            200,
            json!({"usage": [], "partial": false}).to_string(),
        ))
        .mount(&server)
        .await;
    Mock::given(path("/v1/sprites"))
        .respond_with(reply(500, ""))
        .mount(&server)
        .await;
    let got = FlyClient::for_test(&server.uri())
        .usage(&token(), &query(None))
        .await;
    assert_eq!(outcome(&got), "Provider { op: Usage, status: Some(500) }");
}

#[tokio::test]
async fn the_spend_limit_is_the_amount_and_nothing_else() {
    let limit = |value: Option<Value>| async {
        let mut body = record("a");
        if let Some(value) = value {
            body["spend_limit"] = value;
        }
        let (server, client) = answering(reply(200, body.to_string())).await;
        let got = client.spend_limit(&token(), &env("a")).await;
        let received = server.received_requests().await.expect("recording");
        assert!(received.iter().all(|request| request.method == "GET"));
        got
    };
    for (value, expected) in [
        (
            Some(json!({"amount_cents": 500, "month_spend_cents": 120})),
            SpendLimit::Limit { usd_cents: 500 },
        ),
        (
            Some(json!({"amount_cents": 0})),
            SpendLimit::Limit { usd_cents: 0 },
        ),
        (None, SpendLimit::NotReported),
        (Some(json!(null)), SpendLimit::NotReported),
        (Some(json!({})), SpendLimit::NotReported),
        (Some(json!({"amount_cents": null})), SpendLimit::NotReported),
        (
            Some(json!({"month_spend_cents": 120})),
            SpendLimit::NotReported,
        ),
    ] {
        assert_eq!(limit(value).await.ok(), Some(expected));
    }
    for value in [
        json!({"amount_cents": -1}),
        json!({"amount_cents": "500"}),
        json!({"amount_cents": 5.5}),
        json!(500),
    ] {
        assert_eq!(
            outcome(&limit(Some(value)).await),
            "Provider { op: SpendLimit, status: None }"
        );
    }
}
