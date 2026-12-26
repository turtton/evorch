//! The Stop of a root that an automatic wake restarted and that ended in `Failed` again
//! (`StopExpectation::AutomaticWakeFailure`, #1863).
use super::*;
use crate::commands::{CommandService, HostCommand};
use event_bus::{AgentRunPhase, EventBus};
use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
use runtime::{
    AgentInvocationContext, AgentModel, AgentRuntime, Role, RunConfig, RunRestoreFailure, RunStore,
    RuntimeError,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const THREAD: &str = "thread-auto";

#[derive(Default)]
struct Model {
    /// Model calls fail while this is set.
    fail: AtomicBool,
    /// A call waits for this before it answers.
    gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    admission: AtomicBool,
    hold_admission: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    arrived: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl AgentModel for Model {
    fn requires_admission(&self) -> bool {
        self.admission.load(Ordering::SeqCst)
    }
    async fn admit(&self, _: &AgentInvocationContext, _: Role) -> Result<(), RuntimeError> {
        let hold = self.hold_admission.lock().unwrap().take();
        if let Some(hold) = hold {
            hold.await.ok();
        }
        Ok(())
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "stop-test".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[Message],
        _: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.arrived.notify_one();
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.await.ok();
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(RuntimeError::Model {
                reason: "injected failure".into(),
            });
        }
        Ok(ChatResponse {
            usage_reported: true,
            message: Message {
                role: providers::Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "idle".into(),
                }],
            },
            usage: Default::default(),
            finish_reason: FinishReason::Stop,
        })
    }
}

struct World {
    _dir: tempfile::TempDir,
    _storage: storage::Storage,
    model: Arc<Model>,
    runtime: AgentRuntime,
    service: CommandService,
    run: RunId,
}

fn config(dir: &std::path::Path) -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        conversation: true,
        project_root: Some(dir.into()),
        ..Default::default()
    }
}

/// A chat root whose first model call fails, bound in the host when `bound`.
async fn world(bound: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("stop.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let model = Arc::new(Model::default());
    model.fail.store(true, Ordering::SeqCst);
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        model.clone(),
    )
    .with_run_store(RunStore::open(&storage_config, storage.handle()).unwrap());
    let run = runtime
        .delegate_chat(
            THREAD,
            Role::Orchestrator,
            "coordinate".into(),
            config(dir.path()),
        )
        .unwrap();
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Error);
    let mut service = CommandService::new(runtime.clone(), tokio::runtime::Handle::current());
    if bound {
        service.bindings.chat_runs.insert(THREAD.into(), run);
    }
    World {
        _dir: dir,
        _storage: storage,
        model,
        runtime,
        service,
        run,
    }
}

impl World {
    fn mark(&self) -> String {
        self.runtime.mark_automatic_wake_for_test(self.run);
        self.runtime
            .automatic_wake_failure(self.run)
            .expect("the failed root is marked")
    }

    fn stop(&mut self, root: &str, expected: StopExpectation) -> Vec<HostEvent> {
        self.service.submit_authorized(HostCommand::StopChat {
            thread_id: THREAD.into(),
            expected_root: root.into(),
            expected,
        })
    }

    fn stop_run(&mut self, run: RunId) -> Vec<HostEvent> {
        self.service.submit_authorized(HostCommand::StopRun {
            thread_id: THREAD.into(),
            run_id: run.to_string(),
        })
    }

    fn stop_shown(&mut self, execution: &str) -> Vec<HostEvent> {
        let root = self.run.to_string();
        self.stop(
            &root,
            StopExpectation::AutomaticWakeFailure(execution.into()),
        )
    }

    /// Nothing was latched, persisted or woken: the failed root is as it was shown.
    fn untouched(&self, execution: &str) {
        assert_eq!(
            self.runtime.automatic_wake_failure(self.run).as_deref(),
            Some(execution)
        );
        assert!(!self.runtime.graceful_stop_requested(self.run));
    }
}

fn is_refused(events: &[HostEvent]) -> bool {
    matches!(
        events,
        [HostEvent::ChatRejected {
            kind: RejectKind::StopTargetChanged,
            ..
        }]
    )
}

fn is_not_active(events: &[HostEvent]) -> bool {
    matches!(
        events,
        [HostEvent::ChatNotice {
            outcome: NoticeOutcome::NotApplied,
            ..
        }]
    )
}

fn stopped_by_operator(result: Result<RunId, RuntimeError>) -> bool {
    matches!(
        result,
        Err(RuntimeError::RunRestoreFailed {
            reason: RunRestoreFailure::StoppedByOperator,
            ..
        })
    )
}

#[tokio::test]
async fn a_repeated_run_stop_needs_the_same_binding_as_the_first() {
    let mut w = world(true).await;
    w.model.fail.store(false, Ordering::SeqCst);
    w.model.arrived.notified().await; // The root's own call.
    let (release, gate) = tokio::sync::oneshot::channel();
    *w.model.gate.lock().unwrap() = Some(gate);
    let child = w
        .runtime
        .delegate_background_as_child(w.run, Role::Worker, "child", RunConfig::default())
        .unwrap();
    w.model.arrived.notified().await;

    // The same binding may repeat a Stop, while the run is stopping and after it has stopped.
    assert!(w.stop_run(child).is_empty());
    assert!(w.runtime.graceful_stop_requested(child));
    assert!(w.stop_run(child).is_empty());
    let _ = release.send(());
    assert_eq!(w.runtime.wait(child).await.unwrap(), AgentRunPhase::Stopped);
    assert!(w.stop_run(child).is_empty());

    // A binding to another root does not reach it, as it would not on the first Stop.
    let other = w.runtime.reserve_run_id();
    w.service.bindings.chat_runs.insert(THREAD.into(), other);
    let events = w.stop_run(child);
    assert!(is_not_active(&events), "{events:?}");
    // Nor does a thread with neither a binding nor a lane.
    w.service.bindings.chat_runs.remove(THREAD);
    let events = w.stop_run(child);
    assert!(is_not_active(&events), "{events:?}");

    // The bound root itself is not below itself; its own binding still repeats its Stop.
    w.runtime.stop(w.run, runtime::StopScope::SelfOnly).unwrap();
    w.service.bindings.chat_runs.insert(THREAD.into(), w.run);
    assert!(w.stop_run(w.run).is_empty());
    w.service.bindings.chat_runs.insert(THREAD.into(), other);
    let events = w.stop_run(w.run);
    assert!(is_not_active(&events), "{events:?}");
}

#[tokio::test]
async fn an_automatic_wake_failure_is_stopped_once_and_is_not_woken_again() {
    let mut w = world(true).await;
    let execution = w.mark();
    let events = w.stop_shown(&execution);
    assert!(
        matches!(events.as_slice(), [HostEvent::ChatStopped { run_id, .. }] if *run_id == w.run.to_string()),
        "{events:?}"
    );
    assert_eq!(w.runtime.automatic_wake_failure(w.run), None);
    assert!(stopped_by_operator(
        w.runtime.wake_chat(w.run, RunConfig::default())
    ));
    // A second press names a state that is gone.
    assert!(is_refused(&w.stop_shown(&execution)));
}

#[tokio::test]
async fn a_stop_of_a_different_state_is_refused_and_touches_nothing() {
    let mut w = world(true).await;
    let execution = w.mark();
    let root = w.run.to_string();

    // Another execution of the root, another root, a root the host binds elsewhere.
    assert!(is_refused(&w.stop(
        &root,
        StopExpectation::AutomaticWakeFailure("run-999999".into())
    )));
    assert!(is_refused(&w.stop(
        "run-999999",
        StopExpectation::AutomaticWakeFailure(execution.clone())
    )));
    assert!(is_refused(&w.stop(
        "not-a-run",
        StopExpectation::AutomaticWakeFailure(execution.clone())
    )));
    let other = w.runtime.reserve_run_id();
    w.service.bindings.chat_runs.insert(THREAD.into(), other);
    assert!(is_refused(&w.stop_shown(&execution)));
    w.service.bindings.chat_runs.insert(THREAD.into(), w.run);
    w.untouched(&execution);

    // A child of the root, and a root that no automatic wake started.
    let child = w
        .runtime
        .delegate_background_as_child(w.run, Role::Worker, "child", RunConfig::default())
        .unwrap();
    w.runtime.wait(child).await.unwrap();
    assert!(is_refused(&w.stop(
        &child.to_string(),
        StopExpectation::AutomaticWakeFailure(execution.clone())
    )));
    w.untouched(&execution);
    let mut plain = world(true).await;
    assert!(is_refused(&plain.stop_shown(&plain.run.to_string())));
    assert!(!plain.runtime.graceful_stop_requested(plain.run));

    // The ordinary Stop is not widened: it still refuses a root that is not active.
    assert!(is_refused(&w.stop(&root, StopExpectation::RootOnly)));
    w.untouched(&execution);
}

#[tokio::test]
async fn the_runtimes_binding_must_name_the_thread_even_when_the_host_holds_the_root() {
    let mut w = world(true).await;
    let execution = w.mark();
    // The runtime moves the thread to another root while the host still shows this one.
    let other = w.runtime.delegate_background(
        Role::Worker,
        "other".into(),
        RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    w.runtime.bind_thread_root(THREAD, other).unwrap();
    assert!(is_refused(&w.stop_shown(&execution)));
    assert_eq!(
        w.runtime.automatic_wake_failure(w.run).as_deref(),
        Some(execution.as_str()),
        "the root kept its mark"
    );
    assert!(!w.runtime.graceful_stop_requested(w.run));
    let destination = w
        ._storage
        .handle()
        .lane_delivery_destination(THREAD.into())
        .unwrap();
    assert!(
        destination.is_none_or(|destination| !destination.stopped),
        "the delivery destination was not stopped"
    );
}

#[tokio::test]
async fn a_root_the_host_has_not_bound_is_stopped_through_the_runtimes_binding() {
    // After a restart a lane delivery wakes a root the host has not bound yet.
    let mut w = world(false).await;
    let execution = w.mark();
    let events = w.stop_shown(&execution);
    assert!(
        matches!(events.as_slice(), [HostEvent::ChatStopped { .. }]),
        "{events:?}"
    );
    assert_eq!(w.runtime.automatic_wake_failure(w.run), None);
    assert!(stopped_by_operator(
        w.runtime.wake_chat(w.run, RunConfig::default())
    ));

    // The same thread name for a root the runtime binds elsewhere is refused.
    let mut w = world(false).await;
    let execution = w.mark();
    let root = w.run.to_string();
    let events = w.service.submit_authorized(HostCommand::StopChat {
        thread_id: "another-thread".into(),
        expected_root: root,
        expected: StopExpectation::AutomaticWakeFailure(execution.clone()),
    });
    assert!(is_refused(&events));
    w.untouched(&execution);

    // RootOnly is unchanged: it needs the host's binding.
    let mut w = world(false).await;
    let root = w.run.to_string();
    assert!(is_refused(&w.stop(&root, StopExpectation::RootOnly)));
}

#[tokio::test]
async fn an_undecided_admission_refuses_the_stop_even_after_a_cancel_was_asked() {
    let mut w = world(true).await;
    let execution = w.mark();
    w.model.admission.store(true, Ordering::SeqCst);
    w.model.fail.store(false, Ordering::SeqCst);
    let (release, hold) = tokio::sync::oneshot::channel();
    *w.model.hold_admission.lock().unwrap() = Some(hold);
    // The user's continue is admitted but its result is not decided yet.
    w.runtime.resume_chat(w.run, config(w._dir.path())).unwrap();
    assert!(is_refused(&w.stop_shown(&execution)));
    w.runtime.cancel(w.run).unwrap();
    assert!(
        is_refused(&w.stop_shown(&execution)),
        "an admission asked to cancel without a result yet is still undecided"
    );
    assert!(!w.runtime.graceful_stop_requested(w.run));
    release.send(()).unwrap();
    w.runtime.wait(w.run).await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_fails_after_the_ordinary_stop_was_accepted_is_left_without_a_mark() {
    struct EndsFirst {
        runtime: AgentRuntime,
        release: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        handle: tokio::runtime::Handle,
    }
    impl crate::bootstrap::restart::RestartStopHandler for EndsFirst {
        fn stop(&self, run: RunId, scope: runtime::StopScope) -> Result<(), RuntimeError> {
            // The host saw the run active; it fails before the runtime takes the Stop.
            if let Some(release) = self.release.lock().unwrap().take() {
                release.send(()).unwrap();
            }
            self.handle.block_on(self.runtime.wait(run)).unwrap();
            self.runtime.stop(run, scope)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let storage_config = storage::StorageConfig {
        db_path: dir.path().join("race.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(storage_config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let model = Arc::new(Model::default());
    model.fail.store(true, Ordering::SeqCst);
    let (release, gate) = tokio::sync::oneshot::channel();
    *model.gate.lock().unwrap() = Some(gate);
    let runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        model.clone(),
    )
    .with_run_store(RunStore::open(&storage_config, storage.handle()).unwrap());
    let run = runtime
        .delegate_chat(
            THREAD,
            Role::Orchestrator,
            "coordinate".into(),
            config(dir.path()),
        )
        .unwrap();
    model.arrived.notified().await;
    runtime.mark_automatic_wake_for_test(run);
    let handle = tokio::runtime::Handle::current();
    let mut service = CommandService::new(runtime.clone(), handle.clone());
    service.bindings.chat_runs.insert(THREAD.into(), run);
    service.set_restart_stop_handler(Arc::new(EndsFirst {
        runtime: runtime.clone(),
        release: Mutex::new(Some(release)),
        handle: handle.clone(),
    }));
    let events = tokio::task::spawn_blocking(move || {
        service.submit_authorized(HostCommand::StopChat {
            thread_id: THREAD.into(),
            expected_root: run.to_string(),
            expected: StopExpectation::RootOnly,
        })
    })
    .await
    .unwrap();
    assert!(
        matches!(events.as_slice(), [HostEvent::ChatStopped { .. }]),
        "{events:?}"
    );
    assert_eq!(runtime.automatic_wake_failure(run), None);
    assert!(stopped_by_operator(
        runtime.wake_chat(run, RunConfig::default())
    ));
    assert!(runtime.resume_chat(run, config(dir.path())).is_ok());
}
