//! A video above the 8 MiB limit of other files reaches the model's video reader (issue #1789):
//! a protocol client uploads it over the core's Unix socket, sends it, and the model opens the
//! sent path with `read` and reads frames with `video_read`.
//!
//! The run's sandbox and ffmpeg are the production ones; a machine without bwrap or ffmpeg skips
//! these tests unless `EVORCH_REQUIRE_FFMPEG` is set. CI installs both and sets it only for the
//! runtime group, so the gui group that runs this file skips them: run them locally with the
//! variable set. Every claim about the model is read off the request bodies the offline mock
//! received.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use event_bus::{EventBus, EventKind, EventReceiver, LifecycleEvent};
use evorch_core::{backend::HostBackend, instance::Instance, unix};
use mock_openai::{ScriptedResponse, StreamingMockOpenAi};
use recorder::storage_bridge::{OwnedStorageBridge, StorageBridge};
use sandbox::attachments::AttachmentRoot;
use serde_json::{Value, json};
use workbench_client::{ClientConfig, UnixTransport, WorkbenchClient};
use workbench_host::{CommandHost, commands::CommandService, projects::StaticProjects};
use workbench_protocol::commands::{Command, CommandReply, CommandResult, ComposerRole, SendChat};
use workbench_protocol::conversation::{
    ATTACHMENT_CHUNK_BYTES, ATTACHMENT_FILE_BYTES, ConversationCommand, ConversationResult,
    VIDEO_ATTACHMENT_FILE_BYTES,
};
use workbench_protocol::handshake::{BuildInfo, Capability};
use workbench_protocol::ids::{AttachmentId, ClientId, ProjectId, SubmissionId, ThreadId};

const MODEL: &str = "gpt-6.3-astra";

/// Why a machine cannot run these tests, or `None` when it can.
fn unusable() -> Option<&'static str> {
    let on_path = |program: &str| {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
    };
    if !(on_path("ffmpeg") && on_path("ffprobe")) {
        return Some("ffmpeg/ffprobe are not on PATH");
    }
    let bwrap = std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "true"])
        .output();
    (!bwrap.is_ok_and(|output| output.status.success())).then_some("bwrap is unusable")
}

/// `true` when the test must not run here (and says so); fails on a machine that has to run it.
fn skipped() -> bool {
    let Some(reason) = unusable() else {
        return false;
    };
    let required = std::env::var_os("EVORCH_REQUIRE_FFMPEG").is_some_and(|value| !value.is_empty());
    assert!(!required, "EVORCH_REQUIRE_FFMPEG: {reason}");
    eprintln!("skipped: {reason}");
    true
}

/// An uncompressed clip, so that its size is above 8 MiB by construction.
fn large_clip(path: &Path) -> Vec<u8> {
    let status = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=duration=2:size=640x480:rate=25")
        .args(["-c:v", "rawvideo", "-pix_fmt", "yuv420p"])
        .arg(path)
        .status()
        .expect("ffmpeg starts");
    assert!(status.success(), "ffmpeg made the clip");
    let bytes = std::fs::read(path).unwrap();
    let length = bytes.len() as u64;
    assert!(
        length > ATTACHMENT_FILE_BYTES && length <= VIDEO_ATTACHMENT_FILE_BYTES,
        "{length}"
    );
    bytes
}

/// A core over the production runtime composition, whose one model reads video natively.
struct Core {
    mock: StreamingMockOpenAi,
    turns: EventReceiver,
    /// Where the core keeps attachments: beside the project, not inside it.
    attachments: AttachmentRoot,
    socket: PathBuf,
    stop: tokio::sync::watch::Sender<bool>,
    socket_task: tokio::task::JoinHandle<()>,
    _bridge: OwnedStorageBridge,
    _dir: test_socket_dir::SplitDir,
}

impl Core {
    fn start() -> Self {
        let dir = test_socket_dir::SplitDir::new();
        let root = dir.path().canonicalize().unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(vec![], vec![MODEL.into()]);
        std::fs::write(
            root.join("config.toml"),
            format!(
                r#"
[providers.astra]
type = "openai"
base_url = "{}"
api_key_env = "EVORCH_TEST_KEY"
models = ["{MODEL}"]
default_model = "{MODEL}"
[[routing.routes.worker]]
profile = "astra"
[compaction]
context_window_tokens = 1000000
"#,
                mock.base_url()
            ),
        )
        .unwrap();
        let config = config::Config::load(&config::LoadOptions {
            user_config_dir: Some(root.clone()),
            read_env: false,
            ..Default::default()
        })
        .unwrap();
        let bus = Arc::new(EventBus::new(8192));
        let turns = bus.subscribe();
        let storage_config = storage::StorageConfig {
            db_path: root.join("events.db"),
            ..Default::default()
        };
        let pricing = Arc::new(std::sync::RwLock::new(
            recorder::pricing::UsagePricing::new(config.providers.clone(), None),
        ));
        let bridge = OwnedStorageBridge::spawn(
            bus.clone(),
            storage::Storage::open(storage_config.clone()).unwrap(),
            |handle| StorageBridge::new(handle, "video-attachment").with_usage_ledger(pricing),
            Duration::from_secs(3600),
        )
        .unwrap();
        let runtime = runtime::compose_runtime(runtime::RuntimeComposition {
            config: &config,
            bus: bus.clone(),
            executor: Arc::new(tools::ToolExecutor::new(bus.clone())),
            credential_store: Arc::new(
                sandbox::credential::FileCredentialStore::open(root.join("credentials")).unwrap(),
            ),
            env: Arc::new(routing::MapEnv::from_iter([(
                "EVORCH_TEST_KEY",
                "offline-test-key",
            )])),
            model_catalog_dir: Some(test_support::model_catalog_dir()),
            user_config_dir: Some(root.clone()),
            model_source: runtime::ModelSource::Configured,
            workspace: None,
        })
        .unwrap()
        .runtime
        .with_run_store(runtime::RunStore::open(&storage_config, bridge.handle()).unwrap())
        .with_sandbox_root(project.clone());
        runtime.set_project_root(project.clone()).unwrap();
        runtime.set_thread_scratch(Arc::new(runtime::scratch::ThreadScratch::at(
            root.join("scratch"),
        )));
        let attachments = runtime.attachment_root().unwrap();
        let service =
            CommandService::new(runtime, tokio::runtime::Handle::current()).with_event_bus(bus);
        let mut projects = StaticProjects::default();
        projects.insert(&ProjectId::new("project").unwrap(), project);
        let host = Arc::new(Mutex::new(
            CommandHost::new(service).with_projects(projects),
        ));
        let identity = core_instance::ConfigIdentity::new(&root.join("config")).unwrap();
        let instance = Instance::acquire(
            &core_instance::LaunchGuard::acquire(&identity).unwrap(),
            dir.sockets(),
        )
        .unwrap();
        let listener = instance.bind().unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        let backend = Arc::new(HostBackend::new(host, instance.identity.clone()));
        let socket = instance.socket.clone();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let socket_task = tokio::spawn(async move {
            let _instance = instance;
            let mut connections = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.push(tokio::spawn(unix::connection(
                    stream,
                    backend.clone(),
                    stopped.clone(),
                )));
            }
        });
        Self {
            mock,
            turns,
            attachments,
            socket,
            stop,
            socket_task,
            _bridge: bridge,
            _dir: dir,
        }
    }

    async fn client(&self) -> WorkbenchClient {
        let mut config = ClientConfig::new(
            ClientId::new("video-client").unwrap(),
            BuildInfo {
                name: "test".into(),
                version: "1".into(),
                revision: None,
            },
        );
        config
            .optional_capabilities
            .extend([Capability::Conversation, Capability::InputReceipts]);
        WorkbenchClient::connect(UnixTransport::connect(&self.socket).await.unwrap(), config)
            .await
            .unwrap()
    }

    /// Where the sent video is published, from what the core documents about its store.
    fn sent_path(&self, id: &AttachmentId, extension: &str) -> PathBuf {
        self.attachments
            .path()
            .join(AttachmentRoot::thread_name("thread"))
            .join("files")
            .join(format!("{id}.{extension}"))
    }

    async fn turn_completed(&mut self) {
        loop {
            match self.turns.recv().await.unwrap().kind {
                EventKind::Lifecycle(LifecycleEvent::TurnCompleted { .. }) => return,
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    to: event_bus::AgentRunPhase::Error,
                    reason,
                    ..
                }) => panic!("run failed: {reason:?}"),
                _ => {}
            }
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.method == "POST" && request.path == "/v1/responses")
            .map(|request| request.body)
            .collect()
    }

    fn finish(self) {
        self.stop.send(true).unwrap();
        self.socket_task.abort();
    }
}

fn conversation_result(reply: CommandReply) -> ConversationResult {
    match reply.result.map(|result| *result) {
        Some(CommandResult::Conversation(result)) => result,
        other => panic!("expected a conversation result, got {other:?}"),
    }
}

async fn upload(client: &WorkbenchClient, filename: &str, bytes: &[u8]) -> AttachmentId {
    let command = |command| client.command(Command::Conversation(command));
    let begun = command(ConversationCommand::BeginAttachment {
        project: ProjectId::new("project").unwrap(),
        thread: ThreadId::new("thread").unwrap(),
        client_upload_id: "upload".into(),
        filename: filename.into(),
        media_type_hint: "video/x-matroska".into(),
        byte_length: bytes.len() as u64,
    })
    .await
    .unwrap();
    let ConversationResult::AttachmentBegun { upload_id, limits } = conversation_result(begun)
    else {
        panic!("the upload begins")
    };
    assert_eq!(limits.file_bytes, VIDEO_ATTACHMENT_FILE_BYTES);
    for (index, chunk) in bytes.chunks(ATTACHMENT_CHUNK_BYTES).enumerate() {
        command(ConversationCommand::AppendAttachment {
            upload_id: upload_id.clone(),
            offset: (index * ATTACHMENT_CHUNK_BYTES) as u64,
            data_base64: STANDARD.encode(chunk),
        })
        .await
        .unwrap();
    }
    let finished = command(ConversationCommand::FinishAttachment { upload_id })
        .await
        .unwrap();
    let ConversationResult::AttachmentFinished(reference) = conversation_result(finished) else {
        panic!("the upload finishes")
    };
    reference.id
}

fn chat(submission: &str, text: &str, attachments: Vec<AttachmentId>) -> SendChat {
    SendChat {
        project: ProjectId::new("project").unwrap(),
        thread: ThreadId::new("thread").unwrap(),
        submission_id: SubmissionId::new(submission).unwrap(),
        composer_role: ComposerRole::Worker,
        text: text.into(),
        skills: vec![],
        attachments,
        model_preference: None,
        fork_seed: None,
        thread_review: None,
    }
}

/// The `video_id` a request's input references.
fn referenced_video_id(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) if map.get("type") == Some(&json!("input_video_reference")) => {
            map.get("video_id").and_then(Value::as_str)
        }
        Value::Object(map) => map.values().find_map(referenced_video_id),
        Value::Array(items) => items.iter().find_map(referenced_video_id),
        _ => None,
    }
}

/// The frames `video_read` returned must reach the provider as JPEG data URLs.
fn assert_frames_reached(request: &Value) {
    let output = request["input"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["type"] == "video_read_call_output")
        })
        .unwrap_or_else(|| panic!("no video_read output in {request}"));
    let frames = output["output"]["frames"].as_array();
    assert!(
        frames.is_some_and(|frames| !frames.is_empty()
            && frames.iter().all(|frame| frame["image_url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:image/jpeg;base64,")))),
        "{output}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_above_8_mib_sent_by_a_client_is_read_by_the_model() {
    if skipped() {
        return;
    }
    let source = tempfile::tempdir().unwrap();
    let bytes = large_clip(&source.path().join("clip.mkv"));
    let mut core = Core::start();
    let client = core.client().await;
    let id = upload(&client, "clip.mkv", &bytes).await;
    let path = core.sent_path(&id, "mkv");
    core.mock.enqueue([
        ScriptedResponse::tool_call(
            "response-read",
            MODEL,
            0,
            "call-read",
            "read",
            [json!({"path": path}).to_string()],
        ),
        ScriptedResponse::text_stream("opened", MODEL, ["I opened the clip."]),
    ]);
    client
        .command(Command::Conversation(ConversationCommand::CreateExecution(
            chat("one", "Look at the clip", vec![id]),
        )))
        .await
        .unwrap();
    core.turn_completed().await;

    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let requests = core.requests();
    assert!(
        requests[0].to_string().contains(path.to_str().unwrap()),
        "the model is told the path"
    );
    let opened = requests.last().unwrap();
    let video_id = referenced_video_id(opened)
        .unwrap_or_else(|| panic!("read did not open a video: {opened}"));
    core.mock.enqueue([
        ScriptedResponse::video_call(
            "metadata",
            MODEL,
            0,
            json!({"type":"video_metadata_call","id":"vmc_meta","call_id":"vc-meta",
                "execution":"client","video_id":video_id,"status":"completed"}),
        ),
        ScriptedResponse::video_call(
            "frames",
            MODEL,
            0,
            json!({"type":"video_read_call","id":"vrc_frames","call_id":"vc-frames",
                "execution":"client","video_id":video_id,"start_seconds":0,"end_seconds":1,
                "modalities":["frames"],"frames":{"fps":2},"compression":0.05,
                "status":"completed"}),
        ),
        ScriptedResponse::text_stream("described", MODEL, ["It is a test pattern."]),
    ]);
    client
        .command(Command::Conversation(ConversationCommand::SendChat(chat(
            "two",
            "Describe it",
            vec![],
        ))))
        .await
        .unwrap();
    core.turn_completed().await;

    assert_frames_reached(core.requests().last().unwrap());
    assert_eq!(core.mock.remaining_scripts(), 0);
    core.finish();
}
