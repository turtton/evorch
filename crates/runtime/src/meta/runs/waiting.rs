//! Event-driven observation of directly related runs. A wait has no deadline:
//! it returns when a target finishes or an interactive child completes a turn
//! (per mode), a target asks a question this
//! caller has not been told about, an agent message or user input arrives, or
//! the caller is cancelled. Waiting never restores or cancels the observed work.

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use event_bus::{
    AgentRunPhase, WaitingCause, WaitingDelegate, WaitingMode, WaitingRelation, WaitingRun,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::super::{
    DispatchResult, Observations, error, exit_run_loop, parse, parse_run_id, serialize,
};
mod events;
use crate::agent_loop::LoopState;
use crate::mailbox::CompletionNotice;
use crate::{AgentRuntime, RunId, RunInterrupt};

pub(in crate::meta) fn inbox_snapshot(
    runtime: &AgentRuntime,
    caller: RunId,
    previews: &mut PreviewRedactions,
) -> Result<(Vec<Value>, Vec<crate::mailbox::QueuedMessage>), String> {
    events::messages(runtime, caller, true, previews)
}

pub(in crate::meta) const MAX_WAIT_RUNS: usize = 8;
const OUTPUT_BYTES: usize = 4096;
const REASON_BYTES: usize = 1024;
const TOO_MANY_WAIT_TARGETS: &str = "wait accepts at most 8 unique targets; reduce the combined run_id/run_ids targets to 8 or fewer, or use only one field";

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WaitMode {
    #[default]
    Any,
    All,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::meta) struct WaitArgs {
    run_id: Option<String>,
    run_ids: Option<Vec<String>>,
    mode: Option<WaitMode>,
}

/// Normalizes a meta call's arguments before schema validation. Every meta op
/// first has a `null` for a declared optional property that rejects it read as
/// omitted, then has empty strings and arrays for optional properties treated as
/// omitted. For a wait, it combines `run_id` and `run_ids` before schema
/// validation, removes ignored `timeout_ms`, and normalizes targetless modes
/// to the implicit Any contract. The recorded tool call keeps the original
/// input.
pub(crate) fn drop_ignored_arguments(name: &str, input: &mut Value) -> Result<(), String> {
    crate::meta::arguments::omit_null_optional_arguments(name, input);
    crate::meta::arguments::omit_empty_optional_arguments(name, input);
    if name == "wait"
        && let Some(object) = input.as_object_mut()
    {
        normalize_wait_targets(object)?;
        object.remove("timeout_ms");
        if !object.contains_key("run_id")
            && !object.contains_key("run_ids")
            && matches!(
                object.get("mode").and_then(Value::as_str),
                Some("any" | "all")
            )
        {
            object.remove("mode");
        }
    }
    Ok(())
}

/// Consolidate the supported legacy and plural target forms before the
/// unchanged public schema validates their normalized representation.
fn normalize_wait_targets(object: &mut serde_json::Map<String, Value>) -> Result<(), String> {
    let Some(Value::Array(values)) = object.get("run_ids") else {
        return Ok(());
    };
    let Some(mut run_ids) = values
        .iter()
        .map(Value::as_str)
        .map(|value| value.map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        // Preserve malformed values so normal schema validation reports them.
        return Ok(());
    };
    let run_id = match object.get("run_id") {
        Some(Value::String(run_id)) => Some(run_id.clone()),
        Some(_) => return Ok(()),
        None => None,
    };

    if let Some(run_id) = &run_id {
        run_ids.insert(0, run_id.clone());
    }
    let mut unique = Vec::with_capacity(run_ids.len());
    let mut seen = HashSet::with_capacity(run_ids.len());
    for run_id in run_ids {
        if seen.insert(run_id.clone()) {
            unique.push(run_id);
        }
    }
    if unique.len() > MAX_WAIT_RUNS {
        return Err(TOO_MANY_WAIT_TARGETS.into());
    }

    if run_id.is_some() {
        object.remove("run_id");
    }
    object.insert("run_ids".into(), json!(unique));
    Ok(())
}

#[derive(Default)]
pub(in crate::meta) struct PreviewRedactions {
    redacted: bool,
    // JSON pointers into the result we built, not paths taken from tool input.
    live_fields: Vec<(String, String)>,
}

impl std::fmt::Debug for PreviewRedactions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewRedactions")
            .field("redacted", &self.redacted)
            .field("live_fields", &self.live_fields.len())
            .finish()
    }
}

impl PreviewRedactions {
    pub(in crate::meta) fn serialize(&self, value: &Value) -> DispatchResult {
        let mut dispatch = serialize(value);
        dispatch.result.note_agent_redactions(self.redacted);
        if !self.live_fields.is_empty() {
            let mut live = value.clone();
            for (pointer, text) in &self.live_fields {
                let field = live.pointer_mut(pointer).expect("bounded preview field");
                *field = json!(text);
            }
            dispatch.set_legacy_preview(live.to_string());
        }
        dispatch
    }
}

struct Snapshots {
    values: Vec<Value>,
    notices: Vec<Arc<CompletionNotice>>,
    ready_turns: HashSet<String>,
    previews: PreviewRedactions,
}

impl Deref for Snapshots {
    type Target = [Value];
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

#[derive(Debug)]
struct WaitResult {
    value: Value,
    notices: Vec<Arc<CompletionNotice>>,
    question_ids: Vec<String>,
    previews: PreviewRedactions,
}

impl Deref for WaitResult {
    type Target = Value;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}
impl DerefMut for WaitResult {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

struct WaitRequest {
    runs: Vec<RunId>,
    mode: WaitMode,
    observed: HashSet<String>,
    shown_shell: HashSet<String>,
    executor: Option<Arc<tools::ToolExecutor>>,
    delegate: bool,
    /// Internal bound for tests and snapshots; model and delegate waits have none.
    deadline: Option<Duration>,
    legacy: bool,
    /// Question IDs already reported to the caller; only others end the wait.
    reported: HashSet<String>,
    /// The caller's answered questions already in its history; an answer outside
    /// this set ends the wait, and the loop injects its text afterwards.
    delivered: HashSet<String>,
}

impl WaitArgs {
    fn validate(self) -> Result<WaitRequest, String> {
        let legacy = self.run_id.is_some() && self.run_ids.is_none() && self.mode.is_none();
        let targets = match (self.run_id, self.run_ids) {
            (Some(run), Some(mut runs)) => {
                runs.insert(0, run);
                runs
            }
            (Some(run), None) => vec![run],
            (None, Some(runs)) if !runs.is_empty() => runs,
            (None, None) => Vec::new(),
            (None, Some(_)) => return Err("run_ids must contain 1 to 8 runs".into()),
        };
        let mut runs = targets
            .into_iter()
            .map(|id| parse_run_id(&id))
            .collect::<Result<Vec<_>, _>>()?;
        let mut seen = HashSet::with_capacity(runs.len());
        runs.retain(|run| seen.insert(*run));
        if runs.len() > MAX_WAIT_RUNS {
            return Err(TOO_MANY_WAIT_TARGETS.into());
        }
        let mode = if runs.is_empty() {
            WaitMode::Any
        } else {
            self.mode.unwrap_or_default()
        };
        Ok(WaitRequest {
            runs,
            observed: HashSet::new(),
            shown_shell: HashSet::new(),
            executor: None,
            delegate: false,
            mode,
            deadline: None,
            legacy,
            reported: HashSet::new(),
            delivered: HashSet::new(),
        })
    }
}

/// One parser owns both live waits and durable continuation validation.
pub(crate) fn durable_contract(
    input: &Value,
) -> Result<(Vec<RunId>, crate::quiesce::DurableWaitMode, bool), String> {
    let mut input = input.clone();
    drop_ignored_arguments("wait", &mut input)?;
    let spec = crate::meta::tool_spec("wait");
    tools::ToolExecutor::validate_schema("wait", &spec.input_schema, &input)
        .map_err(|error| error.to_string())?;
    let request = parse::<WaitArgs>(input).and_then(WaitArgs::validate)?;
    Ok((
        request.runs,
        match request.mode {
            WaitMode::Any => crate::quiesce::DurableWaitMode::Any,
            WaitMode::All => crate::quiesce::DurableWaitMode::All,
        },
        request.legacy,
    ))
}

/// The model's `wait`: agent messages that end it are returned in the result
/// and consumed, so no separate `inbox` call is needed.
pub(in crate::meta) async fn wait(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    input: Value,
) -> DispatchResult {
    wait_with(state, runtime, input, true).await
}

/// A `delegate` wait: each delegate call returns its own child's result, so an
/// agent message only sets `inbox_ready` and stays queued for `inbox`.
pub(in crate::meta) async fn wait_for_delegates(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    input: Value,
) -> DispatchResult {
    wait_with(state, runtime, input, false).await
}

/// Copies already-computed facts of this wait into the recorded cause: the call
/// IDs the loop holds and the run targets `wait_runs` returned at the start.
fn waiting_cause(state: &LoopState, request: &WaitRequest, runs: Vec<WaitingRun>) -> WaitingCause {
    if request.delegate {
        let mut delegates = state
            .delegate_wait_calls
            .iter()
            .filter(|call| request.runs.contains(&call.child))
            .map(|call| WaitingDelegate {
                call_id: call.tool_call_id.clone(),
                run_id: call.child.to_string(),
            })
            .collect::<Vec<_>>();
        if delegates.is_empty()
            && let (Some(call_id), [child]) = (state.meta_call_id.as_ref(), request.runs.as_slice())
        {
            delegates.push(WaitingDelegate {
                call_id: call_id.clone(),
                run_id: child.to_string(),
            });
        }
        return WaitingCause::Delegates { delegates };
    }
    WaitingCause::WaitTool {
        call_id: state.meta_call_id.clone(),
        explicit: !request.runs.is_empty(),
        mode: match request.mode {
            WaitMode::Any => WaitingMode::Any,
            WaitMode::All => WaitingMode::All,
        },
        runs,
    }
}

async fn wait_with(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    input: Value,
    deliver_messages: bool,
) -> DispatchResult {
    let mut request = match parse::<WaitArgs>(input).and_then(WaitArgs::validate) {
        Ok(request) => request,
        Err(message) => return error(message),
    };
    // Validate every target before suspending the parent or observing any output.
    // The result is copied into the recorded Waiting cause, never re-derived.
    let targets = match runtime.wait_runs(state.caller_run_id(), &request.runs) {
        Ok(targets) => targets
            .iter()
            .map(|run| WaitingRun {
                run_id: run.id.to_string(),
                relation: if run.parent {
                    WaitingRelation::Parent
                } else {
                    WaitingRelation::Child
                },
            })
            .collect::<Vec<_>>(),
        Err(message) => return error(message),
    };
    request.reported.clone_from(&state.reported_questions);
    request.observed = state
        .budget
        .observed_wait_events()
        .iter()
        .cloned()
        .collect();
    request.shown_shell = state.presented_shell_results.iter().cloned().collect();
    request.executor = Some(state.shared.executor.clone());
    request.delegate = !deliver_messages;
    runtime.refresh_wait_lanes(state.caller_run_id());
    request.delivered = state.delivered_answer_ids();
    if let Some(saved) = state
        .recovery_waits
        .iter()
        .find(|w| Some(&w.tool_call_id) == state.meta_call_id.as_ref())
    {
        request
            .reported
            .extend(saved.questions.iter().map(|g| g.id.clone()));
        request
            .delivered
            .extend(saved.answers.iter().map(|g| g.id.clone()));
    }
    let cause = waiting_cause(state, &request, targets);
    if state.enter_waiting(cause).is_err() {
        return error("parent run could not enter Waiting");
    }
    let caller = state.caller_run_id();
    let mut result = if state.channels.cancel_rx.borrow().is_interrupted() {
        Err("wait cancelled".into())
    } else if state.has_wait_interrupting_user_input() {
        // Another wait in this same tool batch may already have received input.
        user_input_response(runtime, caller, &request)
    } else {
        let mut quiesce = runtime.shared.quiesce.subscribe();
        let observation = observe(runtime, caller, &request, state.channels.cancel_rx.clone());
        tokio::pin!(observation);
        'wait: loop {
            use crate::quiesce::SafePointOutcome;
            match state.quiesce_tools_waiting().await {
                SafePointOutcome::Continue => {}
                // Close the tool batch before the outer loop applies Stop or Cancel.
                SafePointOutcome::Interrupted(_) => break Err("wait cancelled".into()),
                SafePointOutcome::Exit if state.clean_retired => {
                    return error("wait suspended for core shutdown");
                }
                SafePointOutcome::ReplayRevoked | SafePointOutcome::Exit => return exit_run_loop(),
            }
            loop {
                tokio::select! {
                    biased;
                    () = AgentRuntime::wait_clean_stop_retirement(std::sync::Arc::downgrade(&runtime.shared)),
                        if !state.channels.cancel_rx.borrow().is_interrupted() =>
                    {
                        state.clean_retired = true;
                        return error("wait suspended for core shutdown");
                    },
                    // Keep observation alive when discarding a withdrawn input;
                    // receiving a tombstone must not interrupt the wait.
                    result = &mut observation => break 'wait result,
                    _ = quiesce.changed() => break,
                    Some(message) = state.channels.inbox_rx.recv() => {
                        // Inject after ToolResults, never between ToolUse and ToolResult.
                        state.queue_user_message(message);
                        if state.has_wait_interrupting_user_input() {
                            break 'wait user_input_response(runtime, caller, &request);
                        }
                    }
                }
            }
        }
    };
    let mut observations = Observations::default();
    if let Ok(result) = &mut result {
        // If terminal observation won the select, preserve any concurrently
        // queued UI input for delivery after this tool batch as well.
        while let Ok(message) = state.channels.inbox_rx.try_recv() {
            state.queue_user_message(message);
        }
        if state.has_wait_interrupting_user_input() {
            result["user_input_ready"] = Value::Bool(true);
            result["status"] = json!("ready");
        }
        // Consume only the IDs in the returned snapshot, before draining the
        // mailbox so attention and a queued notice cannot report the same ID.
        observations.questions = result.question_ids.clone();
        if deliver_messages {
            if let Err(message) = events::deliver(runtime, caller, result, &mut observations) {
                // Never leave the run Waiting behind an error result. A failed
                // resume cannot be reported better than the delivery error.
                let _ = state.transition(AgentRunPhase::Running, None);
                return error(message);
            }
        } else {
            result["inbox_ready"] = Value::Bool(
                runtime
                    .run_mailbox(caller)
                    .is_ok_and(|mailbox| mailbox.has_interrupting_message()),
            );
        }
    }
    if state.transition(AgentRunPhase::Running, None).is_err() {
        return error("parent run could not resume Running");
    }
    let result = match result {
        Ok(result) => result,
        Err(message) => return error(message),
    };
    let mut advanced = record_observations(state, runtime, &request, &result, &mut observations);
    advanced |= events::observe_events(state, &result, &mut observations);
    let mut dispatch = result.previews.serialize(&result.value);
    observations.completions = result.notices;
    dispatch.observations = observations;
    dispatch.result.progress = Some(if advanced {
        tools::Progress::Advanced
    } else {
        tools::Progress::Stalled
    });
    dispatch
}

/// Derives progress from the exact result. Lifecycle identities travel as typed
/// receipts and are committed at presentation, independently of output ACK, so
/// dropping a result cannot spend its progress and repeated state still stalls.
fn record_observations(
    state: &mut LoopState,
    _runtime: &AgentRuntime,
    request: &WaitRequest,
    result: &WaitResult,
    observations: &mut Observations,
) -> bool {
    let mut advanced = false;
    for run_id in result["completed_run_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let generation = result["runs"]
            .as_array()
            .and_then(|runs| runs.iter().find(|run| run["run_id"] == run_id))
            .and_then(|run| run["turn_generation"].as_u64());
        let notice = result
            .notices
            .iter()
            .find(|notice| notice.child.to_string() == run_id);
        let generation = generation.or_else(|| notice.map(|notice| notice.generation));
        // Other presentation paths (run_output/inbox/auto injection) share the
        // notice even when they did not pass through wait progress accounting.
        if notice.is_none_or(|notice| !notice.observed()) {
            let progress = crate::meta::observations::ChildProgress::new(run_id, generation);
            advanced |= !state.budget.wait_event_observed(&progress.identity());
            observations.child_progress.push(progress);
        }
    }
    let asked = result
        .question_ids
        .iter()
        .any(|id| !request.reported.contains(id));
    let received = result["messages"].as_array().is_some_and(|m| !m.is_empty())
        || result["inbox_ready"] == true
        || result["user_input_ready"] == true
        || result["answer_ready"] == true;
    if asked || received {
        state.budget.mark_progress();
        advanced = true;
    }
    advanced
}

fn user_input_response(
    runtime: &AgentRuntime,
    caller: RunId,
    request: &WaitRequest,
) -> Result<WaitResult, String> {
    let (_, mut result) = events::poll_with(runtime, caller, request, true)?;
    result["user_input_ready"] = Value::Bool(true);
    result["status"] = json!("ready");
    result.value.as_object_mut().unwrap().remove("reasons");
    let evaluated = result["events"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event["kind"] == "evaluation_completed")
    });
    if !evaluated {
        result.value.as_object_mut().unwrap().remove("note");
    }
    result["events"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind":"user_input"}));
    Ok(result)
}

async fn observe(
    runtime: &AgentRuntime,
    caller: RunId,
    request: &WaitRequest,
    mut cancel: watch::Receiver<RunInterrupt>,
) -> Result<WaitResult, String> {
    runtime.observe_questions(request.reported.iter().cloned());
    let mailbox = runtime.run_mailbox(caller).map_err(|e| e.to_string())?;
    // All subscriptions precede the first predicate, including lane/shell.
    let mut questions = runtime.shared.question_version.subscribe();
    let mut turns = runtime.shared.turn_version.subscribe();
    let mut inbox = mailbox.subscribe_version();
    let mut lanes = runtime.shared.lanes.delivery.version.subscribe();
    let mut evaluations = runtime.shared.evaluation_waits.subscribe();
    let executor = request.executor.clone().unwrap_or_else(|| {
        runtime
            .shared
            .executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    });
    let mut shell = executor.subscribe_shell_job_changes();
    let deadline = async {
        match request.deadline {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    loop {
        if cancel.borrow().is_interrupted() {
            return Err("wait cancelled".into());
        }
        let (ready, result) = events::poll(runtime, caller, request)?;
        if ready {
            return Ok(result);
        }
        let sources = runtime.wait_runs(caller, &request.runs)?;
        let mut pending = sources
            .iter()
            .filter(|r| r.phase == AgentRunPhase::Pending)
            .map(|r| runtime.wait(r.id))
            .collect::<FuturesUnordered<_>>();
        tokio::select! {
            biased;
            changed = cancel.changed() => { if changed.is_err() { return Err("wait cancelled".into()); } }
            () = &mut deadline => {
                let (_, mut result) = events::poll_with(runtime, caller, request, true)?;
                result["timed_out"] = Value::Bool(true);
                return Ok(result);
            }
            changed = inbox.changed() => { if changed.is_err() { return Err("mailbox closed".into()); } }
            changed = questions.changed() => { if changed.is_err() { return Err("question notifications closed".into()); } }
            changed = turns.changed() => { if changed.is_err() { return Err("run notifications closed".into()); } }
            changed = lanes.changed() => { if changed.is_err() { return Err("lane notifications closed".into()); } }
            changed = evaluations.changed() => { if changed.is_err() { return Err("evaluation notifications closed".into()); } }
            changed = async { match shell.as_mut() { Some(s) => s.changed().await, None => std::future::pending().await } } => { if changed.is_err() { shell = None; } }
            _ = pending.next(), if !pending.is_empty() => {}
        }
    }
}

pub(in crate::meta) fn terminal(run: &Value) -> bool {
    matches!(
        run["status"].as_str(),
        Some("completed" | "cancelled" | "failed" | "stopped")
    )
}

/// One storage snapshot owns both attention runs and the IDs actually reported.
struct QuestionAttention {
    runs: Vec<RunId>,
    ids: Vec<String>,
}
impl QuestionAttention {
    fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}
fn new_question_runs(
    runtime: &AgentRuntime,
    runs: &[RunId],
    reported: &HashSet<String>,
) -> QuestionAttention {
    let mut attention = QuestionAttention {
        runs: Vec::new(),
        ids: Vec::new(),
    };
    for run in runs {
        let ids: Vec<_> = runtime
            .wait_questions(*run)
            .into_iter()
            .filter(|q| {
                q.is_pending() && !reported.contains(&q.id) && !runtime.question_reported(&q.id)
            })
            .map(|q| q.id)
            .collect();
        if !ids.is_empty() {
            attention.runs.push(*run);
            attention.ids.extend(ids);
        }
    }
    attention
}

/// Marks a result that carries answers to the caller's own questions that are
/// not yet in its history. The answer text is injected once after the tool
/// result by the agent loop, never here.
fn with_answers(mut result: WaitResult, question_ids: Vec<String>) -> WaitResult {
    if !question_ids.is_empty() {
        result["answer_ready"] = Value::Bool(true);
        result["question_ids"] = json!(question_ids);
    }
    result
}

fn response(
    runs: Snapshots,
    attention: QuestionAttention,
    inbox_ready: bool,
    timed_out: Option<bool>,
) -> WaitResult {
    let Snapshots {
        values: runs,
        notices,
        ready_turns,
        previews,
    } = runs;
    let mut result = json!({
        "inbox_ready": inbox_ready,
        "user_input_ready": false,
        "attention_run_ids": attention.runs.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "attention_question_ids": attention.ids,
        "completed_run_ids": runs.iter().filter(|run| terminal(run) || run["run_id"].as_str().is_some_and(|id| ready_turns.contains(id))).map(|run| &run["run_id"]).collect::<Vec<_>>(),
        "runs": runs,
    });
    if let Some(timed_out) = timed_out {
        result["timed_out"] = Value::Bool(timed_out);
    }
    WaitResult {
        question_ids: attention.ids,
        value: result,
        notices,
        previews,
    }
}

#[cfg(test)]
thread_local! {
    // Count the wait's storage-enrichment boundary, including the exact run IDs.
    static SNAPSHOT_READS: std::cell::RefCell<Vec<RunId>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn snapshots(runtime: &AgentRuntime, caller: RunId, runs: &[RunId]) -> Result<Snapshots, String> {
    let mut notices = Vec::new();
    let mut ready_turns = HashSet::new();
    let mut previews = PreviewRedactions::default();
    let values = runs.iter().enumerate()
        .map(|(index, run)| {
            #[cfg(test)]
            SNAPSHOT_READS.with_borrow_mut(|reads| reads.push(*run));
            let output = runtime.run_output(caller, *run).map_err(|error| {
                json!({
                    "code": if matches!(error, crate::RuntimeError::UnknownRun { .. }) { "unknown_run" } else { "wait_denied" },
                    "run_id": run.to_string(),
                    "message": error.to_string(),
                }).to_string()
            })?;
            if let Some(notice) = &output.completion_notice {
                notices.push(notice.clone());
            }
            let ready_turn = output.completion_notice.as_ref().is_some_and(|notice| !notice.observed());
            let mut value = serde_json::to_value(output).map_err(|error| error.to_string())?;
            if ready_turn && value["status"] == "turn_completed" {
                ready_turns.insert(run.to_string());
            }
            let questions = runtime.wait_questions(*run);
            value["needs_user_input"] = Value::Bool(!terminal(&value) && questions.iter().any(|q| q.blocking && q.is_pending()));
            value["has_pending_question"] = Value::Bool(questions.iter().any(|q| q.is_pending()));
            for (field, limit) in [("output", OUTPUT_BYTES), ("reason", REASON_BYTES)] {
                let truncated = value[field].as_str().is_some_and(|text| text.len() > limit);
                if truncated {
                    let text = value[field].as_str().expect("string checked above");
                    let mut end = limit;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    value[field] = Value::String(previews.bound(text, end, || format!("/runs/{index}/{field}"))?);
                }
                value[format!("{field}_truncated")] = Value::Bool(truncated);
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Snapshots {
        values,
        notices,
        ready_turns,
        previews,
    })
}

#[cfg(test)]
mod tests;
