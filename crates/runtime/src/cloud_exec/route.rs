//! Which calls of a cloud run go to its environment, and what comes back (ADR 0056 §10).

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use base64::Engine as _;
use remote_exec::ENVIRONMENT_TOOLS;
use remote_exec::protocol::{CancelCause, MAX_WHOLE_TEXT, RejectReason, WireImage, WireResult};
use remote_exec::session::recovery::InterruptionId;
use remote_exec::session::{
    CloudTarget, DispatchJournal, NotSent, Refusal, RemoteCall, RemoteExecutionResolver,
    RemoteOutcome, Resolution, ResolveRequest, SessionPool, UnknownReason,
};
use storage::StorageHandle;
use tools::image::ImageFormat;
use tools::{
    Permissions, RemoteResult, RemoteRoute, Route, ToolError, ToolExecutionContext, ToolResult,
};

use super::{CLOUD_CHILD_UNCONFIRMED, CloudInterruptions, RecoveryEnvironmentSource, StoreJournal};

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

const UNCONFIRMED_STOP_NOTE: &str =
    "[The environment has not proven this call stopped; it takes no new call until it does.]";
const UNCONFIRMED_CANCEL: &str = "A cancel was requested; the environment has not proven the \
     call stopped, so it may still be running. It is not sent again.";
const NO_INTERRUPTION_RECORD: &str =
    "Not sent: this call has no saved interruption record in the current batch.";
const EARLIER_CALL_UNCONFIRMED: &str = "Not sent: an earlier cloud call of this run may still \
     be running, so run_js starts no further cloud calls.";
/// Has the form `run_js` reads as "the output was cut and nothing holds the rest".
const OUTPUT_LEFT_THERE: &str =
    "\n[Output truncated; the rest of the output stayed in the cloud environment]";

/// Where calls of a cloud run are sent. The pool is the only implementation outside tests.
#[async_trait]
pub(crate) trait Dispatch: Send + Sync {
    async fn dispatch(
        &self,
        target: &CloudTarget,
        call: RemoteCall,
        interruption: &InterruptionId,
        journal: Arc<dyn DispatchJournal>,
    ) -> RemoteOutcome;
}

#[async_trait]
impl Dispatch for Arc<SessionPool> {
    async fn dispatch(
        &self,
        target: &CloudTarget,
        call: RemoteCall,
        _: &InterruptionId,
        journal: Arc<dyn DispatchJournal>,
    ) -> RemoteOutcome {
        // Dropping the future drops the pending call, which asks the pool to cancel it.
        self.dispatch_recorded(target, call, journal)
            .outcome()
            .await
    }
}

/// What a host installs so that runs bound to a cloud environment execute there.
pub struct CloudExecution {
    resolver: Arc<dyn RemoteExecutionResolver>,
    pub(super) dispatch: Arc<dyn Dispatch>,
    recovery_environments: Option<Arc<dyn RecoveryEnvironmentSource>>,
}

impl CloudExecution {
    #[must_use]
    pub fn new(resolver: Arc<dyn RemoteExecutionResolver>, pool: Arc<SessionPool>) -> Self {
        Self::with_dispatch(resolver, Arc::new(pool))
    }

    pub(super) fn with_dispatch(
        resolver: Arc<dyn RemoteExecutionResolver>,
        dispatch: Arc<dyn Dispatch>,
    ) -> Self {
        Self {
            resolver,
            dispatch,
            recovery_environments: None,
        }
    }

    /// Where a restore learns which environments the thread of an interrupted run has.
    /// Without it they are unknown.
    #[must_use]
    pub fn with_recovery_environments(
        mut self,
        source: Arc<dyn RecoveryEnvironmentSource>,
    ) -> Self {
        self.recovery_environments = Some(source);
        self
    }

    pub(super) fn recovery_environments(&self) -> Option<&dyn RecoveryEnvironmentSource> {
        self.recovery_environments.as_deref()
    }

    pub(crate) async fn resolve(
        &self,
        run_id: &str,
        thread_id: &str,
    ) -> Result<Resolution, remote_exec::session::ResolveError> {
        self.resolver
            .resolve(&ResolveRequest::new(run_id, thread_id))
            .await
    }

    pub(crate) fn route(
        &self,
        run_id: String,
        target: CloudTarget,
        storage: Option<StorageHandle>,
        interruptions: Arc<CloudInterruptions>,
        confined: bool,
        unconfirmed: Arc<Mutex<Option<String>>>,
    ) -> CloudRoute {
        CloudRoute {
            run_id,
            target,
            dispatch: Arc::clone(&self.dispatch),
            storage,
            interruptions,
            confined,
            unconfirmed,
        }
    }
}

impl crate::AgentRuntime {
    /// Composition-only: install before any run is started or restored, or a run bound to an
    /// environment would execute here. `false` if one is installed already.
    pub fn install_cloud_execution(&self, execution: CloudExecution) -> bool {
        self.shared.cloud_execution.set(execution).is_ok()
    }
}

/// The route of one run that executes in an environment.
pub(crate) struct CloudRoute {
    run_id: String,
    target: CloudTarget,
    dispatch: Arc<dyn Dispatch>,
    /// Without storage no call can be recorded, so none is sent.
    storage: Option<StorageHandle>,
    interruptions: Arc<CloudInterruptions>,
    /// A Planner that may only write its scratch, which an environment cannot enforce.
    confined: bool,
    /// The run's `run_js_unconfirmed`: once set, no program of the run has a call sent.
    unconfirmed: Arc<Mutex<Option<String>>>,
}

/// Marks the run when a program's call ends, or is dropped, without proof that it is not
/// running in the environment.
struct ChildStop {
    unconfirmed: Arc<Mutex<Option<String>>>,
    proven: bool,
}

impl Drop for ChildStop {
    fn drop(&mut self) {
        if !self.proven {
            self.unconfirmed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(|| CLOUD_CHILD_UNCONFIRMED.to_owned());
        }
    }
}

/// Whether the outcome shows that the call is not running.
fn proven_stopped(outcome: &RemoteOutcome) -> bool {
    matches!(
        outcome,
        RemoteOutcome::Completed { settled: true, .. }
            | RemoteOutcome::Cancelled { settled: true, .. }
            | RemoteOutcome::NotStarted(_)
            | RemoteOutcome::NotSent(_)
    )
}

#[async_trait]
impl RemoteRoute for CloudRoute {
    fn route(&self, tool: &str, permissions: &Permissions, _: bool) -> Route {
        if ENVIRONMENT_TOOLS.contains(&tool) {
            if self.confined {
                return Route::Refused(format!(
                    "tools.{tool} runs in the cloud environment, which cannot enforce this \
                     Planner's scratch-only limits; it was not run"
                ));
            }
            return Route::Remote;
        }
        // run_js runs in the core; the calls it makes come back through here.
        if tool != "run_js"
            && (permissions.fs_read || permissions.fs_write || permissions.process_spawn)
        {
            return Route::Refused(format!(
                "tools.{tool} reads or writes files or starts processes on the core's machine, \
                 which a cloud run does not use; it was not run"
            ));
        }
        Route::Core
    }

    async fn call(
        &self,
        ctx: &ToolExecutionContext,
        tool: &str,
        call_id: &str,
        args: serde_json::Value,
    ) -> Result<RemoteResult, ToolError> {
        if ctx.run_id != self.run_id {
            return Ok(not_run("Not sent: this call belongs to another run."));
        }
        // A call of a `run_js` program.
        let parent = ctx.parent_call_id.as_deref();
        let permission = match parent {
            None => self.interruptions.take_sendable(call_id),
            Some(parent) => {
                // Held until the permission is taken: none is given once the mark is set.
                let unconfirmed = self
                    .unconfirmed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if unconfirmed.is_some() {
                    return Ok(not_run(EARLIER_CALL_UNCONFIRMED));
                }
                self.interruptions.take_child_sendable(parent, call_id)
            }
        };
        let interruption = permission.and_then(InterruptionId::new);
        let (Some(interruption), Some(storage)) = (interruption, self.storage.clone()) else {
            return Ok(not_run(NO_INTERRUPTION_RECORD));
        };
        let child_stop = parent.map(|_| ChildStop {
            unconfirmed: Arc::clone(&self.unconfirmed),
            proven: false,
        });
        let journal = Arc::new(StoreJournal::new(storage, interruption.clone()));
        let call = RemoteCall {
            tool: tool.to_owned(),
            args,
            run_id: self.run_id.clone(),
            call_id: call_id.to_owned(),
            parent_call_id: parent.map(str::to_owned),
        };
        let outcome = self
            .dispatch
            .dispatch(&self.target, call, &interruption, journal)
            .await;
        if let Some(mut child_stop) = child_stop {
            child_stop.proven = proven_stopped(&outcome);
        }
        Ok(to_remote_result(tool, outcome, parent.is_some()))
    }
}

fn not_run(text: impl Into<String>) -> RemoteResult {
    RemoteResult {
        result: ToolResult::error(text),
        omission_note: None,
    }
}

/// Words no outcome more strongly than the environment proved it.
fn to_remote_result(tool: &str, outcome: RemoteOutcome, child: bool) -> RemoteResult {
    match outcome {
        RemoteOutcome::Completed {
            result,
            settled: true,
            ..
        } => RemoteResult {
            result: rebuild(tool, result, None, child),
            omission_note: None,
        },
        RemoteOutcome::Completed { result, .. } => RemoteResult {
            result: rebuild(tool, result, Some(UNCONFIRMED_STOP_NOTE), child),
            omission_note: Some(UNCONFIRMED_STOP_NOTE),
        },
        RemoteOutcome::Cancelled {
            cause,
            settled: true,
            ..
        } => {
            let cause = match cause {
                Some(CancelCause::Requested) => "a cancel was requested",
                Some(CancelCause::ExecLimit) => "the execution limit was reached",
                None => "the cause was not recorded",
            };
            not_run(format!("Stopped in the cloud environment ({cause})."))
        }
        RemoteOutcome::Cancelled { .. } => RemoteResult {
            result: ToolResult::error(UNCONFIRMED_CANCEL),
            omission_note: Some(UNCONFIRMED_CANCEL),
        },
        RemoteOutcome::NotStarted(refusal) => not_started(refusal_reason(&refusal)),
        RemoteOutcome::NotSent(reason) => not_started(not_sent_reason(&reason)),
        RemoteOutcome::Unknown { reason, .. } => unknown(unknown_reason(reason)),
        _ => unknown("the outcome is not one this build knows"),
    }
}

fn not_started(reason: &str) -> RemoteResult {
    not_run(format!(
        "Not run in the cloud environment ({reason}). It is not sent again."
    ))
}

fn unknown(reason: &str) -> RemoteResult {
    not_run(format!(
        "May have run; outcome unknown ({reason}). It is not sent again."
    ))
}

/// Fixed words: what an environment or a transport says is not repeated.
fn refusal_reason(refusal: &Refusal) -> &'static str {
    match refusal {
        Refusal::Rejected(RejectReason::Tool) => "the tool is not available there",
        Refusal::Rejected(RejectReason::Operation) => "the operation is not available there",
        Refusal::Rejected(RejectReason::LedgerIo) => "the environment could not record the call",
        Refusal::Rejected(RejectReason::InvalidId | RejectReason::InvalidRequest) => {
            "the request was rejected as invalid"
        }
        Refusal::Busy => "the environment is busy",
        Refusal::Blocked(_) => "another call holds the environment",
        Refusal::Superseded => "another executor took over the environment",
    }
}

fn not_sent_reason(reason: &NotSent) -> &'static str {
    match reason {
        NotSent::InvalidRequest => "the request is over a limit",
        NotSent::TooLarge => "the call is too large to send",
        NotSent::Cancelled => "it was cancelled before it was sent",
        NotSent::Lease(_) => "the environment could not be used",
        NotSent::StaleIncarnation | NotSent::Closed | NotSent::Retired => {
            "the environment was replaced or closed"
        }
        NotSent::Shutdown => "the core is shutting down",
        NotSent::Install(_) => "the executor could not be installed",
        NotSent::Connect(_) | NotSent::ConnectionLost => "the environment could not be reached",
        NotSent::Journal(_) => "the call could not be recorded before sending",
        _ => "it was not sent",
    }
}

fn unknown_reason(reason: UnknownReason) -> &'static str {
    match reason {
        UnknownReason::Transport(_) => "the connection was lost",
        UnknownReason::Closed => "the environment was closed",
        UnknownReason::Retired => "the environment was replaced",
        UnknownReason::Expired => "no answer arrived in time",
        UnknownReason::Duplicate => "the environment already had a record of the call",
        UnknownReason::InvalidResult => "the answer was over a limit",
        _ => "the answer was lost",
    }
}

/// A new result out of an untrusted one: only what is checked here is taken over.
/// `unconfirmed` marks a result whose call has not been proven stopped. `child` is a call of a
/// `run_js` program, which also takes over where a `read` continues and the whole text.
fn rebuild(
    tool: &str,
    wire: WireResult,
    unconfirmed: Option<&'static str>,
    child: bool,
) -> ToolResult {
    let mut content = wire.content;
    // The environment's own artifact is a file over there, which a program cannot be given.
    let artifact = wire
        .detail
        .as_ref()
        .and_then(|detail| detail.get("output_artifact"))
        .filter(|_| child);
    if let Some(artifact) = artifact {
        remove_artifact_reference(&mut content, artifact);
    }
    let mut result = ToolResult::success(content);
    result.is_error = wire.is_error || unconfirmed.is_some();
    // Before the core's notes, which a redacted span must not reach into.
    result.redact_for_agent();
    let mut dropped_image = false;
    for image in wire.images {
        match checked_image(image) {
            Ok(image) => result.images.push(image),
            Err(reason) => {
                dropped_image = true;
                result
                    .content
                    .push_str(&format!("\n[environment image dropped: {reason}]"));
            }
        }
    }
    if tool == "shell" {
        result.detail = wire.detail.as_ref().and_then(shell_detail);
    } else if tool == "read" && child {
        result.detail = wire.detail.as_ref().and_then(read_detail);
    }
    if let Some(note) = unconfirmed {
        result.content.push('\n');
        result.content.push_str(note);
    }
    // Last: `run_js` cuts everything from it on.
    if artifact.is_some() {
        result.content.push_str(OUTPUT_LEFT_THERE);
    }
    // Raw: the core redacts and escapes it on a blocking thread.
    if child
        && unconfirmed.is_none()
        && !dropped_image
        && let Some(whole) = wire
            .whole_text
            .filter(|whole| whole.len() <= MAX_WHOLE_TEXT)
    {
        result.set_whole_text(whole);
    }
    result
}

/// Cuts off the reference to `artifact` that an executor puts at the end of a preview.
fn remove_artifact_reference(content: &mut String, artifact: &serde_json::Value) {
    let Some(path) = artifact.get("path").and_then(serde_json::Value::as_str) else {
        return;
    };
    let Some(length) = tools::output::artifact_reference(content)
        .filter(|reference| reference.contains(path))
        .map(str::len)
    else {
        return;
    };
    content.truncate(content.len() - length);
    if content.ends_with('\n') {
        content.pop();
    }
}

/// Where a `read` page is in its file, each field only with its own type. The path is not
/// taken over: the program names the file it asked for.
fn read_detail(detail: &serde_json::Value) -> Option<serde_json::Value> {
    let mut kept = serde_json::Map::new();
    if let Some(truncated) = detail.get("truncated").and_then(serde_json::Value::as_bool) {
        kept.insert("truncated".into(), truncated.into());
    }
    for key in [
        "offset",
        "byte_offset",
        "bytes_returned",
        "next_offset",
        "next_byte_offset",
    ] {
        if let Some(number) = detail.get(key).and_then(serde_json::Value::as_u64) {
            kept.insert(key.into(), number.into());
        }
    }
    (!kept.is_empty()).then_some(serde_json::Value::Object(kept))
}

fn checked_image(image: WireImage) -> Result<tools::ToolImage, String> {
    let format = ImageFormat::from_media_type(&image.media_type)
        .ok_or_else(|| "unsupported media type".to_owned())?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image.data_b64)
        .map_err(|_| "the data is not base64".to_owned())?;
    Ok(tools::image::check(format, &bytes)?.into_tool_image(None))
}

/// The exit fields of a shell call, each only with its own type.
fn shell_detail(detail: &serde_json::Value) -> Option<serde_json::Value> {
    let shell = detail.get("shell")?.as_object()?;
    let mut kept = serde_json::Map::new();
    if let Some(code) = shell
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
    {
        kept.insert("exit_code".into(), code.into());
    }
    if let Some(limit) = shell
        .get("timed_out_ms")
        .and_then(serde_json::Value::as_u64)
    {
        kept.insert("timed_out_ms".into(), limit.into());
    }
    if let Some(header) = shell.get("header").and_then(serde_json::Value::as_bool) {
        kept.insert("header".into(), header.into());
    }
    Some(serde_json::json!({ "shell": kept }))
}
