//! A run's reasoning pin through a real runtime: the pin is saved with the run's stored record
//! and restored from it, never handed over directly. The mock cache is derived from the received
//! bytes, and `assert_append_only` is an independent check of the wire prefix.

use event_bus::{AgentRunPhase, DiagnosticSeverity, EventReceiver, LifecycleEvent};
use runtime::compose::{RoutedModel, SwitchableModel};
use runtime::{AgentRuntime, ModelPreferenceUpdate, RunConfig, RunId, RunStore};
use storage::{Database, Storage, StorageConfig};
use tools::ToolExecutor;

use super::*;

const MODEL: &str = "claude-opus-4-5";

fn levels() -> Vec<String> {
    ["low", "medium", "high"].map(str::to_owned).to_vec()
}

fn selection(effort: &str) -> ModelPreference {
    ModelPreference {
        profile: "claude".into(),
        model: Some(MODEL.into()),
        reasoning_effort: Some(effort.into()),
        daybreak: Default::default(),
        speed: Default::default(),
    }
}

fn budget(tokens: u64) -> Value {
    json!({"type": "enabled", "budget_tokens": tokens})
}

/// The Claude endpoint, answering with text only: the runs below have no tools to run.
async fn endpoint() -> (MockServer, Arc<Mutex<Oracle>>) {
    let server = MockServer::start().await;
    let oracle = Arc::new(Mutex::new(Oracle {
        answer_only: true,
        ..Oracle::default()
    }));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", TOKEN))
        .respond_with(ClaudeEndpoint(oracle.clone()))
        .mount(&server)
        .await;
    (server, oracle)
}

/// What a composition needs kept alive next to the model.
type Kept = (Arc<EventBus>, tempfile::TempDir, Option<tempfile::TempDir>);

/// A composition verified with `listing`: every composition below serves a request, so each
/// consumes exactly one listing.
async fn composed(server: &MockServer, listing: Value) -> (Arc<RoutedModel>, Kept) {
    mount_listing(server, listing).await;
    let (model, bus, credentials, catalog) =
        compose_for(&server.uri(), MODEL, Some(levels()), Limit::Preset(128_000));
    (model, (bus, credentials, catalog))
}

/// A runtime over a composition and the stored run records, like the one a restart starts.
struct World {
    runtime: AgentRuntime,
    live: SwitchableModel,
    events: EventReceiver,
}

fn world(model: Arc<RoutedModel>, stored: &StorageConfig, storage: &Storage) -> World {
    let bus = Arc::new(EventBus::new(4096));
    let live = SwitchableModel::new(model);
    let events = bus.subscribe();
    let runtime = AgentRuntime::new(
        Arc::clone(&bus),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(live.clone()),
    )
    .with_run_store(RunStore::open(stored, storage.handle()).unwrap())
    .with_compaction(config::CompactionConfig {
        context_window_tokens: 1_000_000,
        keep_recent_tokens: 1,
        cooldown_turns: 1,
        max_summary_bytes: 128,
        summarizer: config::SummarizerKind::Structural,
        ..config::CompactionConfig::default()
    });
    World {
        runtime,
        live,
        events,
    }
}

/// How a run stopped for the moment, and what the runtime told about its saved settings.
#[derive(Debug)]
struct Settled {
    phase: AgentRunPhase,
    reason: Option<String>,
    unreadable_warnings: usize,
}

impl World {
    /// Waits for the run to be waiting for input, done or failed.
    async fn settled(&mut self, run: RunId) -> Settled {
        let mut unreadable_warnings = 0;
        loop {
            let event = self.events.recv().await.unwrap();
            match event.kind {
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.code == "ReasoningPinUnreadable"
                        && diagnostic.run_id.as_deref() == Some(&run.to_string()) =>
                {
                    assert_eq!(diagnostic.severity, DiagnosticSeverity::Warning);
                    unreadable_warnings += 1;
                }
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    reason,
                    ..
                }) if run_id == run.to_string()
                    && matches!(
                        to,
                        AgentRunPhase::Waiting | AgentRunPhase::Done | AgentRunPhase::Error
                    ) =>
                {
                    return Settled {
                        phase: to,
                        reason,
                        unreadable_warnings,
                    };
                }
                _ => {}
            }
        }
    }

    async fn root(&mut self, goal: &str, effort: &str) -> RunId {
        let run = self.runtime.delegate_background(
            Role::Worker,
            goal.into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                model_preference: Some(selection(effort)),
                ..RunConfig::default()
            },
        );
        assert_eq!(self.settled(run).await.phase, AgentRunPhase::Waiting);
        run
    }

    /// A turn on a live run, waiting for it to be answered.
    async fn say(&mut self, run: RunId, text: &str) {
        self.runtime.send_message(run, text.into()).unwrap();
        let settled = self.settled(run).await;
        assert_eq!(settled.phase, AgentRunPhase::Waiting, "{settled:?}");
    }

    /// A turn on the same run, restored from its stored record when the runtime does not hold it.
    async fn continue_with(
        &mut self,
        run: RunId,
        text: &str,
        update: ModelPreferenceUpdate,
    ) -> Settled {
        let continued = self
            .runtime
            .continue_goal_with_model_update(run, text.into(), RunConfig::default(), update)
            .unwrap();
        assert_eq!(continued, run, "the same run");
        self.settled(run).await
    }
}

fn sent(oracle: &Arc<Mutex<Oracle>>) -> usize {
    oracle.lock().unwrap().requests.len()
}

/// Request `index` reuses the whole prompt of the one before it, by the input-derived cache and
/// by the independent wire-prefix check.
fn assert_reuses_previous(oracle: &Arc<Mutex<Oracle>>, index: usize) {
    let oracle = oracle.lock().unwrap();
    assert!(
        oracle.cached[index] >= oracle.prompts[index - 1].len() as u64,
        "request {index} reused {} of {} bytes",
        oracle.cached[index],
        oracle.prompts[index - 1].len()
    );
    mock_openai::cache_contract::assert_append_only(
        mock_openai::cache_contract::CacheProtocol::Anthropic,
        &oracle.model_inputs[index - 1],
        &oracle.model_inputs[index],
    )
    .unwrap();
}

fn thinking(oracle: &Arc<Mutex<Oracle>>, index: usize) -> Value {
    oracle.lock().unwrap().requests[index]["thinking"].clone()
}

fn storage_fixture() -> (tempfile::TempDir, StorageConfig, Storage, Database) {
    let directory = tempfile::tempdir().unwrap();
    let stored = StorageConfig {
        db_path: directory.path().join("runs.sqlite3"),
        ..Default::default()
    };
    let storage = Storage::open(stored.clone()).unwrap();
    let database = Database::open(&stored).unwrap();
    (directory, stored, storage, database)
}

/// The reasoning record in the run's stored descriptor.
fn saved_pin(database: &Database, run: RunId) -> Value {
    let record = database.run_context(&run.to_string()).unwrap().unwrap();
    let descriptor: Value = serde_json::from_str(&record.config_json).unwrap();
    descriptor["reasoning_pin"].clone()
}

/// Replaces the reasoning record in the run's stored descriptor, as another build would have
/// written it.
fn overwrite_saved_pin(database: &Database, storage: &Storage, run: RunId, value: Value) {
    let mut record = database.run_context(&run.to_string()).unwrap().unwrap();
    let mut descriptor: Value = serde_json::from_str(&record.config_json).unwrap();
    descriptor["reasoning_pin"] = value;
    record.config_json = descriptor.to_string();
    storage.handle().upsert_run_context(&record).unwrap();
}

// Given: a run whose first request was sent on a model described as taking thinking budgets
// When: the composition is reloaded with the model described as adaptive, the process restarts
//       and the run is restored from its stored record, the history is compacted, the effort is
//       then changed to one the model does not support, and to one it does
// Then: after the reload, the restart and the compaction the run keeps sending the budget it
//       started with, and each of these turns reuses the whole prompt before it (the first
//       request after the compaction starts the new prefix, the next reuses it); the unsupported
//       effort is refused before anything is sent and the run's history is kept; the supported
//       one derives again from the model as it is now, and the turn after it reuses the new prefix
#[tokio::test]
async fn a_pin_restored_from_the_stored_record_keeps_the_prefix_through_every_boundary() {
    let (server, oracle) = endpoint().await;
    let (_directory, stored, storage, database) = storage_fixture();
    let adaptive_too = || listing_with(MODEL, &["low", "medium", "high"], true);

    let (first, _first) = composed(&server, manual_listing(MODEL)).await;
    let mut before = world(first, &stored, &storage);
    let root = before.root("goal", "high").await;
    assert_eq!(thinking(&oracle, 0), budget(16384));
    assert!(saved_pin(&database, root).is_object(), "the pin is saved");

    // A reload: the model is described as adaptive now, the run's pin is carried over.
    let (second, _second) = composed(&server, adaptive_too()).await;
    before.live.replace(second);
    before.say(root, "u2").await;
    assert_eq!(thinking(&oracle, 1), budget(16384));
    assert_reuses_previous(&oracle, 1);
    drop(before);

    // A restart: nothing but the stored record is known of the run.
    let (third, _third) = composed(&server, adaptive_too()).await;
    let mut after = world(third, &stored, &storage);
    let settled = after
        .continue_with(root, "u3", ModelPreferenceUpdate::Keep)
        .await;
    assert_eq!(settled.phase, AgentRunPhase::Waiting, "{settled:?}");
    assert_eq!(settled.unreadable_warnings, 0);
    assert_eq!(
        thinking(&oracle, 2),
        budget(16384),
        "the restored pin decides"
    );
    assert_reuses_previous(&oracle, 2);
    // A new run takes the model as it is described now.
    after.root("fresh", "high").await;
    assert_eq!(thinking(&oracle, 3), adaptive_wire());

    // A compaction after the reload and the restart: the pin's shape survives it.
    after.runtime.compact(root).unwrap();
    after.say(root, "u4").await;
    assert_eq!(thinking(&oracle, 4), budget(16384));
    after.say(root, "u5").await;
    assert_eq!(thinking(&oracle, 5), budget(16384));
    assert_reuses_previous(&oracle, 5);

    // An unsupported effort is refused before anything is sent, with its reason.
    let refused = after
        .continue_with(
            root,
            "u6",
            ModelPreferenceUpdate::explicit(selection("xhigh")),
        )
        .await;
    assert_eq!(refused.phase, AgentRunPhase::Error);
    let reason = refused.reason.unwrap_or_default();
    assert!(
        reason.contains("effort \"xhigh\" is not supported by claude-opus-4-5"),
        "{reason}"
    );
    assert!(reason.contains("To continue,"), "{reason}");
    assert_eq!(sent(&oracle), 6, "nothing was sent");

    // Another effort continues the same run with its history: the refused input is in it, the
    // pin gives way to a fresh derivation, and the turn after that reuses the new prefix.
    let settled = after
        .continue_with(
            root,
            "u7",
            ModelPreferenceUpdate::explicit(selection("low")),
        )
        .await;
    assert_eq!(settled.phase, AgentRunPhase::Waiting, "{settled:?}");
    assert_eq!(thinking(&oracle, 6), adaptive_wire());
    assert_eq!(
        oracle.lock().unwrap().requests[6]["output_config"],
        json!({"effort": "low"})
    );
    let history = oracle.lock().unwrap().requests[6]["messages"].to_string();
    for kept in ["u5", "u6", "u7"] {
        assert!(history.contains(kept), "{kept} is missing from {history}");
    }
    after.say(root, "u8").await;
    assert_eq!(thinking(&oracle, 7), adaptive_wire());
    assert_reuses_previous(&oracle, 7);
}

// Given: a run whose stored record of its reasoning settings cannot be read
// When: its effort is asked for again, the process restarts, and the effort is asked for again
// Then: the effort is refused before anything is sent, with a warning about the record the first
//       time; the refusal is saved with the run, so the same effort is refused again after the
//       restart with the same text; another effort goes through and the turn after it reuses
//       its prefix
#[tokio::test]
async fn a_blocked_effort_is_still_refused_after_a_restart() {
    let (server, oracle) = endpoint().await;
    let (_directory, stored, storage, database) = storage_fixture();
    let listing = || adaptive_listing(MODEL, &["low", "medium", "high"]);

    let (first, _first) = composed(&server, listing()).await;
    let mut before = world(first, &stored, &storage);
    let root = before.root("goal", "high").await;
    drop(before);
    overwrite_saved_pin(&database, &storage, root, json!({"v": 99}));

    let (second, _second) = composed(&server, listing()).await;
    let mut restarted = world(second, &stored, &storage);
    let refused = restarted
        .continue_with(root, "x1", ModelPreferenceUpdate::Keep)
        .await;
    assert_eq!(refused.phase, AgentRunPhase::Error);
    assert_eq!(refused.unreadable_warnings, 1);
    let first_reason = refused.reason.unwrap_or_default();
    assert!(
        first_reason.contains("saved run settings unreadable (unknown version 99)"),
        "{first_reason}"
    );
    assert_eq!(sent(&oracle), 1, "nothing was sent");
    // The refusal is part of what the run saves: it is a blocked key now.
    assert_eq!(
        saved_pin(&database, root),
        json!({"v": 1, "blocked": {"profile": "claude", "model": MODEL, "effort": "high"}})
    );
    let again = restarted
        .continue_with(root, "x2", ModelPreferenceUpdate::Keep)
        .await;
    assert_eq!(again.phase, AgentRunPhase::Error);
    let blocked_reason = again.reason.unwrap_or_default();
    assert!(
        blocked_reason.contains("previously refused: settings unreadable"),
        "{blocked_reason}"
    );
    drop(restarted);

    // After a restart the blocked key is still refused, with the same text.
    let (third, _third) = composed(&server, listing()).await;
    let mut restarted = world(third, &stored, &storage);
    let after = restarted
        .continue_with(root, "x3", ModelPreferenceUpdate::Keep)
        .await;
    assert_eq!(after.phase, AgentRunPhase::Error);
    assert_eq!(after.reason.unwrap_or_default(), blocked_reason);
    assert_eq!(
        after.unreadable_warnings, 0,
        "a blocked key is not a warning"
    );
    assert_eq!(sent(&oracle), 1, "nothing was sent");

    // Another effort goes through, and its turns reuse their prefix.
    let settled = restarted
        .continue_with(
            root,
            "x4",
            ModelPreferenceUpdate::explicit(selection("low")),
        )
        .await;
    assert_eq!(settled.phase, AgentRunPhase::Waiting, "{settled:?}");
    assert_eq!(
        oracle.lock().unwrap().requests[1]["output_config"],
        json!({"effort": "low"})
    );
    restarted.say(root, "x5").await;
    assert_reuses_previous(&oracle, 2);
}
