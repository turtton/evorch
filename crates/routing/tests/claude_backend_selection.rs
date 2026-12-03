//! Which client a profile builds, and what it starts (ADR 0048, K1): only an
//! explicit `agent-sdk` backend on an `anthropic-subscription` profile can reach the
//! bridge; everything else builds the client it always built and starts no child.
#![cfg(target_os = "linux")]

use std::sync::Arc;

use providers::ChatRequest;
use providers::ProviderAuth;
use providers::provider::claude::{ClaudeTokenBundle, ClaudeTokenStore};
use routing::ProviderProfile;
use routing::factory::{CredentialStoreClaudeTokenStore, FactoryOptions, build_provider_client};
use sandbox::SpawnLedger;
use sandbox::credential::{CredentialStore, FileCredentialStore};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn parse(toml: &str) -> Result<config::ProviderProfileConfig, toml::de::Error> {
    toml::from_str(toml)
}

fn request() -> ChatRequest {
    serde_json::from_value(json!({"model":"claude-test","max_tokens":1024,
        "messages":[{"role":"user","content":[{"type":"text","text":"hello"}]}],
        "observation":{"run_id":"run-1"}}))
    .unwrap()
}

async fn endpoint() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"role":"assistant",
            "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1}})),
        )
        .mount(&server)
        .await;
    server
}

fn subscription(base_url: &str, backend: &str) -> config::ProviderProfileConfig {
    parse(&format!(
        r#"
type = "anthropic-subscription"
base_url = "{base_url}"
credential = {{ type = "keyring", service = "evorch", account = "claude" }}
models = ["claude-test"]
default_model = "claude-test"
{backend}
"#
    ))
    .unwrap()
}

#[tokio::test]
async fn no_selection_and_native_build_the_native_client_and_start_no_bridge() {
    let ledger = SpawnLedger::new();
    let work = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), work.path())
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn CredentialStore> =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    CredentialStoreClaudeTokenStore::new(store.clone(), "claude".into())
        .save(&ClaudeTokenBundle {
            access_token: "access".into(),
            refresh_token: "refresh".into(),
            expires_at: u64::MAX,
            account_id: Some("account".into()),
            email: None,
            org_id: None,
            org_name: None,
        })
        .unwrap();
    for backend in ["", r#"backend = { type = "native" }"#] {
        let server = endpoint().await;
        let config = subscription(&server.uri(), backend);
        let profile = ProviderProfile::try_from(("claude", &config)).unwrap();
        assert!(profile.backend.is_none(), "{backend:?}");
        let client = build_provider_client(
            &profile,
            store.clone(),
            None,
            &FactoryOptions {
                claude_installation_id_path: Some(directory.path().join("seed")),
                ..Default::default()
            },
        )
        .unwrap();
        client
            .send(&ProviderAuth::new(""), &request())
            .await
            .unwrap();
        // The native transport (OAuth bearer) answered; the request left no child behind.
        let seen = server.received_requests().await.unwrap();
        assert_eq!(seen.len(), 1, "{backend:?}");
        assert!(seen[0].headers.contains_key("authorization"));
    }
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
}

#[tokio::test]
async fn an_api_key_profile_never_starts_a_bridge() {
    let ledger = SpawnLedger::new();
    let work = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), work.path())
        .unwrap();
    let server = endpoint().await;
    let config = parse(&format!(
        r#"
type = "anthropic"
base_url = "{}"
models = ["claude-test"]
default_model = "claude-test"
"#,
        server.uri()
    ))
    .unwrap();
    let profile = ProviderProfile::try_from(("claude-api", &config)).unwrap();
    assert!(profile.backend.is_none());
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn CredentialStore> =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let client = build_provider_client(&profile, store, None, &FactoryOptions::default()).unwrap();
    client
        .send(&ProviderAuth::new("api-key"), &request())
        .await
        .unwrap();
    let seen = server.received_requests().await.unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].headers.contains_key("x-api-key"));
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
}

#[test]
fn a_backend_on_any_other_profile_is_a_configuration_error() {
    for provider in [
        "anthropic",
        "openai",
        "openai-codex",
        "cursor",
        "kimi-subscription",
    ] {
        let error = parse(&format!(
            r#"
type = "{provider}"
backend = {{ type = "native" }}
"#
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("anthropic-subscription"),
            "{provider}: {error}"
        );
    }
}

#[test]
fn the_sdk_backend_is_reachable_only_through_a_loopback_nix_store_mock() {
    let sdk = |address: &str, bundle: &str| {
        parse(&format!(
            r#"
type = "anthropic-subscription"
backend = {{ type = "agent-sdk", offline_mock = {{ bundle = "{bundle}", address = "{address}", ca_file = "/ca.pem" }} }}
"#
        ))
    };
    let ok = sdk("127.0.0.1:9", "/nix/store/x-bridge").unwrap();
    assert!(ok.backend.as_ref().unwrap().is_agent_sdk());
    let profile = ProviderProfile::try_from(("sdk", &ok)).unwrap();
    assert!(profile.backend.is_some());
    // An address that is not loopback, or a bundle outside the Nix store, is refused at
    // load: a configuration cannot point the backend at a real service.
    assert!(sdk("203.0.113.5:443", "/nix/store/x-bridge").is_err());
    assert!(sdk("127.0.0.1:9", "/home/me/bridge").is_err());
    // `offline_mock` is required; no field spells "talk to the real service".
    assert!(
        parse(
            r#"
type = "anthropic-subscription"
backend = { type = "agent-sdk" }
"#
        )
        .is_err()
    );
}

#[tokio::test]
async fn a_selected_sdk_backend_starts_nothing_until_a_run_uses_it() {
    let ledger = SpawnLedger::new();
    let work = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), work.path())
        .unwrap();
    let config = parse(
        r#"
type = "anthropic-subscription"
models = ["claude-test"]
default_model = "claude-test"
backend = { type = "agent-sdk", offline_mock = { bundle = "/nix/store/x-bridge", address = "127.0.0.1:9", ca_file = "/ca.pem" } }
"#,
    )
    .unwrap();
    let profile = ProviderProfile::try_from(("sdk", &config)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn CredentialStore> =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let _client = build_provider_client(&profile, store, None, &FactoryOptions::default()).unwrap();
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
}
