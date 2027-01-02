//! Reads the measured values behind the README screenshots from a core that is already running.
//!
//! ```text
//! readme_measurements --ids <ids.local.json> --out <measured.json> --titles-out <plan-titles.local.json>
//!                     [--user-config <dir>] [--cache-thread <key>] [--plan-thread <key>]
//!                     [--tool-commit <sha>] [--settings-out <roles.local.json>]
//!                     [--history-to <revision>]
//! ```
//!
//! This is a development tool, not part of the product. It connects once to the core of the user's
//! configuration directory, as the management CLI does, and sends only the read-only queries the
//! GUI sends (see [`allowed`]). It never starts, stops or reconfigures a core and reaches nothing
//! outside the core. Real ids stay in `--ids` (kept out of the repository): the output carries the
//! keys of that file, as synthetic ids (`thr-<key>`, `run-<key>`), and no free text of the
//! session. Plan titles go to `--titles-out` only. The plan history read is that of the plan
//! thread (`--plan-thread`, else the one selected): the page the Plan tab shows at the revision of
//! the tree, or at `--history-to` for a tree measured earlier. `--settings-out` writes the provider names,
//! kinds and model names, the routes and the role chains of the current settings, from which the
//! fixture's `settings` are written with neutral profile names; it is kept out of the repository.
//!
//! Exit codes: 0 success; 2 arguments or files; 3 no core (not running, not ready, incompatible,
//! or no configuration directory); 4 a query failed, was cancelled or timed out; 5 no candidate
//! satisfies a screenshot condition; 6 a plausibility check failed.
//!
//! Every value is stamped with when it was requested and received. The values are the answers of
//! one running core at different moments: they are not one snapshot.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use core_launcher::handoff::diagnostics::connect::{Attempt, ConnectTarget, attempt};
use evorch::cli::{
    config_dir::user_config_dir,
    core_client::{client_config, operation_id},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use workbench_client::WorkbenchClient;
use workbench_protocol::{
    commands::ThreadTarget,
    handshake::LocalSurface,
    ids::{OperationId, RunId, ThreadId},
    namespaces::{
        ExecutionQuery, ExecutionReply,
        diagnostics::{
            DiagnosticsQuery, DiagnosticsReply, GetRunUsage, GetThreadUsage, GetUsageRequests,
            GetUsageSummary, ReadOutcome, RequestTiming, RunUsage, ThreadUsage, UsageDay,
            UsageFilter, UsageRange, UsageRequestPage, UsageRequestStatus, UsageSummary,
            UsageTotals,
        },
        execution::{
            RunDetail, RunRef, RunSource,
            plan::{
                PlanChange, PlanChangeCause, PlanHistoryPage, PlanHistoryQuery, PlanProgress,
                PlanStatusValues, PlanSummary, PlanTaskStatus, PlanTreePage, PlanTreeQuery,
            },
        },
        settings::{ChainEntry, SettingsQuery, SettingsReply},
    },
    operation::OperationState,
    queries::{PageRequest, Query, QueryReply},
    views::RunPhase,
    wire::Revision,
};

const SCHEMA: u32 = 1;
/// How many times a pending read is asked again (200 ms apart: 30 s).
const POLLS: u32 = 150;
/// The plan nodes the Plan tab shows without scrolling, as the capture checks them.
const PLAN_VISIBLE: usize = 8;
/// The revisions of one page of the plan history, as the Plan tab reads it.
const HISTORY_PAGE: u32 = 10;
const EXAMPLE_PATH: &str = "crates/evorch/examples/readme_measurements.rs";

// ------------------------------------------------------------------ failures

#[derive(Debug)]
enum Fail {
    /// Arguments or files (exit 2).
    Args(String),
    /// No usable core (exit 3).
    NoCore(String),
    /// A query failed, was cancelled, timed out or the core changed (exit 4).
    Query(String),
    /// No candidate satisfies a screenshot condition (exit 5).
    NoCandidate(String),
    /// A plausibility check failed (exit 6).
    Implausible(String),
}

impl Fail {
    fn code(&self) -> u8 {
        match self {
            Self::Args(_) => 2,
            Self::NoCore(_) => 3,
            Self::Query(_) => 4,
            Self::NoCandidate(_) => 5,
            Self::Implausible(_) => 6,
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Args(t)
            | Self::NoCore(t)
            | Self::Query(t)
            | Self::NoCandidate(t)
            | Self::Implausible(t) => t,
        }
    }
}

// --------------------------------------------------------------------- input

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdsFile {
    /// Thread key to real thread id.
    threads: BTreeMap<String, String>,
    /// Run key to the thread key it belongs to and its real id.
    runs: BTreeMap<String, RunEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunEntry {
    thread: String,
    id: String,
}

struct Args {
    ids: PathBuf,
    out: PathBuf,
    titles_out: PathBuf,
    user_config: Option<PathBuf>,
    cache_thread: Option<String>,
    plan_thread: Option<String>,
    tool_commit: Option<String>,
    settings_out: Option<PathBuf>,
    history_to: Option<u64>,
}

fn parse_args(args: &[String]) -> Result<Args, Fail> {
    let mut values: BTreeMap<&str, String> = BTreeMap::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let name = flag
            .strip_prefix("--")
            .ok_or_else(|| Fail::Args(format!("unexpected argument {flag:?}")))?;
        if !matches!(
            name,
            "ids"
                | "out"
                | "titles-out"
                | "user-config"
                | "cache-thread"
                | "plan-thread"
                | "tool-commit"
                | "settings-out"
                | "history-to"
        ) {
            return Err(Fail::Args(format!("unknown option --{name}")));
        }
        let value = it
            .next()
            .ok_or_else(|| Fail::Args(format!("--{name} needs a value")))?;
        if values.insert(name, value.clone()).is_some() {
            return Err(Fail::Args(format!("--{name} given more than once")));
        }
    }
    let required = |name: &str| {
        values
            .get(name)
            .cloned()
            .ok_or_else(|| Fail::Args(format!("--{name} is required")))
    };
    Ok(Args {
        ids: PathBuf::from(required("ids")?),
        out: PathBuf::from(required("out")?),
        titles_out: PathBuf::from(required("titles-out")?),
        user_config: values.get("user-config").map(PathBuf::from),
        cache_thread: values.get("cache-thread").cloned(),
        plan_thread: values.get("plan-thread").cloned(),
        tool_commit: values.get("tool-commit").cloned(),
        settings_out: values.get("settings-out").map(PathBuf::from),
        history_to: values
            .get("history-to")
            .map(|v| v.parse())
            .transpose()
            .map_err(|_| Fail::Args("--history-to needs a revision number".into()))?,
    })
}

// ------------------------------------------------------------------- the keys

/// The real ids and the keys they are written as. A real id the table does not know is an error:
/// nothing real is ever written out.
struct Keys {
    thread_ids: BTreeMap<String, String>,
    thread_by_real: BTreeMap<String, String>,
    /// Run key to (thread key, real id).
    run_ids: BTreeMap<String, (String, String)>,
    run_by_real: BTreeMap<String, String>,
}

impl Keys {
    fn new(ids: IdsFile) -> Result<Self, Fail> {
        let mut thread_by_real = BTreeMap::new();
        for (key, real) in &ids.threads {
            check_key(key)?;
            if thread_by_real.insert(real.clone(), key.clone()).is_some() {
                return Err(Fail::Args(format!("thread id of {key:?} listed twice")));
            }
        }
        let mut run_by_real = BTreeMap::new();
        let mut run_ids = BTreeMap::new();
        for (key, entry) in &ids.runs {
            check_key(key)?;
            if !ids.threads.contains_key(&entry.thread) {
                return Err(Fail::Args(format!(
                    "run {key:?} names the unknown thread key {:?}",
                    entry.thread
                )));
            }
            if run_by_real.insert(entry.id.clone(), key.clone()).is_some() {
                return Err(Fail::Args(format!("run id of {key:?} listed twice")));
            }
            run_ids.insert(key.clone(), (entry.thread.clone(), entry.id.clone()));
        }
        let keys = Self {
            thread_ids: ids.threads,
            thread_by_real,
            run_ids,
            run_by_real,
        };
        keys.check_run_key_order()?;
        Ok(keys)
    }

    /// The run keys have one width, and their order is the order of the real ids, oldest first
    /// (the reverse of `RunId::cmp_newest_first`), so that synthetic ids sort as the real ones.
    fn check_run_key_order(&self) -> Result<(), Fail> {
        let widths: BTreeSet<usize> = self.run_ids.keys().map(String::len).collect();
        if widths.len() > 1 {
            return Err(Fail::Args(
                "run keys must all have the same length (r001, r002, ...)".into(),
            ));
        }
        let mut real: Vec<RunId> = Vec::new();
        for (_, id) in self.run_ids.values() {
            real.push(RunId::new(id.clone()).map_err(|e| Fail::Args(format!("a run id: {e}")))?);
        }
        // `run_ids` iterates in key order; the real ids must then be oldest first.
        if real
            .windows(2)
            .any(|pair| pair[0].cmp_newest_first(&pair[1]) != std::cmp::Ordering::Greater)
        {
            return Err(Fail::Args(
                "run keys must be numbered in the order of the real ids, oldest first".into(),
            ));
        }
        Ok(())
    }

    fn real_thread(&self, key: &str) -> Result<ThreadId, Fail> {
        let real = self
            .thread_ids
            .get(key)
            .ok_or_else(|| Fail::Args(format!("unknown thread key {key:?}")))?;
        ThreadId::new(real.clone()).map_err(|e| Fail::Args(format!("a thread id: {e}")))
    }

    fn real_run(&self, key: &str) -> Result<RunId, Fail> {
        let (_, real) = self
            .run_ids
            .get(key)
            .ok_or_else(|| Fail::Args(format!("unknown run key {key:?}")))?;
        RunId::new(real.clone()).map_err(|e| Fail::Args(format!("a run id: {e}")))
    }

    fn thread_key(&self, real: &ThreadId) -> Result<String, Fail> {
        self.thread_by_real
            .get(real.as_str())
            .cloned()
            .ok_or_else(|| {
                Fail::Args(
                    "the core answered with a thread that is not in the ids file; add it".into(),
                )
            })
    }

    fn run_key(&self, real: &RunId) -> Result<String, Fail> {
        self.run_by_real.get(real.as_str()).cloned().ok_or_else(|| {
            Fail::Args("the core answered with a run that is not in the ids file; add it".into())
        })
    }

    fn thread(&self, real: &ThreadId) -> Result<ThreadId, Fail> {
        Ok(synthetic_thread(&self.thread_key(real)?))
    }

    fn run(&self, real: &RunId) -> Result<RunId, Fail> {
        Ok(synthetic_run(&self.run_key(real)?))
    }
}

fn check_key(key: &str) -> Result<(), Fail> {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        Ok(())
    } else {
        Err(Fail::Args(format!(
            "key {key:?} must be lowercase letters, digits and '-'"
        )))
    }
}

fn synthetic_thread(key: &str) -> ThreadId {
    ThreadId::new(format!("thr-{key}")).expect("a key makes a valid id")
}

fn synthetic_run(key: &str) -> RunId {
    RunId::new(format!("run-{key}")).expect("a key makes a valid id")
}

// --------------------------------------------------------------------- output

#[derive(Debug, Serialize)]
struct Stamped<T> {
    requested_at: String,
    received_at: String,
    value: T,
}

#[derive(Debug, Serialize)]
struct Measured {
    schema: u32,
    note: &'static str,
    tool: ToolRecord,
    core: CoreRecord,
    threads: BTreeMap<String, ThreadRecord>,
    runs: BTreeMap<String, RunRecord>,
    usage: PeriodRecords,
    plans: BTreeMap<String, PlanRecord>,
    selections: Selections,
    plausibility: Vec<Check>,
}

#[derive(Debug, Serialize)]
struct ToolRecord {
    example: &'static str,
    commit: Option<String>,
}

#[derive(Debug, Serialize)]
struct CoreRecord {
    server_build: String,
    instance_epoch: u64,
    connected_at: String,
}

#[derive(Debug, Serialize)]
struct ThreadRecord {
    root_run: Stamped<Option<RunId>>,
    usage: Stamped<ThreadUsage>,
}

#[derive(Debug, Serialize)]
struct RunRecord {
    thread: String,
    view: Stamped<RunDetail>,
    usage: Stamped<RunUsage>,
    attribution: Attribution,
}

#[derive(Debug, Serialize)]
struct Attribution {
    result: &'static str,
    /// The first ledger row of the run, if it has one: its run and thread, as keys.
    request_row: Stamped<Option<RequestRow>>,
}

#[derive(Debug, Serialize)]
struct RequestRow {
    run: RunId,
    thread: ThreadId,
}

#[derive(Debug, Serialize)]
struct PeriodRecords {
    today: Stamped<PeriodUsage>,
    last_7_days: Stamped<PeriodUsage>,
}

/// What the summary keeps: no model names, facets or project ids.
#[derive(Debug, Serialize)]
struct PeriodUsage {
    range: UsageRange,
    from_day: String,
    to_day: String,
    totals: UsageTotals,
    days: Vec<UsageDay>,
    days_omitted: u32,
}

#[derive(Debug, Serialize)]
struct PlanRecord {
    summary: Stamped<PlanSummary>,
    tree: Stamped<PlanTree>,
    #[serde(skip_serializing_if = "Option::is_none")]
    history: Option<Stamped<PlanHistory>>,
}

/// One page of the plan history, without its free text and run ids.
#[derive(Debug, Serialize)]
struct PlanHistory {
    revision: Revision,
    entries: Vec<HistoryEntry>,
}

#[derive(Debug, Serialize)]
struct HistoryEntry {
    revision: Revision,
    updated_at_unix_ms: Option<i64>,
    change: Option<HistoryChange>,
}

#[derive(Debug, Serialize)]
struct HistoryChange {
    cause: PlanChangeCause,
    changes: Vec<PlanChange>,
}

/// `change` with its task ids replaced by `id`. Titles become empty strings, which only say that
/// the change set one; descriptions, results and blockers are left out.
fn sanitize_change(change: &PlanChange, id: &mut impl FnMut(&str) -> String) -> PlanChange {
    match change {
        PlanChange::Added {
            task_id,
            parent_id,
            position,
            weight,
            status,
            ..
        } => PlanChange::Added {
            task_id: id(task_id),
            parent_id: parent_id.as_deref().map(id),
            position: *position,
            title: String::new(),
            description: String::new(),
            weight: *weight,
            status: *status,
        },
        PlanChange::Updated {
            task_id,
            title,
            weight,
            status,
            ..
        } => PlanChange::Updated {
            task_id: id(task_id),
            title: title.as_ref().map(|_| String::new()),
            description: None,
            result: None,
            blocker: None,
            weight: *weight,
            status: *status,
        },
        PlanChange::Moved {
            task_id,
            parent_id,
            position,
        } => PlanChange::Moved {
            task_id: id(task_id),
            parent_id: parent_id.as_deref().map(id),
            position: *position,
        },
        PlanChange::SubtreeRemoved { task_id, task_ids } => PlanChange::SubtreeRemoved {
            task_id: id(task_id),
            task_ids: task_ids.iter().map(|task| id(task)).collect(),
        },
        PlanChange::Cleared { removed } => PlanChange::Cleared { removed: *removed },
    }
}

/// The history of one plan, its tasks named as the tree's are. A task the tree no longer has gets
/// an id after the tree's and the title the page gave it.
fn sanitize_history(
    page: &PlanHistoryPage,
    to: u64,
    task_ids: &mut BTreeMap<String, String>,
    titles: &mut BTreeMap<String, String>,
) -> PlanHistory {
    let mut id = |real: &str| {
        let next = task_ids.len() + 1;
        task_ids
            .entry(real.to_owned())
            .or_insert_with(|| format!("t{next:03}"))
            .clone()
    };
    let mut removed: BTreeMap<String, String> = BTreeMap::new();
    let entries = page
        .entries
        .iter()
        .filter(|entry| entry.revision.0 <= to)
        .map(|entry| HistoryEntry {
            revision: entry.revision,
            updated_at_unix_ms: entry.updated_at_unix_ms,
            change: entry.change.as_ref().map(|change| HistoryChange {
                cause: change.cause,
                changes: change
                    .changes
                    .iter()
                    .map(|item| {
                        let clean = sanitize_change(item, &mut id);
                        if let (
                            PlanChange::Added { title, .. }
                            | PlanChange::Updated {
                                title: Some(title), ..
                            },
                            PlanChange::Added { task_id, .. } | PlanChange::Updated { task_id, .. },
                        ) = (item, &clean)
                        {
                            removed.insert(task_id.clone(), title.clone());
                        }
                        clean
                    })
                    .collect(),
            }),
        })
        .collect();
    for (task, title) in removed {
        titles.entry(task).or_insert(title);
    }
    PlanHistory {
        revision: Revision(to),
        entries,
    }
}

#[derive(Debug, Serialize)]
struct PlanTree {
    revision: Revision,
    progress: PlanProgress,
    nodes: Vec<PlanNode>,
}

/// A task of the plan, without its title (the title is free text of the session).
#[derive(Debug, Serialize)]
struct PlanNode {
    task_id: String,
    parent_id: Option<String>,
    position: u32,
    depth: u32,
    weight: u8,
    status: Option<PlanTaskStatus>,
    child_count: u32,
    progress_ppm: PlanStatusValues,
}

#[derive(Debug, Default, Serialize)]
struct Selections {
    cache_thread: Option<String>,
    plan_thread: Option<String>,
    candidates: Vec<Candidate>,
    excluded_runs: Vec<ExcludedRun>,
}

#[derive(Debug, Serialize)]
struct Candidate {
    kind: &'static str,
    thread: String,
    accepted: bool,
    reason: String,
}

#[derive(Debug, Serialize)]
struct ExcludedRun {
    run: String,
    reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Level {
    Pass,
    Fail,
    Warn,
    Skipped,
}

#[derive(Debug, Serialize)]
struct Check {
    check: String,
    level: Level,
    detail: String,
}

// ---------------------------------------------------------------------- time

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` of Unix milliseconds (UTC).
fn iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        ms % 1000
    )
}

// ------------------------------------------------------------------- queries

/// The only queries this tool sends: the reads the GUI sends for the values it shows. Anything
/// else is refused before it leaves this process: no command, no provider quota read (it can
/// start polling the provider) and no live usage. The settings read is the credential-free view
/// of the role chains.
fn allowed(query: &Query) -> bool {
    match query {
        Query::Diagnostics(inner) => matches!(
            inner,
            DiagnosticsQuery::GetThreadUsage(_)
                | DiagnosticsQuery::GetRunUsage(_)
                | DiagnosticsQuery::GetUsageSummary(_)
                | DiagnosticsQuery::ListUsageRequests(_)
        ),
        Query::Execution(inner) => matches!(
            inner,
            ExecutionQuery::GetThreadExecution(_)
                | ExecutionQuery::GetRun(_)
                | ExecutionQuery::GetConversationPlan(_)
                | ExecutionQuery::ReadConversationPlanTree(_)
                | ExecutionQuery::ReadConversationPlanHistory(_)
        ),
        Query::Settings(inner) => matches!(inner, SettingsQuery::GetBindingSettings { .. }),
        _ => false,
    }
}

fn chain(entries: &[ChainEntry]) -> Vec<Value> {
    entries
        .iter()
        .map(|entry| json!({"route": entry.route, "reasoning_effort": entry.reasoning_effort}))
        .collect()
}

struct Core {
    client: WorkbenchClient,
}

impl Core {
    /// Providers, routes and role chains of the current settings; nothing else of the view.
    async fn role_chains(&self) -> Result<Value, Fail> {
        let reply = self
            .ask(Query::Settings(SettingsQuery::GetBindingSettings {
                profile: None,
            }))
            .await?;
        let QueryReply::Settings(SettingsReply::BindingSettings(view)) = reply else {
            return Err(Fail::Query("a reply of another kind".into()));
        };
        let providers: Vec<Value> = view
            .providers
            .iter()
            .map(|p| {
                let models: Vec<&str> = p
                    .models
                    .iter()
                    .filter(|m| m.enabled)
                    .map(|m| m.id.as_str())
                    .collect();
                json!({"name": p.name, "kind": p.kind, "models": models,
                    "default_model": p.default_model})
            })
            .collect();
        let routes: BTreeMap<&str, Vec<Value>> = view
            .routes
            .iter()
            .map(|route| {
                let candidates = route
                    .candidates
                    .iter()
                    .map(|c| {
                        json!({"profile": c.provider_profile, "model": c.model,
                            "speed": c.speed})
                    })
                    .collect();
                (route.name.as_str(), candidates)
            })
            .collect();
        let roles: Vec<Value> = view
            .roles
            .iter()
            .map(|role| {
                let categories: BTreeMap<&str, Vec<Value>> = role
                    .categories
                    .iter()
                    .map(|c| (c.category.as_str(), chain(&c.binding.models)))
                    .collect();
                json!({"role": role.role, "models": chain(&role.binding.models),
                    "categories": categories})
            })
            .collect();
        Ok(json!({"providers": providers, "routes": routes, "roles": roles}))
    }

    async fn ask(&self, query: Query) -> Result<QueryReply, Fail> {
        if !allowed(&query) {
            return Err(Fail::Query(
                "refusing a query that is not on the list".into(),
            ));
        }
        self.client
            .query(query)
            .await
            .map_err(|e| Fail::Query(format!("the core did not answer a read: {e}")))
    }

    /// A background read: asked again with the same id and request until it is `Ready`.
    async fn read<T>(
        &self,
        make: impl Fn(OperationId) -> Query,
        pick: impl Fn(QueryReply) -> Option<ReadOutcome<T>>,
    ) -> Result<Stamped<T>, Fail> {
        let id = operation_id("readme").map_err(|e| Fail::Query(e.to_string()))?;
        let requested_at = iso(now_ms());
        for attempt_number in 0..POLLS {
            let reply = self.ask(make(id.clone())).await?;
            let outcome = pick(reply).ok_or_else(|| {
                Fail::Query("the core answered with a reply of another kind".into())
            })?;
            match outcome.operation.state {
                OperationState::Ready => {
                    let value = outcome
                        .data
                        .ok_or_else(|| Fail::Query("a ready read carried no data".into()))?;
                    return Ok(Stamped {
                        requested_at,
                        received_at: iso(now_ms()),
                        value,
                    });
                }
                OperationState::Pending => {
                    if attempt_number + 1 < POLLS {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
                OperationState::Failed { .. } => {
                    return Err(Fail::Query("a read failed in the core".into()));
                }
                OperationState::Cancelled { .. } => {
                    return Err(Fail::Query("a read was cancelled in the core".into()));
                }
            }
        }
        Err(Fail::Query("a read stayed pending too long".into()))
    }

    async fn thread_usage(&self, thread: &ThreadId) -> Result<Stamped<ThreadUsage>, Fail> {
        self.read(
            |operation_id| {
                Query::Diagnostics(DiagnosticsQuery::GetThreadUsage(GetThreadUsage {
                    operation_id,
                    thread: thread.clone(),
                }))
            },
            |reply| match reply {
                QueryReply::Diagnostics(DiagnosticsReply::ThreadUsage(outcome)) => Some(*outcome),
                _ => None,
            },
        )
        .await
    }

    async fn run_usage(&self, run: &RunId) -> Result<Stamped<RunUsage>, Fail> {
        self.read(
            |operation_id| {
                Query::Diagnostics(DiagnosticsQuery::GetRunUsage(GetRunUsage {
                    operation_id,
                    run: run.clone(),
                }))
            },
            |reply| match reply {
                QueryReply::Diagnostics(DiagnosticsReply::RunUsage(outcome)) => Some(*outcome),
                _ => None,
            },
        )
        .await
    }

    async fn summary(&self, range: UsageRange) -> Result<Stamped<UsageSummary>, Fail> {
        self.read(
            |operation_id| {
                Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(GetUsageSummary {
                    operation_id,
                    range,
                    filter: UsageFilter::default(),
                }))
            },
            |reply| match reply {
                QueryReply::Diagnostics(DiagnosticsReply::Usage(outcome)) => Some(*outcome),
                _ => None,
            },
        )
        .await
    }

    async fn first_request(&self, run: &RunId) -> Result<Stamped<UsageRequestPage>, Fail> {
        self.read(
            |operation_id| {
                Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(GetUsageRequests {
                    operation_id,
                    range: UsageRange::AllTime,
                    filter: UsageFilter::default(),
                    run: Some(run.clone()),
                    status: UsageRequestStatus::default(),
                    page: PageRequest {
                        cursor: None,
                        limit: 1,
                    },
                }))
            },
            |reply| match reply {
                QueryReply::Diagnostics(DiagnosticsReply::UsageRequests(outcome)) => Some(*outcome),
                _ => None,
            },
        )
        .await
    }

    async fn root_run(&self, thread: &ThreadId) -> Result<Stamped<Option<RunId>>, Fail> {
        let requested_at = iso(now_ms());
        let reply = self
            .ask(Query::Execution(ExecutionQuery::GetThreadExecution(
                ThreadTarget {
                    thread: thread.clone(),
                },
            )))
            .await?;
        let QueryReply::Execution(ExecutionReply::ThreadExecution(execution)) = reply else {
            return Err(Fail::Query("a reply of another kind".into()));
        };
        Ok(Stamped {
            requested_at,
            received_at: iso(now_ms()),
            value: execution.root_run,
        })
    }

    async fn run_detail(&self, thread: &ThreadId, run: &RunId) -> Result<Stamped<RunDetail>, Fail> {
        let requested_at = iso(now_ms());
        let reply = self
            .ask(Query::Execution(ExecutionQuery::GetRun(RunRef {
                thread: thread.clone(),
                run: run.clone(),
            })))
            .await?;
        let QueryReply::Execution(ExecutionReply::Run(detail)) = reply else {
            return Err(Fail::Query("a reply of another kind".into()));
        };
        Ok(Stamped {
            requested_at,
            received_at: iso(now_ms()),
            value: *detail,
        })
    }

    async fn plan_summary(&self, thread: &ThreadId) -> Result<Stamped<PlanSummary>, Fail> {
        let requested_at = iso(now_ms());
        let reply = self
            .ask(Query::Execution(ExecutionQuery::GetConversationPlan(
                ThreadTarget {
                    thread: thread.clone(),
                },
            )))
            .await?;
        let QueryReply::Execution(ExecutionReply::ConversationPlan(summary)) = reply else {
            return Err(Fail::Query("a reply of another kind".into()));
        };
        Ok(Stamped {
            requested_at,
            received_at: iso(now_ms()),
            value: *summary,
        })
    }

    /// The page of the history that ends at revision `to`.
    async fn plan_history(
        &self,
        thread: &ThreadId,
        to: u64,
    ) -> Result<Stamped<PlanHistoryPage>, Fail> {
        let requested_at = iso(now_ms());
        let reply = self
            .ask(Query::Execution(
                ExecutionQuery::ReadConversationPlanHistory(PlanHistoryQuery {
                    thread: thread.clone(),
                    after_revision: Some(Revision(to.saturating_sub(u64::from(HISTORY_PAGE)))),
                    limit: Some(HISTORY_PAGE),
                }),
            ))
            .await?;
        let QueryReply::Execution(ExecutionReply::ConversationPlanHistory(page)) = reply else {
            return Err(Fail::Query("a reply of another kind".into()));
        };
        Ok(Stamped {
            requested_at,
            received_at: iso(now_ms()),
            value: *page,
        })
    }

    /// The whole tree: its pages joined, as long as they are of one revision.
    async fn plan_tree(&self, thread: &ThreadId) -> Result<Stamped<PlanTreePage>, Fail> {
        let requested_at = iso(now_ms());
        let mut whole: Option<PlanTreePage> = None;
        let mut cursor = None;
        loop {
            let reply = self
                .ask(Query::Execution(ExecutionQuery::ReadConversationPlanTree(
                    PlanTreeQuery {
                        thread: thread.clone(),
                        cursor,
                        limit: Some(100),
                    },
                )))
                .await?;
            let QueryReply::Execution(ExecutionReply::ConversationPlanTree(page)) = reply else {
                return Err(Fail::Query("a reply of another kind".into()));
            };
            let page = *page;
            cursor = page.next_cursor.clone();
            match &mut whole {
                None => whole = Some(page),
                Some(whole) if whole.revision == page.revision => {
                    whole.nodes.extend(page.nodes);
                    whole.next_cursor = page.next_cursor;
                }
                Some(_) => {
                    return Err(Fail::Query("the plan changed between its pages".into()));
                }
            }
            if cursor.is_none() {
                break;
            }
        }
        Ok(Stamped {
            requested_at,
            received_at: iso(now_ms()),
            value: whole.ok_or_else(|| Fail::Query("no page of the plan".into()))?,
        })
    }
}

// -------------------------------------------------------------------- the run

/// What the screenshots show of one run, kept in memory while the checks run.
struct RunData {
    key: String,
    thread_key: String,
    detail: Stamped<RunDetail>,
    usage: Stamped<RunUsage>,
    row: Stamped<UsageRequestPage>,
    result: &'static str,
}

fn sanitize_detail(keys: &Keys, mut detail: RunDetail) -> Result<RunDetail, Fail> {
    detail.summary.id = keys.run(&detail.summary.id)?;
    detail.summary.thread = keys.thread(&detail.summary.thread)?;
    detail.summary.parent_run = detail
        .summary
        .parent_run
        .as_ref()
        .map(|run| keys.run(run))
        .transpose()?;
    detail.summary.idle_compact_due_at = None;
    detail.summary.automatic_wake_failure = None;
    detail.summary.revision = Revision(1);
    detail.name = String::new();
    detail.category = None;
    detail.terminal_reason = None;
    detail.updated_at = None;
    detail.revision = Revision(1);
    Ok(detail)
}

fn level_of(ok: bool, otherwise: Level) -> Level {
    if ok { Level::Pass } else { otherwise }
}

struct Checks(Vec<Check>);

impl Checks {
    fn push(&mut self, check: impl Into<String>, level: Level, detail: impl Into<String>) {
        self.0.push(Check {
            check: check.into(),
            level,
            detail: detail.into(),
        });
    }

    fn timing(&mut self, label: &str, timing: &RequestTiming) {
        match (timing.cache_read_tokens, timing.input_tokens) {
            (Some(cache), Some(input)) => self.push(
                format!("{label}: cache_read <= input"),
                level_of(cache <= input, Level::Fail),
                format!("cache_read {cache}, input {input}"),
            ),
            _ => self.push(
                format!("{label}: cache_read <= input"),
                Level::Skipped,
                "a value is missing",
            ),
        }
        match timing.tokens_per_second_x10 {
            Some(tps) => self.push(
                format!("{label}: 0 < tps <= 5000"),
                level_of(tps > 0 && tps <= 50_000, Level::Warn),
                format!("tps_x10 {tps}"),
            ),
            None => self.push(
                format!("{label}: 0 < tps <= 5000"),
                Level::Skipped,
                "no value",
            ),
        }
        match timing.ttft_ms {
            Some(ttft) => self.push(
                format!("{label}: ttft <= 600000 ms"),
                level_of(ttft <= 600_000, Level::Warn),
                format!("ttft_ms {ttft}"),
            ),
            None => self.push(
                format!("{label}: ttft <= 600000 ms"),
                Level::Skipped,
                "no value",
            ),
        }
    }
}

/// A file with free text or settings of the author is never written inside a repository.
fn outside_git(option: &str, path: &Path) -> Result<(), Fail> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = std::fs::canonicalize(dir)
        .map_err(|e| Fail::Args(format!("cannot resolve the {option} directory: {e}")))?;
    if dir.ancestors().any(|d| d.join(".git").exists()) {
        return Err(Fail::Args(format!(
            "{option} must not be inside a git repository"
        )));
    }
    Ok(())
}

async fn run(args: Args) -> Result<(), Fail> {
    let ids: IdsFile = serde_json::from_slice(
        &std::fs::read(&args.ids).map_err(|e| Fail::Args(format!("cannot read --ids: {e}")))?,
    )
    .map_err(|e| Fail::Args(format!("--ids is not valid: {e}")))?;
    let keys = Keys::new(ids)?;
    outside_git("--titles-out", &args.titles_out)?;
    if let Some(path) = &args.settings_out {
        outside_git("--settings-out", path)?;
    }

    // The configuration directory must already exist: `ConfigIdentity::new` would make one.
    let dir = args
        .user_config
        .clone()
        .or_else(user_config_dir)
        .ok_or_else(|| Fail::NoCore("cannot resolve the user config directory".into()))?;
    match std::fs::metadata(&dir) {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            return Err(Fail::NoCore(
                "the configuration directory does not exist; nothing was created".into(),
            ));
        }
    }
    let target = core_instance::ConfigIdentity::new(&dir)
        .and_then(ConnectTarget::new)
        .map_err(|e| Fail::NoCore(format!("cannot use the configuration directory: {e}")))?;
    let mut client = client_config(&[]);
    client.local_surface = Some(LocalSurface::Cli);
    let connected = match attempt(&target, &client).await {
        Ok(Attempt::Ready(core)) => core,
        Ok(Attempt::NotRunning) => {
            return Err(Fail::NoCore(
                "no core is running for this configuration".into(),
            ));
        }
        Ok(Attempt::NotReady(why)) => {
            return Err(Fail::NoCore(format!("the core is not ready: {why}")));
        }
        Err(e) => return Err(Fail::NoCore(format!("cannot reach the core: {e}"))),
    };
    let connected_at = iso(now_ms());
    let hello = connected.client.server_hello().clone();
    let core = Core {
        client: connected.client,
    };

    // Threads.
    let mut thread_usage: BTreeMap<String, Stamped<ThreadUsage>> = BTreeMap::new();
    let mut root_runs: BTreeMap<String, Stamped<Option<RunId>>> = BTreeMap::new();
    for key in keys.thread_ids.keys() {
        let real = keys.real_thread(key)?;
        let root = core.root_run(&real).await?;
        let usage = core.thread_usage(&real).await?;
        root_runs.insert(key.clone(), root);
        thread_usage.insert(key.clone(), usage);
    }
    // The root run of every thread must be known by key.
    for (thread_key, root) in &root_runs {
        if let Some(root) = &root.value {
            keys.run_key(root).map_err(|_| {
                Fail::Args(format!(
                    "the root run of the thread {thread_key} is not in the ids file; add it"
                ))
            })?;
        }
    }

    // Runs.
    let mut run_data: Vec<RunData> = Vec::new();
    let mut selections = Selections::default();
    for (key, (thread_key, _)) in &keys.run_ids {
        let thread = keys.real_thread(thread_key)?;
        let run = keys.real_run(key)?;
        let detail = core.run_detail(&thread, &run).await?;
        let usage = core.run_usage(&run).await?;
        let row = core.first_request(&run).await?;
        // The saved detail of a run echoes the thread it was asked under, so a ledger row,
        // where there is one, is the independent evidence of ownership.
        let row_ok = row.value.items.first().is_none_or(|item| {
            item.run.as_ref() == Some(&run) && item.thread.as_ref() == Some(&thread)
        });
        let detail_ok = detail.value.summary.thread == thread;
        if !(row_ok && detail_ok) {
            return Err(Fail::NoCandidate(format!(
                "the run {key} does not belong to the thread {thread_key} by the ledger"
            )));
        }
        let result = if row.value.items.is_empty() {
            match detail.value.source {
                RunSource::Live => "live_no_rows",
                RunSource::HistoryOnly => "excluded",
            }
        } else {
            "ok"
        };
        if result == "excluded" {
            selections.excluded_runs.push(ExcludedRun {
                run: key.clone(),
                reason: "a saved run with no ledger row: its thread cannot be confirmed",
            });
        }
        run_data.push(RunData {
            key: key.clone(),
            thread_key: thread_key.clone(),
            detail,
            usage,
            row,
            result,
        });
    }

    // Periods: Today first, so that Last 7 days (read later) holds it.
    let today = core.summary(UsageRange::Today).await?;
    let last7 = core.summary(UsageRange::Last7Days).await?;

    // Plans, by thread key.
    let mut plan_data: BTreeMap<String, (Stamped<PlanSummary>, Option<Stamped<PlanTreePage>>)> =
        BTreeMap::new();
    for key in keys.thread_ids.keys() {
        let real = keys.real_thread(key)?;
        let summary = core.plan_summary(&real).await?;
        let tree = if summary.value.plan_id.is_some() {
            let mut tree = core.plan_tree(&real).await?;
            if tree.value.revision != summary.value.revision {
                tree = core.plan_tree(&real).await?;
            }
            Some(tree)
        } else {
            None
        };
        plan_data.insert(key.clone(), (summary, tree));
    }

    // ------------------------------------------------------------- selection
    let displayed: Vec<&RunData> = run_data.iter().filter(|r| r.result != "excluded").collect();

    // The lanes in the order of the ids file, the lead last.
    let mut cache_candidates: Vec<&String> = keys
        .thread_ids
        .keys()
        .filter(|k| k.as_str() != "lead")
        .collect();
    cache_candidates.extend(keys.thread_ids.keys().filter(|k| k.as_str() == "lead"));
    let mut cache_pick: Option<String> = None;
    for key in cache_candidates {
        let reason = cache_condition(key, &root_runs, &thread_usage, &displayed);
        let forced = args.cache_thread.as_deref().is_none_or(|k| k == key);
        let chosen = reason.is_ok() && forced && cache_pick.is_none();
        selections.candidates.push(Candidate {
            kind: "cache_thread",
            thread: key.clone(),
            accepted: chosen,
            reason: reason.err().unwrap_or_else(|| {
                if chosen {
                    "satisfies the conditions".into()
                } else {
                    "satisfies the conditions, not chosen".into()
                }
            }),
        });
        if chosen {
            cache_pick = Some(key.clone());
        }
    }
    selections.cache_thread = cache_pick.clone();

    let mut plan_pick: Option<String> = None;
    for (key, (summary, tree)) in &plan_data {
        let reason = plan_condition(summary, tree.as_ref());
        let forced = args.plan_thread.as_deref().is_none_or(|k| k == key);
        let chosen = reason.is_ok() && forced && plan_pick.is_none();
        selections.candidates.push(Candidate {
            kind: "plan_thread",
            thread: key.clone(),
            accepted: chosen,
            reason: reason.err().unwrap_or_else(|| {
                if chosen {
                    "satisfies the conditions".into()
                } else {
                    "satisfies the conditions, not chosen".into()
                }
            }),
        });
        if chosen {
            plan_pick = Some(key.clone());
        }
    }
    selections.plan_thread = plan_pick.clone();

    let mut history: Option<(String, u64, Stamped<PlanHistoryPage>)> = None;
    if let Some(key) = args.plan_thread.as_ref().or(plan_pick.as_ref())
        && let Some((_, Some(tree))) = plan_data.get(key)
    {
        let to = args.history_to.unwrap_or(tree.value.revision.0);
        let page = core.plan_history(&keys.real_thread(key)?, to).await?;
        history = Some((key.clone(), to, page));
    }

    // --------------------------------------------------------- plausibility
    let mut checks = Checks(Vec::new());
    checks.push(
        "period: today.to_day == last_7_days.to_day",
        level_of(today.value.to_day == last7.value.to_day, Level::Fail),
        format!(
            "today to {}, last 7 days to {}",
            today.value.to_day, last7.value.to_day
        ),
    );
    checks.push(
        "period: today.requests <= last_7_days.requests",
        level_of(
            today.value.totals.requests <= last7.value.totals.requests,
            Level::Fail,
        ),
        format!(
            "today {} requests, last 7 days {}",
            today.value.totals.requests, last7.value.totals.requests
        ),
    );
    for (key, usage) in &thread_usage {
        if let Some(root) = &usage.value.current_root_latest {
            checks.timing(&format!("thread {key} latest"), &root.latest);
        }
        checks.timing(
            &format!("thread {key} average"),
            &usage.value.conversation_average,
        );
    }
    for run in &displayed {
        checks.timing(&format!("run {} latest", run.key), &run.usage.value.latest);
        checks.timing(
            &format!("run {} average", run.key),
            &run.usage.value.average,
        );
    }
    for (key, usage) in &thread_usage {
        let children: Vec<&&RunData> = displayed
            .iter()
            .filter(|r| r.thread_key == *key && r.detail.value.summary.parent_run.is_some())
            .collect();
        if children.is_empty() {
            continue;
        }
        let wall_max = children
            .iter()
            .map(|r| r.usage.value.wall_ms)
            .max()
            .unwrap_or(0);
        checks.push(
            format!("thread {key}: wall >= each child wall"),
            level_of(usage.value.wall_ms >= wall_max, Level::Warn),
            format!(
                "thread {} ms, longest child {wall_max} ms",
                usage.value.wall_ms
            ),
        );
        let cost: u64 = children
            .iter()
            .map(|r| r.usage.value.total.totals.recorded_cost_micro_usd)
            .sum();
        checks.push(
            format!("thread {key}: cost >= sum of child costs"),
            level_of(
                usage.value.total.totals.recorded_cost_micro_usd >= cost,
                Level::Warn,
            ),
            format!(
                "thread {} micro-USD, children {cost}",
                usage.value.total.totals.recorded_cost_micro_usd
            ),
        );
    }
    if let Some(key) = &plan_pick {
        let (summary, tree) = &plan_data[key];
        let ok = tree.as_ref().is_some_and(|t| {
            t.value.revision == summary.value.revision && t.value.next_cursor.is_none()
        });
        checks.push(
            format!("plan {key}: tree revision equals summary revision, one page"),
            level_of(ok, Level::Fail),
            "",
        );
    }

    print_table(&checks.0);
    print_selections(&selections);
    if let Some(bad) = checks.0.iter().find(|c| c.level == Level::Fail) {
        return Err(Fail::Implausible(format!("failed: {}", bad.check)));
    }
    if cache_pick.is_none() {
        return Err(Fail::NoCandidate(
            "no thread satisfies the conditions of the cache shot".into(),
        ));
    }
    if plan_pick.is_none() {
        return Err(Fail::NoCandidate(
            "no thread satisfies the conditions of the plan shot".into(),
        ));
    }

    // -------------------------------------------------------------- output
    let mut threads = BTreeMap::new();
    for (key, root) in root_runs {
        let usage = thread_usage.remove(&key).expect("read above");
        let mut value = usage.value;
        value.thread = synthetic_thread(&key);
        if let Some(latest) = &mut value.current_root_latest {
            latest.run = keys.run(&latest.run)?;
        }
        threads.insert(
            key,
            ThreadRecord {
                root_run: Stamped {
                    requested_at: root.requested_at,
                    received_at: root.received_at,
                    value: root.value.as_ref().map(|r| keys.run(r)).transpose()?,
                },
                usage: Stamped {
                    requested_at: usage.requested_at,
                    received_at: usage.received_at,
                    value,
                },
            },
        );
    }
    let mut runs = BTreeMap::new();
    for data in run_data {
        if data.result == "excluded" {
            continue;
        }
        let row = (!data.row.value.items.is_empty()).then(|| RequestRow {
            run: synthetic_run(&data.key),
            thread: synthetic_thread(&data.thread_key),
        });
        let mut usage = data.usage.value;
        usage.run = keys.run(&usage.run)?;
        runs.insert(
            data.key.clone(),
            RunRecord {
                thread: data.thread_key,
                view: Stamped {
                    requested_at: data.detail.requested_at,
                    received_at: data.detail.received_at,
                    value: sanitize_detail(&keys, data.detail.value)?,
                },
                usage: Stamped {
                    requested_at: data.usage.requested_at,
                    received_at: data.usage.received_at,
                    value: usage,
                },
                attribution: Attribution {
                    result: data.result,
                    request_row: Stamped {
                        requested_at: data.row.requested_at,
                        received_at: data.row.received_at,
                        value: row,
                    },
                },
            },
        );
    }
    let period = |stamped: Stamped<UsageSummary>| Stamped {
        requested_at: stamped.requested_at,
        received_at: stamped.received_at,
        value: PeriodUsage {
            range: stamped.value.range,
            from_day: stamped.value.from_day,
            to_day: stamped.value.to_day,
            totals: stamped.value.totals,
            days: stamped.value.days,
            days_omitted: stamped.value.days_omitted,
        },
    };
    let mut plans = BTreeMap::new();
    let mut titles: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (key, (summary, tree)) in plan_data {
        let Some(tree) = tree else { continue };
        let mut task_ids: BTreeMap<String, String> = tree
            .value
            .nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (node.task_id.clone(), format!("t{:03}", i + 1)))
            .collect();
        let mut plan_titles = BTreeMap::new();
        let mut nodes = Vec::new();
        for node in &tree.value.nodes {
            let task_id = task_ids[&node.task_id].clone();
            plan_titles.insert(task_id.clone(), node.title.clone());
            nodes.push(PlanNode {
                task_id,
                parent_id: node
                    .parent_id
                    .as_ref()
                    .map(|p| task_ids.get(p).cloned().unwrap_or_default()),
                position: node.position,
                depth: node.depth,
                weight: node.weight,
                status: node.status,
                child_count: node.child_count,
                progress_ppm: node.progress_ppm,
            });
        }
        let history = history
            .as_ref()
            .filter(|(of, ..)| *of == key)
            .map(|(_, to, page)| Stamped {
                requested_at: page.requested_at.clone(),
                received_at: page.received_at.clone(),
                value: sanitize_history(&page.value, *to, &mut task_ids, &mut plan_titles),
            });
        titles.insert(key.clone(), plan_titles);
        let mut summary_value = summary.value;
        summary_value.thread = synthetic_thread(&key);
        summary_value.plan_id = summary_value.plan_id.map(|_| format!("plan-{key}"));
        plans.insert(
            key,
            PlanRecord {
                summary: Stamped {
                    requested_at: summary.requested_at,
                    received_at: summary.received_at,
                    value: summary_value,
                },
                tree: Stamped {
                    requested_at: tree.requested_at,
                    received_at: tree.received_at,
                    value: PlanTree {
                        revision: tree.value.revision,
                        progress: tree.value.progress,
                        nodes,
                    },
                },
                history,
            },
        );
    }
    let measured = Measured {
        schema: SCHEMA,
        note: "Each value is an answer of the running core at the time stamped beside it. The values are not one snapshot. Ids are synthetic: thr-<key>, run-<key>.",
        tool: ToolRecord {
            example: EXAMPLE_PATH,
            commit: args.tool_commit.clone(),
        },
        core: CoreRecord {
            server_build: format!(
                "{} {} {}",
                hello.server_build.name,
                hello.server_build.version,
                hello.server_build.revision.as_deref().unwrap_or("")
            )
            .trim()
            .to_owned(),
            instance_epoch: hello.instance_epoch.get(),
            connected_at,
        },
        threads,
        runs,
        usage: PeriodRecords {
            today: period(today),
            last_7_days: period(last7),
        },
        plans,
        selections,
        plausibility: checks.0,
    };
    write_atomic(&args.out, &measured)?;
    write_atomic(&args.titles_out, &titles)?;
    if let Some(path) = &args.settings_out {
        write_atomic(path, &core.role_chains().await?)?;
    }
    Ok(())
}

fn cache_condition(
    key: &str,
    root_runs: &BTreeMap<String, Stamped<Option<RunId>>>,
    thread_usage: &BTreeMap<String, Stamped<ThreadUsage>>,
    displayed: &[&RunData],
) -> Result<(), String> {
    let usage = &thread_usage[key].value;
    let Some(latest) = &usage.current_root_latest else {
        return Err("no timing of the current root".into());
    };
    if root_runs[key].value.as_ref() != Some(&latest.run) {
        return Err("the timing is not of the current root run".into());
    }
    let t = &latest.latest;
    if !(t.input_tokens.is_some_and(|n| n > 0)
        && t.cache_read_tokens.is_some()
        && t.tokens_per_second_x10.is_some()
        && t.ttft_ms.is_some())
    {
        return Err("the latest request of the root lacks a value".into());
    }
    let average = &usage.conversation_average;
    if average.tokens_per_second_x10.is_none() || average.ttft_ms.is_none() {
        return Err("the conversation average lacks tps or ttft".into());
    }
    let has_card = displayed.iter().any(|r| {
        r.thread_key == key
            && r.detail.value.summary.phase == RunPhase::Done
            && r.detail.value.summary.parent_run.is_some()
            && r.result == "ok"
            && r.usage.value.latest.input_tokens.is_some_and(|n| n > 0)
            && r.usage.value.latest.cache_read_tokens.is_some()
            && r.usage.value.average.tokens_per_second_x10.is_some()
            && r.usage.value.average.ttft_ms.is_some()
    });
    if !has_card {
        return Err("no finished subagent with cache, tps and ttft".into());
    }
    Ok(())
}

fn plan_condition(
    summary: &Stamped<PlanSummary>,
    tree: Option<&Stamped<PlanTreePage>>,
) -> Result<(), String> {
    let Some(tree) = tree else {
        return Err("no plan".into());
    };
    if tree.value.revision != summary.value.revision {
        return Err("the tree and the summary differ in revision".into());
    }
    if tree.value.next_cursor.is_some() {
        return Err("the tree does not fit one page".into());
    }
    let states: BTreeSet<PlanTaskStatus> = tree
        .value
        .nodes
        .iter()
        .take(PLAN_VISIBLE)
        .filter_map(|n| n.status)
        .collect();
    if states.len() < 2 {
        return Err("the first nodes show fewer than two states".into());
    }
    Ok(())
}

fn print_table(checks: &[Check]) {
    println!("plausibility:");
    for check in checks {
        println!("  {:?}\t{}\t{}", check.level, check.check, check.detail);
    }
}

fn print_selections(selections: &Selections) {
    println!("selections:");
    for c in &selections.candidates {
        println!(
            "  {}\t{}\taccepted={}\t{}",
            c.kind, c.thread, c.accepted, c.reason
        );
    }
    for e in &selections.excluded_runs {
        println!("  excluded run {}: {}", e.run, e.reason);
    }
}

/// Writes next to the target and renames, so a failed run leaves no half file.
fn write_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), Fail> {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| Fail::Args(format!("cannot write next to {}: {e}", path.display())))?;
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| Fail::Args(format!("cannot serialize: {e}")))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|e| Fail::Args(format!("cannot write {}: {e}", path.display())))?;
    file.persist(path)
        .map_err(|e| Fail::Args(format!("cannot place {}: {e}", path.display())))?;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match parse_args(&args) {
        Ok(args) => run(args).await,
        Err(fail) => Err(fail),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(fail) => {
            eprintln!("readme_measurements: {}", fail.text());
            ExitCode::from(fail.code())
        }
    }
}
