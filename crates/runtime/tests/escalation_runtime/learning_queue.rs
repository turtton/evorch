use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec, Usage};
use runtime::{AgentInvocationContext, AgentModel, ModelPreference, Role, RunStore, RuntimeError};
use serde_json::json;
use std::sync::{Arc, Mutex};
use storage::{Database, Storage, StorageConfig};

#[derive(Default)]
struct QueueModel(Mutex<Vec<(Role, Option<ModelPreference>, usize)>>);

#[async_trait::async_trait]
impl AgentModel for QueueModel {
    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.0
            .lock()
            .unwrap()
            .push((role, invocation.model_preference.clone(), tools.len()));
        if invocation.category.as_deref() == Some("lesson")
            && !messages.iter().flat_map(|message| &message.content).any(|block| {
                matches!(block, ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == "inspect-source")
            })
        {
            return Ok(ChatResponse { usage_reported: true,
                message: Message {
                    role: providers::Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "inspect-source".into(),
                        name: "inspect_learning_source".into(),
                        input: json!({}),
                    }],
                },
                usage: Usage::default(),
                finish_reason: FinishReason::ToolUse,
            });
        }
        if invocation.category.as_deref() == Some("lesson") {
            let inspected = messages
                .iter()
                .flat_map(|message| &message.content)
                .find_map(|block| {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        is_error,
                    } = block
                        && tool_call_id == "inspect-source"
                    {
                        assert!(!is_error, "{content:?}");
                        Some(
                            serde_json::from_str::<serde_json::Value>(
                                &content[0].text_or_image_note(),
                            )
                            .unwrap(),
                        )
                    } else {
                        None
                    }
                })
                .expect("extraction must inspect evidence before completing");
            assert_eq!(inspected["total"], 1);
        }
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "Completed without a lesson submission".into(),
                }],
            },
            usage: Usage::default(),
            finish_reason: FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "fixture".into()
    }
}

#[tokio::test]
async fn learning_queue_completes_without_candidates_after_extractor_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("queue.db"),
        ..Default::default()
    };
    let store = Storage::open(config.clone()).unwrap();
    store
        .handle()
        .enqueue_task(&storage::entity::TaskRecord {
            id: "task".into(),
            session_id: None,
            status: storage::entity::TaskStatus::Pending,
            parent_run_id: None,
            input: None,
            progress: None,
            last_artifact: None,
            failure_reason: None,
            attempts: 0,
            heartbeat_at: None,
            created_at: std::time::UNIX_EPOCH,
            updated_at: std::time::UNIX_EPOCH,
        })
        .unwrap();
    let model = Arc::new(QueueModel::default());
    let bus = Arc::new(event_bus::EventBus::new(128));
    let executor = Arc::new(tools::ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    let quick = ModelPreference {
        profile: "quick".into(),
        model: None,
        reasoning_effort: None,
        daybreak: Default::default(),
        speed: Default::default(),
    };
    let runtime = runtime::AgentRuntime::new(bus, executor, model.clone())
        .with_run_store(RunStore::open(&config, store.handle()).unwrap())
        .with_learning(runtime::memory_queue::LearningSettings {
            writer: store.handle(),
            storage: config.clone(),
            project: "p".into(),
            quick: quick.clone(),
        });
    let queue =
        runtime::memory_queue::LearningQueue::new(runtime, (store.handle(), config.clone()), quick);
    let lessons = queue
        .execute(runtime::memory_queue::QueuedTask {
            id: "task",
            project: "p",
            prompt: "Complete bounded work",
            config: runtime::RunConfig::default(),
        })
        .await
        .unwrap();
    assert!(lessons.is_empty());
    assert_eq!(
        Database::open(&config)
            .unwrap()
            .task("task")
            .unwrap()
            .unwrap()
            .status,
        storage::entity::TaskStatus::Completed
    );
    assert_eq!(model.0.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn standalone_queue_without_runtime_learning_is_refused_before_admission() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("queue.db"),
        ..Default::default()
    };
    let store = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(event_bus::EventBus::new(128));
    let executor = Arc::new(tools::ToolExecutor::with_standard_tools(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
    ));
    let runtime = runtime::AgentRuntime::new(bus, executor, Arc::new(QueueModel::default()))
        .with_run_store(RunStore::open(&config, store.handle()).unwrap());
    let source = runtime.delegate_background(
        runtime::Role::Worker,
        "work".into(),
        runtime::RunConfig::default(),
    );
    runtime.wait(source).await.unwrap();
    let queue = runtime::memory_queue::LearningQueue::new(
        runtime,
        (store.handle(), config.clone()),
        ModelPreference {
            profile: "quick".into(),
            model: None,
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        },
    );
    let refused = queue
        .complete_task(
            &runtime::memory_queue::QueuedTask {
                id: "unconfigured",
                project: "p",
                prompt: "work",
                config: runtime::RunConfig::default(),
            },
            source,
        )
        .await;
    assert!(matches!(
        refused,
        Err(runtime::memory_queue::LearningError::Stage(_))
    ));
    assert!(
        storage::Database::open(&config)
            .unwrap()
            .learning_job("unconfigured")
            .unwrap()
            .is_none()
    );
}
