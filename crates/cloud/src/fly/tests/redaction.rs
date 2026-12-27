//! No error and no log line carries the token or anything Fly answered in words.

use std::fmt::Write;

use serde_json::{Value, json};
use wiremock::matchers::header;
use wiremock::{Mock, MockServer};

use super::super::rest::FlyClient;
use super::support::*;
use crate::token::Token;
use crate::{CloudError, Op};

const BODY_SECRET: &str = "bodysecret-Zq7Jx";
const TOKEN_SECRET: &str = "tokensecret-Kp2Vw";

/// Every character as a JSON `\u00XX` escape.
fn escaped(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "\\u{byte:04x}");
        out
    })
}

fn hex(text: &str) -> String {
    text.bytes().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn leaks(text: &str) -> bool {
    [BODY_SECRET, TOKEN_SECRET].iter().any(|secret| {
        text.contains(secret) || text.contains(&escaped(secret)) || text.contains(&hex(secret))
    })
}

/// Answers that put the secret where a careless diagnostic would pick it up, with the
/// operations that read them.
fn answers() -> Vec<(u16, String, Vec<Op>)> {
    let s = BODY_SECRET;
    let every: Vec<Op> = all_ops().collect();
    let mut answers = Vec::new();
    let error_body = json!({"error": {
        "code": s, "message": s, "details": {"detail": s}, "request_id": s
    }});
    let message_error = json!({"error": s, "code": s, "message": s, "retryable": true});
    for status in [400, 404, 409, 429, 500] {
        answers.push((status, error_body.to_string(), every.clone()));
        answers.push((status, message_error.to_string(), every.clone()));
    }
    let streams = vec![Op::Fork, Op::Checkpoint, Op::Sleep, Op::Wake];
    for event in [
        json!({"type": "error", "error": s, "message": s}),
        json!({"type": "error", "code": s, "error": s}),
        json!({"type": "info", "data": s}),
    ] {
        answers.push((200, ndjson(&[event]), streams.clone()));
    }
    // Bodies that make deserialization fail on a value holding the secret.
    let record: Value = json!({"name": "box", "spend_limit": {"amount_cents": s}});
    answers.push((200, record.to_string(), vec![Op::SpendLimit]));
    answers.push((
        200,
        json!({"name": "box", "ref": s, "spend_limit": s}).to_string(),
        vec![Op::SpendLimit],
    ));
    answers.push((201, json!({"name": s}).to_string(), vec![Op::Create]));
    answers.push((201, json!({"name": {(s): s}}).to_string(), vec![Op::Create]));
    answers.push((
        200,
        json!({"sprites": s, "has_more": s}).to_string(),
        vec![Op::List],
    ));
    answers.push((
        200,
        json!({"sprites": [], "has_more": false, "next_continuation_token": s}).to_string(),
        vec![Op::List],
    ));
    answers.push((
        200,
        json!({"usage": s, "partial": s}).to_string(),
        vec![Op::Usage],
    ));
    answers.push((200, ndjson(&[json!({"type": {(s): s}})]), streams.clone()));
    answers.push((200, format!("{s}\n"), every));
    // The same bodies with the secret written as escapes.
    let plain = answers.clone();
    answers.extend(
        plain
            .into_iter()
            .map(|(status, body, ops)| (status, body.replace(s, &escaped(s)), ops)),
    );
    answers
}

#[tokio::test]
async fn neither_errors_nor_logs_carry_the_token_or_answer_text() {
    capture_logs();
    log::trace!(target: "reqwest", "canary-log-reqwest");
    log::trace!(target: "hyper::proto", "canary-log-hyper");
    tracing::trace!("canary-tracing");

    let token = Token::parse(TOKEN_SECRET).expect("token");
    let mut errors: Vec<CloudError> = Vec::new();
    for (status, body, ops) in answers() {
        let server = MockServer::start().await;
        // Positive control: the token does reach the fake.
        Mock::given(header("authorization", format!("Bearer {TOKEN_SECRET}")))
            .respond_with(reply(status, body))
            .mount(&server)
            .await;
        let client = FlyClient::for_test(&server.uri());
        for op in &ops {
            if let Err(error) = run(&client, &token, *op).await {
                errors.push(error);
            }
        }
        let received = server.received_requests().await.expect("recording");
        assert_eq!(received.len(), ops.len());
        assert!(received.iter().all(|request| {
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                == Some(&format!("Bearer {TOKEN_SECRET}"))
        }));
    }
    // A broken transfer, whose lower error names what failed.
    let fault = Fault::chunked(200, &[BODY_SECRET.as_bytes()], End::Cut);
    let injector = Injector::start(fault).await;
    let client = FlyClient::for_test(&injector.origin);
    for op in all_ops() {
        if let Err(error) = run(&client, &token, op).await {
            errors.push(error);
        }
    }

    assert!(errors.len() > 100);
    for error in &errors {
        assert!(std::error::Error::source(error).is_none());
        for text in [
            error.to_string(),
            format!("{error:?}"),
            format!("{error:#?}"),
        ] {
            assert!(!leaks(&text), "{}", error.kind().as_str());
        }
    }
    let logs = captured_logs();
    for canary in ["canary-log-reqwest", "canary-log-hyper", "canary-tracing"] {
        assert!(logs.contains(canary), "{canary}");
    }
    assert!(logs.contains("fly answered"));
    assert!(!leaks(&logs));
}

#[tokio::test]
async fn an_allowed_code_written_as_escapes_is_still_recognised() {
    let body = r#"{"error":{"code":"\u0061lready_exists"}}"#;
    let (_server, client) = answering(reply(409, body)).await;
    let result = client.create(&token(), &spec("box")).await;
    assert_eq!(outcome(&result), "AlreadyExists { op: Create }");
}
