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
#[cfg_attr(
    not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
    ignore = "a clean stop needs Linux or aarch64-darwin"
)]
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

/// A model that answers the finding of a restored run's saved SDK record with `finding` and
/// records what it was asked: each question's `recovery` flag and fact kinds, and how often the
/// summary destination was asked and a session was prepared (a preparation is always refused).
struct Finds {
    finding: Result<Option<providers::sdk_boundary::Finding>, String>,
    questions: std::sync::Mutex<Vec<(bool, Vec<providers::sdk_boundary::BoundaryFactKind>)>>,
    destinations: std::sync::atomic::AtomicUsize,
    places: std::sync::atomic::AtomicUsize,
    prepared: std::sync::atomic::AtomicUsize,
    /// The checkpoint each preparation was asked to start from.
    checkpoints: std::sync::Mutex<Vec<Vec<ContentBlock>>>,
}

impl Finds {
    fn new(
        finding: Result<Option<providers::sdk_boundary::Finding>, String>,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            finding,
            questions: std::sync::Mutex::default(),
            destinations: std::sync::atomic::AtomicUsize::new(0),
            places: std::sync::atomic::AtomicUsize::new(0),
            prepared: std::sync::atomic::AtomicUsize::new(0),
            checkpoints: std::sync::Mutex::default(),
        })
    }

    fn checkpoints(&self) -> Vec<Vec<ContentBlock>> {
        self.checkpoints.lock().unwrap().clone()
    }

    fn places(&self) -> usize {
        self.places.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn questions(&self) -> Vec<(bool, Vec<providers::sdk_boundary::BoundaryFactKind>)> {
        self.questions.lock().unwrap().clone()
    }

    fn destinations(&self) -> usize {
        self.destinations.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn prepared(&self) -> usize {
        self.prepared.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl crate::AgentModel for Finds {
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
        self.destinations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(true)
    }

    async fn wait_for_restart_place(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::ToolSpec],
        _: &crate::MainCall,
    ) -> Result<Option<crate::RestartPlace>, crate::RuntimeError> {
        self.places
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(None)
    }

    async fn restart_summary_finding(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<providers::sdk_boundary::Finding>, crate::SdkBoundaryRefusal> {
        self.questions
            .lock()
            .unwrap()
            .push((request.recovery, request.boundary.kinds()));
        self.finding.clone().map_err(crate::SdkBoundaryRefusal)
    }

    async fn prepare_sdk_boundary(
        &self,
        request: crate::SdkBoundaryRequest<'_>,
    ) -> Result<Option<crate::PreparedSdkBoundary>, crate::SdkBoundaryRefusal> {
        self.prepared
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let checkpoint = request.after.iter().find(|message| {
            matches!(message.content.first(), Some(ContentBlock::Text { text })
                if text.starts_with("[COMPACTION CHECKPOINT "))
        });
        if let Some(checkpoint) = checkpoint {
            self.checkpoints
                .lock()
                .unwrap()
                .push(checkpoint.content.clone());
        }
        Err(crate::SdkBoundaryRefusal("nothing is prepared".into()))
    }
}

/// A restored run with no restart, seal, mark or evidence declared, asked by `model`.
async fn restored_with_nothing_declared(
    model: &std::sync::Arc<Finds>,
) -> (tempfile::TempDir, crate::AgentRuntime, LoopState) {
    use crate::agent_loop::sdk_recovery_gate_tests::{Proves, fixture};
    let (dir, _storage, runtime, mut state) = fixture(&Proves::new(Ok(None))).await;
    state.shared.model = model.clone();
    state.resumed = true;
    assert!(state.sdk_boundary.is_empty());
    (dir, runtime, state)
}

/// [`restored_with_nothing_declared`] with its store kept open, so that a summary reaches the
/// preparation.
async fn restored_with_its_store(
    model: &std::sync::Arc<Finds>,
) -> (
    tempfile::TempDir,
    storage::Storage,
    crate::AgentRuntime,
    LoopState,
) {
    use crate::agent_loop::sdk_recovery_gate_tests::{Proves, fixture};
    let (dir, storage, runtime, mut state) = fixture(&Proves::new(Ok(None))).await;
    state.shared.model = model.clone();
    state.resumed = true;
    (dir, storage, runtime, state)
}

// Given: a restored run that nothing was declared for, and a provider that finds nothing to
//        replace (the record resumes, or is refused for another reason)
// When: the restart's summary step runs
// Then: the run goes on to its own request: the provider was asked once, read-only (`recovery`),
//       with the unactivated fact alone; the summary destination was not asked, nothing was
//       prepared and the history is as it was
#[tokio::test]
async fn a_restored_run_whose_record_has_no_catalog_finding_goes_on_to_its_own_request() {
    use providers::sdk_boundary::BoundaryFactKind;
    let model = Finds::new(Ok(None));
    let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
    let (raw, phase) = (state.context.messages.clone(), state.phase());

    assert!(state.summarize_unreadable_restore().await);

    assert_eq!(
        model.questions(),
        [(true, vec![BoundaryFactKind::Unactivated])]
    );
    assert_eq!((model.destinations(), model.prepared()), (0, 0));
    assert!(state.context.checkpoints().is_empty());
    assert_eq!(state.context.messages, raw);
    assert_eq!(state.phase(), phase);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: the same run, and a provider whose question fails (the pinned member is unusable)
// When: the restart's summary step runs
// Then: the failure is not the run's: it goes on to its own request with nothing asked beyond the
//       read-only question and no error
#[tokio::test]
async fn a_failed_question_leaves_the_restored_run_to_its_own_request() {
    let model = Finds::new(Err("the pinned member is unavailable".into()));
    let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
    let phase = state.phase();

    assert!(state.summarize_unreadable_restore().await);

    assert_eq!(model.questions().len(), 1);
    assert_eq!((model.destinations(), model.prepared()), (0, 0));
    assert_eq!(state.phase(), phase);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a restored run whose own boundary stopped the SDK session and was not committed
// When: the restart's summary step runs
// Then: nothing is asked and the run goes on to the request, which completes that boundary
#[tokio::test]
async fn a_stopped_boundary_is_not_asked_about_a_catalog_summary() {
    use crate::compaction::sdk_stopped::RECORD;
    let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CatalogChanged)));
    let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
    RECORD.with(|record| {
        *record.borrow_mut() = Some(Box::new(|_| {
            Ok(Some(crate::agent_loop::sdk_recovery_gate_tests::held()))
        }));
    });
    let phase = state.phase();

    let continued = state.summarize_unreadable_restore().await;
    RECORD.with(|record| *record.borrow_mut() = None);

    assert!(continued);
    assert!(model.questions().is_empty());
    assert_eq!((model.destinations(), model.prepared()), (0, 0));
    assert_eq!(state.phase(), phase);
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a run that was not restored, and a restored run whose restored catalog evidence is
//        declared (or any other fact)
// When: the restart's summary step runs
// Then: nothing is asked: an unrestored run has no saved session, and a declared fact is judged
//       by the request that carries it
#[tokio::test]
async fn only_a_restored_run_with_nothing_declared_is_asked() {
    use providers::sdk_boundary::{BoundaryFact, RestartFact, RestoredFact};
    let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CatalogChanged)));
    let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
    state.resumed = false;
    assert!(state.summarize_unreadable_restore().await);
    state.resumed = true;
    state
        .sdk_boundary
        .declare(BoundaryFact::Restored(RestoredFact::default()));
    assert!(state.summarize_unreadable_restore().await);
    state.sdk_boundary.declare(BoundaryFact::Compaction {
        checkpoint: "ckpt-1".into(),
    });
    assert!(state.summarize_unreadable_restore().await);
    state.sdk_boundary.declare(BoundaryFact::Seal {
        calls: vec!["call-1".into()],
    });
    state
        .sdk_boundary
        .declare(BoundaryFact::Cold(RestartFact::default()));
    // A cold restart with its seal and a compaction is none of the restore's cases either.
    assert!(state.summarize_unreadable_restore().await);
    assert!(model.questions().is_empty());
    assert_eq!((model.destinations(), model.prepared()), (0, 0));
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a restored run that nothing was declared for, and a provider that finds the catalog to
//        be the one difference, but cannot prepare the session
// When: the restart's summary step runs
// Then: the summary is attempted on the ordinary restart path (the destination is asked and the
//       finding asked again without `recovery`), and its refusal ends the run with the reason
//       and the kind of summary, its history unchanged
#[tokio::test]
async fn a_catalog_finding_takes_the_restart_summary_path() {
    use providers::sdk_boundary::BoundaryFactKind;
    let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CatalogChanged)));
    let (_dir, _runtime, mut state) = restored_with_nothing_declared(&model).await;
    let raw = state.context.messages.clone();

    assert!(!state.summarize_unreadable_restore().await);

    let unactivated = vec![BoundaryFactKind::Unactivated];
    assert_eq!(
        model.questions(),
        [(true, unactivated.clone()), (false, unactivated)]
    );
    assert_eq!(model.destinations(), 1);
    assert_eq!(state.phase(), event_bus::AgentRunPhase::Error);
    assert_eq!(state.context.messages, raw);
    assert!(state.context.checkpoints().is_empty());
    let Some((_, event_bus::LifecycleEvent::AgentRunStateChanged { reason, .. })) =
        &state.pending_terminal
    else {
        panic!("the run ends with its reason");
    };
    let reason = reason.clone().unwrap_or_default();
    assert!(
        reason.contains("replaces its session started with another tool catalog was refused"),
        "{reason}"
    );
}

// Given: a restored run with its non-human allowance unused or used, restored by its user or not,
//        with no restart, a cold restart or one a refused summary of this core kept
// When: the restart's summary step runs, with a provider that finds something to replace
// Then: only a used allowance with neither its user nor a restart activation refuses it: no
//       place is asked for, nothing is prepared, the history and the allowance are as they were
//       and the run ends with the reason; every other row goes on to the preparation
#[tokio::test]
async fn a_used_allowance_refuses_only_a_summary_with_no_user_and_no_activation() {
    use providers::sdk_boundary::{BoundaryFact, RestartFact};
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Restart {
        None,
        Cold,
        Held,
        /// A parent's send of a batch nothing proves unreturned.
        Unproven,
    }
    for used in [false, true] {
        for user_origin in [false, true] {
            for restart in [
                Restart::None,
                Restart::Cold,
                Restart::Held,
                Restart::Unproven,
            ] {
                let case = format!("used {used}, user {user_origin}, {restart:?}");
                let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CatalogChanged)));
                // The store stays open here, so that a summary that goes on reaches the
                // preparation.
                let proves = crate::agent_loop::sdk_recovery_gate_tests::Proves::new(Ok(None));
                let (_dir, _storage, _runtime, mut state) =
                    crate::agent_loop::sdk_recovery_gate_tests::fixture(&proves).await;
                state.shared.model = model.clone();
                state.resumed = true;
                state.sdk_unattended_boundary = used;
                state.sdk_user_origin = user_origin;
                let cold = BoundaryFact::Cold(RestartFact::default());
                match restart {
                    Restart::None => {}
                    Restart::Cold => state.sdk_boundary.declare(cold),
                    Restart::Held => state.sdk_boundary.declare_held(vec![cold]),
                    Restart::Unproven => state.unactivated_batch = Some(unproven_batch()),
                }
                let activated = matches!(restart, Restart::Cold | Restart::Held);
                assert_eq!(state.sdk_boundary.has_restart(), activated);
                let raw = state.context.messages.clone();

                assert!(
                    !state.summarize_unreadable_restore().await,
                    "{case}: the summary is refused, one way or the other"
                );

                let refused = used && !user_origin && !activated;
                let attempted = usize::from(!refused);
                assert_eq!(
                    (model.places(), model.prepared()),
                    (attempted, attempted),
                    "{case}"
                );
                assert_eq!(state.sdk_unattended_boundary, used, "{case}");
                assert_eq!(state.context.messages, raw, "{case}");
                assert!(state.context.checkpoints().is_empty(), "{case}");
                let Some((_, event_bus::LifecycleEvent::AgentRunStateChanged { reason, .. })) =
                    &state.pending_terminal
                else {
                    panic!("{case}: the run ends with its reason");
                };
                let reason = reason.clone().unwrap_or_default();
                let spent = crate::sdk_entry::unattended_refusal(
                    &state.task.run_id.to_string(),
                    crate::sdk_entry::UnattendedEntry::Loop { child: false },
                );
                assert_eq!(reason.contains(&spent), refused, "{case}: {reason}");
            }
        }
    }
}

// Given: the facts that are only staged with a summary: an unactivated restore and a finished
//        run's continuation
// When: they are declared
// Then: neither counts as a restart activation
#[test]
fn an_unactivated_or_finished_fact_is_no_restart_activation() {
    use providers::sdk_boundary::{BoundaryFact, FinishedFact, FinishedPhase, RestartFact};
    let mut pending = crate::sdk_boundary::PendingBoundary::default();
    pending.declare(BoundaryFact::Unactivated {
        restart: RestartFact::default(),
        evidence: None,
    });
    pending.declare(BoundaryFact::Finished(FinishedFact {
        phase: FinishedPhase::Error,
        last_request_unknown: true,
        redo: None,
    }));
    assert!(!pending.has_restart());
}

// Given: a restart summary refused because the old session's stop is not confirmed, and one
//        refused because a record could not be read, for a root conversation and for a child
// When: the guidance appended to the run's ending reason is chosen
// Then: a root whose stop can be confirmed is told to press Continue, with its limits (once, for
//       this refusal, only inside this core); a root whose record cannot be read is not told it can
//       confirm; a child is told to continue from its parent in both cases; any other refusal gets
//       none
#[test]
fn the_stop_refusal_guidance_differs_for_root_and_child() {
    use providers::provider::claude_agent_sdk::{STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG};
    let unconfirmed = format!("provider stop {STOP_UNCONFIRMED_TAG} not_recorded]");
    let unreadable = format!("provider stop {STOP_UNREADABLE_TAG} not_recorded]");

    let root_unconfirmed = stop_refusal_guidance(&unconfirmed, true);
    assert!(
        root_unconfirmed.contains("press Continue"),
        "{root_unconfirmed}"
    );
    assert!(
        root_unconfirmed.contains("used once, for this refusal")
            && root_unconfirmed.contains("valid only inside this core"),
        "{root_unconfirmed}"
    );
    assert_eq!(stop_refusal_guidance(&unreadable, true), "");

    for error in [&unconfirmed, &unreadable] {
        let child = stop_refusal_guidance(error, false);
        assert!(child.contains("from its parent"), "{child}");
        assert!(!child.contains("press Continue"), "{child}");
    }

    for root in [true, false] {
        assert_eq!(stop_refusal_guidance("another refusal", root), "");
    }
}

/// Saves the unfinished batch at the `ToolsWaiting` safe point and restores it into `state` as a
/// restarted process loads it. Returns the saved history.
fn save_and_restore(runtime: &crate::AgentRuntime, state: &mut LoopState) -> Vec<Message> {
    let parent = state.task.run_id;
    crate::restore::persist_tools_waiting(state).unwrap();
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
    let restored =
        crate::restore::RestoredState::from_recovery_bundle(&bundle, &descriptor.recovery_waits)
            .unwrap();
    state.context = AgentContext::from_restored(
        parent,
        Role::Orchestrator,
        restored.messages.clone(),
        restored.checkpoints,
        restored.responses_replay,
        restored.snapshot_revision,
    );
    state.recovery_waits = restored.recovery_waits;
    restored.messages
}

/// `(call id, is_error, text)` of every result in `messages`, in order.
fn results_of(messages: &[Message]) -> Vec<(&str, bool, String)> {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => Some((
                tool_call_id.as_str(),
                *is_error,
                content
                    .iter()
                    .filter_map(|part| match part {
                        providers::ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
            )),
            _ => None,
        })
        .collect()
}

/// Whether `event` says that the `wait` named `id` parked.
fn parks(event: &event_bus::Event, id: &str) -> bool {
    matches!(
        &event.kind,
        event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            waiting: Some(event_bus::WaitingCause::WaitTool { call_id: Some(call), .. }),
            ..
        }) if call == id
    )
}

/// Resumes the restored waits, failing at once if `refused` parks: its target is held, so a
/// parked wait would never end.
async fn resume_without_parking(state: &mut LoopState, refused: &str) -> bool {
    let mut events = state.shared.bus.subscribe();
    let resumed = state.resume_recovery_waits();
    tokio::pin!(resumed);
    let done = loop {
        tokio::select! {
            biased;
            event = events.recv() => {
                assert!(!parks(&event.unwrap(), refused), "a refused wait parked");
            }
            done = &mut resumed => break done,
        }
    };
    assert!(
        !events
            .drain_pending_snapshot()
            .iter()
            .any(|event| parks(event, refused)),
        "a refused wait parked"
    );
    done
}

fn running(status: event_bus::AgentRunPhase) -> bool {
    !matches!(
        status,
        event_bus::AgentRunPhase::Done
            | event_bus::AgentRunPhase::Error
            | event_bus::AgentRunPhase::Stopped
    )
}

#[tokio::test]
async fn a_restored_wait_behind_a_delegate_wave_is_refused_after_a_failed_report() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("refused-mixed.db", false).await;
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    state.channels.cancel_rx = cancel_rx;
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    let parent = state.task.run_id;
    state.task.publication = runtime.execution_snapshot(parent).unwrap().publication();
    let spawn = |name: &str| {
        runtime
            .delegate_background_as_child(parent, Role::Worker, name, RunConfig::default())
            .unwrap()
    };
    let (first, second) = (spawn("first"), spawn("second"));
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![
            call("report-big", "lane_report", json!({})),
            call(
                "fg",
                "delegate",
                json!({"target":{"role":"worker"},"prompt":"first"}),
            ),
            call("wait-later", "wait", json!({"run_id":second.to_string()})),
        ],
    });
    state
        .context
        .push_tool_result("report-big", tools::ToolResult::error("too large"));
    state.delegate_wait_calls = vec![crate::quiesce::DelegateWaitCall {
        tool_call_id: "fg".into(),
        child: first,
    }];
    state.recovery_waits = state.pending_waits().unwrap();
    assert_eq!(state.recovery_waits.len(), 2);
    let prefix = save_and_restore(&runtime, &mut state);
    let endpoints = runtime.list_agents().len();
    runtime.cancel(first).unwrap();
    let _ = runtime.wait(first).await;

    assert!(resume_without_parking(&mut state, "wait-later").await);

    assert_eq!(&state.context.messages[..prefix.len()], prefix);
    let after = results_of(&state.context.messages[prefix.len()..]);
    let [("fg", _, _), ("wait-later", true, refusal)] = after.as_slice() else {
        panic!("expected the wave's result and the refusal: {after:?}");
    };
    assert!(
        refusal.contains("lane_report call report-big failed earlier in this tool batch"),
        "{refusal}"
    );
    assert_eq!(
        results_of(&state.context.messages)
            .iter()
            .filter(|(id, ..)| *id == "report-big")
            .count(),
        1
    );
    assert!(running(runtime.inspect_agent(second).unwrap().phase));
    assert_eq!(runtime.list_agents().len(), endpoints);
    assert!(state.recovery_waits.is_empty());
}

#[tokio::test]
async fn a_wait_an_earlier_build_parked_after_a_failed_send_is_closed_on_restore() {
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_in("refused-parked.db", false).await;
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
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![
            call("msg", "send_message", json!({"run_id":child.to_string()})),
            call("wait-started", "wait", json!({"run_id":child.to_string()})),
        ],
    });
    state
        .context
        .push_tool_result("msg", tools::ToolResult::error("no message"));
    let question = runtime
        .request_user_question(child, "Which option?".into(), vec![], true)
        .unwrap();
    state.reported_questions.insert(question.id.clone());
    state.recovery_waits = state.pending_waits().unwrap();
    let prefix = save_and_restore(&runtime, &mut state);
    state.reported_questions.remove(&question.id);

    assert!(resume_without_parking(&mut state, "wait-started").await);

    assert_eq!(&state.context.messages[..prefix.len()], prefix);
    let after = results_of(&state.context.messages[prefix.len()..]);
    let [("wait-started", true, refusal)] = after.as_slice() else {
        panic!("expected only the refusal: {after:?}");
    };
    assert!(
        refusal.contains("send_message call msg failed earlier in this tool batch"),
        "{refusal}"
    );
    assert!(state.reported_questions.contains(&question.id));
    assert!(state.interrupted().is_none());
    assert!(running(runtime.inspect_agent(child).unwrap().phase));
    assert!(state.recovery_waits.is_empty());
}

#[tokio::test]
async fn a_restored_wait_after_a_successful_report_resumes() {
    let (release, child_gate) = tokio::sync::oneshot::channel();
    let (_dir, _storage, runtime, mut state) =
        crate::agent_loop::continuity_tests::stored_fixture_with_child(
            "resumed-after-report.db",
            false,
            Some((child_gate, "child response".into())),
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
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![
            call("report-ok", "lane_report", json!({})),
            call("wait-ok", "wait", json!({"run_id":child.to_string()})),
        ],
    });
    state
        .context
        .push_tool_result("report-ok", tools::ToolResult::success("saved"));
    state.recovery_waits = state.pending_waits().unwrap();
    let prefix = save_and_restore(&runtime, &mut state);
    let mut events = state.shared.bus.subscribe();
    {
        let resumed = state.resume_recovery_waits();
        tokio::pin!(resumed);
        loop {
            tokio::select! {
                _ = &mut resumed => panic!("the wait returned while its child was held"),
                event = events.recv() => if parks(&event.unwrap(), "wait-ok") {
                    break;
                },
            }
        }
        release.send(()).unwrap();
        assert!(resumed.await);
    }
    let after = results_of(&state.context.messages[prefix.len()..]);
    let [("wait-ok", false, _)] = after.as_slice() else {
        panic!("expected the wait's result: {after:?}");
    };
}

fn applied_batch() -> providers::sdk_boundary::BoundaryFact {
    providers::sdk_boundary::BoundaryFact::CompletedBatch {
        calls: vec!["call-1".into()],
        stopped_at: providers::sdk_boundary::StopPoint::ToolsApplied,
    }
}

fn unproven_batch() -> providers::sdk_boundary::BoundaryFact {
    providers::sdk_boundary::BoundaryFact::CompletedBatch {
        calls: vec!["call-1".into()],
        stopped_at: providers::sdk_boundary::StopPoint::Unknown,
    }
}

/// Runs the restart's summary step while the run's own boundary stopped its SDK session and was
/// not committed.
async fn summarize_beside_a_stopped_boundary(state: &mut LoopState) -> bool {
    use crate::compaction::sdk_stopped::RECORD;
    RECORD.with(|record| {
        *record.borrow_mut() = Some(Box::new(|_| {
            Ok(Some(crate::agent_loop::sdk_recovery_gate_tests::held()))
        }));
    });
    let continued = state.summarize_unreadable_restore().await;
    RECORD.with(|record| *record.borrow_mut() = None);
    continued
}

// Given: a restored run carrying the finished batch its user's wake proved unreturned, and a
//        provider that finds the batch to be what the session cannot resume with
// When: the restart's summary step runs
// Then: the batch is asked about once and summarized on the ordinary restart path, with no
//       question about the catalog alone
#[tokio::test]
async fn an_unreturned_batch_is_asked_about_and_summarized() {
    use providers::sdk_boundary::BoundaryFactKind::{CompletedBatch, Unactivated};
    for batch in [applied_batch(), unproven_batch()] {
        let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CatalogChanged)));
        let (_dir, _runtime, mut state) = restored_with_nothing_declared(&model).await;
        state.unactivated_batch = Some(batch);

        assert!(!state.summarize_unreadable_restore().await);

        let facts = vec![Unactivated, CompletedBatch];
        assert_eq!(model.questions(), [(true, facts.clone()), (false, facts)]);
        assert_eq!(model.destinations(), 1);
        assert_eq!(state.phase(), event_bus::AgentRunPhase::Error);
    }
}

/// Makes `state`'s history end in the applied batch `call-1` and the parent's next message.
fn ends_in_a_batch_and_a_message(state: &mut LoopState) {
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![call("call-1", "read", json!({}))],
    });
    state
        .context
        .push_tool_result("call-1", tools::ToolResult::success("done"));
    state.context.push_user("the parent's message");
}

fn notices(checkpoint: &[ContentBlock]) -> usize {
    checkpoint
        .iter()
        .filter(|block| {
            matches!(block, ContentBlock::Text { text }
                if text == crate::compaction::sdk_projection::BATCH_RETURN_NOTICE)
        })
        .count()
}

fn unactivated() -> providers::sdk_boundary::BoundaryFact {
    providers::sdk_boundary::BoundaryFact::Unactivated {
        restart: Default::default(),
        evidence: None,
    }
}

// Given: a restored run whose history ends in a batch with its results, summarized by its
//        parent's send with nothing proven, with the summary's preparation refused
// When: the restart's summary is made, then a compaction of the run's own
// Then: the checkpoint is its body, the notice once, then the carried input; the refusal leaves
//       the notice's flag off and the saved mark standing; the later compaction carries no notice
#[tokio::test]
async fn only_the_unproven_summary_of_its_attempt_carries_the_notice() {
    let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CompletedBatch)));
    let (_dir, _storage, runtime, mut state) = restored_with_its_store(&model).await;
    ends_in_a_batch_and_a_message(&mut state);
    state.sdk_batch_return_unknown = Some(vec!["call-1".into()]);

    let refused =
        crate::compaction::compact_restart_found(&mut state, vec![unactivated(), unproven_batch()])
            .await;

    assert!(
        matches!(
            refused,
            Err(crate::compaction::CompactionError::PrepareFailed(_))
        ),
        "{refused:?}"
    );
    let checkpoints = model.checkpoints();
    let [checkpoint] = checkpoints.as_slice() else {
        panic!("one preparation: {checkpoints:?}");
    };
    assert_eq!(notices(checkpoint), 1, "{checkpoint:?}");
    assert!(
        matches!(checkpoint.as_slice(), [
            ContentBlock::Text { text: body },
            ContentBlock::Text { text: notice },
            ContentBlock::Text { text: carried },
        ] if body.starts_with("[COMPACTION CHECKPOINT ")
            && notice == crate::compaction::sdk_projection::BATCH_RETURN_NOTICE
            && carried == "the parent's message"),
        "{checkpoint:?}"
    );
    assert!(!state.compaction.batch_return_unknown);
    assert_eq!(
        state.sdk_batch_return_unknown,
        Some(vec!["call-1".to_owned()])
    );

    state.compaction.compacted_this_boundary = false;
    state.compaction.retry_after_turn = 0;
    let own = crate::compaction::compact_now(&mut state, event_bus::CompactionReason::Manual).await;
    assert!(own.is_err(), "{own:?}");
    let checkpoints = model.checkpoints();
    let [_, second] = checkpoints.as_slice() else {
        panic!("a second preparation: {own:?} {checkpoints:?}");
    };
    assert_eq!(notices(second), 0, "{second:?}");
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: the same history, and a batch proven unreturned
// When: the restart's summary is made
// Then: its checkpoint carries no notice
#[tokio::test]
async fn a_proven_batch_summary_carries_no_notice() {
    let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CompletedBatch)));
    let (_dir, _storage, runtime, mut state) = restored_with_its_store(&model).await;
    ends_in_a_batch_and_a_message(&mut state);

    let refused =
        crate::compaction::compact_restart_found(&mut state, vec![unactivated(), applied_batch()])
            .await;

    assert!(refused.is_err(), "{refused:?}");
    let checkpoints = model.checkpoints();
    let [checkpoint] = checkpoints.as_slice() else {
        panic!("one preparation: {checkpoints:?}");
    };
    assert_eq!(notices(checkpoint), 0, "{checkpoint:?}");
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a run a restart activated at `BeforeModelRequest` whose history ends in a batch, with
//        no mark, a mark of that batch or of another, and one a parent's send restored without
//        proof
// When: what it carries into its first request is declared
// Then: the activation names its batch unless the mark is that very batch; the parent's send
//       names it unproven and marks it
#[tokio::test]
async fn a_marked_batch_is_no_activations_and_the_parents_unproven_send_marks_it() {
    use providers::sdk_boundary::BoundaryFactKind::{Cold, CompletedBatch};
    for (mark, names_the_batch) in [
        (None, true),
        (Some("call-1"), false),
        (Some("call-9"), true),
    ] {
        let model = Finds::new(Ok(None));
        let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
        ends_in_a_batch_and_a_message(&mut state);
        state.sdk_batch_return_unknown = mark.map(|call| vec![call.to_owned()]);
        let run = state.task.run_id;
        let incarnation = runtime.run_incarnation(run).unwrap();
        let activation = crate::sdk_boundary::Activation {
            origin: crate::sdk_boundary::RestartOrigin::Cold,
            old_build: None,
            new_build: None,
            stopped_at: None,
        };
        runtime.shared.sdk_restarts.lock().unwrap().note(
            [(
                run,
                incarnation,
                Some(crate::checkpoint::CheckpointBoundary::BeforeModelRequest),
            )],
            &activation,
        );

        state.declare_restored_sdk_boundary(None);

        let expected = if names_the_batch {
            vec![Cold, CompletedBatch]
        } else {
            vec![Cold]
        };
        assert_eq!(state.sdk_boundary.kinds(), expected, "{mark:?}");
        assert_eq!(
            state.sdk_boundary.lone_restart().is_some(),
            !names_the_batch
        );
        runtime.cancel(state.caller_run_id()).unwrap();
    }

    let model = Finds::new(Ok(None));
    let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
    ends_in_a_batch_and_a_message(&mut state);
    state.sdk_wake = crate::sdk_entry::Wake::ParentSend;
    state.sdk_safe_stop = Some(providers::sdk_boundary::StopPoint::Unknown);

    state.declare_restored_sdk_boundary(None);

    assert_eq!(state.unactivated_batch, Some(unproven_batch()));
    assert_eq!(
        state.sdk_batch_return_unknown,
        Some(vec!["call-1".to_owned()])
    );
    runtime.cancel(state.caller_run_id()).unwrap();
}

// Given: a run with a session record whose history ends in a batch, restored without and with
//        the proof that the batch was applied
// When: what it carries is saved, read back and later declared for a restart activation
// Then: without the proof the mark is saved and the activation names the restart alone; with it
//       there is no mark and the activation names the batch
#[tokio::test]
async fn a_saved_unproven_mark_keeps_a_later_activation_from_naming_the_batch() {
    use providers::sdk_boundary::BoundaryFactKind::{Cold, CompletedBatch};
    crate::sdk_test_support::host_services();
    for proven in [false, true] {
        let model = Finds::new(Ok(None));
        let (_dir, _storage, runtime, mut state) = restored_with_its_store(&model).await;
        ends_in_a_batch_and_a_message(&mut state);
        let run = state.task.run_id;
        crate::sdk_test_support::record_session(run);
        let mark = (!proven).then(|| vec!["call-1".to_owned()]);

        state.declare_restored_sdk_boundary(Some(proven));

        assert_eq!(state.sdk_batch_return_unknown, mark, "{proven}");
        crate::restore::persist_checkpoint(&state).unwrap();
        let record = runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        let descriptor: crate::restore::RunRestoreDescriptor =
            serde_json::from_str(&record.config_json).unwrap();
        assert_eq!(descriptor.sdk_batch_return_unknown, mark, "{proven}");

        state.sdk_batch_return_unknown = descriptor.sdk_batch_return_unknown;
        let incarnation = runtime.run_incarnation(run).unwrap();
        runtime.shared.sdk_restarts.lock().unwrap().note(
            [(
                run,
                incarnation,
                Some(crate::checkpoint::CheckpointBoundary::BeforeModelRequest),
            )],
            &crate::sdk_boundary::Activation {
                origin: crate::sdk_boundary::RestartOrigin::Cold,
                old_build: None,
                new_build: None,
                stopped_at: None,
            },
        );
        state.declare_restored_sdk_boundary(Some(false));

        let expected = if proven {
            vec![Cold, CompletedBatch]
        } else {
            vec![Cold]
        };
        assert_eq!(state.sdk_boundary.kinds(), expected, "{proven}");
        assert_eq!(state.sdk_boundary.lone_restart().is_some(), !proven);
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: the same run, and a provider that finds nothing for the batch, or whose question fails
// When: the restart's summary step runs
// Then: the run goes on to the catalog's question and then to its own request, with nothing
//       prepared
#[tokio::test]
async fn a_batch_with_no_finding_leaves_the_run_to_the_catalog_question() {
    use providers::sdk_boundary::BoundaryFactKind::{CompletedBatch, Unactivated};
    for finding in [
        Ok(None),
        Err("the pinned member is unavailable".to_string()),
    ] {
        let model = Finds::new(finding);
        let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
        state.unactivated_batch = Some(applied_batch());

        assert!(state.summarize_unreadable_restore().await);

        assert_eq!(
            model.questions(),
            [
                (true, vec![Unactivated, CompletedBatch]),
                (true, vec![Unactivated])
            ]
        );
        assert_eq!((model.destinations(), model.prepared()), (0, 0));
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a restored run with a finished batch to summarize, or with the batch a refused summary
//        of this core kept, whose own boundary stopped the SDK session and was not committed
// When: the restart's summary step runs
// Then: nothing is asked: the stopped boundary is completed by the request first
#[tokio::test]
async fn a_stopped_boundary_comes_before_the_batch_summary() {
    for held in [false, true] {
        let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CatalogChanged)));
        let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
        state.sdk_wake = crate::sdk_entry::Wake::Human;
        if held {
            state.sdk_boundary.declare_held(vec![applied_batch()]);
        } else {
            state.unactivated_batch = Some(applied_batch());
        }

        assert!(summarize_beside_a_stopped_boundary(&mut state).await);

        assert!(model.questions().is_empty(), "held: {held}");
        assert_eq!((model.destinations(), model.prepared()), (0, 0));
        assert_eq!(state.sdk_boundary.held_batch_only(), held);
        runtime.cancel(state.caller_run_id()).unwrap();
    }
}

// Given: a restored run carrying the batch a refused summary of this core kept
// When: the restart's summary step runs for its user's wake, its parent's send and anyone else's
// Then: the user's wake and the parent's send retry the summary once, with no read-only question,
//       and the batch is no longer held; anyone else's leaves it held and asks nothing
#[tokio::test]
async fn only_the_user_or_the_parent_retries_a_held_batch_summary() {
    use crate::sdk_entry::Wake;
    use providers::sdk_boundary::BoundaryFactKind::{CompletedBatch, Unactivated};
    for wake in [Wake::Human, Wake::ParentSend, Wake::Other] {
        let model = Finds::new(Ok(Some(providers::sdk_boundary::Finding::CatalogChanged)));
        let (_dir, runtime, mut state) = restored_with_nothing_declared(&model).await;
        state.sdk_wake = wake;
        state.sdk_boundary.declare_held(vec![applied_batch()]);

        let continued = state.summarize_unreadable_restore().await;

        if wake != Wake::Other {
            assert!(!continued, "the refused preparation ends the run");
            assert_eq!(
                model.questions(),
                [(false, vec![Unactivated, CompletedBatch])]
            );
            assert_eq!(model.destinations(), 1);
            assert!(!state.sdk_boundary.held_batch_only());
        } else {
            assert!(continued);
            assert!(model.questions().is_empty());
            assert_eq!((model.destinations(), model.prepared()), (0, 0));
            assert!(state.sdk_boundary.held_batch_only());
            runtime.cancel(state.caller_run_id()).unwrap();
        }
    }
}
