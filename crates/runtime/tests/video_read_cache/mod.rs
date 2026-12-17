//! Native `video_read` through the real runtime, `read`, ffmpeg in the run's sandbox, routing,
//! HTTP/SSE and usage (issue #1798).
//!
//! A worker chain `[astra, plain]` over two OpenAI Responses mocks: `gpt-6.3-astra` reads video
//! natively, `gpt-6.3` cannot. Every claim here is read off the HTTP bodies the mocks received:
//! the tools of each request, the replayed input and the cached tokens the input-derived mock
//! cache reports, never off the runtime's own bookkeeping.
//!
//! Requests are of three kinds. N is an ordinary turn: it extends the previous request and the
//! cache covers all of the previous input. B is a boundary (a model switch): only the changes
//! the contract lists are allowed, and no cache hit across it is asked for. P is the ordinary
//! turn right after a boundary: it extends the boundary's request and the cache covers it.
//!
//! The run's sandbox and ffmpeg are the production ones; a machine without bwrap or ffmpeg
//! skips these tests unless `EVORCH_REQUIRE_FFMPEG` is set (CI sets it).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::{Config, LoadOptions};
use event_bus::{AgentRunPhase, Event, EventBus, EventKind, EventReceiver, ProviderEvent};
use mock_openai::cache_contract::{CacheProtocol, assert_append_only};
use mock_openai::{HttpFailure, ScriptedResponse, StreamingMockOpenAi};
use routing::MapEnv;
use runtime::{
    AgentRuntime, ModelPreference, ModelSource, Role, RunConfig, RunId, RuntimeComposition,
};
use sandbox::credential::FileCredentialStore;
use serde_json::{Value, json};
use tools::ToolExecutor;

mod continuation;
mod restart;
mod switching;

const ASTRA: &str = "gpt-6.3-astra";
const PLAIN: &str = "gpt-6.3";
const KEY_ENV: &str = "EVORCH_VIDEO_READ_CACHE_KEY";
const PROTOCOL: CacheProtocol = CacheProtocol::Codex;
/// The window of the member that cannot read video in the tests that make a switch compact.
const SMALL_WINDOW: u64 = 48_000;

fn required() -> bool {
    std::env::var_os("EVORCH_REQUIRE_FFMPEG").is_some_and(|value| !value.is_empty())
}

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Why a machine cannot run these tests, or `None` when it can.
fn unusable() -> Option<String> {
    if !(on_path("ffmpeg") && on_path("ffprobe")) {
        return Some("ffmpeg/ffprobe are not on PATH".into());
    }
    let bwrap = std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "true"])
        .output();
    if !bwrap.is_ok_and(|output| output.status.success()) {
        return Some("bwrap is unusable".into());
    }
    None
}

/// `true` when the test must not run here (and says so); fails on a machine that has to run it.
fn skipped() -> bool {
    match unusable() {
        None => false,
        Some(reason) => {
            assert!(!required(), "EVORCH_REQUIRE_FFMPEG: {reason}");
            eprintln!("skipped: {reason}");
            true
        }
    }
}

fn make_clip(path: &Path) {
    let status = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=duration=1:size=64x48:rate=10")
        .args(["-pix_fmt", "yuv420p"])
        .arg(path)
        .status()
        .expect("ffmpeg starts");
    assert!(status.success(), "ffmpeg made the clip");
}

pub(super) struct World {
    _directory: tempfile::TempDir,
    pub(super) storage: storage::Storage,
    storage_config: storage::StorageConfig,
    config: Config,
    benchmark: bool,
    root: PathBuf,
    runtime: AgentRuntime,
    receiver: EventReceiver,
    astra: StreamingMockOpenAi,
    plain: StreamingMockOpenAi,
    events: Vec<Event>,
}

/// The production composition over the world's storage: what a new process builds.
fn build_runtime(
    root: &Path,
    config: &Config,
    storage_config: &storage::StorageConfig,
    storage: &storage::Storage,
    bus: Arc<EventBus>,
    benchmark: bool,
) -> AgentRuntime {
    let runtime = runtime::compose_runtime(RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(root.join("empty-user-config")),
        config,
        bus: bus.clone(),
        executor: Arc::new(ToolExecutor::new(bus)),
        credential_store: Arc::new(FileCredentialStore::open(root.join("credentials")).unwrap()),
        env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: ModelSource::Configured,
        workspace: None,
    })
    .unwrap()
    .runtime
    .with_sequential_run_ids()
    .with_run_store(runtime::RunStore::open(storage_config, storage.handle()).unwrap())
    .with_compaction(config.compaction.clone())
    .with_sandbox_root(root.to_path_buf());
    let runtime = if benchmark {
        runtime
            .with_benchmark_recorder(
                runtime::benchmark::BenchmarkSelector {
                    role: Role::Reviewer,
                    category: None,
                    occurrence: 1,
                },
                Arc::new(NoRecorder),
            )
            .unwrap()
    } else {
        runtime
    };
    runtime.set_project_root(root.to_path_buf()).unwrap();
    runtime
}

/// The two mocks' scripts are built from the clip's path, so a test passes closures.
fn world(
    astra: impl FnOnce(&str) -> Vec<ScriptedResponse>,
    plain: impl FnOnce(&str) -> Vec<ScriptedResponse>,
) -> World {
    world_with("", false, None, astra, plain)
}

/// [`world`] with more configuration (whole tables) appended to the project's.
fn world_with(
    extra_config: &str,
    benchmark: bool,
    plain_window: Option<u64>,
    astra: impl FnOnce(&str) -> Vec<ScriptedResponse>,
    plain: impl FnOnce(&str) -> Vec<ScriptedResponse>,
) -> World {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let clip = root.join("clip.mp4").display().to_string();
    let astra =
        StreamingMockOpenAi::spawn_with_prompt_cache_models(astra(&clip), vec![ASTRA.into()]);
    let plain =
        StreamingMockOpenAi::spawn_with_prompt_cache_models(plain(&clip), vec![PLAIN.into()]);
    std::fs::create_dir_all(root.join(config::PROJECT_CONFIG_DIR)).unwrap();
    std::fs::write(
        config::project_main_config_path(&root),
        format!(
            r#"
[providers.astra]
type = "openai"
base_url = "{astra_url}"
api_key_env = "{KEY_ENV}"
models = ["{ASTRA}"]
default_model = "{ASTRA}"
[providers.plain]
type = "openai"
base_url = "{plain_url}"
api_key_env = "{KEY_ENV}"
models = [{plain_model}]
default_model = "{PLAIN}"
[[routing.routes.astra]]
profile = "astra"
[[routing.routes.plain]]
profile = "plain"
[agents.worker]
models = [{{ route = "astra" }}, {{ route = "plain" }}]
[compaction]
context_window_tokens = 1000000
threshold = 0.9
keep_recent_tokens = 1
max_summary_bytes = 256
summarizer = "structural"
{extra_config}
"#,
            plain_model = plain_window.map_or_else(
                || format!("\"{PLAIN}\""),
                |window| format!(
                    "{{ id = \"{PLAIN}\", enabled = true, metadata_source = \"manual\", context_window = {window} }}"
                ),
            ),
            astra_url = astra.base_url(),
            plain_url = plain.base_url(),
        ),
    )
    .unwrap();
    let config = Config::load(&LoadOptions {
        project_dir: Some(root.clone()),
        user_config_dir: Some(root.join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let bus = Arc::new(EventBus::new(8192));
    let receiver = bus.subscribe();
    let storage_config = storage::StorageConfig {
        db_path: root.join("video-read.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let runtime = build_runtime(&root, &config, &storage_config, &storage, bus, benchmark);
    make_clip(&root.join("clip.mp4"));
    World {
        _directory: directory,
        storage,
        storage_config,
        config,
        benchmark,
        root,
        runtime,
        receiver,
        astra,
        plain,
        events: Vec::new(),
    }
}

impl World {
    /// A new process over the same storage and mocks: the run is stopped, then composed again.
    pub(super) async fn restart(&mut self, run: RunId) {
        self.stop(run).await;
        self.reopen();
    }

    pub(super) async fn stop(&mut self, run: RunId) {
        self.runtime
            .stop(run, runtime::StopScope::SelfOnly)
            .unwrap();
        self.until(run, AgentRunPhase::Stopped).await;
        self.runtime.wait(run).await.unwrap();
    }

    /// The saved snapshot of a stopped run, with `messages` appended to its history.
    pub(super) fn append_saved_messages(
        &self,
        run: RunId,
        messages: Vec<providers::message::Message>,
    ) {
        let mut record = storage::Database::open(&self.storage_config)
            .unwrap()
            .run_context(&run.to_string())
            .unwrap()
            .expect("the run was saved");
        let mut saved: Vec<Value> = serde_json::from_str(&record.messages_json).unwrap();
        saved.extend(
            messages
                .iter()
                .map(|message| serde_json::to_value(message).unwrap()),
        );
        record.messages_json = serde_json::to_string(&saved).unwrap();
        self.storage.handle().upsert_run_context(&record).unwrap();
    }

    pub(super) fn reopen(&mut self) {
        let bus = Arc::new(EventBus::new(8192));
        self.receiver = bus.subscribe();
        self.runtime = build_runtime(
            &self.root,
            &self.config,
            &self.storage_config,
            &self.storage,
            bus,
            self.benchmark,
        );
    }

    pub(super) fn clip(&self) -> String {
        self.root.join("clip.mp4").display().to_string()
    }

    pub(super) fn start(&self, prompt: &str) -> RunId {
        self.runtime.delegate_background(
            Role::Worker,
            prompt.into(),
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
    }

    /// A run whose first request goes to the member the human chose.
    pub(super) fn start_on(&self, profile: &str, model: &str, prompt: &str) -> RunId {
        self.runtime
            .delegate_background(Role::Worker, prompt.into(), config_on(profile, model))
    }

    /// Reads events until `run` waits for input or ends, and says which and why.
    pub(super) async fn settle(&mut self, run: RunId) -> (AgentRunPhase, Option<String>) {
        loop {
            let event = self.receiver.recv().await.unwrap();
            let reached = match &event.kind {
                EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    reason,
                    ..
                }) if run_id == &run.to_string()
                    && matches!(
                        to,
                        AgentRunPhase::Waiting
                            | AgentRunPhase::Done
                            | AgentRunPhase::Error
                            | AgentRunPhase::Stopped
                    ) =>
                {
                    Some((*to, reason.clone()))
                }
                _ => None,
            };
            self.events.push(event);
            if let Some(reached) = reached {
                return reached;
            }
        }
    }

    pub(super) async fn until(&mut self, run: RunId, phase: AgentRunPhase) {
        let (reached, reason) = self.settle(run).await;
        assert_eq!(
            reached,
            phase,
            "the run ended differently: {reason:?}; astra saw {} requests, plain {}",
            self.astra_requests().len(),
            self.plain_requests().len()
        );
    }

    /// Sends `text` and waits for the run to wait for the next input.
    pub(super) async fn turn(&mut self, run: RunId, text: &str) {
        self.runtime.send_message(run, text.into()).unwrap();
        self.until(run, AgentRunPhase::Waiting).await;
    }

    /// The human's own choice of the member the next request goes to.
    pub(super) fn select(&self, run: RunId, profile: &str, model: &str) {
        self.runtime
            .set_model_preference(
                run,
                Some(ModelPreference {
                    profile: profile.into(),
                    model: Some(model.into()),
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }),
            )
            .unwrap();
    }

    fn requests(mock: &StreamingMockOpenAi) -> Vec<Value> {
        mock.recorded_requests()
            .into_iter()
            .filter(|request| request.method == "POST" && request.path == "/v1/responses")
            .map(|request| request.body)
            .collect()
    }

    pub(super) fn astra_requests(&self) -> Vec<Value> {
        Self::requests(&self.astra)
    }

    pub(super) fn plain_requests(&self) -> Vec<Value> {
        Self::requests(&self.plain)
    }

    /// The successful compactions the events report for `run`, in order: reason and checkpoint.
    pub(super) fn compactions(&self, run: RunId) -> Vec<(event_bus::CompactionReason, String)> {
        self.events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Compaction(event_bus::CompactionEvent::Compacted {
                    run_id,
                    reason,
                    checkpoint_id,
                    ..
                }) if run_id == &run.to_string() => Some((*reason, checkpoint_id.clone())),
                _ => None,
            })
            .collect()
    }

    /// `(input_tokens, cache_read_tokens)` of every agent request that completed, in order.
    pub(super) fn usage(&self) -> Vec<(u64, u64)> {
        self.events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Provider(ProviderEvent::RequestCompleted {
                    input_tokens,
                    cache_read_tokens,
                    purpose: Some(event_bus::RequestPurpose::Agent),
                    ..
                }) => Some((*input_tokens, *cache_read_tokens)),
                _ => None,
            })
            .collect()
    }
}

pub(super) fn keep_alive() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

pub(super) fn read_call(index: usize, call_id: &str, path: &str) -> ScriptedResponse {
    ScriptedResponse::tool_call(
        &format!("response-{index}"),
        ASTRA,
        0,
        call_id,
        "read",
        [json!({"path": path}).to_string()],
    )
}

pub(super) fn text(id: &str, model: &str, text: &str) -> ScriptedResponse {
    ScriptedResponse::text_stream(id, model, [text])
}

pub(super) fn metadata_item(call_id: &str, video_id: &str) -> Value {
    json!({"type":"video_metadata_call","id":format!("vmc_{call_id}"),"call_id":call_id,
        "execution":"client","video_id":video_id,"status":"completed"})
}

pub(super) fn read_item(call_id: &str, video_id: &str) -> Value {
    json!({"type":"video_read_call","id":format!("vrc_{call_id}"),"call_id":call_id,
        "execution":"client","video_id":video_id,"start_seconds":0,"end_seconds":1,
        "modalities":["frames"],"frames":{"fps":2},"compression":0.05,"status":"completed"})
}

pub(super) fn video_call(id: &str, item: Value) -> ScriptedResponse {
    ScriptedResponse::video_call(id, ASTRA, 0, item)
}

/// The `input` items of a Responses body.
pub(super) fn input(request: &Value) -> &Vec<Value> {
    request["input"].as_array().expect("a Responses input")
}

/// Every `video_id` a request's input references.
pub(super) fn referenced_video_ids(request: &Value) -> Vec<String> {
    fn walk(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("input_video_reference")
                    && let Some(id) = map.get("video_id").and_then(Value::as_str)
                {
                    found.push(id.to_owned());
                }
                map.values().for_each(|value| walk(value, found));
            }
            Value::Array(items) => items.iter().for_each(|value| walk(value, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(&request["input"], &mut found);
    found
}

pub(super) fn declares_video(request: &Value) -> bool {
    request["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "video_read"))
}

pub(super) fn item_types(request: &Value) -> Vec<String> {
    input(request)
        .iter()
        .map(|item| item["type"].as_str().unwrap_or("message").to_owned())
        .collect()
}

/// The ordinary-turn contract on the wire: each request extends the previous one and what the
/// input-derived mock cache reports covers all of the previous request's input.
pub(super) fn assert_normal_turns(requests: &[Value], usage: &[(u64, u64)]) {
    for pair in requests.windows(2) {
        assert_append_only(PROTOCOL, &pair[0], &pair[1]).unwrap();
    }
    assert_eq!(usage.len(), requests.len(), "one completed request each");
    for pair in usage.windows(2) {
        assert!(
            pair[1].1 >= pair[0].0,
            "cached tokens {} do not cover the previous input {}",
            pair[1].1,
            pair[0].0
        );
    }
}

/// Opens the clip on astra in a first turn and returns its `video_id` once the run waits.
pub(super) async fn open_clip(world: &mut World, run: RunId) -> String {
    world.until(run, AgentRunPhase::Waiting).await;
    let requests = world.astra_requests();
    let ids = referenced_video_ids(requests.last().unwrap());
    assert_eq!(
        ids.len(),
        1,
        "the read result reaches the model as a reference: {}",
        serde_json::to_string_pretty(requests.last().unwrap()).unwrap()
    );
    ids[0].clone()
}

pub(super) fn service_unavailable() -> HttpFailure {
    HttpFailure {
        status: "503 Service Unavailable",
        headers: Vec::new(),
        body: json!({"error": {"message": "scripted outage"}}),
    }
}

/// E1 (N): the video's native items go out as they came and come back, request after request.
#[tokio::test]
async fn a_native_video_turn_keeps_the_wire_prefix_and_the_cache() {
    if skipped() {
        return;
    }
    let mut world = world(
        |clip| {
            vec![
                read_call(0, "call-read", clip),
                text("opened", ASTRA, "I opened the clip."),
            ]
        },
        |_| Vec::new(),
    );
    let run = world.start("Look at the clip");
    let video_id = open_clip(&mut world, run).await;
    world.astra.enqueue([
        video_call("meta", metadata_item("vc-meta", &video_id)),
        video_call("frames", read_item("vc-frames", &video_id)),
        text("described", ASTRA, "It is a test pattern."),
    ]);
    world.turn(run, "Describe it").await;

    let requests = world.astra_requests();
    assert_eq!(requests.len(), 5);
    assert!(
        requests.iter().all(declares_video),
        "every request declares the tool"
    );
    assert_normal_turns(&requests, &world.usage());
    let last = requests.last().unwrap();
    let types = item_types(last);
    for expected in [
        "video_metadata_call",
        "video_metadata_call_output",
        "video_read_call",
        "video_read_call_output",
    ] {
        assert_eq!(
            types
                .iter()
                .filter(|kind| kind.as_str() == expected)
                .count(),
            1,
            "{expected} in {types:?}"
        );
    }
    let frames = input(last)
        .iter()
        .find(|item| item["type"] == "video_read_call_output")
        .unwrap();
    assert!(
        frames["output"]["frames"]
            .as_array()
            .is_some_and(|frames| !frames.is_empty()
                && frames.iter().all(|frame| frame["image_url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/jpeg;base64,")))),
        "the frames come back as jpeg data URLs: {frames}"
    );
    assert_eq!(world.astra.remaining_scripts(), 0);
}

/// A run configuration whose requests go to the member the human chose.
pub(super) fn config_on(profile: &str, model: &str) -> RunConfig {
    RunConfig {
        model_preference: Some(ModelPreference {
            profile: profile.into(),
            model: Some(model.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        ..keep_alive()
    }
}

/// A benchmark recorder for a selector no run matches: the runtime is in benchmark mode and
/// records nothing.
struct NoRecorder;

#[async_trait::async_trait]
impl runtime::benchmark::BenchmarkRecorder for NoRecorder {
    async fn capture(&self, _: &runtime::benchmark::BenchmarkCheckpoint) -> Result<(), String> {
        Ok(())
    }
}
