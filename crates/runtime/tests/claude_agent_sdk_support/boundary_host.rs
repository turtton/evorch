//! Observe where the current host refuses boundaries, independently of the raw SDK probes.
use super::{
    HOST_TOOL_DESCRIPTION, MODEL, PNG, PROFILE, Rig, bundle_dir, host_tool_schema, mock,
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
use serde_json::json;
use std::sync::Arc;

fn text(role: Role, text: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

fn user_image() -> Message {
    Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: "before image".into(),
            },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: PNG.into(),
            },
            ContentBlock::Text {
                text: "after image".into(),
            },
        ],
    }
}

pub async fn product_image_refusals() {
    let mock = mock::Mock::start().await;
    let dir = test_socket_dir::SplitDir::new();
    let ca = dir.sockets().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let bus = Arc::new(EventBus::new(64));
    let mut events = bus.subscribe();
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
    let auth = ProviderAuth::new(OFFLINE_ACCOUNT_ID);
    let request = |run_id: &str, messages| ChatRequest {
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
    };
    let system = text(Role::System, "G1: product host image input");
    let fresh = request("fresh-image", vec![system.clone(), user_image()]);
    let err = client.send(&auth, &fresh).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("an image in a user message cannot be delivered"),
        "{err}"
    );
    assert!(
        mock.requests().is_empty(),
        "fresh image sent a partial turn"
    );

    let resident = request(
        "resident-image",
        vec![system.clone(), text(Role::User, "first ordinary turn")],
    );
    let reply = client.send(&auth, &resident).await.unwrap();
    let mut follow = resident;
    follow.messages.extend([reply.message, user_image()]);
    let err = client.send(&auth, &follow).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("an image in a user message cannot be delivered"),
        "{err}"
    );
    assert_eq!(
        mock.requests().len(),
        1,
        "resident image sent a partial turn"
    );

    let opened = request(
        "queued-image",
        vec![
            system,
            text(Role::User, r#"go [call-tool:read:{"path":"fixture"}]"#),
        ],
    );
    let reply = client.send(&auth, &opened).await.unwrap();
    let (id, input) = reply
        .message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } if name == "read" => {
                Some((id.clone(), input))
            }
            _ => None,
        })
        .expect("one pending read call");
    assert_eq!(input, &json!({"path": "fixture"}));
    let mut queued = opened;
    queued.messages.extend([
        reply.message,
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: id,
                content: vec![ToolResultContent::Text {
                    text: "result only if the queue is valid".into(),
                }],
                is_error: false,
            }],
        },
        user_image(),
    ]);
    let err = client.send(&auth, &queued).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("an image in a user message cannot be delivered"),
        "{err}"
    );
    assert_eq!(
        mock.requests().len(),
        2,
        "neither queued text nor the result can be released"
    );
    let (events, lag) = events.drain_pending_snapshot_counting_lag();
    assert_eq!(lag, 0);
    let failed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Provider(ProviderEvent::RequestFailed {
                run_id: Some(run),
                detail,
                ..
            }) => Some((run.as_str(), detail)),
            _ => None,
        })
        .collect();
    assert_eq!(
        failed.iter().map(|(run, _)| *run).collect::<Vec<_>>(),
        ["fresh-image", "resident-image", "queued-image"]
    );
    eprintln!(
        "Host provider: {failed:?}; wire increments fresh=0, resident image=0, result + queue image=0"
    );
    for run in ["fresh-image", "resident-image", "queued-image"] {
        release_run(run);
    }
    wait_retired().await;
    ledger.reap_all_children().await.unwrap();
    let stats = ledger.child_stats();
    assert_eq!(stats.unconfirmed, 0);
    assert_eq!(stats.reaped, stats.registered);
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
