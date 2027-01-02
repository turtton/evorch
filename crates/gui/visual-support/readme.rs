//! The README screenshots: the real GUI drawn from two committed fixtures.
//!
//! `readme/measured.json` holds what a running core answered to the read-only queries the GUI
//! sends (written by `crates/evorch/examples/readme_measurements.rs`, with synthetic ids and the
//! time each answer was received). `readme/inputs.json` holds what the core is not asked for:
//! the English translation of the real thread and lane structure, short English paraphrases of
//! real messages, the model chains of the settings, and the quota reading the user gave.
//!
//! Every query the screen makes is answered from these two files or fails the capture; a value
//! the core did not return stays a dash. Nothing here reaches outside the process.

use std::{collections::BTreeMap, rc::Rc};

use egui::Rect;
use egui_kittest::kittest::Queryable;
use gui::core_client::{
    Shared,
    drawn::{self, Part},
    features::FeatureId,
    shell::CoreTab,
};
use gui::theme::tokens::palette;
use image::RgbaImage;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use workbench_protocol::{
    ids::{OperationId, ProjectId, RunId, ThreadId},
    namespaces::{
        ExecutionQuery, ExecutionReply, LanesQuery, LanesReply, WorkspaceQuery, WorkspaceReply,
        auth::{AuthQuery, AuthReply, AuthStatus, CredentialSlot, CredentialState},
        diagnostics::{
            DiagnosticsQuery, DiagnosticsReply, ProviderQuotas, ReadOutcome, RunUsage, ThreadUsage,
            UsageDay, UsageRange, UsageSummary, UsageTotals,
        },
        execution::{
            RunDetail, RunLifecycle, RunScope, ThreadExecution,
            plan::{
                PlanChange, PlanChangeCause, PlanHistoryChange, PlanHistoryEntry, PlanHistoryPage,
                PlanNodeView, PlanProgress, PlanStatusValues, PlanSummary, PlanTaskStatus,
                PlanTreePage,
            },
        },
        settings::{
            CredentialRef, ModelKind, ModelView, ProjectModelChoices, ProviderKind, ProviderView,
            RoleModelChoice, SettingsQuery, SettingsReply, SettingsRevision, SettingsSnapshot,
        },
        workspace::{FamilyView, ProjectAccessView, ThreadDetail, TrustLevel},
    },
    operation::{OperationState, OperationView},
    queries::{Query, QueryReply},
    views::{CommittedMessage, Page, ProjectSummary, ThreadSummary},
    wire::{Revision, Sequence},
};

use super::scenarios::{Answered, Built, Responder, ScenarioSpec};

/// Logical size of a README shot; at [`DPI`] 2 it is 2560×1600 pixels.
pub const SIZE: (f32, f32) = (1280.0, 800.0);
pub const DPI: f32 = 2.0;

pub const SCENARIOS: &[ScenarioSpec] = &[
    ScenarioSpec {
        id: "subagents-and-lanes",
        required: &[],
    },
    ScenarioSpec {
        id: "cache-tps-ttft",
        required: &[],
    },
    ScenarioSpec {
        id: "plan",
        required: &[],
    },
    ScenarioSpec {
        id: "role-agents",
        required: &[],
    },
    ScenarioSpec {
        id: "usage",
        required: &[],
    },
    ScenarioSpec {
        id: "overview",
        required: &[],
    },
];

/// Everything this set draws from, in the order the manifest hash reads it.
pub fn fixture_sources() -> [&'static [u8]; 3] {
    [
        include_bytes!("readme.rs"),
        INPUTS.as_bytes(),
        MEASURED.as_bytes(),
    ]
}

const INPUTS: &str = include_str!("readme/inputs.json");
const MEASURED: &str = include_str!("readme/measured.json");

// ------------------------------------------------------------------- inputs

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inputs {
    pub schema: u32,
    pub structure: Structure,
    pub project: String,
    pub threads: Vec<InThread>,
    pub runs: Vec<InRun>,
    pub other_threads: Vec<OtherThread>,
    /// Plan thread key, then task id, to the English title.
    pub plan_titles: BTreeMap<String, BTreeMap<String, String>>,
    pub settings: InSettings,
    pub quota: InQuota,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Structure {
    pub read_at: String,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InThread {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub lanes: Vec<String>,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub transcript: Vec<InMessage>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InMessage {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InRun {
    pub key: String,
    pub name: String,
    /// What the pane of this subagent shows: short English paraphrases of its real messages.
    #[serde(default)]
    pub transcript: Vec<InRunMessage>,
}

/// One row of a subagent's transcript: a message, or (role `tool`) a finished tool call.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InRunMessage {
    pub role: String,
    pub text: String,
    /// The tool a `tool` row calls, and the one line that names what it acted on.
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherThread {
    pub title: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InSettings {
    pub source: String,
    pub providers: Vec<InProvider>,
    pub routes: BTreeMap<String, Vec<InCandidate>>,
    pub roles: BTreeMap<String, Vec<InMember>>,
    /// The categories a role is set for, by role, then category (Worker, Reviewer, Advisor).
    #[serde(default)]
    pub categories: BTreeMap<String, BTreeMap<String, Vec<InMember>>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InProvider {
    pub name: String,
    pub kind: ProviderKind,
    pub models: Vec<String>,
    pub default_model: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InCandidate {
    pub profile: String,
    pub model: Option<String>,
    #[serde(default)]
    pub speed: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InMember {
    pub route: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InQuota {
    pub reading_date: String,
    pub answer_recorded_at: String,
    pub source: String,
    pub note: String,
    pub profiles: Vec<InQuotaProfile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InQuotaProfile {
    pub profile: String,
    pub provider: String,
    pub windows: Vec<InQuotaWindow>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InQuotaWindow {
    pub id: String,
    pub label: String,
    pub remaining_percent: u16,
}

// ----------------------------------------------------------------- measured

#[derive(Debug, Clone, Deserialize)]
pub struct Stamped<T> {
    pub requested_at: String,
    pub received_at: String,
    pub value: T,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Measured {
    pub schema: u32,
    pub note: String,
    pub tool: Value,
    pub core: Value,
    pub threads: BTreeMap<String, ThreadRec>,
    pub runs: BTreeMap<String, RunRec>,
    pub usage: PeriodRecs,
    pub plans: BTreeMap<String, PlanRec>,
    pub selections: Selections,
    pub plausibility: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThreadRec {
    pub root_run: Stamped<Option<RunId>>,
    pub usage: Stamped<ThreadUsage>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RunRec {
    pub thread: String,
    pub view: Stamped<RunDetail>,
    pub usage: Stamped<RunUsage>,
    pub attribution: AttributionRec,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AttributionRec {
    pub result: String,
    pub request_row: Stamped<Option<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PeriodRecs {
    pub today: Stamped<Period>,
    pub last_7_days: Stamped<Period>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Period {
    pub range: UsageRange,
    pub from_day: String,
    pub to_day: String,
    pub totals: UsageTotals,
    pub days: Vec<UsageDay>,
    pub days_omitted: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PlanRec {
    pub summary: Stamped<PlanSummary>,
    pub tree: Stamped<Tree>,
    #[serde(default)]
    pub history: Option<Stamped<History>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct History {
    pub revision: Revision,
    pub entries: Vec<HistoryEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HistoryEntry {
    pub revision: Revision,
    pub updated_at_unix_ms: Option<i64>,
    pub change: Option<HistoryChange>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HistoryChange {
    pub cause: PlanChangeCause,
    pub changes: Vec<PlanChange>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Tree {
    pub revision: Revision,
    pub progress: PlanProgress,
    pub nodes: Vec<Node>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Node {
    pub task_id: String,
    pub parent_id: Option<String>,
    pub position: u32,
    pub depth: u32,
    pub weight: u8,
    pub status: Option<PlanTaskStatus>,
    pub child_count: u32,
    pub progress_ppm: PlanStatusValues,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Selections {
    pub cache_thread: Option<String>,
    pub plan_thread: Option<String>,
    pub candidates: Vec<Value>,
    pub excluded_runs: Vec<Value>,
}

// ------------------------------------------------------------------ fixture

/// The two files, read; nothing is derived from the process.
pub struct Fixture {
    pub inputs: Inputs,
    pub measured: Measured,
}

pub fn thread_id(key: &str) -> String {
    format!("thr-{key}")
}

pub fn run_id(key: &str) -> String {
    format!("run-{key}")
}

const PROJECT_ID: &str = "proj-evorch";

impl Fixture {
    pub fn load() -> Result<Self, String> {
        let inputs: Inputs =
            serde_json::from_str(INPUTS).map_err(|e| format!("inputs.json: {e}"))?;
        let measured: Measured =
            serde_json::from_str(MEASURED).map_err(|e| format!("measured.json: {e}"))?;
        Ok(Self { inputs, measured })
    }

    fn thread(&self, key: &str) -> Option<&InThread> {
        self.inputs.threads.iter().find(|t| t.key == key)
    }

    fn run_name(&self, key: &str) -> String {
        self.inputs
            .runs
            .iter()
            .find(|r| r.key == key)
            .map_or_else(|| key.to_owned(), |r| r.name.clone())
    }

    fn root_key(&self, thread: &str) -> Option<String> {
        self.measured
            .threads
            .get(thread)?
            .root_run
            .value
            .as_ref()
            .map(|run| run.as_str().trim_start_matches("run-").to_owned())
    }

    /// The thread key of a synthetic thread id.
    fn thread_key<'a>(&self, id: &'a ThreadId) -> Option<&'a str> {
        id.as_str().strip_prefix("thr-")
    }

    /// Every thread of the sidebar, in the order it is drawn: the lead, its lanes, the others.
    fn lead_keys(&self) -> Vec<&InThread> {
        self.inputs
            .threads
            .iter()
            .filter(|t| !t.lanes.is_empty())
            .collect()
    }

    fn is_lane(&self, key: &str) -> Option<&str> {
        self.inputs
            .threads
            .iter()
            .find(|t| t.lanes.iter().any(|lane| lane == key))
            .map(|t| t.key.as_str())
    }

    fn other_key(index: usize) -> String {
        format!("other-{}", index + 1)
    }

    fn updated(&self, order: usize) -> u64 {
        1_797_700_000_000 - order as u64 * 60_000
    }

    fn thread_summary(
        &self,
        key: &str,
        title: &str,
        order: usize,
    ) -> Result<ThreadSummary, String> {
        let lead = self.is_lane(key);
        let root = self.root_key(key).map(|k| run_id(&k));
        let plan = self.measured.plans.get(key).map(|plan| {
            let progress = &plan.summary.value.progress;
            json!({"completed": progress.leaf_counts.completed, "total": progress.leaf_count.max(1)})
        });
        typed(json!({
            "id": thread_id(key), "project": PROJECT_ID, "title": title,
            "state": "idle", "lead_thread": lead.map(thread_id), "lane": lead.is_some(),
            "tree": {"family": thread_id(key), "root_run": root},
            "plan_progress": plan,
            "revision": "3", "updated_at": self.updated(order).to_string(),
        }))
    }

    /// Everything the sidebar lists, as (key, title).
    fn sidebar(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for lead in self.lead_keys() {
            rows.push((lead.key.clone(), lead.title.clone()));
            for lane in &lead.lanes {
                if let Some(thread) = self.thread(lane) {
                    rows.push((thread.key.clone(), thread.title.clone()));
                }
            }
        }
        for (index, other) in self.inputs.other_threads.iter().enumerate() {
            rows.push((Self::other_key(index), other.title.clone()));
        }
        rows
    }

    /// The runs of `thread` the way the core lists them: those of that thread only, the roots
    /// by id (the screen takes the last as the current one), the children of one parent
    /// newest first.
    ///
    /// # Errors
    /// A run of the fixture that cannot be turned into a view.
    pub fn list_run_details(
        &self,
        thread: &ThreadId,
        scope: &RunScope,
    ) -> Result<Vec<RunDetail>, String> {
        let mut items: Vec<RunDetail> = Vec::new();
        for key in self.measured.runs.keys() {
            let detail = self.run_detail(key, false)?;
            let keep = detail.summary.thread == *thread
                && match scope {
                    RunScope::Roots => detail.summary.parent_run.is_none(),
                    RunScope::Children { parent } => {
                        detail.summary.parent_run.as_ref() == Some(parent)
                    }
                };
            if keep {
                items.push(detail);
            }
        }
        match scope {
            RunScope::Roots => items.sort_by(|a, b| a.summary.id.cmp(&b.summary.id)),
            RunScope::Children { .. } => {
                items.sort_by(|a, b| a.summary.id.cmp_newest_first(&b.summary.id));
            }
        }
        Ok(items)
    }

    /// The page of the measured plan history of the thread `key` after `after`, its titles the
    /// fixture's; `None` when no history was measured.
    ///
    /// # Errors
    /// A task the history names a title of that has no English one.
    pub fn plan_history(
        &self,
        key: &str,
        after: Option<Revision>,
        limit: Option<u32>,
    ) -> Result<Option<PlanHistoryPage>, String> {
        let Some((plan, history)) = self
            .measured
            .plans
            .get(key)
            .and_then(|plan| Some((plan, &plan.history.as_ref()?.value)))
        else {
            return Ok(None);
        };
        let title = |task: &str| {
            self.inputs
                .plan_titles
                .get(key)
                .and_then(|titles| titles.get(task))
                .cloned()
                .ok_or_else(|| format!("no English title for {key} {task}"))
        };
        let entries = history
            .entries
            .iter()
            .filter(|entry| after.is_none_or(|after| entry.revision > after))
            .take(limit.unwrap_or(u32::MAX) as usize)
            .map(|entry| {
                let change = entry
                    .change
                    .as_ref()
                    .map(|change| {
                        let mut changes = change.changes.clone();
                        for item in &mut changes {
                            match item {
                                PlanChange::Added {
                                    task_id,
                                    title: old,
                                    ..
                                }
                                | PlanChange::Updated {
                                    task_id,
                                    title: Some(old),
                                    ..
                                } => *old = title(task_id)?,
                                _ => {}
                            }
                        }
                        Ok::<_, String>(PlanHistoryChange {
                            cause: change.cause,
                            source_run_id: None,
                            changes,
                            progress: PlanProgress::default(),
                        })
                    })
                    .transpose()?;
                Ok(PlanHistoryEntry {
                    revision: entry.revision,
                    event_id: Sequence(entry.revision.0),
                    change,
                    updated_at_unix_ms: entry.updated_at_unix_ms,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Some(PlanHistoryPage {
            plan_id: plan.summary.value.plan_id.clone(),
            revision: history.revision,
            entries,
            next_after_revision: None,
        }))
    }

    /// The committed rows of a subagent's pane: its recorded paraphrase, in order.
    ///
    /// # Errors
    /// A row of the fixture that cannot be turned into a message.
    pub fn run_messages(&self, key: &str) -> Result<Vec<CommittedMessage>, String> {
        let Some(run) = self.inputs.runs.iter().find(|r| r.key == key) else {
            return Ok(Vec::new());
        };
        let thread = &self
            .measured
            .runs
            .get(key)
            .ok_or_else(|| format!("no measured run {key}"))?
            .thread;
        let rows: Vec<Value> = run
            .transcript
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let tool = (row.role == "tool").then(|| {
                    json!({
                        "tool_name": row.tool.as_deref().unwrap_or("shell"),
                        "call_id": format!("call-{key}-{index}"),
                        "input_summary": row.summary, "status": "succeeded",
                    })
                });
                json!({
                    "thread": thread_id(thread), "run": run_id(key), "index": index.to_string(),
                    "role": row.role,
                    "content": {"type": "inline", "payload": {"text": row.text}},
                    "tool": tool,
                })
            })
            .collect();
        typed_all(rows)
    }

    fn run_detail(&self, key: &str, with_context: bool) -> Result<RunDetail, String> {
        let record = self
            .measured
            .runs
            .get(key)
            .ok_or_else(|| format!("no measured run {key}"))?;
        let mut detail = record.view.value.clone();
        detail.name = self.run_name(key);
        if !with_context {
            detail.summary.context = None;
        }
        Ok(detail)
    }

    fn shared(&self, selected: &str) -> Result<Shared, String> {
        let mut shared = Shared::default();
        shared.connected = true;
        shared.status = "Connected".into();
        shared.capabilities = workbench_protocol::handshake::Capability::IMPLEMENTED.to_vec();
        let cache = &mut shared.cache;
        cache.projects.insert(
            PROJECT_ID.into(),
            typed(
                json!({"id": PROJECT_ID, "display_name": self.inputs.project,
                "thread_count": self.sidebar().len(), "revision": "1"}),
            )?,
        );
        for (order, (key, title)) in self.sidebar().into_iter().enumerate() {
            cache
                .threads
                .insert(thread_id(&key), self.thread_summary(&key, &title, order)?);
        }
        for (key, record) in &self.measured.runs {
            let mut summary = record.view.value.summary.clone();
            summary.context = None;
            cache.runs.insert(run_id(key), summary);
        }
        let thread = self
            .thread(selected)
            .ok_or_else(|| format!("no thread {selected}"))?;
        let root = self
            .root_key(selected)
            .ok_or_else(|| format!("{selected} has no root run"))?;
        let messages: Vec<Value> = thread
            .transcript
            .iter()
            .enumerate()
            .map(|(index, message)| {
                json!({
                    "thread": thread_id(selected), "run": run_id(&root), "index": index.to_string(),
                    "role": message.role,
                    "content": {"type": "inline", "payload": {"text": message.text}},
                })
            })
            .collect();
        let page = Page {
            items: typed_all(messages)?,
            next_cursor: None,
            snapshot_revision: Revision(1),
        };
        cache.history_page(&thread_id(selected), page, false);
        Ok(shared)
    }
}

fn typed<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| format!("a fixture value does not parse: {e}"))
}

fn typed_all<T: DeserializeOwned>(values: Vec<Value>) -> Result<Vec<T>, String> {
    values.into_iter().map(typed).collect()
}

fn ready<T>(operation_id: &OperationId, data: T) -> Box<ReadOutcome<T>> {
    Box::new(ReadOutcome {
        operation: OperationView {
            operation_id: operation_id.clone(),
            state: OperationState::Ready,
            revision: Revision(1),
            result: None,
        },
        data: Some(data),
    })
}

fn page<T>(items: Vec<T>) -> Page<T> {
    Page {
        items,
        next_cursor: None,
        snapshot_revision: Revision(1),
    }
}

// --------------------------------------------------------------- responder

struct Answers {
    fixture: Rc<Fixture>,
}

impl Answers {
    fn workspace(&self, query: &WorkspaceQuery) -> Result<Answered, String> {
        let fixture = &self.fixture;
        let reply = match query {
            WorkspaceQuery::ListProjects(_) => {
                WorkspaceReply::Projects(page(vec![typed::<ProjectSummary>(
                    json!({"id": PROJECT_ID,
                    "display_name": fixture.inputs.project,
                    "thread_count": fixture.sidebar().len(), "revision": "1"}),
                )?]))
            }
            WorkspaceQuery::GetProjectLayout {} => {
                WorkspaceReply::ProjectLayout(Box::new(typed(json!({
                    "uncategorized": [PROJECT_ID], "categories": [], "revision": "1",
                }))?))
            }
            WorkspaceQuery::ListFamilies(_) => WorkspaceReply::Families(page(
                fixture
                    .sidebar()
                    .into_iter()
                    .map(|(key, _)| FamilyView {
                        key: ThreadId::new(thread_id(&key)).expect("an id"),
                        membership_epoch: 0,
                        members: 1,
                        archived: false,
                        archived_at: None,
                        archive_revision: Revision(1),
                        pinned: false,
                        pin_revision: Revision(1),
                    })
                    .collect(),
            )),
            WorkspaceQuery::GetThreadDetail(target) => {
                let key = fixture
                    .thread_key(&target.thread)
                    .ok_or_else(|| "a thread that is not synthetic".to_owned())?;
                let title = fixture
                    .sidebar()
                    .into_iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, title)| title)
                    .ok_or_else(|| format!("no fixture thread {key}"))?;
                WorkspaceReply::ThreadDetail(Box::new(ThreadDetail {
                    thread: target.thread.clone(),
                    project: ProjectId::new(PROJECT_ID).expect("an id"),
                    title,
                    family: Some(target.thread.clone()),
                    parent_thread: None,
                    lineage: None,
                    root_run: fixture
                        .root_key(key)
                        .map(|k| RunId::new(run_id(&k)).expect("an id")),
                    active_root: None,
                    model_choice: workbench_protocol::commands::ModelChoice::RoleDefault,
                    chat_role: None,
                    extra_read_dirs: Vec::new(),
                    archived: false,
                    pinned: false,
                    revision: Revision(3),
                    sandbox_review: None,
                }))
            }
            WorkspaceQuery::GetProjectAccess(target) => {
                WorkspaceReply::ProjectAccess(Box::new(ProjectAccessView {
                    project: target.project.clone(),
                    name: fixture.inputs.project.clone(),
                    root: "/fixture/evorch".into(),
                    trust: TrustLevel::Approved,
                    allowed_directories: Vec::new(),
                    revision: Revision(1),
                }))
            }
            _ => return Ok(Answered::Pass),
        };
        Ok(Answered::Reply(QueryReply::Workspace(reply)))
    }

    fn execution(&self, query: &ExecutionQuery) -> Result<Answered, String> {
        let fixture = &self.fixture;
        let reply = match query {
            ExecutionQuery::GetThreadExecution(target) => {
                let key = fixture.thread_key(&target.thread).unwrap_or_default();
                ExecutionReply::ThreadExecution(Box::new(ThreadExecution {
                    thread: target.thread.clone(),
                    root_run: fixture
                        .root_key(key)
                        .map(|k| RunId::new(run_id(&k)).expect("an id")),
                    goal: None,
                    ledger: None,
                    learning: Vec::new(),
                }))
            }
            ExecutionQuery::GetRun(target) => {
                let key = target.run.as_str().trim_start_matches("run-");
                ExecutionReply::Run(Box::new(fixture.run_detail(key, true)?))
            }
            ExecutionQuery::ListRunDetails(list) => ExecutionReply::RunDetails(page(
                fixture.list_run_details(&list.thread, &list.scope)?,
            )),
            ExecutionQuery::GetConversationPlan(target) => {
                let key = fixture.thread_key(&target.thread).unwrap_or_default();
                ExecutionReply::ConversationPlan(Box::new(match fixture.measured.plans.get(key) {
                    Some(plan) => PlanSummary {
                        updated_at_unix_ms: None,
                        ..plan.summary.value.clone()
                    },
                    None => PlanSummary {
                        thread: target.thread.clone(),
                        plan_id: None,
                        revision: Revision(1),
                        progress: PlanProgress::default(),
                        updated_at_unix_ms: None,
                        lane_leaves: 0,
                    },
                }))
            }
            ExecutionQuery::ReadConversationPlanTree(read) => {
                let key = fixture.thread_key(&read.thread).unwrap_or_default();
                let plan = fixture
                    .measured
                    .plans
                    .get(key)
                    .ok_or_else(|| format!("no measured plan for {key}"))?;
                let titles = fixture.inputs.plan_titles.get(key);
                let mut nodes = plan
                    .tree
                    .value
                    .nodes
                    .iter()
                    .map(|node| {
                        Ok(PlanNodeView {
                            task_id: node.task_id.clone(),
                            parent_id: node.parent_id.clone(),
                            position: node.position,
                            depth: node.depth,
                            title: titles
                                .and_then(|t| t.get(&node.task_id))
                                .cloned()
                                .ok_or_else(|| {
                                    format!("no English title for {key} {}", node.task_id)
                                })?,
                            weight: node.weight,
                            status: node.status,
                            child_count: node.child_count,
                            progress_ppm: node.progress_ppm,
                            link: None,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                // The tree shows one screenful of a flat plan and the tasks in progress are
                // spread over all of it, so the shot lists them first.
                nodes.sort_by_key(|node| node.status != Some(PlanTaskStatus::InProgress));
                for (position, node) in (0..).zip(&mut nodes) {
                    node.position = position;
                }
                ExecutionReply::ConversationPlanTree(Box::new(PlanTreePage {
                    plan_id: plan.summary.value.plan_id.clone(),
                    revision: plan.tree.value.revision,
                    progress: plan.tree.value.progress,
                    nodes,
                    next_cursor: None,
                }))
            }
            ExecutionQuery::ReadConversationPlanHistory(read) => {
                let key = fixture.thread_key(&read.thread).unwrap_or_default();
                // Without a measured history the History section stays unread.
                let Some(page) = fixture.plan_history(key, read.after_revision, read.limit)? else {
                    return Ok(Answered::Hold);
                };
                ExecutionReply::ConversationPlanHistory(Box::new(page))
            }
            _ => return Ok(Answered::Pass),
        };
        Ok(Answered::Reply(QueryReply::Execution(reply)))
    }

    fn diagnostics(&self, query: &DiagnosticsQuery) -> Result<Answered, String> {
        let fixture = &self.fixture;
        let reply = match query {
            DiagnosticsQuery::GetThreadUsage(read) => {
                let key = fixture.thread_key(&read.thread).unwrap_or_default();
                let Some(record) = fixture.measured.threads.get(key) else {
                    return Ok(Answered::Hold);
                };
                let mut usage = record.usage.value.clone();
                // The wall time is drawn as it was received, not advanced to now.
                usage.running = false;
                DiagnosticsReply::ThreadUsage(ready(&read.operation_id, usage))
            }
            DiagnosticsQuery::GetRunUsage(read) => {
                let key = read.run.as_str().trim_start_matches("run-");
                let Some(record) = fixture.measured.runs.get(key) else {
                    return Ok(Answered::Hold);
                };
                let mut usage = record.usage.value.clone();
                usage.running = false;
                DiagnosticsReply::RunUsage(ready(&read.operation_id, usage))
            }
            DiagnosticsQuery::GetUsageSummary(read) => {
                let period = match read.range {
                    UsageRange::Today => &fixture.measured.usage.today.value,
                    UsageRange::Last7Days => &fixture.measured.usage.last_7_days.value,
                    other => {
                        return Err(format!("the fixture holds no usage summary for {other:?}"));
                    }
                };
                let summary: UsageSummary = typed(json!({
                    "range": period.range, "from_day": period.from_day, "to_day": period.to_day,
                    "totals": period.totals, "days": period.days, "days_omitted": period.days_omitted,
                    "models": [], "models_omitted": 0,
                }))?;
                DiagnosticsReply::Usage(ready(&read.operation_id, summary))
            }
            DiagnosticsQuery::GetProviderQuotas(_) => {
                DiagnosticsReply::ProviderQuotas(self.quotas()?)
            }
            // The live view, the request log and the analysis are panes the shots do not open.
            _ => return Ok(Answered::Hold),
        };
        Ok(Answered::Reply(QueryReply::Diagnostics(reply)))
    }

    fn quotas(&self) -> Result<ProviderQuotas, String> {
        let quota = &self.fixture.inputs.quota;
        let profiles: Vec<Value> = quota
            .profiles
            .iter()
            .map(|profile| {
                json!({
                    "hidden_from_status_bar": false,
                    "profile": profile.profile, "provider": profile.provider,
                    "state": "ready", "fetched_at_ms": 1,
                    "windows": profile.windows.iter().map(|w| json!({
                        "id": w.id, "label": w.label,
                        "remaining_basis_points": w.remaining_percent * 100,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        typed(json!({"profiles": profiles}))
    }

    fn lanes(&self, query: &LanesQuery) -> Result<Answered, String> {
        let fixture = &self.fixture;
        let reply = match query {
            LanesQuery::ListLanes(list) => {
                if list.detached {
                    LanesReply::Lanes(page(Vec::new()).into())
                } else {
                    let lead = fixture.thread_key(&list.lead_thread).unwrap_or_default();
                    let lanes = fixture
                        .thread(lead)
                        .map(|t| t.lanes.clone())
                        .unwrap_or_default();
                    LanesReply::Lanes(
                        page(
                            lanes
                                .iter()
                                .map(|lane| self.lane_summary(lead, lane))
                                .collect::<Result<_, _>>()?,
                        )
                        .into(),
                    )
                }
            }
            LanesQuery::GetLane { lane_id } => {
                let lane = lane_id.as_str().trim_start_matches("lane-");
                let lead = fixture
                    .is_lane(lane)
                    .ok_or_else(|| format!("no fixture lane {lane}"))?
                    .to_owned();
                LanesReply::Lane(Box::new(typed(json!({
                    "summary": self.lane_summary(&lead, lane)?,
                    "delivery": {"held": false, "pending_count": 0},
                    "attention": [],
                }))?))
            }
            _ => return Ok(Answered::Hold),
        };
        Ok(Answered::Reply(QueryReply::Lanes(reply)))
    }

    fn lane_summary(
        &self,
        lead: &str,
        lane: &str,
    ) -> Result<workbench_protocol::namespaces::lanes::LaneSummary, String> {
        let fixture = &self.fixture;
        let thread = fixture
            .thread(lane)
            .ok_or_else(|| format!("no fixture lane {lane}"))?;
        let root = fixture
            .root_key(lane)
            .ok_or_else(|| format!("lane {lane} has no root run"))?;
        typed(json!({
            "lane_id": format!("lane-{lane}"), "thread_id": thread_id(lane),
            "lead_thread_id": thread_id(lead), "policy": "attached",
            "management_revision": "3", "brief_revision": "1",
            "objective_preview": thread.objective,
            "root_run": run_id(&root), "generation": "1", "start": "started",
            "last_activity_at": fixture.updated(1).to_string(), "revision": "1",
        }))
    }

    /// `profile/model` of the first candidate of the first member of a role's chain.
    fn first_model(&self, role: &str) -> Result<String, String> {
        let settings = &self.fixture.inputs.settings;
        let member = settings
            .roles
            .get(role)
            .and_then(|members| members.first())
            .ok_or_else(|| format!("no chain for the role {role}"))?;
        let candidate = settings
            .routes
            .get(&member.route)
            .and_then(|candidates| candidates.first())
            .ok_or_else(|| format!("no route {}", member.route))?;
        Ok(format!(
            "{}/{}",
            candidate.profile,
            candidate.model.as_deref().unwrap_or_default()
        ))
    }

    /// No credential is read here: every profile is listed as not signed in, so that the
    /// Providers section does not start the account reads of a signed-in provider.
    fn credentials(&self) -> Answered {
        let slots = self
            .fixture
            .inputs
            .settings
            .providers
            .iter()
            .map(|provider| CredentialSlot {
                sdk: None,
                profile: provider.name.clone(),
                kind: provider.kind,
                storage: CredentialRef::Keyring {
                    service: "evorch".into(),
                    account: provider.name.clone(),
                },
                state: CredentialState::Missing,
                login: None,
                fingerprint: None,
            })
            .collect();
        Answered::Reply(QueryReply::Auth(AuthReply::Status(AuthStatus {
            revision: Revision(1),
            slots,
        })))
    }

    fn settings(&self, query: &SettingsQuery) -> Result<Answered, String> {
        let reply = match query {
            SettingsQuery::GetSettingsSnapshot {} => {
                SettingsReply::Settings(Box::new(self.snapshot()?))
            }
            SettingsQuery::GetBindingSettings { .. } => {
                SettingsReply::BindingSettings(Box::new(self.bindings()?))
            }
            SettingsQuery::ModelChoices { project } => {
                let choice = |role: &str| -> Result<RoleModelChoice, String> {
                    Ok(RoleModelChoice {
                        model: self.first_model(role)?,
                        reasoning_effort: None,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    })
                };
                SettingsReply::ModelChoices(ProjectModelChoices {
                    project: project.clone(),
                    profiles: Vec::new(),
                    worker: choice("worker")?,
                    orchestrator: choice("orchestrator")?,
                })
            }
            _ => return Ok(Answered::Pass),
        };
        Ok(Answered::Reply(QueryReply::Settings(reply)))
    }

    /// The address the core gives a role in the settings file.
    fn role_address(role: &str) -> String {
        match role {
            "orchestrator" | "explorer" | "worker" | "reviewer" => role.to_owned(),
            other => format!("roles.{other}"),
        }
    }

    /// What the Routing and Agent Roles sections edit: the providers, the routes and the role
    /// chains of the author's file, as the core's form-shaped view of it.
    fn bindings(
        &self,
    ) -> Result<workbench_protocol::namespaces::settings::BindingSettingsView, String> {
        let settings = &self.fixture.inputs.settings;
        let revision = "a".repeat(64);
        let providers: Vec<Value> = settings
            .providers
            .iter()
            .map(|provider| {
                json!({
                    "name": provider.name, "kind": provider.kind,
                    "supports_image_generation": false,
                    "default_model": provider.default_model, "default_model_kind": "chat",
                    "models": provider.models.iter().map(|id| json!({
                        "id": id, "enabled": true, "kind": "chat",
                    })).collect::<Vec<_>>(),
                    "attributes": {"fast": true},
                })
            })
            .collect();
        let routes: Vec<Value> = settings
            .routes
            .iter()
            .map(|(name, candidates)| {
                let users: Vec<String> = settings
                    .roles
                    .iter()
                    .filter(|(_, chain)| chain.iter().any(|m| &m.route == name))
                    .map(|(role, _)| Self::role_address(role))
                    .collect();
                json!({
                    "name": name,
                    "candidates": candidates.iter().map(|c| json!({
                        "provider_profile": c.profile, "model": c.model, "kind": "chat",
                        "speed": c.speed.as_deref().unwrap_or("standard"),
                    })).collect::<Vec<_>>(),
                    "efforts": ["low", "medium", "high", "xhigh"],
                    "explicit_users": users, "implicit_users": [],
                    "fits_conversation": true, "fits_image_generation": false,
                })
            })
            .collect();
        let roles: Vec<Value> = settings
            .roles
            .iter()
            .map(|(role, chain)| {
                let categories: Vec<Value> = settings
                    .categories
                    .get(role)
                    .into_iter()
                    .flatten()
                    .map(|(category, members)| {
                        json!({"category": category, "binding": {"models": members_json(members)}})
                    })
                    .collect();
                json!({
                    "role": Self::role_address(role),
                    "binding": {"models": members_json(chain)},
                    "categories": categories,
                })
            })
            .collect();
        typed(json!({
            "revision": revision, "profile": "default", "profiles": ["default"],
            "providers": providers, "routes": routes, "roles": roles,
        }))
    }

    /// The settings of the author's config as the Model Settings modal reads them: the
    /// provider list and the document the Routing and Agent Roles sections parse.
    fn snapshot(&self) -> Result<SettingsSnapshot, String> {
        let settings = &self.fixture.inputs.settings;
        let mut document = String::from("version = 3\n");
        for provider in &settings.providers {
            let models: Vec<String> = provider.models.iter().map(|m| format!("{m:?}")).collect();
            document.push_str(&format!(
                "\n[providers.{}]\ntype = {:?}\nmodels = [{}]\ndefault_model = {:?}\n",
                provider.name,
                kind_word(provider.kind),
                models.join(", "),
                provider.default_model,
            ));
        }
        document.push_str("\n[routing.routes]\n");
        for (route, candidates) in &settings.routes {
            let items: Vec<String> = candidates
                .iter()
                .map(|c| {
                    let mut item = format!("{{ profile = {:?}", c.profile);
                    if let Some(model) = &c.model {
                        item.push_str(&format!(", model = {model:?}"));
                    }
                    if let Some(speed) = &c.speed {
                        item.push_str(&format!(", speed = {speed:?}"));
                    }
                    item.push_str(" }");
                    item
                })
                .collect();
            document.push_str(&format!("{route:?} = [{}]\n", items.join(", ")));
        }
        for (role, members) in &settings.roles {
            let header = match role.as_str() {
                "orchestrator" | "explorer" | "worker" | "reviewer" => {
                    format!("agents.{role}")
                }
                other => format!("agents.roles.{other}"),
            };
            document.push_str(&format!(
                "\n[{header}]\nmodels = [{}]\n",
                chain_toml(members)
            ));
            for (category, members) in settings.categories.get(role).into_iter().flatten() {
                document.push_str(&format!(
                    "\n[{header}.categories.{category}]\nmodels = [{}]\n",
                    chain_toml(members)
                ));
            }
        }
        let revision = SettingsRevision::new("a".repeat(64)).map_err(|e| e.to_string())?;
        Ok(SettingsSnapshot {
            include_notices: Vec::new(),
            resident_sessions: None,
            revision: revision.clone(),
            applied_revision: Some(revision),
            apply_failure: None,
            document,
            providers: settings
                .providers
                .iter()
                .map(|provider| ProviderView {
                    name: provider.name.clone(),
                    kind: provider.kind,
                    base_url: String::new(),
                    credential: CredentialRef::Keyring {
                        service: "evorch".into(),
                        account: provider.name.clone(),
                    },
                    models: provider
                        .models
                        .iter()
                        .map(|id| ModelView {
                            id: id.clone(),
                            enabled: true,
                            kind: ModelKind::Chat,
                            context_override: None,
                        })
                        .collect(),
                    excluded_models: Vec::new(),
                    default_model: provider.default_model.clone(),
                    show_quota: false,
                    quota_supported: false,
                    max_concurrent_requests: None,
                    stop_at_quota_used_percent: None,
                    stop_below_balance_usd: None,
                    management_credential: None,
                    supports_fast: false,
                })
                .collect(),
            problem: None,
            provider_templates: Vec::new(),
        })
    }
}

fn members_json(chain: &[InMember]) -> Vec<Value> {
    chain
        .iter()
        .map(|m| json!({"route": m.route, "reasoning_effort": m.reasoning_effort}))
        .collect()
}

fn chain_toml(chain: &[InMember]) -> String {
    let items: Vec<String> = chain
        .iter()
        .map(|m| match &m.reasoning_effort {
            Some(effort) => format!("{{ route = {:?}, reasoning_effort = {effort:?} }}", m.route),
            None => format!("{{ route = {:?} }}", m.route),
        })
        .collect();
    items.join(", ")
}

fn kind_word(kind: ProviderKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', "-")))
        .unwrap_or_default()
}

impl Responder for Answers {
    fn run_messages(&mut self, run: &RunId) -> Result<Vec<CommittedMessage>, String> {
        self.fixture
            .run_messages(run.as_str().trim_start_matches("run-"))
    }

    fn answer(&mut self, _feature: FeatureId, query: &Query) -> Result<Answered, String> {
        match query {
            Query::Workspace(q) => self.workspace(q),
            Query::Execution(q) => self.execution(q),
            Query::Diagnostics(q) => self.diagnostics(q),
            Query::Lanes(q) => self.lanes(q),
            Query::Settings(q) => self.settings(q),
            Query::Auth(AuthQuery::GetCredentialStatus {}) => Ok(self.credentials()),
            // Panes the shots do not open ask for their first read; it stays open.
            Query::Browser(_)
            | Query::PullRequests(_)
            | Query::Evaluation(_)
            | Query::Memory(_) => Ok(Answered::Hold),
            _ => Ok(Answered::Pass),
        }
    }
}

// ----------------------------------------------------------------- scenarios

/// Presses the one control labelled `label`, then lets the screen ask and be answered.
fn click(built: &mut Built, label: &str) -> Result<(), String> {
    let nodes: Vec<_> = built.harness.query_all_by_label(label).collect();
    let [node] = nodes.as_slice() else {
        return Err(format!("{} controls are labelled {label:?}", nodes.len()));
    };
    node.click();
    built.harness.run_steps(3);
    built.settle()?;
    built.harness.run_steps(4);
    Ok(())
}

/// As [`click`], for the one control whose label contains `part`.
fn click_containing(built: &mut Built, part: &str) -> Result<(), String> {
    let nodes: Vec<_> = built.harness.query_all_by_label_contains(part).collect();
    let [node] = nodes.as_slice() else {
        return Err(format!(
            "{} controls have {part:?} in their label",
            nodes.len()
        ));
    };
    node.click();
    built.harness.run_steps(3);
    built.settle()?;
    built.harness.run_steps(4);
    Ok(())
}

/// Folds the lowest leaf whose fold button `in_column` picks by its left edge, so the leaf
/// above it has the column.
fn collapse_lowest(built: &mut Built, in_column: fn(f32) -> bool) -> Result<(), String> {
    let nodes: Vec<_> = built
        .harness
        .query_all_by_label("Collapse leaf")
        .filter(|node| in_column(node.rect().min.x))
        .collect();
    let lowest = nodes
        .iter()
        .max_by(|a, b| a.rect().min.y.total_cmp(&b.rect().min.y))
        .ok_or("the column has no leaf to fold")?;
    lowest.click();
    built.harness.run_steps(3);
    built.settle()?;
    built.harness.run_steps(4);
    Ok(())
}

/// Folds the lower right leaf (Artifacts) so the Agents list has the column.
fn collapse_artifacts(built: &mut Built) -> Result<(), String> {
    collapse_lowest(built, |x| x > SIZE.0 / 2.0)
}

/// Drags with the pointer from `from` to `to`, then lets the screen settle.
fn drag(built: &mut Built, from: egui::Pos2, to: egui::Pos2) -> Result<(), String> {
    built.harness.hover_at(from);
    built.harness.run_steps(1);
    built.harness.drag_at(from);
    built.harness.run_steps(1);
    built.harness.hover_at(to);
    built.harness.run_steps(1);
    built.harness.drop_at(to);
    built.harness.run_steps(3);
    built.settle()?;
    built.harness.run_steps(4);
    Ok(())
}

fn pane_of(built: &Built, tab: CoreTab) -> Result<Rect, String> {
    built
        .harness
        .state()
        .pane_rect(tab)
        .ok_or_else(|| format!("no pane with {tab:?} in front"))
}

/// The one node labelled with `part`.
fn node_rect(built: &Built, part: &str) -> Result<Rect, String> {
    let nodes: Vec<_> = built.harness.query_all_by_label_contains(part).collect();
    let [node] = nodes.as_slice() else {
        return Err(format!(
            "{} nodes have {part:?} in their label",
            nodes.len()
        ));
    };
    Ok(node.rect())
}

/// Drags the lower edge of the Agents list, right above the row of finished runs, until the
/// first card of the thread's own subagents is whole. The cards of its lanes' subagents sit
/// above that one, so two or more cards are then whole.
fn show_two_cards(built: &mut Built) -> Result<(), String> {
    let pane = pane_of(built, CoreTab::Feature(FeatureId::Execution))?;
    let edge = |built: &Built| {
        node_rect(built, "Finished: ").map(|row| egui::pos2(pane.center().x, row.min.y - 4.5))
    };
    // As far down as it goes first, so that the card is drawn whole and has a rect.
    let from = edge(built)?;
    drag(built, from, egui::pos2(from.x, pane.max.y))?;
    let card = first_finished_card(built)?;
    let from = edge(built)?;
    drag(built, from, egui::pos2(from.x, card.max.y + 4.0))?;
    first_finished_card(built).map(drop)
}

/// Drags the separator left of the Plan pane until it is as wide as the conversation: its
/// tabs and task titles then fit, and it is about as wide as the band above the composer.
fn widen_plan(built: &mut Built) -> Result<(), String> {
    let conversation = pane_of(built, CoreTab::Conversation)?;
    let plan = pane_of(built, CoreTab::Plan)?;
    let y = plan.center().y;
    drag(
        built,
        egui::pos2((conversation.max.x + plan.min.x) / 2.0, y),
        egui::pos2((conversation.min.x + plan.max.x) / 2.0, y),
    )
}

/// The screen of `id`, settled and ready to be drawn or inspected.
pub fn build(id: &str, forbidden: &[String]) -> Result<Built, String> {
    let spec = SCENARIOS
        .iter()
        .find(|spec| spec.id == id)
        .ok_or_else(|| format!("unknown scenario {id:?}"))?;
    let fixture = Rc::new(Fixture::load()?);
    let selected = "lead";
    let shared = fixture.shared(selected)?;
    let mut built = Built::with_parts(shared, false, (PROJECT_ID, &thread_id(selected)), SIZE, DPI);
    built.set_responder(Box::new(Answers {
        fixture: fixture.clone(),
    }));
    built.settle()?;
    // Decisions is in front of the top right by default; the shots are of the Agents behind it.
    built
        .shared
        .lock()
        .map_err(|_| "the shared state is poisoned".to_owned())?
        .features
        .reveal(FeatureId::Execution);
    built.harness.run_steps(3);
    built.settle()?;
    built.harness.run_steps(4);
    match id {
        // The conversation stays in front: the sidebar lists the lanes and Agents the subagents.
        // The lower left leaf has nothing to show and is folded.
        "subagents-and-lanes" | "overview" => {
            collapse_artifacts(&mut built)?;
            collapse_lowest(&mut built, |x| x < SIZE.0 / 8.0)?;
            show_two_cards(&mut built)?;
        }
        "cache-tps-ttft" => {
            collapse_artifacts(&mut built)?;
            click(&mut built, "Agents scope: This thread")?;
        }
        "plan" => {
            click(&mut built, "Open plan")?;
            collapse_artifacts(&mut built)?;
            widen_plan(&mut built)?;
        }
        "role-agents" => {
            built.open_model_settings()?;
            click(&mut built, "Agent Roles")?;
        }
        "usage" => {
            collapse_artifacts(&mut built)?;
            click_containing(&mut built, " today")?;
        }
        other => return Err(format!("no operations for {other}")),
    }
    // No pointer: no hover highlight, no tooltip and no cursor drawn into the picture.
    built.harness.event(egui::Event::PointerGone);
    built.harness.run_steps(2);
    built.check_ready(spec, forbidden)?;
    Ok(built)
}

// ------------------------------------------------------------------- crops

/// The space between the parts of a cropped shot and around them, in pixels.
const GAP: u32 = 24;

/// The rows of the plan history the plan shot keeps.
const HISTORY_ROWS: usize = 5;

/// What the shot `id` keeps of the screen, as rows of parts that sit side by side, in logical
/// points as the screen drew them. No rows means the whole window.
pub fn parts(built: &Built, id: &str) -> Result<Vec<Vec<Rect>>, String> {
    let ctx = &built.harness.ctx;
    let pane = |tab: CoreTab| pane_of(built, tab);
    let part = |part: Part<'_>| {
        drawn::rect(ctx, part).ok_or_else(|| format!("{id}: {part:?} is not drawn whole"))
    };
    Ok(match id {
        "subagents-and-lanes" => vec![vec![
            pane(CoreTab::Projects)?,
            pane(CoreTab::Feature(FeatureId::Execution))?,
        ]],
        "cache-tps-ttft" => vec![
            vec![first_finished_card(built)?],
            vec![part(Part::StatusLine)?.expand2(egui::vec2(4.0, 0.0))],
        ],
        "plan" => {
            // The tasks in progress and a few completed ones: the shot ends below a whole row.
            let mut rows: Vec<Rect> = built
                .harness
                .query_all_by_label_contains(", Completed, weight ")
                .map(|node| node.rect())
                .collect();
            rows.sort_by(|a, b| a.min.y.total_cmp(&b.min.y));
            let last = rows.get(2).ok_or_else(|| format!("{id}: too few tasks"))?;
            let pane = pane(CoreTab::Plan)?;
            let mut plan = pane;
            plan.max.y = last.max.y + 4.0;
            // The history under the tree: its heading, with the line above it, and the newest
            // rows.
            let heading = node_rect(built, "Older changes")?;
            // The summary above the tree names a revision too.
            let mut changes: Vec<Rect> = built
                .harness
                .query_all_by_label_contains("Revision ")
                .map(|node| node.rect())
                .filter(|rect| rect.min.y >= heading.max.y)
                .collect();
            changes.sort_by(|a, b| a.min.y.total_cmp(&b.min.y));
            let end = changes
                .get(HISTORY_ROWS - 1)
                .ok_or_else(|| format!("{id}: too few history rows"))?;
            let mut history = pane;
            history.min.y = heading.min.y - 10.0;
            history.max.y = end.max.y + 4.0;
            vec![vec![part(Part::Band)?], vec![plan], vec![history]]
        }
        "role-agents" => {
            let centre = egui::pos2(SIZE.0 / 2.0, SIZE.1 / 2.0);
            let mut modal = ctx
                .layer_id_at(centre)
                .and_then(|layer| ctx.memory(|memory| memory.area_rect(layer.id)))
                .ok_or_else(|| format!("{id}: no modal is open"))?;
            // The role's Advanced fold starts where its column scrolls out of view, so the
            // content ends above it and the footer, with the line over it, follows.
            let mut content = modal;
            content.max.y = node_rect(built, "ADVANCED")?.min.y - 4.0;
            modal.min.y = part(Part::ModalFooter)?.min.y - 1.0;
            vec![vec![content], vec![modal]]
        }
        "usage" => {
            // The footer up to the end of the quotas: today's cost and what is left.
            let footer = part(Part::Footer)?;
            let quota = part(Part::Quota)?;
            let left = Rect::from_min_max(
                footer.min,
                egui::pos2(quota.max.x + footer.min.x + 8.0, footer.max.y),
            );
            // The chart under this heading does not fit the window, so the shot ends above it.
            let mut usage = pane(CoreTab::Feature(FeatureId::Diagnostics))?;
            usage.max.y = node_rect(built, "Request health")?.min.y - 4.0;
            vec![vec![usage], vec![left]]
        }
        "overview" => Vec::new(),
        other => return Err(format!("no crop for {other}")),
    })
}

/// The topmost card of a finished subagent that the Agents list shows whole.
fn first_finished_card(built: &Built) -> Result<Rect, String> {
    Fixture::load()?
        .measured
        .runs
        .values()
        .map(|record| &record.view.value)
        .filter(|run| run.summary.parent_run.is_some() && run.lifecycle == RunLifecycle::Terminal)
        .filter_map(|run| drawn::rect(&built.harness.ctx, Part::RunCard(run.summary.id.as_str())))
        .min_by(|a, b| a.min.y.total_cmp(&b.min.y))
        .ok_or_else(|| "no card of a finished subagent is shown whole".to_owned())
}

/// The picture of the shot `id`: the drawn window, or its [`parts`] put on the canvas colour.
pub fn render(built: &mut Built, id: &str) -> Result<RgbaImage, String> {
    let rows = parts(built, id)?;
    let full = built.render()?;
    if rows.is_empty() {
        return Ok(full);
    }
    let mut rows: Vec<Vec<RgbaImage>> = rows
        .iter()
        .map(|row| row.iter().map(|rect| crop(&full, *rect)).collect())
        .collect();
    // The two strips of the modal are one picture again.
    if id == "role-agents" {
        let strips: Vec<RgbaImage> = rows.into_iter().flatten().collect();
        rows = vec![vec![stack(&strips)]];
    }
    // Neither pane fills its column; both are cut where the longer one's content ends.
    if id == "subagents-and-lanes" {
        for row in &mut rows {
            let height = row.iter().map(content_height).max().unwrap_or(0) + GAP;
            for part in row {
                *part =
                    image::imageops::crop_imm(part, 0, 0, part.width(), height.min(part.height()))
                        .to_image();
            }
        }
    }
    let sizes: Vec<(u32, u32)> = rows
        .iter()
        .map(|row| {
            let width: u32 = row.iter().map(|part| part.width() + GAP).sum();
            let height = row.iter().map(RgbaImage::height).max().unwrap_or(0);
            (width + GAP, height)
        })
        .collect();
    let width = sizes.iter().map(|(width, _)| *width).max().unwrap_or(0);
    let height = sizes.iter().map(|(_, height)| height + GAP).sum::<u32>() + GAP;
    let background = image::Rgba(palette().CANVAS.to_array());
    let mut canvas = RgbaImage::from_pixel(width, height, background);
    let mut y = GAP;
    for (row, (row_width, row_height)) in rows.iter().zip(&sizes) {
        // A narrower row sits in the middle of the widest one.
        let mut x = GAP + (width - row_width) / 2;
        for part in row {
            image::imageops::replace(&mut canvas, part, x.into(), y.into());
            x += part.width() + GAP;
        }
        y += row_height + GAP;
    }
    Ok(canvas)
}

/// The rows of `image` down to the last one that is not one colour from side to side, the
/// edges of a pane aside.
fn content_height(image: &RgbaImage) -> u32 {
    let inner = 16..image.width().saturating_sub(16);
    (0..image.height())
        .rev()
        .find(|&y| {
            inner
                .clone()
                .any(|x| image.get_pixel(x, y) != image.get_pixel(inner.start, y))
        })
        .map_or(0, |y| y + 1)
}

/// `parts` of one width, one right under the other.
fn stack(parts: &[RgbaImage]) -> RgbaImage {
    let width = parts.iter().map(RgbaImage::width).max().unwrap_or(0);
    let height = parts.iter().map(RgbaImage::height).sum();
    let mut whole = RgbaImage::new(width, height);
    let mut y = 0;
    for part in parts {
        image::imageops::replace(&mut whole, part, 0, y);
        y += i64::from(part.height());
    }
    whole
}

/// The pixels of `image` under `rect`, which is in logical points at [`DPI`].
fn crop(image: &RgbaImage, rect: Rect) -> RgbaImage {
    let x = (rect.min.x * DPI).floor().max(0.0) as u32;
    let y = (rect.min.y * DPI).floor().max(0.0) as u32;
    let right = ((rect.max.x * DPI).ceil() as u32).min(image.width());
    let bottom = ((rect.max.y * DPI).ceil() as u32).min(image.height());
    image::imageops::crop_imm(image, x, y, right - x, bottom - y).to_image()
}
