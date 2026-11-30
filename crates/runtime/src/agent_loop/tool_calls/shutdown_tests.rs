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
    extra_bytes: usize,
}

const FIRST_FAILURE: &str = "actual first failure";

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
        Ok(ToolResult::error(format!(
            "{FIRST_FAILURE}{}",
            "a".repeat(self.extra_bytes)
        )))
    }
}

async fn run_shutdown_call(
    state: &mut LoopState,
    registry: &Arc<ApprovalRegistry>,
    name: &str,
    early: bool,
) -> Vec<ToolResultContent> {
    const ID: &str = "original-call";
    let model = state.shared.model.clone();
    let invocation = crate::AgentInvocationContext::default();
    let batch = provider_batch(state, ID, name, [json!({"url":"https://example.com/docs"})]);
    let work = state.execute_tools(batch, &invocation, &*model);
    assert!(fence_approval(registry, name, ID, early, work).await);
    assert!(!state.context.unproven_shutdown);
    let results = call_results(state, ID);
    assert_eq!(results.len(), 1);
    results.into_iter().next().unwrap()
}

fn provider_batch(
    state: &mut LoopState,
    id: &str,
    name: &str,
    args: impl IntoIterator<Item = Value>,
) -> Vec<(String, String, Value)> {
    let calls: Vec<_> = args
        .into_iter()
        .map(|input| (id.to_owned(), name.to_owned(), input))
        .collect();
    state.context.push_assistant(Message {
        role: MessageRole::Assistant,
        content: calls
            .iter()
            .cloned()
            .map(|(id, name, input)| ContentBlock::ToolUse { id, name, input })
            .collect(),
    });
    calls
}

fn call_results(state: &LoopState, id: &str) -> Vec<Vec<ToolResultContent>> {
    state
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
                assert_eq!(tool_call_id, id);
                assert!(is_error);
                Some(content.clone())
            }
            _ => None,
        })
        .collect()
}

fn install_counted_tool(
    state: &mut LoopState,
    name: &'static str,
    scoped: bool,
    mode: ApprovalMode,
    extra_bytes: usize,
) -> Arc<AtomicUsize> {
    let bus = state.shared.bus.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut executor = ToolExecutor::new(bus.clone());
    executor
        .register(Arc::new(CountedTool {
            name,
            scoped,
            calls: calls.clone(),
            extra_bytes,
        }))
        .unwrap();
    executor.set_policy(ApprovalPolicy::standard(mode).with_override(name, PolicyDecision::Ask));
    executor.set_approval_gate(ApprovalGate::new(bus, Duration::from_secs(60)));
    state.shared.executor = Arc::new(executor);
    state.policy.capabilities.allowed_tools.insert(name.into());
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    calls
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
            let calls = install_counted_tool(&mut state, name, scoped, ApprovalMode::OnRequest, 0);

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
async fn shutdown_duplicate_tool_use_id_before_dispatch_does_not_issue_receipts() {
    let (_cancel, rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    let (runtime, mut state) = super::super::delegate_cleanup_tests::started_fixture(rx).await;
    let registry = ApprovalRegistry::for_bus(&runtime.shared.bus);
    let name = "web_fetch";
    let calls = install_counted_tool(&mut state, name, false, ApprovalMode::OnRequest, 0);
    let batch = provider_batch(
        &mut state,
        "same-id",
        name,
        [
            json!({"url":"https://example.com/docs"}),
            json!({"url":"https://example.com/other"}),
        ],
    );
    let model = state.shared.model.clone();
    let invocation = crate::AgentInvocationContext::default();
    let work = state.execute_tools(batch, &invocation, &*model);
    assert!(fence_approval(&registry, name, "same-id", false, work).await);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(call_results(&state, "same-id").len(), 2);
    assert!(state.context.provenance.lifecycle_receipts.is_empty());
    assert!(state.context.provenance.shutdown_dispatch_joins.is_empty());
    assert!(state.context.unproven_shutdown);
    runtime.cancel(state.task.run_id).unwrap();
    runtime.wait(state.task.run_id).await.unwrap();
}

async fn assert_joined_retry(extra_bytes: usize) -> Vec<ToolResultContent> {
    let (_cancel, rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    let (runtime, mut state) = super::super::delegate_cleanup_tests::started_fixture(rx).await;
    let registry = ApprovalRegistry::for_bus(&runtime.shared.bus);
    let calls = install_counted_tool(
        &mut state,
        "counter",
        false,
        ApprovalMode::OnFailure,
        extra_bytes,
    );

    let results = run_shutdown_call(&mut state, &registry, "counter", false).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.context.provenance.shutdown_dispatch_joins.len(), 1);
    assert_eq!(state.context.provenance.lifecycle_receipts.len(), 1);
    let receipt = &state.context.provenance.lifecycle_receipts[0];
    assert_eq!(receipt.call_id, "original-call");
    assert!(receipt.after_dispatch.is_some());
    assert!(crate::restore::persist_checkpoint(&state).is_ok());
    runtime.cancel(state.task.run_id).unwrap();
    runtime.wait(state.task.run_id).await.unwrap();
    results
}

#[tokio::test]
async fn shutdown_join_binds_retry_result_to_original_provider_call() {
    assert_eq!(
        assert_joined_retry(0).await,
        [ToolResultContent::Text {
            text: format!("actual first failure\n{}", tools::result::BEFORE_RETRY),
        }]
    );
}

#[tokio::test]
async fn retry_shutdown_notice_survives_capture_limit_in_provider_result() {
    let results = assert_joined_retry(tools::output::CAPTURE_BYTES + 8192).await;
    let [ToolResultContent::Text { text }] = results.as_slice() else {
        panic!("expected bounded preview and notice in the original call result");
    };
    assert!(text.len() <= tools::output::PREVIEW_BYTES + 2048);
    assert!(text.lines().any(|line| line == tools::result::BEFORE_RETRY));
    let artifact = tools::output::artifact_reference(text).expect("capture artifact");
    assert!(artifact.contains("prefix only: capture limit reached"));
    let captured = take_artifact(artifact);
    assert_eq!(captured.len(), tools::output::CAPTURE_BYTES);
    assert!(captured.starts_with(FIRST_FAILURE));
    assert!(!captured.contains(tools::result::BEFORE_RETRY));
}

#[tokio::test]
async fn retry_shutdown_notice_overflow_captures_the_complete_first_result() {
    let limit = tools::output::PREVIEW_BYTES + 2048;
    let notice = tools::result::BEFORE_RETRY;
    let extra = limit - FIRST_FAILURE.len() - notice.len() - 1;
    // With the newline and notice, the first case exactly fits. One extra
    // byte in the first result must trigger capture, not silently trim it.
    for (extra, should_capture) in [(extra, false), (extra + 1, true)] {
        let original = format!("{FIRST_FAILURE}{}", "a".repeat(extra));
        let results = assert_joined_retry(extra).await;
        let [ToolResultContent::Text { text }] = results.as_slice() else {
            panic!("expected one result for the original call");
        };
        assert!(text.len() <= limit);
        assert!(text.lines().any(|line| line == notice));
        if should_capture {
            let artifact = tools::output::artifact_reference(text).expect("full output artifact");
            assert_eq!(take_artifact(artifact), original);
        } else {
            assert_eq!(text, &format!("{original}\n{notice}"));
        }
    }
}

fn take_artifact(artifact: &str) -> String {
    let path = artifact
        .strip_prefix("[Output artifact: ")
        .unwrap()
        .split("; captured ")
        .next()
        .unwrap();
    let captured = std::fs::read_to_string(path).unwrap();
    std::fs::remove_file(path).unwrap();
    captured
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

async fn assert_shell_shutdown_evidence(duplicate: bool) {
    let root = tempfile::tempdir().unwrap();
    let (_cancel, rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    let (runtime, mut state) = super::super::delegate_cleanup_tests::started_fixture(rx).await;
    let registry = ApprovalRegistry::for_bus(&runtime.shared.bus);
    let (executor, launches) =
        shell_and_file_executor(runtime.shared.bus.clone(), root.path(), ApprovalMode::Never);
    state.shared.executor = Arc::new(executor);
    state
        .policy
        .capabilities
        .allowed_tools
        .insert("shell".into());
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    let first_args = json!({
        "action":null, "command":"printf ran > effect",
        "sandbox_access":"network", "justification":"local fixture",
    });
    let mut args = vec![first_args.clone()];
    if duplicate {
        let mut other = first_args.clone();
        other["command"] = json!("printf other > effect");
        args.push(other);
    }
    let calls = provider_batch(&mut state, "same-id", "shell", args);
    let model = state.shared.model.clone();
    let invocation = crate::AgentInvocationContext::default();
    let work = state.execute_tools(calls, &invocation, &*model);
    assert!(fence_approval(&registry, "shell", "same-id", false, work).await);
    assert_eq!(launches.load(Ordering::SeqCst), 0);
    assert!(!root.path().join("effect").exists());
    assert_eq!(state.context.unproven_shutdown, duplicate);
    let provenance = &state.context.provenance;
    assert_eq!(
        provenance.shutdown_dispatch_joins.len(),
        usize::from(!duplicate)
    );
    assert_eq!(provenance.lifecycle_receipts.len(), usize::from(!duplicate));
    if !duplicate {
        assert!(provenance.lifecycle_receipts[0].after_dispatch.is_some());
        let saved = crate::restore::persist_checkpoint(&state).expect("validate joined wave");
        assert!(!matches!(
            saved,
            crate::checkpoint::SnapshotReference::None {
                reason: crate::checkpoint::SnapshotNoneReason::Skipped
            }
        ));
    }
    assert_eq!(
        call_results(&state, "same-id").len(),
        1 + usize::from(duplicate)
    );
    assert!(
        state
            .context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|block| {
                matches!(block, ContentBlock::ToolUse { input, .. } if input == &first_args)
            })
    );
    runtime.cancel(state.task.run_id).unwrap();
    runtime.wait(state.task.run_id).await.unwrap();
}

#[tokio::test]
async fn shutdown_shell_null_action_issues_a_verified_start_join() {
    assert_shell_shutdown_evidence(false).await;
}

#[tokio::test]
async fn shutdown_duplicate_tool_use_id_does_not_issue_join_evidence() {
    assert_shell_shutdown_evidence(true).await;
}

#[tokio::test]
async fn shutdown_inside_approved_shell_retry_preserves_first_failure_without_evidence() {
    let root = tempfile::tempdir().unwrap();
    let (_cancel, rx) = tokio::sync::watch::channel(crate::RunInterrupt::None);
    let (runtime, mut state) = super::super::delegate_cleanup_tests::started_fixture(rx).await;
    let registry = ApprovalRegistry::for_bus(&runtime.shared.bus);
    let (executor, launches) = shell_and_file_executor(
        runtime.shared.bus.clone(),
        root.path(),
        ApprovalMode::OnFailure,
    );
    state.shared.executor = Arc::new(executor);
    state
        .policy
        .capabilities
        .allowed_tools
        .insert("shell".into());
    state
        .transition(event_bus::AgentRunPhase::Running, None)
        .unwrap();
    let calls = provider_batch(
        &mut state,
        "retry",
        "shell",
        [json!({
            "command":"printf 'first shell failure\\n'; exit 7",
            "sandbox_access":"network", "justification":"local fixture",
        })],
    );
    let model = state.shared.model.clone();
    let invocation = crate::AgentInvocationContext::default();
    let mut changes = registry.subscribe();
    {
        let work = state.execute_tools(calls, &invocation, &*model);
        tokio::pin!(work);
        let decide = async {
            for (expected_launches, approve) in [(0, true), (1, true), (1, false)] {
                let pending = loop {
                    let update = changes.recv().await.unwrap();
                    if update.state == ApprovalState::Pending {
                        break update;
                    }
                    assert_eq!(update.state, ApprovalState::Approved);
                };
                assert_eq!(pending.call_id, "retry");
                assert_eq!(launches.load(Ordering::SeqCst), expected_launches);
                if approve {
                    registry
                        .resolve_presented(&pending.id.value, true, ApprovalProvenance::CLI)
                        .unwrap();
                } else {
                    let _ = registry.fence_for_shutdown();
                }
            }
        };
        tokio::select! {
            result = &mut work => panic!("completed before the retry's escalation wait: {result:?}"),
            () = decide => {}
        }
        assert!(work.await);
    }
    assert_eq!(launches.load(Ordering::SeqCst), 1);
    let results = call_results(&state, "retry");
    let [content] = results.as_slice() else {
        panic!("expected exactly one result");
    };
    let [ToolResultContent::Text { text }] = content.as_slice() else {
        panic!("expected shell text");
    };
    assert!(text.contains("first shell failure"));
    assert!(text.lines().any(|line| line == tools::result::DURING_RETRY));
    assert!(state.context.unproven_shutdown);
    assert!(state.context.provenance.lifecycle_receipts.is_empty());
    assert!(state.context.provenance.shutdown_dispatch_joins.is_empty());
    assert!(crate::restore::persist_checkpoint(&state).is_err());
    runtime.cancel(state.task.run_id).unwrap();
    runtime.wait(state.task.run_id).await.unwrap();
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
