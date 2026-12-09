use super::*;
use crate::escalation_review::support::{
    ScriptedModel, SingleQuestion as _, text_response, tool_response,
};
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
    const THREAD: &str = "review-thread";
    const REPORTER: &str = "Report back to the original run";
    const SUBTASK: &str = "Check the notes in the continuation";
    let delegate = |id, prompt| {
        Ok(tool_response(
            id,
            "delegate",
            serde_json::json!({"target": {"role": "worker"}, "prompt": prompt, "background": true}),
        ))
    };
    let done = || Ok(text_response("done", FinishReason::Stop));
    let model = Arc::new(
        ScriptedModel::new([
            delegate("reporter", REPORTER),
            done(),
            delegate("subtask", SUBTASK),
            done(),
            Ok(tool_response(
                "clarify",
                "ask_user",
                serde_json::json!({
                    "title": "Project notes",
                    "questions": [{
                        "heading": "File",
                        "body": "Which file should I update?",
                        "blocking": false
                    }]
                }),
            )),
            done(),
        ])
        .with_selected_model("test"),
    );
    let report_done = Arc::new(tokio::sync::Notify::new());
    let subtask_done = Arc::new(tokio::sync::Notify::new());
    model.add_keyed(REPORTER, [done()]).await;
    model.gate_key(REPORTER, report_done.clone()).await;
    model.add_keyed(SUBTASK, [done()]).await;
    model.gate_key(SUBTASK, subtask_done.clone()).await;
    let Fixture {
        runtime: before_restart,
        storage,
        _dir: dir,
    } = Fixture::with_model(model);
    let config = RunConfig::default();
    let start = |prompt: &str, interactive| {
        before_restart
            .delegate_chat(
                THREAD,
                Role::Orchestrator,
                prompt.into(),
                RunConfig {
                    interactive,
                    keep_alive: interactive,
                    ..config.clone()
                },
            )
            .unwrap()
    };
    let only_child = |parent| {
        let children: Vec<_> = before_restart
            .list_agents()
            .into_iter()
            .filter(|run| run.parent_run_id == Some(parent))
            .map(|run| run.run_id)
            .collect();
        let [child] = children.as_slice() else {
            panic!("expected one delegated child of {parent}: {children:?}");
        };
        *child
    };
    let root = start("Original request", false);
    assert_eq!(
        before_restart.wait(root).await.unwrap(),
        AgentRunPhase::Done
    );
    let reporter = only_child(root);
    let parent = start("Follow-up in the same thread", true);
    assert_ne!(root, parent);
    super::admission_retry::waiting(&before_restart, parent).await;
    let child = only_child(parent);

    // A late child report restores its original parent. The restored parent
    // asks after the continuation has already done its question inheritance.
    before_restart
        .send_agent_message(
            reporter,
            root,
            event_bus::AgentMessageKind::Send,
            "The notes need a file name",
            None,
        )
        .unwrap();
    assert_eq!(
        before_restart.wait(root).await.unwrap(),
        AgentRunPhase::Done
    );
    let questions = before_restart.user_answers(root).unwrap();
    let [question] = questions.as_slice() else {
        panic!("expected the restored parent to ask one question: {questions:?}");
    };
    assert!(question.is_pending());
    assert_eq!(question.run_id, root.to_string());
    report_done.notify_one();
    assert_eq!(
        before_restart.wait(reporter).await.unwrap(),
        AgentRunPhase::Done
    );
    before_restart
        .stop(parent, crate::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(
        before_restart.wait(parent).await.unwrap(),
        AgentRunPhase::Stopped
    );
    subtask_done.notify_one();
    assert_eq!(
        before_restart.wait(child).await.unwrap(),
        AgentRunPhase::Done
    );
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
    assert_eq!(runtime.latest_chat_run(THREAD).unwrap(), Some(parent));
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
