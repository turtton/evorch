//! Catalog TTL refresh is not a prompt-cache boundary for an established client.
use super::*;
use providers::provider::codex::siwc::{SiwcAccount, SiwcConfig};
use providers::provider::codex::{CodexClient, CodexConfig};
use providers::{ProviderAuth, ProviderClient};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[tokio::test]
async fn codex_catalog_refresh_keeps_the_established_wire_prefix_and_cache_affinity() {
    let ticks = Arc::new(AtomicU64::new(0));
    let clock = ticks.clone();
    let cache = Arc::new(providers::CodexCatalogCache::with_clock(Arc::new(
        move || Duration::from_secs(clock.load(Ordering::Relaxed)),
    )));
    let gate = Arc::new(GatedRead {
        started: Notify::new(),
        release: Notify::new(),
        child_started: Notify::new(),
    });
    let mut harness = harness_with_catalog_executor_and_cache(
        Wire::Codex,
        MODEL,
        Some(json!({
            "use_responses_lite":true, "default_reasoning_level":"low",
            "supported_reasoning_levels":[{"effort":"low"}],
            "supports_reasoning_summary_parameter":true,
            "support_verbosity":true, "default_verbosity":"low", "service_tiers":[]
        })),
        vec![read_response(0), text_response("done")],
        1_000_000,
        gate.clone(),
        Vec::new(),
        None,
        0.5,
        |_| {},
        |_, _| {},
        cache.clone(),
    );
    let run = harness.runtime.delegate_background(
        Role::Worker,
        "Read and finish".into(),
        RunConfig::default(),
    );
    gate.started.notified().await; // Admission listed A; first generation completed; next is gated.
    let catalog_gets = || {
        harness
            .mock
            .recorded_requests()
            .iter()
            .filter(|r| r.method == "GET" && r.path.starts_with("/codex/v1/models"))
            .count()
    };
    assert_eq!(catalog_gets(), 1, "admission and metadata shared A");
    harness.mock.set_codex_model_capabilities(
        MODEL,
        json!({
            "use_responses_lite":false, "default_reasoning_level":"xhigh",
            "supported_reasoning_levels":[{"effort":"xhigh"}],
            "supports_reasoning_summary_parameter":false,
            "support_verbosity":false, "default_verbosity":"high",
            "service_tiers":[{"id":"priority"}]
        }),
    );
    ticks.store(300, Ordering::Relaxed); // Exact TTL boundary, no wall-clock wait.
    let credentials = tempfile::tempdir().unwrap();
    let store: Arc<dyn sandbox::credential::CredentialStore> =
        Arc::new(FileCredentialStore::open(credentials.path()).unwrap());
    store
        .set(
            "codex",
            &sandbox::credential::Secret::from(
                mock_openai::codex_auth::siwc_record(
                    // The token the established run signed in with, so that this client and the
                    // run read the very same catalog cache entry.
                    "access-acc",
                    "offline-refresh",
                    "acc",
                    mock_openai::codex_auth::FAR_FUTURE_EXP,
                )
                .to_string(),
            ),
        )
        .unwrap();
    let account = SiwcAccount::new(
        store,
        "codex",
        SiwcConfig::new(mock_openai::codex_auth::AUTH_ISSUER),
    )
    .unwrap();
    let refreshed = CodexClient::new(
        CodexConfig {
            base_url: harness.mock.codex_base_url(),
            ..Default::default()
        },
        Arc::new(account),
    )
    .unwrap()
    .with_catalog_cache(cache.clone());
    assert_eq!(
        refreshed.list_models(&ProviderAuth::new("")).await.unwrap(),
        Some(vec![MODEL.into()])
    );
    // The same key (URL, account scope, token) as the established run's entry A expired at the
    // TTL boundary, and this fetch replaced it with B: A -> B really happened.
    assert_eq!(
        catalog_gets(),
        2,
        "the TTL refresh of the run's own entry fetched B"
    );
    let catalog_tokens: Vec<_> = harness
        .mock
        .recorded_requests()
        .iter()
        .filter(|r| r.method == "GET" && r.path.starts_with("/codex/v1/models"))
        .map(|r| r.authorization.clone())
        .collect();
    assert_eq!(
        catalog_tokens,
        [
            Some("Bearer access-acc".to_owned()),
            Some("Bearer access-acc".to_owned())
        ],
        "both fetches used the run's token"
    );
    assert!(
        harness
            .mock
            .recorded_requests()
            .iter()
            .filter(|r| r.method == "GET" && r.path.starts_with("/codex/v1/models"))
            .all(|r| r.session_id.is_none() && r.thread_id.is_none()),
        "a catalog fetch belongs to no run and carries no session headers"
    );
    let models = providers::list_codex_models_with_cache(
        &cache,
        &harness.mock.codex_base_url(),
        &ProviderAuth::new("access-acc"),
        // The scope of the account the other client signed in as.
        &providers::provider::codex::siwc::scope_identity(
            mock_openai::codex_auth::CLIENT_ID,
            "acc",
        ),
    )
    .await
    .unwrap();
    assert!(!models[0].capabilities.use_responses_lite);
    assert_eq!(
        models[0].capabilities.default_reasoning_level.as_deref(),
        Some("xhigh")
    );
    assert_eq!(catalog_gets(), 2, "B is now cached under the run's own key");
    gate.release.notify_one();
    let events = through_phase(&mut harness.receiver, run, AgentRunPhase::Done).await;
    assert_eq!(
        harness.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    let requests: Vec<_> = harness
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == Wire::Codex.path())
        .collect();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(request.uses_additional_tools());
        assert!(request.legacy_codex_headers.is_empty());
        assert_eq!(request.body["reasoning"]["effort"], "low");
        assert_eq!(request.body["reasoning"]["summary"], "auto");
        assert_eq!(request.body["text"]["verbosity"], "low");
        assert!(request.body.get("service_tier").is_none());
        assert!(request.body.get("instructions").is_none());
        assert!(request.body.get("tools").is_none());
    }
    let first = &requests[0].body;
    let next = &requests[1].body;
    assert_eq!(first["input"][0]["type"], "additional_tools");
    assert_eq!(first["input"][1]["role"], "developer");
    // Independent wire checks protect instructions and tool order, not only cached usage.
    assert_eq!(first["input"][0], next["input"][0]);
    assert_eq!(first["input"][1], next["input"][1]);
    // The runtime's own tool schemas carry keywords the Lite strict check rejects with an
    // HTTP 400; none may reach the wire.
    fn keys(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    out.push(key.clone());
                    keys(child, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| keys(item, out)),
            _ => {}
        }
    }
    let mut sent_keys = Vec::new();
    keys(&first["input"][0]["tools"], &mut sent_keys);
    for rejected in ["uniqueItems", "if", "then", "else"] {
        assert!(!sent_keys.iter().any(|key| key == rejected), "{rejected}");
    }
    assert_eq!(first["prompt_cache_key"], next["prompt_cache_key"]);
    assert_append_only(Wire::Codex.protocol(), first, next).unwrap();
    let mut settings = first.clone();
    let mut next_settings = next.clone();
    settings.as_object_mut().unwrap().remove("input");
    next_settings.as_object_mut().unwrap().remove("input");
    assert_eq!(settings, next_settings);
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), 2);
    assert_eq!(usage[0].1, 0);
    assert!(
        usage[1].1 >= usage[0].0,
        "input-derived cache must reuse the entire sent prefix: {usage:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::Compaction(_)))
    );
    assert_eq!(
        catalog_gets(),
        2,
        "the original wire snapshot never refetched B"
    );
}
