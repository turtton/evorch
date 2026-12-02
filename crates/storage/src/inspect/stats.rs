//! `evorch inspect stats`: counts and provider metrics aggregated across runs, one axis
//! per call, without exposing any stored text but the grouping keys.
//!
//! * `requests` reads the retained rows of `usage_requests` (the per-request ledger; its
//!   daily rollups cannot yield quantiles, so they are not part of the statistics).
//! * `events` counts rows by `(kind, subkind)` from the stored columns.
//! * `tools` counts `Tool/ToolStarted` rows by role, root or child, and tool name.
//!
//! Every statement that reads `events` is pinned to `idx_events_wall_clock`
//! (`INDEXED BY`) so the cost follows the rows of the window and not the history of a
//! kind: the planner has no statistics (nothing here or in production runs `ANALYZE`) and
//! would otherwise prefer the `(kind, subkind, id)` index for `ToolStarted`.
//!
//! A payload is read only for the rows a column cannot settle:
//!
//! * `ToolStarted` rows, for the tool name. They are zstd BLOBs or tokenized when large, so
//!   the payload goes through [`codec::decode`] and only the tool name is looked at (and
//!   resolved through the body store if it is itself a token; the input is never read);
//! * rows not backfilled (`subkind IS NULL`) and rows with an empty subkind that is not a
//!   diagnostic (the backfill's mark for a payload that no longer decodes), whose kind,
//!   subkind and run come from the payload;
//! * thread-scoped rows (`PullRequest`, `ConversationPlan`, `ThreadGoalUpdated`) when a
//!   thread tombstone exists, because only the payload names their thread.
//!
//! The three classes of rows are disjoint, so an event is counted at most once. Rows
//! hidden by a deleted run or thread, and the retired `ThreadTodoUpdated` rows, are
//! never counted, exactly as in `inspect events` ([`super::hidden`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use event_bus::{EventKind, ToolEvent};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ToSql};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::StorageError;
use crate::thread_retention::TombstoneSet;

/// The axis one `inspect stats` call reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsAxis {
    Tools,
    Requests,
    Events,
}

impl StatsAxis {
    /// The axis named `name` on the command line.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "tools" => Some(Self::Tools),
            "requests" => Some(Self::Requests),
            "events" => Some(Self::Events),
            _ => None,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Requests => "requests",
            Self::Events => "events",
        }
    }
}

/// The window `[since_ns, until_ns)` (Unix nanoseconds: `events.wall_clock_ns` and
/// `usage_requests.at_ns`) and the optional filters.
///
/// A filter on a dimension a row does not have never matches that row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsFilters {
    pub since_ns: i64,
    pub until_ns: i64,
    /// Project ID, matched exactly.
    pub project: Option<String>,
    /// Role, compared lower-cased.
    pub role: Option<String>,
    /// Requests: the model of the attempt. Tools and events: runs with at least one
    /// attempt of the model in the window.
    pub model: Option<String>,
}

impl StatsFilters {
    fn has_run_filters(&self) -> bool {
        self.project.is_some() || self.role.is_some() || self.model.is_some()
    }
}

/// The quantile `p` of the sorted millisecond `values`, interpolated
/// linearly between the neighbours of the position `(n - 1) * p`.
#[allow(clippy::cast_precision_loss)] // Millisecond counts are far below 2^53.
fn quantile(sorted: &[u64], p: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    let position = last as f64 * p;
    let low = position.floor();
    let below = sorted[low as usize] as f64;
    let above = sorted[(position.ceil() as usize).min(last)] as f64;
    Some(below + (above - below) * (position - low))
}

impl crate::Database {
    /// The statistics of `axis` over the window and filters, as a JSON document with the
    /// resolved `window` and `filters`, the `rows` in a fixed order, and `notes`.
    ///
    /// Read in one snapshot. Never writes.
    ///
    /// # Errors
    /// Fails for an empty or reversed window, SQLite errors, and a stored value that is
    /// needed and cannot be read (a corrupt payload, an unresolvable body reference).
    /// The error names the event ID, never any stored text.
    pub fn inspect_stats(
        &self,
        axis: StatsAxis,
        filters: &StatsFilters,
    ) -> Result<Value, StorageError> {
        if filters.since_ns < 0 || filters.since_ns >= filters.until_ns {
            return Err(StorageError::OutOfRange(
                "stats window must satisfy 0 <= since < until",
            ));
        }
        let filters = StatsFilters {
            role: filters.role.as_ref().map(|role| role.to_ascii_lowercase()),
            ..filters.clone()
        };
        let (rows, notes) = self.read_snapshot(|db| {
            Ok(match axis {
                StatsAxis::Tools => tools(&db.conn, &filters)?,
                StatsAxis::Requests => requests(&db.conn, &filters)?,
                StatsAxis::Events => events(&db.conn, &filters)?,
            })
        })?;
        let mut notes = notes;
        if filters.model.is_some() && axis != StatsAxis::Requests {
            notes.push(
                "--model keeps the events of runs that made at least one attempt of the model \
                 in the window; it does not say that the model made an individual call"
                    .to_owned(),
            );
        }
        Ok(json!({
            "axis": axis.name(),
            "window": { "since_ns": filters.since_ns, "until_ns": filters.until_ns },
            "filters": {
                "project": filters.project,
                "role": filters.role,
                "model": filters.model,
            },
            "rows": rows,
            "notes": notes,
        }))
    }
}

// ------------------------------------------------------------------ SQL fragments

/// Conditions that hold the run named by `run` (an SQL expression) against the filters.
/// Every one is false for a run that is unknown (`NULL`).
fn run_filters(run: &str, filters: &StatsFilters) -> String {
    let mut sql = String::new();
    if filters.role.is_some() {
        let _ = write!(
            sql,
            " AND EXISTS (SELECT 1 FROM run_contexts AS rc \
             WHERE rc.run_id = {run} AND lower(rc.role) = :role)"
        );
    }
    if filters.project.is_some() {
        // The thread's project wins; the usage ledger's own binding fills in only where
        // the thread row has none.
        let _ = write!(
            sql,
            " AND COALESCE(\
             (SELECT t.project_id FROM thread_runs AS tr \
              JOIN threads AS t ON t.thread_id = tr.thread_id WHERE tr.run_id = {run}), \
             (SELECT urt.project_id FROM usage_run_threads AS urt WHERE urt.run_id = {run})\
             ) = :project"
        );
    }
    if filters.model.is_some() {
        let _ = write!(
            sql,
            " AND EXISTS (SELECT 1 FROM usage_requests AS ur WHERE ur.run_id = {run} \
             AND ur.model = :model AND ur.at_ns >= :since AND ur.at_ns < :until)"
        );
    }
    sql
}

/// `FROM events` over the window, through the time index.
const EVENTS_IN_WINDOW: &str = "FROM events AS e INDEXED BY idx_events_wall_clock \
     WHERE e.wall_clock_ns >= :since AND e.wall_clock_ns < :until";

/// Rows of a deleted run (by column). The retired `ThreadTodoUpdated` rows are left out
/// by [`NOT_RETIRED`].
const NOT_RUN_TOMBSTONED: &str =
    " AND (e.run_id IS NULL OR e.run_id NOT IN (SELECT run_id FROM run_tombstones))";
const NOT_RETIRED: &str = " AND NOT (e.kind = 'Orchestrator' AND e.subkind = 'ThreadTodoUpdated')";
/// Rows whose `kind` and `subkind` columns are trustworthy: backfilled, and not the mark
/// the backfill gives a payload that no longer decodes.
const CONVERTED: &str = " AND e.subkind IS NOT NULL AND (e.subkind <> '' OR e.kind = 'Diagnostic')";
/// Rows only the payload can attribute to a thread.
const THREAD_SCOPED: &str = "(e.kind IN ('PullRequest', 'ConversationPlan') \
     OR (e.kind = 'Orchestrator' AND e.subkind = 'ThreadGoalUpdated'))";

/// Converted rows grouped by `(kind, subkind)`, without a payload. `scoped_out` leaves
/// the thread-scoped rows to [`events_thread_scoped_sql`].
pub(super) fn events_grouped_sql(filters: &StatsFilters, scoped_out: bool) -> String {
    let mut sql = format!("SELECT e.kind, e.subkind, COUNT(*) {EVENTS_IN_WINDOW}");
    sql.push_str(CONVERTED);
    sql.push_str(NOT_RUN_TOMBSTONED);
    sql.push_str(NOT_RETIRED);
    if scoped_out {
        let _ = write!(sql, " AND NOT {THREAD_SCOPED}");
    }
    sql.push_str(&run_filters("e.run_id", filters));
    sql.push_str(" GROUP BY e.kind, e.subkind");
    sql
}

/// The thread-scoped converted rows, with the payload their thread is found in.
pub(super) fn events_thread_scoped_sql(filters: &StatsFilters) -> String {
    let mut sql = format!(
        "SELECT e.id, e.kind, e.subkind, e.run_id, e.payload, e.body_format {EVENTS_IN_WINDOW}"
    );
    sql.push_str(CONVERTED);
    sql.push_str(NOT_RUN_TOMBSTONED);
    sql.push_str(NOT_RETIRED);
    let _ = write!(sql, " AND {THREAD_SCOPED}");
    sql.push_str(&run_filters("e.run_id", filters));
    sql
}

/// Rows of unknown kind and subkind: not backfilled, or marked undecodable.
pub(super) fn events_unconverted_sql() -> String {
    format!(
        "SELECT e.id, e.kind, e.run_id, e.payload, e.body_format {EVENTS_IN_WINDOW} \
         AND (e.subkind IS NULL OR (e.subkind = '' AND e.kind <> 'Diagnostic'))\
         {NOT_RUN_TOMBSTONED}"
    )
}

/// The `ToolStarted` rows of the window, with the run's role and root/child state read
/// from its context.
pub(super) fn tool_started_sql(filters: &StatsFilters) -> String {
    let mut sql = format!(
        "SELECT e.id, e.run_id, e.payload, e.body_format, \
         (SELECT rc.role FROM run_contexts AS rc WHERE rc.run_id = e.run_id), \
         (SELECT rc.parent_run_id IS NULL FROM run_contexts AS rc WHERE rc.run_id = e.run_id) \
         {EVENTS_IN_WINDOW}"
    );
    sql.push_str(" AND e.kind = 'Tool' AND e.subkind = 'ToolStarted'");
    sql.push_str(NOT_RUN_TOMBSTONED);
    sql.push_str(&run_filters("e.run_id", filters));
    sql
}

/// The named parameters `sql` uses.
fn bound<'a>(sql: &str, filters: &'a StatsFilters) -> Vec<(&'static str, &'a dyn ToSql)> {
    let mut params: Vec<(&'static str, &'a dyn ToSql)> = Vec::new();
    if sql.contains(":since") {
        params.push((":since", &filters.since_ns));
    }
    if sql.contains(":until") {
        params.push((":until", &filters.until_ns));
    }
    if let Some(role) = &filters.role
        && sql.contains(":role")
    {
        params.push((":role", role));
    }
    if let Some(project) = &filters.project
        && sql.contains(":project")
    {
        params.push((":project", project));
    }
    if let Some(model) = &filters.model
        && sql.contains(":model")
    {
        params.push((":model", model));
    }
    params
}

/// Whether the run satisfies the filters; an unknown run satisfies none that is given.
fn run_matches(
    conn: &Connection,
    filters: &StatsFilters,
    run: Option<&str>,
) -> Result<bool, StorageError> {
    if !filters.has_run_filters() {
        return Ok(true);
    }
    let Some(run) = run else { return Ok(false) };
    let sql = format!("SELECT 1 WHERE 1 = 1{}", run_filters(":run", filters));
    let mut statement = conn.prepare_cached(&sql)?;
    let mut params = bound(&sql, filters);
    params.push((":run", &run));
    Ok(statement.exists(&params[..])?)
}

// ------------------------------------------------------------------ stored payloads

/// An error that names the event and what failed, never the stored text.
fn unreadable(id: i64, what: &str) -> StorageError {
    StorageError::Serialization(format!("event {id}: {what}"))
}

/// The payload of an event row as JSON, with its body references resolved.
fn payload_json(
    conn: &Connection,
    id: i64,
    payload: ValueRef<'_>,
    body_format: i64,
) -> Result<Value, StorageError> {
    let text = crate::codec::decode(payload)
        .map_err(|_| unreadable(id, "the stored payload cannot be decoded"))?;
    let mut value: Value = serde_json::from_str(&text)
        .map_err(|_| unreadable(id, "the stored payload is not valid JSON"))?;
    if body_format == 1 {
        crate::body_store::resolve_container(conn, &format!("event {id}"), &mut value)
            .map_err(|_| unreadable(id, "a body the payload refers to cannot be resolved"))?;
    }
    Ok(value)
}

/// What the payload of a row with unknown columns says it is.
struct Restored {
    kind: String,
    subkind: String,
    run: Option<String>,
    /// The tool name of a `ToolStarted` event.
    started_tool: Option<String>,
}

/// Restores a row of unknown kind/subkind from its payload; `None` when the row is hidden.
///
/// A payload that is valid JSON but no longer an event keeps the `kind` column and an
/// empty subkind, and no run: the row is counted, not dropped.
fn restore(
    conn: &Connection,
    tombstones: &TombstoneSet,
    id: i64,
    kind_column: String,
    run_column: Option<String>,
    payload: ValueRef<'_>,
    body_format: i64,
) -> Result<Option<Restored>, StorageError> {
    let value = payload_json(conn, id, payload, body_format)?;
    if super::hidden(tombstones, &value, run_column.clone()) {
        return Ok(None);
    }
    Ok(Some(match serde_json::from_value::<EventKind>(value) {
        Ok(kind) => Restored {
            kind: crate::repo::event::kind_name(&kind).to_owned(),
            subkind: kind.subkind_name().to_owned(),
            run: run_column.or_else(|| kind.primary_run_id().map(str::to_owned)),
            started_tool: match &kind {
                EventKind::Tool(ToolEvent::ToolStarted { tool_name, .. }) => {
                    Some(tool_name.clone())
                }
                _ => None,
            },
        },
        Err(_) => Restored {
            kind: kind_column,
            subkind: String::new(),
            run: run_column,
            started_tool: None,
        },
    }))
}

// ------------------------------------------------------------------ events

fn events(
    conn: &Connection,
    filters: &StatsFilters,
) -> Result<(Vec<Value>, Vec<String>), StorageError> {
    let tombstones = TombstoneSet::load(conn)?;
    let thread_scoped_needs_payload = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM thread_tombstones)",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let mut counts = BTreeMap::<(String, String), u64>::new();

    let sql = events_grouped_sql(filters, thread_scoped_needs_payload);
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(&bound(&sql, filters)[..])?;
    while let Some(row) = rows.next()? {
        let count: i64 = row.get(2)?;
        let count = u64::try_from(count).map_err(|_| StorageError::OutOfRange("event count"))?;
        *counts.entry((row.get(0)?, row.get(1)?)).or_default() += count;
    }

    if thread_scoped_needs_payload {
        let sql = events_thread_scoped_sql(filters);
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(&bound(&sql, filters)[..])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let run: Option<String> = row.get(3)?;
            let value = payload_json(conn, id, row.get_ref(4)?, row.get(5)?)?;
            if super::hidden(&tombstones, &value, run) {
                continue;
            }
            *counts.entry((row.get(1)?, row.get(2)?)).or_default() += 1;
        }
    }

    for_each_unconverted(conn, filters, &tombstones, |restored| {
        *counts
            .entry((restored.kind.clone(), restored.subkind.clone()))
            .or_default() += 1;
    })?;

    let mut grouped: Vec<_> = counts.into_iter().collect();
    // Most frequent first; equal counts by key.
    grouped.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total: u64 = grouped.iter().map(|(_, count)| count).sum();
    let mut rows: Vec<Value> = grouped
        .into_iter()
        .map(|((kind, subkind), count)| json!({ "kind": kind, "subkind": subkind, "count": count }))
        .collect();
    rows.push(json!({ "kind": "(total)", "subkind": "", "count": total }));
    Ok((
        rows,
        vec![
            "an empty subkind is normal for Diagnostic; for any other kind it marks a stored \
             payload that no longer decodes"
                .to_owned(),
        ],
    ))
}

/// Visits every row of unknown kind/subkind that is visible and passes the run filters,
/// once, restored from its payload.
fn for_each_unconverted(
    conn: &Connection,
    filters: &StatsFilters,
    tombstones: &TombstoneSet,
    mut visit: impl FnMut(Restored),
) -> Result<(), StorageError> {
    let sql = events_unconverted_sql();
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(&bound(&sql, filters)[..])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let Some(restored) = restore(
            conn,
            tombstones,
            id,
            row.get(1)?,
            row.get(2)?,
            row.get_ref(3)?,
            row.get(4)?,
        )?
        else {
            continue;
        };
        if run_matches(conn, filters, restored.run.as_deref())? {
            visit(restored);
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ tools

/// The part of a stored `ToolStarted` payload the tool name is in. Everything else,
/// the input above all, is skipped while parsing.
#[derive(Deserialize)]
struct StartedDocument {
    payload: StartedKind,
}

#[derive(Deserialize)]
struct StartedKind {
    payload: StartedBody,
}

#[derive(Deserialize)]
struct StartedBody {
    tool_name: String,
}

fn started_tool_name(
    conn: &Connection,
    id: i64,
    payload: ValueRef<'_>,
    body_format: i64,
) -> Result<String, StorageError> {
    let text = crate::codec::decode(payload)
        .map_err(|_| unreadable(id, "the stored payload cannot be decoded"))?;
    let document: StartedDocument = serde_json::from_str(&text)
        .map_err(|_| unreadable(id, "the stored payload is not a tool start"))?;
    let name = document.payload.payload.tool_name;
    if body_format == 1 && crate::body_ref::is_token_position(&name) {
        // Only the name is resolved; the input stays a token.
        let mut value = Value::String(name);
        crate::body_store::resolve_container(conn, &format!("event {id}"), &mut value)
            .map_err(|_| unreadable(id, "the tool name cannot be resolved"))?;
        return match value {
            Value::String(name) => Ok(name),
            _ => Err(unreadable(id, "the tool name is not text")),
        };
    }
    Ok(name)
}

#[derive(Default)]
struct ToolGroup {
    calls: u64,
    runs: BTreeSet<String>,
}

fn tools(
    conn: &Connection,
    filters: &StatsFilters,
) -> Result<(Vec<Value>, Vec<String>), StorageError> {
    let tombstones = TombstoneSet::load(conn)?;
    let mut groups = BTreeMap::<(String, &'static str, String), ToolGroup>::new();
    let mut all_runs = BTreeSet::<String>::new();
    let mut count =
        |role: Option<String>, root: Option<bool>, tool: String, run: Option<String>| {
            let scope = match root {
                Some(true) => "root",
                Some(false) => "child",
                None => "unknown",
            };
            let role = role.map_or_else(|| "unknown".to_owned(), |role| role.to_ascii_lowercase());
            let group = groups.entry((role, scope, tool)).or_default();
            group.calls += 1;
            if let Some(run) = run {
                all_runs.insert(run.clone());
                group.runs.insert(run);
            }
        };

    let sql = tool_started_sql(filters);
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(&bound(&sql, filters)[..])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let tool = started_tool_name(conn, id, row.get_ref(2)?, row.get(3)?)?;
        count(row.get(4)?, row.get(5)?, tool, row.get(1)?);
    }
    drop(rows);

    // Rows the columns do not identify: counted when their payload is a tool start.
    let mut restored_calls = Vec::new();
    for_each_unconverted(conn, filters, &tombstones, |restored| {
        if let Some(tool) = restored.started_tool {
            restored_calls.push((tool, restored.run));
        }
    })?;
    for (tool, run) in restored_calls {
        let context = match &run {
            Some(run) => conn
                .query_row(
                    "SELECT role, parent_run_id IS NULL FROM run_contexts WHERE run_id = ?1",
                    [run],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(other),
                })?,
            None => None,
        };
        let (role, root) = match context {
            Some((role, root)) => (Some(role), Some(root)),
            None => (None, None),
        };
        count(role, root, tool, run);
    }

    let calls: u64 = groups.values().map(|group| group.calls).sum();
    let mut grouped: Vec<_> = groups.into_iter().collect();
    grouped.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then_with(|| a.0.cmp(&b.0)));
    let mut rows: Vec<Value> = grouped
        .into_iter()
        .map(|((role, scope, tool), group)| {
            json!({
                "role": role,
                "scope": scope,
                "tool": tool,
                "calls": group.calls,
                "runs": group.runs.len(),
            })
        })
        .collect();
    rows.push(json!({
        "role": "(total)", "scope": "", "tool": "", "calls": calls, "runs": all_runs.len(),
    }));
    Ok((
        rows,
        vec![
            "calls are ToolStarted events; completions, approvals and call deltas are not counted"
                .to_owned(),
            "runs counts distinct runs; a call whose run is not recorded counts as a call only"
                .to_owned(),
            "scope is root when the run's context has no parent, child when it has one, \
             unknown when no context is stored"
                .to_owned(),
        ],
    ))
}

// ------------------------------------------------------------------ requests

#[derive(Default)]
struct RequestGroup {
    attempts: u64,
    failed: u64,
    ttft_ms: Vec<u64>,
    duration_ms: Vec<u64>,
    /// Successful attempts that reported usage.
    reported: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    reasoning_rows: u64,
    reasoning: u64,
    /// Reported successes with a first token strictly before the end.
    speed_rows: u64,
    speed_output: u64,
    speed_ms: u64,
}

fn to_u64(value: i64, what: &'static str) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| StorageError::OutOfRange(what))
}

fn summary(values: &mut [u64]) -> Value {
    values.sort_unstable();
    json!({
        "count": values.len(),
        "p50": quantile(values, 0.5),
        "p90": quantile(values, 0.9),
    })
}

fn total(count: u64, sum: u64) -> Value {
    json!({ "count": count, "sum": (count > 0).then_some(sum) })
}

#[allow(clippy::cast_precision_loss)] // Token and millisecond sums are far below 2^53.
fn requests(
    conn: &Connection,
    filters: &StatsFilters,
) -> Result<(Vec<Value>, Vec<String>), StorageError> {
    let mut sql = String::from(
        "SELECT u.provider, u.model, u.status, u.usage_reported, u.input_tokens, \
         u.output_tokens, u.cache_read_tokens, u.reasoning_tokens, u.ttft_ms, u.duration_ms \
         FROM usage_requests AS u WHERE u.at_ns >= :since AND u.at_ns < :until",
    );
    if filters.model.is_some() {
        sql.push_str(" AND u.model = :model");
    }
    if filters.role.is_some() {
        sql.push_str(" AND lower(u.role) = :role");
    }
    sql.push_str(&run_filters(
        "u.run_id",
        &StatsFilters {
            role: None,
            model: None,
            ..filters.clone()
        },
    ));
    let mut groups = BTreeMap::<(String, String), RequestGroup>::new();
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(&bound(&sql, filters)[..])?;
    while let Some(row) = rows.next()? {
        let group = groups.entry((row.get(0)?, row.get(1)?)).or_default();
        let ok = row.get::<_, String>(2)? == "ok";
        let reported = row.get::<_, i64>(3)? != 0;
        let output = to_u64(row.get(5)?, "output tokens")?;
        let ttft: Option<i64> = row.get(8)?;
        let duration = to_u64(row.get(9)?, "request duration")?;
        group.attempts += 1;
        group.failed += u64::from(!ok);
        group.duration_ms.push(duration);
        let ttft = ttft
            .map(|ms| to_u64(ms, "time to first token"))
            .transpose()?;
        if let Some(ttft) = ttft {
            group.ttft_ms.push(ttft);
        }
        if ok && reported {
            group.reported += 1;
            group.input = group
                .input
                .saturating_add(to_u64(row.get(4)?, "input tokens")?);
            group.output = group.output.saturating_add(output);
            group.cache_read = group
                .cache_read
                .saturating_add(to_u64(row.get(6)?, "cache read tokens")?);
            if let Some(reasoning) = row.get::<_, Option<i64>>(7)? {
                group.reasoning_rows += 1;
                group.reasoning = group
                    .reasoning
                    .saturating_add(to_u64(reasoning, "reasoning tokens")?);
            }
            if let Some(ttft) = ttft
                && duration > ttft
            {
                group.speed_rows += 1;
                group.speed_output = group.speed_output.saturating_add(output);
                group.speed_ms = group.speed_ms.saturating_add(duration - ttft);
            }
        }
    }
    let rows = groups
        .into_iter()
        .map(|((provider, model), mut group)| {
            json!({
                "provider": provider,
                "model": model,
                "attempts": group.attempts,
                "failed": group.failed,
                "failure_rate": group.failed as f64 / group.attempts as f64,
                "ttft_ms": summary(&mut group.ttft_ms),
                "duration_ms": summary(&mut group.duration_ms),
                "input_tokens": total(group.reported, group.input),
                "output_tokens": total(group.reported, group.output),
                "cache_read_tokens": total(group.reported, group.cache_read),
                "reasoning_tokens": total(group.reasoning_rows, group.reasoning),
                "output_tokens_per_second": {
                    "count": group.speed_rows,
                    "value": (group.speed_rows > 0)
                        .then(|| 1000.0 * group.speed_output as f64 / group.speed_ms as f64),
                },
                // The ledger does not keep the context size a provider was sent, and it is
                // not estimated from the input tokens.
                "context_tokens": null,
            })
        })
        .collect();
    Ok((
        rows,
        vec![
            "statistics of the retained per-request rows only; the daily rollups of older \
             requests cannot yield quantiles and are not included"
                .to_owned(),
            "token sums count successful attempts that reported usage; reasoning tokens also \
             need a reported breakdown"
                .to_owned(),
            "output_tokens_per_second = 1000 * sum(output tokens) / sum(duration - ttft) over \
             reported successes with duration > ttft"
                .to_owned(),
        ],
    ))
}

#[cfg(test)]
mod tests;
