#[path = "cancellation.rs"]
mod cancellation;

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tools::{Permissions, Tool, ToolError, ToolExecutionContext, ToolResult};

struct GatedShell {
    shell: tools::tools::Shell,
    after_execute: Option<(mpsc::UnboundedSender<()>, tokio::sync::Semaphore)>,
    drains: AtomicUsize,
    started: mpsc::UnboundedSender<()>,
    gate: tokio::sync::Semaphore,
}
#[async_trait]
impl Tool for GatedShell {
    fn name(&self) -> &str {
        "shell"
    }
    fn schema(&self) -> serde_json::Value {
        self.shell.schema()
    }
    fn permissions(&self) -> Permissions {
        self.shell.permissions()
    }
    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult, ToolError> {
        self.shell.execute(args).await
    }
    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        let result = self.shell.execute_with_context(ctx, args).await;
        if let Some((started, gate)) = &self.after_execute {
            started.send(()).unwrap();
            gate.acquire().await.unwrap().forget();
        }
        result
    }
    fn cancel_shell_jobs(&self, run: &str) {
        self.shell.cancel_shell_jobs(run);
    }
    async fn drain_shell_jobs(&self, run: &str) -> Result<(), ToolError> {
        if self.drains.fetch_add(1, Ordering::SeqCst) == 0 {
            self.started.send(()).unwrap();
            self.gate.acquire().await.unwrap().forget();
        }
        self.shell.drain_shell_jobs(run).await
    }
    fn release_shell_jobs(&self, run: &str) -> Result<(), ToolError> {
        self.shell.release_shell_jobs(run)
    }
    fn has_running_shell_jobs(&self, run: &str) -> bool {
        self.shell.has_running_shell_jobs(run)
    }
    fn has_unobserved_shell_jobs(&self, run: &str) -> bool {
        self.shell.has_unobserved_shell_jobs(run)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_publication_waits_for_drain_and_same_id_continuation_keeps_new_context_and_job() {
    test_support::isolated_state_dir();
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("history.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let (started, mut draining) = mpsc::unbounded_channel();
    let shell = Arc::new(GatedShell {
        shell: tools::tools::Shell::new(Arc::new(sandbox::DirectSandbox::new_unchecked())),
        after_execute: None,
        drains: AtomicUsize::new(0),
        started,
        gate: tokio::sync::Semaphore::new(0),
    });
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(shell.clone()).unwrap();
    let executor = Arc::new(executor);
    let (model, mut calls) = model();
    let runtime = AgentRuntime::new(bus, executor.clone(), model)
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime.delegate_background(
        Role::Worker,
        "first generation".into(),
        RunConfig::default(),
    );
    next(&mut calls)
        .await
        .respond(text_response("first result", FinishReason::Stop));
    draining.recv().await.unwrap();
    assert_eq!(
        runtime.inspect_agent(run).unwrap().phase,
        AgentRunPhase::Running
    );
    assert!(runtime.wait(run).now_or_never().is_none());
    for event in support::drain_events(&mut events).await {
        assert!(!matches!(
            event.kind,
            event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged {
                    to: AgentRunPhase::Done | AgentRunPhase::Error,
                    ..
                } | event_bus::LifecycleEvent::BackgroundTaskCompleted { .. }
                    | event_bus::LifecycleEvent::BackgroundTaskCancelled { .. }
            )
        ));
    }
    shell.gate.add_permits(1);
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Done);
    assert_eq!(
        runtime
            .continue_goal(run, "second generation".into(), RunConfig::default())
            .unwrap(),
        run
    );
    let call = next(&mut calls).await;
    assert!(
        serde_json::to_string(&call.messages)
            .unwrap()
            .contains("second generation")
    );
    call.respond(tool_response(
        "second-start",
        "shell",
        json!({"command":"read reply", "yield_ms":0}),
    ));
    let call = next(&mut calls).await;
    let job = call.job("second-start");
    assert!(executor.has_running_shell_jobs(&run.to_string()));
    assert_eq!(
        shell.drains.load(Ordering::SeqCst),
        1,
        "old finalization cannot revisit the successor"
    );
    let saved = storage::Database::open(&config)
        .unwrap()
        .run_context(&run.to_string())
        .unwrap()
        .unwrap();
    assert!(saved.messages_json.contains("second generation"));
    assert!(
        runtime
            .restore_diagnostics(run)
            .unwrap()
            .unwrap()
            .interrupted_tool_calls
            .iter()
            .any(|c| c.call_id == "unobserved-shell-jobs")
    );
    call.respond(tool_response(
        "second-stop",
        "shell",
        json!({"action":"stop", "job_id":job, "yield_ms":1000}),
    ));
    let call = next(&mut calls).await;
    assert_eq!(
        field(&call.result("second-stop").0, "status: "),
        "cancelled"
    );
    runtime.cancel(run).unwrap();
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn more_than_retained_capacity_cancelled_runs_release_handles_and_keep_durable_uncertainty() {
    test_support::isolated_state_dir();
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("history.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let executor = executor(&bus, dir.path());
    let (model, mut calls) = model();
    let runtime = AgentRuntime::new(bus, executor.clone(), model)
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let mut previous = None;
    for index in 0..35 {
        let run = runtime.delegate_background(
            Role::Worker,
            format!("cancel generation {index}"),
            RunConfig::default(),
        );
        next(&mut calls).await.respond(tool_response(
            "start",
            "shell",
            json!({"command":"read reply", "yield_ms":0}),
        ));
        let call = next(&mut calls).await;
        let job = call.job("start");
        let number = job.strip_prefix("job-").unwrap().parse::<u64>().unwrap();
        assert!(previous.is_none_or(|previous| number > previous));
        previous = Some(number);
        assert!(!call.result("start").1, "run {index} must fit the registry");
        runtime.cancel(run).unwrap();
        assert_eq!(wait(&runtime, run).await, AgentRunPhase::Error);
        assert!(!executor.has_running_shell_jobs(&run.to_string()));
        assert!(!executor.has_unobserved_shell_jobs(&run.to_string()));
        let diagnostics = runtime.restore_diagnostics(run).unwrap().unwrap();
        assert!(!diagnostics.disk_restorable);
        assert!(
            diagnostics
                .interrupted_tool_calls
                .iter()
                .any(|c| c.call_id == "unobserved-shell-jobs" && c.may_have_side_effects)
        );
        assert!(diagnostics.history_available_with_current_authority);
        let poll = executor
            .execute(
                &ToolExecutionContext {
                    run_id: run.to_string(),
                    thread_id: None,
                    call_id: None,
                    ..Default::default()
                },
                "shell",
                "expired",
                json!({"action":"poll", "job_id":job}),
            )
            .await;
        assert!(poll.is_err(), "terminal handle must be unavailable");
        drop(call);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_terminal_snapshot_keeps_unobserved_handles_and_prior_uncertainty() {
    test_support::isolated_state_dir();
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("history.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let executor = executor(&bus, dir.path());
    let (model, mut calls) = model();
    let runtime = AgentRuntime::new(bus, executor.clone(), model)
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run = runtime.delegate_background(
        Role::Worker,
        "preserve unknown effects".into(),
        RunConfig::default(),
    );
    next(&mut calls).await.respond(tool_response(
        "start",
        "shell",
        json!({"command":"read reply", "yield_ms":0}),
    ));
    let call = next(&mut calls).await;
    assert!(!call.result("start").1);
    let before = runtime.restore_diagnostics(run).unwrap().unwrap();
    assert!(!before.disk_restorable);
    storage.close();
    runtime.cancel(run).unwrap();
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Error);
    assert!(!executor.has_running_shell_jobs(&run.to_string()));
    assert!(
        executor.has_unobserved_shell_jobs(&run.to_string()),
        "failed final persistence must not discard unknown results"
    );
    assert_eq!(runtime.restore_diagnostics(run).unwrap().unwrap(), before);
    let events = support::drain_events(&mut events).await;
    assert!(events.iter().any(|event| {
        matches!(&event.kind, event_bus::EventKind::Diagnostic(d) if d.code == "ContextSnapshotFailed")
    }));
    let reason = events
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error,
                reason,
                ..
            }) if *run_id == run.to_string() => reason.clone(),
            _ => None,
        })
        .unwrap();
    assert!(
        reason.contains("unobserved shell effects require a durable terminal snapshot"),
        "{reason}"
    );
    assert!(
        reason.contains(&storage::StorageError::WriterClosed.to_string()),
        "{reason}"
    );
    drop(call);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_job_allows_mutation_reads_and_all_continuations() {
    test_support::isolated_state_dir();
    let (_temp, root) = init_git_repo();
    let bus = Arc::new(EventBus::new(256));
    let (started, _draining) = mpsc::unbounded_channel();
    let shell = Arc::new(GatedShell {
        shell: tools::tools::Shell::new(Arc::new(sandbox::DirectSandbox::new_unchecked())),
        after_execute: None,
        drains: AtomicUsize::new(1),
        started,
        gate: tokio::sync::Semaphore::new(0),
    });
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(shell.clone()).unwrap();
    executor.register(Arc::new(tools::Read)).unwrap();
    executor.register(Arc::new(tools::Write)).unwrap();
    let executor = Arc::new(executor);
    let (model, mut calls) = model();
    let runtime = AgentRuntime::new(bus, executor.clone(), model);
    let run = runtime.delegate_background(
        Role::Worker,
        "fallback occupancy".into(),
        RunConfig::default(),
    );
    next(&mut calls).await.respond(tool_response(
        "start",
        "shell",
        json!({"command":"echo ready; read first; read second", "yield_ms":0}),
    ));
    let call = next(&mut calls).await;
    let job = call.job("start");
    assert!(job.strip_prefix("job-").unwrap().parse::<u64>().is_ok());
    assert!(executor.has_running_shell_jobs(&run.to_string()));
    call.respond(tool_response(
        "write",
        "write",
        json!({"path":root.join("README.md"), "content":"written"}),
    ));
    let call = next(&mut calls).await;
    let (result, error) = call.result("write");
    assert!(!error, "{result}");
    assert_eq!(
        std::fs::read_to_string(root.join("README.md")).unwrap(),
        "written"
    );
    assert!(executor.has_running_shell_jobs(&run.to_string()));
    call.respond(tool_response(
        "read",
        "read",
        json!({"path":root.join("README.md")}),
    ));
    let mut call = next(&mut calls).await;
    assert!(!call.result("read").1);
    for action in ["poll", "stdin", "stop"] {
        let mut input = json!({"action":action, "job_id":job, "yield_ms":0});
        if action == "poll" {
            // A poll waits for the running job to finish unless it asks for output;
            // re-reading from cursor 0 returns the retained line at once.
            input = json!({"action":action, "job_id":job, "cursor":0, "return_on":"output"});
        }
        if action == "stdin" {
            input["input"] = json!("first\n");
        }
        if action == "stop" {
            input["yield_ms"] = json!(1000);
        }
        call.respond(tool_response(action, "shell", input));
        call = next(&mut calls).await;
        assert_eq!(call.job(action), job);
        if action == "stop" {
            assert_eq!(field(&call.result(action).0, "status: "), "cancelled");
        } else {
            assert!(!call.result(action).1);
            assert!(executor.has_running_shell_jobs(&run.to_string()));
        }
    }
    call.respond(text_response("observed", FinishReason::Stop));
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Done);
}

/// The run is still the live holder of an effect nobody has observed: it is
/// listed as running and its shell job is neither observed nor torn down.
#[cfg(unix)]
fn assert_run_retained_active(runtime: &AgentRuntime, executor: &ToolExecutor, run: RunId) {
    let live = runtime
        .list_agents()
        .into_iter()
        .filter(|agent| agent.run_id == run)
        .collect::<Vec<_>>();
    assert_eq!(live.len(), 1, "the run is still registered");
    assert_eq!(live[0].phase, AgentRunPhase::Running);
    assert!(executor.has_unobserved_shell_jobs(&run.to_string()));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrecorded_shell_round_retains_active_before_and_after_finalization() {
    test_support::isolated_state_dir();
    // A store that rejects the round and terminal snapshots: the unknown effect
    // cannot be recorded, so the run stops and keeps the unobserved handle.
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("events.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let (executed, mut executing) = mpsc::unbounded_channel();
    let (started, mut draining) = mpsc::unbounded_channel();
    let shell = Arc::new(GatedShell {
        shell: tools::tools::Shell::new(Arc::new(sandbox::DirectSandbox::new_unchecked())),
        after_execute: Some((executed, tokio::sync::Semaphore::new(0))),
        drains: AtomicUsize::new(0),
        started,
        gate: tokio::sync::Semaphore::new(0),
    });
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(shell.clone()).unwrap();
    let executor = Arc::new(executor);
    let (model, mut calls) = model();
    let runtime = AgentRuntime::new(bus, executor.clone(), model)
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run =
        runtime.delegate_background(Role::Worker, "unknown effects".into(), RunConfig::default());
    next(&mut calls).await.respond(tool_response(
        "start",
        "shell",
        json!({"command":"read reply", "yield_ms":0}),
    ));
    executing.recv().await.unwrap();
    rusqlite::Connection::open(&config.db_path).unwrap().execute_batch("CREATE TRIGGER reject_snapshot BEFORE UPDATE ON run_contexts BEGIN SELECT RAISE(ABORT, 'reject round and terminal'); END;").unwrap();
    shell.after_execute.as_ref().unwrap().1.add_permits(1);
    draining.recv().await.unwrap();
    assert!(executor.has_unobserved_shell_jobs(&run.to_string()));
    // Crucial: finalization has not persisted or released anything yet.
    assert_run_retained_active(&runtime, &executor, run);
    shell.gate.add_permits(1);
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Error);
    assert!(executor.has_unobserved_shell_jobs(&run.to_string()));
    assert!(!executor.has_running_shell_jobs(&run.to_string()));
    assert!(
        calls.try_recv().is_err(),
        "no next model round after failed checkpoint"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_round_checkpoint_keeps_its_storage_error_when_shell_effects_end_the_run() {
    test_support::isolated_state_dir();
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("events.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(256));
    let mut events = bus.subscribe();
    let (executed, mut executing) = mpsc::unbounded_channel();
    let (started, mut draining) = mpsc::unbounded_channel();
    let shell = Arc::new(GatedShell {
        shell: tools::tools::Shell::new(Arc::new(sandbox::DirectSandbox::new_unchecked())),
        after_execute: Some((executed, tokio::sync::Semaphore::new(0))),
        drains: AtomicUsize::new(0),
        started,
        gate: tokio::sync::Semaphore::new(0),
    });
    let mut executor = ToolExecutor::new(bus.clone());
    executor.register(shell.clone()).unwrap();
    let executor = Arc::new(executor);
    let (model, mut calls) = model();
    let runtime = AgentRuntime::new(bus, executor.clone(), model)
        .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
    let run =
        runtime.delegate_background(Role::Worker, "unknown effects".into(), RunConfig::default());
    next(&mut calls).await.respond(tool_response(
        "start",
        "shell",
        json!({"command":"read reply", "yield_ms":0}),
    ));
    executing.recv().await.unwrap();
    // A real SQLITE_FULL for checkpoint writes only: the terminal snapshot is saved, so
    // nothing after the round meets the error again.
    rusqlite::Connection::open(&config.db_path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE full_probe(id INTEGER PRIMARY KEY AUTOINCREMENT);
             INSERT INTO full_probe(id) VALUES(9223372036854775807);
             CREATE TRIGGER disk_full BEFORE UPDATE ON run_contexts
             WHEN NEW.terminal_phase = 'Checkpoint'
             BEGIN INSERT INTO full_probe(id) VALUES(NULL); END;",
        )
        .unwrap();
    shell.after_execute.as_ref().unwrap().1.add_permits(1);
    draining.recv().await.unwrap();
    shell.gate.add_permits(1);
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Error);
    let events = support::drain_events(&mut events).await;
    let reason = events
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error,
                reason,
                ..
            }) if *run_id == run.to_string() => reason.clone(),
            _ => None,
        })
        .unwrap();
    assert!(
        reason.contains("unobserved shell effects require a durable checkpoint"),
        "{reason}"
    );
    assert!(
        reason.contains("SQLite error: database or disk is full"),
        "{reason}"
    );
    assert!(
        events.iter().any(|event| {
            matches!(&event.kind, event_bus::EventKind::Diagnostic(d)
                if d.code == "ContextCheckpointSaved")
        }),
        "the terminal snapshot was saved"
    );
    assert!(
        calls.try_recv().is_err(),
        "no next model round after failed checkpoint"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_store_rejecting_assistant_reference_is_fatal_in_round_and_finalize() {
    test_support::isolated_state_dir();
    for path in ["round", "finalize"] {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("events.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        rusqlite::Connection::open(&config.db_path).unwrap().execute_batch("CREATE TRIGGER reject_reference BEFORE INSERT ON assistant_references BEGIN SELECT RAISE(ABORT, 'mandatory reference rejected'); END;").unwrap();
        let bus = Arc::new(EventBus::new(256));
        let (executed, mut executing) = mpsc::unbounded_channel();
        let (started, mut draining) = mpsc::unbounded_channel();
        let shell = Arc::new(GatedShell {
            shell: tools::tools::Shell::new(Arc::new(sandbox::DirectSandbox::new_unchecked())),
            after_execute: Some((executed, tokio::sync::Semaphore::new(0))),
            drains: AtomicUsize::new(0),
            started,
            gate: tokio::sync::Semaphore::new(0),
        });
        let mut executor = ToolExecutor::new(bus.clone());
        executor.register(shell.clone()).unwrap();
        let executor = Arc::new(executor);
        let (model, mut calls) = model();
        let runtime = AgentRuntime::new(bus, executor.clone(), model);
        let run =
            runtime.delegate_background(Role::Worker, "late store".into(), RunConfig::default());
        let call = next(&mut calls).await;
        if path == "round" {
            runtime
                .capture_pending_reference(run, "ephemeral reference".into())
                .unwrap();
            call.respond(tool_response(
                "sync",
                "shell",
                json!({"command":"printf done", "yield_ms":1000}),
            ));
            executing.recv().await.unwrap();
        } else {
            call.respond(text_response("ephemeral reference", FinishReason::Stop));
            draining.recv().await.unwrap();
        }
        // AgentRuntime clones share the OnceLock, so this attaches to the running run.
        let runtime = runtime
            .clone()
            .with_run_store(RunStore::open(&config, storage.handle()).unwrap());
        if path == "round" {
            shell.after_execute.as_ref().unwrap().1.add_permits(1);
            draining.recv().await.unwrap();
        }
        assert!(
            !executor.has_unobserved_shell_jobs(&run.to_string()),
            "no uncertain effects to mask Q2"
        );
        shell.gate.add_permits(1);
        assert_eq!(wait(&runtime, run).await, AgentRunPhase::Error, "{path}");
        assert!(runtime.peek_pending_reference(run).unwrap().is_some());
        assert!(
            calls.try_recv().is_err(),
            "mandatory save failure must stop round"
        );
        assert!(
            storage::Database::open(&config)
                .unwrap()
                .run_context(&run.to_string())
                .unwrap()
                .is_none()
        );
    }
}
