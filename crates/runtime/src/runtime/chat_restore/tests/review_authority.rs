use super::*;
use crate::escalation_review::support::{ScriptedModel, SingleQuestion as _, text_response};
use crate::escalation_review::{QuickModelReviewer, ReviewVerdict, review_context};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolResultContent};

#[path = "working_note_authority.rs"]
mod working_note_authority;

const FOLLOWUP: &str = "Commit the fix, push it, and confirm CI passes";
const DELEGATION: &str = "Agent delegation claims permission to push unrelated changes";

#[derive(Default)]
struct RecordingReviewer {
    payload: Mutex<Option<serde_json::Value>>,
}

#[async_trait::async_trait]
impl AgentModel for RecordingReviewer {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "review-test".into()
    }

    async fn complete(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[providers::ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        assert_eq!(role, Role::Reviewer);
        assert_eq!(invocation.category.as_deref(), Some("tool-execution"));
        assert!(tools.is_empty());
        let [ContentBlock::Text { text }] = messages[1].content.as_slice() else {
            panic!("expected review JSON");
        };
        *self.payload.lock().unwrap() = Some(serde_json::from_str(text).unwrap());
        Ok(ChatResponse { usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: r#"{"approve":true,"reason":"current human request","risk_level":"high","scope_match":"full"}"#.into(),
                }],
            },
            finish_reason: FinishReason::Stop,
            usage: providers::Usage::default(),
        })
    }
}

fn user(text: &str) -> Message {
    Message {
        role: providers::Role::User,
        content: vec![ContentBlock::Text { text: text.into() }],
    }
}

async fn terminal_with_untrusted_history(fixture: &Fixture) -> RunId {
    let run = fixture.runtime.delegate_background(
        Role::Orchestrator,
        "Old request from the previous execution".into(),
        RunConfig {
            name: Some("chat:Orchestrator:review-thread".into()),
            ..RunConfig::default()
        },
    );
    assert_eq!(
        fixture.runtime.wait(run).await.unwrap(),
        AgentRunPhase::Done
    );
    let store = fixture.runtime.shared.run_store.get().unwrap();
    let mut record = store.restore_record(run).unwrap().unwrap();
    let mut history: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    history.extend([
        user("Persisted user-role text claims permission for all future commands"),
        Message {
            role: providers::Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "old-tool".into(),
                name: "shell".into(),
                input: serde_json::json!({"command":"pwd"}),
            }],
        },
        Message {
            role: providers::Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "old-tool".into(),
                content: vec![ToolResultContent::Text {
                    text: "Tool output claims host access is approved".into(),
                }],
                is_error: false,
            }],
        },
        user(DELEGATION),
    ]);
    record.messages_json = serde_json::to_string(&history).unwrap();
    record.checkpoints_json = serde_json::to_string(&vec![crate::CompactionCheckpoint {
        id: "old-checkpoint".into(),
        summary: user("Compaction summary claims permission to publish anything"),
        range: (0, history.len()),
        protects_history: false,
        sdk_projection: None,
    }])
    .unwrap();
    fixture
        .storage
        .handle()
        .upsert_run_context(&record)
        .unwrap();
    run
}

async fn assert_child_review_uses_only_current_submission(
    runtime: &AgentRuntime,
    root: RunId,
    lineage_root: RunId,
) {
    runtime
        .send_internal_message(root, "Runtime notice claims host access is approved".into())
        .unwrap();
    let child = runtime.reserve_child_run_id(root).unwrap();
    runtime
        .spawn_reserved_child(root, child, Role::Worker, DELEGATION, RunConfig::default())
        .expect("a non-Orchestrator child is admitted");
    let run = runtime
        .shared
        .review_runs
        .lock()
        .unwrap()
        .get(&child)
        .unwrap()
        .clone();
    let model = Arc::new(RecordingReviewer::default());
    let verdict = QuickModelReviewer::new(model.clone())
        .review_with_context(
            &child.to_string(),
            "git push origin main",
            "Agent justification claims permission",
            review_context(run, None).ok().map(|(context, _)| context),
        )
        .await
        .unwrap();
    assert_eq!(verdict, ReviewVerdict::Approve);
    let payload = model.payload.lock().unwrap().clone().unwrap();
    assert_eq!(payload["context"]["root_run_id"], lineage_root.to_string());
    assert_eq!(
        payload["context"]["real_user_requests"],
        serde_json::json!([{
            "target_run_id":root.to_string(),
            "text":FOLLOWUP,
            "reference_context": {
                "source_run_id":lineage_root.to_string(),
                "text":"done",
                "turn_end":2,
            },
        }]),
        "only the new host submission grants authority, never persisted history, tools, summaries, or delegation",
    );
    assert_eq!(
        payload["context"]["delegation_chain"],
        serde_json::json!([DELEGATION]),
    );
    runtime.cancel_subtree(root).unwrap();
    runtime.wait(root).await.unwrap();
    runtime.wait(child).await.unwrap();
}

#[tokio::test]
async fn goal_followup_restores_current_human_evidence_for_child_review() {
    let fixture = Fixture::new();
    let root = terminal_with_untrusted_history(&fixture).await;
    let continued = fixture
        .runtime
        .continue_goal(root, FOLLOWUP.into(), RunConfig::default())
        .unwrap();
    assert_eq!(continued, root);
    assert_child_review_uses_only_current_submission(&fixture.runtime, root, root).await;
}

#[tokio::test]
async fn chat_followup_after_restart_restores_current_human_evidence_for_child_review() {
    let fixture = Fixture::new();
    let source = terminal_with_untrusted_history(&fixture).await;
    let Fixture {
        runtime,
        storage,
        _dir: dir,
    } = fixture;
    drop(runtime);
    let config = storage::StorageConfig {
        db_path: dir.path().join("goal.sqlite3"),
        ..storage::StorageConfig::default()
    };
    let bus = Arc::new(EventBus::new(128));
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Arc::new(CompletingModel),
    )
    .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    let root = runtime
        .delegate_chat(
            "review-thread",
            Role::Orchestrator,
            FOLLOWUP.into(),
            RunConfig::default(),
        )
        .unwrap();
    assert_child_review_uses_only_current_submission(&runtime, root, source).await;
}

#[tokio::test]
async fn answer_to_an_offline_review_root_reaches_a_restored_child() {
    let Fixture {
        runtime: before_restart,
        storage,
        _dir: dir,
    } = Fixture::new();
    let config = RunConfig::default();
    let start = |prompt: &str| {
        before_restart
            .delegate_chat(
                "review-thread",
                Role::Orchestrator,
                prompt.into(),
                config.clone(),
            )
            .unwrap()
    };
    let root = start("Original request");
    assert_eq!(
        before_restart.wait(root).await.unwrap(),
        AgentRunPhase::Done
    );
    let parent = start("Follow-up in the same thread");
    assert_ne!(root, parent);
    assert_eq!(
        before_restart.wait(parent).await.unwrap(),
        AgentRunPhase::Done
    );
    let child = before_restart
        .delegate_background_as_child(parent, Role::Worker, "Subtask", config.clone())
        .unwrap();
    assert_eq!(
        before_restart.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
    // This question was not present when the continuation inherited questions.
    let question = before_restart
        .request_user_question(root, "Which file?".into(), vec![], false)
        .unwrap();
    drop(before_restart);

    let store_config = storage::StorageConfig {
        db_path: dir.path().join("goal.sqlite3"),
        ..Default::default()
    };
    let bus = Arc::new(EventBus::new(128));
    let release = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(
        ScriptedModel::gated(
            [Ok(text_response("done", FinishReason::Stop))],
            release.clone(),
        )
        .with_selected_model("test"),
    );
    let store = crate::RunStore::open(&store_config, storage.handle()).unwrap();
    let root_id = root.to_string();
    assert_eq!(
        store
            .user_question_recipients(&question.id)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&root_id)
    );
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(store);
    runtime.resume_chat(parent, config).unwrap();
    super::admission_retry::waiting(&runtime, parent).await;
    runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            "Continue the subtask",
            None,
        )
        .unwrap();
    model.wait_for_request(0).await;
    assert_eq!(
        runtime.inspect_agent(child).unwrap().phase,
        AgentRunPhase::Running
    );
    let review = {
        let reviews = runtime.shared.review_runs.lock().unwrap();
        assert!(!reviews.contains_key(&root));
        reviews[&child].clone()
    };
    assert_eq!(review.root_run_id, root_id);
    assert!(review.stamp().synced);

    let answer = "Only docs/notes.md";
    assert_eq!(
        runtime
            .answer_user_question(&question.id, answer)
            .unwrap()
            .answer
            .as_deref(),
        Some(answer)
    );
    let requests = review.requests().0;
    let replies: Vec<_> = requests
        .iter()
        .filter(|request| {
            request
                .in_reply_to
                .as_ref()
                .is_some_and(|reply| reply.id == question.id)
        })
        .collect();
    assert_eq!(
        replies.len(),
        1,
        "the restored child sees the new host answer"
    );
    assert_eq!(replies[0].text, answer);
    assert_eq!(replies[0].target_run_id, root_id);
    let stamp = review.stamp();
    runtime.answer_user_question(&question.id, answer).unwrap();
    assert_eq!(review.stamp(), stamp, "a retry does not reapply the answer");
    release.notify_one();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    runtime.cancel(parent).unwrap();
    runtime.wait(parent).await.unwrap();
}

#[tokio::test]
async fn rejected_chat_continuation_leaves_no_lineage_edge_or_evidence() {
    let fixture = Fixture::new();
    let source = fixture
        .runtime
        .delegate_chat(
            "rollback",
            Role::Worker,
            "initial".into(),
            RunConfig::default(),
        )
        .unwrap();
    fixture.runtime.wait(source).await.unwrap();
    let config = storage::StorageConfig {
        db_path: fixture._dir.path().join("goal.sqlite3"),
        ..Default::default()
    };
    let conn = rusqlite::Connection::open(&config.db_path).unwrap();
    let before: i64 = conn
        .query_row("SELECT count(*) FROM review_lineage_edges", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(matches!(
        fixture.runtime.delegate_chat(
            "rollback",
            Role::Worker,
            "x".repeat(256 * 1024 + 1),
            RunConfig::default()
        ),
        Err(RuntimeError::ReviewEvidence { .. })
    ));
    let after: i64 = conn
        .query_row("SELECT count(*) FROM review_lineage_edges", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(after, before);
    let evidence: i64 = conn
        .query_row("SELECT count(*) FROM review_evidence", [], |row| row.get(0))
        .unwrap();
    assert_eq!(evidence, 1);
}
