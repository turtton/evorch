//! The input of a product configuration through the `agent-sdk` backend, measured
//! offline (ADR 0048, stage-1 product input size, not a token measurement). The product's own
//! instructions and tools (the standard tool set and the runtime's meta operations
//! for the role) go through the real routing, runtime and bundle; a loopback mock
//! records what the Claude Code process actually sent. The same conversation through
//! the native transport gives the comparison.
//!
//! No offline tokenizer of the Claude models exists, and the network is closed, so
//! these are **bytes** of the cache-relevant input (system without the per-request
//! billing header, tools, messages, `cache_control` removed) and a **token estimate of
//! one token per four bytes**, the product's own estimator convention. Neither is a
//! token measurement; the table says so, and stage 2 needs a validated count.
#![cfg(target_os = "linux")]
mod claude_agent_sdk_support;

use std::sync::{Arc, Mutex};

use claude_agent_sdk_support::mock::BYTES_PER_TOKEN;
use claude_agent_sdk_support::*;
use event_bus::AgentRunPhase;
use runtime::Role;
use serde_json::{Value, json};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn strip(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("cache_control");
            map.values_mut().for_each(strip);
        }
        Value::Array(items) => items.iter_mut().for_each(strip),
        _ => {}
    }
}

/// (system, tools, messages) bytes of a Messages body, as the cache sees them.
fn parts(body: &Value) -> (usize, usize, usize) {
    let size = |value: &Value| {
        let mut value = value.clone();
        strip(&mut value);
        serde_json::to_vec(&value).unwrap().len()
    };
    let mut system = body["system"].clone();
    if let Value::Array(blocks) = &mut system {
        blocks.retain(|b| {
            !b["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("x-anthropic-billing-header"))
        });
    }
    (size(&system), size(&body["tools"]), size(&body["messages"]))
}

#[derive(Clone, Default)]
struct NativeEndpoint(Arc<Mutex<Vec<(Value, Value)>>>);

/// The output limit the preset of `config_with` asks for.
const OUTPUT_LIMIT: u64 = 64_000;

impl Respond for NativeEndpoint {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let raw: Value = serde_json::from_slice(&request.body).unwrap();
        let model_input = mock_openai::claude_contract::claude_model_input(&request.body)
            .unwrap_or_else(|error| panic!("native request: {error}"));
        self.0
            .lock()
            .unwrap()
            .push((model_input, raw["max_tokens"].clone()));
        let events = [
            (
                "message_start",
                json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            ),
            (
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ];
        let body: String = events
            .iter()
            .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
            .collect();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }
}

struct Row {
    backend: &'static str,
    role: &'static str,
    turn: &'static str,
    system: usize,
    tools: usize,
    messages: usize,
}

impl Row {
    fn total(&self) -> usize {
        self.system + self.tools + self.messages
    }
}

async fn sdk_rows(role: Role, label: &'static str) -> Vec<Row> {
    let rig = Rig::start_product().await.with_storage();
    let mut events = rig.bus.subscribe();
    let run = rig.chat_as(role, "sdk-size", "Summarize the repository layout.");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run, "Now list the open risks.".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let requests = rig.mock.requests();
    assert_eq!(requests.len(), 2);
    // The limit is in effect on the request the Claude Code process really sent.
    for request in &requests {
        assert_eq!(request.body["max_tokens"], OUTPUT_LIMIT);
    }
    let rows = requests
        .iter()
        .zip(["first", "follow-up"])
        .map(|(request, turn)| {
            let (system, tools, messages) = parts(&request.body);
            Row {
                backend: "agent-sdk",
                role: label,
                turn,
                system,
                tools,
                messages,
            }
        })
        .collect();
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    rows
}

async fn native_rows(role: Role, label: &'static str) -> Vec<Row> {
    let server = MockServer::start().await;
    let endpoint = NativeEndpoint::default();
    Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/messages"))
        .respond_with(endpoint.clone())
        .mount(&server)
        .await;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":[{"id":MODEL}],"has_more":false})),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn sandbox::credential::CredentialStore> = Arc::new(
        sandbox::credential::FileCredentialStore::open(dir.path().join("credentials")).unwrap(),
    );
    store
        .set(
            PROFILE,
            &sandbox::credential::Secret::from(
                json!({"access_token":"t","refresh_token":"r","expires_at":4102444800u64})
                    .to_string(),
            ),
        )
        .unwrap();
    let mut profile = config::ProviderProfileConfig {
        provider_type: config::ProviderTypeConfig::AnthropicSubscription,
        api_protocol: config::ApiProtocolConfig::AnthropicMessages,
        base_url: server.uri(),
        credential: config::CredentialRefConfig::Keyring {
            service: "evorch".into(),
            account: PROFILE.into(),
        },
        models: vec![config::ModelEntryConfig::enabled(MODEL)],
        default_model: MODEL.into(),
        ..Default::default()
    };
    profile.backend = Some(config::ProviderBackendConfig::Native);
    let config = config_with(profile);
    let bus = Arc::new(event_bus::EventBus::new(1024));
    let model = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: store,
            event_bus: Some(bus.clone()),
            env: Arc::new(routing::MapEnv::from_iter([("UNUSED", "x")])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
        Some(test_support::model_catalog_dir()),
    )
    .unwrap();
    let executor = tools::ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    );
    let runtime = runtime::AgentRuntime::new(bus.clone(), Arc::new(executor), model)
        .with_config_prompts(&runtime::CatalogBuildInput {
            config: &config,
            user_presets_dir: None,
            available_agents: &[],
            available_skills: &[],
        })
        .unwrap();
    let dir2 = test_socket_dir::SplitDir::new();
    let db_config = storage::StorageConfig {
        db_path: dir2.path().join("native.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(db_config.clone()).unwrap();
    let runtime = runtime.with_run_store(runtime::RunStore::open(&db_config, db.handle()).unwrap());
    let mut events = bus.subscribe();
    let run = runtime
        .delegate_chat(
            "native-size",
            role,
            "Summarize the repository layout.".into(),
            runtime::RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                model_preference: Some(runtime::ModelPreference {
                    profile: PROFILE.into(),
                    model: Some(MODEL.into()),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
                ..Default::default()
            },
        )
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    runtime
        .send_message(run, "Now list the open risks.".into())
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    let inputs = endpoint.0.lock().unwrap().clone();
    assert_eq!(inputs.len(), 2);
    // The same limit is in effect on the native request, so the two inputs are compared
    // under the same generation settings.
    for (_, limit) in &inputs {
        assert_eq!(*limit, OUTPUT_LIMIT);
    }
    inputs
        .iter()
        .zip(["first", "follow-up"])
        .map(|((body, _), turn)| {
            let (system, tools, messages) = parts(body);
            Row {
                backend: "native",
                role: label,
                turn,
                system,
                tools,
                messages,
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn product_input_of_the_sdk_backend_against_native() {
    let mut rows = Vec::new();
    for (role, label) in [
        (Role::Worker, "worker"),
        (Role::Orchestrator, "orchestrator"),
    ] {
        rows.extend(sdk_rows(role, label).await);
        rows.extend(native_rows(role, label).await);
    }
    eprintln!(
        "INPUT_SIZE counting: bytes of system+tools+messages (billing header and cache_control excluded); tokens = ceil(bytes/{BYTES_PER_TOKEN}), an estimate, not a tokenizer count"
    );
    eprintln!(
        "INPUT_SIZE backend role turn system_bytes tools_bytes messages_bytes total_bytes est_tokens"
    );
    for row in &rows {
        eprintln!(
            "INPUT_SIZE {} {} {} {} {} {} {} {}",
            row.backend,
            row.role,
            row.turn,
            row.system,
            row.tools,
            row.messages,
            row.total(),
            row.total().div_ceil(BYTES_PER_TOKEN)
        );
    }
    let max = |backend: &str| {
        rows.iter()
            .filter(|r| r.backend == backend)
            .map(Row::total)
            .max()
            .unwrap()
    };
    eprintln!(
        "INPUT_SIZE max sdk={} bytes (~{} tokens) native={} bytes (~{} tokens)",
        max("agent-sdk"),
        max("agent-sdk").div_ceil(BYTES_PER_TOKEN),
        max("native"),
        max("native").div_ceil(BYTES_PER_TOKEN)
    );
    // The SDK adds its own preamble on top of the host's instructions: its input is not
    // smaller than the native one for the same product configuration.
    assert!(max("agent-sdk") >= max("native"));
}
