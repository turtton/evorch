use super::*;
use tools::{Permissions, Tool, ToolError, ToolExecutionContext, ToolResult};

/// Virtual time the blocked call is held for before its child is released.
const BLOCKED_FOR: Duration = Duration::from_secs(4);

/// Drive the real shell across a virtual budget boundary. A call that blocks on
/// its child (a poll, or a start with a positive `yield_ms`) is released only
/// after proving that it remains pending beyond the budget; a start that does not
/// block first lets `unblocked_work` of virtual time pass, as agent work would.
struct ClockedShell {
    shell: tools::tools::Shell,
    release: PathBuf,
    unblocked_work: Duration,
}

impl ClockedShell {
    async fn blocked_until_released(
        &self,
        ctx: &ToolExecutionContext,
        args: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        let call = self.shell.execute_with_context(ctx, args);
        tokio::pin!(call);
        assert!(futures_util::poll!(call.as_mut()).is_pending());
        tokio::time::advance(BLOCKED_FOR).await;
        assert!(
            futures_util::poll!(call.as_mut()).is_pending(),
            "a wait on a live job must outlast the budget"
        );
        let release = self.release.clone();
        tokio::task::spawn_blocking(move || std::fs::write(release, "go\n"))
            .await
            .unwrap()
            .unwrap();
        let result = call.await?;
        assert_eq!(result.idle_wait_ms, BLOCKED_FOR.as_millis() as u64);
        Ok(result)
    }
}

#[async_trait]
impl Tool for ClockedShell {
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
        let is_start = args["action"].is_null() || args["action"] == "start";
        let yield_ms = args["yield_ms"].as_u64();
        if args["action"] == "poll" || (is_start && yield_ms.is_some_and(|ms| ms > 0)) {
            return self.blocked_until_released(ctx, args).await;
        }
        if is_start && yield_ms == Some(0) {
            tokio::time::advance(self.unblocked_work).await;
        }
        self.shell.execute_with_context(ctx, args).await
    }
    fn cancel_shell_jobs(&self, run: &str) {
        self.shell.cancel_shell_jobs(run);
    }
    async fn drain_shell_jobs(&self, run: &str) -> Result<(), ToolError> {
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

/// A worker whose elapsed budget (2 s of virtual time) is smaller than the
/// time the clocked shell lets pass. The last element keeps the repo alive.
async fn start_runtime(
    unblocked_work: Duration,
) -> (
    AgentRuntime,
    mpsc::UnboundedReceiver<Invocation>,
    RunId,
    PathBuf,
    impl Sized,
) {
    test_support::isolated_state_dir();
    let (temp, root) = init_git_repo();
    let release = root.join("release");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&release)
            .status()
            .unwrap()
            .success()
    );
    let bus = Arc::new(EventBus::new(256));
    let mut executor = ToolExecutor::with_standard_tools_in(
        bus.clone(),
        Arc::new(sandbox::DirectSandbox::new_unchecked()),
        Some(root.clone()),
    );
    executor
        .register(Arc::new(ClockedShell {
            shell: tools::tools::Shell::new(Arc::new(sandbox::DirectSandbox::new_unchecked())),
            release,
            unblocked_work,
        }))
        .unwrap();
    let (model, calls) = model();
    let runtime = AgentRuntime::new(bus, Arc::new(executor), model);
    let mut config = RunConfig::default();
    config.budget.max_elapsed =
        runtime::budget_tracker::ResourceLimit::Bounded(Duration::from_secs(2));
    let run = runtime.delegate_background(Role::Worker, "long build".into(), config);
    (runtime, calls, run, root, temp)
}

#[tokio::test(start_paused = true)]
async fn a_poll_waits_for_a_long_job_without_spending_the_elapsed_budget() {
    let _clock = paused_process_clock::hold();
    let (runtime, mut calls, run, _root, _temp) = start_runtime(Duration::ZERO).await;
    next(&mut calls).await.respond(tool_response(
        "start",
        "shell",
        json!({"command":"read value < release; printf built", "yield_ms":0}),
    ));
    let call = next(&mut calls).await;
    let job = call.job("start");
    call.respond(tool_response(
        "poll",
        "shell",
        json!({"action":"poll", "job_id":job, "yield_ms":100}),
    ));
    let call = next(&mut calls).await;
    let (result, error) = call.result("poll");
    assert!(!error, "{result}");
    assert_eq!(field(&result, "status: "), "completed");
    assert!(result.contains("built"));
    call.respond(text_response("built", FinishReason::Stop));
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Done);
}

#[tokio::test(start_paused = true)]
async fn a_start_waiting_for_its_command_does_not_spend_the_elapsed_budget() {
    let _clock = paused_process_clock::hold();
    let (runtime, mut calls, run, _root, _temp) = start_runtime(Duration::ZERO).await;
    next(&mut calls).await.respond(tool_response(
        "start",
        "shell",
        json!({"command":"read value < release; printf built", "yield_ms":60_000}),
    ));
    let call = next(&mut calls).await;
    let (result, error) = call.result("start");
    assert!(!error, "{result}");
    assert_eq!(field(&result, "status: "), "completed");
    assert!(result.contains("built"));
    call.respond(text_response("built", FinishReason::Stop));
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Done);
}

#[tokio::test(start_paused = true)]
async fn time_a_start_does_not_spend_waiting_is_still_counted() {
    let _clock = paused_process_clock::hold();
    let (runtime, mut calls, run, _root, _temp) = start_runtime(BLOCKED_FOR).await;
    next(&mut calls).await.respond(tool_response(
        "start",
        "shell",
        json!({"command":"true", "yield_ms":0}),
    ));
    assert_eq!(wait(&runtime, run).await, AgentRunPhase::Error);
    assert!(
        calls.try_recv().is_err(),
        "an exhausted budget must stop the run before another model request"
    );
}
