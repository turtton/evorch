//! Exercise real native HTTP decoding and the diagnostics adapter, not a fake fetch.
use super::*;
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
        let windows = native.fetch().await.unwrap();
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
        assert_unknown_first(&native.fetch().await.unwrap());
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
            assert_unknown_first(&native.fetch().await.unwrap());
        }
    }
}

async fn kimi_windows(body: Value) -> Result<Vec<QuotaWindow>, QuotaIssue> {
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
