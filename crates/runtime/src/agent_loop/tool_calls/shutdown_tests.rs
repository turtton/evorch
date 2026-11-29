use super::*;
use event_bus::{EventBus, EventKind, ToolEvent};
use providers::{ContentBlock, Message, Role as MessageRole, ToolResultContent};
use sandbox::approval::{
    ApprovalError, ApprovalProvenance, ApprovalRegistry, ApprovalState, ApprovalWaitKind,
};
use sandbox::{ApprovalGate, ApprovalMode, ApprovalPolicy};
use serde_json::json;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use tools::{Permissions, Tool, ToolError, ToolExecutor};

async fn fence_approval<T: std::fmt::Debug>(
    registry: &Arc<ApprovalRegistry>,
    name: &str,
    call_id: &str,
    early: bool,
    work: impl Future<Output = T>,
) -> T {
    let mut changes = registry.subscribe();
    if early {
        let _ = registry.fence_for_shutdown();
        let result = work.await;
        assert!(changes.try_recv().is_err());
        return result;
    }

    tokio::pin!(work);
    let pending = tokio::select! {
        result = &mut work => panic!("completed before approval: {result:?}"),
        pending = changes.recv() => pending.unwrap(),
    };
    assert_eq!(pending.state, ApprovalState::Pending);
    assert_eq!(pending.tool_name, name);
    assert_eq!(pending.call_id, call_id);
    let _ = registry.fence_for_shutdown();
    assert_eq!(
        registry
            .resolve_presented(&pending.id.value, true, ApprovalProvenance::CLI)
            .unwrap_err(),
        ApprovalError::Shutdown,
    );
    let ended = changes.recv().await.unwrap();
    assert_eq!(ended.id, pending.id);
    assert_eq!(ended.state, ApprovalState::Shutdown);
    assert_eq!(ended.decided_by, None);
    let result = work.await;
    assert!(changes.try_recv().is_err());
    result
}

struct CountedTool {
    name: &'static str,
    scoped: bool,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for CountedTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn schema(&self) -> Value {
        json!({"type":"object"})
    }

    fn permissions(&self) -> Permissions {
        Permissions {
            network: self.scoped || self.name == "web_fetch",
            ..Permissions::read_only()
        }
    }

    fn requires_scope_gate(&self) -> bool {
        self.scoped
    }

    async fn execute(&self, _: Value) -> Result<ToolResult, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::error("actual first failure"))
    }
}

async fn run_shutdown_call(
    state: &mut LoopState,
    registry: &Arc<ApprovalRegistry>,
    name: &str,
    early: bool,
) -> Vec<ToolResultContent> {
    const ID: &str = "original-call";
    let args = json!({"url":"https://example.com/docs"});
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: ID.into(),
            name: name.into(),
            input: args.clone(),
        }],
    });
    let model = state.shared.model.clone();
    let invocation = crate::AgentInvocationContext::default();
    let work = state.execute_tools(vec![(ID.into(), name.into(), args)], &invocation, &*model);
    assert!(fence_approval(registry, name, ID, early, work).await);
    assert!(!state.context.unproven_shutdown);
    let results: Vec<_> = state
        .context
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
            } => {
                assert_eq!(tool_call_id, ID);
                assert!(is_error);
                Some(content.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    results.into_iter().next().unwrap()
}

#[tokio::test]
async fn shutdown_network_scope_gate() {
    for (name, scoped) in [("web_fetch", false), ("mcp_fixture", true)] {
        for early in [false, true] {
            let (_cancel, rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
            let (runtime, mut state) =
                super::super::delegate_cleanup_tests::started_fixture(rx).await;
            let registry = ApprovalRegistry::for_bus(&runtime.shared.bus);
            let mut events = runtime.shared.bus.subscribe();
            let calls = Arc::new(AtomicUsize::new(0));
            let mut executor = ToolExecutor::new(runtime.shared.bus.clone());
            executor
                .register(Arc::new(CountedTool {
                    name,
                    scoped,
                    calls: calls.clone(),
                }))
                .unwrap();
            executor.set_policy(
                ApprovalPolicy::standard(ApprovalMode::OnRequest)
                    .with_override(name, PolicyDecision::Ask),
            );
            state.shared.executor = Arc::new(executor);
            state.policy.capabilities.allowed_tools.insert(name.into());
            state
                .transition(event_bus::AgentRunPhase::Running, None)
                .unwrap();

            let results = run_shutdown_call(&mut state, &registry, name, early).await;
            assert_eq!(
                results,
                [ToolResultContent::Text {
                    text: crate::quiesce::LifecycleInterrupt::Shutdown
                        .result(false)
                        .into(),
                }]
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(state.context.provenance.lifecycle_receipts.len(), 1);
            assert!(
                state.context.provenance.lifecycle_receipts[0]
                    .after_dispatch
                    .is_none()
            );
            assert!(state.context.provenance.shutdown_dispatch_joins.is_empty());
            assert!(!events.drain_pending_snapshot().iter().any(|event| {
                matches!(
                    &event.kind,
                    EventKind::Tool(ToolEvent::ExecutionDenied { .. })
                )
            }));
            runtime.cancel(state.task.run_id).unwrap();
            runtime.wait(state.task.run_id).await.unwrap();
        }
    }
}

#[tokio::test]
async fn shutdown_join_binds_retry_result_to_original_provider_call() {
    let (_cancel, rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    let (runtime, mut state) = super::super::delegate_cleanup_tests::started_fixture(rx).await;
    let registry = ApprovalRegistry::for_bus(&runtime.shared.bus);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut executor = ToolExecutor::new(runtime.shared.bus.clone());
    executor
        .register(Arc::new(CountedTool {
            name: "counter",
            scoped: false,
            calls: calls.clone(),
        }))
        .unwrap();
    executor.set_policy(
        ApprovalPolicy::standard(ApprovalMode::OnFailure)
            .with_override("counter", PolicyDecision::Ask),
    );
    executor.set_approval_gate(ApprovalGate::new(
        runtime.shared.bus.clone(),
        Duration::from_secs(60),
    ));
    state.shared.executor = Arc::new(executor);
    state
        .policy
        .capabilities
        .allowed_tools
        .insert("counter".into());
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();

    let results = run_shutdown_call(&mut state, &registry, "counter", false).await;
    assert_eq!(
        results,
        [ToolResultContent::Text {
            text: format!("actual first failure\n{}", tools::result::BEFORE_RETRY),
        }]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.context.provenance.shutdown_dispatch_joins.len(), 1);
    assert_eq!(state.context.provenance.lifecycle_receipts.len(), 1);
    let receipt = &state.context.provenance.lifecycle_receipts[0];
    assert_eq!(receipt.call_id, "original-call");
    assert!(receipt.after_dispatch.is_some());
    runtime.cancel(state.task.run_id).unwrap();
    runtime.wait(state.task.run_id).await.unwrap();
}

struct TestSandbox(Arc<AtomicUsize>);

impl sandbox::Sandbox for TestSandbox {
    fn wrap(
        &self,
        command: sandbox::CommandSpec,
    ) -> Result<sandbox::WrappedCommand, sandbox::SandboxError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        sandbox::DirectSandbox::new_unchecked().wrap(command)
    }

    fn with_network_access(&self) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(Self(self.0.clone())))
    }
}

fn shell_and_file_executor(
    bus: Arc<EventBus>,
    root: &std::path::Path,
    mode: ApprovalMode,
) -> (ToolExecutor, Arc<AtomicUsize>) {
    let launches = Arc::new(AtomicUsize::new(0));
    let sandbox = Arc::new(TestSandbox(launches.clone()));
    let mut executor =
        ToolExecutor::with_standard_tools_in(bus.clone(), sandbox.clone(), Some(root.to_owned()));
    executor.set_file_boundary(&sandbox::boundary::SandboxBoundary::new(root.to_owned()));
    executor.set_policy(ApprovalPolicy::allow_all().with_override(
        "shell",
        if mode == ApprovalMode::OnFailure {
            PolicyDecision::Ask
        } else {
            PolicyDecision::AutoAllow
        },
    ));
    if mode == ApprovalMode::OnFailure {
        executor
            .set_policy(ApprovalPolicy::standard(mode).with_override("shell", PolicyDecision::Ask));
        executor.set_approval_gate(ApprovalGate::new(bus.clone(), Duration::from_secs(60)));
    }
    executor.set_shell_escalation(
        Arc::new(crate::escalation_review::SandboxEscalationGate::new(
            Arc::new(std::sync::Mutex::new((
                config::EscalationApproval::User,
                false,
            ))),
            None,
            bus,
        )),
        sandbox,
    );
    (executor, launches)
}

fn assert_shutdown(result: Result<ToolResult, ToolError>, expected: ApprovalWaitKind) {
    let ToolError::ApprovalShutdown(proof) = result.unwrap_err() else {
        panic!("expected shutdown at {expected:?}");
    };
    assert_eq!(proof.kind(), expected);
}

async fn shutdown_shell_start(access: &str, mode: ApprovalMode) {
    for early in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let bus = Arc::new(EventBus::new(32));
        let registry = ApprovalRegistry::for_bus(&bus);
        let (executor, launches) = shell_and_file_executor(bus, root.path(), mode);
        let ctx = ToolExecutionContext {
            run_id: "root".into(),
            ..Default::default()
        };
        let work = executor.execute(&ctx, "shell", "start", json!({
            "command":"printf ran > effect", "sandbox_access":access, "justification":"local fixture",
        }));
        assert_shutdown(
            fence_approval(&registry, "shell", "start", early, work).await,
            ApprovalWaitKind::ShellStart,
        );
        assert_eq!(launches.load(Ordering::SeqCst), 0);
        assert!(!root.path().join("effect").exists());
    }
}

#[tokio::test]
async fn shutdown_shell_host_escalation() {
    shutdown_shell_start("unsandboxed", ApprovalMode::Never).await;
}

#[tokio::test]
async fn shutdown_shell_network_escalation() {
    shutdown_shell_start("network", ApprovalMode::Never).await;
}

#[tokio::test]
async fn inner_shutdown_does_not_request_retry_approval() {
    shutdown_shell_start("unsandboxed", ApprovalMode::OnFailure).await;
}

#[tokio::test]
async fn shutdown_file_access_escalation() {
    for name in ["read", "write"] {
        for early in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("worktree");
            std::fs::create_dir(&root).unwrap();
            let outside = temp.path().join("outside");
            std::fs::write(&outside, "original").unwrap();
            let bus = Arc::new(EventBus::new(32));
            let registry = ApprovalRegistry::for_bus(&bus);
            let (executor, _) = shell_and_file_executor(bus, &root, ApprovalMode::Never);
            let ctx = ToolExecutionContext {
                run_id: "root".into(),
                ..Default::default()
            };
            let mut args =
                json!({"path":outside,"sandbox_access":"unsandboxed","justification":"test"});
            if name == "write" {
                args["content"] = json!("changed");
            }
            let work = executor.execute(&ctx, name, "file", args);
            assert_shutdown(
                fence_approval(&registry, name, "file", early, work).await,
                ApprovalWaitKind::FileOperation,
            );
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "original");
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_escalated_stdin_does_not_queue_bytes() {
    for early in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let bus = Arc::new(EventBus::new(32));
        let registry = ApprovalRegistry::for_bus(&bus);
        let (executor, _) = shell_and_file_executor(bus, root.path(), ApprovalMode::Never);
        let ctx = ToolExecutionContext {
            run_id: "root".into(),
            ..Default::default()
        };
        let mut changes = registry.subscribe();
        let launch = executor.execute(
            &ctx,
            "shell",
            "start",
            json!({
                "command": "IFS= read -r line && printf '%s' \"$line\" > received",
                "sandbox_access":"unsandboxed", "justification":"pipe fixture", "yield_ms":0,
            }),
        );
        tokio::pin!(launch);
        let pending = tokio::select! {
            result = &mut launch => panic!("launched before approval: {result:?}"),
            pending = changes.recv() => pending.unwrap(),
        };
        registry
            .resolve_presented(&pending.id.value, true, ApprovalProvenance::CLI)
            .unwrap();
        let started = launch.await.unwrap();
        assert!(!started.is_error, "{}", started.content);
        let handle = started.detail.unwrap()["shell_job"]["job_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let work = executor.execute(
            &ctx,
            "shell",
            "stdin",
            json!({
                "action":"stdin","job_id":handle,"input":"not delivered\n","close_stdin":true,
            }),
        );
        let result = fence_approval(&registry, "shell", "stdin", early, work).await;
        let still_running = executor.has_running_shell_jobs(&ctx.run_id);
        executor.cancel_shell_jobs(&ctx.run_id);
        executor.drain_shell_jobs(&ctx.run_id).await.unwrap();
        assert_shutdown(result, ApprovalWaitKind::ShellStdinOrClose);
        assert!(still_running);
        assert!(!root.path().join("received").exists());
    }
}
