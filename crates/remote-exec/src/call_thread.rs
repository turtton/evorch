//! One call: its own thread, runtime, spawn ledger and tool executor, then the proof that
//! everything it started has stopped.

use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::Duration;

use sandbox::SpawnLedger;
use serde_json::{Map, Value};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::oneshot;
use tools::executor::ShellWaitPolicy;
use tools::{ToolError, ToolExecutionContext, ToolExecutor, ToolResult};

use crate::faults::Faults;
use crate::io::Logger;
use crate::ledger::{CallKey, CallLock, Ledger, StopOutcome, result_record};
use crate::protocol::{
    CancelCause, MAX_CONTENT, MAX_IMAGES, MAX_WHOLE_TEXT, WireImage, WireResult,
};
use crate::server::ToolFactory;

pub(crate) const CALL_THREAD: &str = "evorch-call";
const CALL_BLOCKING_THREAD: &str = "evorch-call-blocking";
const JOIN_RETRY: Duration = Duration::from_secs(1);
const FAILED: &str = "the remote tool failed unexpectedly";
const CUT: &str = "\n[truncated by the remote executor]";

/// Who won between the tool returning and a cancel; decided once.
pub(crate) const UNDECIDED: u8 = 0;
pub(crate) const DONE: u8 = 1;
pub(crate) const CANCELLED: u8 = 2;

#[derive(Debug, Clone)]
pub(crate) enum Decided {
    Done(WireResult),
    Cancelled(CancelCause),
}

#[derive(Debug)]
pub(crate) enum CallEvent {
    /// The winner; `Done` carries the bounded result, which may not be recorded yet.
    Decided(Decided),
    /// Whether everything stopped and the `.stop` record is durable. The call lock is
    /// released by now.
    Proof(bool),
}

pub(crate) type Report = Box<dyn Fn(CallEvent) + Send>;

pub(crate) fn failed_result() -> WireResult {
    WireResult::error(FAILED)
}

pub(crate) struct CallJob {
    pub key: CallKey,
    pub args: Value,
    pub lock: CallLock,
    pub ledger: Ledger,
    pub factory: Arc<dyn ToolFactory>,
    pub checkout: PathBuf,
    pub winner: Arc<AtomicU8>,
    pub cancel: oneshot::Receiver<CancelCause>,
    pub report: Report,
    pub faults: Faults,
    pub log: Logger,
}

/// Starts the call's thread.
///
/// # Errors
/// The thread could not be started; the call then stays unproven.
pub(crate) fn spawn(job: CallJob) -> std::io::Result<()> {
    thread::Builder::new()
        .name(CALL_THREAD.to_owned())
        .spawn(move || {
            let CallJob {
                key,
                args,
                lock,
                ledger,
                factory,
                checkout,
                winner,
                cancel,
                report,
                faults,
                log,
            } = job;
            let call = Call {
                key,
                ledger,
                winner,
                report,
                faults,
                log,
            };
            // A panic anywhere in the call, its stop steps included, leaves it unproven.
            let proven = catch_unwind(AssertUnwindSafe(|| {
                call.run(args, factory.as_ref(), &checkout, cancel)
            }))
            .unwrap_or(false);
            drop(lock);
            (call.report)(CallEvent::Proof(proven));
        })
        .map(drop)
}

struct Call {
    key: CallKey,
    ledger: Ledger,
    winner: Arc<AtomicU8>,
    report: Report,
    faults: Faults,
    log: Logger,
}

impl Call {
    /// Returns whether the call is proven stopped.
    fn run(
        &self,
        args: Value,
        factory: &dyn ToolFactory,
        checkout: &Path,
        mut cancel: oneshot::Receiver<CancelCause>,
    ) -> bool {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .thread_name(CALL_BLOCKING_THREAD)
            .build();
        let runtime = match runtime {
            Ok(runtime) => runtime,
            Err(error) => {
                // Nothing ran, so there is nothing to stop.
                self.log.line(format!("call runtime unavailable: {error}"));
                self.done(failed_result());
                return self.settle(StopOutcome::Completed, None);
            }
        };
        let spawned = SpawnLedger::new();
        let tools = Arc::new(factory.build(spawned.clone(), checkout));
        let mut task = runtime.spawn(execute(Arc::clone(&tools), self.key.clone(), args));
        let waited = runtime.block_on(async {
            tokio::select! {
                biased;
                result = &mut task => Ok(result),
                cause = cancelled(&mut cancel) => Err(cause),
            }
        });
        // The control runtime claims the cancel for a call that stopped answering; a
        // result that lost that race is discarded.
        let claim = |winner| {
            self.winner
                .compare_exchange(UNDECIDED, winner, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        };
        let cancelled = match waited {
            Ok(result) if claim(DONE) => {
                // A panic of the tool task ends up here as an error.
                self.done(result.unwrap_or_else(|_| failed_result()));
                None
            }
            // The cause was sent before the control runtime claimed the call.
            Ok(_) => Some(cancel.try_recv().unwrap_or(CancelCause::Requested)),
            Err(cause) => {
                claim(CANCELLED);
                // Dropping the handle would leave the task running.
                task.abort();
                let _ = runtime.block_on(task);
                Some(cause)
            }
        };
        let (outcome, cause) = match cancelled {
            None => (StopOutcome::Completed, None),
            Some(cause) => {
                (self.report)(CallEvent::Decided(Decided::Cancelled(cause)));
                (StopOutcome::Cancelled, Some(cause))
            }
        };
        let stopped = self.stop(runtime, tools, &spawned);
        stopped && self.settle(outcome, cause)
    }

    /// Reports what the tool returned, then records it. The control runtime gets the
    /// result first: recording it can block without a bound, and the deadlines of the
    /// decision must run, and the result still be sent, while it does.
    fn done(&self, mut result: WireResult) {
        let record = result_record(&self.key.id, &mut result);
        (self.report)(CallEvent::Decided(Decided::Done(result)));
        let recorded = record.and_then(|record| self.ledger.write_result(&self.key.id, &record));
        if let Err(error) = recorded {
            self.log
                .line(format!("result of {} not recorded: {error}", self.key.id));
        }
    }

    fn settle(&self, outcome: StopOutcome, cause: Option<CancelCause>) -> bool {
        match self.ledger.write_stop(&self.key.id, outcome, cause) {
            Ok(()) => true,
            Err(error) => {
                self.log
                    .line(format!("stop of {} not recorded: {error}", self.key.id));
                false
            }
        }
    }

    /// Stops everything the call started. Every step runs whatever the others returned;
    /// all of them must succeed for the call to be proven stopped.
    fn stop(&self, runtime: Runtime, tools: Arc<ToolExecutor>, spawned: &SpawnLedger) -> bool {
        let run_id = self.key.run_id.clone();
        let requested = [
            catch_unwind(AssertUnwindSafe(|| tools.cancel_shell_jobs(&run_id))).is_ok(),
            catch_unwind(AssertUnwindSafe(|| spawned.close_fence())).is_ok(),
            catch_unwind(AssertUnwindSafe(|| {
                spawned.stop_all_children();
            }))
            .is_ok(),
        ];
        let drained = {
            let (tools, faults) = (Arc::clone(&tools), self.faults.clone());
            step(&runtime, async move {
                faults.hold_stop().await;
                let drained = tools.drain_shell_jobs(&run_id).await.is_ok();
                drained && !faults.drain_fails()
            })
        };
        let reaped = {
            let (spawned, faults) = (spawned.clone(), self.faults.clone());
            step(&runtime, async move {
                let reaped = spawned.reap_all_children().await.is_ok();
                !faults.reap_fails() && reaped
            })
        };
        let joined = {
            let (spawned, faults) = (spawned.clone(), self.faults.clone());
            step(&runtime, async move {
                let mut failures = 0;
                // Retried until it succeeds; the stop proof deadline bounds it.
                loop {
                    let injected = failures < faults.join_failures();
                    if !injected && spawned.join_workers().await.is_ok() {
                        return true;
                    }
                    failures = failures.saturating_add(1);
                    tokio::time::sleep(JOIN_RETRY).await;
                }
            })
        };
        // Both wait for what is left: tasks, and blocking tasks without any bound.
        drop(tools);
        drop(runtime);
        requested.into_iter().all(|ok| ok) && drained && reaped && joined
    }
}

/// Runs one stop step as a task of its own, so that a panic is a failure of that step.
fn step(runtime: &Runtime, step: impl Future<Output = bool> + Send + 'static) -> bool {
    let task = runtime.spawn(step);
    runtime.block_on(task).unwrap_or(false)
}

async fn cancelled(cancel: &mut oneshot::Receiver<CancelCause>) -> CancelCause {
    match cancel.await {
        Ok(cause) => cause,
        // Never asked: only the tool's return can decide.
        Err(_) => std::future::pending().await,
    }
}

async fn execute(tools: Arc<ToolExecutor>, key: CallKey, args: Value) -> WireResult {
    let context = ToolExecutionContext {
        run_id: key.run_id,
        call_id: Some(key.call_id.clone()),
        parent_call_id: key.parent_call_id.clone(),
        shell_wait_policy: ShellWaitPolicy::UntilTerminal,
        ..ToolExecutionContext::default()
    };
    let outcome = tools.execute(&context, &key.tool, &key.call_id, args).await;
    wire_result(&key.tool, key.parent_call_id.is_some(), outcome)
}

fn bounded(text: &str) -> String {
    if text.len() <= MAX_CONTENT {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(MAX_CONTENT - CUT.len());
    format!("{}{CUT}", &text[..end])
}

fn wire_result(tool: &str, child: bool, outcome: Result<ToolResult, ToolError>) -> WireResult {
    let result = match outcome {
        Ok(result) => result,
        Err(error) => {
            let message = tools::escape_control_markers(&error.agent_message());
            return WireResult::error(bounded(&message));
        }
    };
    WireResult {
        content: bounded(&result.delivery_content()),
        is_error: result.is_error,
        images: result
            .images
            .iter()
            .take(MAX_IMAGES)
            .map(|image| WireImage {
                media_type: image.media_type.clone(),
                data_b64: image.data.clone(),
            })
            .collect(),
        detail: result
            .detail
            .as_ref()
            .and_then(|detail| wire_detail(tool, detail)),
        whole_text: result
            .whole_text()
            .filter(|text| child && text.len() <= MAX_WHOLE_TEXT)
            .map(str::to_owned),
    }
}

/// Whether a result read back from the ledger is one [`wire_result`] could have made. The
/// environment can rewrite a record, and the record's size does not bound its parts.
pub(crate) fn within_bounds(tool: &str, child: bool, result: &WireResult) -> bool {
    result.content.len() <= MAX_CONTENT
        && result.images.len() <= MAX_IMAGES
        && result
            .whole_text
            .as_ref()
            .is_none_or(|text| child && text.len() <= MAX_WHOLE_TEXT)
        // Filtering the detail again must change nothing.
        && result
            .detail
            .as_ref()
            .is_none_or(|detail| wire_detail(tool, detail).as_ref() == Some(detail))
}

fn pick(from: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| Some(((*key).to_owned(), from.get(*key)?.clone())))
        .collect()
}

/// The part of a tool's detail that crosses the stream.
fn wire_detail(tool: &str, detail: &Value) -> Option<Value> {
    let mut kept = Map::new();
    if tool == "read" && detail.get("truncated").is_some() {
        kept = pick(
            detail,
            &[
                "path",
                "offset",
                "byte_offset",
                "bytes_returned",
                "truncated",
                "next_offset",
                "next_byte_offset",
            ],
        );
    }
    if tool == "shell"
        && let Some(shell) = detail.get("shell")
    {
        let fields = pick(shell, &["exit_code", "timed_out_ms", "header"]);
        kept.insert("shell".to_owned(), Value::Object(fields));
    }
    if let Some(path) = detail
        .pointer("/output_artifact/path")
        .filter(|path| path.is_string())
    {
        kept.insert(
            "output_artifact".to_owned(),
            serde_json::json!({ "path": path }),
        );
    }
    (!kept.is_empty()).then_some(Value::Object(kept))
}
