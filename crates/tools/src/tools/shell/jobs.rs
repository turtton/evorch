//! Bounded, owner-scoped shell jobs. Handles never survive process restart and
//! never replay a command.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use event_bus::{Event, EventBus, ToolEvent};
use sandbox::{Sandbox, exec::ShellLaunch};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot, watch};

use super::io_failed;
use crate::output::PREVIEW_BYTES;
use crate::tools::shell_escalation::{
    EscalationDecision, PinnedEnv, ShellAccess, ShellEscalationGate,
};
use crate::{Progress, ToolError, ToolExecutionContext, ToolResult};

#[cfg(test)]
mod handle_tests;
mod observation;
mod output;
mod process;
#[cfg(all(test, target_os = "linux"))]
mod process_tests;
#[cfg(unix)]
#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod wait_tests;
use output::LiveOutput;
use process::{run_pipe, run_pty};

const MAX_RUNNING: usize = 8;
const MAX_RETAINED: usize = 32;
const MAX_INPUT_BYTES: usize = 16 * 1024;
/// Start and poll may wait long; stdin and stop stay short.
pub(super) const MAX_WAIT_YIELD_MS: u64 = 30 * 60 * 1000;
pub(super) const MAX_CONTROL_YIELD_MS: u64 = 60_000;
pub(super) const AUTO_YIELD_MS: u64 = 10_000;
/// How long one poll waits for the job or input unless `max_wait_ms` says
/// otherwise. It never limits the job itself.
pub(super) const DEFAULT_POLL_MAX_WAIT_MS: u64 = 30 * 60 * 1000;
/// A shorter limit would end a poll before it counts as having waited, so a
/// repeated poll of a quiet job would look stalled.
pub(super) const MIN_POLL_MAX_WAIT_MS: u64 = 100;
const DEFAULT_TIMEOUT_MS: u64 = 60 * 60 * 1000;
// Lines of output a poll that hit its wait limit shows.
const LIMIT_TAIL_LINES: usize = 8;
// A poll that blocked at least this long waited for the job rather than
// immediately re-reading an unchanged result.
const MEANINGFUL_WAIT: Duration = Duration::from_millis(MIN_POLL_MAX_WAIT_MS);
// Live output events are display-only, so batching keeps the bus quiet
// without affecting what polls observe.
const OUTPUT_EVENT_INTERVAL: Duration = Duration::from_millis(250);
const OUTPUT_EVENT_BYTES: usize = 32 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ControlArgs {
    pub action: String,
    pub job_id: String,
    // Omitted continues after the output already returned; explicit re-reads.
    pub cursor: Option<u64>,
    pub yield_ms: Option<u64>,
    // Poll only: the longest this one poll blocks.
    pub max_wait_ms: Option<u64>,
    #[serde(default)]
    pub return_on: ReturnOn,
    pub input: Option<String>,
    #[serde(default)]
    pub close_stdin: bool,
    // Executor may inject cwd. It never changes an existing job's workspace.
    pub cwd: Option<String>,
}

impl ControlArgs {
    fn validate_poll(&self) -> Result<(), ToolError> {
        if self.input.is_some() || self.close_stdin {
            return Err(invalid("poll does not accept input or close_stdin"));
        }
        if self.max_wait_ms.is_some_and(|ms| ms < MIN_POLL_MAX_WAIT_MS) {
            return Err(invalid(&format!(
                "max_wait_ms must be at least {MIN_POLL_MAX_WAIT_MS}"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReturnOn {
    #[default]
    Completion,
    Output,
}

pub(super) struct JobLaunch {
    pub wrapped: ShellLaunch,
    pub interactive: bool,
    pub timeout_ms: Option<u64>,
    pub yield_ms: Option<u64>,
    pub escalated: Option<EscalatedInput>,
    /// The exact environment of a gate-pinned launch, applied in place of any inherited one.
    pub pinned_env: Option<PinnedEnv>,
    pub sandbox: Arc<dyn Sandbox>,
    pub cpu: Option<sandbox::ShellCpuPlacement>,
}

pub(super) struct EscalatedInput {
    pub gate: Arc<dyn ShellEscalationGate>,
    pub command: String,
    pub justification: String,
    pub cwd: Option<std::path::PathBuf>,
    pub workspace_root: Option<std::path::PathBuf>,
    pub access: ShellAccess,
}

pub(super) struct JobRegistry {
    pub(super) ledger: RwLock<Option<sandbox::ledger::SpawnLedger>>,
    changes: watch::Sender<u64>,
    // Writers hold jobs across updates to both indexes. Lock order is jobs →
    // by_handle → allocator → job state; handle-only readers never lock jobs.
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    allocator: crate::shell_handles::HandleAllocator,
    by_handle: Mutex<HashMap<String, Arc<Job>>>,
    events: RwLock<Option<Arc<EventBus>>>,
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self {
            ledger: RwLock::default(),
            jobs: Mutex::default(),
            allocator: Default::default(),
            by_handle: Mutex::default(),
            events: RwLock::default(),
            changes: watch::channel(0).0,
        }
    }
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        for job in self
            .jobs
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            job.cancel_now();
        }
    }
}

/// What ended one start or poll wait.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PollEnd {
    /// The job finished, or retained output reached the cursor.
    Reached,
    /// Input for the run arrived: a user message or one from its parent.
    Input,
    /// The wait's time limit elapsed first.
    Limit,
}

/// Tells the model why a wait ended early and how to wait again. A message
/// never carries its text here; the run delivers it in its next request.
fn message_arrived_notice(handle: &str, stdin_closed: bool) -> String {
    let stdin = if stdin_closed {
        " Stdin is closed."
    } else {
        ""
    };
    format!(
        "A message arrived, so this wait ended. The command continues in the background and was not restarted.{stdin} To wait again, use action:poll with job_id:{handle}.\n"
    )
}

struct Input {
    bytes: Vec<u8>,
    close: bool,
    result: oneshot::Sender<Result<(), String>>,
}

struct Job {
    id: String,
    handle: String,
    owner: String,
    call_id: Option<String>,
    thread: Option<String>,
    synchronous: bool,
    /// Publishes live output although no handle is exposed: a command started inside
    /// `run_js` is waited for to its end, yet its card shows the output as it arrives.
    stream_output: bool,
    timeout_ms: Option<u64>,
    ledger: Option<sandbox::ledger::SpawnLedger>,
    state: Mutex<State>,
    teardown: Arc<std::sync::atomic::AtomicBool>,
    changed: watch::Sender<u64>,
    registry_changes: watch::Sender<u64>,
    cancel: watch::Sender<bool>,
    input: mpsc::Sender<Input>,
    escalated: Option<EscalatedInput>,
}

struct State {
    output: LiveOutput,
    final_result: Option<Result<ToolResult, ToolError>>,
    exposed: bool,
    completion: Option<Completion>,
    // Process end on the event bus monotonic clock; unset when no process end was confirmed.
    ended_at: Option<Duration>,
    teardown: Teardown,
    observed: bool,
    completion_notified: bool,
    artifact: Option<serde_json::Value>,
    artifact_notice: Option<(String, bool)>,
    // Stops the job's process group from any thread; it signals nothing once
    // the job's supervisor has reaped the group leader.
    process: Option<JobGroup>,
    sandbox: Option<Arc<dyn Sandbox>>,
    // Highest cursor any response returned; omitted control cursors resume here.
    delivered_cursor: u64,
    // Output end and status of the last response, to tell a changed job from
    // an identical re-read.
    last_seen: Option<(u64, &'static str)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Teardown {
    Unconfirmed,
    NotStarted,
    Confirmed,
}

#[derive(Clone)]
struct Completion {
    status: &'static str,
    exit_code: Option<i32>,
    error: Option<String>,
}

impl JobRegistry {
    pub(super) fn reserve_handles(&self, next: u64) -> Result<(), ToolError> {
        self.allocator.reserve(next)
    }

    pub(super) fn set_event_bus(&self, bus: Arc<EventBus>) {
        *self
            .events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bus);
    }

    pub(super) async fn start(
        &self,
        ctx: &ToolExecutionContext,
        launch: JobLaunch,
    ) -> Result<ToolResult, ToolError> {
        let JobLaunch {
            wrapped,
            interactive,
            timeout_ms,
            yield_ms,
            escalated,
            pinned_env,
            sandbox,
            cpu,
        } = launch;
        if interactive && pinned_env.is_some() {
            return Err(ToolError::InvalidArgs {
                detail: "a pinned environment cannot start an interactive job".into(),
            });
        }
        let synchronous = yield_ms.is_none();
        if let Some(ms) = yield_ms {
            validate_yield(ms, "start")?;
        }
        let auto_yield = ctx.shell_wait_policy == crate::executor::ShellWaitPolicy::AutoYield;
        let timeout_ms = launch_timeout_ms(timeout_ms, synchronous, auto_yield);
        #[cfg(windows)]
        let timeout_ms = if matches!(&wrapped, ShellLaunch::PublicRead(_)) {
            Some(public_read_timeout_ms(timeout_ms))
        } else {
            timeout_ms
        };
        let started = tokio::time::Instant::now();
        // Created before the job exists and held for the whole wait: creating it
        // reserves input that is already pending for the next request.
        let input_wake = (auto_yield && yield_ms != Some(0))
            .then(|| ctx.shell_input.as_ref().map(|input| input.wait_for_input()))
            .flatten();
        let (cancel, cancel_rx) = watch::channel(false);
        let (input, input_rx) = mpsc::channel(4);
        let (changed, _) = watch::channel(0);
        let job = {
            let ledger = self
                .ledger
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            #[cfg(windows)]
            if let ShellLaunch::PublicRead(read) = &wrapped
                && (!ledger.as_ref().is_some_and(|owner| read.belongs_to(owner))
                    || !escalated.as_ref().is_some_and(|approved| {
                        approved.access == ShellAccess::Network
                            && read.matches_review(&approved.command)
                    })
                    || pinned_env.is_some()
                    || interactive)
            {
                return Err(invalid(
                    "A reviewed HTTPS read requires its own network approval and run ledger",
                ));
            }
            let admission =
                sandbox::ledger::SpawnLedger::admit_optional(ledger.as_ref()).map_err(io_failed)?;
            let job = {
                let mut jobs = self
                    .jobs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if jobs.values().filter(|job| job.running()).count() >= MAX_RUNNING {
                    return Ok(capacity_error(&jobs, ctx, true));
                }
                let mut by_handle = self
                    .by_handle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if jobs.len() >= MAX_RETAINED {
                    let removable = jobs
                        .iter()
                        .filter(|(_, job)| job.can_evict())
                        .map(|(id, _)| id.clone())
                        .min();
                    if let Some(id) = removable {
                        if let Some(removed) = jobs.remove(&id) {
                            by_handle.remove(&removed.handle);
                        }
                    } else {
                        return Ok(capacity_error(&jobs, ctx, false));
                    }
                }
                let handle = format!("job-{}", self.allocator.allocate()?);
                let job = Arc::new(Job {
                    id: uuid::Uuid::new_v4().to_string(),
                    handle,
                    owner: ctx.run_id.clone(),
                    call_id: ctx.call_id.clone(),
                    thread: ctx.thread_id.clone(),
                    synchronous,
                    ledger: ledger.clone(),
                    stream_output: ctx.parent_call_id.is_some(),
                    timeout_ms,
                    state: Mutex::new(State {
                        output: LiveOutput::new(synchronous),
                        final_result: None,
                        exposed: !synchronous,
                        completion: None,
                        ended_at: None,
                        teardown: Teardown::Unconfirmed,
                        observed: false,
                        completion_notified: false,
                        artifact: None,
                        artifact_notice: None,
                        process: None,
                        sandbox: Some(sandbox),
                        delivered_cursor: 0,
                        last_seen: None,
                    }),
                    teardown: Arc::default(),
                    changed,
                    registry_changes: self.changes.clone(),
                    cancel,
                    input,
                    escalated,
                });
                jobs.insert(job.id.clone(), Arc::clone(&job));
                by_handle.insert(job.handle.clone(), Arc::clone(&job));
                job
            };
            self.changes
                .send_modify(|revision| *revision = revision.wrapping_add(1));
            let timeout = timeout_ms.map(Duration::from_millis);
            let worker = Arc::clone(&job);
            // The registry owns cancellation; the task owns the process and reaping.
            admission.spawn_worker("shell-supervisor", async move {
                let completion = if interactive {
                    run_pty(wrapped, &worker, input_rx, cancel_rx, timeout, cpu).await
                } else {
                    run_pipe(
                        wrapped,
                        pinned_env.as_ref(),
                        &worker,
                        input_rx,
                        cancel_rx,
                        timeout,
                        cpu,
                    )
                    .await
                };
                match completion {
                    Ok(completion) => {
                        worker.confirm_teardown();
                        worker.complete(completion);
                    }
                    Err(error) => {
                        worker
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .final_result = Some(Err(error.clone()));
                        worker.complete(Completion {
                            status: "failed",
                            exit_code: None,
                            error: Some(error.to_string()),
                        });
                    }
                }
            });
            let events = self
                .events
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(bus) = events {
                admission.spawn_worker("shell-output", forward_output(Arc::clone(&job), bus));
            }
            job
        };
        // Cancelling the starting tool before the handle is delivered must not
        // orphan its process. Later control calls do not own process lifetime.
        let mut launch = LaunchGuard {
            job: Arc::clone(&job),
            delivered: false,
        };
        // Time this call spent blocked on the child (or on host input). It is
        // reported as idle so the elapsed budget excludes it, exactly like a poll.
        let (waited, ended) = if yield_ms == Some(0) {
            (Duration::ZERO, PollEnd::Reached)
        } else if let Some(ms) = yield_ms {
            job.wait_for_event(None, input_wake, Duration::from_millis(ms))
                .await
        } else if ctx.shell_wait_policy == crate::executor::ShellWaitPolicy::UntilTerminal {
            let waiting = tokio::time::Instant::now();
            job.until_terminal().await;
            (waiting.elapsed(), PollEnd::Reached)
        } else {
            // The ten seconds run from the start of the call, not from here.
            let remaining = Duration::from_millis(AUTO_YIELD_MS).saturating_sub(started.elapsed());
            job.wait_for_event(None, input_wake, remaining).await
        };
        let idle_wait_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
        // Linearize terminal-vs-handoff under one state lock. Completion that
        // won this lock returns the legacy synchronous result; otherwise the
        // continuing handle is exposed and snapshotted atomically.
        let outcome = {
            let mut state = job
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if synchronous && state.completion.is_some() {
                state.observed = true;
                job.observation_changed();
                state
                    .final_result
                    .take()
                    .expect("synchronous completion is finalized once")
                    .map(|mut result| {
                        result.idle_wait_ms = idle_wait_ms;
                        result
                    })
            } else {
                state.exposed = true;
                // Whether the job runs is decided here, under the lock that
                // snapshots it, so the notice never contradicts the status.
                let running = state.completion.is_none();
                let (mut result, _) = job.snapshot_locked(&mut state, 0, false, None, true);
                match ended {
                    PollEnd::Limit if synchronous && running => {
                        result.content.push_str(&format!("\nStill running after 10000 ms; control returned automatically. The command was not restarted. Stdin is closed. Continue with shell action:poll, job_id:{} (it waits until the command finishes, at most 30 minutes by default), or action:stop to cancel. The ten-second boundary releases this shell wait; other tools may still delay the next model request.\n", job.handle));
                    }
                    PollEnd::Input if running => {
                        result.content.push_str(&format!(
                            "\n{}",
                            message_arrived_notice(&job.handle, synchronous)
                        ));
                    }
                    _ => {}
                }
                // Wake event forwarding only once a continuing handle is
                // exposed. Short synchronous results must not create GUI jobs.
                job.changed
                    .send_modify(|version| *version = version.wrapping_add(1));
                launch.delivered = true;
                result.idle_wait_ms = idle_wait_ms;
                return Ok(result);
            }
        };
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut handles = self
            .by_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Pre-launch failure is safe to drain, but it cannot supply the
        // supervisor receipt required by scratch snapshots. Keep the
        // terminal record visible until normal release or capacity eviction.
        if job.teardown.load(std::sync::atomic::Ordering::Acquire) {
            jobs.remove(&job.id);
            handles.remove(&job.handle);
        }
        launch.delivered = true;
        outcome
    }

    pub(super) async fn control(
        &self,
        ctx: &ToolExecutionContext,
        args: ControlArgs,
    ) -> Result<ToolResult, ToolError> {
        // Poll ignores yield_ms: it waits for the job (or, with return_on:output,
        // its output) or for new input, so an unfinished job never costs a turn.
        let yield_ms = match args.action.as_str() {
            "poll" => None,
            _ => Some(args.yield_ms.unwrap_or(0)),
        };
        if let Some(ms) = yield_ms {
            validate_yield(ms, &args.action)?;
        }
        if args.action != "poll" && args.return_on != ReturnOn::Completion {
            return Err(invalid("return_on is only supported for poll"));
        }
        if args.action != "poll" && args.max_wait_ms.is_some() {
            return Err(invalid("max_wait_ms is only supported for poll"));
        }
        let _ = args.cwd; // Existing jobs retain their original wrapped command.
        let job = self.owned_job(ctx, &args.job_id)?;
        match args.action.as_str() {
            "poll" => args.validate_poll()?,
            "stop" => {
                if args.input.is_some() || args.close_stdin {
                    return Err(invalid("stop does not accept input or close_stdin"));
                }
                job.cancel_now();
            }
            "stdin" => {
                let input = args.input.unwrap_or_default();
                if input.len() > MAX_INPUT_BYTES {
                    return Err(invalid("stdin input exceeds 16 KiB"));
                }
                if !job.running() {
                    return Err(invalid("cannot write stdin to a finished shell job"));
                }
                // Approval for launching a program is not approval for arbitrary
                // future commands fed to an unsandboxed interactive interpreter.
                if let Some(escalated) = &job.escalated {
                    #[cfg(windows)]
                    if escalated.access == ShellAccess::Network {
                        return Err(invalid("A reviewed HTTPS read has no stdin"));
                    }
                    let command = format!(
                        "{}\n[stdin continuation; close_stdin={}]\n{}",
                        escalated.command, args.close_stdin, input
                    );
                    let decision = escalated
                        .gate
                        .decide_execution(
                            ctx,
                            &command,
                            &escalated.justification,
                            crate::tools::shell_escalation::ShellExecutionContext {
                                cwd: escalated.cwd.as_deref(),
                                workspace_root: escalated.workspace_root.as_deref(),
                                access: escalated.access,
                                operation:
                                    crate::tools::shell_escalation::ShellOperation::StdinOrClose,
                            },
                        )
                        .await;
                    match decision {
                        EscalationDecision::Approve => {}
                        EscalationDecision::Shutdown(shutdown) => return Err(shutdown.into()),
                        decision @ (EscalationDecision::Deny { .. }
                        | EscalationDecision::Suspended { .. }) => {
                            let (reason, guidance) = decision.denial().expect("denial");
                            return Ok(ToolResult::error(format!("{reason}\n{guidance}")));
                        }
                    }
                }
                let (result, received) = oneshot::channel();
                job.input
                    .try_send(Input {
                        bytes: input.into_bytes(),
                        close: args.close_stdin,
                        result,
                    })
                    .map_err(|_| invalid("shell stdin is closed or busy; input was not queued"))?;
                match tokio::time::timeout(Duration::from_secs(5), received).await {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(error))) => return Err(io_failed(error)),
                    Ok(Err(_)) => {
                        return Err(io_failed(
                            "shell stdin closed before acknowledgement; do not replay input without checking output",
                        ));
                    }
                    Err(_) => {
                        return Err(io_failed(
                            "shell stdin acknowledgement timed out; input may have been written; check output before retrying",
                        ));
                    }
                }
            }
            _ => return Err(invalid("shell action must be start, poll, stdin, or stop")),
        }
        let cursor = args.cursor.unwrap_or_else(|| job.delivered_cursor());
        let output_cursor =
            (args.action == "stdin" || args.return_on == ReturnOn::Output).then_some(cursor);
        let (waited, end) = match yield_ms {
            Some(ms) => (job.wait(ms, output_cursor).await, PollEnd::Reached),
            None => {
                let limit =
                    Duration::from_millis(args.max_wait_ms.unwrap_or(DEFAULT_POLL_MAX_WAIT_MS));
                job.wait_for_event(
                    output_cursor,
                    ctx.shell_input.as_ref().map(|input| input.wait_for_input()),
                    limit,
                )
                .await
            }
        };
        let interrupted = end == PollEnd::Input;
        let (mut result, changed, limit_reached, running) = job.snapshot_after_poll(
            cursor,
            args.action == "poll"
                && args.cursor.is_none()
                && args.return_on == ReturnOn::Completion
                && interrupted,
            end == PollEnd::Limit,
        );
        if args.action == "poll" {
            if interrupted && running {
                result
                    .content
                    .push_str(&format!("\n{}", message_arrived_notice(&job.handle, false)));
            }
            if limit_reached {
                result.content.push_str(&format!(
                    "\nPoll wait limit reached after {} ms; the command is still running and was not stopped. Only the last {LIMIT_TAIL_LINES} lines of its output are shown above; omit cursor, or pass the returned cursor, to continue with the output not yet shown. Poll again to keep waiting, or action:stop to cancel.\n",
                    waited.as_millis()
                ));
            }
            result.progress = Some(if changed || interrupted || waited >= MEANINGFUL_WAIT {
                Progress::Advanced
            } else {
                Progress::Stalled
            });
            result.idle_wait_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
        }
        Ok(result)
    }

    pub(super) async fn wait(
        &self,
        ctx: &ToolExecutionContext,
        job_id: &str,
    ) -> Result<(), ToolError> {
        let job = self.owned_job(ctx, job_id)?;
        // Subscribe before checking completion so finishing during registration
        // cannot be missed. An already completed job returns immediately.
        let mut changed = job.changed.subscribe();
        while job.running() {
            changed.changed().await.map_err(|_| {
                io_failed("shell job completion signal closed before process teardown")
            })?;
        }
        Ok(())
    }

    fn owned_job(&self, ctx: &ToolExecutionContext, handle: &str) -> Result<Arc<Job>, ToolError> {
        self.by_handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(handle)
            .filter(|job| job.owner == ctx.run_id && job.thread == ctx.thread_id).cloned()
            .ok_or_else(|| invalid("shell job is unavailable for this run (expired, restarted, or a different owner); commands are never automatically replayed"))
    }

    pub(super) fn running_poll_handle(
        &self,
        ctx: &ToolExecutionContext,
        args: &ControlArgs,
    ) -> Option<String> {
        if args.action != "poll" {
            return None;
        }
        args.validate_poll().ok()?;
        let job = self.owned_job(ctx, &args.job_id).ok()?;
        job.running().then(|| job.handle.clone())
    }

    pub(super) fn cancel(&self, run_id: &str) {
        for job in self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|job| job.owner == run_id)
        {
            job.cancel_now();
        }
    }
    pub(super) async fn drain(&self, run_id: &str) -> Result<(), ToolError> {
        self.drain_where(|job| job.owner == run_id).await
    }

    /// Stops the jobs a `run_js` call started (their call ids are
    /// `<parent>/<n>`) and waits for their processes to be gone. The run's other
    /// jobs are left alone.
    pub(super) async fn drain_children(
        &self,
        run_id: &str,
        parent_call_id: &str,
    ) -> Result<(), ToolError> {
        let prefix = format!("{parent_call_id}/");
        self.drain_where(|job| {
            job.owner == run_id
                && job
                    .call_id
                    .as_deref()
                    .is_some_and(|call_id| call_id.starts_with(&prefix))
        })
        .await
    }

    /// Acknowledges the outcome of the finished jobs of the `run_js` call `parent_call_id`
    /// whose child call numbers are `seqs`: the call's result named exactly these as cut
    /// off and possibly partly run, and it is in the history. A job that is still running,
    /// or whose number was not named, stays unobserved.
    pub(super) fn observe_children(&self, run_id: &str, parent_call_id: &str, seqs: &[u32]) {
        let wanted: Vec<String> = seqs
            .iter()
            .map(|seq| format!("{parent_call_id}/{seq}"))
            .collect();
        for job in self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|job| {
                job.owner == run_id
                    && job
                        .call_id
                        .as_deref()
                        .is_some_and(|call_id| wanted.iter().any(|wanted| wanted == call_id))
            })
        {
            let mut state = job
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.completion.is_some() && !state.observed {
                state.observed = true;
                job.observation_changed();
            }
        }
    }

    /// One line per job of the run that is running or whose result nobody has read,
    /// naming it as the model can: its handle (a command started inside `run_js`
    /// has none it can poll) and what state it is in.
    pub(super) fn unobserved_summaries(&self, run_id: &str) -> Vec<String> {
        let mut lines: Vec<String> = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|job| job.owner == run_id && job.unobserved())
            .map(|job| {
                let state = job
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let status = state
                    .completion
                    .as_ref()
                    .map_or("running", |completion| completion.status);
                let status = if state.completion.is_some() {
                    format!("{status}, result not read")
                } else {
                    status.to_owned()
                };
                if state.exposed {
                    format!("{} ({status})", job.handle)
                } else {
                    format!(
                        "{} ({status}; started by a program, not pollable)",
                        job.handle
                    )
                }
            })
            .collect();
        lines.sort();
        lines
    }

    async fn drain_where(&self, selected: impl Fn(&Job) -> bool) -> Result<(), ToolError> {
        let jobs: Vec<_> = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|job| selected(job))
            .cloned()
            .collect();
        for job in &jobs {
            job.cancel_now();
        }
        for _ in 0..2 {
            let waited = tokio::time::timeout(Duration::from_secs(5), async {
                for job in &jobs {
                    let mut changed = job.changed.subscribe();
                    while job.running() {
                        if changed.changed().await.is_err() {
                            break;
                        }
                    }
                }
            })
            .await;
            if waited.is_ok() && jobs.iter().all(|job| !job.running()) {
                if jobs.iter().any(|job| {
                    job.state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .teardown
                        == Teardown::Unconfirmed
                }) {
                    return Err(io_failed(
                        "shell process teardown is unconfirmed; do not clean up the workspace",
                    ));
                }
                return Ok(());
            }
            for job in &jobs {
                job.cancel_now();
            }
        }
        Err(io_failed(
            "shell jobs did not terminate after process-group kill; do not clean up the workspace",
        ))
    }

    pub(super) fn release(&self, run_id: &str) -> Result<(), ToolError> {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if jobs
            .values()
            .any(|job| job.owner == run_id && job.running())
        {
            return Err(io_failed(
                "cannot release shell handles before process teardown",
            ));
        }
        let mut by_handle = self
            .by_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        jobs.retain(|_, job| {
            if job.owner == run_id {
                by_handle.remove(&job.handle);
                false
            } else {
                true
            }
        });
        self.changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
        Ok(())
    }

    pub(super) fn running(&self, run_id: &str) -> bool {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|job| job.owner == run_id && job.running())
    }
    pub(super) fn unobserved(&self, run_id: &str) -> bool {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .any(|job| job.owner == run_id && job.unobserved())
    }

    pub(super) fn take_notifications(&self, run_id: &str) -> Vec<String> {
        let jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut notices = Vec::new();
        for job in jobs.values().filter(|job| job.owner == run_id) {
            let mut state = job
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.exposed || state.observed || state.completion_notified {
                continue;
            }
            if let Some(done) = &state.completion {
                let mut notice = format!(
                    "Shell job completed: {}\nstatus: {}\n",
                    job.handle, done.status
                );
                if let Some(code) = done.exit_code {
                    notice.push_str(&format!("exit_code: {code}\n"));
                }
                notice.push_str("Use shell action poll with this job_id to retrieve its output before finishing.");
                notices.push((job.handle.clone(), notice));
                state.completion_notified = true;
            }
        }
        notices.sort_by(|a, b| a.0.cmp(&b.0));
        notices.into_iter().map(|(_, notice)| notice).collect()
    }
}

fn capacity_error(
    jobs: &HashMap<String, Arc<Job>>,
    ctx: &ToolExecutionContext,
    running: bool,
) -> ToolResult {
    let mut visible: Vec<_> = jobs
        .values()
        .filter(|job| job.owner == ctx.run_id && job.thread == ctx.thread_id)
        .collect();
    visible.retain(|job| {
        let state = job
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if running {
            state.completion.is_none()
        } else {
            state.completion.is_some() && !state.observed
        }
    });
    visible.sort_by(|a, b| a.handle.cmp(&b.handle));
    let mut message = if running {
        format!(
            "Command not started: running shell job capacity reached ({MAX_RUNNING}/{MAX_RUNNING})."
        )
    } else {
        format!(
            "Command not started: shell result capacity reached ({MAX_RETAINED}/{MAX_RETAINED})."
        )
    };
    if visible.is_empty() {
        message.push_str(if running {
            " No running jobs capable of freeing this slot are visible to this owner; another owner must finish or stop its running jobs."
        } else {
            " No finished, unobserved results are visible to this owner. Running jobs must reach terminal and their outcomes must be observed, possibly by another owner, before retrying."
        });
    } else {
        for job in visible.into_iter().take(3) {
            if running {
                message.push_str(&format!(" Poll your running {} until it finishes, or stop it and observe its terminal outcome before retrying.", job.handle));
            } else {
                message.push_str(&format!(" Poll your finished, unobserved {} to observe its outcome and free retained capacity before retrying.", job.handle));
            }
        }
    }
    ToolResult::error(message)
}

fn invalid(detail: &str) -> ToolError {
    ToolError::InvalidArgs {
        detail: detail.into(),
    }
}
/// Lifetime of a started command. A model start may become a continuing job that
/// polls wait on until it ends, so it gets the same default as an explicit-yield
/// job. The elapsed budget excludes those waits (ADR 0042), so this limit is what
/// stops a hung command; only a direct synchronous call has none.
fn launch_timeout_ms(requested: Option<u64>, synchronous: bool, auto_yield: bool) -> Option<u64> {
    requested.or((!synchronous || auto_yield).then_some(DEFAULT_TIMEOUT_MS))
}

#[cfg(any(windows, test))]
fn public_read_timeout_ms(requested: Option<u64>) -> u64 {
    const MAX: u64 = 60_000;
    requested.unwrap_or(MAX).min(MAX)
}

#[test]
fn public_read_timeout_is_shared_by_the_job_and_its_receipt() {
    for (requested, expected) in [(None, 60_000), (Some(5), 5), (Some(150_000), 60_000)] {
        for (synchronous, auto_yield) in [(true, false), (true, true), (false, false)] {
            let budget = launch_timeout_ms(requested, synchronous, auto_yield);
            assert_eq!(public_read_timeout_ms(budget), expected);
        }
    }
}

pub(super) fn validate_yield(ms: u64, action: &str) -> Result<(), ToolError> {
    let max_ms = if matches!(action, "start" | "poll") {
        MAX_WAIT_YIELD_MS
    } else {
        MAX_CONTROL_YIELD_MS
    };
    if ms > max_ms {
        Err(invalid(&format!(
            "yield_ms must be between 0 and {max_ms} for {action}"
        )))
    } else {
        Ok(())
    }
}
/// Publishes redacted live output until the job completes. Observers get their
/// own copy; polls keep reading from their cursor and still own observation.
async fn forward_output(job: Arc<Job>, bus: Arc<EventBus>) {
    let mut changed = job.changed.subscribe();
    let mut sent = 0;
    loop {
        let exposed = {
            let state = job
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let visible = state.exposed || job.stream_output;
            if !visible && state.completion.is_some() {
                return;
            }
            visible
        };
        if !exposed {
            if changed.changed().await.is_err() {
                return;
            }
            continue;
        }
        loop {
            let (offset, chunk, completion, ended_at) = job.output_since(sent);
            sent = offset + chunk.len() as u64;
            // A finished job stops writing, so its last event is the one that
            // reaches the end of its output.
            let done = completion.is_some() && sent == job.output_end();
            if chunk.is_empty() && !done {
                break;
            }
            bus.emit(Event::new(ToolEvent::ShellJobOutput {
                job_uid: Some(job.id.clone()),
                job_id: job.handle.clone(),
                call_id: job.call_id.clone(),
                run_id: Some(job.owner.clone()),
                offset,
                chunk,
                status: completion
                    .as_ref()
                    .map_or("running", |done| done.status)
                    .to_owned(),
                exit_code: completion.and_then(|done| done.exit_code),
                ended_at,
            }));
            if done {
                return;
            }
        }
        if changed.changed().await.is_err() {
            return;
        }
        tokio::time::sleep(OUTPUT_EVENT_INTERVAL).await;
    }
}

struct LaunchGuard {
    job: Arc<Job>,
    delivered: bool,
}
/// Typed stop capabilities for pipe and PTY jobs.
#[derive(Clone)]
enum JobGroup {
    Owned(sandbox::owned::OwnedGroup),
    Pty(sandbox::owned::OwnedGroup),
}
impl JobGroup {
    fn kill(&self) {
        match self {
            Self::Owned(group) => drop(group.kill()),
            Self::Pty(group) => drop(group.kill()),
        }
    }
    /// The group's leader is no longer reserved: the reap retired the handle.
    #[cfg(all(test, target_os = "linux"))]
    fn retired(&self) -> bool {
        match self {
            Self::Owned(group) => group.id().is_none(),
            Self::Pty(group) => group.id().is_none(),
        }
    }
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        if !self.delivered {
            self.job.cancel_now();
        }
    }
}

impl Job {
    fn launch_failed(&self, program: &str, error: std::io::Error) -> ToolError {
        if !sandbox::owned::launch_cleanup_unconfirmed(&error) {
            // Safe to drain; not a teardown receipt for an acknowledged result.
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .teardown = Teardown::NotStarted;
        }
        ToolError::spawn_failed(program, error)
    }

    fn confirm_teardown(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .teardown = Teardown::Confirmed;
    }

    // Only under capacity pressure may an observed, known pre-launch
    // failure be evicted without a teardown receipt. An uncertain
    // retirement is never a candidate.
    fn can_evict(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.observed && state.completion.is_some() && state.teardown != Teardown::Unconfirmed
    }
    fn cancel_now(&self) {
        self.cancel.send_replace(true);
        let group = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .process
            .clone();
        // Signalled outside the state lock: a guard-owned group's control
        // channel has its own lock.
        if let Some(group) = group {
            group.kill();
        }
    }
    fn register_process(&self, group: Option<JobGroup>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .process = group;
        let cancelled = *self.cancel.borrow();
        if cancelled {
            self.cancel_now();
        }
    }
    fn running(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completion
            .is_none()
    }
    fn unobserved(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.completion.is_none() || !state.observed
    }

    fn push(&self, stream: usize, bytes: &[u8]) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .output
            .push(stream, bytes);
        self.changed
            .send_modify(|version| *version = version.wrapping_add(1));
    }
    /// Records when the process was confirmed gone, once. Output draining and
    /// the completion that follow it must not move the end later.
    fn mark_exited(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ended_at
            .get_or_insert(event_bus::EventMeta::now().monotonic);
    }
    fn complete(&self, completion: Completion) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.output.flush(0);
        state.output.flush(1);
        let capture = state.output.take_capture();
        let result = if self.synchronous {
            super::shell_result(
                capture,
                completion.exit_code.unwrap_or(-1),
                (completion.status == "timed_out")
                    .then_some(self.timeout_ms)
                    .flatten(),
            )
        } else {
            capture.finish()
        };
        state.artifact_notice = crate::output::artifact_reference(&result.content)
            .map(|notice| (notice.to_owned(), result.has_agent_redactions()));
        state.artifact = result.detail.clone();
        if self.synchronous && state.final_result.is_none() {
            state.final_result = Some(Ok(result));
        }
        state.completion = Some(completion);
        if state.teardown == Teardown::Confirmed {
            self.teardown
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.observation_changed();
        state.process = None;
        state.sandbox = None;
        drop(state);
        self.changed
            .send_modify(|version| *version = version.wrapping_add(1));
    }
    async fn until_terminal(&self) {
        let mut changed = self.changed.subscribe();
        while self.running() {
            if changed.changed().await.is_err() {
                break;
            }
        }
    }
    fn delivered_cursor(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delivered_cursor
    }
    /// Whether the job finished or, with an output cursor, retained output
    /// beyond it.
    fn reached(&self, output_cursor: Option<u64>) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.completion.is_some()
            || output_cursor
                .is_some_and(|cursor| state.output.offset + state.output.text.len() as u64 > cursor)
    }
    /// Resolves once [`Self::reached`] holds. Subscribes before checking state.
    async fn until_reached(&self, output_cursor: Option<u64>) {
        let mut changed = self.changed.subscribe();
        while !self.reached(output_cursor) {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }
    // Keep one deadline across output notifications. Start/stop wait for
    // teardown; stdin yields on retained output beyond its cursor. Returns how
    // long the call blocked.
    async fn wait(&self, ms: u64, output_cursor: Option<u64>) -> Duration {
        if ms == 0 {
            return Duration::ZERO;
        }
        let started = tokio::time::Instant::now();
        let _ = tokio::time::timeout(Duration::from_millis(ms), self.until_reached(output_cursor))
            .await;
        started.elapsed()
    }
    /// Waits at most `limit` for [`Self::reached`] or for `input` to resolve. The
    /// job wins a tie with input. Returns how long the call blocked and what
    /// ended it. The limit only ends the wait; the job keeps running. `input`
    /// is created once by the caller and consumes nothing.
    async fn wait_for_event(
        &self,
        output_cursor: Option<u64>,
        input: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
        limit: Duration,
    ) -> (Duration, PollEnd) {
        let started = tokio::time::Instant::now();
        let waiting = async {
            match input {
                Some(input) => {
                    tokio::select! {
                        biased;
                        () = self.until_reached(output_cursor) => PollEnd::Reached,
                        () = input => if self.reached(output_cursor) {
                            PollEnd::Reached
                        } else {
                            PollEnd::Input
                        },
                    }
                }
                None => {
                    self.until_reached(output_cursor).await;
                    PollEnd::Reached
                }
            }
        };
        let end = tokio::time::timeout(limit, waiting)
            .await
            .unwrap_or(PollEnd::Limit);
        (started.elapsed(), end)
    }
    /// Retained output from `cursor` (or the oldest retained byte), bounded to
    /// one event, with the completion observed under the same lock.
    fn output_since(&self, cursor: u64) -> (u64, String, Option<Completion>, Option<Duration>) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let output = &state.output;
        let offset = cursor.max(output.offset);
        let mut start = usize::try_from(offset - output.offset)
            .unwrap_or(usize::MAX)
            .min(output.text.len());
        while !output.text.is_char_boundary(start) {
            start += 1;
        }
        let mut end = start
            .saturating_add(OUTPUT_EVENT_BYTES)
            .min(output.text.len());
        while !output.text.is_char_boundary(end) {
            end -= 1;
        }
        (
            output.offset + start as u64,
            output.text[start..end].to_owned(),
            state.completion.clone(),
            state.completion.as_ref().and(state.ended_at),
        )
    }

    fn output_end(&self) -> u64 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.output.offset + state.output.text.len() as u64
    }

    /// Output from `cursor` and the job status, plus whether this response
    /// shows output or a status not shown by previous responses for this job.
    #[cfg(test)]
    fn snapshot(&self, cursor: u64) -> (ToolResult, bool) {
        let (result, changed, _, _) = self.snapshot_after_poll(cursor, false, false);
        (result, changed)
    }
    /// The snapshot a control call returns after waiting. A poll that ended at
    /// its wait limit while the job still runs shows only the retained log's
    /// last [`LIMIT_TAIL_LINES`] lines, whatever the cursor, and leaves the
    /// delivered cursor alone so ordinary paging still returns everything not
    /// yet seen. The third value says whether that limit tail was used; the
    /// fourth whether the job was still running. Both are decided under the same
    /// lock as the status in the result. With `tail_if_running`, a job that
    /// still runs shows the bounded tail.
    fn snapshot_after_poll(
        &self,
        cursor: u64,
        tail_if_running: bool,
        at_limit: bool,
    ) -> (ToolResult, bool, bool, bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let running = state.completion.is_none();
        if at_limit && running {
            let text = &state.output.text;
            let mut start = text.len().saturating_sub(PREVIEW_BYTES / 2);
            while !text.is_char_boundary(start) {
                start += 1;
            }
            if let Some((index, _)) = text[start..]
                .match_indices('\n')
                .rev()
                .nth(LIMIT_TAIL_LINES)
            {
                start += index + 1;
            }
            let tail_start = state.output.offset + start as u64;
            let (result, changed) =
                self.snapshot_locked(&mut state, cursor, false, Some(tail_start), false);
            return (result, changed, true, true);
        }
        let (result, changed) =
            self.snapshot_locked(&mut state, cursor, tail_if_running && running, None, true);
        (result, changed, false, running)
    }
    fn snapshot_locked(
        &self,
        state: &mut State,
        cursor: u64,
        prefer_tail: bool,
        // Shows the log from this offset instead of paging from `cursor`. The
        // returned cursor stays the paging position, so a short tail never
        // skips output the caller has not seen.
        tail_start: Option<u64>,
        acknowledge: bool,
    ) -> (ToolResult, bool) {
        // A kill/drain alone is not an observed outcome. Only a terminal tool
        // response acknowledges the potentially partial filesystem effects.
        if acknowledge && state.completion.is_some() && !state.observed {
            state.observed = true;
            self.observation_changed();
        }
        let output = &state.output;
        let available_from = output.offset;
        let total = output.offset + output.text.len() as u64;
        let mut start = cursor
            .clamp(available_from, total)
            .saturating_sub(available_from) as usize;
        if let Some(tail_start) = tail_start {
            start = tail_start
                .clamp(available_from, total)
                .saturating_sub(available_from) as usize;
        }
        if prefer_tail {
            start = start.max(output.text.len().saturating_sub(PREVIEW_BYTES / 2));
            while !output.text.is_char_boundary(start) {
                start += 1;
            }
            if let Some((index, _)) = output.text[start..].match_indices('\n').rev().nth(199) {
                start += index + 1;
            }
        }
        while !output.text.is_char_boundary(start) {
            start += 1;
        }
        let skipped = available_from + start as u64 > cursor;
        let mut end = (start + PREVIEW_BYTES / 2).min(output.text.len());
        while !output.text.is_char_boundary(end) {
            end -= 1;
        }
        if let Some((index, _)) = output.text[start..end].match_indices('\n').nth(200) {
            end = start + index + 1;
        }
        let shown_end = available_from + end as u64;
        let next_cursor = if tail_start.is_some() {
            cursor.clamp(available_from, total)
        } else {
            shown_end
        };
        let completion = state.completion.as_ref();
        let status = completion.map_or("running", |done| done.status);
        let exit_code = completion.and_then(|done| done.exit_code);
        let mut content = format!(
            "shell job: {}\nstatus: {status}\ncursor: {next_cursor}\n",
            self.handle
        );
        if skipped {
            content.push_str(
                "[Earlier live output omitted or expired; re-read an explicit cursor, or use the output artifact after completion.]\n",
            );
        }
        if let Some(code) = exit_code {
            content.push_str(&format!("exit_code: {code}\n"));
        }
        if let Some(error) = completion.and_then(|done| done.error.as_deref()) {
            content.push_str(&format!("{error}\n"));
        }
        content.push_str(&output.text[start..end]);
        if let Some((notice, _)) = &state.artifact_notice {
            content.push('\n');
            content.push_str(notice);
        }
        let mut result = ToolResult::success(content).with_detail(serde_json::json!({
            "shell_job": {"job_id": self.handle, "job_uid": self.id, "run_id": self.owner, "status": status, "exit_code": exit_code, "cursor": next_cursor, "available_from": available_from, "output_end": total, "has_more": next_cursor < total, "output_gap": skipped, "recoverable_after_restart": false},
            "output_artifact": state.artifact.as_ref().and_then(|value| value.get("output_artifact"))
        }));
        result.is_error = matches!(status, "failed" | "timed_out" | "cancelled");
        result.note_agent_redactions(
            output.redacted_in(available_from + start as u64, shown_end)
                || state
                    .artifact_notice
                    .as_ref()
                    .is_some_and(|(_, redacted)| *redacted),
        );
        let seen = Some((total, status));
        // Paging through retained output also delivers something new.
        let changed = state.last_seen != seen || next_cursor > state.delivered_cursor;
        if acknowledge {
            state.last_seen = seen;
            state.delivered_cursor = state.delivered_cursor.max(next_cursor);
        }
        (result, changed)
    }
}
