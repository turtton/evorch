use super::*;
use runtime::quiesce::{CORE_RECOVERY_SETTINGS_REFERENCE, RecoveryRecipe, ResumePolicy};
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::{Notify, Semaphore};

const NATURAL: Duration = Duration::from_secs(2);
const FIXED_FORCE: Duration = Duration::from_secs(30);

struct HeldResponse {
    model: Model,
    requests: std::sync::atomic::AtomicUsize,
    entered: Notify,
    release: Semaphore,
}

#[async_trait::async_trait]
impl runtime::AgentModel for HeldResponse {
    fn requires_admission(&self) -> bool {
        false
    }

    fn selected_model(&self, role: runtime::Role, category: Option<&str>) -> String {
        self.model.selected_model(role, category)
    }
    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.model.checkpoint_provider_input(run)
    }
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        if self
            .requests
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
        }
        self.model.complete(invocation, role, messages, tools).await
    }
}

async fn pending() -> (
    tempfile::TempDir,
    BootstrappedHost,
    Arc<HeldResponse>,
    RunId,
    RestartCoordinator,
) {
    let model = Arc::new(HeldResponse {
        model: Model::default(),
        requests: 0.into(),
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let (dir, host) = boot_composition(model.clone(), true).await;
    let events = host.runtime.event_bus().subscribe();
    let run = host
        .runtime
        .delegate_chat(
            "thread",
            runtime::Role::Orchestrator,
            "hold the provider response".into(),
            runtime::RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    waiting(run, events).await;
    host.runtime
        .send_message(run, "hold second response".into())
        .unwrap();
    model.entered.notified().await;
    let core = RestartCoordinator::new(&host);
    (dir, host, model, run, core)
}

fn recipes(run: RunId) -> BTreeMap<RunId, RecoveryRecipe> {
    BTreeMap::from([(
        run,
        RecoveryRecipe {
            settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    )])
}

async fn wait_stage(core: &RestartCoordinator, stage: PreparationStage) {
    let mut changed = core.subscribe();
    let mut runtime_changed = core.0.runtime.subscribe_restart_state();
    loop {
        {
            let state = core.0.state.lock().unwrap();
            if state.preparation_stage == stage {
                return;
            }
            assert!(
                !matches!(
                    state.phase,
                    RestartPhase::Running | RestartPhase::FailedClosed | RestartPhase::ShuttingDown
                ),
                "ended before {stage:?} in {:?}: {:?}",
                state.phase,
                state.diagnostics.back(),
            );
        }
        tokio::select! {
            change = changed.changed() => change.unwrap(),
            change = runtime_changed.changed() => change.unwrap(),
        }
    }
}

#[tokio::test]
async fn natural_deadline_and_force_deadline_keep_the_original_inflight_provider() {
    for interrupt_on_timeout in [false, true] {
        let (_dir, mut host, model, run, core) = pending().await;
        let clock = ManualClock::pause().await;
        let id = core
            .request_planned_with_policy(
                recipes(run),
                PreparationPolicy {
                    natural_wait: NATURAL,
                    interrupt_on_timeout,
                },
            )
            .unwrap();
        wait_stage(&core, PreparationStage::SafePoints).await;
        tokio::time::advance(NATURAL + Duration::from_millis(1)).await;
        if interrupt_on_timeout {
            wait_stage(&core, PreparationStage::ForcedSafePoints).await;
            assert_eq!(core.snapshot().phase, RestartPhase::WaitingSafePoint);
            tokio::time::advance(FIXED_FORCE).await;
        }
        phase(&core, RestartPhase::Running).await;
        assert_eq!(core.0.gate.phase(), HostRestartPhase::Open);
        assert!(host.restart_producers().iter().all(|gate| gate.is_open()));
        let diagnostic = core.preparation_diagnostic(id).unwrap();
        assert_eq!(
            diagnostic.reason,
            if interrupt_on_timeout {
                PreparationFailure::InterruptDeadline
            } else {
                PreparationFailure::Deadline
            }
        );
        assert!(diagnostic.causes.iter().any(|cause| cause.run == run));
        assert!(diagnostic.retryable);
        let events = host.runtime.event_bus().subscribe();
        model.release.add_permits(1);
        waiting(run, events).await;
        assert_eq!(model.model.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop(clock);
        host.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn force_does_not_bypass_approval_or_missing_recipe() {
    let (_dir, mut host, _, run, core) = pending().await;
    let policy = PreparationPolicy {
        natural_wait: NATURAL,
        interrupt_on_timeout: true,
    };
    assert!(matches!(
        core.request_planned_with_policy(BTreeMap::new(), policy),
        Err(RuntimeError::RestartRunUnavailable { .. })
    ));
    let registry = sandbox::approval::ApprovalRegistry::for_bus(&host.runtime.event_bus());
    let pending = registry
        .register(
            sandbox::approval::ApprovalRequest {
                kind: sandbox::approval::ApprovalWaitKind::Prepared,
                run_id: &run.to_string(),
                thread_id: None,
                tool_name: "shell",
                call_id: "unapproved",
                input: None,
            },
            Duration::from_secs(300),
        )
        .unwrap();
    assert_eq!(
        core.request_planned_with_policy(recipes(run), policy)
            .unwrap_err(),
        RuntimeError::RestartRefusedByApprovals { pending: 1 }
    );
    assert_eq!(core.snapshot().phase, RestartPhase::Running);
    drop(pending);
    host.shutdown().await.unwrap();
}

#[test]
fn a_pre_combination_snapshot_target_cannot_be_used_for_capture() {
    let current = crate::handoff_description::describe().unwrap();
    assert_eq!(current.snapshot_format, 5);
    // Archive-only (2) and interruption-only (3) both lack part of the recovery state.
    for version in [1, 2, 3, 4] {
        let mut older = current.clone();
        older.snapshot_format = version;
        assert_eq!(
            older
                .require(
                    current.handoff_format,
                    current.restart_format,
                    current.snapshot_format,
                    current.schema.maximum,
                    current.protocol,
                    &current.platform
                )
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
    }
}

#[test]
fn restart_transaction_format_rejects_both_directions_before_capture() {
    let current = crate::handoff_description::describe().unwrap();
    assert_eq!(current.restart_format, 6);
    let mut previous = current.clone();
    previous.restart_format = 5;
    for (source, target) in [(&current, &previous), (&previous, &current)] {
        assert_eq!(
            target
                .require(
                    source.handoff_format,
                    source.restart_format,
                    source.snapshot_format,
                    source.schema.maximum,
                    source.protocol,
                    &source.platform,
                )
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Unsupported
        );
    }
}

#[derive(Default)]
struct HeldShell {
    model: Model,
    poll_args: Option<PollArgs>,
    second_entered: Notify,
    second_release: Notify,
    third_entered: Notify,
    third_release: Notify,
    fourth_entered: Notify,
    fourth_release: Notify,
}

#[derive(Clone, Copy)]
enum PollArgs {
    OmittedReturnOn,
    NullReturnOn,
}

#[async_trait::async_trait]
impl runtime::AgentModel for HeldShell {
    fn requires_admission(&self) -> bool {
        false
    }
    fn selected_model(&self, role: runtime::Role, hint: Option<&str>) -> String {
        self.model.selected_model(role, hint)
    }
    fn checkpoint_provider_input(&self, run: &str) -> Option<runtime::quiesce::ProviderInput> {
        self.model.checkpoint_provider_input(run)
    }
    async fn complete(
        &self,
        invocation: &runtime::AgentInvocationContext,
        role: runtime::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        match self.model.0.load(std::sync::atomic::Ordering::SeqCst) {
            1 => {
                self.second_entered.notify_one();
                self.second_release.notified().await;
            }
            2 => {
                self.third_entered.notify_one();
                self.third_release.notified().await;
            }
            3 => {
                self.fourth_entered.notify_one();
                self.fourth_release.notified().await;
            }
            _ => {}
        }
        let mut response = self
            .model
            .complete(invocation, role, messages, tools)
            .await?;
        let turn = self.model.0.load(std::sync::atomic::Ordering::SeqCst);
        if turn == 1 {
            response.message.content = vec![providers::ContentBlock::ToolUse {
                id: "held-shell".into(),
                name: "shell".into(),
                input: serde_json::json!({"command":"printf 'launch\n' >> launches; printf 'entered\n' > entered; read value < held", "yield_ms":0}),
            }];
            response.finish_reason = providers::FinishReason::ToolUse;
        } else if (self.poll_args.is_some() && turn == 2) || turn == 3 {
            let job_id = messages
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|block| {
                    let providers::ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        ..
                    } = block
                    else {
                        return None;
                    };
                    if tool_call_id != "held-shell" {
                        return None;
                    }
                    content[0]
                        .text_or_image_note()
                        .lines()
                        .find_map(|line| line.strip_prefix("shell job: "))
                        .map(str::to_owned)
                })
                .expect("the original shell result provides the handle");
            let (id, input) = if turn == 2 {
                let mut args = serde_json::json!({"action":"poll", "job_id": job_id});
                if matches!(self.poll_args, Some(PollArgs::NullReturnOn)) {
                    args["return_on"] = serde_json::Value::Null;
                }
                ("held-poll", args)
            } else {
                if self.poll_args.is_some() {
                    let requested_stop = format!("Stop shell {job_id}");
                    assert!(
                        messages.iter().any(|message| {
                            message.role == providers::Role::User
                                && message.content.iter().any(|block| {
                                    matches!(block, providers::ContentBlock::Text { text }
                                        if text == &requested_stop)
                                })
                        }),
                        "the user names the diagnosed handle when requesting the stop"
                    );
                }
                (
                    "manual-stop",
                    serde_json::json!({"action":"stop", "job_id": job_id, "yield_ms":60000}),
                )
            };
            response.message.content = vec![providers::ContentBlock::ToolUse {
                id: id.into(),
                name: "shell".into(),
                input,
            }];
            response.finish_reason = providers::FinishReason::ToolUse;
        }
        Ok(response)
    }
}

#[tokio::test]
async fn expired_shell_force_retains_the_blocker_and_manual_stop_allows_retry() {
    expired_shell_then_retry(true, None).await;
}

#[tokio::test]
async fn clean_stop_reaps_a_shell_still_running_at_the_natural_cut_without_stop() {
    use super::clean_stop::{metadata, start_chat};
    use crate::restart::clean_stop::{CleanStopOrigin, CleanStopProgress};
    use std::io::Read;

    let model = Arc::new(HeldShell::default());
    let (dir, mut host) = boot_composition(model.clone(), true).await;
    let core = RestartCoordinator::new(&host);
    for name in ["held", "entered"] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(dir.path().join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    let run = start_chat(&host, "held-job");
    let entered = dir.path().join("entered");
    tokio::task::spawn_blocking(move || {
        let mut marker = String::new();
        std::fs::File::open(entered)
            .unwrap()
            .read_to_string(&mut marker)
            .unwrap();
        assert_eq!(marker, "entered\n");
    })
    .await
    .unwrap();
    model.second_entered.notified().await;
    let meta = metadata(&host);
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta)
        .unwrap();
    operation.observe_signals(1);
    let result = operation.finished().await;
    assert!(
        matches!(result, CleanStopProgress::Sealed { .. }),
        "{result:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("launches")).unwrap(),
        "launch\n"
    );
    let storage = host.storage_config();
    let db = storage::Database::open_read_only(&storage.db_path).unwrap();
    let row = db.resume_intent(&run.to_string()).unwrap().unwrap();
    assert!(
        serde_json::from_str::<serde_json::Value>(&row.payload).unwrap()["stop_reason"].is_null()
    );
    let diagnostic: String = rusqlite::Connection::open(&storage.db_path)
        .unwrap()
        .query_row(
            "SELECT reason FROM restart_excluded_members WHERE run_id=?1",
            [run.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(diagnostic, "shell active at end of natural wait");
}

#[tokio::test]
async fn expired_stop_reaps_without_seal_or_stop() {
    use super::clean_stop::{metadata, start_chat};
    use crate::restart::clean_stop::{CleanStopOrigin, CleanStopProgress};

    let (_dir, mut host) = boot_composition(Arc::new(Model::default()), true).await;
    let core = RestartCoordinator::new(&host);
    let events = host.runtime.event_bus().subscribe();
    let run = start_chat(&host, "held-ingress");
    waiting(run, events).await;
    let held = core.0.gate.enter_admin_audit().unwrap();
    let meta = metadata(&host);
    let _clock = ManualClock::pause().await;
    let operation = core
        .request_clean_stop(&mut host, CleanStopOrigin::Internal, 0, meta.clone())
        .unwrap();
    operation.observe_signals(1);
    let mut progress = operation.subscribe();
    progress
        .wait_for(|p| *p == CleanStopProgress::Interrupted)
        .await
        .unwrap();
    tokio::time::advance(Duration::from_secs(74)).await;
    assert_eq!(*progress.borrow(), CleanStopProgress::Interrupted);
    tokio::time::advance(Duration::from_secs(2)).await;
    progress
        .wait_for(|p| *p == CleanStopProgress::Reaping)
        .await
        .unwrap();
    drop(held);
    assert!(matches!(
        operation.finished().await,
        CleanStopProgress::Unsealed { id: None, .. }
    ));
    let db = storage::Database::open_read_only(&host.storage_config().db_path).unwrap();
    assert!(db.restart_transaction(&meta.restart_id).unwrap().is_none());
    let row = db.resume_intent(&run.to_string()).unwrap().unwrap();
    assert!(
        serde_json::from_str::<serde_json::Value>(&row.payload).unwrap()["stop_reason"].is_null()
    );
}

#[tokio::test]
async fn natural_shell_timeout_retains_the_blocker_and_manual_stop_allows_retry() {
    expired_shell_then_retry(false, None).await;
}

#[tokio::test]
async fn expired_shell_poll_reports_the_control_handle_and_manual_stop_allows_retry() {
    expired_shell_then_retry(true, Some(PollArgs::OmittedReturnOn)).await;
}

#[tokio::test]
async fn natural_shell_poll_timeout_reports_the_control_handle_and_manual_stop_allows_retry() {
    expired_shell_then_retry(false, Some(PollArgs::OmittedReturnOn)).await;
}

#[tokio::test]
async fn expired_shell_poll_with_null_return_on_reports_the_handle_and_allows_retry() {
    expired_shell_then_retry(true, Some(PollArgs::NullReturnOn)).await;
}

async fn expired_shell_then_retry(force: bool, poll_args: Option<PollArgs>) {
    use std::io::Read;
    let model = Arc::new(HeldShell {
        poll_args,
        ..Default::default()
    });
    let poll = poll_args.is_some();
    let blocker_call = if poll { "held-poll" } else { "held-shell" };
    let (dir, mut host) = boot_composition(model.clone(), true).await;
    let root = dir.path().canonicalize().unwrap();
    for file in ["entered", "held"] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join(file))
                .status()
                .unwrap()
                .success()
        );
    }
    let mut events = host.runtime.event_bus().subscribe();
    let run = host
        .runtime
        .delegate_chat(
            "thread",
            runtime::Role::Worker,
            "hold shell".into(),
            runtime::RunConfig {
                project_root: Some(root.clone()),
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let entered = root.join("entered");
    tokio::task::spawn_blocking(move || {
        let mut input = String::new();
        std::fs::File::open(entered)
            .unwrap()
            .read_to_string(&mut input)
            .unwrap();
        assert_eq!(input, "entered\n");
    })
    .await
    .unwrap();
    // This job already returned its continuing handle before the attempt.
    loop {
        if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Tool(event_bus::ToolEvent::ToolCompleted { call_id, .. }) if call_id == "held-shell")
        {
            break;
        }
    }
    model.second_entered.notified().await;
    let core = RestartCoordinator::new(&host);
    let clock = ManualClock::pause().await;
    let id = core
        .request_planned_with_policy(
            recipes(run),
            PreparationPolicy {
                natural_wait: NATURAL,
                interrupt_on_timeout: force,
            },
        )
        .unwrap();
    wait_stage(&core, PreparationStage::SafePoints).await;
    let mut changed = host.runtime.subscribe_restart_state();
    if force || poll {
        model.second_release.notify_one();
    }
    if poll {
        loop {
            if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Tool(event_bus::ToolEvent::ToolStarted { call_id, .. }) if call_id == blocker_call)
            {
                break;
            }
        }
    }
    loop {
        if host.runtime.restart_blockers().iter().any(|blocker| {
            blocker.run == run
                && blocker
                    .uninterruptible_tool
                    .as_ref()
                    .is_some_and(|tool| tool.call_id == blocker_call)
        }) {
            break;
        }
        changed.changed().await.unwrap();
    }
    tokio::time::advance(NATURAL + Duration::from_millis(1)).await;
    if force {
        wait_stage(&core, PreparationStage::ForcedSafePoints).await;
        tokio::time::advance(FIXED_FORCE).await;
    }
    phase(&core, RestartPhase::Running).await;
    let diagnostic = core.preparation_diagnostic(id).unwrap();
    assert_eq!(
        diagnostic.reason,
        if force {
            PreparationFailure::InterruptDeadline
        } else {
            PreparationFailure::Deadline
        }
    );
    let cause = diagnostic
        .causes
        .iter()
        .find(|cause| cause.run == run)
        .unwrap();
    let tool = cause.uninterruptible_tool.as_ref().unwrap();
    assert_eq!((&*tool.call_id, &*tool.tool_name), (blocker_call, "shell"));
    assert!(tool.reason().contains("all shell descendants"));
    let handle = tool
        .job_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .expect("the retained shell blocker identifies its job");

    drop(clock);
    if !force && !poll {
        // At expiry the job was still running in the background while this
        // response was in flight, with no chance for a safe-point callback.
        model.second_release.notify_one();
    }
    if poll {
        assert!(handle.starts_with("job-"));
        host.runtime
            .send_user_input(run, format!("Stop shell {handle}"), None)
            .unwrap();
    }
    // The reopened loop resumed normally, not by replaying the shell call.
    model.third_entered.notified().await;
    model.third_release.notify_one();
    model.fourth_entered.notified().await;
    let retry = core.request_planned(recipes(run)).unwrap();
    assert_ne!(retry, id);
    wait_stage(&core, PreparationStage::SafePoints).await;
    model.fourth_release.notify_one();
    core.wait_sealed(retry).await.unwrap();
    let context = host.runtime.run_context_view(run).unwrap().unwrap();
    let shell_results = context
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            providers::ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "held-shell" => Some(content),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(shell_results.len(), 1);
    assert_eq!(
        context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| matches!(b, providers::ContentBlock::ToolResult { tool_call_id, content, .. } if tool_call_id == "manual-stop" && content[0].text_or_image_note().contains("status: cancelled")))
            .count(),
        1
    );
    assert!(
        !shell_results[0][0]
            .text_or_image_note()
            .contains("Interrupted by restart")
    );
    if poll {
        let poll_results: Vec<_> = context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                providers::ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } if tool_call_id == "held-poll" => Some(content[0].text_or_image_note()),
                _ => None,
            })
            .collect();
        assert_eq!(poll_results.len(), 1);
        assert!(
            poll_results[0].contains("A message arrived, so this wait ended.")
                && poll_results[0].contains("action:poll with job_id:"),
            "{}",
            poll_results[0]
        );
        assert_eq!(core.preparation_diagnostic(id).unwrap(), diagnostic);
    }
    assert_eq!(
        std::fs::read_to_string(root.join("launches")).unwrap(),
        "launch\n"
    );
    core.cancel(retry).unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_cancelled_quiesce_keeps_the_background_shell_history_and_one_launch() {
    cancelled_quiesce_keeps_the_shell_history(None).await;
}

#[tokio::test]
async fn a_cancelled_quiesce_keeps_the_poll_wake_guidance_after_user_input() {
    cancelled_quiesce_keeps_the_shell_history(Some(PollArgs::OmittedReturnOn)).await;
}

#[tokio::test]
async fn a_cancelled_quiesce_keeps_the_poll_wake_guidance_with_a_null_return_on() {
    cancelled_quiesce_keeps_the_shell_history(Some(PollArgs::NullReturnOn)).await;
}

async fn cancelled_quiesce_keeps_the_shell_history(poll_args: Option<PollArgs>) {
    use super::host_quiesce::HostQuiesce;
    use std::io::Read;
    let model = Arc::new(HeldShell {
        poll_args,
        ..Default::default()
    });
    let poll = poll_args.is_some();
    let blocker_call = if poll { "held-poll" } else { "held-shell" };
    let (dir, mut host) = boot_composition(model.clone(), true).await;
    let root = dir.path().canonicalize().unwrap();
    for file in ["entered", "held"] {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(root.join(file))
                .status()
                .unwrap()
                .success()
        );
    }
    let mut events = host.runtime.event_bus().subscribe();
    let run = host
        .runtime
        .delegate_chat(
            "thread",
            runtime::Role::Worker,
            "hold shell".into(),
            runtime::RunConfig {
                project_root: Some(root.clone()),
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let entered = root.join("entered");
    tokio::task::spawn_blocking(move || {
        let mut input = String::new();
        std::fs::File::open(entered)
            .unwrap()
            .read_to_string(&mut input)
            .unwrap();
        assert_eq!(input, "entered\n");
    })
    .await
    .unwrap();
    // This job already returned its continuing handle before the attempt.
    loop {
        if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Tool(event_bus::ToolEvent::ToolCompleted { call_id, .. }) if call_id == "held-shell")
        {
            break;
        }
    }
    model.second_entered.notified().await;

    let gate = host.host.lock().unwrap().service().restart_gate();
    let first = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 1).unwrap();
    let mut changed = host.runtime.subscribe_restart_state();
    if poll {
        model.second_release.notify_one();
        loop {
            if matches!(events.recv().await.unwrap().kind, event_bus::EventKind::Tool(event_bus::ToolEvent::ToolStarted { call_id, .. }) if call_id == blocker_call)
            {
                break;
            }
        }
    }
    let tool = loop {
        let found = host
            .runtime
            .restart_blockers()
            .into_iter()
            .filter(|blocker| blocker.run == run)
            .filter_map(|blocker| blocker.uninterruptible_tool)
            .find(|tool| tool.call_id == blocker_call);
        if let Some(tool) = found {
            break tool;
        }
        changed.changed().await.unwrap();
    };
    assert_eq!((&*tool.call_id, &*tool.tool_name), (blocker_call, "shell"));
    assert!(tool.reason().contains("all shell descendants"));
    let handle = tool
        .job_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .expect("the retained shell blocker identifies its job");

    let first_attempt = first.attempt.clone();
    first.cancel().unwrap();
    assert_eq!(gate.phase(), HostRestartPhase::Open);
    if poll {
        assert!(handle.starts_with("job-"));
        host.runtime
            .send_user_input(run, format!("Stop shell {handle}"), None)
            .unwrap();
    } else {
        // The job is still running in the background while this response is in
        // flight, with no chance for a safe-point callback.
        model.second_release.notify_one();
    }
    // The reopened loop resumed normally, not by replaying the shell call.
    model.third_entered.notified().await;
    model.third_release.notify_one();
    model.fourth_entered.notified().await;
    let next = HostQuiesce::begin(&host.runtime, &gate, host.restart_producers(), 2).unwrap();
    assert!(next.attempt.generation() > first_attempt.generation());
    model.fourth_release.notify_one();
    next.sealing().await.unwrap();
    let proof = next.seal().await.unwrap();
    proof.validate(&host.runtime).unwrap();
    let context = host.runtime.run_context_view(run).unwrap().unwrap();
    let shell_results = context
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            providers::ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } if tool_call_id == "held-shell" => Some(content),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(shell_results.len(), 1);
    assert_eq!(
        context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter(|b| matches!(b, providers::ContentBlock::ToolResult { tool_call_id, content, .. } if tool_call_id == "manual-stop" && content[0].text_or_image_note().contains("status: cancelled")))
            .count(),
        1
    );
    assert!(
        !shell_results[0][0]
            .text_or_image_note()
            .contains("Interrupted by restart")
    );
    if poll {
        let poll_results: Vec<_> = context
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                providers::ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } if tool_call_id == "held-poll" => Some(content[0].text_or_image_note()),
                _ => None,
            })
            .collect();
        assert_eq!(poll_results.len(), 1);
        assert!(
            poll_results[0].contains("A message arrived, so this wait ended.")
                && poll_results[0].contains("action:poll with job_id:"),
            "{}",
            poll_results[0]
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.join("launches")).unwrap(),
        "launch\n"
    );
    drop(proof);
    next.cancel().unwrap();
    host.shutdown().await.unwrap();
}
