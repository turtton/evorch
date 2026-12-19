use super::*;
use crate::{AgentContext, Role, RunConfig};
use providers::{Message, Role as MessageRole};
use serde_json::json;

fn call(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
    }
}

#[tokio::test]
async fn target_completion_while_parked_does_not_observe_or_rewind_its_generation() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("parked-wait.db", false).await;
    let (cancel, cancel_rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    let parent = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(parent).unwrap().publication();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call("wait", "wait", json!({"run_id":child.to_string()}))],
    });
    let before = state.context.messages.clone();
    runtime.request_quiesce();
    let parked = state.quiesce_tools_waiting();
    tokio::pin!(parked);
    assert!(futures_util::poll!(&mut parked).is_pending());
    let intent = runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|i| i.run_id == parent)
        .unwrap();
    assert_eq!(
        intent.checkpoint.unwrap().boundary,
        crate::checkpoint::CheckpointBoundary::ToolsWaiting
    );
    assert!(intent.tool_intent.is_empty());
    let bundle = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_bundle(parent)
        .unwrap()
        .unwrap();
    let descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&bundle.record.config_json).unwrap();
    crate::restore::validate_recovery_waits(&bundle.record, &descriptor.recovery_waits).unwrap();
    runtime.cancel(child).unwrap();
    let _ = runtime.wait(child).await;
    let notice = runtime
        .run_output(parent, child)
        .unwrap()
        .completion_notice
        .unwrap();
    assert!(!notice.observed());
    let generation = notice.generation;
    assert!(futures_util::poll!(&mut parked).is_pending());
    assert_eq!(
        runtime
            .run_output(parent, child)
            .unwrap()
            .completion_notice
            .unwrap()
            .generation,
        generation
    );
    assert!(!notice.observed());
    assert_eq!(
        serde_json::from_str::<Vec<Message>>(&bundle.record.messages_json).unwrap(),
        before
    );
    cancel.send_replace(crate::RunInterrupt::Stop);
    parked.await;
}

#[tokio::test]
async fn bounded_wait_keeps_the_live_preview_but_protects_the_saved_result_and_artifact() {
    let (release, child_gate) = tokio::sync::oneshot::channel();
    let (dir, storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_with_child(
            "bounded-wait.db",
            false,
            Some((child_gate, "safe child response".into())),
        )
        .await;
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    let parent = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(parent).unwrap().publication();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        runtime.wait(child).await,
        Ok(event_bus::AgentRunPhase::Done)
    );
    let first = ["AK", "IA", &"A".repeat(16)].concat();
    let second = ["gh", "o_", &"b".repeat(36)].concat();
    let padding = " finding".repeat(600);
    runtime.seed_terminal_output_for_test(child, format!("before {first}{second}{padding}"));
    let call_id = "bounded-wait";
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call(
            call_id,
            "wait",
            json!({"run_ids":[child.to_string()]}),
        )],
    });
    state.recovery_waits = state.pending_waits().unwrap();
    let bus = runtime.event_bus();
    let mut live = bus.subscribe();
    let mut writer = recorder::storage_bridge::OwnedStorageBridge::spawn(
        bus,
        storage,
        |handle| recorder::storage_bridge::StorageBridge::new(handle, "bounded-wait"),
        std::time::Duration::from_secs(1),
    )
    .unwrap();
    assert!(state.resume_recovery_waits().await);
    let parent = parent.to_string();
    let completion = |event: &event_bus::Event| match &event.kind {
        event_bus::EventKind::Tool(event_bus::ToolEvent::ToolCompleted {
            tool_name,
            call_id: id,
            run_id,
            output,
            is_error: false,
            ..
        }) if tool_name == "wait"
            && id == call_id
            && run_id.as_deref() == Some(parent.as_str()) =>
        {
            output.clone()
        }
        _ => None,
    };
    let live = live
        .drain_pending_snapshot()
        .iter()
        .find_map(completion)
        .expect("live wait completion");
    let live_json: serde_json::Value = serde_json::from_str(&live).expect("live wait JSON");
    let preview = live_json["runs"][0]["output"]
        .as_str()
        .expect("live preview");
    let (prefix, reference) = preview
        .split_once("\n[Output artifact: ")
        .expect("artifact suffix");
    let path = reference
        .strip_suffix("; read the remaining content there]")
        .expect("artifact path");
    let artifact = std::fs::read_to_string(path).expect("shared artifact");
    std::fs::remove_file(path).expect("remove test artifact");
    let legacy = format!("before [REDACTED:aws-access-key-id]{second}{padding}");
    let available = 4096 - (preview.len() - prefix.len());
    assert!(
        prefix == &legacy[..available],
        "live preview differs from one-pass redaction"
    );
    let safe = format!("before [REDACTED:aws-access-key-id][REDACTED:github-token]{padding}");
    assert!(artifact == safe, "shared artifact was not fully redacted");

    let parts = state
        .context
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == call_id => Some(content),
            _ => None,
        })
        .expect("wait result in history");
    let [
        providers::ToolResultContent::Text { text: body },
        providers::ToolResultContent::Text { text: notice },
    ] = parts.as_slice()
    else {
        panic!("expected exactly one body and one notice");
    };
    assert_eq!(notice, tools::result::REDACTION_NOTICE);
    let mut agent: serde_json::Value = serde_json::from_str(body).expect("agent wait JSON");
    assert!(
        agent["runs"][0]["output"].as_str().is_some_and(
            |output| output == format!("{}\n[Output artifact: {reference}", &safe[..available])
        ),
        "agent preview is not the fully redacted text with the same artifact"
    );
    agent["runs"][0]["output"] = json!(preview);
    let expected_live = serde_json::to_vec(&agent).expect("expected live JSON bytes");
    assert!(
        live.as_bytes() == expected_live,
        "live wait bytes differ outside the preview"
    );

    writer.flush().expect("flush wait completion");
    let db = storage::Database::open(&storage::StorageConfig {
        db_path: dir.path().join("bounded-wait.db"),
        ..Default::default()
    })
    .unwrap();
    let rows = db.events_all_ordered().unwrap();
    let saved = rows.iter().find_map(|row| completion(&row.event));
    assert!(
        saved.as_deref() == Some(body.as_str()),
        "saved wait differs from agent preview"
    );
}

struct UnobservedShell;
#[async_trait::async_trait]
impl tools::Tool for UnobservedShell {
    fn name(&self) -> &str {
        "shell"
    }
    fn schema(&self) -> serde_json::Value {
        json!({"type":"object"})
    }
    fn permissions(&self) -> tools::Permissions {
        tools::Permissions::read_only()
    }
    fn has_unobserved_shell_jobs(&self, _: &str) -> bool {
        true
    }
    async fn execute(&self, _: serde_json::Value) -> Result<tools::ToolResult, tools::ToolError> {
        panic!("safety proof must not execute a shell")
    }
}

#[tokio::test]
async fn unobserved_shell_job_prevents_tools_waiting_persistence() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("unobserved-wait.db", false).await;
    let child = runtime
        .delegate_background_as_child(
            state.task.run_id,
            Role::Worker,
            "child",
            RunConfig::default(),
        )
        .unwrap();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call("wait", "wait", json!({"run_id":child.to_string()}))],
    });
    state.recovery_waits = state.pending_waits().unwrap();
    let mut executor = tools::ToolExecutor::new(state.shared.bus.clone());
    executor
        .register(std::sync::Arc::new(UnobservedShell))
        .unwrap();
    state.shared.executor = std::sync::Arc::new(executor);
    assert!(matches!(
        crate::restore::persist_tools_waiting(&state),
        Err(crate::restore::SnapshotError::UnrecordedShellEffects)
    ));
    assert!(
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(state.task.run_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn tools_waiting_cache_prefix_and_batch_order_survive_persist_load_and_resume() {
    let fixture = ["gh", "o_", &"b".repeat(36)].concat();
    let (release, child_gate) = tokio::sync::oneshot::channel();
    let (_dir, storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_with_child(
            "tools-waiting.db",
            false,
            Some((child_gate, "safe child response".into())),
        )
        .await;
    super::super::project_rule_tests::seed(&mut state, _dir.path());
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    let parent = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(parent).unwrap().publication();
    let provider_prefix = state.context.messages.clone();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![
            call("read", "read", json!({"path":"file"})),
            call(
                "wait-all",
                "wait",
                json!({"run_ids":[child.to_string()],"mode":"all","timeout_ms":1234}),
            ),
            call("wait-legacy", "wait", json!({"run_id":child.to_string()})),
            call("wait-own", "wait", json!({"mode":"all"})),
        ],
    });
    state
        .context
        .push_tool_result("read", tools::ToolResult::success("already done"));
    let prefix = state.context.messages.clone();
    assert!(matches!(
        crate::restore::persist_checkpoint(&state).unwrap(),
        crate::checkpoint::SnapshotReference::None {
            reason: crate::checkpoint::SnapshotNoneReason::Skipped
        }
    ));
    state.recovery_waits = state.pending_waits().unwrap();
    assert_eq!(state.recovery_waits.len(), 3);
    let own = state
        .recovery_waits
        .iter()
        .find(|wait| wait.tool_call_id == "wait-own")
        .unwrap();
    assert_eq!(own.targets, vec![child]);
    assert!(matches!(
        own.continuation.payload.as_ref().unwrap().kind,
        WaitKind::Events
    ));
    assert_eq!(own.mode, DurableWaitMode::Any);
    crate::restore::persist_tools_waiting(&state).unwrap();
    let store = runtime.shared.run_store.get().unwrap();
    let bundle = store.restore_bundle(parent).unwrap().unwrap();
    let descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&bundle.record.config_json).unwrap();
    assert!(descriptor.interrupted_tool_calls.is_empty());
    crate::restore::validate_recovery_waits(&bundle.record, &descriptor.recovery_waits).unwrap();
    let restored =
        crate::restore::RestoredState::from_recovery_bundle(&bundle, &descriptor.recovery_waits)
            .unwrap();
    assert_eq!(
        restored.project_rule_injections,
        state.project_rule_injections
    );
    assert!(!restored.project_rule_injections.is_empty());
    // Independent serialized input-prefix assertion: do not only trust a cache
    // counter or compare continuation structs.
    assert_eq!(
        serde_json::to_value(&restored.messages).unwrap(),
        serde_json::to_value(&prefix).unwrap(),
    );
    state.context = AgentContext::from_restored(
        parent,
        Role::Orchestrator,
        restored.messages,
        restored.checkpoints,
        restored.responses_replay,
        restored.snapshot_revision,
    );
    state.recovery_waits = restored.recovery_waits;
    release.send(()).unwrap();
    assert_eq!(
        runtime.wait(child).await.unwrap(),
        event_bus::AgentRunPhase::Done
    );
    // A legacy child output, not an unredacted request or reply from the test provider.
    runtime.seed_terminal_output_for_test(child, format!("child finding\n{fixture}"));
    let endpoints_before: Vec<_> = runtime.list_agents().iter().map(|run| run.run_id).collect();
    let mut events = state.shared.bus.subscribe();
    assert!(state.resume_recovery_waits().await);
    // The resumed waits record their original call IDs on fresh Waiting events.
    let recorded_calls: Vec<_> = events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                waiting: Some(event_bus::WaitingCause::WaitTool { call_id, .. }),
                ..
            }) => call_id,
            _ => None,
        })
        .collect();
    assert_eq!(recorded_calls, ["wait-all", "wait-legacy", "wait-own"]);
    assert!(state.recovery_waits.is_empty());
    assert_eq!(&state.context.messages[..prefix.len()], prefix);
    let parts = state.context.messages[prefix.len()..]
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "wait-all" => Some(content),
            _ => None,
        })
        .unwrap();
    assert_eq!(parts.len(), 2);
    let [
        providers::ToolResultContent::Text { text: body },
        providers::ToolResultContent::Text { text: notice },
    ] = parts.as_slice()
    else {
        panic!("expected restored wait body and notice")
    };
    assert!(!body.contains(&fixture));
    assert!(body.contains("child finding\\n[REDACTED:github-token]"));
    assert_eq!(notice, tools::result::REDACTION_NOTICE);
    let ids: Vec<_> = state
        .context
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| {
            if let ContentBlock::ToolResult { tool_call_id, .. } = b {
                Some(tool_call_id.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(ids, ["read", "wait-all", "wait-legacy", "wait-own"]);
    assert_eq!(
        runtime
            .list_agents()
            .iter()
            .map(|run| run.run_id)
            .collect::<Vec<_>>(),
        endpoints_before
    );
    assert!(state.resume_recovery_waits().await);
    assert_eq!(state.context.messages.len(), prefix.len() + 3);
    let request = |messages: &[Message]| providers::ChatRequest {
        sdk_boundary: None,
        model: "mock-model".into(),
        messages: messages.to_vec(),
        tools: vec![
            providers::ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: "wait".into(),
                description: "observe existing runs".into(),
                input_schema: json!({"type":"object"}),
            },
            providers::ToolSpec {
                description_overridden: false,
                codex_nullable_closed_v1: false,
                name: "read".into(),
                description: "read only".into(),
                input_schema: json!({"type":"object"}),
            },
        ],
        temperature: Some(0.2),
        max_tokens: Some(300),
        reasoning_effort: None,
        service_tier: None,
        output_schema: None,
        tool_choice: None,
        observation: None,
        responses_replay: None,
        access_program: None,
    };
    crate::recovery_cache_test_support::assert_wait_cache(
        &request(&provider_prefix),
        &request(&state.context.messages),
        &["read", "wait-all", "wait-legacy", "wait-own"],
    )
    .await;
    drop(storage);
}

#[tokio::test]
async fn wait_followed_by_unstarted_external_call_is_fail_closed() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("unsafe-wait.db", false).await;
    let child = runtime
        .delegate_background_as_child(
            state.task.run_id,
            Role::Worker,
            "child",
            RunConfig::default(),
        )
        .unwrap();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![
            call("wait", "wait", json!({"run_id":child.to_string()})),
            call("external", "shell", json!({"command":"touch external"})),
        ],
    });
    assert!(state.pending_waits().is_err());
    assert!(crate::restore::persist_tools_waiting(&state).is_err());
    assert!(
        runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(state.task.run_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn delegate_projection_uses_original_call_order_and_existing_child_ids() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("delegate-wait.db", false).await;
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    let parent = state.task.run_id;
    let mut children = Vec::new();
    for id in ["call-a", "call-b"] {
        let child = runtime
            .delegate_background_as_child(parent, Role::Worker, id, RunConfig::default())
            .unwrap();
        children.push(crate::quiesce::DelegateWaitCall {
            tool_call_id: id.into(),
            child,
        });
    }
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: children
            .iter()
            .map(|c| {
                call(
                    &c.tool_call_id,
                    "delegate",
                    json!({"target":{"role":"worker"},"prompt":c.tool_call_id}),
                )
            })
            .collect(),
    });
    state.delegate_wait_calls = children.clone();
    state.recovery_waits = state.pending_waits().unwrap();
    assert_eq!(state.recovery_waits.len(), 2);
    let mut mismatched = state.recovery_waits.clone();
    if let WaitKind::Delegates { calls } =
        &mut mismatched[0].continuation.payload.as_mut().unwrap().kind
    {
        calls.swap(0, 1);
    }
    assert!(
        crate::restore::waiting::validate_wait_messages(
            parent,
            &state.context.messages,
            &mismatched,
        )
        .is_err()
    );
    let count = runtime.list_agents().len();
    for child in &children {
        runtime.cancel(child.child).unwrap();
        let _ = runtime.wait(child.child).await;
    }
    assert!(state.resume_recovery_waits().await);
    let ids: Vec<_> = state
        .context
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| {
            if let ContentBlock::ToolResult { tool_call_id, .. } = b {
                Some(tool_call_id.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(ids, ["call-a", "call-b"]);
    assert_eq!(runtime.list_agents().len(), count);
}

#[tokio::test]
async fn live_recovery_reply_is_retired_once_without_consuming_queued_messages() {
    reply_continuation(false).await;
}

#[tokio::test]
async fn expired_recovery_reply_is_retired_once_without_consuming_queued_reply() {
    reply_continuation(true).await;
}

async fn reply_continuation(expired: bool) {
    use event_bus::AgentMessageKind;
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("reply-continuation.db", false)
            .await;
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    let parent = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(parent).unwrap().publication();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let message = runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, "request", None)
        .unwrap();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call(
            "reply",
            "wait_reply",
            json!({"message_id":message,"timeout_ms":1000}),
        )],
    });
    // Retirement ignores both elapsed and future deadlines; neither may consume messages.
    state.recovery_waits = vec![legacy_reply_wait(
        parent,
        child,
        "reply",
        &message,
        if expired { 1 } else { u64::MAX },
        state
            .context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
            .count()
            - 1,
    )];
    let saved_waits = state.recovery_waits.clone();
    crate::restore::persist_tools_waiting(&state).unwrap();
    let bundle = runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_bundle(parent)
        .unwrap()
        .unwrap();
    let restored =
        crate::restore::RestoredState::from_recovery_bundle(&bundle, &saved_waits).unwrap();
    assert_eq!(restored.recovery_waits, saved_waits);
    state.recovery_waits = restored.recovery_waits;
    let unrelated = runtime
        .send_agent_message(child, parent, AgentMessageKind::Send, "keep queued", None)
        .unwrap();
    let reply = runtime
        .send_agent_message(
            child,
            parent,
            AgentMessageKind::Reply,
            "reply body",
            Some(message.clone()),
        )
        .unwrap();
    let prefix = state.context.messages.clone();
    assert!(state.resume_recovery_waits().await);
    assert_eq!(&state.context.messages[..prefix.len()], prefix);
    let ContentBlock::ToolResult {
        tool_call_id,
        content,
        is_error,
    } = &state.context.messages.last().unwrap().content[0]
    else {
        panic!("reply result")
    };
    assert_eq!(tool_call_id, "reply");
    assert!(*is_error);
    let providers::ToolResultContent::Text { text } = &content[0] else {
        panic!("reply text")
    };
    assert!(text.contains(crate::meta::RETIRED_REPLY_WAIT));
    assert_eq!(
        runtime.sent_message_recipient(parent, &message).unwrap(),
        child
    );
    assert_eq!(
        runtime
            .take_inbox(parent)
            .unwrap()
            .iter()
            .map(|m| &m.message_id)
            .collect::<Vec<_>>(),
        vec![&unrelated, &reply]
    );
    assert!(state.resume_recovery_waits().await);
    assert_eq!(state.context.messages.len(), prefix.len() + 1);

    let expired = runtime
        .send_agent_message(parent, child, AgentMessageKind::Send, "new request", None)
        .unwrap();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call(
            "expired",
            "wait_reply",
            json!({"message_id":expired,"timeout_ms":1000}),
        )],
    });
    state.recovery_waits = vec![legacy_reply_wait(
        parent,
        child,
        "expired",
        &expired,
        1,
        state
            .context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
            .count()
            - 1,
    )];
    let before_timeout = state.context.messages.len();
    assert!(state.resume_recovery_waits().await);
    assert!(matches!(&state.context.messages.last().unwrap().content[0],
        ContentBlock::ToolResult {tool_call_id,is_error:true,..} if tool_call_id=="expired"));
    assert!(state.resume_recovery_waits().await);
    assert_eq!(state.context.messages.len(), before_timeout + 1);
}

#[tokio::test]
async fn unstarted_reply_wait_is_temporary_and_does_not_invent_a_deadline() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("unstarted-reply.db", false).await;
    let run = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(run).unwrap().publication();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call(
            "reply-not-started",
            "wait_reply",
            json!({"message_id":"not-started"}),
        )],
    });
    let before = state.context.messages.clone();
    let attempt = runtime.begin_restart_quiesce().unwrap();
    state.quiesce_tools_waiting().await;
    assert_eq!(
        runtime.restart_blockers()[0].kind,
        crate::quiesce::RestartBlockerKind::UnfinishedToolBatch
    );
    assert!(state.recovery_waits.is_empty());
    assert_eq!(state.context.messages, before);
    assert!(!matches!(
        runtime.quiesce_state(),
        crate::quiesce::QuiesceState::Failed { .. }
    ));
    assert!(futures_util::poll!(Box::pin(runtime.wait_quiesced()).as_mut()).is_pending());
    runtime.cancel_restart_quiesce(&attempt).unwrap();
    assert!(runtime.restart_blockers().is_empty());
    runtime.cancel(run).unwrap();
}

fn legacy_reply_wait(
    parent: crate::RunId,
    child: crate::RunId,
    call: &str,
    message: &str,
    deadline: u64,
    position: usize,
) -> DurableWait {
    DurableWait {
        requester: parent,
        targets: vec![child],
        mode: DurableWaitMode::Any,
        tool_call_id: call.into(),
        completions: vec![],
        questions: vec![],
        answers: vec![],
        continuation: WaitContinuation {
            tool_name: "wait_reply".into(),
            legacy_result: false,
            consume_mailbox: true,
            payload: Some(WaitPayload {
                position,
                input: json!({"message_id":message,"timeout_ms":1000}),
                kind: WaitKind::Reply {
                    message_id: message.into(),
                    deadline_unix_ms: deadline,
                    delivered_answer_ids: vec![],
                },
            }),
        },
    }
}

// Given: a `wait` the model answered with every optional property null, and a live child
// When: the unfinished batch is captured
// Then: the saved payload holds the received arguments exactly, the batch validates, the wait
// is the own-event wait over the child, and a payload rewritten to the omitted form is refused
#[tokio::test]
async fn an_all_null_wait_is_captured_with_the_received_arguments() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("null-wait.db", false).await;
    let parent = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(parent).unwrap().publication();
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, "child", RunConfig::default())
        .unwrap();
    let raw = json!({"run_id": null, "run_ids": null, "mode": null});
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call("null-wait", "wait", raw.clone())],
    });
    let waits = state.pending_waits().unwrap();
    assert_eq!(waits.len(), 1);
    let payload = waits[0].continuation.payload.as_ref().unwrap();
    assert_eq!(payload.input, raw);
    assert!(matches!(payload.kind, WaitKind::Events));
    assert_eq!(waits[0].targets, vec![child]);
    assert_eq!(waits[0].mode, DurableWaitMode::Any);
    let mut rewritten = waits.clone();
    rewritten[0].continuation.payload.as_mut().unwrap().input = json!({});
    assert!(
        crate::restore::waiting::validate_wait_messages(
            parent,
            &state.context.messages,
            &rewritten
        )
        .is_err()
    );
}

fn durable_wait(kind: Option<WaitKind>) -> DurableWait {
    DurableWait {
        requester: crate::RunId::new(1),
        targets: vec![crate::RunId::new(2)],
        mode: DurableWaitMode::Any,
        tool_call_id: "call".into(),
        completions: Vec::new(),
        questions: Vec::new(),
        answers: Vec::new(),
        continuation: WaitContinuation {
            tool_name: "wait".into(),
            legacy_result: false,
            consume_mailbox: false,
            payload: kind.map(|kind| WaitPayload {
                position: 0,
                input: json!({}),
                kind,
            }),
        },
    }
}

// Given: every kind of sealed wait a restarted run can hold (and none), alone and beside a wait
//        of every other kind
// When: it is asked whether the end of the waits is summarized
// Then: only waits of the `wait` tool (on runs or on events) and a foreground `delegate` wave
//       are, so a reply wait, a wait with no payload and no wait at all keep the refusal
#[test]
fn only_a_wait_and_a_delegate_wave_are_summarized_at_a_restart() {
    let kinds = [
        Some(WaitKind::Runs),
        Some(WaitKind::Events),
        Some(WaitKind::Delegates {
            calls: vec![crate::quiesce::DelegateWaitCall {
                tool_call_id: "d".into(),
                child: crate::RunId::new(3),
            }],
        }),
        Some(WaitKind::Reply {
            message_id: "m".into(),
            deadline_unix_ms: 1,
            delivered_answer_ids: Vec::new(),
        }),
        None,
    ];
    let summarized = |kind: &Option<WaitKind>| {
        matches!(
            kind,
            Some(WaitKind::Runs | WaitKind::Events | WaitKind::Delegates { .. })
        )
    };
    assert!(!summarizes_restart(&[]));
    for first in &kinds {
        assert_eq!(
            summarizes_restart(&[durable_wait(first.clone())]),
            summarized(first),
            "{first:?}"
        );
        for second in &kinds {
            assert_eq!(
                summarizes_restart(&[durable_wait(first.clone()), durable_wait(second.clone())]),
                summarized(first) && summarized(second),
                "{first:?} then {second:?}"
            );
        }
    }
}

// Given: a run restarted idle whose saved SDK record could be summarized (an unreadable copy,
//        a finished tool batch) or out of a sealed tool wait, and a boundary of its own that
//        stopped the SDK session and was not committed
// When: the restart's summary is asked for
// Then: it is not made: no summary is prepared or committed, the run ends with the stopped
//       boundary's reason and its history is as it was, because the boundary is completed as
//       itself
#[tokio::test]
async fn a_restart_summary_never_completes_a_stopped_boundary() {
    use crate::agent_loop::sdk_recovery_gate_tests::{Proves, fixture, held};
    use crate::compaction::sdk_stopped::RECORD;
    use providers::sdk_boundary::{BoundaryFact, RestartFact};

    let cold = || BoundaryFact::Cold(RestartFact::default());
    let sealed = || BoundaryFact::Seal {
        calls: vec!["call-1".into()],
    };
    for (what, facts) in [
        ("an unreadable copy", vec![cold()]),
        ("a sealed wait", vec![cold(), sealed()]),
    ] {
        let model = Proves::new(Ok(None));
        let (_dir, _storage, runtime, mut state) = fixture(&model).await;
        for fact in facts {
            state.sdk_boundary.declare(fact);
        }
        RECORD.with(|record| *record.borrow_mut() = Some(Box::new(|_| Ok(Some(held())))));
        let (raw, before) = (state.context.messages.clone(), state.compaction.clone());

        let continued = if what == "a sealed wait" {
            state.summarize_sealed_restart().await
        } else {
            state.summarize_unreadable_restore().await
        };
        RECORD.with(|record| *record.borrow_mut() = None);
        assert!(!continued, "{what}");
        assert_eq!(state.phase(), event_bus::AgentRunPhase::Error, "{what}");
        assert!(model.prepared().is_empty(), "{what}: nothing was prepared");
        assert!(state.context.checkpoints().is_empty(), "{what}");
        assert_eq!(state.context.messages, raw, "{what}");
        assert_eq!(state.compaction, before, "{what}");
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

/// A model whose restart summary waits for a resident place that is never granted. Like the real
/// wait it ends only by the quiesce's request for an acknowledgement (here a withdrawal) or when
/// the wait is dropped, and it remembers that it was dropped.
struct NeverGranted {
    entered: tokio::sync::Notify,
    dropped: std::sync::atomic::AtomicBool,
    prepared: std::sync::atomic::AtomicUsize,
}

struct DropMark<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for DropMark<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl crate::AgentModel for NeverGranted {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "sdk/model".into()
    }

    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        unreachable!("a restart summary asks no model")
    }

    async fn sdk_summary_destination(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::ToolSpec],
    ) -> Result<bool, crate::RuntimeError> {
        Ok(true)
    }

    async fn wait_for_restart_place(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::ToolSpec],
        call: &crate::MainCall,
    ) -> Result<Option<crate::RestartPlace>, crate::RuntimeError> {
        let _mark = DropMark(&self.dropped);
        self.entered.notify_one();
        call.resident_yield
            .as_ref()
            .expect("a restart summary may leave its wait for a quiesce")
            .requested()
            .await;
        Err(crate::RuntimeError::ResidentWithdrawn)
    }

    async fn prepare_sdk_boundary(
        &self,
        _: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<crate::PreparedSdkBoundary>, crate::SdkBoundaryRefusal> {
        self.prepared
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(crate::SdkBoundaryRefusal("nothing is prepared".into()))
    }
}

// Given: the restart summary of a sealed wait (5a) that waits for a resident place that is never
//        granted, and a quiesce that failed before the run could acknowledge
// When: a clean stop retires the run, in the same poll as the failure (the run cannot
//       acknowledge in between), with no clock advanced
// Then: the wait ends with no acknowledgement and no error: the summary says the run is not to
//       go on, the run is marked as retired by the clean stop and is not in a terminal phase, the
//       wait was dropped (its entry and place go with it), and nothing was prepared, committed
//       or changed. (The same with a real run in a table: see the E2E test of the clean stop
//       that retires a waiting restart summary.)
#[tokio::test(start_paused = true)]
#[cfg_attr(not(target_os = "linux"), ignore = "a clean stop needs Linux")]
async fn a_clean_stop_that_retires_a_waiting_restart_summary_ends_the_wait_without_an_acknowledgement()
 {
    use crate::compaction::sdk_stopped::RECORD;
    use providers::sdk_boundary::{BoundaryFact, RestartFact};
    use std::sync::atomic::Ordering;

    let model = std::sync::Arc::new(NeverGranted {
        entered: tokio::sync::Notify::new(),
        dropped: std::sync::atomic::AtomicBool::new(false),
        prepared: std::sync::atomic::AtomicUsize::new(0),
    });
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("restart-place-retire.db", false)
            .await;
    state.shared.model = model.clone();
    state
        .sdk_boundary
        .declare(BoundaryFact::Cold(RestartFact::default()));
    state.sdk_boundary.declare(BoundaryFact::Seal {
        calls: vec!["call-1".into()],
    });
    RECORD.with(|record| *record.borrow_mut() = Some(Box::new(|_| Ok(None))));
    let (raw, phase) = (state.context.messages.clone(), state.phase());

    let stopper = async {
        model.entered.notified().await;
        let attempt = runtime.begin_restart_quiesce().unwrap();
        runtime
            .fail_restart_attempt(&attempt, "the quiesce failed")
            .unwrap();
        let stop = runtime.begin_clean_stop().unwrap();
        runtime.retire_clean_stop(&stop).unwrap();
    };
    let (continued, ()) = tokio::join!(state.summarize_sealed_restart(), stopper);
    RECORD.with(|record| *record.borrow_mut() = None);

    assert!(!continued);
    assert!(state.clean_retired);
    assert_eq!(state.phase(), phase, "the run did not end");
    assert!(model.dropped.load(Ordering::SeqCst), "the wait was dropped");
    assert_eq!(model.prepared.load(Ordering::SeqCst), 0);
    assert!(state.restart_place.is_none());
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
}
