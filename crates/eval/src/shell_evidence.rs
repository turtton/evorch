//! What a replay's `shell` calls actually did, read from its recorded events.
//!
//! A `ToolCompleted` with `is_error = false` says the tool call was answered,
//! not that the process exited with 0, and a `poll`, `stdin` or `stop` is a
//! call about an earlier start, not a new run. One start is therefore at most
//! one execution and at most one success, and its end is taken only from the
//! records that carry it: the structured `shell` / `shell_job` detail, the
//! complete leading `exit_code: N` header of a short synchronous result, and
//! the `shell_jobs[]` of a successful `wait`. Output text, previews, free-text
//! errors and display-only events are never evidence of an end.
//!
//! The same collector feeds the report's shell table and the
//! `successful_shell_commands` check, so what is shown is what is graded.

use std::collections::{HashMap, HashSet};

use event_bus::{Event, EventKind, ToolEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The tool whose calls are collected.
const SHELL: &str = "shell";
const WAIT: &str = "wait";
/// Substrings the persistence layer leaves where it replaced part of a text.
const REPLACEMENT_MARKS: [&str; 2] = ["[REDACTED:", "[Tool output omitted]"];

/// The record that first confirmed how an execution ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalVia {
    Start,
    Poll,
    Stdin,
    Stop,
    Wait,
}

/// How an execution ended, as far as the record shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    /// Ended with exit code 0.
    Completed,
    /// Ended with a nonzero exit code.
    Failed,
    TimedOut,
    Cancelled,
    /// The start call itself failed: nothing is known to have run.
    ToolError,
    /// The record holds no end for this start. It does not mean the command
    /// still runs.
    TerminalUnobserved,
    /// An end is recorded but its kind or code cannot be determined, or two
    /// records of its end disagree.
    Unknown,
}

impl ExecutionStatus {
    /// Whether the record proves the command did not succeed.
    #[must_use]
    pub const fn is_confirmed_failure(self) -> bool {
        matches!(
            self,
            Self::Failed | Self::TimedOut | Self::Cancelled | Self::ToolError
        )
    }
}

/// One `shell` start and everything the record says about its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    pub run_id: Option<String>,
    pub start_call_id: String,
    /// The tool call this start was made inside (such as `run_js`).
    pub parent_call_id: Option<String>,
    /// The whole command as the tool ran it: `command`, then every deprecated
    /// `args` fragment after one space. `None` when the record holds no input
    /// or part of it was replaced.
    pub command: Option<String>,
    /// The recorded `cwd` argument; `None` is the run's default directory.
    pub cwd: Option<String>,
    /// The handle the model used (`job-…`) once the start returned a job.
    pub job_id: Option<String>,
    /// The internal id of the job, which `wait` reports.
    #[serde(skip)]
    pub job_uid: Option<String>,
    /// `poll` calls that named this job, each counted once.
    pub poll_count: u32,
    /// `stdin` and `stop` calls that named this job.
    pub other_control_count: u32,
    pub terminal_via: Option<TerminalVia>,
    pub status: ExecutionStatus,
    pub exit_code: Option<i32>,
    /// Why two records of the end disagree.
    pub conflict: Option<String>,
}

impl Execution {
    /// Whether the record proves the command ended with exit code 0.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.status == ExecutionStatus::Completed
            && self.exit_code == Some(0)
            && self.conflict.is_none()
    }
}

/// Every shell execution of a record, in start order, and the records that
/// could not be tied to one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellEvidence {
    pub executions: Vec<Execution>,
    /// `poll`, `stdin` and `stop` calls with no matching start.
    pub unmatched_controls: u32,
    /// `wait` results naming a job with no matching start.
    pub unmatched_waits: u32,
}

type CallKey = (Option<String>, String);

struct Control {
    action: String,
    handle: Option<String>,
}

#[derive(Default)]
struct Collector {
    out: ShellEvidence,
    starts: HashMap<CallKey, usize>,
    started_done: HashSet<CallKey>,
    by_handle: HashMap<(Option<String>, String), usize>,
    controls: HashMap<CallKey, Control>,
    control_done: HashSet<CallKey>,
    /// Executions whose only end so far is a `wait` that saw the job end without
    /// an exit code: it does not say how, so a later record may say it.
    partial: HashSet<usize>,
}

/// What one record says about how a job ended.
struct End {
    status: ExecutionStatus,
    exit_code: Option<i32>,
}

/// Collect the shell executions of `events`, which are in record order.
#[must_use]
pub fn collect(events: &[Event]) -> ShellEvidence {
    let mut collector = Collector::default();
    for event in events {
        let EventKind::Tool(tool) = &event.kind else {
            continue;
        };
        match tool {
            ToolEvent::ToolStarted {
                tool_name,
                call_id,
                input,
                run_id,
                parent_call_id,
            } if tool_name == SHELL => {
                collector.started(run_id, call_id, parent_call_id, input.as_ref());
            }
            ToolEvent::ToolCompleted {
                tool_name,
                call_id,
                is_error,
                output,
                detail,
                run_id,
                ..
            } if tool_name == SHELL => {
                collector.completed(
                    run_id,
                    call_id,
                    *is_error,
                    output.as_deref(),
                    detail.as_ref(),
                );
            }
            ToolEvent::ToolCompleted {
                tool_name,
                is_error: false,
                output: Some(output),
                run_id,
                ..
            } if tool_name == WAIT => collector.waited(run_id, output),
            _ => {}
        }
    }
    collector.out
}

impl Collector {
    fn started(
        &mut self,
        run_id: &Option<String>,
        call_id: &str,
        parent_call_id: &Option<String>,
        input: Option<&Value>,
    ) {
        let key = (run_id.clone(), call_id.to_owned());
        let action = input
            .and_then(|input| input.get("action"))
            .and_then(Value::as_str)
            .unwrap_or("start");
        if action != "start" {
            let handle = input
                .and_then(|input| input.get("job_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            self.controls.entry(key).or_insert(Control {
                action: action.to_owned(),
                handle,
            });
            return;
        }
        if self.starts.contains_key(&key) {
            return;
        }
        self.starts.insert(key, self.out.executions.len());
        self.out.executions.push(Execution {
            run_id: run_id.clone(),
            start_call_id: call_id.to_owned(),
            parent_call_id: parent_call_id.clone(),
            command: input.and_then(full_command),
            cwd: input
                .and_then(|input| input.get("cwd"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            job_id: None,
            job_uid: None,
            poll_count: 0,
            other_control_count: 0,
            terminal_via: None,
            status: ExecutionStatus::TerminalUnobserved,
            exit_code: None,
            conflict: None,
        });
    }

    fn completed(
        &mut self,
        run_id: &Option<String>,
        call_id: &str,
        is_error: bool,
        output: Option<&str>,
        detail: Option<&Value>,
    ) {
        let key = (run_id.clone(), call_id.to_owned());
        if let Some(&index) = self.starts.get(&key) {
            if self.started_done.insert(key) {
                self.start_completed(index, run_id, is_error, output, detail);
            }
        } else if let Some(control) = self.controls.get(&key)
            && self.control_done.insert(key.clone())
        {
            let (action, handle) = (control.action.clone(), control.handle.clone());
            self.control_completed(run_id, &action, handle, detail);
        }
    }

    fn start_completed(
        &mut self,
        index: usize,
        run_id: &Option<String>,
        is_error: bool,
        output: Option<&str>,
        detail: Option<&Value>,
    ) {
        if let Some(job) = detail.and_then(|detail| detail.get("shell_job")) {
            let handle = job.get("job_id").and_then(Value::as_str);
            if !owned_by(job, run_id) {
                self.settle(
                    index,
                    TerminalVia::Start,
                    unknown(),
                    Some("the job names another owner"),
                );
                return;
            }
            if let Some(handle) = handle {
                let execution = &mut self.out.executions[index];
                execution.job_id = Some(handle.to_owned());
                execution.job_uid = job
                    .get("job_uid")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.by_handle
                    .insert((run_id.clone(), handle.to_owned()), index);
            }
            if let Some(end) = job_end(job) {
                self.settle(index, TerminalVia::Start, end, None);
            }
            return;
        }
        let end = if let Some(shell) = detail.and_then(|detail| detail.get("shell")) {
            sync_end(shell, is_error)
        } else {
            // A short result carries no detail, only the header the shell tool puts
            // first; an error without that header is the call failing, not the process.
            header_end(output, is_error).or(is_error.then_some(End {
                status: ExecutionStatus::ToolError,
                exit_code: None,
            }))
        };
        self.settle(index, TerminalVia::Start, end.unwrap_or_else(unknown), None);
    }

    fn control_completed(
        &mut self,
        run_id: &Option<String>,
        action: &str,
        asked: Option<String>,
        detail: Option<&Value>,
    ) {
        let job = detail.and_then(|detail| detail.get("shell_job"));
        let handle = job
            .and_then(|job| job.get("job_id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(asked.clone());
        let consistent = job.is_none_or(|job| owned_by(job, run_id))
            && match (&asked, &handle) {
                (Some(asked), Some(handle)) => asked == handle,
                _ => true,
            };
        let found = handle
            .filter(|_| consistent)
            .and_then(|handle| self.by_handle.get(&(run_id.clone(), handle)).copied());
        let Some(index) = found else {
            self.out.unmatched_controls += 1;
            return;
        };
        let via = match action {
            "poll" => {
                self.out.executions[index].poll_count += 1;
                TerminalVia::Poll
            }
            "stdin" => {
                self.out.executions[index].other_control_count += 1;
                TerminalVia::Stdin
            }
            _ => {
                self.out.executions[index].other_control_count += 1;
                TerminalVia::Stop
            }
        };
        let uid = job
            .and_then(|job| job.get("job_uid"))
            .and_then(Value::as_str);
        let known_uid = self.out.executions[index].job_uid.as_deref();
        if let (Some(uid), Some(known)) = (uid, known_uid)
            && uid != known
        {
            self.settle(index, via, unknown(), Some("the job's internal id changed"));
            return;
        }
        if let Some(end) = job.and_then(job_end) {
            self.settle(index, via, end, None);
        }
    }

    fn waited(&mut self, run_id: &Option<String>, output: &str) {
        let Ok(value) = serde_json::from_str::<Value>(output) else {
            return;
        };
        let Some(jobs) = value.get("shell_jobs").and_then(Value::as_array) else {
            return;
        };
        for job in jobs {
            let Some(call_id) = job.get("call_id").and_then(Value::as_str) else {
                self.out.unmatched_waits += 1;
                continue;
            };
            let key = (run_id.clone(), call_id.to_owned());
            let Some(&index) = self.starts.get(&key) else {
                self.out.unmatched_waits += 1;
                continue;
            };
            let uid = job.get("job_id").and_then(Value::as_str);
            if let Some(known) = self.out.executions[index].job_uid.as_deref()
                && uid != Some(known)
            {
                self.out.unmatched_waits += 1;
                continue;
            }
            let is_error = job.get("is_error").and_then(Value::as_bool);
            let code = job
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|code| i32::try_from(code).ok());
            let end = match (is_error, code) {
                (Some(false), Some(0)) => End {
                    status: ExecutionStatus::Completed,
                    exit_code: Some(0),
                },
                (Some(false), Some(code)) | (Some(true), Some(code)) if code != 0 => End {
                    status: ExecutionStatus::Failed,
                    exit_code: Some(code),
                },
                _ => unknown(),
            };
            if code.is_none() {
                self.settle_partial(index);
            } else {
                self.settle(index, TerminalVia::Wait, end, None);
            }
        }
    }

    /// A `wait` saw the job end but gave no exit code, so no kind of end. It is
    /// compatible with any end that is not a success, and a later record may
    /// say which one it was.
    fn settle_partial(&mut self, index: usize) {
        let execution = &self.out.executions[index];
        match execution.terminal_via {
            None => {
                let execution = &mut self.out.executions[index];
                execution.terminal_via = Some(TerminalVia::Wait);
                execution.status = ExecutionStatus::Unknown;
                self.partial.insert(index);
            }
            Some(_) if execution.status == ExecutionStatus::Completed => {
                self.settle(index, TerminalVia::Wait, unknown(), None);
            }
            Some(_) => {}
        }
    }

    /// Record how execution `index` ended according to `via`. The first end
    /// stays; a later one that agrees changes nothing and one that disagrees
    /// makes the end unknown, with the reason.
    fn settle(&mut self, index: usize, via: TerminalVia, end: End, note: Option<&str>) {
        let execution = &mut self.out.executions[index];
        if let Some(note) = note {
            execution.conflict.get_or_insert_with(|| note.to_owned());
            if execution.terminal_via.is_none() {
                execution.terminal_via = Some(via);
            }
            execution.status = ExecutionStatus::Unknown;
            return;
        }
        if self.partial.contains(&index) && execution.conflict.is_none() {
            match end.status {
                ExecutionStatus::Unknown => return,
                ExecutionStatus::Completed => {}
                _ => {
                    execution.status = end.status;
                    execution.exit_code = end.exit_code;
                    self.partial.remove(&index);
                    return;
                }
            }
        }
        match execution.terminal_via {
            None => {
                execution.terminal_via = Some(via);
                execution.status = end.status;
                execution.exit_code = end.exit_code;
            }
            Some(_) if execution.status == end.status && execution.exit_code == end.exit_code => {}
            Some(first) => {
                let first_status = execution.status;
                execution.conflict.get_or_insert_with(|| {
                    format!(
                        "the end recorded via {first:?} ({first_status:?}) disagrees with the one via {via:?} ({:?})",
                        end.status
                    )
                });
                execution.status = ExecutionStatus::Unknown;
            }
        }
    }
}

const fn unknown() -> End {
    End {
        status: ExecutionStatus::Unknown,
        exit_code: None,
    }
}

/// The full command of a shell start input, or `None` when it is missing or
/// carries a replacement mark.
fn full_command(input: &Value) -> Option<String> {
    let mut command = input.get("command")?.as_str()?.to_owned();
    if let Some(args) = input.get("args") {
        for arg in args.as_array()? {
            command.push(' ');
            command.push_str(arg.as_str()?);
        }
    }
    (!REPLACEMENT_MARKS.iter().any(|mark| command.contains(mark))).then_some(command)
}

/// Whether a `shell_job` detail belongs to `run_id`.
fn owned_by(job: &Value, run_id: &Option<String>) -> bool {
    match (job.get("run_id").and_then(Value::as_str), run_id) {
        (Some(owner), Some(run)) => owner == run,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

/// How a `shell_job` snapshot says the job ended; `None` while it runs.
fn job_end(job: &Value) -> Option<End> {
    let status = job.get("status").and_then(Value::as_str)?;
    let code = job
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    Some(match (status, code) {
        ("running", _) => return None,
        ("completed", Some(0)) => End {
            status: ExecutionStatus::Completed,
            exit_code: Some(0),
        },
        ("failed", Some(code)) if code != 0 => End {
            status: ExecutionStatus::Failed,
            exit_code: Some(code),
        },
        ("failed", None) => End {
            status: ExecutionStatus::Failed,
            exit_code: None,
        },
        ("timed_out", _) => End {
            status: ExecutionStatus::TimedOut,
            exit_code: None,
        },
        ("cancelled", _) => End {
            status: ExecutionStatus::Cancelled,
            exit_code: None,
        },
        _ => unknown(),
    })
}

/// How the structured `shell` detail of a synchronous result says it ended.
fn sync_end(shell: &Value, is_error: bool) -> Option<End> {
    let code = shell
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())?;
    let timed_out = shell.get("timed_out_ms").is_some_and(|ms| !ms.is_null());
    if is_error != (timed_out || code != 0) {
        return None;
    }
    Some(if timed_out {
        End {
            status: ExecutionStatus::TimedOut,
            exit_code: Some(code),
        }
    } else if code == 0 {
        End {
            status: ExecutionStatus::Completed,
            exit_code: Some(0),
        }
    } else {
        End {
            status: ExecutionStatus::Failed,
            exit_code: Some(code),
        }
    })
}

/// The end a complete leading `exit_code: N` header shows, for a short
/// synchronous result that carries no structured detail. The header is the
/// whole first line; the result's error flag must agree with it.
fn header_end(output: Option<&str>, is_error: bool) -> Option<End> {
    let mut lines = output?.lines();
    let code: i32 = lines.next()?.strip_prefix("exit_code: ")?.parse().ok()?;
    if lines
        .next()
        .is_some_and(|second| second.starts_with("timed out after "))
    {
        return is_error.then_some(End {
            status: ExecutionStatus::TimedOut,
            exit_code: Some(code),
        });
    }
    if is_error != (code != 0) {
        return None;
    }
    Some(End {
        status: if code == 0 {
            ExecutionStatus::Completed
        } else {
            ExecutionStatus::Failed
        },
        exit_code: Some(code),
    })
}

#[cfg(test)]
mod tests;
