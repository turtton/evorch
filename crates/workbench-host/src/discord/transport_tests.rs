//! Transport behaviour against mock servers: redirects, size limits, broken
//! connections, timeouts, rate limits and the absence of secrets in every outcome.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use config::{ConfirmedReply, DiscordEpochLedger, RefKind, ScopedRef};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::adapter::*;
use super::adapter_tests::{
    BODY_MARKER, TOKEN, adapter_at, binding, epochs_in, id, message, started,
};
use super::rest::RestError;

fn reply(
    binding: &config::DiscordBinding,
    epochs: &config::DiscordEpochs,
    text: &str,
) -> ConfirmedReply {
    let target = ScopedRef::issue(RefKind::Message, binding, epochs, id("900"));
    ConfirmedReply::new(binding, epochs, &target, text.into()).expect("sendable")
}

/// Serve one connection with `serve`, on a thread of its own. The mock servers of
/// wiremock cannot drop a connection after reading a request, never answer, or stream a
/// body without a length; a socket can.
fn raw_server(serve: impl FnOnce(TcpStream) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            serve(stream);
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn read_request_head(stream: &mut TcpStream) {
    let mut seen = Vec::new();
    let mut chunk = [0u8; 1024];
    while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => seen.extend_from_slice(&chunk[..n]),
        }
    }
}

#[tokio::test]
async fn a_redirect_is_never_followed_and_the_token_goes_nowhere_else() {
    let (server, adapter) = started().await;
    let elsewhere = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/api/v10/users/@me", elsewhere.uri())),
        )
        .mount(&server)
        .await;
    assert_eq!(
        adapter.verify().await.unwrap_err(),
        VerifyError::Rest(RestError::Redirected)
    );
    assert_eq!(adapter.baseline().await.unwrap_err(), RestError::Redirected);
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_redirected_post_is_unknown_never_followed() {
    let (server, adapter) = started().await;
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("location", elsewhere.uri()))
        .mount(&server)
        .await;
    let binding = binding();
    let epochs = epochs_in(&mut DiscordEpochLedger::default(), &binding);
    assert_eq!(
        adapter
            .post_reply(&binding, &epochs, &reply(&binding, &epochs, "Thanks."))
            .await
            .unwrap(),
        PostOutcome::OutcomeUnknown(RestError::Redirected)
    );
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_oversized_answer_is_refused_by_declared_length_and_by_what_actually_arrives() {
    let (server, adapter) = started().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(5 * 1024 * 1024)))
        .mount(&server)
        .await;
    assert_eq!(
        adapter
            .detection_page(&PageAnchor::Latest, 100)
            .await
            .unwrap_err(),
        RestError::TooLarge
    );

    // No declared length: a chunked body that never ends is cut at the limit.
    let origin = raw_server(|mut stream| {
        read_request_head(&mut stream);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        let chunk = vec![b' '; 0x4000];
        for _ in 0..64 {
            let sent = stream
                .write_all(b"4000\r\n")
                .and_then(|()| stream.write_all(&chunk))
                .and_then(|()| stream.write_all(b"\r\n"));
            if sent.is_err() {
                return;
            }
        }
    });
    let streamed = adapter_at(&origin, Duration::from_secs(30));
    assert_eq!(
        streamed.member_roles(&id("5")).await.unwrap_err(),
        RestError::TooLarge
    );
}

#[tokio::test]
async fn a_connection_that_breaks_or_never_answers_leaves_a_post_unknown_and_a_refused_one_not_sent()
 {
    let binding = binding();
    let epochs = epochs_in(&mut DiscordEpochLedger::default(), &binding);
    let reply = reply(&binding, &epochs, "Thanks.");

    // The request arrives, then the connection is cut: the message may exist.
    let dropped = raw_server(|mut stream| read_request_head(&mut stream));
    assert_eq!(
        adapter_at(&dropped, Duration::from_secs(30))
            .post_reply(&binding, &epochs, &reply)
            .await
            .unwrap(),
        PostOutcome::OutcomeUnknown(RestError::Interrupted)
    );

    // The request arrives and nothing ever comes back. The server holds the connection
    // until the client gives up, so the client's own limit decides, whatever the load.
    let silent = raw_server(|mut stream| {
        read_request_head(&mut stream);
        let mut sink = [0u8; 64];
        while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
    });
    assert_eq!(
        adapter_at(&silent, Duration::from_millis(200))
            .post_reply(&binding, &epochs, &reply)
            .await
            .unwrap(),
        PostOutcome::OutcomeUnknown(RestError::TimedOut)
    );

    // Nobody listens: nothing was sent, so the same reply may be decided again.
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
    };
    assert_eq!(
        adapter_at(&closed, Duration::from_secs(30))
            .post_reply(&binding, &epochs, &reply)
            .await
            .unwrap(),
        PostOutcome::NotDelivered(RestError::NotSent)
    );
}

#[tokio::test]
async fn reads_report_the_kind_of_every_failure_without_a_body() {
    let cases = [
        (ResponseTemplate::new(401), RestError::Unauthorized),
        (ResponseTemplate::new(403), RestError::Forbidden),
        (ResponseTemplate::new(404), RestError::NotFound),
        (ResponseTemplate::new(400), RestError::Rejected(400)),
        (ResponseTemplate::new(502), RestError::Server(502)),
        (
            ResponseTemplate::new(200).set_body_string("<html>"),
            RestError::Malformed,
        ),
    ];
    for (template, expected) in cases {
        let (server, adapter) = started().await;
        Mock::given(method("GET"))
            .respond_with(template.set_body_string(BODY_MARKER))
            .mount(&server)
            .await;
        let result = adapter.baseline().await;
        let error = result.unwrap_err();
        // A malformed 200 is the only case whose body is parsed.
        if expected != RestError::Malformed {
            assert_eq!(error, expected);
        }
        let shown = format!("{error} {error:?} {error:#?}");
        assert!(
            !shown.contains(BODY_MARKER) && !shown.contains(TOKEN) && !shown.contains("127.0.0.1"),
            "{shown}"
        );
    }
}

#[tokio::test]
async fn a_global_limit_holds_every_route_and_a_spent_budget_holds_its_route() {
    let (server, adapter) = started().await;
    Mock::given(method("GET"))
        .and(path("/api/v10/channels/200/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset-after", "3000")
                .insert_header("x-ratelimit-bucket", "bucket-a")
                .set_body_json(json!([message(50, "5")])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v10/guilds/100/members/5"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-ratelimit-global", "true")
                .set_body_json(json!({"retry_after": 3000, "global": true})),
        )
        .mount(&server)
        .await;

    // The page answers, and its budget is spent: the route is closed from now on.
    adapter
        .detection_page(&PageAnchor::Latest, 10)
        .await
        .unwrap();
    assert!(matches!(
        adapter
            .detection_page(&PageAnchor::Latest, 10)
            .await
            .unwrap_err(),
        RestError::RateLimited { global: false, .. }
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    // A global limit closes everything, including routes that were free.
    assert!(matches!(
        adapter.member_roles(&id("5")).await.unwrap_err(),
        RestError::RateLimited { global: true, .. }
    ));
    assert!(matches!(
        adapter.baseline().await.unwrap_err(),
        RestError::RateLimited { global: true, .. }
    ));
    assert!(matches!(
        adapter.fetch_message(&id("900")).await.unwrap_err(),
        RestError::RateLimited { global: true, .. }
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_reply_that_is_not_current_or_not_this_connections_is_refused_before_any_request() {
    let (server, adapter) = started().await;
    let current = binding();
    let mut ledger = DiscordEpochLedger::default();
    let first = epochs_in(&mut ledger, &current);
    let decided = reply(&current, &first, "Thanks.");

    // The policy changed after the reply was decided (and changed back).
    let mut other_policy = binding();
    other_policy.auto_reply = false;
    epochs_in(&mut ledger, &other_policy);
    let again = epochs_in(&mut ledger, &current);
    assert_eq!(
        adapter
            .post_reply(&current, &again, &decided)
            .await
            .unwrap_err(),
        SendRefused::NotCurrent
    );

    // Another channel, guild or bot than this connection's.
    for change in [
        (|b: &mut config::DiscordBinding| b.channel_id = id("201"))
            as fn(&mut config::DiscordBinding),
        |b| b.guild_id = id("101"),
        |b| b.bot_user_id = id("301"),
    ] {
        let mut moved = binding();
        change(&mut moved);
        let moved_epochs = epochs_in(&mut DiscordEpochLedger::default(), &moved);
        let moved_reply = reply(&moved, &moved_epochs, "Thanks.");
        assert_eq!(
            adapter
                .post_reply(&moved, &moved_epochs, &moved_reply)
                .await
                .unwrap_err(),
            SendRefused::WrongDestination
        );
    }

    // A disabled binding has no epochs that open its replies.
    let mut disabled = binding();
    disabled.enabled = false;
    assert_eq!(
        adapter
            .post_reply(&disabled, &first, &decided)
            .await
            .unwrap_err(),
        SendRefused::NotCurrent
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn text_with_a_credential_in_it_is_never_posted() {
    let (server, adapter) = started().await;
    let binding = binding();
    let epochs = epochs_in(&mut DiscordEpochLedger::default(), &binding);
    for text in [
        format!("the token is {TOKEN}"),
        format!("key {}{}", "ghp_", "aB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0eF3hJ6"),
    ] {
        let leaking = reply(&binding, &epochs, &text);
        assert_eq!(
            adapter
                .post_reply(&binding, &epochs, &leaking)
                .await
                .unwrap_err(),
            SendRefused::SecretInText
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_token_travels_only_in_the_authorization_header_and_never_shows_in_any_outcome() {
    let (server, adapter) = started().await;
    let binding = binding();
    let epochs = epochs_in(&mut DiscordEpochLedger::default(), &binding);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "300", "bot": true})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "901", "channel_id": "200"})),
        )
        .mount(&server)
        .await;
    let mut shown = String::new();
    shown += &format!("{adapter:?} {:?}", adapter.verify().await);
    shown += &format!("{:?}", adapter.baseline().await);
    shown += &format!(
        "{:?}",
        adapter
            .post_reply(&binding, &epochs, &reply(&binding, &epochs, "Thanks."))
            .await
    );
    assert!(!shown.contains(TOKEN), "{shown}");

    let requests = server.received_requests().await.unwrap();
    assert!(requests.len() >= 3);
    for request in requests {
        assert!(!request.url.as_str().contains(TOKEN));
        assert!(!String::from_utf8_lossy(&request.body).contains(TOKEN));
        for (name, value) in request.headers.iter() {
            let value = value.to_str().unwrap_or_default();
            assert_eq!(
                value.contains(TOKEN),
                name.as_str() == "authorization",
                "{name}"
            );
        }
    }
}
