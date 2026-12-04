//! `providers.<name>.max_concurrent_requests` through real runs: the limit counts every
//! inference request of the profile, a new run whose first choice is full passes to the next
//! member, and a run waits for its slot without any provider failure.
//!
//! Every wait in these tests is event-driven: a mock server tells when a request arrived
//! (`ResponseGate`), the registry announces a waiting run on the bus before it blocks, and a
//! gate releases a held response. Nothing sleeps and nothing is timed.
use std::sync::Arc;

use config::{Config, LoadOptions};
use event_bus::{AgentRunPhase, EventBus, EventKind, EventReceiver, LifecycleEvent, ProviderEvent};
use mock_openai::{ResponseGate, ScriptedResponse, StreamingMockOpenAi};
use routing::MapEnv;
use runtime::compose::{RoutedModel, compose_routed_model_shared};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, ModelSource, ProviderCapacity, Role,
    RunConfig, RunId, RuntimeComposition, WaitingObservation, compose_runtime,
};
use sandbox::credential::FileCredentialStore;
use tools::ToolExecutor;

const MODEL: &str = "mock-model";
const KEY_ENV: &str = "EVORCH_PROVIDER_CAPACITY_KEY";

/// A response held at its mock server until released, with the receiver of its arrivals.
struct Held {
    gate: ResponseGate,
    arrivals: Option<std::sync::mpsc::Receiver<()>>,
}

impl Held {
    fn new() -> Self {
        let (gate, arrivals) = ResponseGate::new();
        Self {
            gate,
            arrivals: Some(arrivals),
        }
    }

    fn script(&self, id: &str) -> ScriptedResponse {
        ScriptedResponse::text_stream(id, MODEL, ["held answer"]).with_gate(self.gate.clone())
    }

    /// Returns once a request has reached the mock and is waiting at the gate.
    async fn arrival(&mut self) {
        let arrivals = self.arrivals.take().expect("one arrival per Held");
        let arrivals = tokio::task::spawn_blocking(move || {
            arrivals.recv().expect("a request arrives");
            arrivals
        })
        .await
        .unwrap();
        self.arrivals = Some(arrivals);
    }

    fn release(&self) {
        self.gate.release();
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.gate.release();
    }
}

fn answer(id: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream(id, MODEL, ["answer"])
}

/// Releases held responses before the mock servers are dropped, even when a test fails.
struct ReleaseOnDrop(Vec<ResponseGate>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        for gate in &self.0 {
            gate.release();
        }
    }
}

struct World {
    _release: ReleaseOnDrop,
    _directory: tempfile::TempDir,
    runtime: AgentRuntime,
    receiver: EventReceiver,
    servers: Vec<StreamingMockOpenAi>,
    capacity: ProviderCapacity,
    model: Arc<RoutedModel>,
    /// Terminal phases already read off the bus, so that a run which ends while the test
    /// waits for another is not lost.
    ended: std::collections::BTreeMap<String, AgentRunPhase>,
}

/// One profile per script (`a`, `b`, ...), chained in that order for the worker. `limits[i]`
/// is the limit of the i-th profile.
fn world(scripts: Vec<Vec<ScriptedResponse>>, limits: &[Option<u32>]) -> World {
    world_holding(scripts, limits, &[])
}

/// [`world`], releasing the gates of `held` when the world is dropped.
fn world_holding(
    scripts: Vec<Vec<ScriptedResponse>>,
    limits: &[Option<u32>],
    held: &[&Held],
) -> World {
    let servers: Vec<_> = scripts
        .into_iter()
        .map(|script| {
            StreamingMockOpenAi::spawn_with_prompt_cache_models(script, vec![MODEL.into()])
        })
        .collect();
    let names: Vec<String> = (0..servers.len())
        .map(|index| char::from(b'a' + u8::try_from(index).unwrap()).to_string())
        .collect();
    let mut text = String::from("version = 3\n");
    for (index, name) in names.iter().enumerate() {
        text.push_str(&format!(
            "[providers.{name}]\ntype = \"openai-compatible\"\nbase_url = \"{}\"\napi_key_env = \"{KEY_ENV}\"\nmodels = [\"{MODEL}\"]\ndefault_model = \"{MODEL}\"\n",
            servers[index].base_url(),
        ));
        if let Some(limit) = limits[index] {
            text.push_str(&format!("max_concurrent_requests = {limit}\n"));
        }
        text.push_str(&format!(
            "[[routing.routes.{name}]]\nprofile = \"{name}\"\n"
        ));
    }
    let chain: Vec<String> = names
        .iter()
        .map(|name| format!("{{ route = \"{name}\" }}"))
        .collect();
    text.push_str(&format!(
        "[agents.worker]\nmodels = [{}]\n[compaction]\nsummarizer = \"structural\"\n",
        chain.join(", ")
    ));
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(directory.path().join(config::PROJECT_CONFIG_DIR)).unwrap();
    std::fs::write(config::project_main_config_path(directory.path()), text).unwrap();
    let config = Config::load(&LoadOptions {
        project_dir: Some(directory.path().into()),
        user_config_dir: Some(directory.path().join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(4096));
    let receiver = bus.subscribe();
    let credential_store: Arc<FileCredentialStore> =
        Arc::new(FileCredentialStore::open(directory.path().join("credentials")).unwrap());
    let env = Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")]));
    let capacity = ProviderCapacity::from_config(&config);
    let model = compose_routed_model_shared(
        &config,
        routing::ComposeDeps {
            credential_store: credential_store.clone(),
            event_bus: Some(bus.clone()),
            env: env.clone(),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
        Some(test_support::model_catalog_dir()),
        capacity.clone(),
    )
    .unwrap();
    let runtime = compose_runtime(RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.path().join("empty-user-config")),
        config: &config,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::new(bus)),
        credential_store,
        env,
        model_source: ModelSource::Fixed(model.clone() as Arc<dyn AgentModel>),
        workspace: None,
    })
    .unwrap()
    .runtime
    .with_sequential_run_ids();
    World {
        _release: ReleaseOnDrop(held.iter().map(|held| held.gate.clone()).collect()),
        _directory: directory,
        runtime,
        receiver,
        servers,
        capacity,
        model,
        ended: Default::default(),
    }
}

impl World {
    fn start(&self, prompt: &str) -> RunId {
        self.runtime
            .delegate_background(Role::Worker, prompt.into(), RunConfig::default())
    }

    /// Reads the bus until `matches` accepts an event, and returns it.
    async fn until(&mut self, matches: impl Fn(&EventKind) -> bool) {
        loop {
            let event = self.receiver.recv().await.unwrap();
            self.note(&event.kind);
            if matches(&event.kind) {
                return;
            }
        }
    }

    async fn finished(&mut self, run: RunId) -> AgentRunPhase {
        let id = run.to_string();
        loop {
            if let Some(phase) = self.ended.get(&id) {
                return *phase;
            }
            let event = self.receiver.recv().await.unwrap();
            self.note(&event.kind);
        }
    }

    fn note(&mut self, kind: &EventKind) {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) = kind
            && matches!(
                to,
                AgentRunPhase::Done | AgentRunPhase::Error | AgentRunPhase::Stopped
            )
        {
            self.ended.insert(run_id.clone(), *to);
        }
    }

    /// Returns once the registry has announced that `run` waits for a slot.
    async fn waiting(&mut self, run: RunId) {
        let id = run.to_string();
        let capacity = self.capacity.clone();
        self.until(|kind| {
            matches!(kind, EventKind::Lifecycle(LifecycleEvent::RunProgress { run_id, .. })
                if run_id == &id && capacity.is_waiting(&id))
        })
        .await;
    }

    fn pin_position(&self, run: RunId) -> Option<usize> {
        self.model
            .route_pins(&run.to_string())
            .first()
            .map(|pin| pin.position)
    }

    fn chat_requests(&self, server: usize) -> usize {
        self.servers[server]
            .recorded_requests()
            .iter()
            .filter(|request| request.path == "/v1/chat/completions")
            .count()
    }
}

// Given: one profile with a limit of 1 and a first run whose request is held at the mock.
// Then: a second run's request is not sent while the first is in flight, the second run is
// shown as waiting for the slot (and only then), nothing counts as a provider failure, and the
// request goes out the moment the first one ends.
#[tokio::test]
async fn a_second_request_waits_for_the_slot_and_is_shown_while_it_waits() {
    let mut first_held = Held::new();
    let mut world = world_holding(
        vec![vec![first_held.script("one"), answer("two")]],
        &[Some(1)],
        &[&first_held],
    );
    let first = world.start("first");
    first_held.arrival().await;
    assert_eq!(world.capacity.in_use("a"), 1);

    let second = world.start("second");
    world.waiting(second).await;

    let agents = world.runtime.list_agents();
    let shown = |run: RunId| {
        agents
            .iter()
            .find(|agent| agent.run_id == run)
            .unwrap()
            .waiting
    };
    assert_eq!(shown(second), Some(WaitingObservation::ProviderCapacity));
    assert_eq!(
        shown(first),
        None,
        "the run holding the slot is not waiting"
    );
    assert_eq!(world.chat_requests(0), 1, "only the first request was sent");

    first_held.release();
    assert_eq!(world.finished(first).await, AgentRunPhase::Done);
    assert_eq!(world.finished(second).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 2);
    assert_eq!(world.capacity.in_use("a"), 0);
    assert!(!world.capacity.is_waiting(&second.to_string()));
    assert!(
        world
            .runtime
            .list_agents()
            .iter()
            .all(|agent| agent.waiting.is_none())
    );
}

// Given: a run waiting for the only slot of its profile, and its summary as an agent reads it.
// Then: the wait is a display observation only: the JSON an agent gets does not carry it, and a
// provider failure or fallback never happened because of it.
#[tokio::test]
async fn a_wait_changes_nothing_an_agent_reads_and_is_no_provider_failure() {
    let mut held = Held::new();
    let mut world = world_holding(
        vec![vec![held.script("one"), answer("two")]],
        &[Some(1)],
        &[&held],
    );
    let first = world.start("first");
    held.arrival().await;
    let second = world.start("second");
    world.waiting(second).await;

    let waiting = world
        .runtime
        .list_agents()
        .into_iter()
        .find(|agent| agent.run_id == second)
        .unwrap();
    assert!(waiting.waiting.is_some());
    let json = serde_json::to_value(&waiting).unwrap();
    assert!(json.get("waiting").is_none(), "{json}");

    held.release();
    world.finished(first).await;
    world.finished(second).await;
    let mut failures = 0;
    while let Some(Ok(event)) = futures_util::FutureExt::now_or_never(world.receiver.recv()) {
        if matches!(
            event.kind,
            EventKind::Provider(
                ProviderEvent::RequestFailed { .. }
                    | ProviderEvent::CooldownStarted { .. }
                    | ProviderEvent::FallbackTriggered { .. }
            )
        ) {
            failures += 1;
        }
    }
    assert_eq!(failures, 0);
}

// Given: a run waiting for a slot. When: it is stopped.
// Then: it ends without ever sending, its wait is gone, and the slot that was held is untouched.
#[tokio::test]
async fn stopping_a_waiting_run_leaves_no_wait_and_no_slot_behind() {
    let mut held = Held::new();
    let mut world = world_holding(
        vec![vec![held.script("one"), answer("never")]],
        &[Some(1)],
        &[&held],
    );
    let first = world.start("first");
    held.arrival().await;
    let second = world.start("second");
    world.waiting(second).await;

    world
        .runtime
        .stop(second, runtime::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(world.finished(second).await, AgentRunPhase::Stopped);
    assert!(!world.capacity.is_waiting(&second.to_string()));
    assert_eq!(
        world.capacity.in_use("a"),
        1,
        "the first request still holds its slot"
    );
    assert_eq!(world.chat_requests(0), 1, "the stopped run sent nothing");

    held.release();
    assert_eq!(world.finished(first).await, AgentRunPhase::Done);
    assert_eq!(world.capacity.in_use("a"), 0);
}

// Given: a chain a, b and a limit of 1 on a, whose only slot a first run holds.
// Then: a new run's first request goes to b (nothing is sent to a for it), it is pinned to b,
// and nothing about the pass is a failure or a fallback.
#[tokio::test]
async fn a_full_first_choice_sends_a_new_run_to_the_next_member() {
    let mut held = Held::new();
    let mut world = world_holding(
        vec![vec![held.script("one")], vec![answer("two")]],
        &[Some(1), None],
        &[&held],
    );
    let first = world.start("first");
    held.arrival().await;
    assert_eq!(world.pin_position(first), Some(0));

    let second = world.start("second");
    assert_eq!(world.finished(second).await, AgentRunPhase::Done);
    assert_eq!(world.pin_position(second), Some(1));
    assert_eq!(world.chat_requests(0), 1, "a only ever saw the first run");
    assert_eq!(world.chat_requests(1), 1);
    assert!(!world.capacity.is_waiting(&second.to_string()));

    held.release();
    assert_eq!(world.finished(first).await, AgentRunPhase::Done);
    let mut fallbacks = 0;
    while let Some(Ok(event)) = futures_util::FutureExt::now_or_never(world.receiver.recv()) {
        if matches!(
            event.kind,
            EventKind::Provider(ProviderEvent::FallbackTriggered { .. })
        ) {
            fallbacks += 1;
        }
    }
    assert_eq!(fallbacks, 0);
}

// Given: both profiles of the chain full, each held by a run.
// Then: a third run waits on the first member, stays pinned to it when b frees up first, and
// is served by a when a frees up.
#[tokio::test]
async fn with_every_member_full_a_new_run_waits_on_the_first_and_does_not_move() {
    let (mut held_a, mut held_b) = (Held::new(), Held::new());
    let mut world = world_holding(
        vec![
            vec![held_a.script("a-one"), answer("a-two")],
            vec![held_b.script("b-one")],
        ],
        &[Some(1), Some(1)],
        &[&held_a, &held_b],
    );
    let first = world.start("first");
    held_a.arrival().await;
    let second = world.start("second");
    held_b.arrival().await;
    assert_eq!(world.pin_position(second), Some(1));

    let third = world.start("third");
    world.waiting(third).await;
    assert_eq!(
        world.pin_position(third),
        Some(0),
        "the first eligible member"
    );

    held_b.release();
    assert_eq!(world.finished(second).await, AgentRunPhase::Done);
    assert_eq!(world.capacity.in_use("b"), 0, "b is free now");
    assert!(
        world.capacity.is_waiting(&third.to_string()),
        "the run stays on a"
    );
    assert_eq!(world.pin_position(third), Some(0));
    assert_eq!(world.chat_requests(1), 1, "b never saw the third run");

    held_a.release();
    assert_eq!(world.finished(first).await, AgentRunPhase::Done);
    assert_eq!(world.finished(third).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 2);
    assert_eq!(world.chat_requests(1), 1);
}

// Given: no limit anywhere. Then: nothing is chosen at the start of a run: it is pinned by its
// first request as before, and runs never wait.
#[tokio::test]
async fn without_a_limit_nothing_changes() {
    let mut world = world(vec![vec![answer("one"), answer("two")]], &[None]);
    let first = world.start("first");
    let second = world.start("second");
    assert_eq!(world.finished(first).await, AgentRunPhase::Done);
    assert_eq!(world.finished(second).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 2);
    assert!(!world.capacity.has_limits());
    assert_eq!(world.capacity.in_use("a"), 0);
}

// Given: a limit of 1 and the invocation hooks the loop uses, called directly.
// Then: the first selection takes the slot (so a concurrent selection cannot), a selection that
// finds every member full holds nothing, and a reservation that is dropped frees its slot.
#[tokio::test]
async fn a_selection_owns_its_slot_until_it_is_used_or_dropped() {
    let world = world(vec![vec![], vec![]], &[Some(1), Some(1)]);
    let select = |run: &str| {
        let model = world.model.clone();
        let invocation = AgentInvocationContext {
            run_id: run.into(),
            ..Default::default()
        };
        async move {
            model
                .select_initial_provider(&invocation, Role::Worker, false)
                .await
                .unwrap()
        }
    };
    let first = select("r1").await.expect("a new run chooses");
    assert!(first.reservation.is_some());
    assert_eq!(world.capacity.in_use("a"), 1);
    let second = select("r2").await.expect("a new run chooses");
    assert!(second.reservation.is_some(), "b was free");
    assert_eq!(world.capacity.in_use("b"), 1);
    let third = select("r3").await.expect("a new run chooses");
    assert!(
        third.reservation.is_none(),
        "every member is full: no slot is held"
    );
    assert_eq!(world.capacity.in_use("a"), 1);
    assert_eq!(world.capacity.in_use("b"), 1);
    assert_eq!(
        world.model.route_pins("r3").first().map(|pin| pin.position),
        Some(0)
    );
    // A selection made again for a run that has chosen changes nothing.
    assert!(select("r1").await.is_none());
    assert_eq!(world.capacity.in_use("a"), 1);

    drop(first);
    assert_eq!(
        world.capacity.in_use("a"),
        0,
        "dropping the reservation frees the slot"
    );
    assert!(
        world
            .model
            .route_pins("r3")
            .first()
            .is_some_and(|pin| pin.position == 0),
        "a freed slot moves no run"
    );
    drop(second);
    assert_eq!(world.capacity.in_use("b"), 0);
}

// Given: an explicit model selection. Then: it never chooses by capacity.
#[tokio::test]
async fn an_explicit_selection_is_not_moved_by_a_full_profile() {
    let world = world(vec![vec![], vec![]], &[Some(1), None]);
    let held = world.capacity.try_acquire("a").unwrap();
    let invocation = AgentInvocationContext {
        run_id: "explicit".into(),
        model_preference: Some(runtime::ModelPreference {
            profile: "a".into(),
            model: None,
            reasoning_effort: None,
            speed: Default::default(),
            daybreak: Default::default(),
        }),
        ..Default::default()
    };
    let selection = world
        .model
        .select_initial_provider(&invocation, Role::Worker, false)
        .await
        .unwrap();
    assert!(selection.is_none());
    assert_eq!(world.capacity.in_use("b"), 0);
    drop(held);
}

fn config_with(limit: Option<u32>) -> (tempfile::TempDir, Config) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(directory.path().join(config::PROJECT_CONFIG_DIR)).unwrap();
    let limit = limit.map_or(String::new(), |limit| {
        format!("max_concurrent_requests = {limit}\n")
    });
    std::fs::write(
        config::project_main_config_path(directory.path()),
        format!(
            "version = 3\n[providers.a]\ntype = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1\"\napi_key_env = \"{KEY_ENV}\"\nmodels = [\"{MODEL}\"]\ndefault_model = \"{MODEL}\"\n{limit}"
        ),
    )
    .unwrap();
    let config = Config::load(&LoadOptions {
        project_dir: Some(directory.path().into()),
        user_config_dir: Some(directory.path().join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    (directory, config)
}

// Given: a registry built from a config with a limit, and the same profile in a reloaded config.
// Then: applying a config changes the limit without losing the slots in use, raising or removing
// it admits more requests at once, and lowering it only holds new ones back.
#[tokio::test]
async fn applying_a_reloaded_config_changes_the_limit_of_the_same_registry() {
    let (_first, two) = config_with(Some(2));
    let capacity = ProviderCapacity::from_config(&two);
    let shared = capacity.clone();
    let (one_guard, other_guard) = (
        capacity.try_acquire("a").unwrap(),
        capacity.try_acquire("a").unwrap(),
    );
    assert!(capacity.try_acquire("a").is_none());

    let (_second, three) = config_with(Some(3));
    capacity.apply_config(&three);
    let third = shared
        .try_acquire("a")
        .expect("a raised limit admits one more");
    assert!(shared.try_acquire("a").is_none());

    let (_third, one) = config_with(Some(1));
    capacity.apply_config(&one);
    assert_eq!(
        capacity.in_use("a"),
        3,
        "a lowered limit cuts nothing in flight"
    );
    drop((one_guard, other_guard));
    assert!(
        capacity.try_acquire("a").is_none(),
        "still at the lowered limit"
    );
    drop(third);
    let only = capacity.try_acquire("a").expect("under the lowered limit");

    let (_fourth, none) = config_with(None);
    capacity.apply_config(&none);
    assert!(!capacity.has_limits());
    let more = capacity.try_acquire("a").expect("no limit");
    assert_eq!(capacity.in_use("a"), 2);
    drop((only, more));
}
