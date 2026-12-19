//! Which backend a subscription profile's request reaches (ADR 0048 stage 3): the choice a run
//! fixed when it began, never the configuration of the day. The SDK is the only backend.

use config::SubscriptionBackend::AgentSdk;
use routing::factory::SubscriptionClients;

use super::*;

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

fn sent(requests: &Requests) -> usize {
    requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
}

/// A model whose only profile is a subscription profile with an SDK client recording what it is
/// asked to send.
fn model() -> (RoutedModel, Requests) {
    let (mut model, _) = routed_model(Ok(response()), "model-a", None);
    let sdk: Requests = Arc::default();
    let stub: Arc<dyn providers::ProviderClient> = Arc::new(StubClient {
        result: Ok(response()),
        requests: Arc::clone(&sdk),
    });
    let provider = model.providers.get_mut("local").unwrap();
    provider.profile.provider_type = ProviderType::AnthropicSubscription;
    provider.profile.new_run_backend = Some(AgentSdk);
    provider.profile.backend_explicit = false;
    provider.subscription = Some(SubscriptionClients {
        sdk: Arc::clone(&stub),
    });
    provider.client = stub;
    (model, sdk)
}

fn marker(pins: &[crate::RoutePinRecord]) -> Vec<(String, String, String)> {
    pins.iter()
        .filter(|pin| pin.chain == crate::compose::backend::BACKEND_PIN_CHAIN)
        .map(|pin| (pin.chain.clone(), pin.profile.clone(), pin.model.clone()))
        .collect()
}

fn agent_sdk_marker() -> Vec<(String, String, String)> {
    vec![(
        "@backend".to_owned(),
        "local".to_owned(),
        "agent-sdk".to_owned(),
    )]
}

// Given: runs saved with the retired `native` choice, a word this build does not know, no choice
//        at all (saved before choices existed), and the SDK
// When: their pins are restored and each run sends
// Then: every request reaches the SDK client and every run is saved as an SDK run: no saved
//       choice moves a run to another backend, and one that cannot be read affects its run alone
#[tokio::test]
async fn saved_runs_of_every_kind_of_choice_go_to_the_sdk() {
    let (model, sdk) = model();
    let pin = |word: &str| crate::RoutePinRecord {
        chain: crate::compose::backend::BACKEND_PIN_CHAIN.into(),
        position: 0,
        profile: "local".into(),
        model: word.into(),
        attributes: Default::default(),
    };
    model.restore_route_pins("retired", &[pin("native")]);
    model.restore_route_pins("unknown", &[pin("something-else")]);
    model.restore_route_pins("sdk", &[pin("agent-sdk")]);
    for run in ["retired", "unknown", "unpinned", "sdk"] {
        complete(&model, run).await.unwrap();
        assert_eq!(
            marker(&model.route_pins(run)),
            agent_sdk_marker(),
            "{run} is saved as an SDK run"
        );
    }
    assert_eq!(sent(&sdk), 4);
}

// Given: a run admitted on the SDK and a reconfigured model that replaces the running one
// When: the model is swapped and the run sends
// Then: the run's choice carried over and the request reached the replacement's SDK client
#[tokio::test]
async fn replacing_the_model_carries_a_runs_backend_over() {
    let (first, _) = model();
    first.pin_new_run_backends("carried");
    let switchable = SwitchableModel::new(Arc::new(first));
    let (second, sdk) = model();
    switchable.replace(Arc::new(second));
    switchable
        .complete(
            &AgentInvocationContext {
                run_id: "carried".into(),
                ..Default::default()
            },
            Role::Worker,
            &[Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "work".into(),
                }],
            }],
            &[],
        )
        .await
        .unwrap();
    assert_eq!(sent(&sdk), 1);
}

// Given: a title request, which belongs to no run
// When: it is asked on a profile whose new runs use the SDK
// Then: it goes to the SDK client (which will refuse it) and nothing is saved for it
#[tokio::test]
async fn a_request_that_belongs_to_no_run_takes_the_default_and_saves_nothing() {
    let (model, sdk) = model();
    model
        .complete(
            &AgentInvocationContext {
                run_id: "title-thread-1".into(),
                purpose: event_bus::RequestPurpose::Title,
                ..Default::default()
            },
            Role::Worker,
            &[Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: "name this".into(),
                }],
            }],
            &[],
        )
        .await
        .unwrap();
    assert_eq!(sent(&sdk), 1);
    assert!(marker(&model.route_pins("title-thread-1")).is_empty());
}

async fn first_chat_turn(
    config: &storage::StorageConfig,
    storage: &storage::Storage,
    model: Arc<RoutedModel>,
) -> (crate::AgentRuntime, crate::RunId) {
    let bus = Arc::new(EventBus::new(128));
    let runtime =
        crate::AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model)
            .with_run_store(crate::RunStore::open(config, storage.handle()).unwrap());
    let run = runtime.delegate_background(
        Role::Worker,
        "original".into(),
        crate::RunConfig {
            name: Some("chat:Worker:thread".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    (runtime, run)
}

// Given: a new chat run admitted while new runs use the SDK, saved by a runtime that then stops
//        (its session record is the one a stopped core keeps)
// When: a restarted runtime continues the chat under the same run ID, after a new run on the
//       thread was tried
// Then: the saved run record carries the choice made at admission (before anything was sent),
//       and the continuation is sent through the SDK client; the new run, which would hold the
//       history without a session, is refused and sends nothing
#[tokio::test]
async fn a_new_run_saves_its_backend_at_admission_and_a_restart_continues_on_it() {
    let directory = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: directory.path().join("backend.sqlite3"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (first, first_sdk) = model();
    let (runtime, run) = first_chat_turn(&config, &storage, Arc::new(first)).await;
    assert_eq!(sent(&first_sdk), 1);
    let database = storage::Database::open(&config).unwrap();
    let record = database.run_context(&run.to_string()).unwrap().unwrap();
    let descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    assert_eq!(marker(&descriptor.route_pins), agent_sdk_marker());
    drop(runtime);

    let (restarted, sdk) = model();
    let bus = Arc::new(EventBus::new(128));
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        Arc::new(restarted),
    )
    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let new_run = runtime.delegate_chat(
        "thread",
        Role::Worker,
        "followup".into(),
        crate::RunConfig::default(),
    );
    assert!(new_run.is_err(), "{new_run:?}");
    assert_eq!(sent(&sdk), 0);
    let base = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(
        sandbox::SpawnLedger::new(),
        base.path(),
    )
    .unwrap();
    write_record_of(&run.to_string(), "local");
    let mut events = bus.subscribe();
    runtime
        .continue_goal(run, "followup".into(), crate::RunConfig::default())
        .unwrap();
    loop {
        let event = events.recv().await.unwrap();
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::TurnCompleted {
            run_id,
            ..
        }) = event.kind
            && run_id == run.to_string()
        {
            break;
        }
    }
    assert_eq!(sent(&sdk), 1);
}

/// The record format this build reads (`BINDING_FORMAT` of the SDK's store).
const RECORD_FORMAT: u32 = 2;

/// Writes the SDK session record found in `run`'s directory.
fn write_record_of(run: &str, profile: &str) {
    let dir = providers::provider::claude_agent_sdk::run_copy_dir(run).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let record = serde_json::json!({
        "format": RECORD_FORMAT, "run_id": run, "profile": profile, "account": "account",
        "session_id": "session",
        "versions": {"protocol": 1, "sdk": "sdk", "claude_code": "cli", "node": "node"},
        "model": "model-a", "system_digest": "s", "catalog_digest": "c",
        "max_output_tokens": null, "effort": null,
        "host": {"messages": 0, "fingerprint": "f"}, "sdk": null,
        "pending": [], "turns": 0, "holder": 0,
    });
    std::fs::write(dir.join("binding.json"), record.to_string()).unwrap();
}

async fn complete_as(
    model: &RoutedModel,
    run_id: &str,
    purpose: event_bus::RequestPurpose,
) -> Result<ChatResponse, RuntimeError> {
    let work = [Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "work".to_string(),
        }],
    }];
    complete_with(model, run_id, purpose, &work).await
}

async fn complete_with(
    model: &RoutedModel,
    run_id: &str,
    purpose: event_bus::RequestPurpose,
    messages: &[Message],
) -> Result<ChatResponse, RuntimeError> {
    model
        .complete(
            &AgentInvocationContext {
                sdk_boundary: None,
                model_system_destination: None,
                review_basis: None,
                btw: None,
                attempts: None,
                turn: None,
                category: None,
                run_id: run_id.to_string(),
                model_preference: None,
                purpose,
                cache_observation: None,
                summary_stage: Default::default(),
                video_history: Default::default(),
            },
            Role::Worker,
            messages,
            &[],
        )
        .await
}

fn ends(pins: &[crate::RoutePinRecord]) -> Vec<(String, usize)> {
    pins.iter()
        .filter(|pin| pin.chain == crate::compose::backend::FIRST_SDK_END_PIN_CHAIN)
        .map(|pin| (pin.profile.clone(), pin.position))
        .collect()
}

// Given: runs on a profile whose new runs use the SDK
// When: the SDK answers a side request and then an ordinary agent request of a run
// Then: only the ordinary SDK answer is handed to the run's loop (once, naming the profile that
//       answered); the model itself marks nothing in the pins it saves
#[tokio::test]
async fn only_an_ordinary_sdk_answer_is_handed_to_the_loop_with_the_response() {
    let (model, sdk) = model();
    model.pin_new_run_backends("sdk-run");
    complete_as(&model, "sdk-run", event_bus::RequestPurpose::Compaction)
        .await
        .unwrap();
    assert_eq!(sent(&sdk), 1);
    assert_eq!(model.take_sdk_answer("sdk-run"), None, "a side request");
    complete(&model, "sdk-run").await.unwrap();
    assert_eq!(model.take_sdk_answer("sdk-run"), Some("local".to_owned()));
    assert_eq!(model.take_sdk_answer("sdk-run"), None, "taken once");
    assert!(ends(&model.route_pins("sdk-run")).is_empty());
}

// Given: a saved record of where the SDK first answered
// When: it is restored into a fresh model and the model saves the run's pins
// Then: the record is among them
#[tokio::test]
async fn a_saved_first_sdk_end_survives_a_restore() {
    let saved = [crate::RoutePinRecord {
        chain: crate::compose::backend::FIRST_SDK_END_PIN_CHAIN.into(),
        position: 4,
        profile: "local".into(),
        model: String::new(),
        attributes: Default::default(),
    }];
    let (fresh, _) = model();
    fresh.restore_route_pins("run", &saved);
    assert_eq!(ends(&fresh.route_pins("run")), [("local".to_owned(), 4)]);
}

// Given: an SDK profile whose client fails
// When: an ordinary agent request of a new run is tried
// Then: the failure hands nothing to the loop
#[tokio::test]
async fn a_failed_sdk_attempt_hands_nothing_to_the_loop() {
    let (mut model, _sdk) = model();
    let failing: Arc<dyn providers::ProviderClient> = Arc::new(StubClient {
        result: Err(ProviderError::Timeout),
        requests: Arc::default(),
    });
    let provider = model.providers.get_mut("local").unwrap();
    let clients = provider.subscription.as_mut().unwrap();
    clients.sdk = failing;
    model.pin_new_run_backends("failing");
    complete(&model, "failing").await.unwrap_err();
    assert_eq!(model.take_sdk_answer("failing"), None);
}

// Given: a history that ends in the pair of an SDK rejection nobody continued, and a run whose
//        session holds no rejection
// When: it is sent as an agent request or as any other kind of request
// Then: it is refused before any client is chosen, so that neither backend is asked; the same
//       history without the pair is sent as usual
#[tokio::test]
async fn a_history_that_ends_in_an_sdk_rejection_reaches_no_backend_without_a_held_session() {
    let (model, sdk) = model();
    model.pin_new_run_backends("pair-run");
    let mut pair = vec![
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "work".to_string(),
            }],
        },
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "toolu_rejected".into(),
                name: providers::SDK_UNAVAILABLE_TOOL.into(),
                input: serde_json::json!({"id": "1"}),
            }],
        },
    ];
    pair.extend(providers::provider::claude_agent_sdk::result_messages(&[
        providers::provider::claude_agent_sdk::HeldCall {
            call_id: "toolu_rejected".into(),
            content: "<tool_use_error>Error: No such tool available: GetTask</tool_use_error>"
                .into(),
            is_error: true,
        },
    ]));
    for purpose in [
        event_bus::RequestPurpose::Agent,
        event_bus::RequestPurpose::Compaction,
    ] {
        let refused = complete_with(&model, "pair-run", purpose, &pair)
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, RuntimeError::Model { reason }
                if reason == crate::sdk_rejection::CONTINUATION_REFUSED),
            "{purpose:?}: {refused:?}"
        );
    }
    assert_eq!(sent(&sdk), 0);
    complete_with(
        &model,
        "pair-run",
        event_bus::RequestPurpose::Agent,
        &pair[..1],
    )
    .await
    .unwrap();
    assert_eq!(sent(&sdk), 1);
}
