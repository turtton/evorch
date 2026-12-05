//! The check of a candidate token against a mock Discord on the loopback interface: what it asks,
//! what it accepts and what it makes of every other answer. A real token and the real Discord are
//! never involved.

use std::io::Read;
use std::net::TcpListener;
use std::time::Duration;

use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::credential::BotToken;
use super::identity::{BotIdentity, DiscordIdentity, IdentityFailure};

const TOKEN: &str = "identity-fixture-token-QQQQ.wwww.eeee";
const ME: &str = "/api/v10/users/@me";

fn identity(server: &MockServer) -> DiscordIdentity {
    DiscordIdentity::against_loopback_mock(&server.uri(), Duration::from_secs(10))
}

async fn ask(identity: &DiscordIdentity) -> Result<String, IdentityFailure> {
    identity
        .bot_of(&BotToken::for_test(TOKEN))
        .await
        .map(|id| id.to_string())
}

async fn answering(response: ResponseTemplate) -> (MockServer, DiscordIdentity) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(ME))
        .respond_with(response)
        .mount(&server)
        .await;
    let identity = identity(&server);
    (server, identity)
}

// Given: Discord names a bot
// When: a candidate token is checked
// Then: the bot's ID is returned, one GET reached /users/@me with the token in the header only
#[tokio::test]
async fn a_bot_is_named_by_one_get_with_the_token_in_the_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(ME))
        .and(header("authorization", format!("Bot {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "300", "bot": true})))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(ask(&identity(&server)).await.unwrap(), "300");
    let seen = server.received_requests().await.unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method.as_str(), "GET");
    assert!(!seen[0].url.as_str().contains(TOKEN));
}

// Given: answers that are not "a bot's ID"
// When: each is checked
// Then: each is the fixed kind it belongs to
#[tokio::test]
async fn every_other_answer_is_a_fixed_kind() {
    let cases: Vec<(ResponseTemplate, IdentityFailure)> = vec![
        (
            ResponseTemplate::new(200).set_body_json(json!({"id": "300", "bot": false})),
            IdentityFailure::NotABot,
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"id": "300"})),
            IdentityFailure::NotABot,
        ),
        (ResponseTemplate::new(401), IdentityFailure::Rejected),
        (ResponseTemplate::new(403), IdentityFailure::Forbidden),
        (
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .set_body_json(json!({"retry_after": 1.0, "global": false})),
            IdentityFailure::RateLimited,
        ),
        (ResponseTemplate::new(503), IdentityFailure::Unreachable),
        (ResponseTemplate::new(404), IdentityFailure::Unexpected),
        (ResponseTemplate::new(400), IdentityFailure::Unexpected),
        (
            ResponseTemplate::new(200).set_body_string("not json"),
            IdentityFailure::Unexpected,
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"id": "0", "bot": true})),
            IdentityFailure::Unexpected,
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"id": "abc", "bot": true})),
            IdentityFailure::Unexpected,
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"id": 300, "bot": true})),
            IdentityFailure::Unexpected,
        ),
        (
            ResponseTemplate::new(200).set_body_string("x".repeat(5 * 1024 * 1024)),
            IdentityFailure::Unexpected,
        ),
    ];
    for (response, expected) in cases {
        let (_server, identity) = answering(response).await;
        let failure = ask(&identity).await.unwrap_err();
        assert_eq!(failure, expected);
        assert!(!format!("{failure} {failure:?}").contains(TOKEN));
    }
}

// Given: Discord answers with a redirect to another host
// When: the token is checked
// Then: the redirect is not followed and the other host sees no request
#[tokio::test]
async fn a_redirect_is_not_followed_and_the_token_goes_nowhere_else() {
    let elsewhere = MockServer::start().await;
    let (_server, identity) = answering(
        ResponseTemplate::new(302).insert_header("location", format!("{}{ME}", elsewhere.uri())),
    )
    .await;
    assert_eq!(
        ask(&identity).await.unwrap_err(),
        IdentityFailure::Unexpected
    );
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

// Given: an origin that is not the loopback interface
// When: a check is made
// Then: it is refused without a request, so a test seam cannot reach a real host
#[tokio::test]
async fn the_test_seam_cannot_point_at_another_host() {
    let identity =
        DiscordIdentity::against_loopback_mock("http://example.com:80", Duration::from_secs(1));
    assert_eq!(
        ask(&identity).await.unwrap_err(),
        IdentityFailure::Unavailable
    );
}

// Given: a Discord that takes the request and never answers
// When: the check's own time limit passes
// Then: the check ends as unreachable
#[tokio::test]
async fn a_discord_that_never_answers_ends_as_unreachable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (held, hold) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut sink = [0u8; 1024];
            while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
            let _ = held.send(());
        }
    });
    let identity = DiscordIdentity::against_loopback_mock(&origin, Duration::from_millis(200));
    assert_eq!(
        ask(&identity).await.unwrap_err(),
        IdentityFailure::Unreachable
    );
    drop(hold);
}
