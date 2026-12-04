use super::*;
use runtime::AgentRuntime;
use std::sync::Arc;

// Given: a thread whose root is recorded, though no history was saved for it
// When: it is asked whether a message would begin the conversation
// Then: it would not; a thread without a root would
#[test]
fn a_recorded_root_without_a_saved_history_is_an_older_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let bus = Arc::new(event_bus::EventBus::new(64));
    let config = storage::StorageConfig {
        db_path: dir.path().join("host.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let thread = |id: &str, root: Option<&str>| storage::threads::ThreadUpsert {
        thread_id: id.into(),
        root_run_id: root.map(Into::into),
        ..Default::default()
    };
    storage
        .handle()
        .upsert_threads_host(&[thread("recorded", Some("run-1")), thread("empty", None)])
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    struct Silent;
    #[async_trait::async_trait]
    impl runtime::AgentModel for Silent {
        async fn complete(
            &self,
            _: &runtime::AgentInvocationContext,
            _: runtime::Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
            std::future::pending().await
        }
        fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
            "silent".into()
        }
    }
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        Arc::new(Silent),
    )
    .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap());
    let host = CommandHost::new(CommandService::new(runtime, rt.handle().clone()));

    assert!(!host.begins_conversation("recorded"));
    assert!(host.begins_conversation("empty"));
    assert!(host.begins_conversation("unknown"));
}

/// A model that defines `quick` while its switch is on. Its snapshot keeps the answer
/// the switch had when the snapshot was taken.
struct Configurable {
    quick: Arc<std::sync::atomic::AtomicBool>,
    frozen: Option<bool>,
}

#[async_trait::async_trait]
impl runtime::AgentModel for Configurable {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        std::future::pending().await
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "configurable".into()
    }
    fn category_configured(&self, _: runtime::Role, _: &str) -> bool {
        self.frozen
            .unwrap_or_else(|| self.quick.load(std::sync::atomic::Ordering::SeqCst))
    }
    fn invocation_snapshot(&self) -> Option<Arc<dyn runtime::AgentModel>> {
        Some(Arc::new(Self {
            quick: self.quick.clone(),
            frozen: Some(self.quick.load(std::sync::atomic::Ordering::SeqCst)),
        }))
    }
}

// Given: a project whose model defines `quick`, and a chat that may begin a conversation
// When: the chat is accepted, and the configuration then drops `quick`
// Then: the model kept at acceptance still defines it, and is handed over once; a chat
//       that asked for nothing keeps nothing
#[test]
fn the_model_applied_at_acceptance_is_kept_for_the_title() {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = tempfile::tempdir().unwrap();
    let bus = Arc::new(event_bus::EventBus::new(64));
    let quick = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let model = Arc::new(Configurable {
        quick: quick.clone(),
        frozen: None,
    });
    let rt = tokio::runtime::Runtime::new().unwrap();
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(tools::ToolExecutor::new(bus)), model);
    let mut service = CommandService::new(runtime.clone(), rt.handle().clone());
    let chat = |thread: &str| {
        HostCommand::SendChat(ChatInput {
            submission_id: String::new(),
            project_root: Some(dir.path().to_owned()),
            composer_role: crate::commands::ComposerRole::Worker,
            attachments: vec![],
            thread_id: thread.into(),
            text: "Plan the release".into(),
            skills: vec![],
            model_preference: runtime::ModelPreferenceUpdate::default(),
            fork_seed: None,
            thread_review: None,
        })
    };

    service.submit_authorized(chat("plain"));
    assert!(service.take_model_at_acceptance().is_none());

    service.keep_model_at_acceptance(dir.path().to_owned());
    let events = service.submit_authorized(chat("titled"));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, HostEvent::ChatAccepted { .. })),
        "{events:?}"
    );
    quick.store(false, SeqCst);
    let kept = service.take_model_at_acceptance().unwrap();
    assert!(kept.category_configured(runtime::Role::Worker, "quick"));
    assert!(
        !runtime
            .project_model_snapshot(dir.path())
            .category_configured(runtime::Role::Worker, "quick")
    );
    assert!(service.take_model_at_acceptance().is_none());
}
