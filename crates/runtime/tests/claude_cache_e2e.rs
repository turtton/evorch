//! Config -> runtime admission -> native authentication -> streamed tool turns.
use config::{
    ApiProtocolConfig, Config, CredentialRefConfig, ProviderProfileConfig, ProviderTypeConfig,
};
use event_bus::{
    CacheBaselineMissing, CacheComparison, EventBus, EventKind, ProviderEvent, RequestPurpose,
};
use providers::{ContentBlock, Message, Role as MessageRole, ToolResultContent, ToolSpec};
use routing::{ComposeDeps, MapEnv};
use runtime::{AgentInvocationContext, AgentModel, ModelPreference, Role};
use sandbox::credential::{CredentialStore, FileCredentialStore, Secret};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[path = "module_fix_delegate_fixture/mod.rs"]
mod module_fix_delegate_fixture;
#[path = "claude_cache_e2e/restored_pins.rs"]
mod restored_pins;

struct Oracle {
    /// The `max_tokens` the run sending the next request must carry.
    expected_max_tokens: u64,
    /// Identity metadata of each request (an API-key request carries none).
    metadata: Vec<Value>,
    requests: Vec<Value>,
    model_inputs: Vec<Value>,
    prompts: Vec<Vec<u8>>,
    cached: Vec<u64>,
    searches: Vec<Value>,
    /// API-key requests must never carry subscription-only transport headers.
    api_key_header_leaks: Vec<String>,
    /// Answer every request with text, whatever the history holds: for a real runtime, which
    /// has no tools to run.
    answer_only: bool,
}

impl Default for Oracle {
    fn default() -> Self {
        Self {
            expected_max_tokens: 128_000,
            metadata: Vec::new(),
            requests: Vec::new(),
            model_inputs: Vec::new(),
            prompts: Vec::new(),
            cached: Vec::new(),
            searches: Vec::new(),
            api_key_header_leaks: Vec::new(),
            answer_only: false,
        }
    }
}

#[derive(Clone)]
struct ClaudeEndpoint(Arc<Mutex<Oracle>>);

impl Respond for ClaudeEndpoint {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let leaks = request
            .headers
            .keys()
            .map(|name| name.as_str().to_owned())
            .filter(|name| name == "anthropic-beta" || name.starts_with("x-stainless-"))
            .collect::<Vec<_>>();
        self.0.lock().unwrap().api_key_header_leaks.extend(leaks);
        let model_input = body.clone();
        if body["tools"].as_array().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool["type"] == "web_search_20250305")
        }) {
            assert_eq!(body["model"], "claude-sonnet-4-6");
            assert_eq!(body["messages"].as_array().unwrap().len(), 1);
            assert_eq!(body["tools"][0]["name"], "web_search");
            assert!(body["tools"][0].get("input_schema").is_none());
            assert!(!request.body.windows(13).any(|s| s == b"cache_control"));
            self.0.lock().unwrap().searches.push(model_input);
            return ResponseTemplate::new(200).set_body_json(json!({
                "id":"msg_search", "type":"message", "role":"assistant", "stop_reason":"end_turn",
                "content":[
                    {"type":"server_tool_use", "id":"srvtoolu_search", "name":"web_search", "input":{"query":"source"}},
                    {"type":"web_search_tool_result", "tool_use_id":"srvtoolu_search", "content":[
                        {"type":"web_search_result", "title":"Source", "url":"https://example.com/source", "encrypted_content":"opaque-search-result"}
                    ]},
                    {"type":"text", "text":"A sourced answer.", "citations":[
                        {"type":"web_search_result_location", "title":"Source", "url":"https://example.com/source", "encrypted_index":"opaque-index", "cited_text":"A sourced answer."}
                    ]}
                ],
                "usage":{"input_tokens":31,"output_tokens":7,"server_tool_use":{"web_search_requests":1}}
            }));
        }
        let (expected_max_tokens, answer_only) = {
            let oracle = self.0.lock().unwrap();
            (oracle.expected_max_tokens, oracle.answer_only)
        };
        assert_eq!(body["max_tokens"], expected_max_tokens);
        // The turn of the sending run: tool calls on its first two, an answer on the third.
        let turn = model_input["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "assistant")
            .count()
            .max(if answer_only { 2 } else { 0 });
        let mut normalized = model_input.clone();
        // Normalize only the moving Anthropic breakpoint, not nested arguments.
        for message in normalized["messages"].as_array_mut().unwrap() {
            for block in message["content"].as_array_mut().unwrap() {
                block.as_object_mut().unwrap().remove("cache_control");
            }
        }
        let messages = normalized
            .as_object_mut()
            .unwrap()
            .remove("messages")
            .unwrap();
        normalized.as_object_mut().unwrap().remove("stream");
        let mut prompt = serde_json::to_vec(&normalized).unwrap();
        for message in messages.as_array().unwrap() {
            prompt.extend(serde_json::to_vec(message).unwrap());
            prompt.push(b'\n');
        }
        let mut oracle = self.0.lock().unwrap();
        let cached = oracle
            .prompts
            .iter()
            .map(|old| old.iter().zip(&prompt).take_while(|(a, b)| a == b).count())
            .max()
            .unwrap_or(0) as u64;
        let total = prompt.len() as u64;
        let tool_name = match turn {
            0 => "read",
            _ => "inspect_run",
        };
        let tool_input = if turn == 0 {
            json!({"path":"report.txt","offset":1,"limit":20})
        } else {
            json!({"run_id":"run-1","path":"custom-path"})
        };
        oracle.metadata.push(model_input["metadata"].clone());
        oracle.requests.push(body);
        oracle.model_inputs.push(model_input);
        oracle.prompts.push(prompt);
        oracle.cached.push(cached);
        let block = if turn < 2 {
            json!({"type":"tool_use", "id":format!("call-{turn}"), "name":tool_name, "input":tool_input})
        } else {
            json!({"type":"text", "text":"done"})
        };
        let reason = if turn < 2 { "tool_use" } else { "end_turn" };
        let events = [
            (
                "message_start",
                json!({"type":"message_start", "message":{"id":"msg", "type":"message", "role":"assistant", "content":[], "usage":{"input_tokens":total-cached,"output_tokens":0,"cache_read_input_tokens":cached}}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start", "index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta", "index":0,"delta":{"type":"thinking_delta","thinking":format!("reasoning-{turn}")}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta", "index":0,"delta":{"type":"signature_delta","signature":"replaced-signature"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta", "index":0,"delta":{"type":"signature_delta","signature":format!("signature-{turn}")}}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop", "index":0}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start", "index":1,"content_block":{"type":"redacted_thinking","data":format!("opaque-{turn}")}}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop", "index":1}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start", "index":2,"content_block":block}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop", "index":2}),
            ),
            (
                "message_delta",
                json!({"type":"message_delta", "delta":{"stop_reason":reason},"usage":{"output_tokens":1}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ];
        let sse = events
            .into_iter()
            .map(|(name, value)| format!("event: {name}\ndata: {value}\n\n"))
            .collect::<String>();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(sse)
    }
}

const TOKEN: &str = "fixture-claude-token";

struct Harness {
    server: MockServer,
    oracle: Arc<Mutex<Oracle>>,
    model: Arc<runtime::compose::RoutedModel>,
    bus: Arc<EventBus>,
    _credentials: tempfile::TempDir,
    _catalog: Option<tempfile::TempDir>,
}

/// Where the model's `max_tokens` comes from.
#[derive(Clone, Copy)]
enum Limit {
    /// An explicit preset; a catalog refresh cannot change it.
    Preset(u64),
    /// The models.dev catalog cache, which a refresh replaces for later runs.
    Catalog(u64),
}

/// Writes a fresh models.dev cache that gives Claude Sonnet 4.6 the output limit `limit`.
fn write_catalog(dir: &std::path::Path, limit: u64) {
    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        dir.join("models-dev.json"),
        json!({"fetched_at": fetched_at, "api": {"anthropic": {"models": {
            "claude-sonnet-4-6": {"id": "claude-sonnet-4-6", "limit": {"output": limit}}
        }}}})
        .to_string(),
    )
    .unwrap();
}

async fn refreshed_catalog(limit: u64) -> Arc<catalog::ModelCatalog> {
    let dir = tempfile::tempdir().unwrap();
    write_catalog(dir.path(), limit);
    Arc::new(
        catalog::ModelCatalog::load_or_refresh(dir.path())
            .await
            .unwrap(),
    )
}

/// Mounts the Claude endpoint and composes the production routed model against it.
/// `effort_levels` is the model's explicit `effort_levels` configuration, if any.
async fn harness(effort_levels: Option<Vec<String>>, posts: u64) -> Harness {
    harness_with_limit(effort_levels, posts, Limit::Preset(128_000)).await
}

/// What the Models API says about a model that thinks adaptively and supports `efforts`.
fn adaptive_listing(id: &str, efforts: &[&str]) -> Value {
    listing_with(id, efforts, false)
}

/// Like [`adaptive_listing`]; `also_budgets` adds manual thinking budgets next to adaptive thinking.
fn listing_with(id: &str, efforts: &[&str], also_budgets: bool) -> Value {
    let mut effort = json!({"supported": true});
    for level in efforts {
        effort[*level] = json!({"supported": true});
    }
    json!({"data":[{
        "id": id,
        "display_name": id,
        "capabilities": {
            "effort": effort,
            "thinking": {"supported": true, "types": {
                "adaptive": {"supported": true},
                "enabled": {"supported": also_budgets},
                "disabled": {"supported": true}}}
        }
    }],"has_more":false})
}

async fn harness_with_limit(
    effort_levels: Option<Vec<String>>,
    posts: u64,
    limit: Limit,
) -> Harness {
    harness_for(
        "claude-sonnet-4-6",
        adaptive_listing("claude-sonnet-4-6", &["low", "medium", "high", "max"]),
        effort_levels,
        posts,
        limit,
    )
    .await
}

async fn harness_for(
    model_id: &str,
    listing: Value,
    effort_levels: Option<Vec<String>>,
    posts: u64,
    limit: Limit,
) -> Harness {
    let server = MockServer::start().await;
    let oracle = Arc::new(Mutex::new(Oracle::default()));
    let token = TOKEN;
    let auth_header = "x-api-key";
    let auth_value = token.to_owned();
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header(auth_header, &auth_value))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header(auth_header, &auth_value))
        .respond_with(ClaudeEndpoint(oracle.clone()))
        .expect(posts)
        .mount(&server)
        .await;
    let (model, bus, dir, catalog) = compose_for(&server.uri(), model_id, effort_levels, limit);
    Harness {
        server,
        oracle,
        model,
        bus,
        _credentials: dir,
        _catalog: catalog,
    }
}

/// The production routed model for `model_id`, composed against the Claude endpoint at `uri`.
fn compose_for(
    uri: &str,
    model_id: &str,
    effort_levels: Option<Vec<String>>,
    limit: Limit,
) -> (
    Arc<runtime::compose::RoutedModel>,
    Arc<EventBus>,
    tempfile::TempDir,
    Option<tempfile::TempDir>,
) {
    let token = TOKEN;
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn CredentialStore> = Arc::new(FileCredentialStore::open(dir.path()).unwrap());
    store.set("claude", &Secret::from(json!({"access_token":token,"refresh_token":"fixture-refresh","expires_at":4102444800u64}).to_string())).unwrap();
    let mut config = Config::default();
    config.providers.insert(
        "claude".into(),
        ProviderProfileConfig {
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            provider_type: ProviderTypeConfig::Anthropic,
            api_protocol: ApiProtocolConfig::AnthropicMessages,
            base_url: uri.to_owned(),
            credential: CredentialRefConfig::Env {
                var: "CLAUDE_KEY".into(),
            },
            models: vec![config::ModelEntryConfig::enabled(model_id)],
            default_model: model_id.into(),
            excluded_models: vec![],
            edit_tool: None,
            show_quota: None,
            backend: None,
            sdk_live: None,
            sdk_fallback: None,
            max_concurrent_requests: None,
            supports_fast: false,
        },
    );
    config.providers.get_mut("claude").unwrap().models[0].effort_levels = effort_levels;
    let (catalog_dir, catalog) = match limit {
        Limit::Preset(tokens) => {
            config.providers.get_mut("claude").unwrap().models[0].preset =
                Some("output-limit".into());
            config.model_presets.insert(
                "output-limit".into(),
                config::ModelPresetConfig {
                    max_output_tokens: Some(tokens),
                    ..Default::default()
                },
            );
            (test_support::model_catalog_dir(), None)
        }
        Limit::Catalog(tokens) => {
            let dir = tempfile::tempdir().unwrap();
            write_catalog(dir.path(), tokens);
            (dir.path().to_owned(), Some(dir))
        }
    };
    let bus = Arc::new(EventBus::new(128));
    let model = runtime::compose::compose_routed_model(
        &config,
        ComposeDeps {
            credential_store: store,
            event_bus: Some(bus.clone()),
            env: Arc::new(MapEnv::from_iter([("CLAUDE_KEY", token)])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
        Some(catalog_dir),
    )
    .unwrap();
    (model, bus, dir, catalog)
}

async fn exercise(effort: Option<&str>) {
    // The model lists its efforts explicitly, as the GUI picker requires for API profiles.
    let levels = effort.map(|_| ["low", "medium", "high"].map(str::to_owned).to_vec());
    let Harness {
        server: _server,
        oracle,
        model,
        bus,
        _credentials,
        _catalog,
    } = harness(levels, 5).await;
    let mut events = bus.subscribe();
    let invocation = AgentInvocationContext {
        attempts: None,
        run_id: "claude-cache-contract".into(),
        model_preference: Some(ModelPreference {
            profile: "claude".into(),
            model: Some("claude-sonnet-4-6".into()),
            reasoning_effort: effort.map(str::to_owned),
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..Default::default()
    };
    let tools = vec![
        ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "read".into(),
            description: "Read a bounded UTF-8 file range".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1}},"required":["path"]}),
        },
        ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "inspect_run".into(),
            description: "Inspect a run".into(),
            input_schema: json!({"type":"object","properties":{"run_id":{"type":"string"},"path":{"type":"string"}},"required":["run_id"]}),
        },
    ];
    let mut messages = vec![
        Message {
            role: MessageRole::System,
            content: vec![ContentBlock::Text {
                text: "Stable instructions. ".repeat(50),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "Read twice".into(),
            }],
        },
    ];
    let mut responses = vec![];
    let search_usage = Arc::new(Mutex::new(Vec::new()));
    for index in 0..3 {
        let response = model
            .complete_streaming(&invocation, Role::Worker, &messages, &tools, &bus)
            .await
            .unwrap();
        if index < 2 {
            let (expected_name, expected_input) = if index == 0 {
                ("read", json!({"path":"report.txt","offset":1,"limit":20}))
            } else {
                (
                    "inspect_run",
                    json!({"run_id":"run-1","path":"custom-path"}),
                )
            };
            assert!(response.message.content.iter().any(|block| matches!(
                block, ContentBlock::ToolUse { name, input, .. }
                    if name == expected_name && input == &expected_input
            )));
            messages.push(Message {
                role: MessageRole::Assistant,
                content: response.message.content.clone(),
            });
            let usage = search_usage.clone();
            let search = model
                .web_search_provider(
                    &invocation,
                    Role::Worker,
                    &tools,
                    Arc::new(move |value| usage.lock().unwrap().push(value)),
                )
                .unwrap()
                .expect("selected Claude provider supports hosted search");
            assert_eq!(search.name(), "anthropic");
            let result = search
                .search(
                    &format!("source {index}"),
                    &tools::SearchOptions {
                        max_results: Some(1),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(result.result_count, 1);
            assert!(result.content.contains("https://example.com/source"));
            assert!(!result.content.contains("opaque-"));
            messages.push(Message {
                role: MessageRole::User,
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: format!("call-{index}"),
                    content: vec![ToolResultContent::Text {
                        text: format!(
                            "result-{index}\ncch=00000 \"model\":\"sentinel\",\"max_tokens\":123\n"
                        )
                        .repeat(10_000),
                    }],
                    is_error: false,
                }],
            });
        }
        responses.push(response);
    }
    let oracle = oracle.lock().unwrap();
    assert_eq!(oracle.searches.len(), 2);
    // Hosted web search requests follow the same effort contract as chat requests, and
    // neither carries subscription-only controls or headers.
    for body in oracle.searches.iter().chain(&oracle.requests) {
        assert!(body.get("context_management").is_none());
        match effort {
            Some(effort) => {
                assert_eq!(
                    body["thinking"],
                    json!({"type":"adaptive","display":"summarized"})
                );
                assert_eq!(body["output_config"], json!({"effort": effort}));
            }
            None => {
                assert!(body.get("thinking").is_none());
                assert!(body.get("output_config").is_none());
            }
        }
    }
    assert_eq!(oracle.api_key_header_leaks, Vec::<String>::new());
    assert_eq!(search_usage.lock().unwrap().len(), 2);
    assert_eq!(oracle.cached[0], 0);
    // The effort reaches the wire (and so the input-derived mock cache key) identically on
    // every chat turn; without a selection nothing reasoning-related is sent.
    let reasoning = |body: &Value| {
        ["thinking", "output_config", "context_management"].map(|field| body[field].clone())
    };
    for body in &oracle.requests {
        assert_eq!(reasoning(body), reasoning(&oracle.requests[0]));
    }
    if let Some(effort) = effort {
        assert_eq!(
            oracle.requests[0]["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
        assert_eq!(
            oracle.requests[0]["output_config"],
            json!({"effort":effort})
        );
        assert!(oracle.requests[0].get("context_management").is_none());
        assert!(
            oracle
                .model_inputs
                .iter()
                .all(|input| input["thinking"].is_object())
        );
    } else if effort.is_none() {
        assert_eq!(
            reasoning(&oracle.requests[0]),
            [Value::Null, Value::Null, Value::Null]
        );
    }
    for (index, response) in responses.iter().enumerate().skip(1) {
        mock_openai::cache_contract::assert_append_only(
            mock_openai::cache_contract::CacheProtocol::Anthropic,
            &oracle.model_inputs[index - 1],
            &oracle.model_inputs[index],
        )
        .unwrap();
        assert!(oracle.cached[index] >= oracle.prompts[index - 1].len() as u64);
        assert_eq!(response.usage.cache_read_tokens, oracle.cached[index]);
    }
    assert_eq!(
        oracle.requests[2]["messages"][2]["content"][0]["content"][0]["text"],
        "result-0\ncch=00000 \"model\":\"sentinel\",\"max_tokens\":123\n".repeat(10_000)
    );
    assert_eq!(
        oracle.requests[1]["messages"][2]["content"][0]["content"],
        oracle.requests[2]["messages"][2]["content"][0]["content"]
    );
    for turn in 0..2 {
        let blocks = oracle.requests[2]["messages"][1 + turn * 2]["content"]
            .as_array()
            .unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            blocks[0],
            json!({"type":"thinking","thinking":format!("reasoning-{turn}"),"signature":format!("signature-{turn}")})
        );
        assert_eq!(
            blocks[1],
            json!({"type":"redacted_thinking","data":format!("opaque-{turn}")})
        );
        assert_eq!(blocks[2]["type"], "tool_use");
        assert_eq!(blocks[2]["id"], format!("call-{turn}"));
        let expected_name = match turn {
            0 => "read",
            _ => "inspect_run",
        };
        assert_eq!(blocks[2]["name"], expected_name);
        if turn == 0 {
            assert_eq!(
                blocks[2]["input"],
                json!({"path":"report.txt","offset":1,"limit":20})
            );
        } else {
            assert_eq!(
                blocks[2]["input"],
                json!({"run_id":"run-1","path":"custom-path"})
            );
        }
    }
    let events = events.drain_pending_snapshot();
    let completed: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                request_id,
                purpose,
                ..
            }) => Some((request_id, purpose)),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 5);
    assert_eq!(
        completed
            .iter()
            .filter(|(_, purpose)| **purpose == Some(RequestPurpose::WebSearch))
            .count(),
        2
    );
    let chats: Vec<_> = completed
        .iter()
        .filter(|(_, purpose)| **purpose == Some(RequestPurpose::Agent))
        .collect();
    assert_eq!(chats.len(), 3);
    let cache: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::CacheReuseObserved { comparison, .. }) => {
                Some(comparison)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        cache.len(),
        3,
        "hosted search must preserve the chat cache baseline"
    );
    assert!(
        matches!(cache[2], CacheComparison::Compared { previous_request_id, .. } if previous_request_id == chats[1].0)
    );
    assert!(events.iter().all(
        |event| !matches!(&event.kind, EventKind::Diagnostic(d) if d.code == "CacheRegression")
    ));
}

#[tokio::test]
async fn claude_api_key_runtime_tool_turns_and_hosted_search_preserve_prefix() {
    exercise(None).await;
}

#[tokio::test]
async fn claude_api_key_runtime_with_reasoning_effort_preserves_prefix() {
    exercise(Some("medium")).await;
}

// Given: one run on an API-key profile whose model lists its efforts, as selected from the picker
// When: the selected effort goes medium -> medium -> high -> high through the runtime
// Then: each wire carries the selected effort, the change is an explicit boundary that reuses
// none of the old history, and the new setting is reused again on the next turn. The mock cache
// is derived from the received bytes, and `assert_append_only` is an independent oracle.
#[tokio::test]
async fn claude_api_key_effort_change_is_a_boundary_and_the_new_setting_is_reused() {
    let levels = ["low", "medium", "high"].map(str::to_owned).to_vec();
    let Harness {
        server: _server,
        oracle,
        model,
        bus,
        _credentials,
        _catalog,
    } = harness(Some(levels), 4).await;
    let mut events = bus.subscribe();
    let mut messages = vec![
        Message {
            role: MessageRole::System,
            content: vec![ContentBlock::Text {
                text: "Stable instructions. ".repeat(50),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "Read twice".into(),
            }],
        },
    ];
    let tools = vec![
        ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "read".into(),
            description: "Read a bounded UTF-8 file range".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        },
        ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "inspect_run".into(),
            description: "Inspect a run".into(),
            input_schema: json!({"type":"object","properties":{"run_id":{"type":"string"}},"required":["run_id"]}),
        },
    ];
    for (index, effort) in ["medium", "medium", "high", "high"].into_iter().enumerate() {
        let invocation = AgentInvocationContext {
            run_id: "claude-effort-boundary".into(),
            model_preference: Some(ModelPreference {
                profile: "claude".into(),
                model: Some("claude-sonnet-4-6".into()),
                reasoning_effort: Some(effort.into()),
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..Default::default()
        };
        let response = model
            .complete_streaming(&invocation, Role::Worker, &messages, &tools, &bus)
            .await
            .unwrap();
        messages.push(Message {
            role: MessageRole::Assistant,
            content: response.message.content.clone(),
        });
        let call = response
            .message
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            });
        messages.push(Message {
            role: MessageRole::User,
            content: vec![match call {
                Some(tool_call_id) => ContentBlock::ToolResult {
                    tool_call_id,
                    content: vec![ToolResultContent::Text {
                        text: format!("result-{index}\n").repeat(2_000),
                    }],
                    is_error: false,
                },
                None => ContentBlock::Text {
                    text: format!("continue-{index}"),
                },
            }],
        });
    }
    let oracle = oracle.lock().unwrap();
    assert_eq!(oracle.requests.len(), 4);
    for (body, effort) in oracle
        .requests
        .iter()
        .zip(["medium", "medium", "high", "high"])
    {
        assert_eq!(
            body["thinking"],
            json!({"type":"adaptive","display":"summarized"})
        );
        assert_eq!(body["output_config"], json!({"effort": effort}));
    }
    let append_only = |from: usize| {
        mock_openai::cache_contract::assert_append_only(
            mock_openai::cache_contract::CacheProtocol::Anthropic,
            &oracle.model_inputs[from],
            &oracle.model_inputs[from + 1],
        )
    };
    // Same settings: the whole previous prompt is reused.
    append_only(0).unwrap();
    assert!(oracle.cached[1] >= oracle.prompts[0].len() as u64);
    // The change: not append-only, and none of the old history counts as reused.
    assert!(append_only(1).is_err());
    assert!(
        oracle.cached[2] < oracle.prompts[1].len() as u64 / 2,
        "the previous history must not be reused across an effort change"
    );
    // After the boundary, the new settings continue the new prefix.
    append_only(2).unwrap();
    assert!(oracle.cached[3] >= oracle.prompts[2].len() as u64);
    assert_eq!(oracle.api_key_header_leaks, Vec::<String>::new());
    // The production observer agrees: the boundary has no baseline (it is not a regression),
    // and the first turn on the new setting is compared with the boundary request.
    let events = events.drain_pending_snapshot();
    let completed: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted { request_id, .. }) => {
                Some(request_id)
            }
            _ => None,
        })
        .collect();
    let cache: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::CacheReuseObserved { comparison, .. }) => {
                Some(comparison)
            }
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 4);
    assert_eq!(cache.len(), 4);
    // The mock reports no cache write on the first request, so turn 1 has nothing to compare.
    assert!(matches!(
        cache[1],
        CacheComparison::NoBaseline {
            reason: CacheBaselineMissing::PreviousUncached
        }
    ));
    assert!(matches!(
        cache[2],
        CacheComparison::NoBaseline {
            reason: CacheBaselineMissing::PrefixChanged
        }
    ));
    assert!(
        matches!(cache[3], CacheComparison::Compared { previous_request_id, .. } if previous_request_id == completed[2])
    );
    assert!(events.iter().all(
        |event| !matches!(&event.kind, EventKind::Diagnostic(d) if d.code == "CacheRegression")
    ));
}

/// The `delegate` of an Orchestrator changing to offer another Worker category is one tools-only
/// boundary in the encoder: not append-only, none of the old history reused,
/// then the new prefix is reused. This is a statement about the encoder only; it does not show a
/// run can be restored, which the runtime tests do.
async fn claude_delegate_change_is_one_tools_boundary() {
    use module_fix_delegate_fixture::{
        Effective, assert_delegate_transition, expected_successor, recorded,
    };
    let Harness {
        server: _server,
        oracle,
        model,
        bus,
        _credentials,
        _catalog,
    } = harness(None, 4).await;
    let mut events = bus.subscribe();
    let mut messages = vec![
        Message {
            role: MessageRole::System,
            content: vec![ContentBlock::Text {
                text: "Stable instructions. ".repeat(50),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "Read twice".into(),
            }],
        },
    ];
    let read = ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: "read".into(),
        description: "Read a bounded UTF-8 file range".into(),
        input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    };
    let old_tools = vec![read.clone(), recorded(Effective::Claude)];
    let new_tools = vec![read, expected_successor(Effective::Claude)];
    assert_delegate_transition(&old_tools, &new_tools, Effective::Claude);
    for (index, tools) in [&old_tools, &old_tools, &new_tools, &new_tools]
        .into_iter()
        .enumerate()
    {
        let invocation = AgentInvocationContext {
            run_id: "claude-delegate-boundary".into(),
            model_preference: Some(ModelPreference {
                profile: "claude".into(),
                model: Some("claude-sonnet-4-6".into()),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..Default::default()
        };
        let response = model
            .complete_streaming(&invocation, Role::Orchestrator, &messages, tools, &bus)
            .await
            .unwrap();
        messages.push(Message {
            role: MessageRole::Assistant,
            content: response.message.content.clone(),
        });
        let call = response
            .message
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            });
        messages.push(Message {
            role: MessageRole::User,
            content: vec![match call {
                Some(tool_call_id) => ContentBlock::ToolResult {
                    tool_call_id,
                    content: vec![ToolResultContent::Text {
                        text: format!("result-{index}\n").repeat(2_000),
                    }],
                    is_error: false,
                },
                None => ContentBlock::Text {
                    text: format!("continue-{index}"),
                },
            }],
        });
    }
    let oracle = oracle.lock().unwrap();
    assert_eq!(oracle.model_inputs.len(), 4);
    let inputs = &oracle.model_inputs;
    let append_only = |previous: &Value, next: &Value| {
        mock_openai::cache_contract::assert_append_only(
            mock_openai::cache_contract::CacheProtocol::Anthropic,
            previous,
            next,
        )
    };
    let name = "delegate";
    let delegate_of = |input: &Value| {
        input["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()
            .clone()
    };
    let wire = |spec: &ToolSpec| json!({"name": name, "description": spec.description, "input_schema": spec.input_schema});
    let (old_wire, new_wire) = (wire(&old_tools[1]), wire(&new_tools[1]));
    assert_eq!(delegate_of(&inputs[0]), old_wire);
    assert_eq!(delegate_of(&inputs[1]), old_wire);
    assert_eq!(delegate_of(&inputs[2]), new_wire);
    assert_eq!(delegate_of(&inputs[3]), new_wire);
    // Same tools: the whole previous prompt is reused.
    append_only(&inputs[0], &inputs[1]).unwrap();
    assert!(oracle.cached[1] >= oracle.prompts[0].len() as u64);
    // The change: not append-only, and none of the old history counts as reused. Besides the
    // `delegate` it replaces, the encoder drops the signed reasoning of earlier turns, which is
    // bound to the prefix it was produced under (`wire::anthropic::replay`); nothing else differs.
    let mut amended = inputs[1].clone();
    for tool in amended["tools"].as_array_mut().unwrap() {
        if tool["name"] == name {
            *tool = new_wire.clone();
        }
    }
    for message in amended["messages"].as_array_mut().unwrap() {
        message["content"].as_array_mut().unwrap().retain(|block| {
            !matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        });
    }
    assert_eq!(amended["tools"], inputs[2]["tools"]);
    assert_eq!(amended["system"], inputs[2]["system"]);
    append_only(&amended, &inputs[2]).unwrap();
    assert!(append_only(&inputs[1], &inputs[2]).is_err());
    assert!(
        oracle.cached[2] < oracle.prompts[1].len() as u64 / 2,
        "the previous history must not be reused across a catalog change"
    );
    // After the boundary the new prefix is continued.
    append_only(&inputs[2], &inputs[3]).unwrap();
    assert!(oracle.cached[3] >= oracle.prompts[2].len() as u64);
    for pair in inputs.windows(2) {
        assert_eq!(pair[0]["system"], pair[1]["system"]);
    }
    for metadata in &oracle.metadata {
        assert_eq!(*metadata, oracle.metadata[0]);
    }
    assert_eq!(oracle.api_key_header_leaks, Vec::<String>::new());
    let events = events.drain_pending_snapshot();
    assert!(events.iter().all(
        |event| !matches!(&event.kind, EventKind::Diagnostic(d) if d.code == "CacheRegression")
    ));
}

#[tokio::test]
async fn claude_api_key_delegate_change_is_one_tools_boundary_and_the_new_prefix_is_reused() {
    claude_delegate_change_is_one_tools_boundary().await;
}

fn refresh_tools() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "read".into(),
            description: "Read a bounded UTF-8 file range".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        },
        ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: "inspect_run".into(),
            description: "Inspect a run".into(),
            input_schema: json!({"type":"object","properties":{"run_id":{"type":"string"}},"required":["run_id"]}),
        },
    ]
}

/// One run's conversation, advanced a streamed turn at a time.
struct Conversation {
    invocation: AgentInvocationContext,
    messages: Vec<Message>,
}

impl Conversation {
    fn new(run_id: &str) -> Self {
        Self {
            invocation: AgentInvocationContext {
                run_id: run_id.into(),
                model_preference: Some(ModelPreference {
                    profile: "claude".into(),
                    model: Some("claude-sonnet-4-6".into()),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
                ..Default::default()
            },
            messages: vec![
                Message {
                    role: MessageRole::System,
                    content: vec![ContentBlock::Text {
                        text: "Stable instructions. ".repeat(50),
                    }],
                },
                Message {
                    role: MessageRole::User,
                    content: vec![ContentBlock::Text {
                        text: "Read twice".into(),
                    }],
                },
            ],
        }
    }

    /// Sends the next request, expecting the wire to carry `max_tokens`.
    async fn turn(&mut self, harness: &Harness, tools: &[ToolSpec], max_tokens: u64) {
        harness.oracle.lock().unwrap().expected_max_tokens = max_tokens;
        let response = harness
            .model
            .complete_streaming(
                &self.invocation,
                Role::Worker,
                &self.messages,
                tools,
                &harness.bus,
            )
            .await
            .unwrap();
        self.messages.push(Message {
            role: MessageRole::Assistant,
            content: response.message.content.clone(),
        });
        let call = response
            .message
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            });
        self.messages.push(Message {
            role: MessageRole::User,
            content: vec![match call {
                Some(tool_call_id) => ContentBlock::ToolResult {
                    tool_call_id,
                    content: vec![ToolResultContent::Text {
                        text: "result\n".repeat(2_000),
                    }],
                    is_error: false,
                },
                None => ContentBlock::Text {
                    text: "continue".into(),
                },
            }],
        });
    }
}

// Given: run A has a tool turn in flight and its output limit comes from the models.dev catalog
// When: the catalog is refreshed to a lower limit between A's turns, and a new run B starts
// Then: every request of A keeps its limit, prefix, settings and affinity (the mock cache is
// derived from the received bytes, `assert_append_only` is an independent oracle), while B starts
// with the refreshed limit and keeps its own prefix afterwards.
async fn refresh_between_tool_turns() {
    let harness = harness_with_limit(None, 6, Limit::Catalog(128_000)).await;
    let tools = refresh_tools();
    let mut events = harness.bus.subscribe();
    let mut run_a = Conversation::new("refresh-run-a");
    let mut run_b = Conversation::new("refresh-run-b");

    harness
        .model
        .admit(&run_a.invocation, Role::Worker)
        .await
        .unwrap();
    run_a.turn(&harness, &tools, 128_000).await;

    harness
        .model
        .publish_model_catalog(refreshed_catalog(64_000).await);

    harness
        .model
        .admit(&run_b.invocation, Role::Worker)
        .await
        .unwrap();
    run_b.turn(&harness, &tools, 64_000).await;
    run_a.turn(&harness, &tools, 128_000).await;
    run_b.turn(&harness, &tools, 64_000).await;
    run_a.turn(&harness, &tools, 128_000).await;
    run_b.turn(&harness, &tools, 64_000).await;

    // Requests were sent in the order A0, B0, A1, B1, A2, B2.
    let oracle = harness.oracle.lock().unwrap();
    let (a, b) = ([0, 2, 4], [1, 3, 5]);
    assert_eq!(oracle.requests.len(), 6);
    for (position, request) in oracle.requests.iter().enumerate() {
        let expected = if position % 2 == 0 { 128_000 } else { 64_000 };
        assert_eq!(request["max_tokens"], expected, "request {position}");
    }
    for run in [a, b] {
        for pair in run.windows(2) {
            mock_openai::cache_contract::assert_append_only(
                mock_openai::cache_contract::CacheProtocol::Anthropic,
                &oracle.model_inputs[pair[0]],
                &oracle.model_inputs[pair[1]],
            )
            .unwrap();
            assert!(oracle.cached[pair[1]] >= oracle.prompts[pair[0]].len() as u64);
        }
    }
    // Everything but the limit is identical across both runs and every request.
    // The subscription billing block carries a per-body checksum that follows `max_tokens`.
    let settings = |request: &Value| {
        let mut settings = [
            "model",
            "system",
            "tools",
            "thinking",
            "output_config",
            "context_management",
        ]
        .map(|field| request[field].clone());
        if let Some(system) = settings[1].as_array_mut() {
            system.retain(|block| {
                !block["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("x-anthropic-billing-header"))
            });
        }
        settings
    };
    for request in &oracle.requests {
        assert_eq!(settings(request), settings(&oracle.requests[0]));
    }
    // The cache identity of a run never moves, and the two runs do not share one.
    for run in [a, b] {
        for position in run {
            assert_eq!(oracle.metadata[position], oracle.metadata[run[0]]);
        }
    }
    assert_eq!(oracle.api_key_header_leaks, Vec::<String>::new());
    drop(oracle);
    assert!(events.drain_pending_snapshot().iter().all(
        |event| !matches!(&event.kind, EventKind::Diagnostic(d) if d.code == "CacheRegression")
    ));
}

#[tokio::test]
async fn claude_api_key_catalog_refresh_keeps_admitted_runs_and_applies_to_new_runs() {
    refresh_between_tool_turns().await;
}

/// The model as a pin-bearing run's reload sees it: thinking with budgets, native effort, no
/// adaptive thinking (the Claude Opus 4.5 shape).
fn manual_listing(id: &str) -> Value {
    json!({"data":[{
        "id": id,
        "display_name": id,
        "capabilities": {
            "effort": {"supported": true, "low": {"supported": true},
                "medium": {"supported": true}, "high": {"supported": true}},
            "thinking": {"supported": true, "types": {
                "adaptive": {"supported": false},
                "enabled": {"supported": true},
                "disabled": {"supported": true}}}
        }
    }],"has_more":false})
}

/// A listing the next model composed against `server` is verified with.
async fn mount_listing(server: &MockServer, listing: Value) {
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", TOKEN))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
}

fn agent_tools() -> Vec<ToolSpec> {
    ["read", "inspect_run"]
        .map(|name| ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: name.into(),
            description: "A tool".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"},"run_id":{"type":"string"}}}),
        })
        .to_vec()
}

/// One run's conversation, driven a turn at a time through whichever model is given.
struct Chat {
    run: &'static str,
    model_id: &'static str,
    messages: Vec<Message>,
    turns: usize,
}

impl Chat {
    fn new(run: &'static str, model_id: &'static str) -> Self {
        Self {
            run,
            model_id,
            messages: vec![
                Message {
                    role: MessageRole::System,
                    content: vec![ContentBlock::Text {
                        text: "Stable instructions. ".repeat(50),
                    }],
                },
                Message {
                    role: MessageRole::User,
                    content: vec![ContentBlock::Text {
                        text: "Read twice".into(),
                    }],
                },
            ],
            turns: 0,
        }
    }

    /// Sends the next request; a refusal leaves the conversation as it was.
    async fn turn(
        &mut self,
        model: &runtime::compose::RoutedModel,
        bus: &Arc<EventBus>,
        effort: Option<&str>,
    ) -> Result<(), runtime::RuntimeError> {
        let invocation = AgentInvocationContext {
            run_id: self.run.into(),
            model_preference: Some(ModelPreference {
                profile: "claude".into(),
                model: Some(self.model_id.into()),
                reasoning_effort: effort.map(str::to_owned),
                daybreak: Default::default(),
                speed: Default::default(),
            }),
            ..Default::default()
        };
        let response = model
            .complete_streaming(
                &invocation,
                Role::Worker,
                &self.messages,
                &agent_tools(),
                bus,
            )
            .await?;
        self.messages.push(Message {
            role: MessageRole::Assistant,
            content: response.message.content.clone(),
        });
        let call = response
            .message
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            });
        self.messages.push(Message {
            role: MessageRole::User,
            content: vec![match call {
                Some(tool_call_id) => ContentBlock::ToolResult {
                    tool_call_id,
                    content: vec![ToolResultContent::Text {
                        text: format!("result-{}\n", self.turns).repeat(2_000),
                    }],
                    is_error: false,
                },
                None => ContentBlock::Text {
                    text: format!("continue-{}", self.turns),
                },
            }],
        });
        self.turns += 1;
        Ok(())
    }
}

fn adaptive_wire() -> Value {
    json!({"type":"adaptive","display":"summarized"})
}

// Given: Claude Sonnet 5.6 and Opus 5.6, which no table of the product lists, described by the
//        Models API as supporting `xhigh` and `max`
// When: a run sends several turns at the highest effort each supports, then one without an effort
// Then: the wire carries adaptive thinking and exactly that effort on every turn, the model list is
//       fetched once, and the input-derived mock cache and the independent oracle both reuse the
//       whole previous prompt; no effort sends no reasoning controls
#[tokio::test]
async fn claude_5_6_models_are_served_by_what_the_models_api_says() {
    let levels: Vec<String> = ["low", "medium", "high", "xhigh", "max"]
        .map(str::to_owned)
        .to_vec();
    for (model_id, effort) in [("claude-sonnet-5-6", "xhigh"), ("claude-opus-5-6", "max")] {
        let harness = harness_for(
            model_id,
            adaptive_listing(model_id, &["low", "medium", "high", "xhigh", "max"]),
            Some(levels.clone()),
            3,
            Limit::Preset(128_000),
        )
        .await;
        let mut chat = Chat::new("claude-5-6-run", model_id);
        for _ in 0..3 {
            chat.turn(&harness.model, &harness.bus, Some(effort))
                .await
                .unwrap();
        }
        let oracle = harness.oracle.lock().unwrap();
        assert_eq!(oracle.requests.len(), 3, "{model_id}");
        for body in &oracle.requests {
            assert_eq!(body["thinking"], adaptive_wire(), "{model_id}");
            assert_eq!(
                body["output_config"],
                json!({"effort": effort}),
                "{model_id}"
            );
            assert!(body.get("context_management").is_none());
        }
        for index in 1..3 {
            mock_openai::cache_contract::assert_append_only(
                mock_openai::cache_contract::CacheProtocol::Anthropic,
                &oracle.model_inputs[index - 1],
                &oracle.model_inputs[index],
            )
            .unwrap();
            assert!(oracle.cached[index] >= oracle.prompts[index - 1].len() as u64);
        }
    }

    let model_id = "claude-sonnet-5-6";
    let harness = harness_for(
        model_id,
        adaptive_listing(model_id, &["low", "medium", "high", "xhigh", "max"]),
        None,
        1,
        Limit::Preset(128_000),
    )
    .await;
    Chat::new("claude-5-6-plain", model_id)
        .turn(&harness.model, &harness.bus, None)
        .await
        .unwrap();
    let oracle = harness.oracle.lock().unwrap();
    for field in ["thinking", "output_config", "context_management"] {
        assert!(oracle.requests[0].get(field).is_none(), "{field}");
    }
}

// Given: a run whose first request was sent on a model described as taking thinking budgets
// When: the composition is reloaded with the model described as adaptive (the run's pin store is
//       carried over), and a later description no longer supports the pinned effort
// Then: the run keeps sending the budget it started with and reuses its whole prompt, a new run
//       takes the new description, a pin the model no longer supports is refused before sending
//       with its reason and left as it was, and another effort derives again and goes through
#[tokio::test]
async fn a_runs_pin_survives_a_reload_and_is_refused_not_changed() {
    let model_id = "claude-opus-4-5";
    let levels: Vec<String> = ["low", "medium", "high"].map(str::to_owned).to_vec();
    let a = harness_for(
        model_id,
        manual_listing(model_id),
        Some(levels.clone()),
        4,
        Limit::Preset(128_000),
    )
    .await;
    let uri = a.server.uri();
    let budget = json!({"type":"enabled","budget_tokens":16384});
    let mut run = Chat::new("pinned-run", model_id);
    run.turn(&a.model, &a.bus, Some("high")).await.unwrap();
    assert_eq!(a.oracle.lock().unwrap().requests[0]["thinking"], budget);

    // Reload: the same store, the model now described as adaptive.
    mount_listing(
        &a.server,
        listing_with(model_id, &["low", "medium", "high"], true),
    )
    .await;
    let (b, b_bus, _b_dir, _b_catalog) =
        compose_for(&uri, model_id, Some(levels.clone()), Limit::Preset(128_000));
    b.adopt_reasoning_pins(&a.model.reasoning_pins().unwrap());
    run.turn(&b, &b_bus, Some("high")).await.unwrap();
    Chat::new("fresh-run", model_id)
        .turn(&b, &b_bus, Some("high"))
        .await
        .unwrap();

    // A later description no longer supports the pinned effort.
    mount_listing(&a.server, listing_with(model_id, &["low"], true)).await;
    let (d, d_bus, _d_dir, _d_catalog) =
        compose_for(&uri, model_id, Some(levels), Limit::Preset(128_000));
    d.adopt_reasoning_pins(&a.model.reasoning_pins().unwrap());
    let refused = run
        .turn(&d, &d_bus, Some("high"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("effort \"high\" pinned as enabled budget 16384 is no longer supported by claude-opus-4-5"),
        "{refused}"
    );
    assert!(refused.contains("To continue,"), "{refused}");
    assert_eq!(
        a.oracle.lock().unwrap().requests.len(),
        3,
        "nothing was sent"
    );
    run.turn(&d, &d_bus, Some("low")).await.unwrap();

    let oracle = a.oracle.lock().unwrap();
    assert_eq!(oracle.requests.len(), 4);
    // Requests 0 and 1 are the pinned run before and after the reload.
    for index in [0, 1] {
        assert_eq!(oracle.requests[index]["thinking"], budget, "{index}");
        assert_eq!(
            oracle.requests[index]["output_config"],
            json!({"effort": "high"})
        );
    }
    assert_eq!(
        oracle.requests[2]["thinking"],
        adaptive_wire(),
        "a new run takes the new description"
    );
    mock_openai::cache_contract::assert_append_only(
        mock_openai::cache_contract::CacheProtocol::Anthropic,
        &oracle.model_inputs[0],
        &oracle.model_inputs[1],
    )
    .unwrap();
    assert_eq!(oracle.requests[3]["thinking"], adaptive_wire());
    assert_eq!(
        oracle.requests[3]["output_config"],
        json!({"effort": "low"})
    );
}

// Given: a Claude API-key profile whose Models API fails (503, its body naming a secret and a URL)
// When: a run asks for a turn, asks again, and the composition is then reloaded against a healthy API
// Then: it is refused before anything is sent with the failure's kind and how to recover, the
//       upstream body, the secret and the URL reach neither the error nor a diagnostic, the failure
//       is kept (one listing request only) until the reload, and the reloaded composition serves it
#[tokio::test]
async fn a_failed_model_listing_is_refused_by_kind_kept_until_reload_and_then_recovered() {
    let model_id = "claude-sonnet-4-6";
    let levels: Vec<String> = ["low", "medium", "high"].map(str::to_owned).to_vec();
    let server = MockServer::start().await;
    let oracle = Arc::new(Mutex::new(Oracle::default()));
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(503).set_body_string(
                "overloaded: key sk-ant-leak at https://internal.example/v1/models",
            ),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ClaudeEndpoint(oracle.clone()))
        .mount(&server)
        .await;
    let (model, bus, _dir, _catalog) = compose_for(
        &server.uri(),
        model_id,
        Some(levels.clone()),
        Limit::Preset(128_000),
    );
    let mut events = bus.subscribe();
    let mut run = Chat::new("listing-run", model_id);
    let expected = "model list could not be fetched (http error (status 503): Anthropic Models API (/v1/models) request failed); kept until the next reload: reload to verify again";
    for _ in 0..2 {
        let error = run
            .turn(&model, &bus, Some("high"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        for leaked in ["sk-ant-leak", "internal.example", "overloaded"] {
            assert!(!error.contains(leaked), "{error}");
        }
    }
    let pending = events.drain_pending_snapshot();
    let seen = format!("{pending:?}");
    for leaked in ["sk-ant-leak", "internal.example", "overloaded"] {
        assert!(!seen.contains(leaked), "{leaked} reached the event stream");
    }
    // The refusal is also a diagnostic for the run, with the failure's kind and how to recover.
    let unavailable: Vec<_> = pending
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Diagnostic(diagnostic) if diagnostic.code == "ProviderUnavailable" => {
                Some(diagnostic)
            }
            _ => None,
        })
        .collect();
    assert!(
        !unavailable.is_empty(),
        "the refusal is reported as a diagnostic"
    );
    for diagnostic in unavailable {
        assert_eq!(diagnostic.run_id.as_deref(), Some("listing-run"));
        assert!(
            diagnostic.detail.contains(expected),
            "{}",
            diagnostic.detail
        );
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.method.as_str() == "GET")
            .count(),
        1,
        "a failed verification is kept until the composition is replaced"
    );
    assert!(requests.iter().all(|r| r.method.as_str() != "POST"));

    mount_listing(
        &server,
        adaptive_listing(model_id, &["low", "medium", "high"]),
    )
    .await;
    let (reloaded, reloaded_bus, _dir2, _catalog2) = compose_for(
        &server.uri(),
        model_id,
        Some(levels),
        Limit::Preset(128_000),
    );
    run.turn(&reloaded, &reloaded_bus, Some("high"))
        .await
        .unwrap();
    assert_eq!(
        oracle.lock().unwrap().requests[0]["thinking"],
        adaptive_wire()
    );
}
