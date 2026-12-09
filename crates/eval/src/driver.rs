//! Drive one replay: start the recorded first request, let the simulated user
//! answer and follow up at turn boundaries, and stop at the user's finish, the
//! root run's own end, or a budget (ADR 0036 §5, §6).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use config::EvalBudgetConfig;
use event_bus::{
    AgentRunPhase, DiagnosticSeverity, Event, EventBus, EventKind, LifecycleEvent, MessageEvent,
    ProviderEvent, RequestPurpose, ToolEvent, event::diagnostic_codes,
};
use runtime::{AgentRuntime, AnswerQuestionError, GroupAnswerOutcome, RunConfig, StopScope};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

use crate::conversation::Entry;
use crate::cost::{Cost, PriceTable, RequestUsage};
use crate::simulator::{Action, PendingQuestion, UserSimulator};
use crate::source::OriginalThread;

/// The most a replay's runs are given, all together, to stop once asked to.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);
const INPUT_SUMMARY_CHARS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Completed,
    Incomplete,
    Failed,
    PrepareFailed,
}

/// A request the replay refused because it would leave the evaluation environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeniedRequest {
    pub tool: String,
    pub input: String,
    pub reason: String,
}

/// The root run's completed output, as the runtime registry held it when the
/// conversation ended and before the root was stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FinalOutput {
    /// The replay never started a root run.
    #[default]
    NotStarted,
    /// The replay did not complete: no output is final.
    NotCompleted,
    /// The replay completed but the root left no non-empty output.
    NoFinalOutput,
    Available {
        source: FinalSource,
        text: String,
    },
}

/// Which registry field the final output came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinalSource {
    /// The root's `Done` result (an explicit `finish`).
    CompletedRun,
    /// The root's last completed interactive turn.
    CompletedTurn,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayOutcome {
    pub status: Status,
    pub reason: String,
    pub user_turns: u32,
    pub tokens: u64,
    pub tool_calls: u32,
    pub elapsed_ms: u64,
    pub denied_requests: Vec<DeniedRequest>,
    #[serde(skip)]
    pub conversation: Vec<Entry>,
    #[serde(skip)]
    pub final_output: FinalOutput,
}

/// Asks a replay to stop where it is: it observes `true`. Whoever holds the
/// sender decides; a dropped sender asks nothing.
pub type CancelSignal = watch::Receiver<bool>;

pub struct Replay<'a> {
    pub runtime: &'a AgentRuntime,
    pub bus: &'a Arc<EventBus>,
    pub thread: &'a OriginalThread,
    pub simulator: &'a UserSimulator,
    pub budget: &'a EvalBudgetConfig,
    /// Prices the cost budget is measured with.
    pub prices: Arc<PriceTable>,
    /// Authority for the root run and every follow-up sent to it.
    pub chat: RunConfig,
    /// A stop request: the replay ends as `incomplete`, and the root run and
    /// its subtree are stopped and awaited before the driver returns.
    pub cancel: Option<CancelSignal>,
}

pub(crate) fn is_cancelled(cancel: Option<&CancelSignal>) -> bool {
    cancel.is_some_and(|cancel| *cancel.borrow())
}

async fn cancelled(cancel: Option<&CancelSignal>) {
    if let Some(cancel) = cancel {
        let mut cancel = cancel.clone();
        if cancel.wait_for(|requested| *requested).await.is_ok() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// Stops the root run's subtree when the driver is dropped before it did so
/// itself (its task was aborted). A drop cannot await the stop: it only
/// requests it, and never fails.
struct StopOnDrop<'a> {
    runtime: &'a AgentRuntime,
    root: Option<runtime::RunId>,
}

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            let _ = self.runtime.stop(root, StopScope::Subtree);
        }
    }
}

#[derive(Default)]
struct Observed {
    root: Option<String>,
    root_phase: Option<AgentRunPhase>,
    root_reason: Option<String>,
    turns_completed: u64,
    conversation: Vec<Entry>,
    pending: Vec<PendingQuestion>,
    /// Questions known to be answered. A question never becomes pending again, so the
    /// simulated user is not asked to answer one a second time, whether the answer was
    /// its own or the event reporting it was missed or arrives late.
    answered: HashSet<String>,
    tokens: u64,
    /// Priced agent requests; what the cost budget is checked against.
    cost: Cost,
    /// A request was charged at a price that is not its own (see
    /// [`PriceTable::prices_every_token_kind`]), so `cost` may undercount it.
    substituted_price: bool,
    prices: Option<Arc<PriceTable>>,
    tool_calls: u32,
    denied: Vec<DeniedRequest>,
    tool_inputs: HashMap<String, (String, String)>,
    /// Events the observer skipped because it fell behind the bus.
    lagged_events: u64,
}

impl Observed {
    fn is_root(&self, run_id: &str) -> bool {
        self.root.as_deref() == Some(run_id)
    }

    fn mark_answered(&mut self, id: &str) {
        self.pending.retain(|pending| pending.id != id);
        self.answered.insert(id.to_owned());
    }

    fn observe(&mut self, event: &Event, bus: &EventBus) {
        match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStarted {
                run_id,
                parent_run_id: None,
                ..
            }) if self.root.is_none() => self.root = Some(run_id.clone()),
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) if self.is_root(run_id) => {
                self.root_phase = Some(*to);
                self.root_reason.clone_from(reason);
            }
            EventKind::Lifecycle(LifecycleEvent::TurnCompleted { run_id, .. })
                if self.is_root(run_id) =>
            {
                self.turns_completed += 1;
            }
            EventKind::Message(MessageEvent::MessageCompleted { run_id, text })
                if self.is_root(run_id) && !text.trim().is_empty() =>
            {
                self.conversation
                    .push(Entry::Assistant { text: text.clone() });
            }
            // The root's final report is published by `finish`, not as a model
            // response, so it reaches the user only through this event. A report
            // that repeats the response just shown is not shown twice.
            EventKind::Message(MessageEvent::FinalResultPublished { run_id, text })
                if self.is_root(run_id)
                    && !text.trim().is_empty()
                    && !matches!(
                        self.conversation.last(),
                        Some(Entry::Assistant { text: last }) if last == text
                    ) =>
            {
                self.conversation
                    .push(Entry::Assistant { text: text.clone() });
            }
            EventKind::Tool(ToolEvent::UserQuestionUpdated { question })
                if question.is_user_visible() && self.is_root(&question.root_run_id) =>
            {
                // Answered or cancelled: either way there is nothing left to answer.
                if question.is_terminal() {
                    self.mark_answered(&question.id);
                } else if !self.answered.contains(&question.id)
                    && !self.pending.iter().any(|pending| pending.id == question.id)
                {
                    self.conversation.push(Entry::Question {
                        id: question.id.clone(),
                        title: question.prompt_text(),
                        options: question.options.clone(),
                    });
                    self.pending.push(PendingQuestion {
                        id: question.id.clone(),
                        title: question.prompt_text(),
                        group_title: question.group_title.clone(),
                        options: question.options.clone(),
                        group_id: question.group_id.clone(),
                        group_size: question.group_size,
                    });
                }
            }
            EventKind::Tool(ToolEvent::ToolStarted {
                tool_name,
                call_id,
                input,
                ..
            }) => {
                self.tool_calls = self.tool_calls.saturating_add(1);
                self.tool_inputs.insert(
                    call_id.clone(),
                    (tool_name.clone(), summary(input.as_ref())),
                );
            }
            EventKind::Tool(ToolEvent::ApprovalRequested {
                tool_name,
                call_id,
                input,
                ..
            }) => {
                if let Some(registry) = sandbox::approval::ApprovalRegistry::existing(bus) {
                    let _ = registry.resolve_presented(
                        &(call_id.clone()),
                        false,
                        sandbox::approval::ApprovalProvenance {
                            actor: sandbox::approval::ApprovalActor::Agent,
                            surface: sandbox::approval::ApprovalSurface::None,
                        },
                    );
                }
                self.denied.push(DeniedRequest {
                    tool: tool_name.clone(),
                    input: summary(input.as_ref()),
                    reason: "approval requests are denied in evaluation replays".into(),
                });
            }
            EventKind::Diagnostic(diagnostic)
                if diagnostic.source == "sandbox"
                    && diagnostic.code == diagnostic_codes::ESCALATION_REVIEW
                    && diagnostic.severity == DiagnosticSeverity::Warning =>
            {
                let (tool, input) = diagnostic
                    .call_id
                    .as_ref()
                    .and_then(|call| self.tool_inputs.get(call))
                    .cloned()
                    .unwrap_or_default();
                self.denied.push(DeniedRequest {
                    tool,
                    input,
                    reason: diagnostic.detail.clone(),
                });
            }
            EventKind::Provider(ProviderEvent::RequestCompleted {
                input_tokens,
                output_tokens,
                purpose,
                ..
            }) if *purpose != Some(RequestPurpose::UserSimulation) => {
                self.tokens = self
                    .tokens
                    .saturating_add(*input_tokens)
                    .saturating_add(*output_tokens);
                if let (Some(prices), Some(usage)) =
                    (&self.prices, RequestUsage::from_event(&event.kind))
                {
                    let cost = prices.cost([&usage]);
                    self.substituted_price |=
                        cost.is_complete() && !prices.prices_every_token_kind(&usage);
                    self.cost.add(&cost);
                }
            }
            _ => {}
        }
    }

    /// Why the cost budget did not see every request in full, if so.
    fn cost_note(&self) -> Option<&'static str> {
        (!self.cost.is_complete() || self.substituted_price).then_some(
            "cost budget counted only the priced part of the requests of models with a missing price, \
             a missing price for a token kind or speed, or unreported usage",
        )
    }

    fn budget_breach(&self, budget: &EvalBudgetConfig) -> Option<String> {
        // Written so that a NaN limit is exceeded at once instead of never.
        let within = self.cost.usd <= budget.max_cost_usd;
        if !within {
            return Some(format!(
                "cost budget exhausted (${:.2} > ${:.2})",
                self.cost.usd, budget.max_cost_usd
            ));
        }
        (self.tool_calls > budget.max_tool_calls).then(|| {
            format!(
                "tool call budget exhausted ({} > {})",
                self.tool_calls, budget.max_tool_calls
            )
        })
    }
}

fn summary(input: Option<&serde_json::Value>) -> String {
    let text = input.map(crate::safe::json).unwrap_or_default();
    match text.char_indices().nth(INPUT_SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

struct Observer {
    state: Arc<Mutex<Observed>>,
    changed: watch::Receiver<u64>,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Observer {
    fn start(bus: &Arc<EventBus>, prices: Arc<PriceTable>) -> Self {
        let state = Arc::new(Mutex::new(Observed {
            prices: Some(prices),
            ..Observed::default()
        }));
        let (notify, changed) = watch::channel(0_u64);
        let (stop, mut stopped) = oneshot::channel();
        let mut receiver = bus.subscribe();
        let bus = Arc::clone(bus);
        let observed = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = receiver.recv() => match event {
                        Ok(event) => {
                            lock(&observed).observe(&event, &bus);
                            notify.send_modify(|version| *version = version.wrapping_add(1));
                        }
                        Err(event_bus::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "evaluation replay observer lagged");
                            let mut state = lock(&observed);
                            state.lagged_events = state.lagged_events.saturating_add(skipped);
                        }
                        Err(event_bus::RecvError::Closed) => break,
                    },
                    _ = &mut stopped => {
                        let (pending, skipped) = receiver.drain_pending_snapshot_counting_lag();
                        let mut state = lock(&observed);
                        state.lagged_events = state.lagged_events.saturating_add(skipped);
                        for event in pending {
                            state.observe(&event, &bus);
                        }
                        break;
                    }
                }
            }
        });
        Self {
            state,
            changed,
            stop: Some(stop),
            task,
        }
    }

    async fn finish(mut self) -> Observed {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = (&mut self.task).await;
        std::mem::take(&mut *lock(&self.state))
    }
}

fn lock(state: &Mutex<Observed>) -> std::sync::MutexGuard<'_, Observed> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the driver asks of the question store. The runtime is the only implementation
/// outside tests, which use the seam to answer a question at the exact moment between
/// the driver's last check and its answer.
trait Desk: Sync {
    fn is_answered(&self, id: &str) -> bool;
    /// Answers every question of one group at once, or none.
    fn answer_group(
        &self,
        group_id: &str,
        answers: &[(String, String)],
    ) -> Result<GroupOutcome, String>;
}

/// What an answer to a group did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupOutcome {
    Recorded,
    /// Answered by someone else after the last check.
    AlreadyAnswered,
}

impl Desk for AgentRuntime {
    fn is_answered(&self, id: &str) -> bool {
        self.user_question(id)
            .ok()
            .flatten()
            .is_some_and(|question| question.is_terminal())
    }

    fn answer_group(
        &self,
        group_id: &str,
        answers: &[(String, String)],
    ) -> Result<GroupOutcome, String> {
        let items: Vec<storage::GroupAnswerItem> = answers
            .iter()
            .map(|(id, text)| storage::GroupAnswerItem {
                question_id: id.clone(),
                answer: text.clone(),
                expected_routing_revision: None,
            })
            .collect();
        match self.answer_user_question_group_from_host(group_id, &items) {
            Ok(GroupAnswerOutcome::Recorded { .. }) => Ok(GroupOutcome::Recorded),
            Ok(GroupAnswerOutcome::Repeated { .. })
            | Err(AnswerQuestionError::AlreadyAnswered | AnswerQuestionError::Cancelled) => {
                Ok(GroupOutcome::AlreadyAnswered)
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Run the replay to its end and report what happened. Never fails: every
/// problem becomes a `failed` outcome with its reason.
pub async fn drive(replay: Replay<'_>) -> ReplayOutcome {
    let desk = replay.runtime;
    drive_with(replay, desk).await
}

async fn drive_with(replay: Replay<'_>, desk: &dyn Desk) -> ReplayOutcome {
    let started = Instant::now();
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(replay.budget.max_elapsed_secs);
    let mut observer = Observer::start(replay.bus, Arc::clone(&replay.prices));
    let initial = replay.thread.initial_prompt().to_owned();
    lock(&observer.state).conversation.push(Entry::User {
        text: initial.clone(),
    });
    let root = if is_cancelled(replay.cancel.as_ref()) {
        None
    } else {
        Some(replay.runtime.delegate_chat(
            &replay.thread.thread_id,
            replay.thread.role,
            initial,
            replay.chat.clone(),
        ))
    };
    let mut user_turns = 1_u32;
    let mut final_output = FinalOutput::NotStarted;
    let (status, reason) = match root {
        None => (
            Status::Incomplete,
            "cancelled before the replay started".to_owned(),
        ),
        Some(Err(error)) => (
            Status::Failed,
            format!("the replay could not start: {error}"),
        ),
        Some(Ok(root)) => {
            let mut stop_on_drop = StopOnDrop {
                runtime: replay.runtime,
                root: Some(root),
            };
            let ended = converse(
                &replay,
                desk,
                root,
                &mut observer,
                &mut user_turns,
                deadline,
            )
            .await;
            final_output = capture_final_output(replay.runtime, root, ended.0);
            let stopped = match ended.0 {
                Status::Incomplete => replay.runtime.cancel_subtree(root),
                _ => replay.runtime.stop(root, StopScope::Subtree),
            };
            stop_on_drop.root = None;
            if let Err(error) = stopped {
                tracing::debug!(%error, "replay root was already gone");
            }
            settle(replay.runtime).await;
            ended
        }
    };
    let observed = observer.finish().await;
    let reason = match missing_report(status, &observed) {
        Some(note) => {
            tracing::warn!(%note, "evaluation replay conversation is incomplete");
            format!("{reason}; {note}")
        }
        None => reason,
    };
    let reason = match observed.cost_note() {
        Some(note) => {
            tracing::warn!(note, "evaluation replay cost is incomplete");
            format!("{reason}; {note}")
        }
        None => reason,
    };
    ReplayOutcome {
        status,
        reason,
        user_turns,
        tokens: observed.tokens,
        tool_calls: observed.tool_calls,
        elapsed_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        denied_requests: observed.denied,
        conversation: observed.conversation,
        final_output,
    }
}

/// The root's completed output, read from the runtime registry once the
/// conversation has ended as `status` and before the root is stopped.
fn capture_final_output(
    runtime: &AgentRuntime,
    root: runtime::RunId,
    status: Status,
) -> FinalOutput {
    use runtime::HostCompletedOutput;
    if status != Status::Completed {
        return FinalOutput::NotCompleted;
    }
    let (source, body) = match runtime.host_completed_output(root) {
        Some(HostCompletedOutput::Finished(body)) => (FinalSource::CompletedRun, body),
        Some(HostCompletedOutput::TurnCompleted(body)) => (FinalSource::CompletedTurn, body),
        Some(HostCompletedOutput::NotCompleted(_)) | None => return FinalOutput::NoFinalOutput,
    };
    match body {
        Some(text) if !text.trim().is_empty() => FinalOutput::Available { source, text },
        _ => FinalOutput::NoFinalOutput,
    }
}

/// A note for a completed replay whose conversation ends with the user's input,
/// without the root's answer to it, so the lost final report is visible in the
/// outcome instead of being mistaken for a replay that never produced one.
fn missing_report(status: Status, observed: &Observed) -> Option<String> {
    if status != Status::Completed
        || !matches!(
            observed.conversation.last(),
            Some(Entry::User { .. } | Entry::Answer { .. })
        )
    {
        return None;
    }
    let mut note = "the root run's final report is missing from the conversation".to_owned();
    if observed.lagged_events > 0 {
        note.push_str(&format!(
            " (the observer skipped {} events after falling behind the event bus)",
            observed.lagged_events
        ));
    }
    Some(note)
}

/// Drop pending questions that are already answered. The observer's view of a
/// question depends on the bus event that reports its answer, which a lagging
/// observer can miss, so the question store is consulted before the simulated
/// user is asked about one.
fn reconcile_answered(state: &Mutex<Observed>, is_answered: impl Fn(&str) -> bool) {
    let ids: Vec<String> = lock(state)
        .pending
        .iter()
        .map(|question| question.id.clone())
        .collect();
    for id in ids {
        if is_answered(&id) {
            lock(state).mark_answered(&id);
        }
    }
}

/// The first group whose questions are all pending, in the order they were asked.
fn first_complete_group(pending: &[PendingQuestion]) -> Option<Vec<PendingQuestion>> {
    pending.iter().find_map(|first| {
        let members: Vec<PendingQuestion> = pending
            .iter()
            .filter(|question| question.group_id == first.group_id)
            .cloned()
            .collect();
        (members.len() >= first.group_size as usize).then_some(members)
    })
}

async fn converse(
    replay: &Replay<'_>,
    desk: &dyn Desk,
    root: runtime::RunId,
    observer: &mut Observer,
    user_turns: &mut u32,
    deadline: tokio::time::Instant,
) -> (Status, String) {
    let elapsed = || {
        (
            Status::Incomplete,
            format!(
                "elapsed time budget exhausted ({} s)",
                replay.budget.max_elapsed_secs
            ),
        )
    };
    let stopped_by_request = || {
        (
            Status::Incomplete,
            "cancelled: the evaluation was asked to stop".to_owned(),
        )
    };
    let mut handled_turns = 0;
    let mut shown = HashSet::new();
    let is_answered = |id: &str| desk.is_answered(id);
    loop {
        if is_cancelled(replay.cancel.as_ref()) {
            return stopped_by_request();
        }
        reconcile_answered(&observer.state, is_answered);
        let (conversation, pending) = {
            let state = lock(&observer.state);
            if let Some(breach) = state.budget_breach(replay.budget) {
                return (Status::Incomplete, breach);
            }
            if state
                .root
                .as_deref()
                .is_some_and(|known| known != root.to_string())
            {
                return (
                    Status::Failed,
                    "the replay started an unexpected root run".into(),
                );
            }
            let detail = || {
                state
                    .root_reason
                    .as_deref()
                    .map_or_else(String::new, |reason| format!(": {reason}"))
            };
            match state.root_phase {
                Some(AgentRunPhase::Done) => {
                    return (
                        Status::Completed,
                        format!("the root run finished{}", detail()),
                    );
                }
                Some(AgentRunPhase::Error) => {
                    return (Status::Failed, format!("the root run failed{}", detail()));
                }
                Some(AgentRunPhase::Stopped) => {
                    return (Status::Failed, format!("the root run stopped{}", detail()));
                }
                _ => {}
            }
            // Only a whole group is put to the user: its questions are answered together.
            let group = first_complete_group(&state.pending);
            let unseen = group
                .as_deref()
                .is_some_and(|group| group.iter().any(|question| !shown.contains(&question.id)));
            if state.turns_completed <= handled_turns && !unseen {
                (None, None)
            } else {
                handled_turns = state.turns_completed;
                shown.extend(group.iter().flatten().map(|question| question.id.clone()));
                (Some(state.conversation.clone()), group)
            }
        };
        let Some(conversation) = conversation else {
            tokio::select! {
                changed = observer.changed.changed() => if changed.is_err() {
                    return (Status::Failed, "the replay's event bus closed".into());
                },
                () = tokio::time::sleep_until(deadline) => return elapsed(),
                () = cancelled(replay.cancel.as_ref()) => return stopped_by_request(),
            }
            continue;
        };
        let decision = tokio::select! {
            decision = replay.simulator.decide(&replay.thread.turns, &conversation, pending.as_ref().and_then(|group| group.first())) => decision,
            () = tokio::time::sleep_until(deadline) => return elapsed(),
            () = cancelled(replay.cancel.as_ref()) => return stopped_by_request(),
        };
        let decision = match decision {
            Ok(decision) => decision,
            Err(error) => return (Status::Failed, error.to_string()),
        };
        // The decision took a while; a question answered meanwhile must not be
        // answered again, and the decision about it is dropped.
        if let (Action::Answer, Some(group)) = (decision.action, &pending) {
            reconcile_answered(&observer.state, is_answered);
            let answered = lock(&observer.state);
            if group
                .iter()
                .any(|question| answered.answered.contains(&question.id))
            {
                continue;
            }
        }
        if decision.action == Action::Finish {
            return (
                Status::Completed,
                format!("the simulated user finished: {}", decision.reason),
            );
        }
        if *user_turns >= replay.budget.max_user_turns {
            return (
                Status::Incomplete,
                format!(
                    "user turn budget exhausted ({})",
                    replay.budget.max_user_turns
                ),
            );
        }
        let sent = match (decision.action, pending) {
            (Action::Answer, Some(group)) => {
                // The first decision answers the first question; the others are decided
                // one by one, and the group is written once with every answer.
                let mut texts = vec![decision.text.clone()];
                for question in group.iter().skip(1) {
                    let next = tokio::select! {
                        next = replay.simulator.decide(&replay.thread.turns, &conversation, Some(question)) => next,
                        () = tokio::time::sleep_until(deadline) => return elapsed(),
                        () = cancelled(replay.cancel.as_ref()) => return stopped_by_request(),
                    };
                    match next {
                        Ok(next) => texts.push(next.text),
                        Err(error) => return (Status::Failed, error.to_string()),
                    }
                }
                let answers: Vec<(String, String)> = group
                    .iter()
                    .zip(&texts)
                    .map(|(question, text)| (question.id.clone(), text.clone()))
                    .collect();
                match desk.answer_group(&group[0].group_id, &answers) {
                    Ok(GroupOutcome::Recorded) => Ok(group
                        .iter()
                        .zip(texts)
                        .map(|(question, text)| Entry::Answer {
                            question_id: question.id.clone(),
                            title: question.title.clone(),
                            text,
                        })
                        .collect::<Vec<_>>()),
                    // Answered by someone else after the last check: the decision was
                    // made for a group that no longer waits. It is dropped, not
                    // counted as a user turn nor recorded as the user's answer.
                    Ok(GroupOutcome::AlreadyAnswered) => {
                        let mut state = lock(&observer.state);
                        for question in &group {
                            state.mark_answered(&question.id);
                        }
                        continue;
                    }
                    Err(error) => Err(error),
                }
            }
            _ => replay
                .runtime
                .continue_goal(root, decision.text.clone(), replay.chat.clone())
                .map(|_| {
                    vec![Entry::User {
                        text: decision.text,
                    }]
                })
                .map_err(|error| error.to_string()),
        };
        match sent {
            Ok(entries) => {
                *user_turns += 1;
                let mut state = lock(&observer.state);
                for entry in entries {
                    if let Entry::Answer { question_id, .. } = &entry {
                        state.mark_answered(question_id);
                    }
                    state.conversation.push(entry);
                }
            }
            Err(error) => {
                return (
                    Status::Failed,
                    format!("the simulated user's input was rejected: {error}"),
                );
            }
        }
    }
}

async fn settle(runtime: &AgentRuntime) {
    // One deadline for all of them: the runs were asked to stop together, so
    // the bound does not grow with their number.
    let waited = tokio::time::timeout(SETTLE_TIMEOUT, async {
        for agent in runtime.list_agents() {
            let _ = runtime.wait(agent.run_id).await;
        }
    })
    .await;
    if waited.is_err() {
        tracing::warn!("replay runs did not stop in time");
    }
}

#[cfg(test)]
mod tests;
