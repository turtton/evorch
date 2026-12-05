//! Observe where the current host refuses boundaries, independently of the raw SDK probes.
use super::{
    HOST_TOOL_DESCRIPTION, MODEL, PNG, PROFILE, Rig, bundle_dir, host_tool_schema, huge_png, mock,
    until_phase,
};
use event_bus::{
    AgentRunPhase, CompactionEvent, EventBus, EventKind, ProviderEvent, RequestPurpose,
};
use providers::provider::claude_agent_sdk::{
    ClaudeAgentSdkClient, OFFLINE_ACCOUNT_ID, SdkSettings, install_host_services, release_run,
    wait_retired,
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
}

impl Ingress {
    async fn start() -> Self {
        let mock = mock::Mock::start().await;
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
                bundle_dir: bundle_dir(),
                upstream_addr: mock.addr,
                upstream_ca: ca,
            },
            Some(bus),
        );
        Self {
            mock,
            _dir: dir,
            ledger,
            events,
            client,
            auth: ProviderAuth::new(OFFLINE_ACCOUNT_ID),
            store,
            store_config,
        }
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
        self.drain()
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

fn user(content: Vec<ContentBlock>) -> Message {
    Message {
        role: Role::User,
        content,
    }
}

fn words(value: &str) -> ContentBlock {
    ContentBlock::Text { text: value.into() }
}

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

/// A queued image (user input that comes with tool results) is not carried yet: it is refused
/// before anything is released, so neither the queued text nor the result reaches the SDK.
pub async fn product_queued_image_refusal() {
    use event_bus::ProviderEvent;
    let mut t = Ingress::start().await;
    let system = text(Role::System, "G1: product host queued image input");
    let opened = t.request(
        "queued-image",
        vec![
            system,
            text(Role::User, r#"go [call-tool:read:{"path":"fixture"}]"#),
        ],
    );
    let reply = t.client.send(&t.auth, &opened).await.unwrap();
    let id = reply
        .message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if name == "read" => Some(id.clone()),
            _ => None,
        })
        .expect("one pending read call");
    let mut queued = opened;
    queued.messages.extend([
        reply.message,
        user(vec![ContentBlock::ToolResult {
            tool_call_id: id,
            content: vec![ToolResultContent::Text {
                text: "result only if the queue is valid".into(),
            }],
            is_error: false,
        }]),
        user(vec![
            words("before image"),
            picture(PNG),
            words("after image"),
        ]),
    ]);
    let error = t.client.send(&t.auth, &queued).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("an image that comes with tool results cannot be delivered yet"),
        "{error}"
    );
    assert_eq!(
        t.mock.requests().len(),
        1,
        "neither queued text nor the result can be released"
    );
    let failed: Vec<_> = t
        .drain()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Provider(ProviderEvent::RequestFailed {
                run_id: Some(run), ..
            }) => Some(run),
            _ => None,
        })
        .collect();
    assert_eq!(failed, ["queued-image"]);
    t.finish(&["queued-image"]).await;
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
    assert_eq!(rig.finish(run).await, AgentRunPhase::Error);
    let (events, lag) = evidence.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let mut checkpoints = Vec::new();
    let mut errors = Vec::new();
    for event in events {
        match event.kind {
            EventKind::Compaction(CompactionEvent::Compacted {
                reason,
                compacted_range_start,
                compacted_range_end,
                summary,
                ..
            }) => checkpoints.push((reason, compacted_range_start, compacted_range_end, summary)),
            EventKind::Provider(ProviderEvent::RequestCompleted {
                purpose: Some(RequestPurpose::Compaction),
                ..
            }) => panic!("unexpected compaction request"),
            EventKind::Provider(ProviderEvent::RequestFailed {
                detail: Some(detail),
                ..
            }) => errors.push(detail),
            _ => {}
        }
    }
    assert_eq!(checkpoints.len(), 1);
    let (reason, start, end, summary) = &checkpoints[0];
    assert_eq!(*reason, event_bus::CompactionReason::Manual);
    assert!(*start < *end);
    eprintln!(
        "Host compact: structural checkpoint [{start},{end}), summary {summary:?}, errors {errors:?}"
    );
    assert!(summary.contains("Mock reply"));
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("a compaction or edit rewrote it"),
        "{errors:?}"
    );
    let wire = rig.mock.requests();
    assert_eq!(
        wire.len(),
        4,
        "no SDK compact or boundary inference reached mock"
    );
    assert!(
        wire.iter()
            .all(|r| !r.last_user_text.contains("HOST-after-requesting-compact"))
    );
    rig.settle().await;
}

pub async fn product_slash_as_user_data() {
    use event_bus::LifecycleEvent;
    let rig = Rig::start().await.with_storage();
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();
    let run = rig.chat("slash-as-data", "HOST opening before ordinary input");
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;

    // This is the ordinary host input API, NOT AgentRuntime::compact.
    rig.runtime.send_message(run, "/compact".into()).unwrap();
    let stopped_at = loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = phases.recv().await.unwrap().kind
            && run_id == run.to_string()
            && matches!(to, AgentRunPhase::Waiting | AgentRunPhase::Error)
        {
            break (to, reason);
        }
    };
    let (events, lag) = evidence.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    assert!(!events.iter().any(|e| matches!(
        e.kind,
        EventKind::Compaction(CompactionEvent::Compacted { .. })
    )));
    let wire = rig.mock.requests();
    assert!(
        wire.len() > 1,
        "the SDK did not execute an internal summary request"
    );
    for request in &wire[1..] {
        assert!(
            request
                .last_user_text
                .contains("CRITICAL: Respond with TEXT ONLY")
        );
    }
    eprintln!(
        "Host plain /compact: host checkpoint=0, SDK Messages after input={}, phase={stopped_at:?}",
        wire.len() - 1
    );
    if stopped_at.0 == AgentRunPhase::Waiting {
        rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
        until_phase(&mut phases, run, AgentRunPhase::Stopped).await;
    }
    rig.settle().await;
}

pub async fn product_role_chain_boundary() {
    use super::boundary::OPUS;
    let rig = Rig::start_configured(|cfg| {
        cfg.providers
            .get_mut(PROFILE)
            .unwrap()
            .models
            .push(config::ModelEntryConfig::enabled(OPUS));
        let mut second = cfg.routing.routes["worker"][0].clone();
        second.model = Some(OPUS.into());
        cfg.routing.routes.insert("opus".into(), vec![second]);
        cfg.agents.worker.base.models = ["worker", "opus"]
            .map(config::ChainEntryConfig::route)
            .to_vec();
    })
    .await
    .with_storage();
    let mut phases = rig.bus.subscribe();
    let mut evidence = rig.bus.subscribe();
    let run = rig
        .runtime
        .delegate_chat(
            "chain-boundary",
            runtime::Role::Worker,
            "CHAIN-first successful sonnet turn".into(),
            runtime::RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    until_phase(&mut phases, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run, "CHAIN-sonnet-transition [http-429]".into())
        .unwrap();
    assert_eq!(rig.finish(run).await, AgentRunPhase::Error);
    let (events, lag) = evidence.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let mut transitions = 0;
    let mut opus_failures = Vec::new();
    for event in events {
        match event.kind {
            EventKind::Provider(ProviderEvent::FallbackTriggered {
                from_provider,
                from_model,
                to_provider,
                to_model,
                ..
            }) if from_provider == PROFILE
                && to_provider == PROFILE
                && from_model.as_deref() == Some(MODEL)
                && to_model == OPUS =>
            {
                transitions += 1
            }
            EventKind::Provider(ProviderEvent::RequestFailed { model, detail, .. })
                if model == OPUS =>
            {
                opus_failures.push(detail)
            }
            _ => {}
        }
    }
    let wire = rig.mock.requests();
    eprintln!(
        "Host chain: fallback events {transitions}; opus failures {opus_failures:?}; wire models {:?}",
        wire.iter().map(|r| &r.model).collect::<Vec<_>>()
    );
    assert_eq!(transitions, 1, "actual same-profile member transition");
    assert_eq!(opus_failures.len(), 1);
    assert!(
        opus_failures[0]
            .as_ref()
            .unwrap()
            .contains("differ from the session's")
    );
    assert_eq!(
        wire.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(),
        [MODEL, MODEL]
    );
    rig.settle().await;
}
