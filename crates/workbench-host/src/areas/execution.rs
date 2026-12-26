//! Host service of the `execution` area: runs, goals and ledgers.
//!
//! The runtime supplies live runs and storage supplies saved runs not held by
//! the runtime. For a live run the projection's observed model takes precedence
//! over the runtime's initial selection. Nothing a client asks for here reaches
//! a provider: the service only reads.
use std::collections::{BTreeMap, BTreeSet};

use event_bus::RecvError;
use event_bus::{AgentRunPhase, EventKind, OrchestratorEvent, ThreadGoalPhase};
use runtime::AgentRuntime;
use workbench_protocol::errors::{ErrorCode, WorkbenchError};
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::{GoalId, RunId, ThreadId};
use workbench_protocol::namespaces::execution::{
    GoalCheckView, GoalPhase, GoalView, LearningStage, LearningStageView, LedgerView,
    MAX_EXECUTION_ITEMS, MAX_ITEM_TEXT_BYTES, MAX_LEARNING_STAGES, MAX_LEDGER_BYTES, RunDetail,
    RunDetailsQuery, RunLifecycle, RunRef, RunScope, RunSource, RunTerminalReason, ThreadExecution,
};
use workbench_protocol::namespaces::{ExecutionEvent, ExecutionQuery, ExecutionReply};
use workbench_protocol::queries::{Query, QueryReply};
use workbench_protocol::views::{Page, RunPhase, RunRole, RunSummary};
use workbench_protocol::wire::{Revision, Sequence, UnixMillis};

mod plan;
pub mod side_commands;
use super::{AreaHandles, ProjectionSource};
use crate::bootstrap::BootstrapError;
use crate::queries::{Pager, error, protected_text, revision, storage_error, text};

/// The `execution` service, reached from `ingress/namespaces/execution.rs` as
/// `self.areas.execution`.
#[derive(Default)]
pub struct ExecutionArea {
    runtime: Option<AgentRuntime>,
    pager: Pager,
    plan_links: plan::PlanLinkSkips,
    projection: Option<ProjectionSource>,
    side_questions: Option<side_commands::SideQuestions>,
}

impl ExecutionArea {
    pub(super) fn new(handles: &AreaHandles) -> Result<Self, BootstrapError> {
        let source = handles.source("execution")?;
        let area = Self::with_runtime(handles.runtime.clone())
            .with_projection(source.clone())
            .with_side_questions(handles.tasks.clone(), source.clone());
        let runtime = handles.runtime.clone();
        let mut learning = runtime.subscribe_learning_changes();
        let mut events = handles.bus.subscribe();
        // One task serves both what the bus reports and what learning jobs change.
        handles
            .tasks
            .spawn("execution-events", move |mut stop| async move {
                let mut seen = BTreeMap::new();
                publish_learning_changes(&runtime, &source, &mut seen);
                loop {
                    tokio::select! {
                        () = stop.stopped() => break,
                        event = events.recv() => match event {
                            Ok(event) => publish_change(&runtime, &source, &event.kind),
                            Err(RecvError::Lagged(_)) => {}
                            Err(RecvError::Closed) => break,
                        },
                        changed = learning.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            publish_learning_changes(&runtime, &source, &mut seen);
                        }
                    }
                }
                Ok(())
            })
            .map_err(|error| BootstrapError::from(error.to_string()))?;
        Ok(area)
    }

    /// A service over `runtime` with no event task: what a test of the read
    /// side needs.
    pub fn with_runtime(runtime: AgentRuntime) -> Self {
        Self {
            runtime: Some(runtime),
            ..Self::default()
        }
    }

    pub(crate) fn with_projection(mut self, source: ProjectionSource) -> Self {
        self.projection = Some(source);
        self
    }

    /// Accept a side question about `thread`, whose conversation root is `root`.
    ///
    /// # Errors
    /// As [`side_commands::SideQuestions::ask`]; `UnsupportedCapability` without a wired service.
    pub fn ask_btw(
        &self,
        root: Option<runtime::RunId>,
        ask: &workbench_protocol::namespaces::execution::AskBtw,
        accepted: crate::bootstrap::restart::HostCommandPermit,
    ) -> Result<side_commands::AcceptedBtw, WorkbenchError> {
        self.side_questions()?
            .ask(self.runtime()?, root, ask, accepted)
    }

    /// # Errors
    /// `NotFound` for an unknown side question.
    pub fn cancel_btw(
        &self,
        id: &workbench_protocol::ids::OperationId,
    ) -> Result<side_commands::AcceptedBtw, WorkbenchError> {
        self.side_questions()?.cancel(id)
    }

    /// # Errors
    /// `NotFound` for an unknown side question.
    pub fn get_btw(
        &self,
        id: &workbench_protocol::ids::OperationId,
    ) -> Result<workbench_protocol::namespaces::execution::BtwView, WorkbenchError> {
        self.side_questions()?.get(id)
    }

    fn side_questions(&self) -> Result<&side_commands::SideQuestions, WorkbenchError> {
        self.side_questions.as_ref().ok_or_else(|| {
            error(
                ErrorCode::UnsupportedCapability,
                "side questions are not available in this host",
            )
        })
    }

    /// The same service with side questions answered by tasks of `tasks`, which tell
    /// their changes through `source`.
    pub fn with_side_questions(
        mut self,
        tasks: super::AreaTasks,
        source: ProjectionSource,
    ) -> Self {
        self.side_questions = Some(side_commands::SideQuestions::new(tasks, source));
        self
    }

    fn runtime(&self) -> Result<&AgentRuntime, WorkbenchError> {
        self.runtime
            .as_ref()
            .ok_or_else(|| error(ErrorCode::NotFound, "the execution service is not wired"))
    }

    /// Answer a query this area owns; `query` is the whole request, which the
    /// paging cursor is checked against.
    ///
    /// # Errors
    /// `NotFound` for an unknown thread or run, `Conflict` for a cursor that
    /// belongs to another query or snapshot, `StorageUnavailable`.
    pub fn query(&self, query: &Query, q: &ExecutionQuery) -> Result<QueryReply, WorkbenchError> {
        let runtime = self.runtime()?;
        q.validate(&workbench_protocol::handshake::WireLimits::default())
            .map_err(WorkbenchError::from)?;
        if let Some(reply) = plan::query(runtime, &self.plan_links, q)? {
            return Ok(QueryReply::Execution(reply));
        }
        let reply = match q {
            ExecutionQuery::ListRuns(_) | ExecutionQuery::ReadShellOutput(_) => {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "answered by the projection",
                ));
            }
            ExecutionQuery::ListRunDetails(q) => {
                ExecutionReply::RunDetails(self.list_run_details(runtime, query, q)?)
            }
            ExecutionQuery::GetRun(RunRef { thread, run }) => {
                let runs = self.run_details(runtime, thread)?;
                ExecutionReply::Run(Box::new(
                    runs.into_iter()
                        .find(|detail| detail.summary.id == *run)
                        .ok_or_else(|| error(ErrorCode::NotFound, "unknown run"))?,
                ))
            }
            ExecutionQuery::GetThreadExecution(target) => ExecutionReply::ThreadExecution(
                Box::new(thread_execution(runtime, &target.thread)?),
            ),
            ExecutionQuery::GetInvocation(_) | ExecutionQuery::GetBtw(_) => {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "answered by the invocation registry",
                ));
            }
            ExecutionQuery::GetConversationPlan(_)
            | ExecutionQuery::ReadConversationPlanTree(_)
            | ExecutionQuery::GetConversationPlanTask(_)
            | ExecutionQuery::ReadConversationPlanHistory(_) => {
                unreachable!("plan queries handled above")
            }
        };
        Ok(QueryReply::Execution(reply))
    }

    fn list_run_details(
        &self,
        runtime: &AgentRuntime,
        query: &Query,
        q: &RunDetailsQuery,
    ) -> Result<Page<RunDetail>, WorkbenchError> {
        let runs = self.run_details(runtime, &q.thread)?;
        let mut items: Vec<RunDetail> = runs
            .into_iter()
            .filter(|detail| match &q.scope {
                RunScope::Roots => detail.summary.parent_run.is_none(),
                RunScope::Children { parent } => detail.summary.parent_run.as_ref() == Some(parent),
            })
            .collect();
        if matches!(&q.scope, RunScope::Children { .. }) {
            // Before the page and its revision are computed, so every page continues the same
            // newest-first order (see `RunId::cmp_newest_first`).
            items.sort_by(|left, right| left.summary.id.cmp_newest_first(&right.summary.id));
        }
        let mut key = query.clone();
        if let Query::Execution(ExecutionQuery::ListRunDetails(q)) = &mut key {
            q.page.cursor = None;
        }
        self.pager.page(
            &serde_json::to_string(&key).expect("serializable query"),
            &items,
            &q.page,
            revision(&items),
        )
    }

    fn run_details(
        &self,
        runtime: &AgentRuntime,
        thread: &ThreadId,
    ) -> Result<Vec<RunDetail>, WorkbenchError> {
        let mut runs = thread_runs(runtime, thread)?;
        if let Some(projection) = &self.projection {
            let mut models = projection.observed_models(
                runs.iter()
                    .filter(|run| run.source == RunSource::Live)
                    .map(|run| run.summary.id.clone()),
            );
            for run in &mut runs {
                if let Some(model) = models.remove(&run.summary.id) {
                    run.model = Some(model);
                    run.revision = Revision(0);
                    run.revision = revision(run);
                }
            }
        }
        Ok(runs)
    }
}

/// The thread a run belongs to: the saved binding (or its ancestor's), else the thread named
/// by a live conversation root.
fn thread_of_run(runtime: &AgentRuntime, run_id: &str) -> Option<String> {
    let saved = runtime
        .with_storage_reader(|db| db.thread_of_run(run_id))
        .ok()
        .flatten()
        .flatten()
        .map(|row| row.thread_id);
    saved.or_else(|| {
        runtime
            .list_agents()
            .iter()
            .find(|agent| agent.run_id.to_string() == run_id)
            .and_then(|agent| storage::threads::parse_chat_run_name(&agent.name))
            .map(|(_, thread)| thread.to_owned())
    })
}

fn publish_change(runtime: &AgentRuntime, source: &ProjectionSource, kind: &EventKind) {
    if let EventKind::ConversationPlan(change) = kind {
        if let Ok(thread) = ThreadId::new(change.thread_id()) {
            let event = ExecutionEvent::ConversationPlanChanged {
                thread,
                revision: Revision(change.revision()),
            };
            if let Err(error) = source.publish(UiEvent::Execution(event)) {
                tracing::warn!(?error.code, "plan invalidation was not published");
            }
        }
        return;
    }
    let thread = match kind {
        EventKind::Orchestrator(OrchestratorEvent::ThreadGoalUpdated { snapshot }) => {
            snapshot.thread_id.clone()
        }
        // A working note does not change the goal; the thread that owns the run is
        // told that its execution view (which carries the latest note) changed.
        EventKind::Ledger(event_bus::LedgerEvent::RunLedgerAppended { run_id, .. }) => {
            let Some(thread) = thread_of_run(runtime, run_id) else {
                return;
            };
            thread
        }
        _ => return,
    };
    let Ok(thread_id) = ThreadId::new(&thread) else {
        return;
    };
    let event = execution_changed(runtime, thread_id);
    if let Err(error) = source.publish(UiEvent::Execution(event)) {
        tracing::warn!(?error.code, "execution event was not published");
    }
}

pub(crate) fn execution_changed(runtime: &AgentRuntime, thread: ThreadId) -> ExecutionEvent {
    ExecutionEvent::ThreadExecutionChanged {
        goal: runtime
            .thread_goal(thread.as_str())
            .and_then(|goal| goal_view(&goal)),
        thread,
    }
}

fn run_phase(phase: AgentRunPhase) -> RunPhase {
    match phase {
        AgentRunPhase::Pending => RunPhase::Pending,
        AgentRunPhase::Running => RunPhase::Running,
        AgentRunPhase::Waiting => RunPhase::WaitingForUser,
        AgentRunPhase::Stopped => RunPhase::Cancelled,
        AgentRunPhase::Done => RunPhase::Done,
        AgentRunPhase::Error => RunPhase::Failed,
    }
}

/// The role a run's saved or live role name stands for; the names are those of
/// `runtime::Role` (its `name` and `config_key`, with the legacy `oracle`).
pub(crate) fn run_role(value: &str) -> RunRole {
    match value.to_ascii_lowercase().as_str() {
        "orchestrator" => RunRole::Orchestrator,
        "worker" => RunRole::Worker,
        "planner" => RunRole::Planner,
        "reviewer" => RunRole::Reviewer,
        "advisor" | "oracle" => RunRole::Advisor,
        "explorer" => RunRole::Explorer,
        "web_researcher" | "webresearcher" => RunRole::WebResearcher,
        "multimodal_looker" | "multimodallooker" => RunRole::MultimodalLooker,
        "evaluator" => RunRole::Evaluator,
        _ => RunRole::Other,
    }
}

/// What a saved run's last recorded phase says, and whether the run is waiting
/// for recovery: saved as active, yet not running here.
fn saved_state(value: &str) -> (RunPhase, RunLifecycle, Option<RunTerminalReason>) {
    match value.to_ascii_lowercase().as_str() {
        "pending" => (RunPhase::Pending, RunLifecycle::Recovering, None),
        "running" => (RunPhase::Running, RunLifecycle::Recovering, None),
        "waiting" => (RunPhase::WaitingForUser, RunLifecycle::Recovering, None),
        "done" => (
            RunPhase::Done,
            RunLifecycle::Terminal,
            Some(RunTerminalReason::Completed),
        ),
        "stopped" => (
            RunPhase::Cancelled,
            RunLifecycle::Stopped,
            Some(RunTerminalReason::Stopped),
        ),
        _ => (
            RunPhase::Failed,
            RunLifecycle::Terminal,
            Some(RunTerminalReason::Failed),
        ),
    }
}

fn live_state(phase: AgentRunPhase) -> (RunLifecycle, Option<RunTerminalReason>) {
    match phase {
        AgentRunPhase::Pending | AgentRunPhase::Running | AgentRunPhase::Waiting => {
            (RunLifecycle::Active, None)
        }
        AgentRunPhase::Done => (RunLifecycle::Terminal, Some(RunTerminalReason::Completed)),
        AgentRunPhase::Error => (RunLifecycle::Terminal, Some(RunTerminalReason::Failed)),
        AgentRunPhase::Stopped => (RunLifecycle::Stopped, Some(RunTerminalReason::Stopped)),
    }
}

/// Every run of `thread`, saved and live together, ordered by run id (which
/// orders by creation). Runs only storage remembers are kept.
///
/// # Errors
/// `NotFound` when neither storage nor the runtime knows the thread.
pub(crate) fn thread_runs(
    runtime: &AgentRuntime,
    thread: &ThreadId,
) -> Result<Vec<RunDetail>, WorkbenchError> {
    let thread_str = thread.as_str();
    let live = runtime.list_agents();
    let read = runtime
        .with_storage_reader(|db| {
            let known = db.thread(thread_str)?.is_some();
            let mut details: BTreeMap<String, RunDetail> = BTreeMap::new();
            let rows = db.runs_of_thread(thread_str)?;
            let ids: Vec<String> = rows.iter().map(|row| row.run_id.clone()).collect();
            let deleted: BTreeSet<String> = db.tombstoned_runs(&ids)?.into_iter().collect();
            for row in rows.iter().filter(|row| !deleted.contains(&row.run_id)) {
                let Some(meta) = db.run_context_meta(&row.run_id)? else {
                    continue;
                };
                let (phase, lifecycle, terminal_reason) = saved_state(&meta.terminal_phase);
                let (Ok(id), Ok(thread)) = (RunId::new(&row.run_id), ThreadId::new(thread_str))
                else {
                    continue;
                };
                details.insert(
                    row.run_id.clone(),
                    detail(
                        RunSummary {
                            id,
                            thread,
                            parent_run: meta.parent_run_id.and_then(|id| RunId::new(id).ok()),
                            role: run_role(&meta.role),
                            phase,
                            waiting_kind: None,
                            idle_compact_due_at: None,
                            automatic_wake_failure: None,
                            context: None,
                            revision: Revision(0),
                        },
                        &meta.name,
                        lifecycle,
                        RunSource::HistoryOnly,
                        None,
                        None,
                        terminal_reason,
                        Some(UnixMillis((meta.updated_at_ns.max(0) / 1_000_000) as u64)),
                    ),
                );
            }
            for agent in &live {
                let id = agent.run_id.to_string();
                if !db.tombstoned_runs(std::slice::from_ref(&id))?.is_empty() {
                    continue;
                }
                let owner = db.thread_of_run(&id)?.map(|row| row.thread_id).or_else(|| {
                    storage::threads::parse_chat_run_name(&agent.name)
                        .map(|(_, thread)| thread.to_owned())
                });
                if owner.as_deref() != Some(thread_str) {
                    continue;
                }
                let (lifecycle, terminal_reason) = live_state(agent.phase);
                let (Ok(run), Ok(thread)) = (RunId::new(&id), ThreadId::new(thread_str)) else {
                    continue;
                };
                let updated_at = details.get(&id).and_then(|saved| saved.updated_at);
                details.insert(
                    id,
                    detail(
                        RunSummary {
                            id: run,
                            thread,
                            parent_run: agent
                                .parent_run_id
                                .and_then(|parent| RunId::new(parent.to_string()).ok()),
                            role: run_role(&agent.role_name),
                            phase: run_phase(agent.phase),
                            waiting_kind: crate::queries::waiting_kind(agent),
                            idle_compact_due_at: None,
                            automatic_wake_failure: agent
                                .automatic_wake_failure
                                .as_deref()
                                .and_then(|execution| RunId::new(execution).ok()),
                            context: None,
                            revision: Revision(0),
                        },
                        &agent.name,
                        lifecycle,
                        RunSource::Live,
                        Some(agent.model.clone()),
                        agent.category.clone(),
                        terminal_reason,
                        updated_at,
                    ),
                );
            }
            Ok((known, details))
        })
        .map_err(storage_error)?;
    let Some((known, details)) = read else {
        return Err(error(
            ErrorCode::StorageUnavailable,
            "storage is unavailable",
        ));
    };
    if !known && details.is_empty() {
        return Err(error(ErrorCode::NotFound, "unknown thread"));
    }
    let mut runs: Vec<RunDetail> = details.into_values().collect();
    let mut children: BTreeMap<RunId, u32> = BTreeMap::new();
    for run in &runs {
        if let Some(parent) = &run.summary.parent_run {
            *children.entry(parent.clone()).or_default() += 1;
        }
    }
    for run in &mut runs {
        run.child_count = children.get(&run.summary.id).copied().unwrap_or(0);
        run.revision = Revision(0);
        run.revision = revision(run);
    }
    Ok(runs)
}

#[allow(clippy::too_many_arguments)]
fn detail(
    mut summary: RunSummary,
    name: &str,
    lifecycle: RunLifecycle,
    source: RunSource,
    model: Option<String>,
    category: Option<String>,
    terminal_reason: Option<RunTerminalReason>,
    updated_at: Option<UnixMillis>,
) -> RunDetail {
    summary.revision = revision(&summary);
    RunDetail {
        summary,
        // Masked: the GUI saves the name in its layout file and shows it as a tab title.
        name: protected_text(name, 256),
        lifecycle,
        source,
        model: model.map(|model| protected_text(&model, 256)),
        category: category.map(|category| protected_text(&category, 256)),
        terminal_reason,
        child_count: 0,
        updated_at,
        revision: Revision(0),
    }
}

fn goal_view(goal: &event_bus::ThreadGoalSnapshot) -> Option<GoalView> {
    let bounded = |items: &[String]| -> Vec<String> {
        items
            .iter()
            .take(MAX_EXECUTION_ITEMS)
            .map(|item| text(item, MAX_ITEM_TEXT_BYTES))
            .collect()
    };
    Some(GoalView {
        goal: GoalId::new(&goal.goal_id).ok()?,
        root_run: RunId::new(&goal.root_run_id).ok()?,
        objective: text(
            &goal.objective,
            workbench_protocol::limits::MAX_OBJECTIVE_BYTES,
        ),
        criteria: bounded(&goal.criteria),
        checks: goal
            .checks
            .iter()
            .take(MAX_EXECUTION_ITEMS)
            .map(|check| GoalCheckView {
                criterion: u32::try_from(check.criterion).unwrap_or(u32::MAX),
                met: check.met,
                evidence: text(&check.evidence, MAX_ITEM_TEXT_BYTES),
            })
            .collect(),
        phase: match goal.phase {
            ThreadGoalPhase::Working => GoalPhase::Working,
            ThreadGoalPhase::Checking => GoalPhase::Checking,
            ThreadGoalPhase::Reviewing => GoalPhase::Reviewing,
            ThreadGoalPhase::Repairing => GoalPhase::Repairing,
            ThreadGoalPhase::Complete => GoalPhase::Complete,
            ThreadGoalPhase::Blocked => GoalPhase::Blocked,
        },
        review_enabled: goal.review_enabled,
        checks_paused: goal.checks_paused,
        work_stopped: goal.work_stopped,
        review_round: goal.review_round,
        max_review_rounds: goal.max_review_rounds,
        findings: bounded(&goal.findings),
        reason: goal
            .reason
            .as_deref()
            .map(|reason| text(reason, MAX_ITEM_TEXT_BYTES)),
        epoch: Revision(goal.epoch),
    })
}

fn thread_execution(
    runtime: &AgentRuntime,
    thread: &ThreadId,
) -> Result<ThreadExecution, WorkbenchError> {
    let runs = thread_runs(runtime, thread)?;
    let root = runs
        .iter()
        .rev()
        .find(|run| run.summary.parent_run.is_none())
        .map(|run| run.summary.id.clone());
    let ledger = match &root {
        Some(root) => runtime
            .with_storage_reader(|db| db.latest_run_ledger(root.as_str()))
            .map_err(storage_error)?
            .flatten()
            .map(|entry| {
                let body = text(&entry.body, MAX_LEDGER_BYTES);
                LedgerView {
                    run: root.clone(),
                    seq: Sequence(entry.seq),
                    truncated: body.len() < entry.body.len(),
                    body,
                }
            }),
        None => None,
    };
    Ok(ThreadExecution {
        thread: thread.clone(),
        root_run: root,
        goal: runtime
            .thread_goal(thread.as_str())
            .and_then(|goal| goal_view(&goal)),
        ledger,
        learning: learning_stages(runtime, &runs)?,
    })
}

#[cfg(test)]
mod goal_id_tests {
    use super::*;

    #[test]
    fn longest_nonce_goal_id_reaches_the_core_client_view() {
        let root = format!("run-{}", "z".repeat(26));
        let id = format!(
            "thread-goal-{root}-inc-{}-{}-{}",
            "z".repeat(26),
            u64::MAX,
            "f".repeat(32)
        );
        assert_eq!(id.len(), 127);
        assert!(GoalId::new(&id).is_ok());
        let snapshot: event_bus::ThreadGoalSnapshot = serde_json::from_value(serde_json::json!({
            "goal_id":id, "thread_id":"thread", "root_run_id":root,
            "related_root_run_ids":[], "objective":"Research", "original_request":"Research",
            "criteria":["Evidence"], "checks":[], "phase":"working", "review_enabled":false,
            "checks_paused":true, "work_stopped":false, "epoch":0, "review_round":0,
            "findings":[], "reason":null, "max_review_rounds":3, "max_tokens":null,
            "usage":{"model_requests":0,"input_tokens":0,"output_tokens":0}
        }))
        .unwrap();
        assert_eq!(goal_view(&snapshot).unwrap().goal.as_str(), id);
    }
}

#[cfg(test)]
mod layout_text_tests {
    use super::*;

    // The GUI saves a run tab's name in its layout file, outside evorch's own
    // storage, so the name is masked while the goal and ledger text it only draws
    // are shown as written.
    #[test]
    fn a_run_name_the_layout_file_saves_is_masked_and_goal_text_is_not() {
        // Synthetic test value assembled at run time; no credential is loaded.
        let secret = format!("sk-{}", "a".repeat(32));
        let view = detail(
            RunSummary {
                id: RunId::new("run-1").unwrap(),
                thread: ThreadId::new("thread-1").unwrap(),
                parent_run: None,
                role: run_role("worker"),
                phase: RunPhase::Running,
                waiting_kind: None,
                idle_compact_due_at: None,
                automatic_wake_failure: None,
                context: None,
                revision: Revision(0),
            },
            &format!("fix {secret}"),
            RunLifecycle::Active,
            RunSource::Live,
            Some(format!("model-{secret}")),
            Some(format!("category-{secret}")),
            None,
            None,
        );
        for shown in [
            &view.name,
            view.model.as_ref().unwrap(),
            view.category.as_ref().unwrap(),
        ] {
            assert!(!shown.contains(&secret), "{shown}");
            assert!(shown.contains("[REDACTED"), "{shown}");
        }
        let snapshot: event_bus::ThreadGoalSnapshot = serde_json::from_value(serde_json::json!({
            "goal_id":"goal-1", "thread_id":"thread-1", "root_run_id":"run-1",
            "related_root_run_ids":[], "objective":format!("ship {secret}"),
            "original_request":"ship", "criteria":[], "checks":[], "phase":"working",
            "review_enabled":false, "checks_paused":false, "work_stopped":false, "epoch":0,
            "review_round":0, "findings":[], "reason":null, "max_review_rounds":3,
            "max_tokens":null,
            "usage":{"model_requests":0,"input_tokens":0,"output_tokens":0}
        }))
        .unwrap();
        assert!(goal_view(&snapshot).unwrap().objective.contains(&secret));
    }
}

fn learning_stage(job: &storage::learning_jobs::LearningJob) -> LearningStage {
    use storage::learning_jobs::LearningJobState as State;
    match job.state {
        State::Pending => LearningStage::Waiting,
        State::Started if job.review_run.is_some() => LearningStage::Reviewing,
        State::Started => LearningStage::Extracting,
        State::Finished => LearningStage::Done,
        State::Interrupted | State::Failed | State::Abandoned => LearningStage::Failed,
    }
}

/// The learning jobs of the thread's own root conversations, newest first. Only the stage
/// and the source run are named: no evidence, no internal run and no other thread's job.
fn learning_stages(
    runtime: &AgentRuntime,
    runs: &[RunDetail],
) -> Result<Vec<LearningStageView>, WorkbenchError> {
    let roots: Vec<String> = runs
        .iter()
        .filter(|detail| detail.summary.parent_run.is_none())
        .map(|detail| detail.summary.id.as_str().to_owned())
        .collect();
    let jobs = runtime
        .with_storage_reader(|db| db.learning_jobs_of_sources(&roots, MAX_LEARNING_STAGES))
        .map_err(storage_error)?
        .unwrap_or_default();
    Ok(jobs
        .iter()
        .filter_map(|job| {
            Some(LearningStageView {
                source_run: RunId::new(&job.source_run_id).ok()?,
                stage: learning_stage(job),
            })
        })
        .collect())
}

/// How many of the newest jobs are read besides the open ones. A job admitted and ended
/// between two notifications is still among them, so its end is reported although it was
/// never seen open; one that has fallen out of them is corrected by the next query.
const RECENT_LEARNING_JOBS: usize = 64;

/// Tells the thread of every learning job whose stage changed since the last call, whether
/// or not the job was ever seen open. A job that left the open states is read once more for
/// its final stage.
fn publish_learning_changes(
    runtime: &AgentRuntime,
    source: &ProjectionSource,
    seen: &mut BTreeMap<String, (String, LearningStage)>,
) {
    use storage::learning_jobs::LearningJobState as State;
    let open = match runtime.with_storage_reader(|db| {
        let mut open =
            db.learning_jobs_listed(&[State::Pending, State::Started, State::Interrupted])?;
        for job in db.learning_jobs_recent(RECENT_LEARNING_JOBS)? {
            if !open.iter().any(|known| known.task_id == job.task_id) {
                open.push(job);
            }
        }
        let mut ended = Vec::new();
        for task in seen.keys() {
            if !open.iter().any(|job| &job.task_id == task) {
                ended.extend(db.learning_job(task)?);
            }
        }
        Ok((open, ended))
    }) {
        Ok(Some(read)) => read,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, "learning stages could not be read for invalidation");
            return;
        }
    };
    let mut threads = BTreeSet::new();
    let mut now = BTreeMap::new();
    for (job, listed) in open
        .0
        .iter()
        .map(|job| (job, true))
        .chain(open.1.iter().map(|job| (job, false)))
    {
        let stage = learning_stage(job);
        let current = (job.source_run_id.clone(), stage);
        if seen.get(&job.task_id) != Some(&current)
            && let Some(thread) = thread_of_run(runtime, &job.source_run_id)
        {
            threads.insert(thread);
        }
        // A listed job is remembered in its end state too, so that it is told only once; a job
        // read just for its end has been told and is dropped.
        if listed || !matches!(stage, LearningStage::Done | LearningStage::Failed) {
            now.insert(job.task_id.clone(), current);
        }
    }
    *seen = now;
    for thread in threads {
        let Ok(thread_id) = ThreadId::new(&thread) else {
            continue;
        };
        let event = ExecutionEvent::ThreadExecutionChanged {
            thread: thread_id,
            goal: runtime
                .thread_goal(&thread)
                .and_then(|goal| goal_view(&goal)),
        };
        if let Err(error) = source.publish(UiEvent::Execution(event)) {
            tracing::warn!(?error.code, "learning invalidation was not published");
        }
    }
}

#[cfg(test)]
mod learning_invalidation_tests {
    use super::*;
    use crate::projection::Projection;
    use crate::subscriptions::Subscription;
    use runtime::{AgentInvocationContext, AgentModel, Role, RunConfig, RuntimeError};
    use std::sync::Arc;
    use storage::learning_jobs::{LearningAttemptChange, LearningEndReason};
    use workbench_protocol::events::{Subscribe, SubscriptionScope};

    #[derive(Default)]
    struct HeldModel {
        reached: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl AgentModel for HeldModel {
        async fn complete(
            &self,
            _: &AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            self.reached.notify_one();
            std::future::pending().await
        }

        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "unused".into()
        }
    }

    /// Reads what the subscription announced up to a sentinel published after the call under
    /// test, and returns how often `thread` was announced before it. Everything the call
    /// publishes precedes the sentinel, so no waiting on a clock is involved.
    async fn announced(
        events: &mut Subscription,
        source: &ProjectionSource,
        thread: &str,
    ) -> usize {
        let sentinel = ThreadId::new("sentinel").unwrap();
        source
            .publish(UiEvent::Execution(ExecutionEvent::ThreadExecutionChanged {
                thread: sentinel.clone(),
                goal: None,
            }))
            .unwrap();
        let mut count = 0;
        loop {
            let envelope = events.recv().await.expect("the subscription stays open");
            if let UiEvent::Execution(ExecutionEvent::ThreadExecutionChanged {
                thread: t, ..
            }) = envelope.event
            {
                if t == sentinel {
                    return count;
                }
                if t.as_str() == thread {
                    count += 1;
                }
            }
        }
    }

    /// A job that is admitted and ended before the host looks again was never seen open.
    /// Its source thread is still announced, once, so the view is queried again.
    #[tokio::test]
    async fn a_job_that_was_never_seen_open_still_announces_its_source_thread() {
        let dir = test_socket_dir::SplitDir::new();
        let config = storage::StorageConfig {
            db_path: dir.path().join("host.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(event_bus::EventBus::new(256));
        let model = Arc::new(HeldModel::default());
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            model.clone(),
        )
        .with_run_store(runtime::RunStore::open(&config, storage.handle()).unwrap())
        .with_learning(runtime::memory_queue::LearningSettings {
            writer: storage.handle(),
            storage: config.clone(),
            project: "test".into(),
            quick: runtime::ModelPreference {
                profile: "quick".into(),
                model: None,
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            },
        });
        let root = runtime
            .delegate_chat(
                "mine",
                Role::Worker,
                "work".into(),
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    project_root: Some(dir.path().into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .to_string();
        model.reached.notified().await;
        storage
            .handle()
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: "mine".into(),
                project_id: Some("project-1".into()),
                project_root: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            }])
            .unwrap();
        let projection = Projection::new(
            runtime.clone(),
            &tokio::runtime::Handle::current(),
            Default::default(),
        );
        let source = projection.source("execution").unwrap();
        let mut events = projection
            .subscribe_with_snapshot(&Subscribe {
                scope: SubscriptionScope::All,
                after: None,
            })
            .unwrap();

        let mine = ThreadId::new("mine").unwrap();
        assert!(
            thread_execution(&runtime, &mine)
                .unwrap()
                .learning
                .is_empty(),
            "no job is shown before its admission"
        );

        // Admission and the end are both stored before the host reads: no open state is seen.
        let queue = runtime.learning_job_queue().unwrap();
        let task = "boundary-learning:mine:1";
        queue
            .admit(runtime::learning_jobs::AdmitRequest {
                task_id: task.into(),
                roots: vec![root.clone()],
                goal: false,
                boundary: true,
                daily_limit: 20,
                project: "test".into(),
                source_run_id: root.clone(),
                prompt: "prompt".into(),
                evidence_json: "{}".into(),
                progress: Vec::new(),
            })
            .unwrap();
        let permit = runtime.producer_gate().try_enter().unwrap();
        let key = queue.start_attempt(task, &permit).unwrap().unwrap();
        queue
            .change(
                &key,
                LearningAttemptChange::Fail(LearningEndReason::PipelineFailed),
            )
            .unwrap();

        let mut seen = BTreeMap::new();
        publish_learning_changes(&runtime, &source, &mut seen);
        assert_eq!(
            announced(&mut events, &source, "mine").await,
            1,
            "a job that ended unseen announces its source thread"
        );
        // What a client reads after the announcement is the stored end stage of that job.
        let shown: Vec<_> = thread_execution(&runtime, &mine)
            .unwrap()
            .learning
            .iter()
            .map(|job| (job.source_run.as_str().to_owned(), job.stage))
            .collect();
        assert_eq!(shown, [(root.clone(), LearningStage::Failed)]);

        publish_learning_changes(&runtime, &source, &mut seen);
        assert_eq!(
            announced(&mut events, &source, "mine").await,
            0,
            "an ended job is announced once, not on every later change"
        );
    }
}

#[cfg(test)]
mod run_role_tests {
    use super::*;

    // A role the list does not know would show as "other"; every name the runtime
    // gives a role (and so every saved run's role) must map to its own variant.
    #[test]
    fn every_runtime_role_maps_to_its_own_run_role() {
        let mut seen = Vec::new();
        for role in runtime::Role::ALL {
            let mapped = run_role(role.name());
            assert_ne!(mapped, RunRole::Other, "{}", role.name());
            assert_eq!(run_role(role.config_key()), mapped, "{}", role.config_key());
            assert!(!seen.contains(&mapped), "{mapped:?} is mapped twice");
            seen.push(mapped);
        }
    }

    #[test]
    fn each_name_and_alias_maps_to_the_role_it_stands_for() {
        for (name, expected) in [
            ("Explorer", RunRole::Explorer),
            ("WebResearcher", RunRole::WebResearcher),
            ("webresearcher", RunRole::WebResearcher),
            ("web_researcher", RunRole::WebResearcher),
            ("MultimodalLooker", RunRole::MultimodalLooker),
            ("multimodallooker", RunRole::MultimodalLooker),
            ("multimodal_looker", RunRole::MultimodalLooker),
            ("Evaluator", RunRole::Evaluator),
            ("Oracle", RunRole::Advisor),
            ("advisor", RunRole::Advisor),
            ("custom", RunRole::Other),
        ] {
            assert_eq!(run_role(name), expected, "{name}");
        }
    }
}
