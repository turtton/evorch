//! A restored conversation's route pins go back to the model the conversation really uses.
//! A project other than the startup one has a model of its own; the snapshot's pins were taken
//! from that model, so they are restored there and not into the model the runtime started with.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use event_bus::{AgentRunPhase, EventBus, EventKind, LifecycleEvent};
use providers::{
    ChatResponse, ContentBlock, FinishReason, Message, Role as MessageRole, ToolSpec, Usage,
};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, Role, RoutePinRecord, RunConfig, RunStore,
    StopScope,
};
use tools::ToolExecutor;

struct Pinned {
    name: &'static str,
    restored: Mutex<Vec<RoutePinRecord>>,
}

impl Pinned {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            restored: Mutex::default(),
        })
    }
}

#[async_trait]
impl AgentModel for Pinned {
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, runtime::RuntimeError> {
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::Text { text: "ok".into() }],
            },
            finish_reason: FinishReason::Stop,
            usage: Usage::default(),
        })
    }

    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        self.name.into()
    }

    fn route_pins(&self, _: &str) -> Vec<RoutePinRecord> {
        vec![RoutePinRecord {
            chain: "worker".into(),
            position: 1,
            profile: self.name.into(),
            model: "m".into(),
            attributes: config::ModelAttributes::default(),
        }]
    }

    fn restore_route_pins(&self, _: &str, pins: &[RoutePinRecord]) {
        self.restored.lock().unwrap().extend_from_slice(pins);
    }
}

async fn through(
    receiver: &mut event_bus::EventReceiver,
    run: runtime::RunId,
    phase: AgentRunPhase,
) {
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            receiver.recv().await.unwrap().kind
            && run_id == run.to_string()
            && to == phase
        {
            return;
        }
    }
}

// Given: a conversation of a project other than the startup one, stopped after one turn
// When: it is resumed in the same process
// Then: its saved pins are restored into that project's model, and the startup model gets none
#[tokio::test]
async fn pins_are_restored_into_the_project_model_the_conversation_uses() {
    let directory = tempfile::tempdir().unwrap();
    let project_root: PathBuf = directory.path().join("project").canonicalize_or_create();
    let startup = Pinned::new("startup");
    let project = Pinned::new("project");
    let bus = Arc::new(EventBus::new(256));
    let mut receiver = bus.subscribe();
    let storage_config = storage::StorageConfig {
        db_path: directory.path().join("pins.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        startup.clone(),
    )
    .with_run_store(RunStore::open(&storage_config, storage.handle()).unwrap())
    .with_project_models(Arc::new({
        let (root, project) = (project_root.clone(), project.clone());
        move |path| (path == root).then(|| project.clone() as Arc<dyn AgentModel>)
    }));
    let authority = RunConfig {
        project_root: Some(project_root.clone()),
        interactive: true,
        conversation: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = runtime
        .delegate_chat("thread-1", Role::Worker, "hello".into(), authority.clone())
        .unwrap();
    through(&mut receiver, run, AgentRunPhase::Waiting).await;
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    runtime.wait(run).await.unwrap();

    assert_eq!(runtime.resume_chat(run, authority).unwrap(), run);
    through(&mut receiver, run, AgentRunPhase::Waiting).await;

    let restored = project.restored.lock().unwrap().clone();
    assert_eq!(restored.len(), 1, "{restored:?}");
    assert_eq!(restored[0].profile, "project");
    assert!(startup.restored.lock().unwrap().is_empty());
    runtime.stop(run, StopScope::SelfOnly).unwrap();
    runtime.wait(run).await.unwrap();
}

trait CanonicalizeOrCreate {
    fn canonicalize_or_create(self) -> PathBuf;
}
impl CanonicalizeOrCreate for PathBuf {
    fn canonicalize_or_create(self) -> PathBuf {
        std::fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap()
    }
}

struct Gated {
    inner: Arc<Pinned>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    completed: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl AgentModel for Gated {
    fn requires_admission(&self) -> bool {
        true
    }

    async fn admit(
        &self,
        _: &AgentInvocationContext,
        _: Role,
    ) -> Result<(), runtime::RuntimeError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, runtime::RuntimeError> {
        self.completed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.complete(invocation, role, messages, tools).await
    }

    fn selected_model(&self, role: Role, category: Option<&str>) -> String {
        self.inner.selected_model(role, category)
    }
}

// Given: a run of a project whose provider admission is still going on
// When: the project's model is replaced (a role configuration was selected) before it ends
// Then: the run's loop is served by the model that admitted it, the replacement serves only
//       the run that starts afterwards, and both models were asked once
#[tokio::test]
async fn admission_and_the_loop_of_a_run_use_one_model_when_the_project_changes_in_between() {
    let directory = tempfile::tempdir().unwrap();
    let project_root: PathBuf = directory.path().join("project").canonicalize_or_create();
    let old = Arc::new(Gated {
        inner: Pinned::new("old"),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        completed: std::sync::atomic::AtomicUsize::new(0),
    });
    let new = Arc::new(Gated {
        inner: Pinned::new("new"),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        completed: std::sync::atomic::AtomicUsize::new(0),
    });
    new.release.notify_one();
    let current: Arc<Mutex<Arc<Gated>>> = Arc::new(Mutex::new(old.clone()));
    let bus = Arc::new(EventBus::new(256));
    let mut receiver = bus.subscribe();
    let storage_config = storage::StorageConfig {
        db_path: directory.path().join("gate.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(ToolExecutor::new(bus)),
        Pinned::new("startup"),
    )
    .with_run_store(RunStore::open(&storage_config, storage.handle()).unwrap())
    .with_project_models(Arc::new({
        let (root, current) = (project_root.clone(), current.clone());
        move |path| (path == root).then(|| current.lock().unwrap().clone() as Arc<dyn AgentModel>)
    }));
    let config = RunConfig {
        project_root: Some(project_root.clone()),
        interactive: true,
        conversation: true,
        keep_alive: true,
        ..Default::default()
    };
    let first = runtime
        .delegate_chat("thread-1", Role::Worker, "hello".into(), config.clone())
        .unwrap();
    old.entered.notified().await;
    *current.lock().unwrap() = new.clone();
    runtime.refresh_project_model(&project_root);
    old.release.notify_one();
    through(&mut receiver, first, AgentRunPhase::Waiting).await;
    assert_eq!(old.completed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(new.completed.load(std::sync::atomic::Ordering::SeqCst), 0);

    let second = runtime
        .delegate_chat("thread-2", Role::Worker, "hello".into(), config)
        .unwrap();
    through(&mut receiver, second, AgentRunPhase::Waiting).await;
    assert_eq!(old.completed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(new.completed.load(std::sync::atomic::Ordering::SeqCst), 1);
    for run in [first, second] {
        runtime.stop(run, StopScope::SelfOnly).unwrap();
        runtime.wait(run).await.unwrap();
    }
}
