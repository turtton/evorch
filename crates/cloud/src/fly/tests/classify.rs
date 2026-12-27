//! Every row of the classification, and that nothing is sent twice.

use std::task::Poll;
use std::time::Duration;

use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::Instant;
use wiremock::MockServer;

use super::super::rest::{FlyClient, MAX_JSON, MAX_LINE, MAX_LINES, MAX_STREAM, read_events};
use super::support::*;
use crate::Op;

/// What a status gives a mutating operation and a reading one.
fn status_row(status: u16, code: Option<&str>, op: Op) -> String {
    let mutating = MUTATING.contains(&op);
    let named = |name: &str| format!("{name} {{ op: {op:?} }}");
    let provider = format!("Provider {{ op: {op:?}, status: Some({status}) }}");
    match (status, code) {
        (401 | 403, _) => named("Unauthorized"),
        (404, Some("not_found")) => named("NotFound"),
        (409, Some("already_exists" | "name_being_deleted" | "checkpoint_already_exists"))
            if mutating =>
        {
            named("AlreadyExists")
        }
        (429, _) => format!("RateLimited {{ op: {op:?}, retry_after: None }}"),
        (400..=499, _) => provider,
        _ if mutating => named("OutcomeUnknown"),
        _ => provider,
    }
}

#[tokio::test]
async fn each_refusal_status_is_classified_for_each_operation() {
    for (status, code) in [
        (302, None),
        (400, None),
        (400, Some("already_exists")),
        (401, None),
        (403, None),
        (404, None),
        (404, Some("not_found")),
        (404, Some("already_exists")),
        (409, Some("already_exists")),
        (409, Some("name_being_deleted")),
        (409, Some("checkpoint_already_exists")),
        (409, Some("not_found")),
        (409, Some("ephemeral_disk")),
        (418, None),
        (422, None),
        (429, None),
        (500, None),
        (503, Some("storage_busy")),
    ] {
        // Both documented error shapes.
        for body in [
            json!({"error": {"code": code, "message": "m"}}),
            json!({"error": "m", "code": code, "message": "m", "retryable": false}),
        ] {
            let (server, client) = answering(reply(status, body.to_string())).await;
            for (sent, op) in all_ops().enumerate() {
                let result = run(&client, &token(), op).await;
                assert_eq!(outcome(&result), status_row(status, code, op), "{status}");
                assert_eq!(request_count(&server).await, sent + 1, "{status}");
            }
        }
    }
}

#[tokio::test]
async fn retry_after_is_kept_only_as_whole_seconds_up_to_an_hour() {
    for (header, kept) in [
        (Some("7"), Some(7)),
        (Some("0"), Some(0)),
        (Some("3600"), Some(3_600)),
        (Some("3601"), None),
        (Some("+7"), None),
        (Some("Wed, 21 Oct 2026 07:28:00 GMT"), None),
        (None, None),
    ] {
        let mut answer = reply(429, "");
        if let Some(header) = header {
            answer = answer.insert_header("Retry-After", header);
        }
        let (_server, client) = answering(answer).await;
        let result = client.list(&token()).await;
        let retry_after = kept.map(Duration::from_secs);
        assert_eq!(
            outcome(&result),
            format!("RateLimited {{ op: List, retry_after: {retry_after:?} }}"),
            "{header:?}"
        );
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let target = MockServer::start().await;
    for status in [307, 308] {
        let answer = reply(status, "").insert_header("Location", target.uri().as_str());
        let (server, client) = answering(answer).await;
        for op in all_ops() {
            let result = run(&client, &token(), op).await;
            assert_eq!(outcome(&result), status_row(status, None, op));
        }
        assert_eq!(request_count(&server).await, all_ops().count());
    }
    assert_eq!(request_count(&target).await, 0);
}

#[tokio::test]
async fn a_connection_that_cannot_be_made_is_unreachable() {
    let address = {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        closed.local_addr().expect("address")
    };
    let client = FlyClient::for_test(&format!("http://{address}"));
    for op in all_ops() {
        let result = run(&client, &token(), op).await;
        assert_eq!(outcome(&result), format!("Unreachable {{ op: {op:?} }}"));
    }
}

/// The classification of an answer lost on the way.
fn lost(op: Op) -> String {
    if MUTATING.contains(&op) {
        format!("OutcomeUnknown {{ op: {op:?} }}")
    } else {
        format!("Unreachable {{ op: {op:?} }}")
    }
}

/// The classification of an accepted answer that cannot be used.
fn unusable(op: Op) -> String {
    if MUTATING.contains(&op) {
        format!("OutcomeUnknown {{ op: {op:?} }}")
    } else {
        format!("Provider {{ op: {op:?}, status: None }}")
    }
}

/// Runs `op` against `fault` and checks that exactly one request went out on one
/// connection.
async fn once(op: Op, fault: Fault) -> String {
    let mut injector = Injector::start(fault).await;
    let client = FlyClient::for_test(&injector.origin);
    let token = token();
    let (result, ()) = tokio::join!(run(&client, &token, op), injector.received());
    assert_eq!(injector.seen().await, (1, 1), "{}", op.as_str());
    outcome(&result)
}

#[tokio::test]
async fn a_transfer_broken_before_the_status_is_not_sent_again() {
    for fault in [Fault::close(), Fault::close_in_headers()] {
        for op in all_ops() {
            assert_eq!(once(op, fault.clone()).await, lost(op));
        }
    }
}

#[tokio::test]
async fn a_body_cut_short_is_not_sent_again() {
    // Destroy does not read a body: its status alone decides.
    for op in all_ops().filter(|op| *op != Op::Destroy) {
        let status = completion(op).0;
        let fault = Fault::chunked(status, &[b"{\"type\":"], End::Cut);
        assert_eq!(once(op, fault).await, lost(op));
    }
}

#[tokio::test]
async fn a_declared_length_over_the_limit_is_judged_without_the_body() {
    // A closing peer would give a reader that waits for the body a cut transfer instead.
    for hold in [false, true] {
        for op in all_ops().filter(|op| *op != Op::Destroy) {
            let fault = Fault::declaring(completion(op).0, 10 * 1024 * 1024, 1024, hold);
            assert_eq!(once(op, fault).await, unusable(op), "hold {hold}");
        }
    }
}

#[tokio::test]
async fn bytes_received_over_the_limit_are_refused() {
    let body = vec![b' '; MAX_JSON + 1];
    let fault = Fault::chunked(200, &[&body], End::Hold);
    assert_eq!(once(Op::SpendLimit, fault).await, unusable(Op::SpendLimit));

    // An oversized error body gives no code.
    let body = json!({"code": "not_found", "message": "m".repeat(64 * 1024)});
    let (_server, client) = answering(reply(404, body.to_string())).await;
    assert_eq!(
        outcome(&client.list(&token()).await),
        "Provider { op: List, status: Some(404) }"
    );
}

#[tokio::test]
async fn a_malformed_answer_is_unusable() {
    for body in [
        "",
        "not json",
        "[]",
        "[\"box\"]",
        "{}",
        "{\"name\":\"\"}",
        "{\"name\":7}",
    ] {
        for op in [Op::Create, Op::SpendLimit] {
            let (_server, client) = answering(reply(200, body)).await;
            assert_eq!(
                outcome(&run(&client, &token(), op).await),
                unusable(op),
                "{body}"
            );
        }
    }
    for body in [
        "not json\n",
        "[\"info\"]\n",
        "{\"data\":\"ID: v1\"}\n",
        "{\"type\":7}\n",
        "{\"type\":\"info\",\"data\":\"ID: v1\"}\n{\"type\":\"in",
    ] {
        for op in [Op::Fork, Op::Checkpoint, Op::Sleep, Op::Wake] {
            let (_server, client) = answering(reply(200, body)).await;
            assert_eq!(
                outcome(&run(&client, &token(), op).await),
                unusable(op),
                "{body}"
            );
        }
    }
    // A fork event without the sprite, or with a sprite without a name.
    for event in [
        json!({"type": "fork"}),
        json!({"type": "fork", "sprite": {}}),
    ] {
        let (_server, client) = answering(reply(200, ndjson(&[event]))).await;
        let result = run(&client, &token(), Op::Fork).await;
        assert_eq!(outcome(&result), unusable(Op::Fork));
    }
}

#[tokio::test]
async fn blank_lines_and_crlf_are_accepted() {
    let body = "\r\n{\"type\":\"info\",\"data\":\"ID: v1\"}\r\n\n";
    let (_server, client) = answering(reply(200, body)).await;
    assert_eq!(outcome(&run(&client, &token(), Op::Checkpoint).await), "Ok");
}

async fn read(chunks: Vec<Vec<u8>>) -> String {
    let stream = futures_util::stream::iter(chunks.into_iter().map(Ok::<_, ()>));
    // The far deadline is the total safety valve; these streams never wait.
    let deadline = Instant::now() + Duration::from_secs(3_600);
    outcome(&read_events(Op::Checkpoint, stream, deadline).await)
}

#[tokio::test]
async fn the_stream_limits_are_inclusive() {
    let unknown = unusable(Op::Checkpoint);
    let line = |length: usize| {
        let pad = length - "{\"type\":\"\"}".len();
        format!("{{\"type\":\"{}\"}}\n", "a".repeat(pad)).into_bytes()
    };
    assert_eq!(read(vec![line(MAX_LINE)]).await, "Ok");
    assert_eq!(read(vec![line(MAX_LINE + 1)]).await, unknown);

    let blank = vec![b'\n'; MAX_LINES - 1];
    assert_eq!(read(vec![blank.clone(), line(20)]).await, "Ok");
    assert_eq!(read(vec![blank, vec![b'\n'], line(20)]).await, unknown);

    // Full-length lines up to exactly the total limit, then one byte more.
    let mut chunks = vec![line(MAX_LINE - 1); MAX_STREAM / MAX_LINE];
    let used: usize = chunks.iter().map(Vec::len).sum();
    assert_eq!(used, MAX_STREAM);
    assert_eq!(read(chunks.clone()).await, "Ok");
    chunks.push(vec![b'\n']);
    assert_eq!(read(chunks).await, unknown);
}

const ERROR_LINE: &[u8] = b"{\"type\":\"error\",\"error\":\"m\"}\n";
const INFO_LINE: &[u8] = b"{\"type\":\"info\",\"data\":\"ID: v1\"}\n";

#[tokio::test]
async fn an_error_event_survives_a_later_completion_line() {
    for chunks in [&[ERROR_LINE][..], &[ERROR_LINE, INFO_LINE]] {
        let fault = Fault::chunked(200, chunks, End::Clean);
        assert_eq!(
            once(Op::Checkpoint, fault).await,
            "NotConfirmed { op: Checkpoint }"
        );
    }
}

#[tokio::test]
async fn a_cut_after_an_error_event_leaves_the_outcome_unknown() {
    let fault = Fault::chunked(200, &[ERROR_LINE], End::Cut);
    assert_eq!(once(Op::Checkpoint, fault).await, unusable(Op::Checkpoint));
}

#[tokio::test]
async fn the_safety_valve_before_the_status_ends_a_silent_request() {
    for op in [Op::Create, Op::List] {
        let mut injector = Injector::start(Fault::silent()).await;
        let client = FlyClient::for_test(&injector.origin);
        let call = tokio::spawn(async move { run(&client, &token(), op).await });
        injector.received().await;
        // The request is out and only the answer is awaited: the paused clock now runs
        // to the safety valve.
        tokio::time::pause();
        let result = call.await.expect("call");
        tokio::time::resume();
        assert_eq!(outcome(&result), lost(op));
        assert_eq!(injector.seen().await, (1, 1));
    }
}

#[tokio::test]
async fn the_safety_valve_between_lines_leaves_the_outcome_unknown() {
    let (waiting, waited) = oneshot::channel();
    let mut waiting = Some(waiting);
    let mut first = Some(INFO_LINE);
    let stream = futures_util::stream::poll_fn(move |_| match first.take() {
        Some(line) => Poll::Ready(Some(Ok::<_, ()>(line))),
        None => {
            if let Some(waiting) = waiting.take() {
                let _ = waiting.send(());
            }
            Poll::Pending
        }
    });
    // Far beyond the line limit, so the wait for the second line is what ends the read.
    let deadline = Instant::now() + Duration::from_secs(24 * 3_600);
    let read = tokio::spawn(read_events(Op::Checkpoint, stream, deadline));
    waited.await.expect("the reader waits for the second line");
    tokio::time::pause();
    let result = read.await.expect("read");
    assert_eq!(outcome(&result), unusable(Op::Checkpoint));
}
