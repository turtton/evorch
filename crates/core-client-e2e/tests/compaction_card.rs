//! A compaction's live state through the real desktop actor and Unix host: the events the
//! runtime puts on the bus reach the GUI's cache as one card per operation, over the real
//! subscription. Every wait observes an explicit state, never a time.
use async_trait::async_trait;
use event_bus::{CompactionEvent, CompactionMode, CompactionReason, Event, LifecycleEvent};
use gui::core_client::{
    Shared,
    connection::{Action, serve},
    live_compaction::Phase,
};
use std::sync::{Arc, Mutex};
use workbench_protocol::namespaces::{ConversationCommand, conversation::CompactionPath};
use workbench_protocol::{commands::*, ids::*};

struct Provider {
    requests: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
}
#[async_trait]
impl runtime::AgentModel for Provider {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.requests.send(tx).unwrap();
        let _ = rx.await;
        Ok(providers::ChatResponse {
            usage_reported: true,
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "reply".into(),
                }],
            },
            usage: Default::default(),
            finish_reason: providers::FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "offline-provider".into()
    }
}

async fn changed(shared: &Arc<Mutex<Shared>>, condition: impl Fn(&Shared) -> bool) {
    let changed = shared.lock().unwrap().changed.clone();
    loop {
        let notification = changed.notified();
        tokio::pin!(notification);
        notification.as_mut().enable();
        if condition(&shared.lock().unwrap()) {
            return;
        }
        notification.await;
    }
}

fn card(shared: &Shared) -> Option<Phase> {
    shared
        .cache
        .live_compactions
        .shown(|_| true)
        .first()
        .map(|card| card.phase.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_on_the_bus_becomes_one_card_in_the_desktop_cache() {
    let dir = test_socket_dir::SplitDir::new();
    let bus = Arc::new(event_bus::EventBus::new(1024));
    let (requests, mut provider) = tokio::sync::mpsc::unbounded_channel();
    let config = storage::StorageConfig {
        db_path: dir.path().join("events.db"),
        ..Default::default()
    };
    let store = storage::Storage::open(config.clone()).unwrap();
    let bridge = recorder::storage_bridge::OwnedStorageBridge::spawn(
        bus.clone(),
        store,
        |h| recorder::storage_bridge::StorageBridge::new(h, "compaction-card"),
        std::time::Duration::from_secs(3600),
    )
    .unwrap();
    let runtime = runtime::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus.clone())),
        Arc::new(Provider { requests }),
    )
    .with_run_store(runtime::RunStore::open(&config, bridge.handle()).unwrap());
    let mut projects = workbench_host::projects::StaticProjects::default();
    projects.insert(&ProjectId::new("p").unwrap(), dir.path().into());
    let host = Arc::new(Mutex::new(
        workbench_host::CommandHost::new(
            workbench_host::commands::CommandService::new(
                runtime.clone(),
                tokio::runtime::Handle::current(),
            )
            .with_event_bus(bus.clone()),
        )
        .with_projects(projects),
    ));
    let identity = core_instance::ConfigIdentity::new(&dir.path().join("config")).unwrap();
    let instance = evorch_core::instance::Instance::acquire(
        &core_instance::LaunchGuard::acquire(&identity).unwrap(),
        dir.sockets(),
    )
    .unwrap();
    let listener = instance.bind().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let backend = Arc::new(evorch_core::backend::HostBackend::new(
        host.clone(),
        instance.identity.clone(),
    ));
    let (_stop, stopped) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = evorch_core::unix::connection(stream, backend, stopped).await;
    });
    let launcher = core_launcher::Launcher::with_socket(
        identity.clone(),
        core_launcher::CoreBinary::explicit(&std::env::current_exe().unwrap()).unwrap(),
        gui::core_client::client_config(),
        instance.socket.clone(),
    )
    .unwrap();
    let (actions, rx) = tokio::sync::mpsc::channel(64);
    let shared = Arc::new(Mutex::new(Shared::default()));
    tokio::spawn(serve(
        launcher,
        rx,
        shared.clone(),
        egui::Context::default(),
    ));
    changed(&shared, |s| s.connected && !s.cache.projects.is_empty()).await;

    actions
        .send(Action::Command {
            command: Command::Conversation(ConversationCommand::CreateExecution(SendChat {
                project: ProjectId::new("p").unwrap(),
                thread: ThreadId::new("t").unwrap(),
                submission_id: SubmissionId::new("first").unwrap(),
                composer_role: ComposerRole::Worker,
                text: "hello".into(),
                skills: vec![],
                attachments: vec![],
                model_preference: None,
                fork_seed: None,
                thread_review: None,
            })),
            draft: None,
        })
        .await
        .unwrap();
    let finish = provider.recv().await.unwrap();
    changed(&shared, |s| {
        s.cache.runs.values().any(|r| r.thread.as_str() == "t")
    })
    .await;
    let run = runtime.list_agents()[0].run_id.to_string();

    // The start, with the way not known yet, is a card that is compacting.
    bus.emit(Event::new(LifecycleEvent::RunProgress {
        run_id: run.clone(),
        activity: event_bus::RunActivity::Compaction,
        compaction_operation_id: Some("compaction-1".into()),
        context: None,
    }));
    changed(&shared, |s| {
        s.cache.live_compactions.shown(|_| true).len() == 1
    })
    .await;
    assert!(matches!(
        card(&shared.lock().unwrap()),
        Some(Phase::Running { mode: None, .. })
    ));

    // A model summary's text replaces the card's text, on the same card.
    for (revision, delta) in [(1, "The goal "), (2, "is the card.")] {
        bus.emit(Event::new(CompactionEvent::Progress {
            run_id: run.clone(),
            operation_id: "compaction-1".into(),
            mode: CompactionMode::ModelSummary,
            attempt: 1,
            revision,
            delta: delta.into(),
        }));
    }
    changed(&shared, |s| {
        matches!(
            card(s),
            Some(Phase::Running { preview, .. }) if preview == "The goal is the card."
        )
    })
    .await;
    assert_eq!(
        shared
            .lock()
            .unwrap()
            .cache
            .live_compactions
            .shown(|_| true)
            .len(),
        1
    );
    let Some(Phase::Running { mode, .. }) = card(&shared.lock().unwrap()) else {
        panic!("still running")
    };
    assert_eq!(mode, Some(CompactionPath::ModelSummary));

    // The commit ends it. The live word is `Completed` until the committed row takes it over.
    bus.emit(Event::new(CompactionEvent::Compacted {
        operation_id: "compaction-1".into(),
        run_id: run.clone(),
        reason: CompactionReason::Manual,
        threshold: 0.4,
        context_window_tokens: 200_000,
        window_source: Default::default(),
        estimated_tokens_before: 100,
        estimated_tokens_after: 10,
        compacted_range_start: 1,
        compacted_range_end: 4,
        checkpoint_id: "ckpt".into(),
        summary: "The goal is the card.".into(),
    }));
    changed(&shared, |s| {
        matches!(card(s), Some(Phase::Completed) | None)
    })
    .await;

    // A second operation that is cut short ends as one that did not complete.
    bus.emit(Event::new(LifecycleEvent::RunProgress {
        run_id: run.clone(),
        activity: event_bus::RunActivity::Compaction,
        compaction_operation_id: Some("compaction-2".into()),
        context: None,
    }));
    bus.emit(Event::new(CompactionEvent::Aborted {
        run_id: run,
        operation_id: "compaction-2".into(),
    }));
    changed(&shared, |s| {
        s.cache
            .live_compactions
            .shown(|c| c.operation == "compaction-2")
            .first()
            .is_some_and(|c| c.phase == Phase::DidNotComplete)
    })
    .await;
    let _ = finish.send(());
}
