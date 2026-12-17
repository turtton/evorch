//! Which backend a subscription profile's request reaches (ADR 0048 stage 3): the choice a run
//! fixed when it began, never the configuration of the day.

use config::SubscriptionBackend::{AgentSdk, Native};
use routing::factory::SubscriptionClients;

use super::*;

type Requests = Arc<Mutex<Vec<ChatRequest>>>;

fn sent(requests: &Requests) -> usize {
    requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len()
}

/// A model whose only profile is a subscription profile with a native and an SDK client, each
/// recording what it is asked to send. `new_run` is what the configuration gives new runs.
fn model(
    new_run: config::SubscriptionBackend,
    explicit: bool,
) -> (RoutedModel, Requests, Requests) {
    let (mut model, _) = routed_model(Ok(response()), "model-a", None);
    let native: Requests = Arc::default();
    let sdk: Requests = Arc::default();
    let stub = |requests: &Requests| -> Arc<dyn providers::ProviderClient> {
        Arc::new(StubClient {
            result: Ok(response()),
            requests: Arc::clone(requests),
        })
    };
    let provider = model.providers.get_mut("local").unwrap();
    provider.profile.provider_type = ProviderType::AnthropicSubscription;
    provider.profile.new_run_backend = Some(new_run);
    provider.profile.backend_explicit = explicit;
    provider.subscription = Some(SubscriptionClients {
        native: stub(&native),
        sdk: stub(&sdk),
    });
    provider.client = if new_run == Native {
        stub(&native)
    } else {
        stub(&sdk)
    };
    (model, native, sdk)
}

fn marker(pins: &[crate::RoutePinRecord]) -> Vec<(String, String, String)> {
    pins.iter()
        .filter(|pin| pin.chain == crate::compose::backend::BACKEND_PIN_CHAIN)
        .map(|pin| (pin.chain.clone(), pin.profile.clone(), pin.model.clone()))
        .collect()
}

// Given: a configuration whose new runs use the SDK, and a run admitted under it
// When: the run sends, the configuration is rolled back to an explicit native backend, and the
//       run's saved pins reach a model of the rolled-back configuration (a reload or restart)
// Then: the run kept the SDK, and a run admitted after the rollback is on native
#[tokio::test]
async fn a_run_keeps_the_backend_it_began_on_when_the_configuration_changes() {
    let (before, native, sdk) = model(AgentSdk, false);
    before.pin_new_run_backends("began-on-sdk");
    complete(&before, "began-on-sdk").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
    let saved = before.route_pins("began-on-sdk");
    assert_eq!(
        marker(&saved),
        [(
            "@backend".to_owned(),
            "local".to_owned(),
            "agent-sdk".to_owned()
        )]
    );

    let (after, native, sdk) = model(Native, true);
    after.restore_route_pins("began-on-sdk", &saved);
    complete(&after, "began-on-sdk").await.unwrap();
    assert_eq!(
        (sent(&native), sent(&sdk)),
        (0, 1),
        "an old SDK run stays on the SDK"
    );

    after.pin_new_run_backends("after-rollback");
    complete(&after, "after-rollback").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (1, 1), "a new run is native");
}

// Given: a run with no saved choice, which therefore began before the default changed, and a
//        run that began on the new default but was never sent anything
// When: each is asked to send, and the unsent one is saved and restored into a fresh model
// Then: the old run goes to native and is saved as such; the unsent new run is on the SDK before
//       and after the restart
#[tokio::test]
async fn a_run_without_a_saved_choice_is_a_run_from_before_and_stays_native() {
    let (model, native, sdk) = model(AgentSdk, false);
    complete(&model, "before-the-switch").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (1, 0));
    assert_eq!(
        marker(&model.route_pins("before-the-switch")),
        [(
            "@backend".to_owned(),
            "local".to_owned(),
            "native".to_owned()
        )]
    );

    model.pin_new_run_backends("unsent");
    let saved = model.route_pins("unsent");
    let (restarted, native, sdk) = self::model(AgentSdk, false);
    restarted.restore_route_pins("unsent", &saved);
    complete(&restarted, "unsent").await.unwrap();
    assert_eq!(
        (sent(&native), sent(&sdk)),
        (0, 1),
        "an unsent new run is still SDK"
    );
}

/// The model of a subscription profile loaded from `backend`, the way the core composes it.
fn model_from_config(backend: &str) -> (RoutedModel, Requests, Requests) {
    let loaded = config::Config::load_standalone_text(&format!(
        "[providers.claude]\ntype = \"anthropic-subscription\"\n\
         base_url = \"https://api.example.test\"\nmodels = [\"model-a\"]\n\
         default_model = \"model-a\"\n{backend}\n"
    ))
    .unwrap();
    let profile = ProviderProfile::try_from(("claude", &loaded.providers["claude"])).unwrap();
    model(profile.new_run_backend.unwrap(), profile.backend_explicit)
}

// Given: a profile whose `backend` only raises `max_resident_sessions`, and a run that began on
//        native (no saved backend choice, no SDK session record)
// When: the run is resumed on a model loaded from that configuration
// Then: it stays on native and is saved as native, exactly as with no `backend` at all; the
//       limit-only table is not a choice that moves old runs. A `backend` that names its own
//       launch is an explicit choice and still sends an old run to the SDK
#[tokio::test]
async fn a_limit_only_backend_does_not_move_a_run_that_began_on_native() {
    let (model, native, sdk) =
        model_from_config("backend = { type = \"agent-sdk\", max_resident_sessions = 4 }");
    complete(&model, "began-on-native").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (1, 0));
    assert_eq!(
        marker(&model.route_pins("began-on-native")),
        [(
            "@backend".to_owned(),
            "local".to_owned(),
            "native".to_owned()
        )]
    );

    let (explicit, native, sdk) = model_from_config(
        "backend = { type = \"agent-sdk\", live = { bundle = \"/nix/store/x\", \
         store = \"/var/lib/evorch/claude\", \
         expected_account = \"acct-0123456789abcdef0123456789abcdef\" } }",
    );
    complete(&explicit, "explicit-sdk").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
}

// Given: a run pinned on the SDK and a reconfigured model that replaces the running one
// When: the model is swapped and the run sends
// Then: the run's choice carried over and the request reached the replacement's SDK client
#[tokio::test]
async fn replacing_the_model_carries_a_runs_backend_over() {
    let (first, _, _) = model(AgentSdk, false);
    first.pin_new_run_backends("carried");
    let switchable = SwitchableModel::new(Arc::new(first));
    let (second, native, sdk) = model(Native, true);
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
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
}

// Given: a title request, which belongs to no run
// When: it is asked on a profile whose new runs use the SDK
// Then: it goes to the SDK client (which will refuse it), nothing is saved for it, and it is
//       never carried to the native client
#[tokio::test]
async fn a_request_that_belongs_to_no_run_takes_the_default_and_saves_nothing() {
    let (model, native, sdk) = model(AgentSdk, false);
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
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
    assert!(marker(&model.route_pins("title-thread-1")).is_empty());
}

// Given: a saved record that is not a backend word, and one for another run
// When: the pins are restored
// Then: the unreadable one is ignored for its run alone (it falls back to the rule for a run
//       without a choice) and the other run keeps its own
#[tokio::test]
async fn a_choice_that_cannot_be_read_affects_its_run_alone() {
    let (model, native, sdk) = model(AgentSdk, false);
    let pin = |profile: &str, word: &str| crate::RoutePinRecord {
        chain: crate::compose::backend::BACKEND_PIN_CHAIN.into(),
        position: 0,
        profile: profile.into(),
        model: word.into(),
        attributes: Default::default(),
    };
    model.restore_route_pins("broken", &[pin("local", "something-else")]);
    model.restore_route_pins("fine", &[pin("local", "agent-sdk")]);
    complete(&model, "broken").await.unwrap();
    complete(&model, "fine").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (1, 1));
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

async fn continue_chat(
    config: &storage::StorageConfig,
    storage: &storage::Storage,
    model: Arc<RoutedModel>,
) {
    let bus = Arc::new(EventBus::new(128));
    let runtime =
        crate::AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model)
            .with_run_store(crate::RunStore::open(config, storage.handle()).unwrap());
    let continued = runtime
        .delegate_chat(
            "thread",
            Role::Worker,
            "followup".into(),
            crate::RunConfig::default(),
        )
        .unwrap();
    assert_eq!(
        runtime.wait(continued).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
}

// Given: a new chat run admitted while new runs use the SDK, saved by a runtime that then stops
//        (its session record is the one a stopped core keeps)
// When: a runtime whose configuration has been rolled back to explicit native continues the chat
//       under the same run ID, after a new run on the thread was tried
// Then: the saved run record carries the choice made at admission (before anything was sent),
//       and the continuation is sent through the SDK client, not the native one; the new run,
//       which would hold the history without a session, is refused and sends nothing
#[tokio::test]
async fn a_new_run_saves_its_backend_at_admission_and_a_restart_continues_on_it() {
    let directory = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: directory.path().join("backend.sqlite3"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (first, first_native, first_sdk) = model(AgentSdk, false);
    let (runtime, run) = first_chat_turn(&config, &storage, Arc::new(first)).await;
    assert_eq!((sent(&first_native), sent(&first_sdk)), (0, 1));
    let database = storage::Database::open(&config).unwrap();
    let record = database.run_context(&run.to_string()).unwrap().unwrap();
    let descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    assert_eq!(
        marker(&descriptor.route_pins),
        [(
            "@backend".to_owned(),
            "local".to_owned(),
            "agent-sdk".to_owned()
        )]
    );
    drop(runtime);

    let (rolled_back, native, sdk) = model(Native, true);
    let bus = Arc::new(EventBus::new(128));
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        Arc::new(rolled_back),
    )
    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let new_run = runtime.delegate_chat(
        "thread",
        Role::Worker,
        "followup".into(),
        crate::RunConfig::default(),
    );
    assert!(new_run.is_err(), "{new_run:?}");
    assert_eq!((sent(&native), sent(&sdk)), (0, 0));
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
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
}

// Given: a saved chat run whose record has no backend choice (it began before the default
//        changed) and a configuration that now gives new runs the SDK
// When: a restarted runtime continues the chat
// Then: the continuation goes to the native client, and the run is not moved to the SDK
#[tokio::test]
async fn a_saved_run_without_a_choice_continues_on_native_after_the_default_changed() {
    let directory = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: directory.path().join("before.sqlite3"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (first, _, _) = model(Native, true);
    let (runtime, run) = first_chat_turn(&config, &storage, Arc::new(first)).await;
    let database = storage::Database::open(&config).unwrap();
    let mut record = database.run_context(&run.to_string()).unwrap().unwrap();
    let mut descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    descriptor
        .route_pins
        .retain(|pin| pin.chain != crate::compose::backend::BACKEND_PIN_CHAIN);
    record.config_json = serde_json::to_string(&descriptor).unwrap();
    storage.handle().upsert_run_context(&record).unwrap();
    drop(runtime);

    let (after, native, sdk) = model(AgentSdk, false);
    continue_chat(&config, &storage, Arc::new(after)).await;
    assert_eq!((sent(&native), sent(&sdk)), (1, 0));
}

/// The record format this build reads (`BINDING_FORMAT` of the SDK's store).
const RECORD_FORMAT: u32 = 2;

fn write_record_of(run: &str, profile: &str) {
    write_record(run, run, profile, RECORD_FORMAT);
}

/// Writes the SDK session record found in `run`'s directory, claiming to be `owner`'s and in
/// `format`.
fn write_record(run: &str, owner: &str, profile: &str, format: u32) {
    let dir = providers::provider::claude_agent_sdk::run_copy_dir(run).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let record = serde_json::json!({
        "format": format, "run_id": owner, "profile": profile, "account": "account",
        "session_id": "session",
        "versions": {"protocol": 1, "sdk": "sdk", "claude_code": "cli", "node": "node"},
        "model": "model-a", "system_digest": "s", "catalog_digest": "c",
        "max_output_tokens": null, "effort": null,
        "host": {"messages": 0, "fingerprint": "f"}, "sdk": null,
        "pending": [], "turns": 0, "holder": 0,
    });
    std::fs::write(dir.join("binding.json"), record.to_string()).unwrap();
}

// Given: a saved SDK session record of run "other" that belongs to ANOTHER profile, runs with no
//        saved choice, and a profile that is explicit native or names no backend
// When: the runs send on this profile
// Then: the other profile's record is no evidence about this one: they go to native; a record of
//       this very profile still makes its run an SDK run
#[tokio::test]
async fn another_profiles_session_record_is_not_this_profiles_choice() {
    let base = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(
        sandbox::SpawnLedger::new(),
        base.path(),
    )
    .unwrap();
    write_record_of("run-explicit-native", "another-profile");
    write_record_of("run-unset", "another-profile");
    write_record_of("run-own", "local");

    let (explicit_native, native, sdk) = model(Native, true);
    complete(&explicit_native, "run-explicit-native")
        .await
        .unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (1, 0));
    assert_eq!(
        marker(&explicit_native.route_pins("run-explicit-native")),
        [(
            "@backend".to_owned(),
            "local".to_owned(),
            "native".to_owned()
        )]
    );

    let (unset, native, sdk) = model(AgentSdk, false);
    complete(&unset, "run-unset").await.unwrap();
    assert_eq!(
        (sent(&native), sent(&sdk)),
        (1, 0),
        "a run of another profile's SDK record is not an SDK run here"
    );

    let (own, native, sdk) = model(Native, false);
    complete(&own, "run-own").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
}

// Given: SDK session records in a run's directory of another format, and one that names another
//        run as its owner, next to a good record
// When: the runs send on a profile that names no backend
// Then: the three runs with such a record fail on their own, with a reason and nothing sent, and
//       the good record still makes its run an SDK run
#[tokio::test]
async fn a_record_of_another_format_or_another_run_is_an_error_of_that_run_alone() {
    let base = tempfile::tempdir().unwrap();
    providers::provider::claude_agent_sdk::install_host_services(
        sandbox::SpawnLedger::new(),
        base.path(),
    )
    .unwrap();
    write_record(
        "run-old-format",
        "run-old-format",
        "local",
        RECORD_FORMAT - 1,
    );
    write_record(
        "run-new-format",
        "run-new-format",
        "local",
        RECORD_FORMAT + 1,
    );
    write_record(
        "run-other-owner",
        "run-someone-else",
        "local",
        RECORD_FORMAT,
    );
    write_record_of("run-good", "local");

    let (model, native, sdk) = model(AgentSdk, false);
    for run in ["run-old-format", "run-new-format", "run-other-owner"] {
        let error = complete(&model, run).await.expect_err(run);
        assert!(
            error.to_string().contains("could not be looked at"),
            "{run}: {error}"
        );
        assert!(
            marker(&model.route_pins(run)).is_empty(),
            "{run}: nothing is saved as its choice"
        );
    }
    assert_eq!((sent(&native), sent(&sdk)), (0, 0), "nothing was sent");
    complete(&model, "run-good").await.unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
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

// Given: runs on a profile whose new runs use the SDK, and a native run
// When: the SDK answers a side request and then an ordinary agent request of a run, and a native
//       run is answered
// Then: only the ordinary SDK answer is handed to the run's loop (once, naming the profile that
//       answered); the model itself marks nothing in the pins it saves
#[tokio::test]
async fn only_an_ordinary_sdk_answer_is_handed_to_the_loop_with_the_response() {
    let (model, native, sdk) = model(AgentSdk, false);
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

    let (native_model, native_sent, sdk_sent) = self::model(Native, true);
    native_model.pin_new_run_backends("native-run");
    complete(&native_model, "native-run").await.unwrap();
    assert_eq!((sent(&native_sent), sent(&sdk_sent)), (1, 0));
    assert_eq!(native_model.take_sdk_answer("native-run"), None);
    drop(native);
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
    let (fresh, _, _) = model(Native, true);
    fresh.restore_route_pins("run", &saved);
    assert_eq!(ends(&fresh.route_pins("run")), [("local".to_owned(), 4)]);
}

// Given: an SDK profile whose client fails
// When: an ordinary agent request of a new run is tried
// Then: the failure hands nothing to the loop
#[tokio::test]
async fn a_failed_sdk_attempt_hands_nothing_to_the_loop() {
    let (mut model, _native, _sdk) = model(AgentSdk, false);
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
    let (model, native, sdk) = model(AgentSdk, false);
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
    assert_eq!((sent(&native), sent(&sdk)), (0, 0));
    complete_with(
        &model,
        "pair-run",
        event_bus::RequestPurpose::Agent,
        &pair[..1],
    )
    .await
    .unwrap();
    assert_eq!((sent(&native), sent(&sdk)), (0, 1));
}
