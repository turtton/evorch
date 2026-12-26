//! The request of each operation and what completes it.

use reqwest::Method;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer};

use super::super::rest::{API_ORIGIN, FlyClient};
use super::support::*;
use crate::{CheckpointId, EnvState, EnvironmentInfo, MachineCheck, Op, SpendLimit, UsageQuery};

#[test]
fn the_production_client_talks_to_the_fixed_origin() {
    assert_eq!(API_ORIGIN, "https://api.sprites.dev");
    let client = FlyClient::new().expect("client");
    assert_eq!(client.origin.as_str(), "https://api.sprites.dev/");
}

struct Expected {
    op: Op,
    method: Method,
    path: &'static str,
    query: &'static [(&'static str, &'static str)],
    body: Option<Value>,
}

fn requests() -> Vec<Expected> {
    let expected = |op, method, path, query, body| Expected {
        op,
        method,
        path,
        query,
        body,
    };
    vec![
        expected(
            Op::Create,
            Method::POST,
            "/v1/sprites",
            &[],
            Some(json!({
                "name": "box",
                "config": {"max_ram_gb": 32, "ephemeral_disk": false},
                "start": false,
            })),
        ),
        expected(
            Op::Fork,
            Method::POST,
            "/v1/sprites/box/fork",
            &[],
            Some(json!({"id": "v1", "new_sprite_name": "copy", "ephemeral_disk": false})),
        ),
        expected(
            Op::Checkpoint,
            Method::POST,
            "/v1/sprites/box/checkpoint",
            &[],
            Some(json!({})),
        ),
        expected(
            Op::Sleep,
            Method::POST,
            "/v1/sprites/box/stop",
            &[],
            Some(json!({"mode": "cold"})),
        ),
        expected(
            Op::Wake,
            Method::POST,
            "/v1/sprites/box/start",
            &[],
            Some(json!({})),
        ),
        expected(Op::Destroy, Method::DELETE, "/v1/sprites/box", &[], None),
        expected(
            Op::List,
            Method::GET,
            "/v1/sprites",
            &[("max_results", "500")],
            None,
        ),
        expected(
            Op::Usage,
            Method::GET,
            "/v1/usage/box",
            &[("start", "1970-01-01T00:00:00Z")],
            None,
        ),
        expected(Op::SpendLimit, Method::GET, "/v1/sprites/box", &[], None),
    ]
}

#[tokio::test]
async fn each_operation_sends_one_documented_request() {
    for expected in requests() {
        let op = expected.op;
        let (status, body) = completion(op);
        let (server, client) = answering(reply(status, body)).await;

        let result = run(&client, &token(), op).await;

        let wanted = if op == Op::Destroy {
            "NotConfirmed { op: Destroy }"
        } else {
            "Ok"
        };
        assert_eq!(outcome(&result), wanted);
        let received = server.received_requests().await.expect("recording");
        assert_eq!(received.len(), 1, "{}", op.as_str());
        let request = &received[0];
        assert!(request.method == expected.method, "{}", op.as_str());
        assert!(request.url.path() == expected.path, "{}", op.as_str());
        let query: Vec<_> = request.url.query_pairs().collect();
        assert!(
            query.len() == expected.query.len()
                && query
                    .iter()
                    .zip(expected.query)
                    .all(|((key, value), (k, v))| key == k && value == v),
            "{}",
            op.as_str()
        );
        let header = |name: &str| {
            request
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        assert!(
            header("authorization") == Some(&format!("Bearer {TOKEN}")),
            "{}",
            op.as_str()
        );
        assert!(
            header("sprites-api-version") == Some("2026-12-01"),
            "{}",
            op.as_str()
        );
        assert!(
            op != Op::List || header("accept") == Some("application/json"),
            "{}",
            op.as_str()
        );
        let sent_body = (!request.body.is_empty())
            .then(|| serde_json::from_slice::<Value>(&request.body).expect("json body"));
        assert!(sent_body == expected.body, "{}", op.as_str());

        let sent = client.sent.lock().expect("sent");
        assert_eq!(sent.len(), 1, "{}", op.as_str());
        assert!(sent[0].sensitive_authorization, "{}", op.as_str());
        assert!(sent[0].versioned, "{}", op.as_str());
        assert!(sent[0].method == expected.method && sent[0].path == expected.path);
    }
}

#[tokio::test]
async fn completed_operations_return_what_the_answer_says() {
    let info = |name: &str| EnvironmentInfo {
        id: env(name),
        state: EnvState::Asleep,
        machine: MachineCheck::Verified,
    };
    for status in [200, 201] {
        let (_server, client) = answering(reply(status, record("box").to_string())).await;
        let created = client.create(&token(), &spec("box")).await;
        assert_eq!(created.ok(), Some(info("box")), "status {status}");
    }

    let (status, body) = completion(Op::Fork);
    let (_server, client) = answering(reply(status, body)).await;
    let forked = client
        .fork(&token(), &checkpoint_ref("box", "v1"), &spec("copy"))
        .await;
    assert_eq!(forked.ok(), Some(info("copy")));

    let checkpoint = ndjson(&[
        json!({"type": "info", "data": "Creating checkpoint"}),
        json!({"type": "info", "data": "  ID: v3"}),
    ]);
    let (server, client) = answering(reply(200, checkpoint)).await;
    let id = client
        .checkpoint(&token(), &env("box"), Some("before the build"))
        .await;
    assert_eq!(id.ok(), Some(CheckpointId::new("v3")));
    let received = server.received_requests().await.expect("recording");
    assert!(received[0].body_json::<Value>().ok() == Some(json!({"comment": "before the build"})));

    let (status, body) = completion(Op::SpendLimit);
    let (_server, client) = answering(reply(status, body)).await;
    let limit = client.spend_limit(&token(), &env("box")).await;
    assert_eq!(limit.ok(), Some(SpendLimit::Limit { usd_cents: 500 }));
    let got = client.get(&token(), &env("box"), Op::SpendLimit).await;
    assert_eq!(got.ok().map(|record| record.info()), Some(info("box")));
}

#[tokio::test]
async fn both_wake_signals_complete_with_or_without_a_name() {
    for event in [
        json!({"type": "sprite_resumed", "status": "running", "name": "box"}),
        json!({"type": "vm", "status": "running", "from": "running"}),
        json!({"type": "vm", "status": "running", "name": "box"}),
    ] {
        let body = ndjson(&[json!({"type": "sprite_status"}), event]);
        let (_server, client) = answering(reply(200, body)).await;
        assert_eq!(outcome(&client.wake(&token(), &env("box")).await), "Ok");
    }
}

async fn assert_not_confirmed(op: Op, status: u16, body: String) {
    let (server, client) = answering(reply(status, body)).await;
    let result = run(&client, &token(), op).await;
    let name = format!("{op:?}");
    assert_eq!(outcome(&result), format!("NotConfirmed {{ op: {name} }}"));
    assert_eq!(request_count(&server).await, 1, "{name}");
}

#[tokio::test]
async fn an_answer_without_the_completion_signal_is_not_confirmed() {
    assert_not_confirmed(Op::Create, 201, record("other").to_string()).await;
    for event in [
        json!({"type": "fork", "sprite": record("other")}),
        json!({"type": "fork", "sprite": record("copy"), "sprite_name": "other"}),
        json!({"type": "info", "sprite": record("copy")}),
    ] {
        assert_not_confirmed(Op::Fork, 200, ndjson(&[event])).await;
    }
    for op in [Op::Fork, Op::Checkpoint, Op::Sleep, Op::Wake] {
        // No terminal line at all.
        assert_not_confirmed(op, 200, String::new()).await;
        assert_not_confirmed(op, 200, ndjson(&[json!({"type": "sprite_status"})])).await;
    }
    for event in [
        json!({"type": "sprite_stopped", "status": "warm_stopped"}),
        json!({"type": "sprite_stopped", "status": "suspended"}),
        json!({"type": "sprite_stopped"}),
        json!({"type": "sprite_stopped", "status": "stopped", "name": "other"}),
    ] {
        assert_not_confirmed(Op::Sleep, 200, ndjson(&[event])).await;
    }
    for event in [
        json!({"type": "sprite_resumed", "status": "starting"}),
        json!({"type": "vm", "status": "cold"}),
        json!({"type": "vm", "status": "running", "name": "other"}),
    ] {
        assert_not_confirmed(Op::Wake, 200, ndjson(&[event])).await;
    }
}

#[tokio::test]
async fn a_destroy_is_never_confirmed() {
    for status in [204, 200, 202] {
        assert_not_confirmed(Op::Destroy, status, String::new()).await;
    }
}

#[tokio::test]
async fn a_success_status_that_is_not_completion_is_not_ok_even_with_a_valid_body() {
    for (op, status) in [
        (Op::Create, 202),
        (Op::Fork, 206),
        (Op::Checkpoint, 202),
        (Op::Sleep, 202),
        (Op::Wake, 202),
    ] {
        let (_, body) = completion(op);
        assert_not_confirmed(op, status, body).await;
    }
    // Creating is the only operation that also completes with 201.
    let (_, body) = completion(Op::Checkpoint);
    assert_not_confirmed(Op::Checkpoint, 201, body).await;
    for op in READING {
        let (_, body) = completion(op);
        let (_server, client) = answering(reply(202, body)).await;
        assert_eq!(
            outcome(&run(&client, &token(), op).await),
            format!("Provider {{ op: {op:?}, status: Some(202) }}")
        );
    }
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(reply(202, record("box").to_string()))
        .mount(&server)
        .await;
    let client = FlyClient::for_test(&server.uri());
    let got = client.get(&token(), &env("box"), Op::SpendLimit).await;
    assert_eq!(
        outcome(&got),
        "Provider { op: SpendLimit, status: Some(202) }"
    );
    // The organization usage.
    let query = UsageQuery {
        environment: None,
        start: std::time::UNIX_EPOCH,
    };
    let report = client.usage(&token(), &query).await;
    assert_eq!(
        outcome(&report),
        "Provider { op: Usage, status: Some(202) }"
    );
}

#[tokio::test]
async fn a_checkpoint_id_is_read_only_from_the_exact_final_line() {
    for (data, id) in [("ID: v12", "v12"), (" ID: v3", "v3"), ("  ID: v3", "v3")] {
        let body = ndjson(&[json!({"type": "info", "data": data})]);
        let (_server, client) = answering(reply(200, body)).await;
        let read = client.checkpoint(&token(), &env("box"), None).await;
        assert_eq!(read.ok(), Some(CheckpointId::new(id)), "{data:?}");
    }
    for data in [
        "   ID: v3",
        "ID: v3 ",
        "Checkpoint ID: v3",
        "ID: x3",
        "ID: v",
        "ID: v12345678901",
        "ID: v1a",
    ] {
        let body = ndjson(&[json!({"type": "info", "data": data})]);
        assert_not_confirmed(Op::Checkpoint, 200, body).await;
    }
    for events in [
        vec![
            json!({"type": "info", "data": "ID: v3"}),
            json!({"type": "info", "data": "done"}),
        ],
        vec![
            json!({"type": "info", "data": "ID: v3"}),
            json!({"type": "complete"}),
        ],
        vec![json!({"type": "complete", "data": "ID: v3"})],
    ] {
        assert_not_confirmed(Op::Checkpoint, 200, ndjson(&events)).await;
    }
}

#[tokio::test]
async fn a_checkpoint_comment_is_at_most_512_bytes() {
    let (status, body) = completion(Op::Checkpoint);
    let (server, client) = answering(reply(status, body)).await;
    let fits = "c".repeat(512);
    let result = client.checkpoint(&token(), &env("box"), Some(&fits)).await;
    assert_eq!(outcome(&result), "Ok");
    let received = server.received_requests().await.expect("recording");
    assert!(received[0].body_json::<Value>().ok() == Some(json!({ "comment": fits })));

    let long = "c".repeat(513);
    let result = client.checkpoint(&token(), &env("box"), Some(&long)).await;
    assert_eq!(
        outcome(&result),
        "InvalidInput { what: \"checkpoint comment\" }"
    );
    assert_eq!(request_count(&server).await, 1);
}
