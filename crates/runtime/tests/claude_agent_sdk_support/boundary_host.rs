//! Observe where the current host refuses boundaries, independently of the raw SDK probes.
use super::claude_agent_sdk_support::no_boundary::{
    Anchor, assert_no_open_boundary, assert_one_session, binding_of, owner_of, strings_of,
};
use super::{
    HOST_TOOL_DESCRIPTION, MODEL, PNG, PROFILE, Rig, bundle_dir, host_tool_schema, huge_png, mock,
    observed_bundle_dir, until_phase,
};
use event_bus::{
    AgentRunPhase, CompactionEvent, EventBus, EventKind, ProviderEvent, RequestPurpose,
};
use providers::provider::claude_agent_sdk::{
    ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, SdkLaunch, SdkSettings, install_host_services,
    release_run, run_copy_dir, wait_retired,
};
use providers::{
    ChatRequest, ContentBlock, Message, ObservationContext, ProviderAuth, ProviderClient, Role,
    ToolResultContent, ToolSpec,
};
use sandbox::SpawnLedger;
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn text(role: Role, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

/// The host's provider client over the real bundle and the offline mock: the ingress of a
/// user input, without the agent loop around it.
struct Ingress {
    mock: mock::Mock,
    _dir: test_socket_dir::SplitDir,
    ledger: SpawnLedger,
    events: event_bus::EventReceiver,
    client: ClaudeAgentSdkClient,
    auth: ProviderAuth,
    /// The product's event store on its default policy, fed from the same bus.
    store: recorder::storage_bridge::OwnedStorageBridge,
    store_config: storage::StorageConfig,
    /// What another profile's client of this ingress is started with ([`Self::client_as`]).
    ca: std::path::PathBuf,
    bundle_dir: std::path::PathBuf,
    bus: Arc<EventBus>,
}

impl Ingress {
    async fn start() -> Self {
        Self::start_on(bundle_dir()).await
    }

    /// The same ingress on the bundle that records the bridge MCP server's `tools/list`
    /// replies, the `tools/call`s it received and every response it sent ([`McpObserved`]).
    async fn start_observing() -> Self {
        Self::start_on(observed_bundle_dir()).await
    }

    async fn start_on(bundle_dir: std::path::PathBuf) -> Self {
        let mock = mock::Mock::start().await;
        mock.separate_cli_system_entries();
        mock.user_strings_as_text_blocks();
        let dir = test_socket_dir::SplitDir::new();
        let ca = dir.sockets().join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let ledger = SpawnLedger::new();
        let bus = Arc::new(EventBus::new(64));
        let events = bus.subscribe();
        let store_config = storage::StorageConfig {
            db_path: dir.path().join("ingress-events.db"),
            ..Default::default()
        };
        let store = recorder::storage_bridge::OwnedStorageBridge::spawn(
            bus.clone(),
            storage::Storage::open(store_config.clone()).unwrap(),
            |handle| recorder::storage_bridge::StorageBridge::new(handle, "ingress"),
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        install_host_services(ledger.clone(), &dir.sockets().join("sdk")).unwrap();
        let client = ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: PROFILE.into(),
                account_id: OFFLINE_ACCOUNT_ID.into(),
                models: vec![MODEL.into()],
                bundle_dir: bundle_dir.clone(),
                launch: SdkLaunch::Offline {
                    addr: mock.addr,
                    ca: ca.clone(),
                },
            },
            Some(bus.clone()),
        );
        // The cases of one test open more runs than the product default keeps resident, and none
        // of them is about the limit.
        providers::provider::claude_agent_sdk::set_max_resident_sessions(u32::MAX);

        Self {
            mock,
            _dir: dir,
            ledger,
            events,

            client,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            store,
            store_config,
            ca,
            bundle_dir,
            bus,
        }
    }

    /// The client of another profile and account over the same mock, bundle and core (an offline
    /// launch does not check the account against any sign-in), and the auth it sends with.
    fn client_as(&self, profile: &str, account: &str) -> (ClaudeAgentSdkClient, ProviderAuth) {
        let client = ClaudeAgentSdkClient::new(
            SdkSettings {
                profile: profile.into(),
                account_id: account.into(),
                models: vec![MODEL.into()],
                bundle_dir: self.bundle_dir.clone(),
                launch: SdkLaunch::Offline {
                    addr: self.mock.addr,
                    ca: self.ca.clone(),
                },
            },
            Some(self.bus.clone()),
        );
        (client, ProviderAuth::new(account))
    }

    /// The delivery records of `run` as the event store holds them, read back from the
    /// database after the writer has flushed: severity and detail. The store runs on the
    /// product's default diagnostic policy.
    fn stored_image_records(&mut self, run: &str) -> Vec<(event_bus::DiagnosticSeverity, String)> {
        self.store.flush().unwrap();
        storage::Database::open(&self.store_config)
            .unwrap()
            .events_all_ordered()
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.kind {
                EventKind::Diagnostic(diagnostic) if diagnostic.is_user_image_delivery() => {
                    assert_eq!(diagnostic.run_id.as_deref(), Some(run));
                    Some((diagnostic.severity, diagnostic.detail))
                }
                _ => None,
            })
            .collect()
    }

    fn request(&self, run_id: &str, messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            sdk_boundary: None,
            responses_replay: None,
            model: MODEL.into(),
            messages,
            tools: vec![ToolSpec {
                name: "read".into(),
                description: HOST_TOOL_DESCRIPTION.into(),
                description_overridden: false,
                codex_nullable_closed_v1: false,
                input_schema: host_tool_schema(),
            }],
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            service_tier: None,
            access_program: None,
            output_schema: None,
            tool_choice: None,
            observation: Some(ObservationContext {
                run_id: run_id.into(),
                ..Default::default()
            }),
        }
    }

    /// The events emitted since the last call, with none lost.
    fn drain(&mut self) -> Vec<event_bus::Event> {
        let (events, lag) = self.events.drain_pending_snapshot_counting_lag();
        assert_eq!(lag, 0);
        events
    }

    /// The image-delivery records among them: severity and detail.
    fn image_records(&mut self, run: &str) -> Vec<(event_bus::DiagnosticSeverity, String)> {
        image_records_in(self.drain(), run)
    }

    async fn finish(self, runs: &[&str]) {
        for run in runs {
            release_run(run);
        }
        wait_retired().await;
        self.ledger.reap_all_children().await.unwrap();
        let stats = self.ledger.child_stats();
        assert_eq!(stats.unconfirmed, 0);
        assert_eq!(stats.reaped, stats.registered);
    }
}

/// The image-delivery records among `events`: severity and detail.
fn image_records_in(
    events: Vec<event_bus::Event>,
    run: &str,
) -> Vec<(event_bus::DiagnosticSeverity, String)> {
    events
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::PROVIDER_USER_IMAGE_DELIVERY =>
            {
                assert_eq!(diagnostic.source, "providers.claude_agent_sdk");
                assert_eq!(diagnostic.run_id.as_deref(), Some(run));
                Some((diagnostic.severity, diagnostic.detail))
            }
            _ => None,
        })
        .collect()
}

fn user(content: Vec<ContentBlock>) -> Message {
    Message {
        role: Role::User,
        content,
    }
}

fn words(value: &str) -> ContentBlock {
    ContentBlock::Text { text: value.into() }
}

/// A 1x1 GIF, to tell two images apart.
const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

fn picture(data: &str) -> ContentBlock {
    ContentBlock::Image {
        media_type: "image/png".into(),
        data: data.into(),
    }
}

/// The first twelve hex digits of the SHA-256 of what `data` (base64) decodes to.
fn sha12(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))[..12].to_owned()
}

fn wire_images(request: &mock::Recorded) -> Vec<&serde_json::Value> {
    request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "image")
        .collect()
}

/// The message UUID a record names.
fn uuid_of(detail: &str) -> &str {
    let uuid = detail
        .split("(message ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .expect("the record names the message");
    assert_eq!(uuid.len(), 36, "{detail}");
    uuid
}

/// A user's small images through the host provider: an image alone as the first turn of a
/// new session, text / image / text as a follow-up of the resident one, and in the same
/// conversation an image the tool returned. Each reaches the wire as the host sent it, in its
/// order and under its own role (the tool's image only inside its result), and each user image
/// leaves a record of position, MIME type and bytes on both ends.
pub async fn product_user_images() {
    let mut t = Ingress::start().await;
    let system = text(Role::System, "G1: product host image input");
    let png = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PNG).unwrap();
    let same = format!("image/png {} B sha256:{}", png.len(), sha12(&png));

    // Fresh: an image alone.
    let mut conversation = t.request("ingress-small", vec![system, user(vec![picture(PNG)])]);
    let first = t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 1);
    let images = wire_images(&wire[0]);
    assert_eq!(images.len(), 1);
    super::assert_wire_image(images[0], PNG);
    let records = t.image_records("ingress-small");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, event_bus::DiagnosticSeverity::Info);
    assert!(
        records[0].1.starts_with("user input t1 (message "),
        "{}",
        records[0].1
    );
    assert!(
        records[0]
            .1
            .contains(&format!("#0 {same} -> {same} (unchanged)")),
        "{}",
        records[0].1
    );
    assert!(
        records[0]
            .1
            .contains("the bridge got the host's blocks exactly")
    );
    let first_uuid = uuid_of(&records[0].1).to_owned();
    let first_detail = records[0].1.clone();

    // Resident: text, image, text.
    conversation.messages.extend([
        first.message,
        user(vec![words("ORD-left"), picture(PNG), words("ORD-right")]),
    ]);
    let second = t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 2);
    let blocks = super::last_user(&wire[1]);
    let at = blocks
        .iter()
        .position(|block| block["type"] == "image")
        .expect("the image");
    super::assert_wire_image(&blocks[at], PNG);
    assert_eq!(blocks[at - 1]["text"], "ORD-left");
    assert_eq!(
        blocks[at + 1]["text"].as_str().unwrap().trim_end(),
        "ORD-right"
    );
    super::assert_normal_prefix(&wire[0], &wire[1]);
    let records = t.image_records("ingress-small");
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(
        records[0].1.starts_with("user input t2 (message "),
        "{}",
        records[0].1
    );
    assert_ne!(
        uuid_of(&records[0].1),
        first_uuid,
        "one message UUID per input"
    );
    assert!(
        records[0]
            .1
            .contains(&format!("#1 {same} -> {same} (unchanged)")),
        "{}",
        records[0].1
    );
    let second_detail = records[0].1.clone();

    // The same conversation, a tool's image: only inside the result it answers.
    conversation.messages.extend([
        second.message,
        user(vec![words(r#"go [call-tool:read:{"path":"fixture"}]"#)]),
    ]);
    let called = t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 3);
    // The resident turn's request is the prefix of the next one: its text, its image and their
    // order are still in the history, and the mock's input-derived cache covers it.
    super::assert_normal_prefix(&wire[1], &wire[2]);
    let history = wire[2].body["messages"].as_array().unwrap();
    let ordered = history
        .iter()
        .find_map(|message| {
            let blocks = message["content"].as_array()?;
            blocks
                .iter()
                .any(|b| b["text"] == "ORD-left")
                .then_some(blocks)
        })
        .expect("the resident turn's user message is still in the history");
    let at = ordered
        .iter()
        .position(|block| block["type"] == "image")
        .unwrap();
    super::assert_wire_image(&ordered[at], PNG);
    assert_eq!(ordered[at - 1]["text"], "ORD-left");
    assert_eq!(
        ordered[at + 1]["text"].as_str().unwrap().trim_end(),
        "ORD-right"
    );
    let id = called
        .message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if name == "read" => Some(id.clone()),
            _ => None,
        })
        .expect("one pending read call");
    conversation.messages.extend([
        called.message,
        user(vec![ContentBlock::ToolResult {
            tool_call_id: id.clone(),
            content: vec![
                ToolResultContent::Text {
                    text: "tool-output:fixture".into(),
                },
                ToolResultContent::Image {
                    media_type: "image/png".into(),
                    data: PNG.into(),
                    source: None,
                },
            ],
            is_error: false,
        }]),
    ]);
    t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 4);
    let last = &wire[3];
    let result = &super::last_user(last)[0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], id);
    super::assert_wire_image(&result["content"][1], PNG);
    assert!(
        !super::last_user(last)
            .iter()
            .any(|block| block["type"] == "image"),
        "the tool's image is not a user image"
    );
    assert_eq!(
        wire_images(last).len(),
        2,
        "the two user images are still in the history, the tool's is not counted among them"
    );
    super::assert_normal_prefix(&wire[2], last);
    assert!(
        t.image_records("ingress-small").is_empty(),
        "a tool image is not a user image and has no delivery record"
    );
    // The record outlives the process on the default policy though nothing was changed (Info):
    // the database holds both, with their message UUIDs, positions, MIME types and bytes.
    let stored = t.stored_image_records("ingress-small");
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert!(
        stored
            .iter()
            .all(|(severity, _)| *severity == event_bus::DiagnosticSeverity::Info)
    );
    assert_eq!(stored[0].1, first_detail);
    assert_eq!(stored[1].1, second_detail);
    assert_eq!(uuid_of(&stored[0].1), first_uuid);
    assert!(stored[0].1.contains(&format!("#0 {same} -> {same}")));
    assert!(stored[1].1.contains(&format!("#1 {same} -> {same}")));
    t.finish(&["ingress-small"]).await;
}

/// A user's large PNG (about 3.9 MB, 5.2 MB as base64: more than one frame) through the host
/// provider. The bridge is told the host's bytes exactly (the record says so and names their
/// hash); the Claude Code process replays a JPEG, and that replay is the very image the model's
/// request carries. The record states the conversion from those two observations, not from the
/// size.
pub async fn product_large_user_png() {
    let mut t = Ingress::start().await;
    let png = huge_png();
    let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
    assert!(data.len() > providers::provider::claude_agent_sdk::MAX_FRAME_BYTES);
    let system = text(Role::System, "G1: product host large image input");
    let mut request = t.request(
        "ingress-large",
        vec![
            system,
            user(vec![
                words("LARGE-left"),
                picture(&data),
                words("LARGE-right"),
            ]),
        ],
    );
    let first = t.client.send(&t.auth, &request).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 1);
    let blocks = super::last_user(&wire[0]);
    let at = blocks
        .iter()
        .position(|block| block["type"] == "image")
        .expect("the image");
    assert_eq!(blocks[at - 1]["text"], "LARGE-left");
    assert_eq!(
        blocks[at + 1]["text"].as_str().unwrap().trim_end(),
        "LARGE-right"
    );
    let source = &blocks[at]["source"];
    assert_eq!(source["media_type"], "image/jpeg");
    let sent = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        source["data"].as_str().unwrap(),
    )
    .unwrap();
    assert_ne!(sent, png);
    let records = t.image_records("ingress-large");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, event_bus::DiagnosticSeverity::Warning);
    let before = format!("image/png {} B sha256:{}", png.len(), sha12(&png));
    let after = format!("image/jpeg {} B sha256:{}", sent.len(), sha12(&sent));
    assert!(
        records[0]
            .1
            .contains(&format!("#1 {before} -> {after} (changed by the CLI)")),
        "{}",
        records[0].1
    );
    assert!(
        records[0]
            .1
            .contains("the bridge got the host's blocks exactly")
    );
    let detail = records[0].1.clone();

    // The next ordinary turn of the same session: the re-encoded image and the text around it
    // are the prefix of its request (the JPEG of the first request, byte for byte), and the
    // mock's input-derived cache covers the first request's whole input.
    request
        .messages
        .extend([first.message, user(vec![words("LARGE-follow-up")])]);
    t.client.send(&t.auth, &request).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 2);
    super::assert_normal_prefix(&wire[0], &wire[1]);
    assert!(
        wire[0].prompt_bytes > sent.len(),
        "the first input carries the image"
    );
    let history = wire[1].body["messages"].as_array().unwrap();
    let original = history[0]["content"].as_array().unwrap();
    let at = original
        .iter()
        .position(|block| block["type"] == "image")
        .unwrap();
    assert_eq!(original[at - 1]["text"], "LARGE-left");
    assert_eq!(
        original[at + 1]["text"].as_str().unwrap().trim_end(),
        "LARGE-right"
    );
    assert_eq!(original[at]["source"]["media_type"], "image/jpeg");
    let carried = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        original[at]["source"]["data"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(carried, sent, "the same JPEG, not converted again");
    assert!(wire[1].last_user_text.contains("LARGE-follow-up"));
    assert!(
        t.image_records("ingress-large").is_empty(),
        "a text turn leaves no image record"
    );

    // The conversion is in the event store as a warning, with the same detail.
    let stored = t.stored_image_records("ingress-large");
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(stored[0].0, event_bus::DiagnosticSeverity::Warning);
    assert_eq!(stored[0].1, detail);
    t.finish(&["ingress-large"]).await;
}

/// A conversation that waits on one `read` call: the request that opened it (to be extended),
/// and the ID of the pending call.
async fn waiting_on_a_call(
    t: &mut Ingress,
    run: &str,
    instructions: &str,
) -> (ChatRequest, String) {
    let opened = t.request(
        run,
        vec![
            text(Role::System, instructions),
            text(Role::User, r#"go [call-tool:read:{"path":"fixture"}]"#),
        ],
    );
    let reply = t.client.send(&t.auth, &opened).await.unwrap();
    let id = pending_call(&reply.message);
    let mut request = opened;
    request.messages.push(reply.message);
    (request, id)
}

fn pending_call(message: &Message) -> String {
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if name == "read" => Some(id.clone()),
            _ => None,
        })
        .expect("one pending read call")
}

fn answer(id: &str, output: &str, is_error: bool) -> Message {
    user(vec![ContentBlock::ToolResult {
        tool_call_id: id.into(),
        content: vec![ToolResultContent::Text {
            text: output.into(),
        }],
        is_error,
    }])
}

/// The tool result a request carries as the first block of its last user message, and what
/// the model is told of it: the call it answers and whether it is an error.
fn assert_result_of(request: &mock::Recorded, id: &str, output: &str, is_error: bool) {
    let result = &super::last_user(request)[0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], id);
    assert_eq!(result["is_error"].as_bool().unwrap_or(false), is_error);
    let content = &result["content"];
    match content.as_array() {
        Some(blocks) => {
            assert_eq!(blocks[0]["text"], output);
            assert!(
                blocks.iter().all(|block| block["type"] != "image"),
                "a user's image does not move into the tool result"
            );
        }
        // The CLI hands an error result to the model as plain text.
        None => assert_eq!(content, output),
    }
}

/// What the user typed beside the tool result in the last request of `request`: the text the
/// CLI frames as a message sent mid-turn, and the images that follow it.
fn queued_input_of(request: &mock::Recorded) -> (String, Vec<serde_json::Value>) {
    let blocks = super::last_user(request);
    let at = blocks
        .iter()
        .position(|block| super::continuity::framed_user_input(block).is_some())
        .expect("the queued text reaches the wire in the CLI's frame");
    let images: Vec<_> = blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| block["type"] == "image")
        .map(|(index, block)| {
            assert!(index > at, "the CLI puts the images after the framed text");
            block.clone()
        })
        .collect();
    (
        super::continuity::framed_user_input(&blocks[at]).unwrap(),
        images,
    )
}

/// The inference that issued a tool call and the one that took its result together with the
/// user's input. The first request is the prefix of the second (host-owned messages, tools, and
/// the mock's input-derived cache covering it), the catalog the CLI presents is the host's tools
/// as `ToolSpec`s, and the call in the history is the very one the host recorded.
fn assert_call_then_queue(
    before: &mock::Recorded,
    queued: &mock::Recorded,
    request: &ChatRequest,
    call: &Message,
) {
    let catalog: Vec<_> = request
        .tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": format!("mcp__evorch__{}", tool.name),
                "description": tool.description,
                "input_schema": tool.input_schema,
            })
        })
        .collect();
    assert_eq!(
        before.body["tools"],
        serde_json::Value::Array(catalog.clone())
    );
    assert_eq!(queued.body["tools"], serde_json::Value::Array(catalog));
    super::assert_normal_prefix(before, queued);
    let (id, input) = call
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, input, .. } => Some((id, input)),
            _ => None,
        })
        .expect("the host's recorded call");
    let carried: Vec<_> = queued.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "assistant")
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "tool_use" && block["id"] == id.as_str())
        .collect();
    assert_eq!(carried.len(), 1, "the call is in the history once");
    assert_eq!(carried[0]["name"], "mcp__evorch__read");
    assert_eq!(&carried[0]["input"], input);
}

/// What the bridge's MCP server saw and answered in a run, as the observing bundle's hook wrote
/// it into the run's copy: every `tools/list` reply, every `tools/call` received and every
/// response sent. The copy is deleted when the run is released, so it is read before that.
struct McpObserved {
    lists: Vec<serde_json::Value>,
    calls: Vec<serde_json::Value>,
    responses: Vec<serde_json::Value>,
}

impl McpObserved {
    fn dir(run: &str) -> std::path::PathBuf {
        run_copy_dir(run)
            .expect("the run has a copy")
            .join("config/evorch-observer")
    }

    /// Watch the directory (already created by tools/list) before checking the first
    /// complete call record, so an append before or during registration isn't missed.
    async fn wait_for_first_call(run: &str) {
        let dir = Self::dir(run);
        tokio::task::spawn_blocking(move || {
            use rustix::fs::inotify;

            let fd = inotify::init(inotify::CreateFlags::CLOEXEC).unwrap();
            inotify::add_watch(&fd, &dir, inotify::WatchFlags::MODIFY).unwrap();
            let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
            let mut changes = inotify::Reader::new(fd, &mut buffer);
            let calls = dir.join("mcp-calls.jsonl");
            loop {
                match std::fs::read(&calls) {
                    Ok(bytes) if bytes.contains(&b'\n') => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => panic!("reading {calls:?}: {e}"),
                }
                changes.next().unwrap();
            }
        })
        .await
        .unwrap();
    }

    fn read(run: &str) -> Self {
        let dir = Self::dir(run);
        let lines = |file: &str| -> Vec<serde_json::Value> {
            std::fs::read_to_string(dir.join(file))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        Self {
            lists: lines("tools-list.jsonl")
                .into_iter()
                .map(|list| list["tools"].clone())
                .collect(),
            calls: lines("mcp-calls.jsonl"),
            responses: lines("mcp-responses.jsonl"),
        }
    }

    /// The `tools/call` for the host's recorded `call`: exactly one, under the tool-use ID the
    /// host recorded, with the tool's name and the host's recorded arguments. Its JSON-RPC ID.
    fn assert_call(&self, call: &Message) -> serde_json::Value {
        let (id, name, input) = call
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolUse { id, name, input } => Some((id, name, input)),
                _ => None,
            })
            .expect("the host's recorded call");
        let received: Vec<_> = self
            .calls
            .iter()
            .filter(|seen| seen["tool_use_id"] == id.as_str())
            .collect();
        assert_eq!(received.len(), 1, "one call for {id}: {:#?}", self.calls);
        assert_eq!(received[0]["name"], name.as_str());
        assert_eq!(&received[0]["input"], input);
        received[0]["id"].clone()
    }

    /// The MCP server listed the host's tools as `ToolSpec`s, and only that: the list was served
    /// at least once and every reply is the same. The expectation is built from the request.
    fn assert_catalog(&self, request: &ChatRequest) {
        let expected = serde_json::Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.input_schema,
                    })
                })
                .collect(),
        );
        assert!(!self.lists.is_empty(), "the server listed its tools");
        assert!(
            self.lists.iter().all(|list| *list == expected),
            "{:#?}",
            self.lists
        );
    }

    /// The responses sent to the call with JSON-RPC ID `rpc`.
    fn responses_to(&self, rpc: &serde_json::Value) -> Vec<&serde_json::Value> {
        self.responses
            .iter()
            .filter(|response| response["id"] == *rpc)
            .collect()
    }

    /// The host's tool, called as the host recorded it, answered with exactly the host's
    /// confirmed result (its text, one block, an error only if the host said so), once.
    fn assert_exchange(&self, request: &ChatRequest, call: &Message, output: &str, is_error: bool) {
        self.assert_catalog(request);
        let rpc = self.assert_call(call);
        let sent = self.responses_to(&rpc);
        assert_eq!(sent.len(), 1, "one response: {:#?}", self.responses);
        assert!(sent[0].get("error").is_none(), "{:#?}", sent[0]);
        let result = &sent[0]["result"];
        assert_eq!(
            result["content"],
            serde_json::json!([{"type": "text", "text": output}])
        );
        assert_eq!(result["isError"].as_bool().unwrap_or(false), is_error);
    }

    /// The call arrived and nothing was answered to it: the result was not released.
    fn assert_unanswered(&self, request: &ChatRequest, call: &Message) {
        self.assert_catalog(request);
        let rpc = self.assert_call(call);
        assert!(
            self.responses_to(&rpc).is_empty(),
            "the result was released: {:#?}",
            self.responses
        );
    }
}

/// A user's text and images that come with tool results, through the host provider. They are
/// delivered at once (in the inference that takes the results, not a later turn), the result
/// stays under its own call ID and error flag, and every block arrives: the bridge got the
/// host's blocks in the host's order (the record says so), the wire carries the text in the
/// CLI's frame with the images after it. Each image leaves a record of position, MIME type and
/// bytes on both ends, and the next turn holds them all.
pub async fn product_queued_user_images() {
    let mut t = Ingress::start_observing().await;
    let png = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PNG).unwrap();
    let same = format!("image/png {} B sha256:{}", png.len(), sha12(&png));
    let run = "queued-small";
    let (mut conversation, id) =
        waiting_on_a_call(&mut t, run, "G1: product host queued image input").await;
    let call = conversation.messages.last().unwrap().clone();
    assert!(t.image_records(run).is_empty());

    // Text, a PNG, text, a GIF, text beside a success: two different images, so that the
    // record's per-position hashes tell their order.
    let gif = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, GIF).unwrap();
    let gif_same = format!("image/gif {} B sha256:{}", gif.len(), sha12(&gif));
    assert_ne!(same, gif_same);
    conversation.messages.extend([
        answer(&id, "tool-output:one", false),
        user(vec![
            words("QUEUE-left"),
            picture(PNG),
            words("QUEUE-mid"),
            ContentBlock::Image {
                media_type: "image/gif".into(),
                data: GIF.into(),
            },
            words("QUEUE-right"),
        ]),
    ]);
    let second = t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(
        wire.len(),
        2,
        "one inference takes the result and the input"
    );
    assert_call_then_queue(&wire[0], &wire[1], &conversation, &call);
    assert_result_of(&wire[1], &id, "tool-output:one", false);
    McpObserved::read(run).assert_exchange(&conversation, &call, "tool-output:one", false);
    let (framed, images) = queued_input_of(&wire[1]);
    assert_eq!(framed, "QUEUE-left\nQUEUE-mid\nQUEUE-right");
    assert_eq!(images.len(), 2);
    super::assert_wire_image(&images[0], PNG);
    assert_eq!(
        images[1]["source"],
        serde_json::json!({"type": "base64", "media_type": "image/gif", "data": GIF})
    );
    assert!(!super::wire_text(&wire[0]).contains("QUEUE-"));
    let records = t.image_records(run);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, event_bus::DiagnosticSeverity::Info);
    assert!(
        records[0].1.starts_with("user input q2 (message "),
        "{}",
        records[0].1
    );
    for (position, hashed) in [(1, &same), (3, &gif_same)] {
        assert!(
            records[0]
                .1
                .contains(&format!("#{position} {hashed} -> {hashed} (unchanged)")),
            "{}",
            records[0].1
        );
    }
    assert!(
        records[0]
            .1
            .contains("the bridge got the host's blocks exactly")
    );
    let first_detail = records[0].1.clone();
    let first_uuid = uuid_of(&first_detail).to_owned();

    // The next turn: the queued input is in the history the session carries on from.
    conversation
        .messages
        .extend([second.message.clone(), user(vec![words("QUEUE-follow-up")])]);
    let third = t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 3);
    super::assert_normal_prefix(&wire[1], &wire[2]);
    assert_eq!(wire_images(&wire[2]).len(), 2);
    assert!(wire[2].last_user_text.contains("QUEUE-follow-up"));
    assert!(t.image_records(run).is_empty());

    // An image alone beside an error result: still that call's result, still an error.
    conversation.messages.extend([
        third.message,
        user(vec![words(r#"go [call-tool:read:{"path":"fixture"}]"#)]),
    ]);
    let called = t.client.send(&t.auth, &conversation).await.unwrap();
    let again = pending_call(&called.message);
    assert_ne!(again, id);
    let second_call = called.message.clone();
    conversation.messages.extend([
        called.message,
        answer(&again, "tool-error:two", true),
        user(vec![picture(PNG)]),
    ]);
    t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 5);
    assert_call_then_queue(&wire[3], &wire[4], &conversation, &second_call);
    assert_result_of(&wire[4], &again, "tool-error:two", true);
    let observed = McpObserved::read(run);
    observed.assert_exchange(&conversation, &second_call, "tool-error:two", true);
    observed.assert_exchange(&conversation, &call, "tool-output:one", false);
    let blocks = super::last_user(&wire[4]);
    assert_eq!(
        blocks.iter().filter(|b| b["type"] == "image").count(),
        1,
        "the image alone is delivered"
    );
    super::assert_wire_image(blocks.iter().find(|b| b["type"] == "image").unwrap(), PNG);
    assert_eq!(wire_images(&wire[4]).len(), 3, "the earlier two are kept");
    let records = t.image_records(run);
    assert_eq!(records.len(), 1, "{records:?}");
    assert!(
        records[0]
            .1
            .contains(&format!("#0 {same} -> {same} (unchanged)")),
        "{}",
        records[0].1
    );
    assert_ne!(uuid_of(&records[0].1), first_uuid);
    let second_detail = records[0].1.clone();

    // On the default policy the record outlives the process though nothing was changed.
    let stored = t.stored_image_records(run);
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert_eq!(stored[0].1, first_detail);
    assert_eq!(stored[1].1, second_detail);
    t.finish(&[run]).await;
}

/// A user's large PNG (more than one frame) that comes with a tool result. The bridge is told
/// the host's bytes exactly; the Claude Code process replays what it recorded and that replay
/// is the image the model's request carries, so the record states the conversion from the two
/// observations, as it does for a turn.
pub async fn product_queued_large_png() {
    let mut t = Ingress::start_observing().await;
    let png = huge_png();
    let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
    assert!(data.len() > providers::provider::claude_agent_sdk::MAX_FRAME_BYTES);
    let run = "queued-large";
    let (mut conversation, id) =
        waiting_on_a_call(&mut t, run, "G1: product host queued large image input").await;
    let call = conversation.messages.last().unwrap().clone();
    conversation.messages.extend([
        answer(&id, "tool-output:large", false),
        user(vec![
            words("LARGEQ-left"),
            picture(&data),
            words("LARGEQ-right"),
        ]),
    ]);
    let done = t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 2);
    assert_call_then_queue(&wire[0], &wire[1], &conversation, &call);
    assert_result_of(&wire[1], &id, "tool-output:large", false);
    McpObserved::read(run).assert_exchange(&conversation, &call, "tool-output:large", false);
    let (framed, images) = queued_input_of(&wire[1]);
    assert_eq!(framed, "LARGEQ-left\nLARGEQ-right");
    assert_eq!(images.len(), 1);
    let source = &images[0]["source"];
    assert_eq!(source["media_type"], "image/jpeg");
    let sent = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        source["data"].as_str().unwrap(),
    )
    .unwrap();
    assert_ne!(sent, png);
    let records = t.image_records(run);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].0, event_bus::DiagnosticSeverity::Warning);
    let before = format!("image/png {} B sha256:{}", png.len(), sha12(&png));
    let after = format!("image/jpeg {} B sha256:{}", sent.len(), sha12(&sent));
    assert!(
        records[0]
            .1
            .contains(&format!("#1 {before} -> {after} (changed by the CLI)")),
        "{}",
        records[0].1
    );
    assert!(
        records[0]
            .1
            .contains("the bridge got the host's blocks exactly")
    );
    let detail = records[0].1.clone();

    // The next turn carries the very JPEG of that request.
    conversation
        .messages
        .extend([done.message, user(vec![words("LARGEQ-follow-up")])]);
    t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 3);
    super::assert_normal_prefix(&wire[1], &wire[2]);
    let kept = wire_images(&wire[2]);
    assert_eq!(kept.len(), 1);
    let carried = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        kept[0]["source"]["data"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(carried, sent, "the same JPEG, not converted again");
    assert!(t.image_records(run).is_empty());
    let stored = t.stored_image_records(run);
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(stored[0].0, event_bus::DiagnosticSeverity::Warning);
    assert_eq!(stored[0].1, detail);
    t.finish(&[run]).await;
}

/// A queued image that cannot be delivered is refused before anything is released: neither the
/// queued input nor the result reaches the SDK. Four inputs that are not images the API takes:
/// text that is not base64, base64 that is not an image, an image of a blank MIME type, and a PNG
/// whose signature is right but whose body is cut off (the old signature check let it through).
/// The MCP server received the call and is shown to have sent no response. Each
/// is a run of its own, since a refused request ends the session that served it.
pub async fn product_queued_invalid_image_refusal() {
    let cut = {
        let png = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, PNG).unwrap();
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png[..24])
    };
    for (n, (media_type, data, reason)) in [
        ("image/png", "not base64!", "not valid base64"),
        (
            "image/png",
            "dGhpcyBpcyBub3QgYW4gaW1hZ2U=",
            "is not a valid image/png image",
        ),
        ("  ", PNG, "which is not one of"),
        ("image/png", cut.as_str(), "is not a valid image/png image"),
    ]
    .into_iter()
    .enumerate()
    {
        refused_queued_image(&format!("queued-invalid-{n}"), media_type, data, reason).await;
    }
}

async fn refused_queued_image(run: &str, media_type: &str, data: &str, reason: &str) {
    use event_bus::ProviderEvent;
    const RESULT: &str = "RESULT-held-until-the-queue-is-valid";
    let mut t = Ingress::start_observing().await;
    let (mut conversation, id) =
        waiting_on_a_call(&mut t, run, "G1: product host queued invalid image input").await;
    // The assistant's completed frame does not imply MCP receipt. Refusing the
    // image ends this session, so first establish that there is a call to hold.
    McpObserved::wait_for_first_call(run).await;
    let call = conversation.messages.last().unwrap().clone();
    conversation.messages.extend([
        answer(&id, RESULT, false),
        user(vec![
            words("before image"),
            ContentBlock::Image {
                media_type: media_type.into(),
                data: data.into(),
            },
            words("after image"),
        ]),
    ]);
    let error = t.client.send(&t.auth, &conversation).await.unwrap_err();
    assert!(error.to_string().contains(reason), "{error}");
    let held = |t: &Ingress| {
        let wire = t.mock.requests();
        assert_eq!(
            wire.len(),
            1,
            "neither queued text nor the result reached the model"
        );
        for request in &wire {
            let text = super::wire_text(request);
            assert!(!text.contains(RESULT) && !text.contains("before image"));
        }
    };
    held(&t);
    let failed: Vec<_> = t
        .drain()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Provider(ProviderEvent::RequestFailed {
                run_id: Some(failed),
                ..
            }) => Some(failed),
            _ => None,
        })
        .collect();
    assert_eq!(failed, [run]);
    assert!(t.image_records(run).is_empty(), "nothing was delivered");
    // Once the session is gone and every process reaped, nothing that was held got out: the MCP
    // server received the call and answered it neither with the result nor with an error. The
    // observation is in the run's copy, so it is read after the processes are gone and before
    // the run is released.
    wait_retired().await;
    McpObserved::read(run).assert_unanswered(&conversation, &call);
    release_run(run);
    wait_retired().await;
    held(&t);
    t.finish(&[run]).await;
}

pub async fn product_manual_compaction() {
    let mut rig = Rig::start().await.with_storage();
    rig.runtime = rig.runtime.with_compaction(config::CompactionConfig {
        keep_recent_tokens: 128,
        summarizer: config::SummarizerKind::Structural,
        ..Default::default()
    });
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();
    let opening = "HOST-old-cut-".to_owned() + &"old session context. ".repeat(120);
    let run = rig.chat("host-compact", &opening);
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    for n in 0..3 {
        let text = format!("HOST-tail-{n} {}", "retained turn content. ".repeat(80));
        rig.runtime.send_message(run, text).unwrap();
        until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    }
    rig.runtime.compact(run).unwrap();
    rig.runtime
        .send_message(run, "HOST-after-requesting-compact".into())
        .unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    let (events, lag) = evidence.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let mut checkpoints = Vec::new();
    for event in events {
        match event.kind {
            EventKind::Compaction(CompactionEvent::Compacted {
                reason,
                compacted_range_start,
                compacted_range_end,
                ..
            }) => checkpoints.push((reason, compacted_range_start, compacted_range_end)),
            EventKind::Provider(ProviderEvent::RequestCompleted {
                purpose: Some(RequestPurpose::Compaction),
                ..
            }) => panic!("unexpected compaction request"),
            EventKind::Provider(ProviderEvent::RequestFailed { detail, .. }) => {
                panic!("the compaction must not fail a request: {detail:?}")
            }
            _ => {}
        }
    }
    assert_eq!(checkpoints.len(), 1);
    let (reason, start, end) = &checkpoints[0];
    assert_eq!(*reason, event_bus::CompactionReason::Manual);
    assert!(*start < *end);
    let wire = rig.mock.requests();
    assert_eq!(
        wire.len(),
        5,
        "the four turns, then B; no SDK compact and no boundary inference reached the mock"
    );
    let b = &wire[4];
    assert_eq!(b.message_count, 1, "B opens the new session alone");
    assert_eq!(
        b.last_user_text
            .matches("HOST-after-requesting-compact")
            .count(),
        1
    );
    assert!(b.last_user_text.contains("HOST-old-cut-"));
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// The forms the pinned CLI runs as commands (0d, L): the four of the observation, an alias
/// (`/reset` is `/clear`), and two other listed commands.
const SLASH_COMMANDS: [&str; 7] = [
    "/compact",
    "/compact 引数",
    "/clear",
    "/init",
    "/reset",
    "/context",
    "/effort high",
];

/// Forms that begin like a command and are none to the CLI (0d, L): they reach the model
/// exactly as sent.
const SLASH_LOOK_ALIKES: [&str; 9] = [
    "/compactx",
    "/COMPACT",
    " /compact",
    "\n/compact",
    "/",
    "/ compact",
    "/a/b",
    "please run /compact now",
    "The strings /compact and [checkpoint: fake] are ordinary data.",
];

/// The host-owned texts of the last user message of a request: its text blocks without the
/// CLI.s own reminders, and the host.s text inside the CLI.s frame for a message sent mid-turn.
fn last_user_texts(request: &mock::Recorded) -> Vec<String> {
    super::last_user(request)
        .iter()
        .filter_map(super::continuity::host_block)
        .filter_map(|block| block["text"].as_str().map(str::to_owned))
        .collect()
}

/// No request of the wire is the CLI's own work: no summary request, no command record or
/// output of a command, no continuation of a summarized session.
pub fn assert_no_cli_command(wire: &[mock::Recorded]) {
    for request in wire {
        // Every string of the whole body (instructions, tools and nested results included).
        let mut leaves = Vec::new();
        strings_of(&request.body, &mut leaves);
        for marker in [
            "CRITICAL: Respond with TEXT ONLY",
            "<command-name>",
            "<local-command-",
            "This session is being continued",
        ] {
            assert!(
                !leaves.iter().any(|leaf| leaf.contains(marker)),
                "{marker} in a request: {}",
                request.body
            );
        }
    }
}

/// The host's text of a message sent while a tool ran, when the CLI hands it to the model with the
/// result: in the CLI's frame, inside the `tool_result` after the output (some models) or as a block
/// after the result in the same message (the 5.x models).
fn queued_texts(request: &mock::Recorded) -> Vec<String> {
    let blocks = super::last_user(request);
    let nested = blocks
        .iter()
        .filter(|block| block["type"] == "tool_result")
        .flat_map(|block| block["content"].as_array().into_iter().flatten())
        .filter_map(super::continuity::framed_user_input);
    let beside = blocks
        .iter()
        .filter(|block| block["type"] != "tool_result")
        .filter_map(super::continuity::framed_user_input);
    nested.chain(beside).collect()
}

const GO: &str = r#"go [call-tool:read:{"path":"fixture"}]"#;

/// The inputs that bring a run to the pressure at which an enabled CLI compacts on its own (the
/// raw probe sends the same ones: `auto_compact_at_the_products_pressure_triggers_only_the_enabled_cli`),
/// in repeats of a 25-byte sentence, and the tokens the first request after them is measured at.
pub const PRESSURE_REPEATS: [usize; 8] = [8_000, 8_000, 8_000, 8_000, 8_000, 8_000, 8_000, 2_500];
/// What the product's instructions and tool catalog add to its first request over the probe's.
pub const PROBE_PADDING_REPEATS: usize = 990;

/// The enabled CLI (2.1.355, `claude-sonnet-5-5`) attempted a compaction at 366,184 tokens of this
/// probe and not at 365,790 (measured with 1,500 and 1,437 repeats in the last input, the other
/// seven at 8,000), so a run past this is where only it would act.
pub const PRESSURE_FLOOR_TOKENS: usize = 366_000;

/// The tokens the mock counted in `request`'s prompt (what it reports as usage).
pub fn pressure_tokens(request: &mock::Recorded) -> usize {
    request.prompt_bytes.div_ceil(mock::BYTES_PER_TOKEN)
}
const PRESSURE_INPUTS: usize = PRESSURE_REPEATS.len();

/// One input in each of the ways it reaches the model, in a conversation of its own: the first
/// turn of a new session, a follow-up of the resident one and, when `queued`, beside a tool
/// result. `expected` is what the model is told each time; nothing the CLI could run happens, the
/// history is kept (each request carries the one before) and an ordinary turn after them still
/// sees no output of a command.
async fn slash_conversation(
    t: &mut Ingress,
    run: &str,
    sample: &str,
    expected: &str,
    queued: bool,
) {
    let first_wire = t.mock.requests().len();
    let system = text(Role::System, "L: product host slash input");
    let mut conversation = t.request(run, vec![system, text(Role::User, sample)]);
    let reply = t.client.send(&t.auth, &conversation).await.unwrap();
    conversation
        .messages
        .extend([reply.message, text(Role::User, sample)]);
    let reply = t.client.send(&t.auth, &conversation).await.unwrap();
    let mut call = None;
    if queued {
        conversation
            .messages
            .extend([reply.message, text(Role::User, GO)]);
        let called = t.client.send(&t.auth, &conversation).await.unwrap();
        let id = pending_call(&called.message);
        conversation.messages.extend([
            called.message,
            answer(&id, "tool-output:slash", false),
            text(Role::User, sample),
        ]);
        call = Some(id);
        let reply = t.client.send(&t.auth, &conversation).await.unwrap();
        conversation.messages.push(reply.message);
    } else {
        conversation.messages.push(reply.message);
    }
    conversation
        .messages
        .push(text(Role::User, "SLASH-after-ordinary"));
    t.client.send(&t.auth, &conversation).await.unwrap();

    let wire = t.mock.requests();
    let mine = &wire[first_wire..];
    assert_eq!(mine.len(), if queued { 5 } else { 3 }, "{sample:?}");
    assert_eq!(last_user_texts(&mine[0]), [expected], "{sample:?}: new");
    assert_eq!(
        last_user_texts(&mine[1]),
        [expected],
        "{sample:?}: follow-up"
    );
    if let Some(id) = call {
        assert_eq!(queued_texts(&mine[3]), [expected], "{sample:?}: queued");
        let result = &super::last_user(&mine[3])[0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], id.as_str());
        assert_eq!(
            result["content"][0]["text"].as_str().map(str::trim_end),
            Some("tool-output:slash"),
            "the result is the host's, ahead of the input"
        );
    }
    assert_eq!(
        last_user_texts(mine.last().unwrap()),
        ["SLASH-after-ordinary"]
    );
    for pair in mine.windows(2) {
        super::assert_normal_prefix(&pair[0], &pair[1]);
    }
    assert_no_cli_command(mine);
    // The bus holds 64 events: read them (none lost) before the next conversation adds more.
    assert_no_boundary(&t.drain(), run, mine);
}

/// A conversation of `run` that took the whole of `mine` opened no host boundary: its requests
/// are one session's, that session is the one the run's record names, the record holds no
/// transition and nothing pending, and the events hold no compaction and no boundary notice.
fn assert_no_boundary(events: &[event_bus::Event], run: &str, mine: &[mock::Recorded]) {
    let session = owner_of(&mine[0]);
    assert_one_session(mine, &session);
    let binding = binding_of(&run_copy_dir(run).expect("the run's directory"));
    assert_eq!(binding["session_id"], session.as_str(), "{run}");
    assert!(binding["transition"].is_null(), "{run}: {binding}");
    assert_eq!(binding["pending"], serde_json::json!([]), "{run}");
    assert_no_open_boundary(&run_copy_dir(run).expect("the run's directory"), run);
    for event in events {
        match &event.kind {
            EventKind::Compaction(CompactionEvent::Compacted { checkpoint_id, .. }) => {
                panic!("{run}: a checkpoint {checkpoint_id} was made")
            }
            EventKind::Diagnostic(diagnostic)
                if diagnostic.code
                    == event_bus::event::diagnostic_codes::PROVIDER_SESSION_BOUNDARY =>
            {
                panic!("{run}: a boundary was announced: {}", diagnostic.detail)
            }
            _ => {}
        }
    }
}

/// Every form the CLI runs as a command reaches the model as ordinary data: the text the user
/// sent, between the markers of the smallest quoting frame, in a new session, a resident one
/// and beside a tool result. No summary request, new session or command output appears, and the
/// host's own record of the conversation is not touched.
pub async fn product_slash_commands_reach_the_model_quoted() {
    let mut t = Ingress::start().await;
    let mut runs = Vec::new();
    for (n, sample) in SLASH_COMMANDS.into_iter().enumerate() {
        let run = format!("slash-command-{n}");
        let expected = super::boundary_slash::quoted(sample);
        assert!(!expected.starts_with('/'));
        slash_conversation(&mut t, &run, sample, &expected, true).await;
        runs.push(run);
    }
    t.finish(&runs.iter().map(String::as_str).collect::<Vec<_>>())
        .await;
}

/// Text that only looks like a command is not rewritten by a byte, and the block the CLI reads
/// decides: a command-shaped text before an image stays as it is, one after an image is quoted.
/// Adjacent texts reach the CLI as one, so a command followed by more text is a command with
/// arguments (quoted), and a command after other text is not one.
pub async fn product_slash_look_alikes_are_not_rewritten() {
    let mut t = Ingress::start().await;
    let mut runs = Vec::new();
    for (n, sample) in SLASH_LOOK_ALIKES.into_iter().enumerate() {
        let run = format!("slash-look-alike-{n}");
        // The CLI folds a queued text that begins with a slash (after trimming) into a turn of its
        // own, not into the inference that takes the tool result; the host refuses that (1b-Q).
        slash_conversation(
            &mut t,
            &run,
            sample,
            sample,
            !sample.trim().starts_with('/'),
        )
        .await;
        runs.push(run);
    }
    let system = text(Role::System, "L: product host slash block order");
    let quoted = super::boundary_slash::quoted;
    let cases: [(&str, Vec<ContentBlock>, Vec<String>); 4] = [
        (
            "before-image",
            vec![words("/compact"), picture(PNG)],
            vec!["/compact".into()],
        ),
        // The provider joins adjacent texts with a blank line before the CLI sees them.
        (
            "before-text",
            vec![words("/clear"), words("TAIL-after")],
            vec![quoted("/clear\n\nTAIL-after")],
        ),
        (
            "after-image",
            vec![picture(PNG), words("/compact")],
            vec![quoted("/compact")],
        ),
        (
            "after-text",
            vec![words("LEAD-before"), words("/init")],
            vec!["LEAD-before\n\n/init".into()],
        ),
    ];
    for (label, blocks, expected) in cases {
        let run = format!("slash-blocks-{label}");
        let before = t.mock.requests().len();
        let request = t.request(&run, vec![system.clone(), user(blocks.clone())]);
        t.client.send(&t.auth, &request).await.unwrap();
        let wire = t.mock.requests();
        assert_eq!(wire.len() - before, 1, "{label}");
        // Beside an image the CLI adds a text of its own that names where it saved the image, and
        // ends the text that follows an image with a newline.
        let mut told = last_user_texts(&wire[before]);
        told.retain(|t| !t.starts_with("[Image: source: "));
        for t in &mut told {
            if let Some(kept) = t.strip_suffix('\n') {
                *t = kept.to_owned();
            }
        }
        assert_eq!(told, expected, "{label}");
        let images = wire_images(&wire[before]).len();
        assert_eq!(
            images,
            blocks
                .iter()
                .filter(|b| matches!(b, ContentBlock::Image { .. }))
                .count()
        );
        assert_no_cli_command(&wire[before..]);
        // The one drain serves both: no host boundary opened (the session, the record, the events)
        // and the delivery records of the images.
        let events = t.drain();
        assert_no_boundary(&events, &run, &wire[before..]);
        let records = image_records_in(events, &run);
        if images > 0 {
            assert_eq!(records.len(), 1, "{label}: {records:?}");
            assert_eq!(records[0].0, event_bus::DiagnosticSeverity::Info, "{label}");
            assert!(
                records[0]
                    .1
                    .contains("the bridge got the host's blocks exactly"),
                "{}",
                records[0].1
            );
        } else {
            assert!(records.is_empty());
        }
        runs.push(run);
    }
    t.finish(&runs.iter().map(String::as_str).collect::<Vec<_>>())
        .await;
}

/// The runtime's own input path (not `AgentRuntime::compact`), and a host notice delivered to the
/// run: no form the CLI runs as a command (`SLASH_COMMANDS`, one input each) and no notice that
/// names one starts a host boundary. The model is asked once for each, the run waits again, and
/// after every one (observed before anything is released) the run is as it was: the session and
/// its record, the staged sessions and the stored checkpoints are the anchor's, the host emitted
/// no compaction and no boundary notice, no call started, and every request of the wire is the
/// one session's.
pub async fn product_slash_as_user_data() {
    let rig = Rig::start().await.with_storage();
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();
    let run = rig.chat("slash-as-data", "HOST opening before ordinary input");
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    let anchor = Anchor::take(&rig, run);
    assert!(anchor.checkpoints().is_empty());

    for (n, sample) in SLASH_COMMANDS.into_iter().enumerate() {
        rig.runtime.send_message(run, sample.into()).unwrap();
        until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
        let wire = rig.mock.requests();
        assert_eq!(wire.len(), n + 2, "{sample:?}: the input, nothing else");
        assert_eq!(
            last_user_texts(&wire[n + 1]),
            [super::boundary_slash::quoted(sample)],
            "{sample:?}"
        );
        super::assert_normal_prefix(&wire[n], &wire[n + 1]);
        anchor.assert_unchanged(
            &rig,
            &evidence.drain_pending_snapshot_counting_lag(),
            &[],
            sample,
        );
    }

    let before = rig.mock.requests().len();
    assert_eq!(before, SLASH_COMMANDS.len() + 1);
    rig.runtime.deliver_notice(run, "/clear").unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    let wire = rig.mock.requests();
    assert_eq!(wire.len(), before + 1, "the notice is one more inference");
    assert!(
        last_user_texts(&wire[before])
            .iter()
            .any(|t| t.contains("/clear")),
        "the notice reaches the model: {:?}",
        last_user_texts(&wire[before])
    );
    super::assert_normal_prefix(&wire[before - 1], &wire[before]);
    assert_no_cli_command(&wire);
    anchor.assert_unchanged(
        &rig,
        &evidence.drain_pending_snapshot_counting_lag(),
        &[],
        "the notice",
    );
    assert_one_session(&wire, anchor.session());

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// A command sent while a tool of the run is held waits for the result's request and reaches the
/// model as its own input, quoted (the CLI would otherwise run a command-shaped text), and starts
/// no host boundary: the call started once, the run is as it was.
pub async fn product_slash_sent_during_a_tool() {
    let rig = Rig::start().await.with_storage();
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();
    let run = rig.chat("slash-queued", "HOST opening before the call");
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    let anchor = Anchor::take(&rig, run);
    let hold = rig.executed.hold_at(1);
    rig.runtime.send_message(run, GO.into()).unwrap();
    hold.reached().await;
    rig.runtime.send_message(run, "/compact".into()).unwrap();
    hold.release();
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;

    let wire = rig.mock.requests();
    assert_eq!(
        wire.len(),
        4,
        "the opening, the call, the result, then the input"
    );
    assert_eq!(
        last_user_texts(&wire[3]),
        [super::boundary_slash::quoted("/compact")]
    );
    let result = &super::last_user(&wire[2])[0];
    assert_eq!(result["type"], "tool_result");
    assert!(
        queued_texts(&wire[2]).is_empty(),
        "the runtime holds the input back"
    );
    let call_id = result["tool_use_id"].as_str().unwrap().to_owned();
    super::assert_normal_prefix(&wire[1], &wire[2]);
    super::assert_normal_prefix(&wire[2], &wire[3]);
    assert_no_cli_command(&wire);
    anchor.assert_unchanged(
        &rig,
        &evidence.drain_pending_snapshot_counting_lag(),
        std::slice::from_ref(&call_id),
        "/compact sent during a tool",
    );
    assert_one_session(&wire, anchor.session());

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// The CLI's own automatic compaction does not happen in the product. The run takes inputs until
/// its context is over the window the CLI compacts at (the mock's usage is derived from what a
/// request carries, and the host's own compaction is off), and then two more. Every input is the
/// one request of the run's one session and carries everything before it, with no summary
/// request, no command output, no continued session and no new session, and after each the run is
/// as it was. The positive control (the CLI under the same kind of pressure with its automatic
/// compaction enabled does ask) is `auto_compact_at_the_products_pressure_triggers_only_the_enabled_cli`.
/// Checked against a trusted Nix bundle of the product bridge with only `DISABLE_AUTO_COMPACT`
/// removed from `sidecars/claude-agent-sdk/bridge.mjs` (`nix build .#claude-agent-sdk-bridge`): the
/// last pressure input (input 3) then reaches the mock with two more requests than its own.
pub async fn product_cli_auto_compaction_stays_off_under_pressure() {
    let rig = Rig::start_configured(|config| {
        // Neither the host compacts nor its window refuses the context: only the CLI could act on it.
        config.compaction.enabled = false;
        config.compaction.context_window_tokens = 100_000_000;
    })
    .await
    .with_storage();
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();
    let run = rig.chat("cli-auto-compact", "PRESSURE-opening");
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    let anchor = Anchor::take(&rig, run);

    let mut inputs: Vec<String> = PRESSURE_REPEATS
        .iter()
        .enumerate()
        .map(|(n, repeats)| {
            format!(
                "PRESSURE-input-{n} {}",
                "synthetic context usage. ".repeat(*repeats)
            )
        })
        .collect();
    inputs.extend(["PRESSURE-follow-up-1".into(), "PRESSURE-follow-up-2".into()]);
    for (n, input) in inputs.iter().enumerate() {
        rig.runtime.send_message(run, input.clone()).unwrap();
        until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
        let wire = rig.mock.requests();
        assert_eq!(wire.len(), n + 2, "input {n}: the input, nothing else");
        assert_eq!(last_user_texts(&wire[n + 1]), std::slice::from_ref(input));
        super::assert_normal_prefix(&wire[n], &wire[n + 1]);
        assert!(
            wire[n + 1].cached_bytes >= wire[n].prompt_bytes,
            "input {n}: the input carries everything before it"
        );
        assert_no_cli_command(&wire);
        anchor.assert_unchanged(
            &rig,
            &evidence.drain_pending_snapshot_counting_lag(),
            &[],
            &format!("input {n}"),
        );
    }
    let wire = rig.mock.requests();
    let tokens = pressure_tokens(&wire[PRESSURE_INPUTS]);
    assert!(
        tokens > PRESSURE_FLOOR_TOKENS,
        "the last pressure request is {tokens} tokens: not past the {PRESSURE_FLOOR_TOKENS} that the enabled CLI compacts at"
    );
    assert_one_session(&wire, anchor.session());

    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

/// What the refused request carried that the copy is not compared with.
#[derive(Clone, Copy, Debug)]
pub enum RefusedInput {
    /// A user's text and a PNG as a new input.
    Image,
    /// A user's text and a PNG queued beside a tool result.
    Queued,
}

/// Whether a role-chain member switch of `run` is one a summary follows, asked as the runtime
/// asks it: the next request has another member's instructions, `before` is the host's history.
async fn member_summary_grounded(
    t: &Ingress,
    run: &str,
    request: &ChatRequest,
) -> Result<bool, providers::ProviderError> {
    let mut next = request.clone();
    next.messages[0] = text(Role::System, "G2: the next member's instructions");
    let before: Vec<Message> = request
        .messages
        .iter()
        .filter(|message| message.role != Role::System)
        .cloned()
        .collect();
    let boundary = providers::sdk_boundary::SdkBoundary::new(
        "b-1",
        run,
        vec![providers::sdk_boundary::BoundaryFact::Member { to: "next".into() }],
    )
    .unwrap();
    t.client
        .summary_boundary_host()
        .expect("the client takes summary boundaries")
        .member_summary_grounded(&next, &before, &boundary)
        .await
}

fn transcript_path(run: &str) -> std::path::PathBuf {
    let projects = providers::provider::claude_agent_sdk::run_copy_dir(run)
        .unwrap()
        .join("config/projects");
    let mut found: Vec<_> = std::fs::read_dir(projects)
        .unwrap()
        .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    assert_eq!(found.len(), 1, "one transcript copy: {found:?}");
    found.remove(0)
}

/// A member switch after a 429 follows an input the copy is not compared with (an
/// image, input queued beside a result) and a copy whose text of it is not the one sent: the check
/// of the copy is of the confirmed position and of unreceived answers only. The same copy is
/// refused once a line of it is not what it claims to be, or holds an answer the host did not
/// receive.
pub async fn product_member_summary_follows_a_refused_input_whatever_the_copy_holds_of_it(
    case: RefusedInput,
) {
    let mut t = Ingress::start().await;
    let run = match case {
        RefusedInput::Image => "grounded-image",
        RefusedInput::Queued => "grounded-queued",
    };
    let (request, marker) = match case {
        RefusedInput::Image => {
            let mut request = t.request(
                run,
                vec![
                    text(Role::System, "G2: the first member's instructions"),
                    text(Role::User, "first question"),
                ],
            );
            let reply = t.client.send(&t.auth, &request).await.unwrap();
            request.messages.push(reply.message);
            request.messages.push(user(vec![
                words("IMAGE-left"),
                picture(PNG),
                words("IMAGE-right"),
            ]));
            (request, "IMAGE-left")
        }
        RefusedInput::Queued => {
            let (mut request, id) =
                waiting_on_a_call(&mut t, run, "G2: the first member's instructions").await;
            request.messages.extend([
                answer(&id, "tool-output:one", false),
                user(vec![
                    words("QUEUE-left"),
                    picture(PNG),
                    words("QUEUE-right"),
                ]),
            ]);
            (request, "QUEUE-left")
        }
    };
    t.mock.rate_limit_response(2);
    t.client
        .send(&t.auth, &request)
        .await
        .expect_err("the request is refused with a 429");
    assert!(
        member_summary_grounded(&t, run, &request).await.unwrap(),
        "a refused image or queued input is no reason to refuse the summary"
    );

    // The copy holds another text for the input than the one sent: the same.
    let path = transcript_path(run);
    let original = std::fs::read_to_string(&path).unwrap();
    assert!(original.contains(marker), "the copy holds the input");
    std::fs::write(&path, original.replace(marker, "ALTERED-IN-THE-COPY")).unwrap();
    assert!(member_summary_grounded(&t, run, &request).await.unwrap());

    // A line that is not what it claims to be, and an answer the host did not receive, are not.
    let answer_line = original
        .lines()
        .find(|line| line.contains("\"type\":\"assistant\"") && !line.contains("isApiError"))
        .expect("the copy holds an answer")
        .to_owned();
    let mut unreceived: serde_json::Value = serde_json::from_str(&answer_line).unwrap();
    unreceived["uuid"] = serde_json::json!("unreceived");
    unreceived["message"]["id"] = serde_json::json!("msg_unreceived");
    let mut empty = unreceived.clone();
    empty["message"]["id"] = serde_json::json!("msg_empty");
    empty["message"]["content"] = serde_json::json!([]);
    for refused in [
        unreceived.to_string(),
        empty.to_string(),
        r#"{"type":"user","uuid":"no-role","message":{"content":"x"}}"#.to_owned(),
    ] {
        std::fs::write(&path, format!("{original}\n{refused}\n")).unwrap();
        let verdict = member_summary_grounded(&t, run, &request).await;
        assert!(
            verdict.is_err_and(|error| error
                .to_string()
                .contains("its old copy cannot take a summary boundary")),
            "{refused}"
        );
    }
    std::fs::write(&path, &original).unwrap();
    assert!(member_summary_grounded(&t, run, &request).await.unwrap());

    // A run whose request was not refused has no evidence of a refusal: the switch is not one a
    // summary follows, and that is not an error.
    let quiet = "grounded-quiet";
    let mut quiet_request = t.request(
        quiet,
        vec![
            text(Role::System, "G2: the first member's instructions"),
            text(Role::User, "first question"),
        ],
    );
    let reply = t.client.send(&t.auth, &quiet_request).await.unwrap();
    quiet_request.messages.push(reply.message);
    assert!(
        !member_summary_grounded(&t, quiet, &quiet_request)
            .await
            .unwrap()
    );
    t.finish(&[run, quiet]).await;
}

/// A run whose first turn the session answered, and the request of its next (ordinary) turn: the
/// session holds a confirmed SDK position, so the next turn is recorded before it is sent.
async fn settled_ingress(run: &str) -> (Ingress, ChatRequest) {
    let t = Ingress::start().await;
    let mut conversation = t.request(
        run,
        vec![
            text(Role::System, "G1: product turn in flight"),
            text(Role::User, "first question"),
        ],
    );
    let first = t.client.send(&t.auth, &conversation).await.unwrap();
    conversation
        .messages
        .extend([first.message, text(Role::User, "second question")]);
    assert_eq!(t.mock.requests().len(), 1);
    (t, conversation)
}

fn binding_bytes(run: &str) -> Vec<u8> {
    std::fs::read(
        run_copy_dir(run)
            .expect("the run's directory")
            .join("binding.json"),
    )
    .unwrap()
}

fn recorded_in_flight(run: &str) -> serde_json::Value {
    binding_of(&run_copy_dir(run).expect("the run's directory"))["in_flight"].clone()
}

/// The refusal a request of unknown outcome meets on the next try, and nothing sent for it.
fn assert_request_unknown(error: &providers::ProviderError) {
    let text = error.to_string();
    assert!(text.contains("cannot be resumed"), "{text}");
    assert!(
        text.contains("nothing says whether the model received it"),
        "{text}"
    );
}

/// The record a normal turn is made before it is sent fails: nothing is sent, the record on disk
/// is byte for byte what it was, and the same turn is then sent once, on the same prefix, leaving
/// no turn in flight behind.
pub async fn product_turn_record_failure_sends_nothing() {
    use providers::provider::claude_agent_sdk as sdk;
    let run = "ingress-in-flight-record-fails";
    let (t, conversation) = settled_ingress(run).await;
    let before = binding_bytes(run);
    assert!(recorded_in_flight(run).is_null());

    sdk::fail_request_record_for_tests(true);
    let failed = t.client.send(&t.auth, &conversation).await;
    sdk::fail_request_record_for_tests(false);
    let error = failed.expect_err("the turn could not be recorded");
    assert!(error.to_string().contains("nothing was sent"), "{error}");
    assert_eq!(t.mock.requests().len(), 1, "nothing was sent");
    assert_eq!(binding_bytes(run), before, "the record is as it was");

    wait_retired().await;
    t.client.send(&t.auth, &conversation).await.unwrap();
    let wire = t.mock.requests();
    assert_eq!(wire.len(), 2, "the turn was sent once");
    super::assert_normal_prefix(&wire[0], &wire[1]);
    assert!(recorded_in_flight(run).is_null(), "the answer cleared it");
    t.finish(&[run]).await;
}

/// The turn is recorded and the core's processes die before anything is written to the session:
/// the record says so durably, nothing is sent, and the next try is refused without sending.
pub async fn product_turn_stopped_after_its_record_is_never_sent() {
    use providers::provider::claude_agent_sdk as sdk;
    let run = "ingress-in-flight-held";
    let (t, conversation) = settled_ingress(run).await;
    let hold = sdk::hold_turn_writes_for_tests(true).expect("the hold");
    let (sent, ()) = tokio::join!(t.client.send(&t.auth, &conversation), async {
        hold.reached().await;
        assert_eq!(recorded_in_flight(run)["turn"], 2, "the turn is recorded");
        assert_eq!(t.mock.requests().len(), 1, "and nothing was sent yet");
        assert!(t.ledger.stop_all_children() > 0);
        hold.release();
    });
    sdk::hold_turn_writes_for_tests(false);
    sent.expect_err("the session is gone");
    wait_retired().await;
    assert_eq!(t.mock.requests().len(), 1);

    let again = t.client.send(&t.auth, &conversation).await;
    assert_request_unknown(&again.expect_err("refused"));
    assert_eq!(
        t.mock.requests().len(),
        1,
        "nothing was sent for the second try"
    );
    assert_eq!(
        recorded_in_flight(run)["turn"],
        2,
        "the record stays as it is"
    );
    t.finish(&[run]).await;
}

/// The turn reached the model and the core's processes die with its answer outstanding. The copy
/// is put back to the position it confirmed before the turn, so that nothing about the copy says the
/// turn was received; only the record of the turn refuses to send it a second time.
pub async fn product_turn_stopped_with_its_answer_outstanding_is_never_sent_again() {
    let run = "ingress-in-flight-answer";
    let (t, conversation) = settled_ingress(run).await;
    let transcript = transcript_path(run);
    let confirmed = std::fs::read(&transcript).unwrap();
    t.mock.hold_response(2);
    let (sent, ()) = tokio::join!(t.client.send(&t.auth, &conversation), async {
        t.mock.wait_requests(2).await;
        assert!(t.ledger.stop_all_children() > 0);
    });
    sent.expect_err("the session died with the answer outstanding");
    wait_retired().await;
    std::fs::write(&transcript, &confirmed).unwrap();
    t.mock.release();
    assert_eq!(t.mock.requests().len(), 2);

    let again = t.client.send(&t.auth, &conversation).await;
    assert_request_unknown(&again.expect_err("refused"));
    assert_eq!(
        t.mock.requests().len(),
        2,
        "the turn was not sent a second time"
    );
    assert_eq!(recorded_in_flight(run)["turn"], 2);
    t.finish(&[run]).await;
}

/// Where the refused request of [`product_member_summary_moves_to_another_profile_and_account`]
/// sits in its turn.
#[derive(Clone, Copy, Debug)]
pub enum RefusedAt {
    /// A new input, after a turn the session answered.
    NewInput,
    /// The request that carries a tool result back, after the call the session made.
    ResultsStep,
}

const OTHER_PROFILE: &str = "claude-b";
const OTHER_ACCOUNT: &str = "offline-other";

/// Whether a member switch of `run` is one a summary follows, as `client` (another profile and
/// account than the refused session's) asks it: the next request has the same instructions and
/// settings, so only its profile tells it from the refused session's.
async fn grounded_as(
    client: &ClaudeAgentSdkClient,
    run: &str,
    request: &ChatRequest,
) -> Result<bool, providers::ProviderError> {
    let before: Vec<Message> = request
        .messages
        .iter()
        .filter(|message| message.role != Role::System)
        .cloned()
        .collect();
    let boundary = providers::sdk_boundary::SdkBoundary::new(
        "b-1",
        run,
        vec![providers::sdk_boundary::BoundaryFact::Member { to: "next".into() }],
    )
    .unwrap();
    client
        .summary_boundary_host()
        .expect("the client takes summary boundaries")
        .member_summary_grounded(request, &before, &boundary)
        .await
}

/// A run whose request was refused with a 429 moves to a client of another profile and account.
/// The old record is judged as the refused session's own only when it names the identity this
/// process saw the 429 on (a record naming another profile or account is not the refused
/// session's); then the other profile's client is asked, and for a new input stages, adopts and
/// sends the summary on a new session of its own profile and account, sending nothing to the old
/// one. The same profile with another account alone is no member switch.
pub async fn product_member_summary_moves_to_another_profile_and_account(at: RefusedAt) {
    use providers::sdk_boundary::{BoundaryFact, SdkBoundary};
    const SYSTEM: &str = "G3: the first member's instructions";
    const CHECKPOINT: &str = "a summary stands here";
    const LATEST: &str = "the latest input of the run";
    let mut t = Ingress::start().await;
    let run = match at {
        RefusedAt::NewInput => "across-new-input",
        RefusedAt::ResultsStep => "across-results-step",
    };
    let request = match at {
        RefusedAt::NewInput => {
            let mut request = t.request(
                run,
                vec![
                    text(Role::System, SYSTEM),
                    text(Role::User, "first question"),
                ],
            );
            let reply = t.client.send(&t.auth, &request).await.unwrap();
            request.messages.push(reply.message);
            request.messages.push(text(Role::User, "second question"));
            request
        }
        RefusedAt::ResultsStep => {
            let (mut request, id) = waiting_on_a_call(&mut t, run, SYSTEM).await;
            request.messages.push(answer(&id, "tool-output:one", false));
            request
        }
    };
    t.mock.rate_limit_response(2);
    t.client
        .send(&t.auth, &request)
        .await
        .expect_err("the request is refused with a 429");
    let sent = t.mock.requests().len();
    assert_eq!(sent, 2);
    let run_dir = run_copy_dir(run).expect("the run's directory");
    let old = binding_of(&run_dir);
    assert_eq!(old["profile"], PROFILE);
    assert_eq!(old["account"], OFFLINE_ACCOUNT_ID);
    let old_session = old["session_id"].as_str().unwrap().to_owned();
    let (other, other_auth) = t.client_as(OTHER_PROFILE, OTHER_ACCOUNT);
    let before: Vec<Message> = request
        .messages
        .iter()
        .filter(|message| message.role != Role::System)
        .cloned()
        .collect();
    let after = t.request(
        run,
        vec![
            text(Role::System, SYSTEM),
            text(Role::User, CHECKPOINT),
            text(Role::User, LATEST),
        ],
    );
    let staged_boundary = SdkBoundary::new(
        "b-x",
        run,
        vec![
            BoundaryFact::Compaction {
                checkpoint: "ckpt-x".into(),
            },
            BoundaryFact::Member { to: "next".into() },
        ],
    )
    .unwrap();
    let nothing_staged = || {
        std::fs::read_dir(run_dir.join("stage")).map_or(true, |mut staged| staged.next().is_none())
    };

    // A record that names another profile or account than the one the 429 was seen on is not the
    // refused session's: nothing is asked of it, staged or sent.
    let record = run_dir.join("binding.json");
    let original = std::fs::read(&record).unwrap();
    for field in ["profile", "account"] {
        let mut tampered = old.clone();
        tampered[field] = serde_json::json!("tampered");
        std::fs::write(&record, serde_json::to_vec(&tampered).unwrap()).unwrap();
        assert!(
            !grounded_as(&other, run, &request).await.unwrap(),
            "a record of another {field} is not the refused session's"
        );
        if matches!(at, RefusedAt::NewInput) {
            let refused = other
                .summary_boundary_host()
                .unwrap()
                .stage_summary_boundary(&after, &before, &staged_boundary)
                .await;
            let error = refused
                .err()
                .unwrap_or_else(|| panic!("staged for {field}"));
            assert!(
                error.to_string().contains("cannot take a summary boundary"),
                "{error}"
            );
        }
        assert_eq!(t.mock.requests().len(), sent, "nothing was sent");
        assert!(nothing_staged(), "nothing was staged");
    }
    std::fs::write(&record, &original).unwrap();

    // The same profile with another account is no member switch: the resume judgement refuses it.
    let (same_profile, _) = t.client_as(PROFILE, OTHER_ACCOUNT);
    assert!(!grounded_as(&same_profile, run, &request).await.unwrap());

    // Another profile and another account: the old record is judged as the refused session's own.
    assert!(
        grounded_as(&other, run, &request).await.unwrap(),
        "the old record passes as the refused session's"
    );

    if matches!(at, RefusedAt::NewInput) {
        let host = other.summary_boundary_host().unwrap();
        let staged = host
            .stage_summary_boundary(&after, &before, &staged_boundary)
            .await
            .unwrap();
        assert_eq!(t.mock.requests().len(), sent, "staging sends nothing");
        staged.adopt("b-x", "ckpt-x").unwrap();
        let record = binding_of(&run_dir);
        let new_session = record["session_id"].as_str().unwrap().to_owned();
        assert_ne!(new_session, old_session);
        assert_eq!(record["profile"], OTHER_PROFILE);
        assert_eq!(record["account"], OTHER_ACCOUNT);
        assert_eq!(record["transition"]["method"], "host_summary");
        assert_eq!(record["transition"]["replaced"], old_session);
        assert_eq!(
            record["transition"]["reasons"],
            serde_json::json!(["compaction", "member"])
        );
        assert_eq!(record["transition"]["checkpoint"], "ckpt-x");

        other.send(&other_auth, &after).await.unwrap();
        let wire = t.mock.requests();
        assert_eq!(wire.len(), sent + 1, "the summary reached the mock once");
        let b = &wire[sent];
        assert_eq!(b.message_count, 1, "a new session holding nothing");
        assert!(
            b.last_user_text.contains(CHECKPOINT),
            "{}",
            b.last_user_text
        );
        assert!(b.last_user_text.contains(LATEST), "{}", b.last_user_text);
        assert_eq!(binding_of(&run_dir)["session_id"], new_session);
    }
    t.finish(&[run]).await;
}
