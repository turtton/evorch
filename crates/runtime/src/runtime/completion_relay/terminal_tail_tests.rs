use super::*;
use crate::runtime::HookPoint;

struct FinishingModel(tokio::sync::Semaphore);

#[async_trait::async_trait]
impl AgentModel for FinishingModel {
    async fn complete(
        &self,
        _: &crate::AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        self.0.acquire().await.unwrap().forget();
        Ok(providers::ChatResponse {
            message: providers::Message {
                role: providers::Role::Assistant,
                content: vec![providers::ContentBlock::Text {
                    text: "done".into(),
                }],
            },
            usage: Default::default(),
            usage_reported: true,
            finish_reason: providers::FinishReason::Stop,
        })
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "finishing".into()
    }
}

#[tokio::test]
async fn shutdown_drains_immediate_foreground_delivery_after_the_child_tail_was_consumed() {
    struct ControlledModel {
        parent_started: tokio::sync::Notify,
        child: FinishingModel,
    }
    #[async_trait::async_trait]
    impl AgentModel for ControlledModel {
        async fn complete(
            &self,
            invocation: &crate::AgentInvocationContext,
            role: Role,
            messages: &[providers::Message],
            tools: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            if role == Role::Orchestrator {
                self.parent_started.notify_one();
                return std::future::pending().await;
            }
            self.child.complete(invocation, role, messages, tools).await
        }
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "controlled".into()
        }
    }
    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(ControlledModel {
        parent_started: tokio::sync::Notify::new(),
        child: FinishingModel(tokio::sync::Semaphore::new(1)),
    });
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone());
    let parent =
        runtime.delegate_background(Role::Orchestrator, "parent".into(), RunConfig::default());
    model.parent_started.notified().await;
    let (child, lease) = runtime
        .delegate_awaited_child(parent, (Role::Worker, "child".into(), RunConfig::default()))
        .unwrap();
    assert_eq!(runtime.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert!(runtime.run_mailbox(parent).unwrap().is_empty());
    let (entered, reached) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    runtime.on_execution(
        HookPoint::ForegroundCompletionDispatch,
        &runtime.execution_snapshot(child).unwrap(),
        move || {
            entered.send(()).unwrap();
            held.recv().unwrap();
        },
    );
    let _fence = runtime
        .fence_dispatch_shutdown(|| async { Ok::<(), String>(()) })
        .await
        .unwrap();
    let delivery = tokio::task::spawn_blocking(move || drop(lease));
    tokio::select! {
        reached = reached => reached.unwrap(),
        finished = delivery => panic!("immediate delivery never acquired its terminal lease: {finished:?}"),
    }
    // The delivery holds the registry lock; observe the actual tail barrier,
    // not the shutdown wrapper that first enumerates that same registry.
    let drain = runtime.drain_clean_stop_dispatch();
    tokio::pin!(drain);
    let pending = futures_util::poll!(&mut drain).is_pending();
    release.send(()).unwrap();
    assert!(pending, "drain overtook the guarded delivery");
    drain.await.unwrap();
    runtime.shared.dispatch_tails.result().unwrap();
    assert_eq!(runtime.run_mailbox(parent).unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_handoff_reuses_terminal_tail_on_both_sides_of_cancel_and_stop() {
    for cancel in [false, true] {
        for handoff_first in [false, true] {
            let runtime = super::fixture();
            let parent = runtime.delegate_background(
                Role::Orchestrator,
                "parent".into(),
                RunConfig::default(),
            );
            let mut events = runtime.shared.bus.subscribe();
            let (child, lease) = runtime
                .delegate_awaited_child(
                    parent,
                    (Role::Worker, "child".into(), RunConfig::default()),
                )
                .unwrap();
            let mut lease = Some(lease);
            let (entered, reached) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            runtime.on_execution(
                HookPoint::TerminalRegistered,
                &runtime.execution_snapshot(child).unwrap(),
                move || {
                    entered.send(()).unwrap();
                    held.recv().unwrap();
                },
            );
            if handoff_first {
                drop(lease.take());
            }
            let interrupt = || {
                if cancel {
                    runtime.cancel(child)
                } else {
                    runtime.stop(child, StopScope::SelfOnly)
                }
            };
            interrupt().unwrap();
            reached.await.unwrap();
            if !handoff_first {
                drop(lease.take());
            }
            interrupt().unwrap();
            let drain = runtime.drain_clean_stop_dispatch();
            tokio::pin!(drain);
            let pending = futures_util::poll!(&mut drain).is_pending();
            release.send(()).unwrap();
            assert!(pending);
            assert_eq!(
                runtime.wait(child).await.unwrap(),
                if cancel {
                    AgentRunPhase::Error
                } else {
                    AgentRunPhase::Stopped
                }
            );
            drain.await.unwrap();
            runtime.shared.dispatch_tails.result().unwrap();
            // The live parent can consume the completion before the drain
            // returns. Count deliveries, not messages still in its mailbox.
            let (snapshot, lagged) = events.drain_pending_snapshot_counting_lag();
            assert_eq!(lagged, 0);
            let (child_id, parent_id) = (child.to_string(), parent.to_string());
            let mut delivered = 0;
            let mut cancelled = 0;
            for event in snapshot {
                match event.kind {
                    EventKind::AgentMessage(AgentMessageEvent::Delivered { message, .. })
                        if message.sender_run_id == child_id
                            && message.recipient_run_id == parent_id =>
                    {
                        delivered += 1;
                    }
                    EventKind::Lifecycle(LifecycleEvent::BackgroundTaskCancelled { task_id })
                        if task_id == child_id =>
                    {
                        cancelled += 1;
                    }
                    _ => {}
                }
            }
            assert_eq!(
                delivered, 1,
                "cancel={cancel}, handoff_first={handoff_first}"
            );
            assert_eq!(cancelled, usize::from(cancel));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_drains_the_run_return_that_still_holds_the_writer_lease() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = storage::StorageConfig {
        db_path: root.join("terminal.db"),
        ..Default::default()
    };
    let acquire_writer =
        || storage::WriterLeases::acquire(&config.db_path, root, std::time::Duration::ZERO);
    let lease = Arc::new(acquire_writer().unwrap());
    let maintenance =
        storage::shared_with_wait(&config.db_path, root, std::time::Duration::ZERO).unwrap();
    let storage = storage::Storage::open_with_writer_lease(
        config.clone(),
        maintenance.db_lease().unwrap(),
        lease.db_lease(),
    )
    .unwrap();
    let bus = Arc::new(EventBus::new(128));
    let model = Arc::new(FinishingModel(tokio::sync::Semaphore::new(0)));
    let runtime = AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
    runtime.set_disposal_context(lease, root.into(), root.join("sidebar.json"));

    let run = runtime.delegate_background(Role::Worker, "finish".into(), RunConfig::default());
    let execution = runtime.execution_snapshot(run).unwrap();
    let reached = Arc::new(tokio::sync::Notify::new());
    let notify = reached.clone();
    let (release, held) = std::sync::mpsc::channel();
    runtime.on_execution(HookPoint::RunReturning, &execution, move || {
        notify.notify_one();
        let _ = held.recv();
    });
    model.0.add_permits(1);
    reached.notified().await;
    assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);

    {
        let fence = runtime
            .fence_dispatch_shutdown(|| async { Ok::<(), String>(()) })
            .await
            .unwrap();
        let mut drain = std::pin::pin!(runtime.drain_dispatch_tails(&fence));
        assert!(
            futures_util::poll!(&mut drain).is_pending(),
            "terminal phase alone must not let shutdown overtake the run return"
        );
        release.send(()).unwrap();
        drain.await.unwrap();
    }
    storage.close();
    drop(runtime);
    assert!(
        acquire_writer().is_ok(),
        "reopen must not wait for the old run"
    );
}

/// #949: a failed shutdown fence skips the dispatch-tail drain, so a run
/// return can still hold the writer lease after every other owner let it go.
/// Without any drain, tearing down the Tokio runtime still releases it.
#[test]
fn failed_shutdown_fence_leaves_the_writer_lease_to_the_run_return_until_runtime_teardown() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = storage::StorageConfig {
        db_path: root.join("terminal.db"),
        ..Default::default()
    };
    let acquire_writer =
        || storage::WriterLeases::acquire(&config.db_path, root, std::time::Duration::ZERO);
    // Owned here, not by #[tokio::test]: dropping it is the step under test.
    // Two workers: the held hook blocks one of them.
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let release = tokio.block_on(async {
        let lease = Arc::new(acquire_writer().unwrap());
        let maintenance =
            storage::shared_with_wait(&config.db_path, root, std::time::Duration::ZERO).unwrap();
        let storage = storage::Storage::open_with_writer_lease(
            config.clone(),
            maintenance.db_lease().unwrap(),
            lease.db_lease(),
        )
        .unwrap();
        let bus = Arc::new(EventBus::new(128));
        let model = Arc::new(FinishingModel(tokio::sync::Semaphore::new(0)));
        let runtime =
            AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
                .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        runtime.set_disposal_context(lease, root.into(), root.join("sidebar.json"));

        let run = runtime.delegate_background(Role::Worker, "finish".into(), RunConfig::default());
        let execution = runtime.execution_snapshot(run).unwrap();
        let reached = Arc::new(tokio::sync::Notify::new());
        let notify = reached.clone();
        let (release, held) = std::sync::mpsc::channel::<()>();
        runtime.on_execution(HookPoint::RunReturning, &execution, move || {
            notify.notify_one();
            let _ = held.recv();
        });
        model.0.add_permits(1);
        reached.notified().await;
        assert_eq!(runtime.wait(run).await.unwrap(), AgentRunPhase::Done);

        assert!(
            runtime
                .fence_dispatch_shutdown(|| async {
                    Err::<(), String>("injected producer stop failure".into())
                })
                .await
                .is_err(),
            "the shutdown fence must fail, so no dispatch tail is drained"
        );
        storage.close();
        drop((execution, runtime, maintenance));
        assert!(
            acquire_writer().is_err(),
            "the held run return still owns the writer lease"
        );
        release
    });
    // Unblock the worker first; runtime teardown waits for every worker.
    release.send(()).unwrap();
    drop(tokio);
    assert!(
        acquire_writer().is_ok(),
        "runtime teardown must release the writer lease without a drain"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retirement_and_terminal_relay_overlap_even_with_late_duplicate_stop_or_cancel() {
    for cancel in [None, Some(false), Some(true)] {
        let directory = tempfile::tempdir().unwrap();
        let config = storage::StorageConfig {
            db_path: directory.path().join("terminal.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(128));
        let model = Arc::new(FinishingModel(tokio::sync::Semaphore::new(0)));
        let runtime =
            AgentRuntime::new(bus.clone(), Arc::new(ToolExecutor::new(bus)), model.clone())
                .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        let run = runtime.delegate_background(Role::Worker, "finish".into(), RunConfig::default());
        let execution = runtime.execution_snapshot(run).unwrap();
        let mut pauses = Vec::new();
        for point in [
            HookPoint::TerminalRetiring,
            HookPoint::TerminalIntentRetired,
            HookPoint::TerminalRegistered,
        ] {
            let reached = Arc::new(tokio::sync::Notify::new());
            let notify = reached.clone();
            let (release, held) = std::sync::mpsc::channel();
            runtime.on_execution(point, &execution, move || {
                notify.notify_one();
                held.recv().unwrap();
            });
            pauses.push((reached, release));
        }
        let interrupt = || {
            if let Some(cancel) = cancel {
                if cancel {
                    runtime.cancel(run).unwrap();
                } else {
                    runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
                }
            }
        };
        model.0.add_permits(1);
        pauses[0].0.notified().await;
        // Mailbox closure is not completion: the terminal relay is still ahead.
        assert!(!is_live(lock_runs(&runtime.shared.runs).get(&run).unwrap()));
        interrupt();
        interrupt();
        pauses[0].1.send(()).unwrap();
        pauses[1].0.notified().await;
        assert!(
            !runtime
                .resume_intents()
                .unwrap()
                .iter()
                .find(|i| i.run_id == run)
                .unwrap()
                .active
        );
        let attempt = runtime.begin_restart_quiesce().unwrap();
        let fence = runtime.fence_dispatch_restart().await.unwrap();
        {
            let drain = runtime.drain_dispatch_tails(&fence);
            tokio::pin!(drain);
            assert!(futures_util::poll!(&mut drain).is_pending());
        }
        runtime.cancel_restart_quiesce(&attempt).unwrap();
        pauses[1].1.send(()).unwrap();
        pauses[2].0.notified().await;
        // A duplicate after lease transfer must not repopulate the old slot.
        interrupt();
        interrupt();
        let fence = runtime.fence_dispatch_restart().await.unwrap();
        let drain = runtime.drain_dispatch_tails(&fence);
        tokio::pin!(drain);
        assert!(futures_util::poll!(&mut drain).is_pending());
        pauses[2].1.send(()).unwrap();
        runtime.wait(run).await.unwrap();
        drain.await.unwrap();
        assert_eq!(
            runtime.quiesce_state(),
            crate::quiesce::QuiesceState::Checkpointed
        );
    }
}
