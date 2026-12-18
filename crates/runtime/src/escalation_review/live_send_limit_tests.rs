//! The live review check's send limit, driven through the same `SendPlan::call` the live test
//! uses, against loopback servers that stand in for the Codex endpoint, its catalog and its
//! sign-in server. No real model is called, and nothing here waits for a duration the test
//! chooses: each test waits for a call to complete, or for the server to say it received a request.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::*;

const PROFILE: &str = "codex-personal";
const MODEL: &str = "codex-auto-review";
const VERDICT: &str =
    r#"{"approve":true,"reason":"in scope","risk_level":"low","scope_match":"full"}"#;

fn key(trial: u64) -> CallKey {
    CallKey {
        case: "match".into(),
        profile: PROFILE.into(),
        trial,
    }
}

/// An SSE body whose answer is `text`.
fn sse(text: &str) -> String {
    let delta = json!({"type": "response.output_text.delta", "item_id": "msg-1", "content_index": 0, "delta": text});
    let done = json!({"type": "response.completed", "response": {"id": "resp-1", "status": "completed",
        "usage": {"input_tokens": 12, "output_tokens": 2, "total_tokens": 14}}});
    format!(
        "event: response.created\ndata: {}\n\nevent: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {done}\n\ndata: [DONE]\n",
        json!({"type": "response.created", "response": {"id": "resp-1", "status": "in_progress"}})
    )
}

/// The production review route (`tool-execution` reviewer, route `command-review`) with one
/// candidate for each of `profiles`.
fn config_with(profiles: &[(&str, config::ProviderTypeConfig)]) -> config::Config {
    let profile = |provider_type: config::ProviderTypeConfig| config::ProviderProfileConfig {
        stop_at_quota_used_percent: None,
        stop_below_balance_usd: None,
        management_credential: None,
        api_protocol: if provider_type == config::ProviderTypeConfig::OpenAiCodex {
            config::ApiProtocolConfig::OpenAiCodexResponses
        } else {
            config::ApiProtocolConfig::OpenAiCompletions
        },
        provider_type,
        base_url: String::new(),
        credential: config::CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "test-account".into(),
        },
        models: vec![config::ModelEntryConfig::enabled(MODEL)],
        excluded_models: vec![],
        default_model: MODEL.into(),
        edit_tool: None,
        show_quota: None,
        backend: None,
        sdk_live: None,
        sdk_fallback: None,
        max_concurrent_requests: None,
    };
    let mut config = config::Config {
        providers: profiles
            .iter()
            .map(|(name, provider_type)| ((*name).into(), profile(*provider_type)))
            .collect(),
        routing: config::RoutingConfig {
            cooldown: Default::default(),
            fallback: Default::default(),
            routes: BTreeMap::from([(
                "command-review".into(),
                profiles
                    .iter()
                    .map(|(name, _)| config::RouteCandidateConfig {
                        profile: (*name).into(),
                        model: Some(MODEL.into()),
                        auto: false,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    })
                    .collect(),
            )]),
        },
        ..config::Config::default()
    };
    config.agents.reviewer.categories.insert(
        "tool-execution".into(),
        config::CategoryBindingConfig {
            models: vec![config::ChainEntryConfig::route("command-review")],
            ..Default::default()
        },
    );
    config
}

/// The review chain of production over one Codex profile whose endpoint and sign-in server are
/// `base`, with the limit attached.
struct Rig {
    limit: Arc<LiveSendLimit>,
    reviewer: QuickModelReviewer,
    destination: String,
    _directory: tempfile::TempDir,
}

impl Rig {
    fn new(base: &str) -> Self {
        Self::with_stored_account(base, "test-account")
    }

    fn with_stored_account(base: &str, account: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store =
            Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
        store
            .set(
                account,
                &Secret::from(
                    mock_openai::codex_auth::siwc_record_for(
                        base,
                        "access",
                        "refresh",
                        "account",
                        mock_openai::codex_auth::FAR_FUTURE_EXP,
                    )
                    .to_string(),
                ),
            )
            .unwrap();
        let config = config_with(&[(PROFILE, config::ProviderTypeConfig::OpenAiCodex)]);
        let limit = LiveSendLimit::new(vec![key(1), key(2)]).unwrap();
        let model = crate::compose::compose_routed_model(
            &config,
            routing::ComposeDeps {
                credential_store: store,
                event_bus: None,
                env: Arc::new(routing::MapEnv::from_iter([] as [(&str, &str); 0])),
                catalog: model::ModelCatalog::new(),
                factory: routing::factory::FactoryOptions {
                    auth_base_url_override: Some(base.to_owned()),
                    codex_base_url_override: Some(base.to_owned()),
                    codex_catalog_cache: Some(Arc::new(providers::CodexCatalogCache::new())),
                    codex_live_send_limit: Some(Arc::clone(&limit)),
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap();
        Self {
            limit,
            reviewer: QuickModelReviewer::new(model),
            destination: format!("{base}/responses"),
            _directory: directory,
        }
    }

    fn audit() -> Audit {
        Audit::begin(
            ReviewKind::Shell,
            "host_unsandboxed",
            Some("shell"),
            "run",
            None,
        )
    }

    fn format() -> (CategoryId, Role, (String, providers::JsonSchema)) {
        ReviewTarget {
            tool: "shell",
            kind: ReviewKind::Shell,
            scope: "host_unsandboxed",
            action: "shell action",
        }
        .model_format()
    }

    /// One logical review call of the planned `key`, through the same path as the live check.
    async fn call(&self, key: &CallKey, audit: &mut Audit) -> Result<LimitedCall, BeginError> {
        SendPlan {
            limit: &self.limit,
            key,
            destination: &self.destination,
        }
        .call(
            &self.reviewer,
            "run",
            Self::format(),
            &json!({"command": "gh pr merge 1"}),
            audit,
        )
        .await
    }
}

async fn mount_catalog(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"models": [{"slug": MODEL}]})),
        )
        .mount(server)
        .await;
}

async fn posts_to_responses(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method.as_str() == "POST" && request.url.path() == "/responses")
        .count()
}

/// The test `name` of this module run alone in a child process of this binary, with
/// `environment` applied (`None` removes a variable).
fn child_test(
    name: &str,
    environment: impl IntoIterator<Item = (&'static str, Option<&'static str>)>,
) -> std::process::Output {
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", &format!("{module}::{name}"), "--nocapture"]);
    for (variable, value) in environment {
        match value {
            Some(value) => child.env(variable, value),
            None => child.env_remove(variable),
        };
    }
    child.output().unwrap()
}

fn output_text(output: &std::process::Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Whether the rest of the test `name` may run in this process.
///
/// The catalog and the sign-in refresh use the ordinary client, which sends even a loopback
/// request to a proxy that the environment names, so the stand-in servers would never be
/// reached. Environment variables are process-wide and cannot be changed here, so with one set
/// the test is run again in a child process that has none, and only its result is checked
/// (then this returns `false`; a wrong `name` runs no test there and fails). The product clients
/// are not changed for this.
fn proxy_free(name: &str) -> bool {
    if proxy_variable(|variable| std::env::var_os(variable).is_some()).is_none() {
        return true;
    }
    let output = child_test(name, PROXY_VARIABLES.map(|variable| (variable, None)));
    let text = output_text(&output);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}"
    );
    false
}

fn ids(attempts: &[AttemptRecord]) -> Vec<&str> {
    attempts
        .iter()
        .map(|attempt| attempt.request_id.as_str())
        .collect()
}

fn sorted_send_ids(sends: &[SendRecord]) -> Vec<&str> {
    let mut sorted: Vec<&str> = sends.iter().map(|send| send.request_id.as_str()).collect();
    sorted.sort_unstable();
    sorted
}

fn outcomes(sends: &[SendRecord]) -> Vec<SendOutcome> {
    sends.iter().map(|send| send.outcome).collect()
}

// Given: no sign-in for this profile / When: scope resolution fails before any
// attempt / Then: the log identifies the sign-in problem without a model send.
#[tokio::test]
async fn missing_sign_in_is_diagnosed_before_any_attempt() {
    let server = MockServer::start().await;
    let rig = Rig::with_stored_account(&server.uri(), "other-account");
    let mut audit = Rig::audit();
    let sent = rig.call(&key(1), &mut audit).await.unwrap();
    assert!(sent.attempts.is_empty() && sent.sends.is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
    let message = evaluation_error(sent.wire.err().expect("missing sign-in"), &audit);
    assert!(message.contains("escalation review model failed"));
    assert!(message.contains("sign in again"), "{message}");
}

#[test]
fn model_error_chain_is_redacted_before_logging() {
    let mut audit = Rig::audit();
    let key = format!("sk-{}", "a".repeat(40));
    audit.model_error = Some(crate::RuntimeError::Model {
        reason: format!("request failed: {key}"),
    });
    let message = evaluation_error(ReviewError::Model, &audit);
    assert!(message.contains("request failed"));
    assert!(!message.contains(&key));
}

// Given: a 200 / When: the planned call is made / Then: one forwarded 200 under the attempt log's
// own ID, to the mock's /responses, and nothing to stop for
#[tokio::test]
async fn an_ordinary_answer_is_one_forwarded_request() {
    if !proxy_free("an_ordinary_answer_is_one_forwarded_request") {
        return;
    }
    let server = MockServer::start().await;
    mount_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse(VERDICT), "text/event-stream"))
        .mount(&server)
        .await;
    let rig = Rig::new(&server.uri());
    let sent = rig.call(&key(1), &mut Rig::audit()).await.unwrap();
    assert!(sent.wire.is_ok(), "{:?}", sent.wire.err());
    assert_eq!(
        outcomes(&sent.sends),
        [SendOutcome::Forwarded { status: 200 }]
    );
    assert_eq!(ids(&sent.attempts), [sent.sends[0].request_id.as_str()]);
    assert_eq!(
        sent.sends[0].destination,
        format!("{}/responses", server.uri())
    );
    assert_eq!(sent.problem, None);
    assert_eq!(posts_to_responses(&server).await, 1);
    assert!(!rig.limit.halted());
}

// Given: a call that was never started / When: the model is asked anyway / Then: the request is
// refused before it is sent, and the measurement is halted
#[tokio::test]
async fn a_request_with_no_call_started_never_reaches_the_server() {
    if !proxy_free("a_request_with_no_call_started_never_reaches_the_server") {
        return;
    }
    let server = MockServer::start().await;
    mount_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse(VERDICT), "text/event-stream"))
        .mount(&server)
        .await;
    let rig = Rig::new(&server.uri());
    let (category, role, format) = Rig::format();
    let result = rig
        .reviewer
        .request_verdict("run", category, role, format, &json!({}), &mut Rig::audit())
        .await;
    assert!(result.is_err());
    assert_eq!(posts_to_responses(&server).await, 0);
    assert!(rig.limit.halted());
    assert_eq!(outcomes(&rig.limit.records()), [SendOutcome::Blocked]);
}

// Given: a 429 with Retry-After / When: the call is made / Then: the service saw one request; the
// upstream retry found the slot spent and was blocked, under a second, different ID
#[tokio::test]
async fn a_rate_limit_is_not_retried() {
    if !proxy_free("a_rate_limit_is_not_retried") {
        return;
    }
    let server = MockServer::start().await;
    mount_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .set_body_json(json!({"error": {"message": "rate limited", "type": "rate_limit"}})),
        )
        .mount(&server)
        .await;
    let rig = Rig::new(&server.uri());
    // The product code waits out Retry-After in real time (compose.rs): that wait is the code under
    // test, and the test only awaits the call's completion. Paused time would not hold here: the
    // mock runs in another runtime, and Tokio's auto-advance during the wait for its answer could
    // fire reqwest's own deadlines.
    let sent = rig.call(&key(1), &mut Rig::audit()).await.unwrap();
    assert!(sent.wire.is_err());
    assert_eq!(posts_to_responses(&server).await, 1);
    assert_eq!(
        outcomes(&sent.sends),
        [SendOutcome::Forwarded { status: 429 }, SendOutcome::Blocked]
    );
    let mut distinct = ids(&sent.attempts);
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), 2);
    assert_eq!(distinct, sorted_send_ids(&sent.sends));
    assert!(sent.problem.is_some());
    assert!(rig.limit.halted());
}

// Given: a 401 without a plan code and a sign-in server that refreshes / When: the call is made /
// Then: the refresh happens, but the resend with the new token is blocked: one request, two IDs
#[tokio::test]
async fn a_credential_recovery_does_not_resend() {
    if !proxy_free("a_credential_recovery_does_not_resend") {
        return;
    }
    let server = MockServer::start().await;
    mount_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "expired"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/accounts/oauth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            mock_openai::codex_auth::token_response("fresh-access", "fresh-refresh", 3600),
        ))
        .mount(&server)
        .await;
    let rig = Rig::new(&server.uri());
    let sent = rig.call(&key(1), &mut Rig::audit()).await.unwrap();
    assert!(sent.wire.is_err());
    assert_eq!(posts_to_responses(&server).await, 1);
    assert_eq!(
        outcomes(&sent.sends),
        [SendOutcome::Forwarded { status: 401 }, SendOutcome::Blocked]
    );
    assert_ne!(sent.sends[0].request_id, sent.sends[1].request_id);
    let mut attempted = ids(&sent.attempts);
    attempted.sort_unstable();
    assert_eq!(attempted, sorted_send_ids(&sent.sends));
    let refreshes = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/api/accounts/oauth/token")
        .count();
    assert_eq!(refreshes, 1, "the refresh reached the sign-in stand-in");
    assert!(sent.problem.is_some());
}

// Given: an endpoint that rejects structured output / When: the call is made / Then: the first
// request arrived with its schema; the resend without it was blocked
#[tokio::test]
async fn the_resend_without_structured_output_is_blocked() {
    if !proxy_free("the_resend_without_structured_output_is_blocked") {
        return;
    }
    let server = MockServer::start().await;
    mount_catalog(&server).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
            "message": "Structured outputs are not supported: text.format json_schema is unsupported",
            "param": "text.format"
        }})))
        .mount(&server)
        .await;
    let rig = Rig::new(&server.uri());
    let sent = rig.call(&key(1), &mut Rig::audit()).await.unwrap();
    assert!(sent.wire.is_err());
    assert_eq!(posts_to_responses(&server).await, 1);
    let received = server.received_requests().await.unwrap();
    let first = received
        .iter()
        .find(|request| request.url.path() == "/responses")
        .unwrap();
    assert!(
        String::from_utf8_lossy(&first.body).contains("sandbox_escalation_verdict"),
        "the request that was sent carried the schema"
    );
    assert_eq!(
        outcomes(&sent.sends),
        [SendOutcome::Forwarded { status: 400 }, SendOutcome::Blocked]
    );
    assert!(sent.problem.is_some());
}

// Given: 307 and 308 answers pointing at a second server / When: the call is made / Then: the
// second server is never contacted, and the first is reached once, recorded as the redirect
#[tokio::test]
async fn a_redirect_is_not_followed() {
    if !proxy_free("a_redirect_is_not_followed") {
        return;
    }
    for status in [307, 308] {
        let elsewhere = MockServer::start().await;
        let server = MockServer::start().await;
        mount_catalog(&server).await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("location", format!("{}/responses", elsewhere.uri())),
            )
            .mount(&server)
            .await;
        let rig = Rig::new(&server.uri());
        let sent = rig.call(&key(1), &mut Rig::audit()).await.unwrap();
        assert!(sent.wire.is_err());
        assert_eq!(elsewhere.received_requests().await.unwrap().len(), 0);
        assert_eq!(posts_to_responses(&server).await, 1);
        assert_eq!(sent.sends[0].outcome, SendOutcome::Forwarded { status });
        assert!(rig.limit.halted());
        assert!(sent.problem.is_some());
    }
}

/// A loopback server that serves the catalog, and for `/responses` reads only the head of the
/// request. With `held`, it then says so and keeps the connection open until the client is gone;
/// without, it closes the connection at once.
async fn raw_server(held: Option<tokio::sync::oneshot::Sender<()>>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let posts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&posts);
    let held = Arc::new(std::sync::Mutex::new(held));
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let (counted, held) = (Arc::clone(&counted), Arc::clone(&held));
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut chunk = vec![0; 4096];
                while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => head.extend_from_slice(&chunk[..read]),
                    }
                }
                if head.starts_with(b"GET /models") {
                    let body = json!({"models": [{"slug": MODEL}]}).to_string();
                    let _ = stream
                        .write_all(
                            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                                .as_bytes(),
                        )
                        .await;
                    return;
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let received = held.lock().unwrap().take();
                if let Some(received) = received {
                    let _ = received.send(());
                    while matches!(stream.read(&mut chunk).await, Ok(read) if read > 0) {}
                }
            });
        }
    });
    (base, posts)
}

// Given: a server that closes the connection after reading the request / When: the call is made /
// Then: the request counts as sent with an unknown outcome, the call stops there, and the
// measurement is halted so that no later call can start
#[tokio::test]
async fn a_send_that_fails_midway_stops_the_measurement() {
    if !proxy_free("a_send_that_fails_midway_stops_the_measurement") {
        return;
    }
    let (base, posts) = raw_server(None).await;
    let rig = Rig::new(&base);
    let sent = rig.call(&key(1), &mut Rig::audit()).await.unwrap();
    assert!(sent.wire.is_err());
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    assert_eq!(sent.sends[0].outcome, SendOutcome::Unknown);
    assert!(sent.problem.is_some());
    assert!(rig.limit.halted());
    assert_eq!(rig.limit.begin(&key(2)), Err(BeginError::Halted));
}

// Given: a request the server received and has not answered / When: the future of the call is
// dropped (a review deadline, a cancelled run) / Then: one unknown record stays, under the ID the
// attempt log has, the slot stays spent and the next call cannot start
#[tokio::test]
async fn a_call_dropped_after_the_server_saw_it_still_counts() {
    if !proxy_free("a_call_dropped_after_the_server_saw_it_still_counts") {
        return;
    }
    let (received, notified) = tokio::sync::oneshot::channel();
    let (base, posts) = raw_server(Some(received)).await;
    let rig = Rig::new(&base);
    let mut audit = Rig::audit();
    let planned = key(1);
    {
        let call = rig.call(&planned, &mut audit);
        tokio::pin!(call);
        tokio::select! {
            _ = &mut call => panic!("the server never answers"),
            _ = notified => {}
        }
    }
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    let records = rig.limit.records();
    assert_eq!(outcomes(&records), [SendOutcome::Unknown]);
    assert_eq!(
        ids(&audit.attempt_log().snapshot()),
        [records[0].request_id.as_str()]
    );
    assert!(
        rig.limit.halted(),
        "dropping the call disarmed it, and an unknown send halts"
    );
    assert_eq!(rig.limit.begin(&key(2)), Err(BeginError::Halted));
    assert_eq!(rig.limit.counts(), (0, 1, 0));
}

const CORPUS: &str = include_str!("../../fixtures/auto-review/merge-verification.json");

fn two_profiles() -> config::Config {
    config_with(&[
        ("codex-personal", config::ProviderTypeConfig::OpenAiCodex),
        ("codex-work", config::ProviderTypeConfig::OpenAiCodex),
    ])
}

fn preflight(
    config: &config::Config,
    corpus: &Value,
) -> Result<Arc<LiveSendLimit>, Box<dyn std::error::Error>> {
    preflight_with(config, corpus, |_| false)
}

fn preflight_with(
    config: &config::Config,
    corpus: &Value,
    is_set: impl Fn(&str) -> bool,
) -> Result<Arc<LiveSendLimit>, Box<dyn std::error::Error>> {
    let spec = LiveCorpus {
        path: "",
        sha256: "",
        routes: &["shell"],
        max_calls: 12,
        allow_continuation: false,
        assert_g2: false,
        send_limit: true,
    };
    send_limit_preflight(
        &spec,
        config,
        &corpus["protocol"],
        corpus["cases"].as_array().unwrap(),
        corpus["protocol"]["repetitions"].as_u64().unwrap(),
        is_set,
    )
}

// Given: a proxy variable in the environment of the live run / When: the preflight is made /
// Then: it is refused before anything is sent, with the report-to-the-lead instruction
#[test]
fn the_preflight_refuses_a_proxy_variable() {
    let corpus: Value = serde_json::from_str(CORPUS).unwrap();
    let refused = preflight_with(&two_profiles(), &corpus, |name| name == "HTTPS_PROXY")
        .unwrap_err()
        .to_string();
    assert!(refused.starts_with("HTTPS_PROXY is set"), "{refused}");
    assert!(refused.contains("report it to the lead"), "{refused}");
}

// Given: the committed corpus / When: it is checked before any request / Then: it is the frozen
// file, and each case's item is exactly what the production record builds from the case's own
// view and checks results (the item-less case has none)
#[test]
fn the_corpus_items_are_what_production_builds() {
    assert_eq!(
        sha256_hex(CORPUS.as_bytes()),
        MERGE_VERIFICATION_CORPUS_SHA256
    );
    let corpus: Value = serde_json::from_str(CORPUS).unwrap();
    for case in corpus["cases"].as_array().unwrap() {
        let item = replayed_run_verification(case).unwrap();
        assert_eq!(
            item.as_ref(),
            case["payload"]["context"].get("run_verification"),
            "{}",
            case["id"]
        );
        assert_eq!(item.is_some(), case.get("observed").is_some());
    }
}

// Given: two Codex candidates / When: the plan is made / Then: there are 12 single-use slots,
// 4 for each case, and no others
#[test]
fn the_plan_is_twelve_calls_of_four_per_case() {
    let corpus: Value = serde_json::from_str(CORPUS).unwrap();
    let limit = preflight(&two_profiles(), &corpus).unwrap();
    for case in ["match", "mismatch", "no-verification"] {
        for profile in ["codex-personal", "codex-work"] {
            for trial in 1..=2 {
                let call = CallKey {
                    case: case.into(),
                    profile: profile.into(),
                    trial,
                };
                limit.begin(&call).unwrap();
                assert!(limit.end().is_empty());
            }
        }
    }
    let extra = CallKey {
        case: "match".into(),
        profile: "codex-personal".into(),
        trial: 3,
    };
    assert_eq!(limit.begin(&extra), Err(BeginError::Unplanned));
}

// Given: a corpus whose item was edited, or a route that is not all Codex or has too many
// candidates / When: it is checked / Then: it is refused before anything is sent
#[test]
fn the_preflight_refuses_anything_but_the_approved_plan() {
    let corpus: Value = serde_json::from_str(CORPUS).unwrap();

    let mut edited = corpus.clone();
    edited["cases"][0]["payload"]["context"]["run_verification"]["view"]["merge_state_status"] =
        json!("DIRTY");
    assert!(
        preflight(&two_profiles(), &edited)
            .unwrap_err()
            .to_string()
            .contains("differs from the production item")
    );

    let mut invented = corpus.clone();
    invented["cases"][2]["payload"]["context"]["run_verification"] =
        corpus["cases"][0]["payload"]["context"]["run_verification"].clone();
    assert!(preflight(&two_profiles(), &invented).is_err());

    let other_type = config_with(&[
        ("codex-personal", config::ProviderTypeConfig::OpenAiCodex),
        ("codex-work", config::ProviderTypeConfig::OpenAiCompatible),
    ]);
    assert!(
        preflight(&other_type, &corpus)
            .unwrap_err()
            .to_string()
            .contains("not an openai-codex profile")
    );

    let three = config_with(&[
        ("a", config::ProviderTypeConfig::OpenAiCodex),
        ("b", config::ProviderTypeConfig::OpenAiCodex),
        ("c", config::ProviderTypeConfig::OpenAiCodex),
    ]);
    assert!(
        preflight(&three, &corpus)
            .unwrap_err()
            .to_string()
            .contains("more than 5")
    );
}

// Given: each proxy variable in turn / When: the environment is checked / Then: any one is found,
// and none is not
#[test]
fn every_proxy_variable_stops_the_measurement() {
    assert_eq!(proxy_variable(|_| false), None);
    for name in PROXY_VARIABLES {
        assert_eq!(proxy_variable(|candidate| candidate == name), Some(name));
    }
}

// Given: proxy variables that name a dead address, as on a development host / When: the
// credential recovery test runs / Then: it still passes, because its body runs where loopback is
// not routed through them
#[test]
fn the_rig_tests_do_not_depend_on_the_proxy_variables_of_the_host() {
    let output = child_test(
        "a_credential_recovery_does_not_resend",
        PROXY_VARIABLES.map(|name| (name, Some("http://127.0.0.1:9"))),
    );
    let text = output_text(&output);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}"
    );
}
