//! An evaluation candidate's replaced category overlay, over a runtime composed from its
//! configuration: a child that asked a question and finished is answered, and its
//! continuation carries the same replaced text on an unchanged prefix.
use super::*;

const OVERLAY: &str = "Evaluation candidate's quick-category instructions.";

/// Keeps the parent in work of its own for the whole test.
struct Held(Arc<Notify>);

#[async_trait::async_trait]
impl Tool for Held {
    fn name(&self) -> &'static str {
        "read"
    }
    fn schema(&self) -> Value {
        json!({"type":"object", "required":["index"], "properties":{"index":{"type":"integer"}}})
    }
    fn permissions(&self) -> Permissions {
        Permissions::read_only()
    }
    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn an_answered_child_keeps_its_replaced_category_prompt_and_prefix() {
    let mock = StreamingMockOpenAi::spawn_with_prompt_cache_models(
        vec![
            read_response(1),
            ScriptedResponse::tool_call(
                "child-question",
                MODEL,
                0,
                "child-question",
                "ask_user",
                [json!({"title":"Which scope?","questions":[{"heading":"Which scope?","body":"Which scope?", "blocking":false}]}).to_string()],
            ),
            text_response("Completed the independent investigation"),
            text_response("Applied the late scope answer"),
        ],
        vec![MODEL.into()],
    );
    let mut config = config::Config::load_standalone_text(&format!(
        r#"
        [providers.local]
        type = "openai-compatible"
        base_url = "{}"
        api_key_env = "{KEY_ENV}"
        models = [{{ id = "{MODEL}", enabled = true }}]
        default_model = "{MODEL}"
        [routing.routes]
        orchestrator = [{{ profile = "local" }}]
        worker = [{{ profile = "local" }}]
        "#,
        mock.base_url()
    ))
    .unwrap();
    let body = config::PromptBody::new(OVERLAY.into(), config::PromptSource::Inline);
    config.eval_candidate = Some(Arc::new(config::EvalCandidate {
        prompts: config::PromptOverrides {
            categories: [("quick".into(), body)].into(),
            ..Default::default()
        },
    }));

    let directory = tempfile::tempdir().unwrap();
    let storage_config = storage::StorageConfig {
        db_path: directory.path().join("candidate-child.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let mut receiver = bus.subscribe();
    let started = Arc::new(Notify::new());
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(Arc::new(Held(started.clone()))).unwrap();
    let runtime = runtime::compose_runtime(runtime::RuntimeComposition {
        model_catalog_dir: Some(test_support::model_catalog_dir()),
        user_config_dir: Some(directory.path().join("user")),
        config: &config,
        bus,
        executor: Arc::new(executor),
        credential_store: Arc::new(
            FileCredentialStore::open(directory.path().join("credentials")).unwrap(),
        ),
        env: Arc::new(routing::MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
        model_source: runtime::ModelSource::Configured,
        workspace: None,
    })
    .unwrap()
    .runtime
    .with_run_store(runtime::RunStore::open(&storage_config, storage.handle()).unwrap());

    let parent = runtime.delegate_background(
        Role::Orchestrator,
        "Coordinate the scope investigation".into(),
        RunConfig {
            interactive: true,
            keep_alive: true,
            ..RunConfig::default()
        },
    );
    started.notified().await;
    let child = runtime
        .delegate_background_as_child(
            parent,
            Role::Worker,
            "Investigate the scope independently",
            RunConfig {
                category: Some("quick".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut receiver, child, AgentRunPhase::Done).await;
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    let question = runtime.user_answers(child).unwrap().remove(0);
    runtime
        .answer_subagent_question(parent, &question.id, "Use scope A")
        .await
        .unwrap();
    events.extend(through_phase(&mut receiver, child, AgentRunPhase::Done).await);

    let requests = mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == "/v1/chat/completions")
        .map(|request| request.body)
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 4);
    assert_eq!(mock.remaining_scripts(), 0);
    assert!(
        !requests[0].to_string().contains(OVERLAY),
        "the parent's own"
    );
    for request in &requests[1..] {
        let system = request["messages"][0]["content"].as_str().unwrap();
        assert_eq!(system.matches(OVERLAY).count(), 1, "{system}");
    }
    assert!(requests[3].to_string().contains("Use scope A"));
    for pair in requests[1..].windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    let usage = completed_requests(&events, child);
    assert_eq!(usage.len(), 3);
    for pair in usage.windows(2) {
        assert!(pair[0].0 > 0 && pair[1].1 >= pair[0].0, "{usage:?}");
    }
    runtime.cancel(parent).unwrap();
    assert_eq!(runtime.wait(parent).await.unwrap(), AgentRunPhase::Error);
}
