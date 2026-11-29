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
