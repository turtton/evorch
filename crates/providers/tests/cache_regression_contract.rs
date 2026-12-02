use std::sync::Arc;
use std::time::Duration;

use event_bus::{DiagnosticSeverity, EventBus, EventKind};
use futures_util::StreamExt;
use providers::provider::openai::{OpenAiClient, OpenAiConfig};
use providers::provider::openai_compatible::OpenAiCompatibleClient;
use providers::{ChatRequest, ProviderAuth, ProviderClient};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request(run: &str) -> ChatRequest {
    serde_json::from_value(json!({
        "model": "cache-model",
        "messages": [
            {"role": "system", "content": [{"type": "text", "text": "a".repeat(400)}]},
            {"role": "user", "content": [{"type": "text", "text": "new"}]}
        ],
        "observation": {"run_id": run}
    }))
    .unwrap()
}

async fn mount_usage(server: &MockServer, cached: u64) {
    server.reset().await;
    let completed = json!({
        "type": "response.completed",
        "response": {"status": "completed", "usage": {"input_tokens": 110, "output_tokens": 1,
            "input_tokens_details": {"cached_tokens": cached}}}
    });
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!(
                    "event: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {completed}\n\n",
                    json!({"type": "response.output_text.delta", "delta": "ok"})
                )),
        )
        .mount(server)
        .await;
}

async fn mount_compatible_usage(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "cache-response", "model": "cache-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 110, "completion_tokens": 1,
                "prompt_tokens_details": {"cached_tokens": 0}}
        })))
        .mount(server)
        .await;
}

async fn diagnostics_after(
    previous: Option<u64>,
    actual: u64,
    run: &str,
) -> Vec<event_bus::DiagnosticEvent> {
    let server = MockServer::start().await;
    let bus = Arc::new(EventBus::new(32));
    let client = OpenAiClient::new(OpenAiConfig {
        base_url: server.uri(),
        event_bus: Some(bus.clone()),
        ..OpenAiConfig::default()
    })
    .unwrap();
    let auth = ProviderAuth::new("test-key");
    // Given: optional completed cache-bearing request in this run.
    if let Some(cached) = previous {
        mount_usage(&server, cached).await;
        client.send(&auth, &request("warm-run")).await.unwrap();
    }
    let mut receiver = bus.subscribe();
    mount_usage(&server, actual).await;
    // When: the next real HTTP request completes.
    client.send(&auth, &request(run)).await.unwrap();
    let mut diagnostics = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        match event.kind {
            EventKind::Diagnostic(diagnostic) => diagnostics.push(diagnostic),
            EventKind::Provider(event_bus::ProviderEvent::RequestCompleted { .. }) => break,
            _ => {}
        }
    }
    diagnostics
}

#[tokio::test]
async fn cache_regression_fires_when_warm_ratio_drops() {
    let diagnostics = diagnostics_after(Some(100), 20, "warm-run").await;
    // Then: a correlated warning, not a failed provider request.
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "CacheRegression");
    assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Warning);
    assert_eq!(diagnostics[0].run_id.as_deref(), Some("warm-run"));
    assert!(
        diagnostics[0]
            .call_id
            .as_deref()
            .unwrap()
            .starts_with("req-")
    );
}

#[tokio::test]
async fn cache_regression_is_absent_when_ratio_is_at_threshold() {
    assert!(
        diagnostics_after(Some(100), 50, "warm-run")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn cache_regression_is_absent_when_first_request_is_cold() {
    assert!(diagnostics_after(None, 0, "warm-run").await.is_empty());
}

#[tokio::test]
async fn cache_regression_is_absent_when_previous_request_never_cached() {
    assert!(diagnostics_after(Some(0), 0, "warm-run").await.is_empty());
}

#[tokio::test]
async fn cache_regression_is_absent_when_run_changes() {
    assert!(
        diagnostics_after(Some(100), 0, "another-run")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn compatible_cache_key_is_absent_when_observation_is_set() {
    // Given: a compatible provider, even with the official provider label.
    let server = MockServer::start().await;
    let client =
        OpenAiCompatibleClient::new(server.uri(), "openai", Duration::from_secs(2), None).unwrap();
    mount_compatible_usage(&server).await;
    // When: sending an observed request over HTTP.
    client
        .send(&ProviderAuth::new("test-key"), &request("run-key"))
        .await
        .unwrap();
    // Then: no unsupported field is sent.
    let requests = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(body.get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn compatible_cache_key_is_absent_when_streaming() {
    // Given: a compatible SSE endpoint and an observed request.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(include_str!("../fixtures/openai/stream_text.sse")),
        )
        .mount(&server)
        .await;
    let client =
        OpenAiCompatibleClient::new(server.uri(), "local", Duration::from_secs(2), None).unwrap();
    // When: streaming through the real HTTP adapter.
    let mut stream = client
        .stream(&ProviderAuth::new("test-key"), &request("run-key"))
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    // Then: streaming also omits the unsupported field.
    let requests = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(body.get("prompt_cache_key").is_none());
}

mod input_diagnosis {
    use super::*;
    use event_bus::{
        CacheInputComponent, CacheInputOutcome, CacheMissDiagnosis, CacheMissReason, ProviderEvent,
    };
    use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
    use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
    use providers::cache_observation::AgentCacheObservation;

    const MODEL: &str = "cache-model";

    fn agent_request(handle: &AgentCacheObservation, system: &str, turns: usize) -> ChatRequest {
        let mut messages = vec![json!({
            "role": "system", "content": [{"type": "text", "text": system}]
        })];
        for turn in 0..turns {
            messages.push(json!({
                "role": "user", "content": [{"type": "text", "text": format!("turn {turn} {}", "x".repeat(200))}]
            }));
        }
        let mut request: ChatRequest = serde_json::from_value(json!({
            "model": MODEL, "messages": messages, "observation": {"run_id": "diagnosed"}
        }))
        .unwrap();
        request.observation.as_mut().unwrap().cache_observation = Some(handle.clone());
        request
    }

    struct Fixture {
        /// `(input_tokens, cache_read_tokens)` the provider reported for each response.
        usage: Vec<(u64, u64)>,
        mock: StreamingMockOpenAi,
        client: OpenAiClient,
        handle: AgentCacheObservation,
        receiver: event_bus::EventReceiver,
    }

    fn fixture(replies: usize) -> Fixture {
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
            (0..replies)
                .map(|index| ScriptedResponse::text_stream(&format!("r{index}"), MODEL, ["ok"]))
                .collect(),
            vec![MODEL.into()],
        );
        let bus = Arc::new(EventBus::new(256));
        let receiver = bus.subscribe();
        let client = OpenAiClient::new(OpenAiConfig {
            base_url: mock.base_url(),
            event_bus: Some(bus),
            ..OpenAiConfig::default()
        })
        .unwrap();
        Fixture {
            usage: Vec::new(),
            mock,
            client,
            handle: AgentCacheObservation::new("diagnosed", "boot"),
            receiver,
        }
    }

    impl Fixture {
        async fn send(&mut self, request: &ChatRequest) -> CacheMissDiagnosis {
            let response = self
                .client
                .send(&ProviderAuth::new("test-key"), request)
                .await
                .unwrap();
            self.usage.push((
                response.usage.input_tokens,
                response.usage.cache_read_tokens,
            ));
            let mut diagnosis = None;
            while let Some(Ok(event)) = futures_util::FutureExt::now_or_never(self.receiver.recv())
            {
                if let EventKind::Provider(ProviderEvent::CacheReuseObserved {
                    diagnosis: Some(found),
                    ..
                }) = event.kind
                {
                    diagnosis = Some(found);
                }
            }
            diagnosis.expect("an Agent request with a handle is diagnosed when it completes")
        }
    }

    // Given: the same request sent with and without an observation handle
    // Then: the bytes and headers on the wire are identical, so observing changes nothing the
    // provider sees, and the handle only adds the diagnosis
    #[tokio::test]
    async fn the_observation_handle_leaves_the_wire_request_unchanged() {
        let mut observed = fixture(2);
        let system = "s".repeat(400);
        let mut plain = agent_request(&observed.handle, &system, 1);
        plain.observation.as_mut().unwrap().cache_observation = None;
        observed
            .client
            .send(&ProviderAuth::new("test-key"), &plain)
            .await
            .unwrap();
        let with_handle = observed
            .send(&agent_request(&observed.handle, &system, 1))
            .await;
        assert_eq!(with_handle.input.outcome, CacheInputOutcome::Incomparable);
        let requests = observed.mock.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body);
        assert_eq!(requests[0].authorization, requests[1].authorization);
        assert_eq!(requests[0].openai_beta, requests[1].openai_beta);
        assert_eq!(requests[0].path, requests[1].path);
    }

    // Given: a warm cache built from real HTTP input
    // When: the same wire is sent after the mock cache dropped its entries, inside the window
    // Then: the input is stable yet reuse fell: the one case a warning is earned without a change
    #[tokio::test]
    async fn lost_reuse_with_an_unchanged_input_inside_the_window_is_a_notice() {
        let mut fixture = fixture(3);
        let system = "s".repeat(400);
        fixture
            .send(&agent_request(&fixture.handle, &system, 1))
            .await;
        let warm = fixture
            .send(&agent_request(&fixture.handle, &system, 2))
            .await;
        assert_eq!(warm.input.outcome, CacheInputOutcome::Stable);
        assert!(!warm.retention_drop);
        assert!(warm.notice().is_none());
        // The input-derived mock reported the prefix as cached before the eviction.
        assert!(fixture.mock.evict_prompt_cache() > 0);
        let dropped = fixture
            .send(&agent_request(&fixture.handle, &system, 3))
            .await;
        // Independent of the diagnosis: the recorded bodies only append, so the prefix the
        // provider saw is unchanged, and the input-derived cache reuse went from warm to miss
        // on that very request.
        let bodies: Vec<_> = fixture
            .mock
            .recorded_requests()
            .into_iter()
            .map(|request| request.body)
            .collect();
        assert_eq!(bodies.len(), 3);
        assert_append_only(CacheProtocol::Codex, &bodies[0], &bodies[1]).unwrap();
        assert_append_only(CacheProtocol::Codex, &bodies[1], &bodies[2]).unwrap();
        assert!(fixture.usage[1].1 > 0, "warm: {:?}", fixture.usage);
        assert_eq!(
            fixture.usage[2].1, 0,
            "miss after the eviction: {:?}",
            fixture.usage
        );
        assert_eq!(dropped.input.outcome, CacheInputOutcome::Stable);
        assert!(dropped.retention_drop);
        assert_eq!(
            dropped.notice().unwrap().reason,
            CacheMissReason::ReuseDropWithoutInputChange
        );
    }

    // Given: the same lost cache, but five minutes have passed
    // Then: the comparison window expired, which is no proof of a problem: silent
    // And: a changed system prompt in that same request is still named, whatever the window
    #[tokio::test]
    async fn an_expired_window_is_silent_but_an_unexplained_change_is_not() {
        for changed_system in [false, true] {
            let mut fixture = fixture(3);
            let system = "s".repeat(400);
            fixture
                .send(&agent_request(&fixture.handle, &system, 1))
                .await;
            fixture
                .send(&agent_request(&fixture.handle, &system, 2))
                .await;
            fixture.mock.evict_prompt_cache();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(5 * 60)).await;
            tokio::time::resume();
            let system = if changed_system {
                "t".repeat(400)
            } else {
                system
            };
            let late = fixture
                .send(&agent_request(&fixture.handle, &system, 3))
                .await;
            // Independent of the diagnosis: what the provider received, and what its
            // input-derived cache then reported for the very same request.
            let bodies: Vec<_> = fixture
                .mock
                .recorded_requests()
                .into_iter()
                .map(|request| request.body)
                .collect();
            assert_eq!(bodies.len(), 3);
            assert_append_only(CacheProtocol::Codex, &bodies[0], &bodies[1]).unwrap();
            assert!(fixture.usage[1].1 > 0, "warm: {:?}", fixture.usage);
            assert_eq!(fixture.usage[2].1, 0, "miss: {:?}", fixture.usage);
            let (old_system, new_system) = ("s".repeat(400), "t".repeat(400));
            assert!(bodies[1].to_string().contains(&old_system));
            if changed_system {
                assert!(assert_append_only(CacheProtocol::Codex, &bodies[1], &bodies[2]).is_err());
                assert!(bodies[2].to_string().contains(&new_system));
                assert!(!bodies[2].to_string().contains(&old_system));
            } else {
                assert_append_only(CacheProtocol::Codex, &bodies[1], &bodies[2]).unwrap();
                assert!(!bodies[2].to_string().contains(&new_system));
            }
            assert!(late.window_expired);
            assert!(!late.retention_drop, "no baseline survives the window");
            if changed_system {
                assert_eq!(late.input.outcome, CacheInputOutcome::Unexpected);
                assert_eq!(
                    late.notice().unwrap().components,
                    [CacheInputComponent::System]
                );
            } else {
                assert_eq!(late.input.outcome, CacheInputOutcome::Stable);
                assert!(late.notice().is_none());
            }
        }
    }
}
