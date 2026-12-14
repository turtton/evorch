//! A 401 from Codex: the body's code is read first. A refusal that carries a ChatGPT plan code is
//! final (no refresh, no resend, nothing erased); any other 401 recovers the credentials once and
//! resends the same wire body.

use std::sync::Arc;
use std::time::Duration;

use event_bus::{EventBus, EventKind, ProviderEvent, ProviderFailureKind};
use futures_util::FutureExt;
use providers::provider::codex::CodexConfig;
use providers::{
    ChatRequest, ContentBlock, HostedWebSearchError, Message, ProviderAuth, ProviderClient,
    ProviderError, Role, SubscriptionCode,
};
use serde_json::json;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[path = "support/codex.rs"]
mod codex_support;
#[allow(dead_code)]
#[path = "codex_web_search/support.rs"]
mod web_search_support;

use codex_support::{MemStore, store_with};

const CHAT_SSE: &str = include_str!("../fixtures/codex/responses_success.sse");
const COMPACTION_SSE: &str = "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"compaction\",\"encrypted_content\":\"opaque\"}}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":1}}}\n\n";
const RESPONSES_PATH: &str = "/responses";
const TOKEN_PATH: &str = "/api/accounts/oauth/token";
const REMOTE_SECRET: &str = "secret-remote-body";

fn seeded_store() -> Arc<MemStore> {
    store_with("access-old", "refresh-old")
}

fn client(
    server: &MockServer,
    store: Arc<MemStore>,
    bus: Option<Arc<EventBus>>,
) -> providers::provider::codex::CodexClient {
    codex_support::with_config(
        CodexConfig {
            base_url: server.uri(),
            event_bus: bus,
            ..CodexConfig::default()
        },
        store,
    )
    .map(|client| {
        client.with_catalog_cache(std::sync::Arc::new(providers::CodexCatalogCache::new()))
    })
    .expect("Codex client can be built")
    .with_profile("codex-profile")
}

fn request() -> ChatRequest {
    ChatRequest {
        sdk_boundary: None,
        tool_choice: None,
        responses_replay: None,
        model: "gpt-5.1-codex".to_string(),
        messages: vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "Hello".to_string(),
            }],
        }],
        tools: Vec::new(),
        temperature: None,
        max_tokens: Some(123),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        observation: None,
        access_program: None,
    }
}

fn refreshed() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": "access-new",
        "refresh_token": "refresh-new",
        "expires_in": 7200,
        "token_type": "Bearer",
    }))
}

async fn mount_refresh(server: &MockServer, response: impl Respond + 'static, expected: u64) {
    Mock::given(method("POST"))
        .and(path(TOKEN_PATH))
        .and(body_string_contains("grant_type=refresh_token"))
        .respond_with(response)
        .expect(expected)
        .mount(server)
        .await;
}

async fn mount_status(server: &MockServer, token: &str, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(RESPONSES_PATH))
        .and(header("authorization", format!("Bearer {token}")))
        .respond_with(response)
        .mount(server)
        .await;
}

fn unauthorized() -> ResponseTemplate {
    ResponseTemplate::new(401)
}

fn sse(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_owned(), "text/event-stream")
}

async fn requests_to(server: &MockServer, endpoint: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .expect("requests are recorded")
        .into_iter()
        .filter(|request| request.url.path() == endpoint)
        .collect()
}

fn bearer(request: &Request) -> &str {
    request.headers["authorization"].to_str().unwrap()
}

const RUN_ID: &str = "01JZ0RUN000000000000000001";

fn run_request() -> ChatRequest {
    ChatRequest {
        observation: Some(providers::ObservationContext {
            run_id: RUN_ID.to_owned(),
            ..Default::default()
        }),
        ..request()
    }
}

/// Both attempts carry the run's cache affinity value in the session headers.
fn assert_run_session_kept(sent: &[Request]) {
    let session = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, RUN_ID.as_bytes()).to_string();
    for request in sent {
        assert_eq!(request.headers["session-id"], session.as_str());
        assert_eq!(request.headers["thread-id"], session.as_str());
    }
}

fn assert_resent_with_new_token(sent: &[Request]) {
    assert_eq!(sent.len(), 2);
    assert_eq!(bearer(&sent[0]), "Bearer access-old");
    assert_eq!(bearer(&sent[1]), "Bearer access-new");
    assert_eq!(sent[0].body, sent[1].body, "the resend keeps the wire body");
    assert_ne!(
        sent[0].headers["x-client-request-id"], sent[1].headers["x-client-request-id"],
        "each HTTP request carries its own request id"
    );
}

// Given: a 401 for the stored token / When: send / Then: one recovery, the same body is resent with the new token
#[tokio::test]
async fn chat_recovers_from_unauthorized_with_identical_body() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(&server, refreshed(), 1).await;
    mount_status(&server, "access-old", unauthorized()).await;
    mount_status(&server, "access-new", sse(CHAT_SSE)).await;
    let store = seeded_store();

    client(&server, store.clone(), None)
        .send(&ProviderAuth::new(""), &run_request())
        .await
        .expect("send recovers");

    let sent = requests_to(&server, RESPONSES_PATH).await;
    assert_resent_with_new_token(&sent);
    assert_run_session_kept(&sent);
    assert!(store.raw().unwrap().contains("access-new"));
}

// Given: a 401 for compaction / When: compact / Then: recovered the same way
#[tokio::test]
async fn compaction_recovers_from_unauthorized() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(&server, refreshed(), 1).await;
    mount_status(&server, "access-old", unauthorized()).await;
    mount_status(&server, "access-new", sse(COMPACTION_SSE)).await;

    let result = client(&server, seeded_store(), None)
        .compactor()
        .expect("codex compacts")
        .compact(&run_request())
        .await
        .expect("compaction recovers");

    assert_eq!(result.encrypted_content, "opaque");
    let sent = requests_to(&server, RESPONSES_PATH).await;
    assert_resent_with_new_token(&sent);
    assert_run_session_kept(&sent);
}

// Given: a 401 for hosted search / When: search / Then: recovered and resent
#[tokio::test]
async fn hosted_search_recovers_from_unauthorized() {
    let server = MockServer::start().await;
    mount_refresh(&server, refreshed(), 1).await;
    mount_status(&server, "access-old", unauthorized()).await;
    mount_status(&server, "access-new", sse(&web_search_support::success())).await;

    let result = client(&server, seeded_store(), None)
        .hosted_web_search()
        .expect("codex searches")
        .search(&ProviderAuth::new(""), &web_search_support::request())
        .await;

    assert!(result.is_ok(), "{result:?}");
    assert_resent_with_new_token(&requests_to(&server, RESPONSES_PATH).await);
}

// Given: the recovered credentials are refused too / When: send / Then: a fixed 401 without the remote text, one resend only
#[tokio::test]
async fn second_unauthorized_is_final_and_hides_the_remote_body() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(&server, refreshed(), 1).await;
    for token in ["access-old", "access-new"] {
        mount_status(
            &server,
            token,
            ResponseTemplate::new(401).set_body_string(REMOTE_SECRET),
        )
        .await;
    }

    let error = client(&server, seeded_store(), None)
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("second 401 is final");

    assert!(
        matches!(error, ProviderError::Http { status: 401, .. }),
        "{error:?}"
    );
    assert!(!format!("{error:?}").contains(REMOTE_SECRET));
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 2);
}

// Given: the resend after a recovery is refused with a plan code / When: send / Then: the code is kept (Subscription), with one refresh and one resend only
#[tokio::test]
async fn a_plan_refusal_after_the_recovery_keeps_its_code() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(&server, refreshed(), 1).await;
    mount_status(&server, "access-old", unauthorized()).await;
    mount_status(
        &server,
        "access-new",
        ResponseTemplate::new(401)
            .insert_header("x-request-id", "req_second")
            .set_body_json(json!({"error": {"code": "subscription_sharing_invalid_user", "message": REMOTE_SECRET}})),
    )
    .await;

    let error = client(&server, seeded_store(), None)
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("final");

    let ProviderError::Subscription(failure) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(failure.code.as_str(), "subscription_sharing_invalid_user");
    assert_eq!(failure.request_id.as_deref(), Some("req_second"));
    assert!(!format!("{error:?}").contains(REMOTE_SECRET));
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 2);
}

// Given: a 401 whose recovery refresh drops the plan scope / When: send / Then: no resend happens and the error asks for a sign-in
#[tokio::test]
async fn a_recovery_that_drops_the_plan_scope_is_not_resent() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "access-new",
            "refresh_token": "refresh-new",
            "expires_in": 7200,
            "token_type": "Bearer",
            "scope": "openid",
        })),
        1,
    )
    .await;
    mount_status(&server, "access-old", unauthorized()).await;

    let error = client(&server, seeded_store(), None)
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("no resend");

    assert!(
        matches!(error, ProviderError::SignInRequired { .. }),
        "{error:?}"
    );
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 1);
}

// Given: a 401 whose code is a ChatGPT plan refusal / When: send / Then: Subscription error, 0 refresh, 0 resend, the store untouched
#[tokio::test]
async fn a_plan_refusal_401_is_final_without_recovery_or_erasure() {
    for body in [
        json!({"error": {"code": "subscription_sharing_invalid_user", "message": REMOTE_SECRET}}),
        json!({"error": {"code": "subscription_sharing_invalid_user", "param": "x y"}}),
    ] {
        let server = MockServer::start().await;
        codex_support::mount_empty_catalog(&server).await;
        mount_refresh(&server, refreshed(), 0).await;
        mount_status(
            &server,
            "access-old",
            ResponseTemplate::new(401)
                .insert_header("x-request-id", "req_401")
                .set_body_json(body),
        )
        .await;
        let store = seeded_store();
        let bus = Arc::new(EventBus::new(32));
        let mut events = bus.subscribe();
        let client = client(&server, store.clone(), Some(bus));
        let before = store.raw();

        let error = client
            .send(&ProviderAuth::new(""), &request())
            .await
            .expect_err("a plan refusal surfaces");

        let ProviderError::Subscription(failure) = &error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.code, SubscriptionCode::InvalidUser);
        assert_eq!(failure.request_id.as_deref(), Some("req_401"));
        assert!(!error.to_string().contains(REMOTE_SECRET));
        assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 1);
        assert_eq!(store.writes(), 0);
        assert_eq!(store.raw(), before);
        let mut failed = Vec::new();
        while let Some(event) = events.recv().now_or_never() {
            let event = event.unwrap();
            if let EventKind::Provider(ProviderEvent::RequestFailed {
                failure, detail, ..
            }) = event.kind
            {
                failed.push((failure, detail));
            }
        }
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, ProviderFailureKind::Auth);
        assert!(
            failed[0]
                .1
                .as_deref()
                .unwrap()
                .contains("subscription_sharing_invalid_user")
        );
    }
}

// Given: 401 bodies that are not plan refusals / When: send / Then: the existing single recovery
#[tokio::test]
async fn other_401_bodies_keep_the_single_recovery() {
    for body in [
        json!({"error": {"code": "token_expired"}}),
        json!({"error": {"code": "subscription_sharing_other"}}),
        json!({"detail": "Unauthorized"}),
    ] {
        let server = MockServer::start().await;
        codex_support::mount_empty_catalog(&server).await;
        mount_refresh(&server, refreshed(), 1).await;
        mount_status(
            &server,
            "access-old",
            ResponseTemplate::new(401).set_body_json(body),
        )
        .await;
        mount_status(&server, "access-new", sse(CHAT_SSE)).await;

        client(&server, seeded_store(), None)
            .send(&ProviderAuth::new(""), &request())
            .await
            .expect("send recovers");

        assert_resent_with_new_token(&requests_to(&server, RESPONSES_PATH).await);
    }
}

// Given: two requests rejected at once / When: both recover / Then: the token endpoint is called once
#[tokio::test]
async fn concurrent_unauthorized_responses_refresh_once() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(
        &server,
        refreshed().set_delay(Duration::from_millis(150)),
        1,
    )
    .await;
    mount_status(
        &server,
        "access-old",
        unauthorized().set_delay(Duration::from_millis(200)),
    )
    .await;
    mount_status(&server, "access-new", sse(CHAT_SSE)).await;
    let client = client(&server, seeded_store(), None);
    let auth = ProviderAuth::new("");
    let (first, second) = (request(), request());

    let (a, b) = tokio::join!(client.send(&auth, &first), client.send(&auth, &second));

    assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 4);
}

// Given: another holder already rotated the stored token / When: a 401 for the old one / Then: the stored token is used without any refresh
#[tokio::test]
async fn rotated_store_is_adopted_without_refresh() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(&server, refreshed(), 0).await;
    let store = seeded_store();
    let rotating = store.clone();
    let issuer = server.uri();
    let client = client(&server, store, None);
    Mock::given(method("POST"))
        .and(path(RESPONSES_PATH))
        .and(header("authorization", "Bearer access-old"))
        .respond_with(move |_: &Request| {
            rotating.put(&codex_support::record_json(
                &issuer,
                "access-rotated",
                "refresh-rotated",
                codex_support::now() + 3_600,
            ));
            ResponseTemplate::new(401)
        })
        .mount(&server)
        .await;
    mount_status(&server, "access-rotated", sse(CHAT_SSE)).await;

    client
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect("the rotated token is adopted");

    let sent = requests_to(&server, RESPONSES_PATH).await;
    assert_eq!(bearer(&sent[1]), "Bearer access-rotated");
}

// Given: the refresh token is rejected / When: a 401 recovery runs / Then: sign in is required, the session ends and the registration stays
#[tokio::test]
async fn invalid_grant_ends_the_session_and_asks_for_sign_in() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(
        &server,
        ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
        1,
    )
    .await;
    mount_status(&server, "access-old", unauthorized()).await;
    let store = seeded_store();
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();
    let client = client(&server, store.clone(), Some(bus));

    let error = client
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("sign in is required");

    assert!(
        matches!(&error, ProviderError::SignInRequired { profile } if profile.as_deref() == Some("codex-profile")),
        "{error:?}"
    );
    let stored: serde_json::Value = serde_json::from_str(&store.raw().unwrap()).unwrap();
    assert_eq!(stored["tokens"], serde_json::Value::Null);
    assert_eq!(stored["client_id"], "issued-client");
    // The next request does not reach the server at all and names the provider to sign in to.
    let again = client.send(&ProviderAuth::new(""), &request()).await;
    assert!(matches!(again, Err(ProviderError::SignInRequired { .. })));
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 1);
    assert_eq!(
        error.to_string(),
        "sign in again with Continue with ChatGPT in ⚙ › Model Settings › Providers › codex-profile."
    );
    let mut failures = Vec::new();
    while let Some(event) = events.recv().now_or_never() {
        let event = event.unwrap();
        if let EventKind::Provider(ProviderEvent::RequestFailed { failure, .. }) = event.kind {
            failures.push(failure);
        }
    }
    assert!(failures.contains(&ProviderFailureKind::Auth));
}

// Given: a transient refresh failure / When: a 401 recovery runs / Then: it is not reported as a sign-in problem and no body leaks
#[tokio::test]
async fn transient_refresh_failure_is_not_reported_as_reauthentication() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(
        &server,
        ResponseTemplate::new(503).set_body_string(REMOTE_SECRET),
        1,
    )
    .await;
    mount_status(&server, "access-old", unauthorized()).await;
    let store = seeded_store();

    let error = client(&server, store.clone(), None)
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("a transient refresh failure surfaces");

    assert!(
        matches!(&error, ProviderError::Http { status: 503, .. }),
        "{error:?}"
    );
    assert!(!format!("{error:?}").contains(REMOTE_SECRET));
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 1);
    assert!(
        store.raw().unwrap().contains("access-old"),
        "the session is kept"
    );
}

// Given: the rejected attempt / When: the request recovers / Then: the failed attempt closes as an auth failure before a new attempt starts
#[tokio::test]
async fn unauthorized_attempt_is_recorded_before_a_new_attempt() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(&server, refreshed(), 1).await;
    mount_status(&server, "access-old", unauthorized()).await;
    mount_status(&server, "access-new", sse(CHAT_SSE)).await;
    let bus = Arc::new(EventBus::new(32));
    let mut events = bus.subscribe();

    client(&server, seeded_store(), Some(bus))
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect("send recovers");

    let mut timeline = Vec::new();
    loop {
        let event = events.recv().await.expect("event bus stays open");
        let EventKind::Provider(provider) = event.kind else {
            continue;
        };
        match provider {
            ProviderEvent::RequestStarted { request_id, .. } => {
                timeline.push(("started", request_id, None));
            }
            ProviderEvent::RequestFailed {
                request_id,
                failure,
                ..
            } => timeline.push(("failed", request_id, Some(failure))),
            ProviderEvent::RequestCompleted { request_id, .. } => {
                timeline.push(("completed", request_id, None));
                break;
            }
            _ => {}
        }
    }
    let phases: Vec<_> = timeline.iter().map(|(phase, ..)| *phase).collect();
    assert_eq!(phases, ["started", "failed", "started", "completed"]);
    assert_eq!(timeline[1].2, Some(ProviderFailureKind::Auth));
    assert_eq!(timeline[0].1, timeline[1].1);
    assert_eq!(timeline[2].1, timeline[3].1);
    assert_ne!(timeline[0].1, timeline[2].1);
}

// Given: the registration changes while a 401 recovers / When: send / Then: the request is not resent under another scope
#[tokio::test]
async fn recovered_registration_change_is_reported_as_scope_change() {
    let server = MockServer::start().await;
    codex_support::mount_empty_catalog(&server).await;
    mount_refresh(&server, refreshed(), 0).await;
    let store = seeded_store();
    let switching = store.clone();
    let issuer = server.uri();
    Mock::given(method("POST"))
        .and(path(RESPONSES_PATH))
        .and(header("authorization", "Bearer access-old"))
        .respond_with(move |_: &Request| {
            switching.put(&codex_support::record_json_for(
                &issuer,
                "another-account",
                "access-other",
                "refresh-other",
                codex_support::now() + 3_600,
            ));
            ResponseTemplate::new(401)
        })
        .mount(&server)
        .await;

    let error = client(&server, store, None)
        .send(&ProviderAuth::new(""), &request())
        .await
        .expect_err("the scope changed");

    assert!(
        matches!(error, ProviderError::ResponsesScopeChanged { .. }),
        "{error:?}"
    );
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 1);
}

// Given: hosted search rejected with a plan code / When: search / Then: a sanitized provider error, no recovery
#[tokio::test]
async fn hosted_search_plan_refusal_is_not_recovered() {
    let server = MockServer::start().await;
    mount_refresh(&server, refreshed(), 0).await;
    mount_status(
        &server,
        "access-old",
        ResponseTemplate::new(401).set_body_json(
            json!({"error": {"code": "subscription_sharing_invalid_user", "message": REMOTE_SECRET}}),
        ),
    )
    .await;

    let error = client(&server, seeded_store(), None)
        .hosted_web_search()
        .expect("codex searches")
        .search(&ProviderAuth::new(""), &web_search_support::request())
        .await
        .expect_err("refused");

    assert!(
        matches!(error, HostedWebSearchError::Provider(_)),
        "{error:?}"
    );
    assert!(!format!("{error:?}").contains(REMOTE_SECRET));
    assert_eq!(requests_to(&server, RESPONSES_PATH).await.len(), 1);
}
