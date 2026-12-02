use std::time::{Duration, UNIX_EPOCH};

use event_bus::{
    DiagnosticEvent, DiagnosticSeverity, Event, EventKind, EventMeta, PullRequestChangedField,
    PullRequestEvent, PullRequestRef, ToolEvent,
};
use rusqlite::params;
use serde_json::{Value, json};

use super::*;
use crate::repo::event::{EventAccounting, append_event};
use crate::{Database, HardLimits};

fn event_at(kind: impl Into<EventKind>, nanos: u64) -> Event {
    Event {
        meta: EventMeta {
            schema_version: event_bus::SCHEMA_VERSION,
            monotonic: Duration::from_nanos(nanos),
            wall_clock: UNIX_EPOCH + Duration::from_nanos(nanos),
        },
        kind: kind.into(),
    }
}

fn started(tool: &str, run: Option<&str>, call: &str) -> ToolEvent {
    ToolEvent::ToolStarted {
        tool_name: tool.into(),
        call_id: call.into(),
        input: Some(json!({ "secret-looking-input": "BODY-MARKER" })),
        run_id: run.map(Into::into),
        parent_call_id: None,
    }
}

struct Fixture {
    db: Database,
    accounting: EventAccounting,
}

impl Fixture {
    fn new() -> Self {
        Self {
            db: Database::open_in_memory().unwrap(),
            accounting: EventAccounting::default(),
        }
    }

    fn append(&mut self, kind: impl Into<EventKind>, at: u64) -> i64 {
        append_event(
            &self.db.conn,
            None,
            &event_at(kind, at),
            &HardLimits::default(),
            &mut self.accounting,
        )
        .unwrap()
        .id
    }

    fn tool(&mut self, tool: &str, run: Option<&str>, at: u64) -> i64 {
        self.append(started(tool, run, &format!("call-{at}")), at)
    }

    fn sql(&self, sql: &str) {
        self.db.conn.execute_batch(sql).unwrap();
    }

    fn context(&self, run: &str, role: &str, parent: Option<&str>) {
        self.db
            .conn
            .execute(
                "INSERT INTO run_contexts(run_id, role, name, parent_run_id, config_json, \
                 checkpoints_json, terminal_phase, restorable, updated_at_ns, host_inputs_json, \
                 messages_len, checkpoints_len, config_len) \
                 VALUES (?1, ?2, 'n', ?3, '{}', '[]', 'Done', 0, 0, '[]', 2, 2, 2)",
                params![run, role, parent],
            )
            .unwrap();
    }

    fn thread(&self, run: &str, thread: &str, project: Option<&str>) {
        self.sql(&format!(
            "INSERT OR IGNORE INTO threads(thread_id, project_id, created_at_ns, updated_at_ns, source) \
             VALUES ('{thread}', {}, 0, 0, 'runtime');
             INSERT INTO thread_runs(run_id, thread_id, root_run_id, depth) \
             VALUES ('{run}', '{thread}', '{run}', 0);",
            project.map_or("NULL".to_owned(), |project| format!("'{project}'")),
        ));
    }

    #[allow(clippy::too_many_arguments)]
    fn request(
        &self,
        id: &str,
        at: i64,
        model: &str,
        run: Option<&str>,
        role: Option<&str>,
        status: &str,
        reported: bool,
        tokens: [i64; 4],
        ttft: Option<i64>,
        duration: i64,
    ) {
        let [input, output, cache_read, reasoning] = tokens;
        self.db
            .conn
            .execute(
                "INSERT INTO usage_requests(request_id, at_ns, provider, model, run_id, role, \
                 status, usage_reported, input_tokens, output_tokens, cache_read_tokens, \
                 reasoning_tokens, ttft_ms, duration_ms) \
                 VALUES (?1, ?2, 'p', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, \
                 CASE WHEN ?11 < 0 THEN NULL ELSE ?11 END, ?12, ?13)",
                params![
                    id, at, model, run, role, status, reported, input, output, cache_read,
                    reasoning, ttft, duration
                ],
            )
            .unwrap();
    }

    fn stats(&self, axis: StatsAxis, filters: &StatsFilters) -> Value {
        self.db.inspect_stats(axis, filters).unwrap()
    }
}

fn window(since_ns: i64, until_ns: i64) -> StatsFilters {
    StatsFilters {
        since_ns,
        until_ns,
        project: None,
        role: None,
        model: None,
    }
}

fn approx(value: &Value, expected: f64) {
    let value = value.as_f64().unwrap();
    assert!((value - expected).abs() < 1e-9, "{value} != {expected}");
}

fn row<'a>(stats: &'a Value, key: &str, value: &str) -> &'a Value {
    stats["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row[key] == value)
        .unwrap_or_else(|| panic!("no row with {key} = {value}: {stats}"))
}

fn tool_calls(stats: &Value) -> Vec<(String, String, String, u64, u64)> {
    stats["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["role"] != "(total)")
        .map(|row| {
            (
                row["role"].as_str().unwrap().to_owned(),
                row["scope"].as_str().unwrap().to_owned(),
                row["tool"].as_str().unwrap().to_owned(),
                row["calls"].as_u64().unwrap(),
                row["runs"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn total_calls(stats: &Value) -> (u64, u64) {
    let total = stats["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "(total)")
        .unwrap();
    (
        total["calls"].as_u64().unwrap(),
        total["runs"].as_u64().unwrap(),
    )
}

fn event_counts(stats: &Value) -> Vec<(String, String, u64)> {
    stats["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["kind"] != "(total)")
        .map(|row| {
            (
                row["kind"].as_str().unwrap().to_owned(),
                row["subkind"].as_str().unwrap().to_owned(),
                row["count"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn count_of(stats: &Value, kind: &str, subkind: &str) -> u64 {
    event_counts(stats)
        .into_iter()
        .find(|(k, s, _)| k == kind && s == subkind)
        .map_or(0, |(_, _, count)| count)
}

#[test]
fn request_metrics_match_a_hand_calculation() {
    // Given: five attempts of one model that cover a failure, an unreported success, an
    // observed zero reasoning count, a missing first token and no generation time.
    let f = Fixture::new();
    //          id   at   model run   role  status   reported [in, out, cache, reasoning] ttft duration
    f.request(
        "a",
        1000,
        "m1",
        None,
        None,
        "ok",
        true,
        [100, 50, 10, 5],
        Some(100),
        600,
    );
    f.request(
        "b",
        1100,
        "m1",
        None,
        None,
        "ok",
        true,
        [200, 150, 20, -1],
        None,
        1000,
    );
    f.request(
        "c",
        1200,
        "m1",
        None,
        None,
        "failed",
        true,
        [0, 0, 0, -1],
        Some(300),
        400,
    );
    f.request(
        "d",
        1300,
        "m1",
        None,
        None,
        "ok",
        false,
        [0, 0, 0, -1],
        Some(50),
        50,
    );
    f.request(
        "e",
        1400,
        "m1",
        None,
        None,
        "ok",
        true,
        [10, 0, 0, 0],
        Some(200),
        200,
    );
    f.request(
        "g",
        1500,
        "m2",
        None,
        None,
        "ok",
        true,
        [7, 3, 0, -1],
        None,
        300,
    );

    // When: the window holds all of them.
    let stats = f.stats(StatsAxis::Requests, &window(1000, 2000));

    // Then: the numbers are the ones worked out by hand.
    let m1 = row(&stats, "model", "m1");
    assert_eq!(m1["attempts"], 5);
    assert_eq!(m1["failed"], 1);
    approx(&m1["failure_rate"], 0.2);
    // First tokens of a, c, d, e: 50, 100, 200, 300 sorted; (4 - 1) * 0.5 = 1.5 and 2.7.
    assert_eq!(m1["ttft_ms"]["count"], 4);
    approx(&m1["ttft_ms"]["p50"], 150.0);
    approx(&m1["ttft_ms"]["p90"], 270.0);
    // Durations 50, 200, 400, 600, 1000 sorted; positions 2 and 3.6.
    assert_eq!(m1["duration_ms"]["count"], 5);
    approx(&m1["duration_ms"]["p50"], 400.0);
    approx(&m1["duration_ms"]["p90"], 840.0);
    // Reported successes are a, b, e.
    assert_eq!(m1["input_tokens"], json!({ "count": 3, "sum": 310 }));
    assert_eq!(m1["output_tokens"], json!({ "count": 3, "sum": 200 }));
    assert_eq!(m1["cache_read_tokens"], json!({ "count": 3, "sum": 30 }));
    // Only a and e reported a reasoning count; e's zero is a measurement.
    assert_eq!(m1["reasoning_tokens"], json!({ "count": 2, "sum": 5 }));
    // Only a has a first token strictly before its end among the reported successes.
    assert_eq!(m1["output_tokens_per_second"]["count"], 1);
    approx(&m1["output_tokens_per_second"]["value"], 100.0);
    assert_eq!(m1["context_tokens"], Value::Null);

    // And: a model with nothing observed reports null, and a single value is its own quantile.
    let m2 = row(&stats, "model", "m2");
    assert_eq!(
        m2["ttft_ms"],
        json!({ "count": 0, "p50": null, "p90": null })
    );
    assert_eq!(
        m2["duration_ms"],
        json!({ "count": 1, "p50": 300.0, "p90": 300.0 })
    );
    assert_eq!(m2["reasoning_tokens"], json!({ "count": 0, "sum": null }));
    assert_eq!(
        m2["output_tokens_per_second"],
        json!({ "count": 0, "value": null })
    );
    assert_eq!(m2["input_tokens"], json!({ "count": 1, "sum": 7 }));
}

#[test]
fn request_filters_and_window_bounds() {
    // Given: attempts on both sides of each edge of [1000, 2000), under two projects and
    // roles spelled with different cases.
    let f = Fixture::new();
    f.context("r1", "worker", None);
    f.thread("r1", "t1", Some("pA"));
    f.sql("INSERT INTO usage_run_threads(run_id, thread_id, project_id) VALUES ('r1', 'tx', 'pZ'), ('r3', 'ty', 'pB');");
    let ok = |id: &str, at: i64, model: &str, run: Option<&str>, role: Option<&str>| {
        f.request(
            id,
            at,
            model,
            run,
            role,
            "ok",
            true,
            [1, 1, 0, -1],
            Some(1),
            10,
        );
    };
    ok("before", 999, "m1", Some("r1"), Some("Worker"));
    ok("since", 1000, "m1", Some("r1"), Some("Worker"));
    ok("inside", 1999, "m1", Some("r1"), Some("worker"));
    ok("until", 2000, "m1", Some("r1"), Some("worker"));
    ok("other-model", 1500, "m2", Some("r3"), Some("reviewer"));
    ok("unattributed", 1500, "m1", None, None);

    let attempts = |filters: &StatsFilters| -> Vec<(String, u64)> {
        f.stats(StatsAxis::Requests, filters)["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["model"].as_str().unwrap().into(),
                    row["attempts"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let base = window(1000, 2000);
    // The edges: since is in, until is out.
    assert_eq!(attempts(&base), [("m1".into(), 3), ("m2".into(), 1)]);
    let only = |role: Option<&str>, project: Option<&str>, model: Option<&str>| StatsFilters {
        role: role.map(Into::into),
        project: project.map(Into::into),
        model: model.map(Into::into),
        ..base.clone()
    };
    // The role of the row, compared without case; a row without one never matches.
    assert_eq!(
        attempts(&only(Some("WORKER"), None, None)),
        [("m1".into(), 2)]
    );
    assert_eq!(
        attempts(&only(Some("reviewer"), None, None)),
        [("m2".into(), 1)]
    );
    assert_eq!(attempts(&only(None, None, Some("m2"))), [("m2".into(), 1)]);
    // The thread's project wins over the usage binding; the binding fills in without one.
    assert_eq!(attempts(&only(None, Some("pA"), None)), [("m1".into(), 2)]);
    assert!(attempts(&only(None, Some("pZ"), None)).is_empty());
    assert_eq!(attempts(&only(None, Some("pB"), None)), [("m2".into(), 1)]);
    // Filters combine.
    assert_eq!(
        attempts(&only(Some("worker"), Some("pA"), Some("m1"))),
        [("m1".into(), 2)]
    );
    assert!(attempts(&only(Some("reviewer"), Some("pA"), None)).is_empty());
}

/// Runs r1 (worker, root), r2 (Worker, child of r1), r3 (reviewer, root, project from the
/// usage binding), r4 (no context), and tool starts at fixed times.
fn run_fixture() -> Fixture {
    let mut f = Fixture::new();
    f.context("r1", "worker", None);
    f.context("r2", "Worker", Some("r1"));
    f.context("r3", "reviewer", None);
    f.thread("r1", "t1", Some("pA"));
    f.thread("r2", "t1", Some("pA"));
    f.thread("r3", "t2", None);
    f.sql("INSERT INTO usage_run_threads(run_id, thread_id, project_id) VALUES ('r3', 't2', 'pB'), ('r1', 't9', 'pZ');");
    f.tool("shell", Some("r1"), 999);
    f.tool("shell", Some("r1"), 1000);
    f.tool("shell", Some("r1"), 1500);
    f.tool("read", Some("r1"), 1600);
    f.tool("shell", Some("r2"), 1700);
    f.tool("shell", Some("r3"), 1800);
    f.tool("shell", None, 1900);
    f.tool("shell", Some("r4"), 1950);
    f.tool("shell", Some("r1"), 2000);
    f.append(
        ToolEvent::ToolCompleted {
            tool_name: "shell".into(),
            call_id: "call-1500".into(),
            is_error: false,
            output: Some("BODY-MARKER".into()),
            detail: None,
            run_id: Some("r1".into()),
            parent_call_id: None,
        },
        1550,
    );
    f.append(
        DiagnosticEvent {
            source: "s".into(),
            severity: DiagnosticSeverity::Warning,
            code: "c".into(),
            detail: "BODY-MARKER".into(),
            run_id: None,
            thread_id: None,
            call_id: None,
        },
        1600,
    );
    // r1 switched models; r2 used m2 only; r3's only attempt of m1 is outside the window.
    let ok = |id: &str, at: i64, model: &str, run: &str| {
        f.request(
            id,
            at,
            model,
            Some(run),
            Some("worker"),
            "ok",
            true,
            [1, 1, 0, -1],
            Some(1),
            10,
        );
    };
    ok("u1", 1500, "m1", "r1");
    ok("u2", 1700, "m2", "r1");
    ok("u3", 1750, "m2", "r1");
    ok("u4", 1500, "m2", "r2");
    ok("u5", 5000, "m1", "r3");
    f
}

#[test]
fn tools_are_counted_by_role_scope_and_name_inside_the_window() {
    let f = run_fixture();
    let stats = f.stats(StatsAxis::Tools, &window(1000, 2000));
    // 1000 is in, 999 and 2000 are out; completions and diagnostics are not tool starts.
    // Most calls first, equal counts by (role, scope, tool).
    assert_eq!(
        tool_calls(&stats),
        [
            ("unknown".into(), "unknown".into(), "shell".into(), 2, 1),
            ("worker".into(), "root".into(), "shell".into(), 2, 1),
            ("reviewer".into(), "root".into(), "shell".into(), 1, 1),
            ("worker".into(), "child".into(), "shell".into(), 1, 1),
            ("worker".into(), "root".into(), "read".into(), 1, 1),
        ]
    );
    // A call without a run is a call and no run; r1, r2, r3 and r4 are the four runs.
    assert_eq!(total_calls(&stats), (7, 4));
}

#[test]
fn filters_resolve_each_dimension_from_its_own_source() {
    let f = run_fixture();
    let base = window(1000, 2000);
    let with = |role: Option<&str>, project: Option<&str>, model: Option<&str>| StatsFilters {
        role: role.map(Into::into),
        project: project.map(Into::into),
        model: model.map(Into::into),
        ..base.clone()
    };
    let tools = |filters: StatsFilters| total_calls(&f.stats(StatsAxis::Tools, &filters));
    let started = |filters: StatsFilters| {
        let stats = f.stats(StatsAxis::Events, &filters);
        (
            count_of(&stats, "Tool", "ToolStarted"),
            count_of(&stats, "Tool", "ToolCompleted"),
        )
    };

    // The role comes from the run's context, without case.
    assert_eq!(tools(with(Some("WoRkEr"), None, None)), (4, 2));
    assert_eq!(started(with(Some("worker"), None, None)), (4, 1));
    // The thread's project wins; the usage binding fills in where the thread has none.
    assert_eq!(tools(with(None, Some("pA"), None)), (4, 2));
    assert_eq!(tools(with(None, Some("pB"), None)), (1, 1));
    assert_eq!(tools(with(None, Some("pZ"), None)), (0, 0));
    // The model: runs with an attempt in the window, however many attempts they made.
    assert_eq!(tools(with(None, None, Some("m1"))), (3, 1));
    assert_eq!(started(with(None, None, Some("m1"))), (3, 1));
    assert_eq!(tools(with(None, None, Some("m2"))), (4, 2));
    assert_eq!(started(with(None, None, Some("m2"))), (4, 1));
    // Filters combine; a run that is not known matches none of them.
    assert_eq!(tools(with(Some("worker"), Some("pA"), Some("m2"))), (4, 2));
    assert_eq!(tools(with(Some("reviewer"), None, Some("m2"))), (0, 0));
    assert_eq!(tools(with(Some("reviewer"), Some("pB"), None)), (1, 1));
    let stats = f.stats(StatsAxis::Tools, &with(None, None, Some("m1")));
    assert!(
        stats["notes"]
            .to_string()
            .contains("not say that the model made an individual call")
    );
}

#[test]
fn events_count_kinds_without_reading_bodies_and_keep_the_empty_diagnostic_subkind() {
    let f = run_fixture();
    let stats = f.stats(StatsAxis::Events, &window(1000, 2000));
    assert_eq!(
        event_counts(&stats),
        [
            ("Tool".to_owned(), "ToolStarted".to_owned(), 7),
            ("Diagnostic".to_owned(), String::new(), 1),
            ("Tool".to_owned(), "ToolCompleted".to_owned(), 1),
        ]
    );
    let total = stats["rows"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(total["count"], 9);
    // Nothing of a stored body reaches the document.
    assert!(!stats.to_string().contains("BODY-MARKER"));
}

#[test]
fn a_deleted_run_hides_its_events_and_tools_but_not_its_usage() {
    let f = run_fixture();
    f.sql("INSERT INTO run_tombstones(run_id, thread_id, family_key) VALUES ('r3', 't2', 'f');");
    let base = window(1000, 2000);
    assert_eq!(total_calls(&f.stats(StatsAxis::Tools, &base)), (6, 3));
    assert_eq!(
        count_of(&f.stats(StatsAxis::Events, &base), "Tool", "ToolStarted"),
        6
    );
    // The ledger is kept on purpose.
    let requests = f.stats(StatsAxis::Requests, &window(0, 10_000));
    assert_eq!(row(&requests, "model", "m1")["attempts"], 2);
}

fn pull_request(thread: &str) -> PullRequestEvent {
    PullRequestEvent::Changed {
        thread_id: thread.into(),
        link_revision: 1,
        transition_seq: 1,
        pull_request: PullRequestRef {
            provider: "github".into(),
            host: "github.com".into(),
            repository: "o/r".into(),
            number: 1,
        },
        fields: vec![PullRequestChangedField::State],
        notifications: vec![],
    }
}

fn insert_raw(f: &Fixture, at: i64, kind: &str, subkind: &str, payload: &str) {
    f.db.conn
        .execute(
            "INSERT INTO events(session_id, schema_version, monotonic_ns, wall_clock_ns, kind, \
             payload, subkind, run_id) VALUES (NULL, 1, 1, ?1, ?2, ?3, ?4, NULL)",
            params![at, kind, payload, subkind],
        )
        .unwrap();
}

#[test]
fn a_deleted_thread_hides_the_events_only_its_payload_names() {
    // Given: pull request events of a thread that is later deleted and of one that stays,
    // and the two rows `inspect events` never shows: a retired todo row, by subkind and
    // blank, besides an undecodable row that is only unknown.
    let mut f = Fixture::new();
    f.append(pull_request("t-live"), 1100);
    f.append(pull_request("t-dead"), 1200);
    f.append(pull_request("t-dead"), 1300);
    let retired = r#"{"kind":"Orchestrator","payload":{"kind":"ThreadTodoUpdated","payload":{}}}"#;
    insert_raw(&f, 1400, "Orchestrator", "ThreadTodoUpdated", retired);
    insert_raw(&f, 1500, "Orchestrator", "", retired);
    insert_raw(
        &f,
        1600,
        "Orchestrator",
        "",
        r#"{"kind":"Orchestrator","payload":{"kind":"NoLongerAType","payload":{}}}"#,
    );
    let base = window(1000, 2000);
    let counts = |f: &Fixture| event_counts(&f.stats(StatsAxis::Events, &base));

    // When no thread is deleted, the pull request events are plain column counts.
    assert_eq!(
        count_of(&f.stats(StatsAxis::Events, &base), "PullRequest", "Changed"),
        3
    );

    // Then the deleted thread's rows leave the count, the live thread's row stays, and the
    // undecodable row is counted under its column kind with an empty subkind.
    f.sql("INSERT INTO thread_tombstones(thread_id, family_key, deleted_at_ns) VALUES ('t-dead', 'f', 1);");
    assert_eq!(
        counts(&f),
        [
            ("Orchestrator".to_owned(), String::new(), 1),
            ("PullRequest".to_owned(), "Changed".to_owned(), 1),
        ]
    );
}

#[test]
fn rows_the_backfill_has_not_converted_are_restored_from_their_payload_once() {
    // Given: two tool starts, one with no subkind and one with an empty subkind, both
    // without a run column, in a window each can be picked by.
    let mut f = Fixture::new();
    f.context("r1", "worker", None);
    f.context("r3", "reviewer", None);
    let null = f.tool("shell", Some("r1"), 1100);
    let blank = f.tool("shell", Some("r3"), 1200);
    f.tool("shell", Some("r1"), 1300);
    f.sql(&format!(
        "UPDATE events SET subkind = NULL, run_id = NULL WHERE id = {null}"
    ));
    f.sql(&format!(
        "UPDATE events SET subkind = '', run_id = NULL WHERE id = {blank}"
    ));
    let in_window = |from: i64, to: i64, role: Option<&str>| StatsFilters {
        role: role.map(Into::into),
        ..window(from, to)
    };
    let tools = |filters: StatsFilters| total_calls(&f.stats(StatsAxis::Tools, &filters)).0;
    let started = |filters: StatsFilters| {
        count_of(&f.stats(StatsAxis::Events, &filters), "Tool", "ToolStarted")
    };

    // Then each row is one call and one event on its own, both together are two, and the
    // plain row beside them is not counted twice.
    assert_eq!(
        (
            tools(in_window(1000, 1150, None)),
            started(in_window(1000, 1150, None))
        ),
        (1, 1)
    );
    assert_eq!(
        (
            tools(in_window(1150, 1250, None)),
            started(in_window(1150, 1250, None))
        ),
        (1, 1)
    );
    assert_eq!(
        (
            tools(in_window(1000, 1250, None)),
            started(in_window(1000, 1250, None))
        ),
        (2, 2)
    );
    assert_eq!(
        (
            tools(in_window(1000, 1400, None)),
            started(in_window(1000, 1400, None))
        ),
        (3, 3)
    );
    // The role is that of the run the payload names.
    assert_eq!(
        (
            tools(in_window(1000, 1250, Some("worker"))),
            started(in_window(1000, 1250, Some("worker")))
        ),
        (1, 1)
    );
    assert_eq!(
        (
            tools(in_window(1000, 1250, Some("reviewer"))),
            started(in_window(1000, 1250, Some("reviewer")))
        ),
        (1, 1)
    );
    // A deleted run hides its unconverted row as well.
    f.sql("INSERT INTO run_tombstones(run_id, thread_id, family_key) VALUES ('r3', 't', 'f');");
    assert_eq!(
        (
            tools(in_window(1000, 1250, None)),
            started(in_window(1000, 1250, None))
        ),
        (1, 1)
    );
    let stats = f.stats(StatsAxis::Tools, &in_window(1000, 1250, None));
    assert_eq!(
        tool_calls(&stats),
        [(
            "worker".to_owned(),
            "root".to_owned(),
            "shell".to_owned(),
            1,
            1
        )]
    );
}

#[test]
fn large_tool_starts_are_counted_whether_compressed_or_tokenized() {
    let mut f = Fixture::new();
    f.context("r1", "worker", None);
    let long = "an input line that compresses well\n".repeat(120);
    let pieces: Vec<String> = (0..10).map(|_| long[..1_900].to_owned()).collect();
    let inline = f.append(
        ToolEvent::ToolStarted {
            tool_name: "shell".into(),
            call_id: "c1".into(),
            input: Some(json!(pieces)),
            run_id: Some("r1".into()),
            parent_call_id: None,
        },
        1100,
    );
    let tokenized = f.append(
        ToolEvent::ToolStarted {
            tool_name: "shell".into(),
            call_id: "c2".into(),
            input: Some(json!({ "script": "x".repeat(5_000) })),
            run_id: Some("r1".into()),
            parent_call_id: None,
        },
        1200,
    );
    let storage = |id: i64| -> (String, i64) {
        f.db.conn
            .query_row(
                "SELECT typeof(payload), body_format FROM events WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(storage(inline), ("blob".to_owned(), 0));
    assert_eq!(storage(tokenized).1, 1);
    let stats = f.stats(StatsAxis::Tools, &window(1000, 2000));
    assert_eq!(total_calls(&stats), (2, 1));
}

#[test]
fn unreadable_payloads_fail_without_the_stored_text() {
    let f = Fixture::new();
    insert_raw(
        &f,
        1100,
        "Tool",
        "ToolStarted",
        "STORED-TEXT-MARKER is not json",
    );
    let error =
        f.db.inspect_stats(StatsAxis::Tools, &window(1000, 2000))
            .unwrap_err()
            .to_string();
    assert!(error.contains("event"), "{error}");
    assert!(!error.contains("STORED-TEXT-MARKER"), "{error}");
    // Counting by columns reads no payload, so the same row does not fail the events axis.
    let stats = f.stats(StatsAxis::Events, &window(1000, 2000));
    assert_eq!(count_of(&stats, "Tool", "ToolStarted"), 1);
}

#[test]
fn an_empty_or_reversed_window_is_refused() {
    let f = Fixture::new();
    for (since, until) in [(5, 5), (6, 5), (-1, 5)] {
        assert!(
            f.db.inspect_stats(StatsAxis::Events, &window(since, until))
                .is_err(),
            "{since}..{until}"
        );
    }
}

/// The statements that read `events`, as production builds them, with and without filters.
fn event_statements() -> Vec<(String, StatsFilters)> {
    let full = StatsFilters {
        project: Some("p".into()),
        role: Some("worker".into()),
        model: Some("m".into()),
        ..window(1, 2)
    };
    let mut statements = Vec::new();
    for filters in [window(1, 2), full] {
        statements.push((tool_started_sql(&filters), filters.clone()));
        statements.push((events_grouped_sql(&filters, false), filters.clone()));
        statements.push((events_grouped_sql(&filters, true), filters.clone()));
        statements.push((events_thread_scoped_sql(&filters), filters.clone()));
        statements.push((events_unconverted_sql(), filters));
    }
    statements
}

#[test]
fn every_events_statement_searches_the_time_index() {
    let f = Fixture::new();
    for (sql, filters) in event_statements() {
        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut statement = f.db.conn.prepare(&explain).unwrap();
        let mut rows = statement.query(&bound(&sql, &filters)[..]).unwrap();
        let mut plan = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            plan.push(row.get::<_, String>(3).unwrap());
        }
        assert!(
            plan.iter().any(
                |step| step.starts_with("SEARCH e USING INDEX idx_events_wall_clock")
                    && step.contains("wall_clock_ns>?")
                    && step.contains("wall_clock_ns<?")
            ),
            "no time range search in {sql}\n{plan:#?}"
        );
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN e")),
            "events is scanned in {sql}\n{plan:#?}"
        );
    }
}
