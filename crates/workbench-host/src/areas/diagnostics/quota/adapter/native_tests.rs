//! Exercise real native HTTP decoding and the diagnostics adapter, not a fake fetch.
use super::*;
use crate::areas::diagnostics::quota::QuotaBasis;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use providers::provider::codex::tokens::{CodexTokenStore, InMemoryTokenStore, TokenBundle};
use sandbox::CredentialStore;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

fn assert_unknown_first(windows: &[QuotaWindow]) {
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].remaining_basis_points, None);
    assert!(windows[0].resets_at_ms.is_some());
    assert_eq!(windows[1].remaining_basis_points, Some(7500));
    assert!(serde_json::to_value(windows).unwrap()[0]["remaining_basis_points"].is_null());
}

#[tokio::test]
async fn codex_native_percentage_anomalies_keep_windows_and_other_values() {
    for used in [
        json!(-0.1),
        json!(100.1),
        json!("NaN"),
        json!("inf"),
        json!("-inf"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .and(header("authorization", "Bearer fixture-access"))
            .and(header("chatgpt-account-id", "fixture-account"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rate_limit": {
                    "primary_window": {
                        "used_percent": used, "limit_window_seconds": 18000, "reset_at": 2000000000
                    },
                    "secondary_window": {
                        "used_percent": 25, "limit_window_seconds": 604800, "reset_at": 2000600000
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let store = Arc::new(InMemoryTokenStore::new());
        let claims = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&json!({
                "exp": 4000000000_u64,
                "https://api.openai.com/auth": {"chatgpt_account_id": "fixture-account"}
            }))
            .unwrap(),
        );
        store
            .save(&TokenBundle {
                access_token: "fixture-access".into(),
                refresh_token: "fixture-refresh".into(),
                id_token: format!("e30.{claims}.sig"),
            })
            .unwrap();
        let mut native = Native::Codex(Box::new(
            CodexQuotaClient::new_for_account(
                QuotaConfig {
                    wham_endpoint: format!("{}/usage", server.uri()),
                    auth_base_url: server.uri(),
                    ..Default::default()
                },
                store,
            )
            .unwrap(),
        ));
        let windows = native.fetch().await.unwrap().windows;
        assert_unknown_first(&windows);
        assert_eq!(windows[0].duration_seconds, Some(18000));
    }
}

#[tokio::test]
async fn claude_native_percentage_anomalies_do_not_remove_windows() {
    use providers::provider::claude::{ClaudeTokenBundle, InMemoryClaudeTokenStore};
    for used in [
        json!(-0.1),
        json!(100.1),
        json!("NaN"),
        json!("inf"),
        json!("-inf"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "five_hour": {"utilization": used, "resets_at": "2033-05-18T03:33:20Z"},
                "seven_day": {"utilization": 25}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let store = Arc::new(InMemoryClaudeTokenStore::new());
        store
            .save(&ClaudeTokenBundle {
                access_token: "fixture-access".into(),
                refresh_token: "fixture-refresh".into(),
                expires_at: u64::MAX,
                account_id: None,
                email: None,
                org_id: None,
                org_name: None,
            })
            .unwrap();
        let mut native = Native::Claude(
            ClaudeQuotaClient::new(&server.uri(), Duration::from_secs(10)).unwrap(),
            ClaudeOAuthClient::new(ClaudeOAuthConfig {
                token_url: format!("{}/token", server.uri()),
                ..Default::default()
            })
            .unwrap(),
            store,
        );
        assert_unknown_first(&native.fetch().await.unwrap().windows);
    }
}

#[tokio::test]
async fn cursor_native_percentage_anomalies_keep_legacy_and_unified_windows() {
    use providers::provider::cursor::{CursorTokenBundle, InMemoryCursorTokenStore};
    for used in [
        json!(-0.1),
        json!(100.1),
        json!("NaN"),
        json!("inf"),
        json!("-inf"),
    ] {
        for unified in [false, true] {
            let server = MockServer::start().await;
            let body = if unified {
                json!({"membershipType": "unified_pro", "individualUsage": {
                    "plan": {"limit": 100, "totalPercentUsed": used},
                    "onDemand": {"limit": 100, "used": 25}
                }})
            } else {
                json!({"billingCycleEnd": 2000000000, "individualUsage": {
                    "plan": {"autoPercentUsed": used, "apiPercentUsed": 25}
                }})
            };
            Mock::given(method("GET"))
                .and(path("/summary"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/auth/usage"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
                .expect(1)
                .mount(&server)
                .await;
            if unified {
                Mock::given(method("POST"))
                    .and(path("/aiserver.v1.DashboardService/GetPlanInfo"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "planInfo": {"includedUsageResetsAt": 2000000000}
                    })))
                    .expect(1)
                    .mount(&server)
                    .await;
            }
            let store = Arc::new(InMemoryCursorTokenStore::new());
            store
                .save(&CursorTokenBundle {
                    access_token: "fixture-access".into(),
                    refresh_token: "fixture-refresh".into(),
                    expires_at: u64::MAX,
                    api_key: None,
                    account_id: Some("fixture-account".into()),
                    email: None,
                })
                .unwrap();
            let mut native = Native::Cursor(
                CursorQuotaClient::new(CursorQuotaConfig {
                    base_url: server.uri(),
                    summary_url: format!("{}/summary", server.uri()),
                })
                .unwrap(),
                CursorOAuthClient::new(CursorOAuthConfig {
                    login_url: server.uri(),
                    poll_url: server.uri(),
                    token_url: server.uri(),
                    api_key_url: server.uri(),
                    profile_url: server.uri(),
                })
                .unwrap(),
                store,
            );
            let fetched = native.fetch().await.unwrap();
            assert_unknown_first(&fetched.windows);
            // Cursor windows are shown only: nothing about them fixes a period and scope.
            assert_eq!(
                fetched.basis,
                QuotaBasis {
                    used_bp: None,
                    used_unknown: true,
                    balance_cents: None
                }
            );
        }
    }
}

async fn kimi_windows(body: Value) -> Result<Vec<QuotaWindow>, QuotaIssue> {
    kimi_fetched(body).await.map(|fetched| fetched.windows)
}

async fn kimi_fetched(body: Value) -> Result<Fetched, QuotaIssue> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/usages"))
        .and(header("authorization", "Bearer fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(sandbox::FileCredentialStore::open(dir.path()).unwrap());
    store
        .set("fixture", &"fixture-key".to_owned().into())
        .unwrap();
    let mut native = Native::Kimi(
        KimiQuotaClient::new(&server.uri(), Duration::from_secs(10)).unwrap(),
        CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "fixture".into(),
        },
        store,
    );
    native.fetch().await
}

#[tokio::test]
async fn kimi_native_percentage_anomalies_keep_named_and_legacy_windows() {
    for used in [
        json!(-0.1),
        json!(100.1),
        json!("NaN"),
        json!("inf"),
        json!("-inf"),
    ] {
        let named = kimi_windows(json!({"usages": {
            "limit_5h": {"used_ratio": used, "reset_time": "2033-05-18T03:33:20Z"},
            "limit_7d": {"used_ratio": 25}
        }}))
        .await
        .unwrap();
        assert_unknown_first(&named);
        let legacy = kimi_windows(json!({"limits": [
            {"window": {"duration": 5, "timeUnit": "TIME_UNIT_HOUR"},
             "detail": {"limit": 100, "used": used, "resetTime": "2033-05-18T03:33:20Z"}},
            {"window": {"duration": 7, "timeUnit": "TIME_UNIT_DAY"},
             "detail": {"limit": 100, "used": 25}}
        ]}))
        .await
        .unwrap();
        assert_unknown_first(&legacy);
    }
    // Do not broaden tolerance to malformed reset metadata or contradictory counts.
    for malformed in [
        json!({"usages": {"limit_5h": {"used_ratio": -1, "reset_time": "invalid"}}}),
        json!({"usage": {"limit": 100, "used": 10, "remaining": 20}}),
    ] {
        assert_eq!(
            kimi_windows(malformed).await.unwrap_err().code,
            QuotaIssueCode::Protocol
        );
    }
}

fn gateway_profile(
    kind: QuotaProvider,
    base_url: &str,
    credential: CredentialRefConfig,
) -> Profile {
    Profile {
        rules: Default::default(),
        management_credential: None,
        status_bar: true,
        name: "gateway".into(),
        kind,
        base_url: base_url.into(),
        credential,
    }
}

fn keyring_store(secret: &str) -> (tempfile::TempDir, Arc<dyn sandbox::CredentialStore>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(sandbox::FileCredentialStore::open(dir.path()).unwrap());
    store.set("fixture", &secret.to_owned().into()).unwrap();
    (dir, store)
}

fn fixture_credential() -> CredentialRefConfig {
    CredentialRefConfig::Keyring {
        service: "evorch".into(),
        account: "fixture".into(),
    }
}

async fn gateway_fetch(
    kind: QuotaProvider,
    route: &str,
    base_path: &str,
    response: ResponseTemplate,
) -> (Result<Vec<QuotaWindow>, QuotaIssue>, MockServer) {
    let (result, server) = gateway_full(kind, route, base_path, response).await;
    (result.map(|fetched| fetched.windows), server)
}

async fn gateway_full(
    kind: QuotaProvider,
    route: &str,
    base_path: &str,
    response: ResponseTemplate,
) -> (Result<Fetched, QuotaIssue>, MockServer) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("authorization", "Bearer fixture-key"))
        .respond_with(response)
        .mount(&server)
        .await;
    let (_dir, store) = keyring_store("fixture-key");
    let mut backend = create(
        &gateway_profile(
            kind,
            &format!("{}{base_path}", server.uri()),
            fixture_credential(),
        ),
        store,
    )
    .unwrap();
    (backend.fetch().await, server)
}

fn go_body() -> Value {
    json!({"usage": {
        "rolling": {"status": "ok", "percent": 30, "resetsAt": "2026-11-21T15:00:00.000Z"},
        "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-11-23T00:00:00.000Z"},
        "monthly": {"status": "ok", "percent": 50, "resetsAt": "2026-12-01T00:00:00.000Z"}
    }})
}

fn neuralwatt_body() -> Value {
    json!({
        "balance": {"credits_remaining_usd": 32.6774},
        "subscription": {
            "current_period_start": "2026-04-11T05:05:25Z",
            "current_period_end": "2026-05-11T05:05:25Z",
            "kwh_included": 20.0, "kwh_remaining": 6.0977, "in_overage": false
        },
        "daily_free_energy": {"kwh_included": 0.15, "kwh_remaining": 0.1079, "reset_at": "2026-04-17T00:00:00Z"}
    })
}

#[tokio::test]
async fn opencode_go_native_windows_follow_the_fixed_vocabulary() {
    let (windows, _server) = gateway_fetch(
        QuotaProvider::OpencodeGo,
        "/inference/go/v1/usage",
        "/inference/go",
        ResponseTemplate::new(200).set_body_json(go_body()),
    )
    .await;
    let windows = windows.unwrap();
    assert_eq!(
        windows
            .iter()
            .map(|w| (
                w.id.as_str(),
                w.label.as_str(),
                w.remaining_basis_points,
                w.resets_at_ms,
                w.duration_seconds
            ))
            .collect::<Vec<_>>(),
        [
            (
                "rolling",
                "5h",
                Some(7000),
                Some(1_795_273_200_000),
                Some(18_000)
            ),
            (
                "weekly",
                "Weekly",
                Some(0),
                Some(1_795_392_000_000),
                Some(604_800)
            ),
            (
                "monthly",
                "Monthly",
                Some(5000),
                Some(1_796_083_200_000),
                None
            ),
        ]
    );
    ProviderQuotas {
        profiles: vec![ProviderQuota {
            hidden_from_status_bar: false,
            routing: None,
            profile: "gateway".into(),
            provider: QuotaProvider::OpencodeGo,
            state: QuotaState::Ready,
            fetched_at_ms: Some(1),
            windows,
            issue: None,
        }],
    }
    .validate()
    .expect("a mapped snapshot satisfies the wire contract");
}

#[tokio::test]
async fn neuralwatt_native_windows_carry_amounts_and_only_the_balance_has_no_ratio() {
    let (windows, _server) = gateway_fetch(
        QuotaProvider::Neuralwatt,
        "/v1/quota",
        "/v1",
        ResponseTemplate::new(200).set_body_json(neuralwatt_body()),
    )
    .await;
    let windows = windows.unwrap();
    assert_eq!(
        windows
            .iter()
            .map(|w| (
                w.id.as_str(),
                w.label.as_str(),
                w.remaining_basis_points,
                w.duration_seconds,
                w.usage_label.as_deref()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "subscription",
                "Subscription",
                Some(3049),
                Some(2_592_000),
                Some("6.0977 / 20 kWh remaining")
            ),
            (
                "daily_free_energy",
                "Daily free",
                Some(7193),
                Some(86_400),
                Some("0.1079 / 0.15 kWh remaining")
            ),
            ("balance", "Balance", None, None, Some("$32.68 remaining")),
        ]
    );
    assert_eq!(windows[2].resets_at_ms, None);
}

#[tokio::test]
async fn extreme_numbers_never_make_the_whole_quota_reply_invalid() {
    let (windows, _server) = gateway_fetch(
        QuotaProvider::Neuralwatt,
        "/v1/quota",
        "/v1",
        ResponseTemplate::new(200).set_body_json(json!({
            "subscription": {
                "current_period_start": "2026-04-11T05:05:25Z",
                "current_period_end": "2026-04-11T05:05:25Z",
                "kwh_included": 1.0, "kwh_remaining": 5.0, "in_overage": false
            },
            "daily_free_energy": {"kwh_included": 1e308, "kwh_remaining": 1e308, "reset_at": "2026-04-17T00:00:00Z"}
        })),
    )
    .await;
    let windows = windows.unwrap();
    ProviderQuotas {
        profiles: vec![ProviderQuota {
            hidden_from_status_bar: false,
            routing: None,
            profile: "gateway".into(),
            provider: QuotaProvider::Neuralwatt,
            state: QuotaState::Ready,
            fetched_at_ms: Some(1),
            windows,
            issue: None,
        }],
    }
    .validate()
    .expect("inconsistent amounts leave ratios unknown instead of invalid");
}

#[tokio::test]
async fn gateway_http_errors_keep_their_status_and_403_is_not_a_login_request() {
    for (status, expected) in [
        (
            401_u16,
            QuotaIssue {
                code: QuotaIssueCode::ReauthenticationRequired,
                http_status: None,
            },
        ),
        (
            403,
            QuotaIssue {
                code: QuotaIssueCode::Http,
                http_status: Some(403),
            },
        ),
        (
            429,
            QuotaIssue {
                code: QuotaIssueCode::Http,
                http_status: Some(429),
            },
        ),
        (
            500,
            QuotaIssue {
                code: QuotaIssueCode::Http,
                http_status: Some(500),
            },
        ),
    ] {
        for (kind, route, base) in [
            (QuotaProvider::OpencodeGo, "/v1/usage", ""),
            (QuotaProvider::Neuralwatt, "/quota", ""),
        ] {
            let (result, server) = gateway_fetch(
                kind,
                route,
                base,
                ResponseTemplate::new(status).set_body_string("secret-upstream-body"),
            )
            .await;
            assert_eq!(result.unwrap_err(), expected, "{kind:?} {status}");
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }
    let (result, _server) = gateway_fetch(
        QuotaProvider::OpencodeGo,
        "/v1/usage",
        "",
        ResponseTemplate::new(200).set_body_string("{broken"),
    )
    .await;
    assert_eq!(result.unwrap_err().code, QuotaIssueCode::Protocol);
}

#[tokio::test]
async fn a_missing_credential_is_reported_without_any_request() {
    for kind in [QuotaProvider::OpencodeGo, QuotaProvider::Neuralwatt] {
        let server = MockServer::start().await;
        let (_dir, store) = keyring_store("unused");
        let mut backend = create(
            &gateway_profile(
                kind,
                &server.uri(),
                CredentialRefConfig::Env {
                    var: "EVORCH_TEST_ABSENT_GATEWAY_KEY".into(),
                },
            ),
            store,
        )
        .unwrap();
        assert_eq!(
            backend.fetch().await.unwrap_err().code,
            QuotaIssueCode::Credentials
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

// Given: a reset time with a fraction of a second, from either gateway
// When: the window is mapped to the wire
// Then: the milliseconds survive, they are not cut to the second
#[tokio::test]
async fn a_reset_time_keeps_its_milliseconds() {
    let (go, _go_server) = gateway_fetch(
        QuotaProvider::OpencodeGo,
        "/inference/go/v1/usage",
        "/inference/go",
        ResponseTemplate::new(200).set_body_json(json!({"usage": {
            "rolling": {"percent": 30, "resetsAt": "2026-11-21T15:00:00.123Z"}
        }})),
    )
    .await;
    assert_eq!(go.unwrap()[0].resets_at_ms, Some(1_795_273_200_123));
    let (nw, _nw_server) = gateway_fetch(
        QuotaProvider::Neuralwatt,
        "/v1/quota",
        "/v1",
        ResponseTemplate::new(200).set_body_json(json!({
            "daily_free_energy": {"kwh_included": 0.15, "kwh_remaining": 0.1,
                "reset_at": "2026-04-17T00:00:00.5Z"}
        })),
    )
    .await;
    assert_eq!(nw.unwrap()[0].resets_at_ms, Some(1_776_384_000_500));
}

// Given: a gateway answer whose window has the wrong type
// When: the profile is fetched
// Then: it is a protocol issue, which keeps the last good value as stale
#[tokio::test]
async fn a_window_of_the_wrong_type_is_a_protocol_issue_not_an_empty_answer() {
    for (kind, route, base, body) in [
        (
            QuotaProvider::Neuralwatt,
            "/v1/quota",
            "/v1",
            json!({"subscription": [], "balance": null}),
        ),
        (
            QuotaProvider::OpencodeGo,
            "/inference/go/v1/usage",
            "/inference/go",
            json!({"usage": {"rolling": "70%"}}),
        ),
    ] {
        let (result, _server) = gateway_fetch(
            kind,
            route,
            base,
            ResponseTemplate::new(200).set_body_json(body),
        )
        .await;
        assert_eq!(
            result.unwrap_err().code,
            QuotaIssueCode::Protocol,
            "{kind:?}"
        );
    }
}

// Given: a subscription profile on the offline agent-sdk backend with stored credentials
// When: quota is configured, started and reloaded
// Then: no quota request and no refresh is ever sent; a native profile is queried
mod agent_sdk_profiles {
    use super::*;
    use crate::areas::diagnostics::quota::{Parts, Quotas, profiles};
    use crate::bootstrap::restart::HostRestartGate;
    use config::{
        ProviderBackendConfig, ProviderProfileConfig, ProviderTypeConfig,
        types::AgentSdkOfflineMock,
    };
    use providers::provider::claude::ClaudeTokenBundle;
    use std::sync::Mutex;
    use tokio::sync::{mpsc, watch};

    fn backend() -> Option<ProviderBackendConfig> {
        Some(ProviderBackendConfig::AgentSdk {
            offline_mock: Some(AgentSdkOfflineMock {
                bundle: "/nix/store/fixture-bridge".into(),
                address: "127.0.0.1:9".parse().unwrap(),
                ca_file: "/nonexistent/ca.pem".into(),
            }),
            live: None,
            max_resident_sessions: None,
        })
    }

    fn config_of(server: &str, backend: Option<ProviderBackendConfig>) -> config::Config {
        let mut config = config::Config::default();
        config.providers.insert(
            "work".into(),
            ProviderProfileConfig {
                provider_type: ProviderTypeConfig::AnthropicSubscription,
                base_url: server.into(),
                credential: fixture_credential(),
                backend,
                ..Default::default()
            },
        );
        config
    }

    /// A stored login that is still valid, so that even a wrong native path would
    /// not need the (real) refresh endpoint.
    fn stored_login() -> (tempfile::TempDir, Arc<dyn sandbox::CredentialStore>) {
        let bundle = ClaudeTokenBundle {
            access_token: "fixture-access".into(),
            refresh_token: "fixture-refresh".into(),
            expires_at: u64::MAX,
            account_id: None,
            email: None,
            org_id: None,
            org_name: None,
        };
        keyring_store(&serde_json::to_string(&bundle).unwrap())
    }

    async fn usage_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "five_hour": {"utilization": 10, "resets_at": "2033-05-18T03:33:20Z"},
                "seven_day": {"utilization": 25}
            })))
            .mount(&server)
            .await;
        server
    }

    struct Running {
        service: Quotas,
        tasks: crate::areas::AreaTasks,
        config: Arc<Mutex<config::Config>>,
        changed: watch::Sender<u64>,
        events: mpsc::UnboundedReceiver<()>,
        built: Arc<std::sync::atomic::AtomicUsize>,
        _dir: tempfile::TempDir,
    }

    fn start(config: config::Config) -> Running {
        let (_dir, store) = stored_login();
        let tasks = crate::areas::AreaTasks::new(tokio::runtime::Handle::current());
        let (events, announced) = mpsc::unbounded_channel();
        let (changed, updates) = watch::channel(0);
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let initial = profiles(&config);
        let config = Arc::new(Mutex::new(config));
        let load = config.clone();
        let counter = built.clone();
        let service = Quotas::new(Parts {
            rules: None,
            tasks: tasks.clone(),
            announce: Arc::new(move || {
                let _ = events.send(());
            }),
            initial,
            changed: updates,
            load: Arc::new(move || Some(profiles(&load.lock().unwrap()))),
            // The production backend builder: a native profile reaches its server.
            fetch: Arc::new(move |profile| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                create(profile, store.clone())
            }),
            gate: HostRestartGate::default(),
        })
        .unwrap();
        Running {
            service,
            tasks,
            config,
            changed,
            events: announced,
            built,
            _dir,
        }
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    async fn until_requests(server: &MockServer, count: usize) {
        for _ in 0..200 {
            if requests(server).await >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the server never saw {count} request(s)");
    }

    #[tokio::test]
    async fn a_native_subscription_profile_is_queried() {
        let server = usage_server().await;
        let running = start(config_of(
            &server.uri(),
            Some(ProviderBackendConfig::Native),
        ));
        running.service.get();
        until_requests(&server, 1).await;
        assert_eq!(running.built.load(std::sync::atomic::Ordering::SeqCst), 1);
        running.tasks.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_agent_sdk_profile_with_a_stored_login_sends_nothing() {
        let server = usage_server().await;
        let config = config_of(&server.uri(), backend());
        assert!(profiles(&config).is_empty());
        assert!(!config.providers["work"].quota_supported());
        assert!(!config.providers["work"].show_quota_enabled());
        let running = start(config);
        running.service.get();
        // No profile is eligible for a fetch (asserted on the source list above), so the
        // service has nothing to send; joining its tasks lets any pending work end first.
        running.tasks.shutdown().await.unwrap();
        assert_eq!(running.built.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(requests(&server).await, 0);
        assert!(running.service.snapshot().profiles.is_empty());
    }

    #[tokio::test]
    async fn switching_a_queried_profile_to_agent_sdk_leaves_no_old_fetch() {
        let server = usage_server().await;
        let mut running = start(config_of(
            &server.uri(),
            Some(ProviderBackendConfig::Native),
        ));
        running.service.get();
        until_requests(&server, 1).await;
        // The first answer is published.
        while running
            .service
            .snapshot()
            .profiles
            .iter()
            .all(|p| p.windows.is_empty())
        {
            running.events.recv().await.unwrap();
        }
        *running.config.lock().unwrap() = config_of(&server.uri(), backend());
        running.changed.send_modify(|n| *n += 1);
        while !running.service.snapshot().profiles.is_empty() {
            running.events.recv().await.unwrap();
        }
        assert!(profiles(&running.config.lock().unwrap()).is_empty());
        let seen = requests(&server).await;
        running.tasks.shutdown().await.unwrap();
        assert_eq!(requests(&server).await, seen, "no request after the switch");
        assert_eq!(running.built.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

async fn claude_fetched(body: Value) -> Fetched {
    use providers::provider::claude::{ClaudeTokenBundle, InMemoryClaudeTokenStore};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    let store = Arc::new(InMemoryClaudeTokenStore::new());
    store
        .save(&ClaudeTokenBundle {
            access_token: "fixture-access".into(),
            refresh_token: "fixture-refresh".into(),
            expires_at: u64::MAX,
            account_id: None,
            email: None,
            org_id: None,
            org_name: None,
        })
        .unwrap();
    let mut native = Native::Claude(
        ClaudeQuotaClient::new(&server.uri(), Duration::from_secs(10)).unwrap(),
        ClaudeOAuthClient::new(ClaudeOAuthConfig {
            token_url: format!("{}/token", server.uri()),
            ..Default::default()
        })
        .unwrap(),
        store,
    );
    native.fetch().await.unwrap()
}

fn basis(used_bp: Option<u16>, used_unknown: bool) -> QuotaBasis {
    QuotaBasis {
        used_bp,
        used_unknown,
        balance_cents: None,
    }
}

// Given: Kimi responses of each shape
// Then: only a window whose period is fixed by its structure is judged: a named one, a limit with a
//       known duration, and a legacy usage that matches a named 7-day reset uniquely; a legacy-only
//       usage is shown as "wk" but not judged, and neither is a limit that is merely named "wk"
#[tokio::test]
async fn kimi_judges_only_windows_whose_period_the_structure_fixes() {
    let shown_but_unjudged = kimi_fetched(json!({"usage": {"limit": 100, "used": 100}}))
        .await
        .unwrap();
    assert_eq!(shown_but_unjudged.windows[0].label, "wk");
    assert_eq!(
        shown_but_unjudged.windows[0].remaining_basis_points,
        Some(0)
    );
    assert_eq!(shown_but_unjudged.basis, basis(None, true));

    let named = kimi_fetched(json!({"usages": {
        "limit_7d": {"used_ratio": 95, "reset_time": "2033-05-18T03:33:20Z"}
    }}))
    .await
    .unwrap();
    assert_eq!(named.basis, basis(Some(9500), false));

    let by_duration = kimi_fetched(json!({"limits": [
        {"window": {"duration": 5, "timeUnit": "TIME_UNIT_HOUR"}, "detail": {"limit": 100, "used": 40}}
    ]}))
    .await
    .unwrap();
    assert_eq!(by_duration.basis, basis(Some(4000), false));

    let by_name = kimi_fetched(json!({"limits": [
        {"name": "wk", "window": {"duration": 1, "timeUnit": "TIME_UNIT_MONTH"}, "detail": {"limit": 100, "used": 100}}
    ]}))
    .await
    .unwrap();
    assert_eq!(by_name.windows.len(), 1);
    assert_eq!(by_name.basis, basis(None, true));

    let matched = kimi_fetched(json!({
        "usages": {
            "limit_5h": {"used_ratio": 10, "reset_time": "2033-05-18T03:33:20Z"},
            "limit_7d": {"used_ratio": 0, "reset_time": "2033-05-20T00:00:00Z"}
        },
        "usage": {"limit": 100, "used": 97, "resetTime": "2033-05-20T00:00:00Z"}
    }))
    .await
    .unwrap();
    assert_eq!(matched.basis.used_bp, Some(9700));

    let without_reset = kimi_fetched(json!({
        "usages": {"limit_5h": {"used_ratio": 10, "reset_time": "2033-05-18T03:33:20Z"}},
        "usage": {"limit": 100, "used": 97}
    }))
    .await
    .unwrap();
    assert_eq!(
        without_reset.basis.used_bp,
        Some(1000),
        "an unmatched usage is not judged"
    );
}

// Given: Claude responses whose judged windows are only some of those it shows
// Then: model-scoped windows, other kinds and the model keys are shown but not judged; the
//       `api_limits` spelling is read; a window the display drops is still judged
#[tokio::test]
async fn claude_judges_unscoped_session_and_weekly_windows_only() {
    let scoped = claude_fetched(json!({"limits": [
        {"kind": "weekly", "percent": 99, "scope": {"model": {"id": "m"}}}
    ]}))
    .await;
    assert_eq!(scoped.windows.len(), 1);
    assert_eq!(scoped.basis, basis(None, true));

    let legacy_models = claude_fetched(json!({
        "seven_day_opus": {"utilization": 99},
        "five_hour": {"utilization": 20}
    }))
    .await;
    assert_eq!(legacy_models.basis, basis(Some(2000), false));

    let spelled = claude_fetched(json!({"api_limits": [
        {"kind": "session", "percent": 30, "scope": null},
        {"kind": "weekly", "percent": 88, "scope": {"model": null}}
    ]}))
    .await;
    assert_eq!(spelled.basis, basis(Some(8800), false));

    let crowded = claude_fetched(json!({"limits": [
        {"kind": "5h", "percent": 1},
        {"kind": "session", "percent": 96}
    ]}))
    .await;
    assert_eq!(
        crowded.basis.used_bp,
        Some(9600),
        "a display de-duplication does not hide it"
    );
}

// Given: a response with more windows than the display keeps, the judged and highest last
// Then: the shown windows are cut as before, and the basis still has the highest value
#[tokio::test]
async fn a_judged_window_past_the_display_limit_still_decides() {
    let mut entries: Vec<Value> = (0..9)
        .map(|n| json!({"kind": format!("other{n}"), "percent": 1}))
        .collect();
    entries.push(json!({"kind": "weekly", "percent": 97}));
    let claude = claude_fetched(json!({ "limits": entries })).await;
    assert_eq!(
        claude.windows.len(),
        MAX_QUOTA_WINDOWS - 1,
        "one place is kept for extra usage"
    );
    assert!(
        claude.windows.iter().all(|w| w.label != "7d"),
        "the judged window is not among the shown ones"
    );
    assert_eq!(claude.basis.used_bp, Some(9700));

    let ids = ["w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8"];
    let many: Vec<_> = (0..9)
        .map(|n| ApiKeyQuotaWindow {
            id: ids[n],
            label: ids[n],
            remaining_basis_points: Some(if n == 8 { 200 } else { 9000 }),
            resets_at: None,
            duration_seconds: None,
            usage_label: None,
            routing_basis: true,
            balance_cents: None,
        })
        .collect();
    let fetched = api_key_fetched(many);
    assert_eq!(fetched.windows.len(), MAX_QUOTA_WINDOWS);
    assert_eq!(fetched.basis, basis(Some(9800), false));
}

// Given: a Neuralwatt response that is in overage with a clear period (remaining 0 shown), and a balance
// Then: the usage is shown but never judged (C-02); the balance is the only thing a rule can judge on
#[tokio::test]
async fn neuralwatt_is_judged_on_its_balance_only() {
    let overage = |remaining: f64| {
        json!({
            "balance": {"credits_remaining_usd": remaining},
            "subscription": {
                "current_period_start": "2026-04-11T05:05:25Z",
                "current_period_end": "2026-05-11T05:05:25Z",
                "kwh_included": 20.0, "kwh_remaining": 0.0, "in_overage": true
            }
        })
    };
    for (remaining, cents) in [(4.99, 499), (5.0, 500), (-1.2, -120)] {
        let (result, _server) = gateway_full(
            QuotaProvider::Neuralwatt,
            "/v1/quota",
            "/v1",
            ResponseTemplate::new(200).set_body_json(overage(remaining)),
        )
        .await;
        let fetched = result.unwrap();
        assert_eq!(fetched.windows[0].remaining_basis_points, Some(0));
        assert_eq!(
            fetched.basis,
            QuotaBasis {
                used_bp: None,
                used_unknown: true,
                balance_cents: Some(cents)
            }
        );
        assert_eq!(
            fetched.windows.last().unwrap().usage_label.as_deref(),
            Some(&*format!(
                "{} remaining",
                providers::provider::format_usd_cents(cents)
            ))
        );
    }
    let (result, _server) = gateway_full(
        QuotaProvider::Neuralwatt,
        "/v1/quota",
        "/v1",
        ResponseTemplate::new(200)
            .set_body_json(json!({"balance": {"credits_remaining_usd": 1e308}})),
    )
    .await;
    assert_eq!(result.unwrap().basis.balance_cents, None);
}

// Given: OpenCode Go and Codex readings / Then: their judged windows are the fixed vocabulary
#[tokio::test]
async fn opencode_go_judges_its_three_windows() {
    let (result, _server) = gateway_full(
        QuotaProvider::OpencodeGo,
        "/inference/go/v1/usage",
        "/inference/go",
        ResponseTemplate::new(200).set_body_json(go_body()),
    )
    .await;
    assert_eq!(result.unwrap().basis, basis(Some(10_000), false));
}

fn openrouter_profile(base_url: &str, management: Option<CredentialRefConfig>) -> Profile {
    Profile {
        management_credential: management,
        ..gateway_profile(
            QuotaProvider::Openrouter,
            base_url,
            CredentialRefConfig::Keyring {
                service: "evorch".into(),
                account: "inference".into(),
            },
        )
    }
}

/// A store with the inference key and the Management key under different accounts.
fn openrouter_store() -> (tempfile::TempDir, Arc<dyn sandbox::CredentialStore>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(sandbox::FileCredentialStore::open(dir.path()).unwrap());
    store
        .set("inference", &"inference-fixture".to_owned().into())
        .unwrap();
    store
        .set("fixture", &"management-fixture".to_owned().into())
        .unwrap();
    store
        .set(
            "evorch-management-fixture",
            &"management-fixture".to_owned().into(),
        )
        .unwrap();
    (dir, store)
}

/// Names the Management destination for this thread's adapter until dropped.
struct ManagementDestination;

impl ManagementDestination {
    fn at(base: &str) -> Self {
        MANAGEMENT_BASE.with(|slot| *slot.borrow_mut() = Some(base.to_owned()));
        Self
    }
}

impl Drop for ManagementDestination {
    fn drop(&mut self) {
        MANAGEMENT_BASE.with(|slot| *slot.borrow_mut() = None);
    }
}

async fn authorizations(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            (
                request.url.path().to_owned(),
                request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect()
}

// Given: a profile with a Management key, whose inference route A and the Management destination B are
// separate servers / Then: the Management key reaches B's `/credits` and nothing reaches A; the balance
// is rounded to cents once, after the difference
#[tokio::test]
async fn openrouter_management_key_reads_credits_only_from_the_fixed_destination() {
    for (credits, usage, cents) in [(10.20, 5.20, 500), (10.006, 5.012, 499)] {
        // The key is under an account reserved for Management keys, the one the form stores it in.
        let management_ref = CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: "evorch-management-fixture".into(),
        };
        let inference = MockServer::start().await;
        let management = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/credits"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"data": {"total_credits": credits, "total_usage": usage}}),
                ),
            )
            .mount(&management)
            .await;
        let _destination = ManagementDestination::at(&management.uri());
        let (_dir, store) = openrouter_store();
        let mut backend = create(
            &openrouter_profile(&inference.uri(), Some(management_ref)),
            store,
        )
        .unwrap();

        let fetched = backend.fetch().await.unwrap();

        assert_eq!(
            fetched.basis.balance_cents,
            Some(cents),
            "{credits} - {usage}"
        );
        assert_eq!(fetched.windows.len(), 1);
        assert_eq!(fetched.windows[0].id, "balance");
        assert_eq!(
            authorizations(&management).await,
            [(
                "/credits".to_owned(),
                "Bearer management-fixture".to_owned()
            )]
        );
        assert!(inference.received_requests().await.unwrap().is_empty());
    }
}

// Given: a profile without a Management key / Then: the inference key reads `/key` from the profile's
// base URL, and the Management destination gets nothing; a null limit is no amount and a limit is cents
#[tokio::test]
async fn openrouter_without_a_management_key_reads_its_key_limit() {
    for (body, cents, windows) in [
        (
            json!({"data": {"limit": 10, "limit_remaining": 3.8}}),
            Some(380),
            1,
        ),
        (
            json!({"data": {"limit": null, "limit_remaining": null}}),
            None,
            0,
        ),
    ] {
        let inference = MockServer::start().await;
        let management = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&inference)
            .await;
        let _destination = ManagementDestination::at(&management.uri());
        let (_dir, store) = openrouter_store();
        let mut backend = create(
            &openrouter_profile(&format!("{}/api/v1", inference.uri()), None),
            store,
        )
        .unwrap();

        let fetched = backend.fetch().await.unwrap();

        assert_eq!(fetched.basis.balance_cents, cents);
        assert_eq!(fetched.windows.len(), windows);
        assert_eq!(
            authorizations(&inference).await,
            [(
                "/api/v1/key".to_owned(),
                "Bearer inference-fixture".to_owned()
            )]
        );
        assert!(management.received_requests().await.unwrap().is_empty());
    }
}

// Given: a Management destination that fails or redirects to the inference route / Then: the read
// fails, it does not fall back to `/key`, and the redirect is not followed
#[tokio::test]
async fn openrouter_management_failure_neither_falls_back_nor_follows_a_redirect() {
    for response in [
        ResponseTemplate::new(500),
        ResponseTemplate::new(200).set_body_string("not json"),
    ] {
        let inference = MockServer::start().await;
        let management = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/credits"))
            .respond_with(response)
            .mount(&management)
            .await;
        let _destination = ManagementDestination::at(&management.uri());
        let (_dir, store) = openrouter_store();
        let mut backend = create(
            &openrouter_profile(&inference.uri(), Some(fixture_credential())),
            store,
        )
        .unwrap();

        assert!(backend.fetch().await.is_err());
        assert!(inference.received_requests().await.unwrap().is_empty());
    }
    let inference = MockServer::start().await;
    let management = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/credits"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/credits", inference.uri())),
        )
        .mount(&management)
        .await;
    let _destination = ManagementDestination::at(&management.uri());
    let (_dir, store) = openrouter_store();
    let mut backend = create(
        &openrouter_profile(&inference.uri(), Some(fixture_credential())),
        store,
    )
    .unwrap();

    let issue = backend.fetch().await.unwrap_err();

    assert_eq!(issue.http_status, Some(302));
    assert!(inference.received_requests().await.unwrap().is_empty());
}

// Given: no test destination / Then: the production backend for a Management key goes to the official
// `/credits` URL only, whatever `base_url` says
#[test]
fn openrouter_production_management_destination_is_the_official_constant() {
    let client = management_client(Duration::from_secs(1)).unwrap();
    assert_eq!(
        client.endpoint(),
        providers::provider::openrouter_balance::OPENROUTER_MANAGEMENT_CREDITS_URL
    );
}
