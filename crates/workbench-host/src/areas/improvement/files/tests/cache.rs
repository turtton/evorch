//! A person's confirmation reaches the runs that read the file only the way a hand edit
//! does (AGENTS.md cache gate): a run already going gets the new text appended and keeps
//! every byte it sent, a run started afterwards begins with the new text, and both keep
//! reusing their prefix. The edit is written by the host's own `confirm`, not by the test.
use super::*;
use event_bus::{AgentRunPhase, EventKind, LifecycleEvent, ProviderEvent};
use mock_openai::{
    ScriptedResponse, StreamingMockOpenAi,
    cache_contract::{CacheProtocol, assert_append_only},
};
use runtime::{ProjectTrust, Role, RulesSettings, RulesSource, RunConfig, RunId};
use serde_json::{Value, json};

const MODEL: &str = "mock-model";
const KEY_ENV: &str = "FILE_PROPOSAL_CACHE_TEST_KEY";
/// Only the old text and only the new text of the root `AGENTS.md` (see [`BEFORE`], [`AFTER`]).
const OLD_RULE: &str = "Run the formatter.";
const NEW_RULE: &str = "Run the formatter before committing.";

fn text(answer: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream("response", MODEL, [answer])
}

fn read(id: &str, path: &Path) -> ScriptedResponse {
    ScriptedResponse::tool_call(
        id,
        MODEL,
        0,
        id,
        "read",
        [json!({ "path": path }).to_string()],
    )
}

/// A runtime over the mock provider that reads the repository's `AGENTS.md` as the product
/// does, with the `read` tool.
fn runtime_over(mock: &StreamingMockOpenAi, parts: &Parts<'_>) -> AgentRuntime {
    let config_dir = parts.dir.join("config");
    std::fs::create_dir_all(config_dir.join(config::PROJECT_CONFIG_DIR)).unwrap();
    std::fs::write(
        config::project_main_config_path(&config_dir),
        format!(
            r#"
[providers.local]
type = "openai-compatible"
base_url = "{}"
api_key_env = "{KEY_ENV}"
models = ["{MODEL}"]
default_model = "{MODEL}"
[[routing.routes.worker]]
profile = "local"
[compaction]
context_window_tokens = 1000000
threshold = 0.95
"#,
            mock.base_url()
        ),
    )
    .unwrap();
    let config = config::Config::load(&config::LoadOptions {
        project_dir: Some(config_dir.clone()),
        user_config_dir: Some(config_dir.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let catalog = parts.dir.join("catalog");
    std::fs::create_dir_all(&catalog).unwrap();
    std::fs::write(
        catalog.join("models-dev.json"),
        r#"{"fetched_at":4102444800,"api":{}}"#,
    )
    .unwrap();
    let model = runtime::compose::compose_routed_model(
        &config,
        routing::ComposeDeps {
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(parts.dir.join("credentials"))
                    .unwrap(),
            ),
            event_bus: Some(parts.bus.clone()),
            env: Arc::new(routing::MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
        Some(catalog),
    )
    .unwrap();
    let mut executor = tools::ToolExecutor::new(parts.bus.clone());
    executor.register(Arc::new(tools::Read)).unwrap();
    let store = storage::StorageConfig {
        db_path: parts.database.to_path_buf(),
        ..Default::default()
    };
    AgentRuntime::new(parts.bus.clone(), Arc::new(executor), model)
        .with_run_store(runtime::RunStore::open(&store, parts.storage.clone()).unwrap())
        .with_project_rules(Arc::new(RulesSource::new(
            ProjectTrust::Approved,
            RulesSettings {
                context_window_tokens: 1_000_000,
                response_headroom_tokens: 16_384,
                max_injection_bytes: 65_536,
            },
            None,
            Some(parts.root.to_path_buf()),
            None,
        )))
}

async fn waiting(receiver: &mut event_bus::EventReceiver, run: RunId, usage: &mut Vec<(u64, u64)>) {
    loop {
        match receiver.recv().await.unwrap().kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                run_id: Some(id),
                input_tokens,
                cache_read_tokens,
                ..
            }) if id == run.to_string() => usage.push((input_tokens, cache_read_tokens)),
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) if run_id == run.to_string() => {
                assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
                if to == AgentRunPhase::Waiting {
                    return;
                }
            }
            _ => {}
        }
    }
}

fn mentions(request: &Value, marker: &str) -> usize {
    request.to_string().matches(marker).count()
}

fn system_of(request: &Value) -> Vec<&Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "system")
        .collect()
}

#[tokio::test]
async fn a_confirmed_edit_is_appended_to_a_running_run_and_starts_the_next_one() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(Vec::new(), vec![MODEL.into()]);
    let world = World::with_runtime(|parts| {
        std::fs::write(parts.root.join("x.rs"), "target contents\n").unwrap();
        runtime_over(&mock, parts)
    });
    let runtime = world.review.runtime.clone();
    let mut receiver = runtime.event_bus().subscribe();
    let target = world.root.join("x.rs");
    let config = || RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let (mut usage_a, mut usage_b) = (Vec::new(), Vec::new());

    // Run A reads a file under the root: the old `AGENTS.md` is in its System.
    mock.enqueue([read("first", &target), text("first turn")]);
    let a = runtime.delegate_background(Role::Worker, "Inspect".into(), config());
    waiting(&mut receiver, a, &mut usage_a).await;

    // A person confirms, through the host, an edit made while A is running.
    let proposal = world.pending("fp-cache");
    world
        .review
        .confirm(&world.root, &world.decide(&proposal, "op-confirm", DIGEST))
        .unwrap();
    assert_eq!(world.text(), AFTER);

    // A's next reading of the root's files finds the new text and appends it.
    mock.enqueue([read("again", &target), text("second turn")]);
    runtime.send_message(a, "Inspect again".into()).unwrap();
    waiting(&mut receiver, a, &mut usage_a).await;

    // Run B starts afterwards: its first request already has the new text.
    mock.enqueue([text("b first"), text("b second")]);
    let b = runtime.delegate_background(Role::Worker, "Inspect".into(), config());
    waiting(&mut receiver, b, &mut usage_b).await;
    runtime.send_message(b, "And more".into()).unwrap();
    waiting(&mut receiver, b, &mut usage_b).await;

    let requests: Vec<Value> = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect();
    assert_eq!(requests.len(), 6, "four of A, two of B");
    // A: the old text is in every request, the new text arrives with the reading after the
    // confirmation and only then.
    for (index, request) in requests[..4].iter().enumerate() {
        assert_eq!(mentions(request, OLD_RULE), 1, "A request {index}");
        assert_eq!(mentions(request, NEW_RULE), usize::from(index == 3));
    }
    for pair in [(0, 1), (1, 2), (2, 3)] {
        assert_append_only(CacheProtocol::OpenAi, &requests[pair.0], &requests[pair.1]).unwrap();
        assert_eq!(requests[pair.0]["tools"], requests[pair.1]["tools"]);
        assert_eq!(system_of(&requests[pair.0]), system_of(&requests[pair.1]));
        assert_eq!(
            requests[pair.0]["prompt_cache_key"],
            requests[pair.1]["prompt_cache_key"]
        );
    }
    // B starts from the new text alone, with the same tools, and keeps its own prefix.
    assert_eq!(mentions(&requests[4], NEW_RULE), 1);
    assert_eq!(mentions(&requests[4], OLD_RULE), 0);
    assert_eq!(requests[4]["tools"], requests[0]["tools"]);
    assert_append_only(CacheProtocol::OpenAi, &requests[4], &requests[5]).unwrap();
    assert_eq!(system_of(&requests[4]), system_of(&requests[5]));
    // The input-derived cache reads back each run's previous request whole.
    for (who, usage, count) in [("A", &usage_a, 4), ("B", &usage_b, 2)] {
        assert_eq!(usage.len(), count, "{who}: {usage:?}");
        for pair in usage.windows(2) {
            assert!(
                pair[1].1 >= pair[0].0,
                "{who} reads its previous request from the cache: {usage:?}"
            );
        }
    }
    runtime.cancel(a).unwrap();
    runtime.cancel(b).unwrap();
    runtime.wait(a).await.unwrap();
    runtime.wait(b).await.unwrap();
}
