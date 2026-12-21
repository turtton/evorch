//! Which client a profile builds, and what it starts (ADR 0048, K1): only an
//! explicit `agent-sdk` backend on an `anthropic-subscription` profile can reach the
//! bridge; everything else builds the client it always built and starts no child.
#![cfg(any(target_os = "linux", windows))]

use std::sync::Arc;

use providers::ChatRequest;
use providers::ProviderAuth;
use routing::ProviderProfile;
use routing::factory::{FactoryOptions, build_provider_client};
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

#[cfg(target_os = "linux")]
fn request_with(extra: serde_json::Value) -> ChatRequest {
    let mut body = json!({"model":"claude-test","max_tokens":1024,
        "messages":[{"role":"user","content":[{"type":"text","text":"hello"}]}],
        "observation":{"run_id":"run-1"}});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    serde_json::from_value(body).unwrap()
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
    assert!(profile.new_run_backend.is_none() && profile.sdk_setup.is_none());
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
backend = {{ type = "agent-sdk" }}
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

#[cfg(target_os = "linux")]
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
    assert!(profile.sdk_setup.is_some());
    assert_eq!(
        profile.new_run_backend,
        Some(config::SubscriptionBackend::AgentSdk)
    );
    // An address that is not loopback, or a bundle outside the Nix store, is refused at
    // load: a configuration cannot point the backend at a real service.
    assert!(sdk("203.0.113.5:443", "/nix/store/x-bridge").is_err());
    assert!(sdk("127.0.0.1:9", "/home/me/bridge").is_err());
    // No field spells "talk to the real service": a backend without a launch of its own takes it
    // from the sign-in, so it carries no mock and no setup of its own.
    let bare = parse(
        r#"
type = "anthropic-subscription"
backend = { type = "agent-sdk" }
"#,
    )
    .unwrap();
    let profile = ProviderProfile::try_from(("bare", &bare)).unwrap();
    assert!(!profile.backend_explicit && profile.sdk_setup.is_none());
    assert_eq!(
        profile.new_run_backend,
        Some(config::SubscriptionBackend::AgentSdk)
    );
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
const ACCOUNT: &str = "acct-0123456789abcdef0123456789abcdef";

// Given: the profiles that name a live launch, with and without the other launch, an
//        account that is not a digest, a store that is not an absolute path, and an
//        address for the official hosts
// When: they are loaded and a client is built
// Then: exactly the one with the live launch alone, a Nix-store bundle, an absolute store and
//       an account digest loads and builds, starting no child; nothing the file can say
//       redirects it, and a profile that is not a subscription cannot carry it
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_live_launch_is_chosen_alone_with_a_store_and_the_account_it_is_bound_to() {
    let live = |fields: &str| {
        parse(&format!(
            r#"
type = "anthropic-subscription"
models = ["claude-test"]
default_model = "claude-test"
backend = {{ type = "agent-sdk", {fields} }}
"#
        ))
    };
    let own = format!(
        r#"live = {{ bundle = "/nix/store/x-bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}" }}"#
    );
    let ledger = SpawnLedger::new();
    let work = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), work.path())
        .unwrap();
    let config = live(&own).unwrap();
    let profile = ProviderProfile::try_from(("sdk-live", &config)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn CredentialStore> =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let _client = build_provider_client(&profile, store, None, &FactoryOptions::default()).unwrap();
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);

    let mock = r#"offline_mock = { bundle = "/nix/store/x-bridge", address = "127.0.0.1:9", ca_file = "/ca.pem" }"#;
    for (case, fields) in [
        ("both launches", format!("{own}, {mock}")),
        (
            "a bundle outside the store",
            format!(
                r#"live = {{ bundle = "/home/me/bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}" }}"#
            ),
        ),
        (
            "a relative store",
            format!(
                r#"live = {{ bundle = "/nix/store/x-bridge", store = "auth", expected_account = "{ACCOUNT}" }}"#
            ),
        ),
        (
            "an e-mail as the account",
            r#"live = { bundle = "/nix/store/x-bridge", store = "/private/sdk/auth", expected_account = "me@example.com" }"#
                .to_owned(),
        ),
        (
            "no account",
            r#"live = { bundle = "/nix/store/x-bridge", store = "/private/sdk/auth" }"#.to_owned(),
        ),
        (
            "an address for the official hosts",
            format!(
                r#"live = {{ bundle = "/nix/store/x-bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}", address = "127.0.0.1:9" }}"#
            ),
        ),
        (
            "a CA file",
            format!(
                r#"live = {{ bundle = "/nix/store/x-bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}", ca_file = "/ca.pem" }}"#
            ),
        ),
    ] {
        assert!(live(&fields).is_err(), "{case} must not load");
    }
    // The launch belongs to the subscription profile only.
    let api = parse(&format!(
        r#"
type = "anthropic"
backend = {{ type = "agent-sdk", {own} }}
"#
    ));
    assert!(api.is_err(), "an API-key profile cannot carry the launch");
}

fn compose(
    name: &str,
    config: &config::ProviderProfileConfig,
    store: Arc<dyn CredentialStore>,
) -> routing::ComposedProvider {
    routing::compose_provider(
        name,
        config,
        &store,
        None,
        &routing::MapEnv::default(),
        &FactoryOptions::default(),
    )
    .unwrap()
}

fn credential_store(directory: &std::path::Path) -> Arc<dyn CredentialStore> {
    Arc::new(FileCredentialStore::open(directory.join("credentials")).unwrap())
}

// Given: a subscription profile that names no backend and gives no launch for the SDK
// When: it is composed and its client is asked to serve a request
// Then: composing succeeds, new runs select the SDK, and the SDK side refuses with what is
//       missing and says so as a set-up problem (so a run is refused before it starts); the
//       refusal reached no service and left no child, and nothing fell back
#[tokio::test]
async fn an_unset_backend_selects_the_sdk_and_refuses_without_a_launch_instead_of_falling_back() {
    let ledger = SpawnLedger::new();
    let work = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), work.path())
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = credential_store(directory.path());
    let server = endpoint().await;
    let config = subscription(&server.uri(), "");
    assert_eq!(
        config.new_run_backend(),
        Some(config::SubscriptionBackend::AgentSdk)
    );
    assert!(
        !config.quota_supported(),
        "the SDK profile starts no quota fetch"
    );
    let composed = compose("claude", &config, store);
    let auth = ProviderAuth::new("");

    let refused = composed
        .client_for(Some(config::SubscriptionBackend::AgentSdk))
        .send(&auth, &request())
        .await
        .unwrap_err()
        .to_string();
    assert!(!refused.contains("native"), "{refused}");
    let sdk = composed.client_for(Some(config::SubscriptionBackend::AgentSdk));
    assert!(
        refused.contains(&sdk.setup_readiness().unwrap_err().reason),
        "{refused}"
    );
    assert_eq!(
        refused,
        format!(
            "request failed: {}",
            event_bus::setup_required::run_refusal(&sdk.setup_readiness().unwrap_err().reason)
        )
    );
    // The profile's own client is the one a new run uses: the same refusal.
    assert!(composed.client.send(&auth, &request()).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 0);

    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
}

// Given: the profiles with `sdk_live` and no backend, and with an explicit SDK backend that also
//        names `sdk_live`
// When: they are loaded
// Then: `sdk_live` alone selects the SDK for new runs; naming the launch twice, or on another
//       profile type, is refused
#[cfg(target_os = "linux")]
#[test]
fn sdk_live_is_the_launch_of_an_unset_backend_and_never_overrides_an_explicit_one() {
    let live = format!(
        r#"sdk_live = {{ bundle = "/nix/store/x-bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}" }}"#
    );
    let loaded = |backend: &str| {
        parse(&format!(
            r#"
type = "anthropic-subscription"
models = ["claude-test"]
default_model = "claude-test"
{backend}
{live}
"#
        ))
    };
    let unset = loaded("").unwrap();
    assert_eq!(
        unset.new_run_backend(),
        Some(config::SubscriptionBackend::AgentSdk)
    );
    assert!(matches!(
        unset.sdk_setup(),
        Some(config::AgentSdkSetup::Live(_))
    ));
    assert!(!unset.backend_is_explicit());

    let twice = loaded(&format!(
        r#"backend = {{ type = "agent-sdk", live = {{ bundle = "/nix/store/x-bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}" }} }}"#
    ));
    assert!(twice.unwrap_err().to_string().contains("sdk_live"));

    let bad = parse(&format!(
        r#"
type = "anthropic-subscription"
sdk_live = {{ bundle = "/home/me/bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}" }}
"#
    ));
    assert!(bad.unwrap_err().to_string().contains("sdk_live.bundle"));
    let other = parse(&format!(
        r#"
type = "anthropic"
{live}
"#
    ));
    assert!(
        other
            .unwrap_err()
            .to_string()
            .contains("anthropic-subscription")
    );
}

// Given: a profile whose new runs use the SDK and that has a launch for it (whose bundle cannot
//        be opened, so nothing can start)
// When: the requests a profile sends besides a run's own inference reach the SDK side: a title,
//       a routing question and an escalation review (with and without its schema), which the SDK
//       serves on a disposable session; a /btw, a web search and a compaction, which it does not;
//       and one asking for structured output or forbidding tools without being a review
// Then: the three it serves get as far as the SDK's own launch (the refusal is the bundle's), a
//       review without its schema is refused by name and never as a prompt alone, the others are
//       refused explicitly, and in every case no process is started and nothing is sent to the
//       service
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_sdk_side_refuses_requests_other_than_a_runs_own_inference_and_sends_nothing_to_the_service()
 {
    let ledger = SpawnLedger::new();
    let work = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), work.path())
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = credential_store(directory.path());
    let server = endpoint().await;
    let config = subscription(
        &server.uri(),
        &format!(
            r#"sdk_live = {{ bundle = "/nix/store/x-bridge", store = "/private/sdk/auth", expected_account = "{ACCOUNT}" }}"#
        ),
    );
    let composed = compose("claude", &config, store);
    assert_eq!(
        composed.profile.new_run_backend,
        Some(config::SubscriptionBackend::AgentSdk)
    );
    let sdk = composed.client_for(Some(config::SubscriptionBackend::AgentSdk));
    let auth = ProviderAuth::new("");
    let with_purpose = |purpose: &str| {
        request_with(json!({"observation": {"run_id": "run-1", "purpose": purpose}}))
    };
    // Served by the SDK: the request is taken up by its own launch, which stops at the bundle.
    for purpose in ["title", "routing"] {
        let error = sdk
            .send(&auth, &with_purpose(purpose))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("the bundle is refused"),
            "{purpose}: {error}"
        );
    }
    let mut review = with_purpose("escalation_review");
    let error = sdk.send(&auth, &review).await.unwrap_err().to_string();
    assert!(
        error.contains("never sent as a prompt alone"),
        "a review without its schema: {error}"
    );
    review = request_with(json!({
        "observation": {"run_id": "run-1", "purpose": "escalation_review"},
        "output_schema": {"name": "verdict", "schema": {"type": "object"}}
    }));
    let error = sdk.send(&auth, &review).await.unwrap_err().to_string();
    assert!(error.contains("the bundle is refused"), "a review: {error}");
    // Not served by the SDK.
    for purpose in ["btw", "web_search", "compaction"] {
        let error = sdk
            .send(&auth, &with_purpose(purpose))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("a run's own inference only"),
            "{purpose}: {error}"
        );
    }
    let structured =
        request_with(json!({"output_schema": {"name": "verdict", "schema": {"type": "object"}}}));
    assert!(sdk.send(&auth, &structured).await.is_err());
    let limited = request_with(json!({"tool_choice": "none"}));
    assert!(sdk.send(&auth, &limited).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(ledger.child_stats().registered, 0);
    assert_eq!(providers::provider::claude_agent_sdk::live_sessions(), 0);
}

// Given: a subscription profile that names no backend, in a core that has a configuration
//        directory and the Claude Code of the build (a managed profile), not signed in yet
// When: a new run.s SDK side is asked for a request
// Then: the SDK side refuses with the sign-in sentence before it starts anything
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_managed_profile_gives_new_runs_the_sdk() {
    let bundle = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect(
        "EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`; these tests never skip",
    );
    let ledger = SpawnLedger::new();
    let work = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(ledger.clone(), work.path())
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = credential_store(directory.path());
    let server = endpoint().await;
    let config = subscription(&server.uri(), "");
    assert_eq!(
        config.new_run_backend(),
        Some(config::SubscriptionBackend::AgentSdk)
    );
    let composed = routing::compose_provider(
        "claude",
        &config,
        &store,
        None,
        &routing::MapEnv::default(),
        &FactoryOptions {
            claude_sdk_config_dir: Some(directory.path().join("config")),
            claude_sdk_bundle: Some(bundle.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let auth = ProviderAuth::new("");
    let sdk = composed.client_for(Some(config::SubscriptionBackend::AgentSdk));
    assert_eq!(
        sdk.setup_readiness().unwrap_err().reason,
        event_bus::setup_required::sign_in_required("claude")
    );
    assert!(sdk.send(&auth, &request()).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
    assert_eq!(ledger.child_stats().registered, 0);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_claude_rejects_both_setups_without_contacting_the_api() {
    let server = endpoint().await;
    let directory = tempfile::tempdir().unwrap();
    let store = credential_store(directory.path());
    let manual = format!(
        r#"backend = {{ type = "agent-sdk", offline_mock = {{ bundle = "/nix/store/mock-bridge", address = "{}", ca_file = "C:/ca.pem" }} }}"#,
        server.address()
    );
    for backend in ["", manual.as_str()] {
        let config = subscription(&server.uri(), backend);
        let profile = ProviderProfile::try_from(("claude", &config)).unwrap();
        assert_eq!(profile.sdk_setup.is_some(), !backend.is_empty());
        let client =
            build_provider_client(&profile, store.clone(), None, &FactoryOptions::default())
                .unwrap();
        let reason = client.setup_readiness().unwrap_err().reason;
        assert!(reason.contains(event_bus::setup_required::WINDOWS_SDK_UNAVAILABLE));
        assert!(
            client
                .send(&ProviderAuth::new(""), &request())
                .await
                .unwrap_err()
                .to_string()
                .contains(&reason)
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

// The factory normally returns an unavailable client. Direct SDK clients
// must stop at the same boundary, before inspecting the bundle or taking a
// resident slot, even if the caller supplies an explicit offline setup.
#[cfg(windows)]
#[tokio::test]
async fn windows_direct_claude_clients_refuse_before_bundle_slot_or_network() {
    use providers::{
        HostedWebSearchError, HostedWebSearchRequest, ProviderClient, ProviderError,
        provider::claude_agent_sdk::{
            ClaudeAgentSdkClient, ManagedProfile, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings,
        },
    };
    let server = endpoint().await;
    let root = tempfile::tempdir().unwrap();
    let reason = event_bus::setup_required::WINDOWS_SDK_UNAVAILABLE;
    let refused = ProviderError::Request(format!("Claude Agent SDK backend: {reason}"));
    let auth = ProviderAuth::new("");
    for launch in [
        SdkLaunch::Offline {
            addr: *server.address(),
            ca: root.path().join("mock.pem"),
        },
        SdkLaunch::Managed {
            profile: ManagedProfile::locate(root.path(), "claude"),
        },
    ] {
        let settings = SdkSettings {
            profile: "claude".into(),
            models: vec!["claude-test".into()],
            account_id: if matches!(&launch, SdkLaunch::Offline { .. }) {
                OFFLINE_ACCOUNT_ID.into()
            } else {
                String::new()
            },
            bundle_dir: root.path().join("absent-bundle"),
            launch,
        };
        let client = ClaudeAgentSdkClient::new(settings, None);
        assert_eq!(client.setup_readiness().unwrap_err().reason, reason);
        assert!(client.resident_launch_host().is_none());
        assert_eq!(client.list_models(&auth).await.unwrap_err(), refused);
        assert_eq!(client.send(&auth, &request()).await.unwrap_err(), refused);
        // An unsupported-tool result could reroute the query. The provider
        // itself must refuse without trying to start an auxiliary session.
        let search = HostedWebSearchRequest {
            model: "claude-test".into(),
            query: "offline test".into(),
            max_results: None,
            reasoning_effort: None,
            observation: request().observation,
            usage_sink: None,
        };
        assert_eq!(
            client
                .hosted_web_search()
                .unwrap()
                .search(&auth, &search)
                .await
                .unwrap_err(),
            HostedWebSearchError::Provider(refused.clone())
        );
    }
    assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    assert!(server.received_requests().await.unwrap().is_empty());
}
