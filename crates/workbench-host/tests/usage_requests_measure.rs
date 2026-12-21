//! Manual host-side performance harness for the usage reads. Never asserts on wall-clock time.
//! Run with `cargo test --release --offline -p workbench-host --test usage_requests_measure
//! -- --ignored --nocapture`. Only synthetic TempDir data is used: `USAGE_MEASURE_ROWS` (default
//! 100000) requests spread over the last 90 days.
//!
//! One run prints one line, `RESULT rows=.. <filter>_summary_ms=.. <filter>_live_ms=..
//! <filter>_first_page_ms=.. <filter>_next_page_ms=..` for the filters `all` and `project` (the
//! project of every fifth thread), and the summary and first page of `nobody` (a project no run
//! belongs to, so the log reads every row of the period): a read is the whole `ask, wait for the
//! counted task, ask again` of a client. Each is read once
//! before it is timed, so the file cache is warm and the second is the one measured.
#[path = "memory_reads/support.rs"]
mod support;

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use storage::{
    RunContextRecord,
    threads::ThreadUpsert,
    usage::{UsageRequestRecord, UsageStatus},
};
use support::{World, operation, world_with};
use workbench_host::areas::{Areas, diagnostics::DiagnosticsArea};
use workbench_protocol::namespaces::diagnostics::{
    DiagnosticsQuery, DiagnosticsReply, GetLiveUsage, GetUsageSummary, UsageFilter, UsageRange,
};
use workbench_protocol::namespaces::diagnostics::{GetUsageRequests, UsageRequestStatus};
use workbench_protocol::queries::PageRequest;
use workbench_protocol::queries::{Query, QueryReply};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
/// The runs the requests are spread over: the first half are roots, each of the second half
/// is a saved child of one of them. Roots belong to one of `THREADS` threads, and a thread to
/// one of five projects.
const RUNS: usize = 2000;
const THREADS: usize = 300;

fn measured_world() -> World {
    world_with(
        |config| config.usage_retention_days = 90,
        |parts| Areas {
            diagnostics: DiagnosticsArea::from_parts(
                parts.tasks,
                parts.projection.source("diagnostics").unwrap(),
                parts.database,
                parts.runtime,
                &parts.storage,
                90,
                Default::default(),
            ),
            ..Default::default()
        },
    )
}

fn seed(w: &World, rows: usize) {
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    let span = 89 * DAY_NS;
    let writer = w.store.handle();
    let created = now;
    for thread in 0..THREADS {
        writer
            .upsert_thread_runtime(&ThreadUpsert {
                thread_id: format!("thread-{thread}"),
                project_id: Some(format!("project-{}", thread % 5)),
                project_root: Some("/repo".into()),
                created_at_ns: created,
                updated_at_ns: created,
                ..Default::default()
            })
            .unwrap();
    }
    for run in 0..RUNS {
        let root = run % (RUNS / 2);
        let thread = root % THREADS;
        let child = run >= RUNS / 2;
        writer
            .upsert_run_context(&RunContextRecord {
                run_id: format!("run-{run}"),
                role: "worker".into(),
                name: format!("name-{run}"),
                parent_run_id: child.then(|| format!("run-{root}")),
                config_json: if child {
                    "{}".into()
                } else {
                    format!(r#"{{"thread_id":"thread-{thread}"}}"#)
                },
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "Done".into(),
                restorable: false,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
    }
    let mut batch = Vec::new();
    for n in 0..rows {
        let step = i64::try_from(n).unwrap();
        let total = i64::try_from(rows).unwrap();
        let failed = n % 33 == 0;
        let tick = n as u64;
        batch.push(UsageRequestRecord {
            context_tokens: Some(1_000 + tick % 90_000),
            request_id: format!("request-{n:08}"),
            at_ns: now - step * span / total,
            provider: "main".into(),
            profile: None,
            model: format!("model-{}", n % 6),
            run_id: Some(format!("run-{}", n % RUNS)),
            parent_run_id: None,
            role: Some(["Worker", "Reviewer", "Planner"][n % 3].into()),
            purpose: None,
            status: if failed {
                UsageStatus::Failed
            } else {
                UsageStatus::Ok
            },
            failure: failed.then(|| "Timeout".into()),
            finish_reason: (!failed).then(|| "stop".into()),
            input_tokens: 1_000 + tick % 5_000,
            output_tokens: 200 + tick % 700,
            cache_read_tokens: 500,
            cache_write_tokens: 0,
            reasoning_tokens: None,
            ttft_ms: Some(300 + tick % 1_500),
            generation: None,
            duration_ms: 2_000 + tick % 9_000,
            cost_usd: Some(0.01),
            usage_reported: true,
            service_tier: None,
        });
        if batch.len() == 5_000 {
            writer
                .record_usage_requests(std::mem::take(&mut batch))
                .unwrap();
        }
    }
    writer.record_usage_requests(batch).unwrap();
}

fn summary(w: &World, id: &str, filter: &UsageFilter) {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetUsageSummary(
            GetUsageSummary {
                operation_id: operation(id),
                range: UsageRange::Last90Days,
                filter: filter.clone(),
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::Usage(outcome)) => {
            assert!(outcome.data.is_some(), "the summary is read");
        }
        other => panic!("{other:?}"),
    }
}

fn page(
    w: &World,
    id: &str,
    cursor: Option<workbench_protocol::ids::PageCursor>,
    filter: &UsageFilter,
) -> workbench_protocol::namespaces::diagnostics::UsageRequestPage {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(
            GetUsageRequests {
                operation_id: operation(id),
                range: UsageRange::Last90Days,
                filter: filter.clone(),
                run: None,
                status: UsageRequestStatus::All,
                page: PageRequest {
                    cursor: cursor.clone(),
                    limit: 50,
                },
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::UsageRequests(outcome)) => {
            outcome.data.expect("the page is read")
        }
        other => panic!("{other:?}"),
    }
}

fn ms(at: Instant) -> f64 {
    at.elapsed().as_secs_f64() * 1000.0
}

fn live(w: &World, id: &str, filter: &UsageFilter) {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetLiveUsage(
            GetLiveUsage {
                operation_id: operation(id),
                range: UsageRange::Last90Days,
                filter: filter.clone(),
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::LiveUsage(outcome)) => {
            assert!(outcome.data.is_some(), "the live usage is read");
        }
        other => panic!("{other:?}"),
    }
}

/// The reads under one filter, each timed after one warm-up: the summary, the live usage and
/// the first two pages of the log.
fn measure(w: &World, name: &str, filter: &UsageFilter) -> String {
    summary(w, &format!("{name}-summary-warm"), filter);
    let at = Instant::now();
    summary(w, &format!("{name}-summary"), filter);
    let summary_ms = ms(at);
    live(w, &format!("{name}-live-warm"), filter);
    let at = Instant::now();
    live(w, &format!("{name}-live"), filter);
    let live_ms = ms(at);
    let warm = page(w, &format!("{name}-first-warm"), None, filter);
    page(w, &format!("{name}-next-warm"), warm.next_cursor, filter);
    let at = Instant::now();
    let first = page(w, &format!("{name}-first"), None, filter);
    let first_page_ms = ms(at);
    let at = Instant::now();
    let next = page(w, &format!("{name}-next"), first.next_cursor, filter);
    let next_page_ms = ms(at);
    assert_eq!(first.items.len() + next.items.len(), 100);
    format!(
        "{name}_summary_ms={summary_ms:.1} {name}_live_ms={live_ms:.1} \
         {name}_first_page_ms={first_page_ms:.1} {name}_next_page_ms={next_page_ms:.1}"
    )
}

/// The reads of a filter that counts nothing: the summary, the live usage and the first page.
fn measure_empty(w: &World, name: &str, filter: &UsageFilter) -> String {
    summary(w, &format!("{name}-summary-warm"), filter);
    let at = Instant::now();
    summary(w, &format!("{name}-summary"), filter);
    let summary_ms = ms(at);
    page(w, &format!("{name}-first-warm"), None, filter);
    let at = Instant::now();
    let first = page(w, &format!("{name}-first"), None, filter);
    let first_page_ms = ms(at);
    assert!(first.items.is_empty());
    format!("{name}_summary_ms={summary_ms:.1} {name}_first_page_ms={first_page_ms:.1}")
}

#[test]
#[ignore = "manual performance measurement"]
fn measure_usage_reads() {
    let rows = std::env::var("USAGE_MEASURE_ROWS")
        .ok()
        .and_then(|rows| rows.parse().ok())
        .unwrap_or(100_000);
    let w = measured_world();
    seed(&w, rows);
    let of = |id: &str| UsageFilter {
        project: Some(workbench_protocol::ids::ProjectId::new(id).unwrap()),
        ..Default::default()
    };
    let project = of("project-0");
    // A project no run belongs to: the log has to read every row of the period to say so.
    let nobody = of("project-none");
    println!(
        "RESULT rows={rows} {} {} {}",
        measure(&w, "all", &UsageFilter::default()),
        measure(&w, "project", &project),
        measure_empty(&w, "nobody", &nobody)
    );
}

fn run_trend(w: &World, id: &str, run: &str, range: UsageRange, filter: &UsageFilter) -> usize {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::ListUsageRequests(
            GetUsageRequests {
                operation_id: operation(id),
                range,
                filter: filter.clone(),
                run: Some(workbench_protocol::ids::RunId::new(run).unwrap()),
                status: UsageRequestStatus::All,
                page: PageRequest {
                    cursor: None,
                    limit: 200,
                },
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::UsageRequests(outcome)) => outcome
            .data
            .expect("the run's requests are read")
            .items
            .len(),
        other => panic!("{other:?}"),
    }
}

fn run_context(w: &World, id: &str, run: &str) {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetRunContext(
            workbench_protocol::namespaces::diagnostics::GetRunContext {
                operation_id: operation(id),
                run: workbench_protocol::ids::RunId::new(run).unwrap(),
                page: PageRequest {
                    cursor: None,
                    limit: 50,
                },
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::Context(outcome)) => {
            assert!(outcome.data.is_some(), "the run's context is read");
        }
        other => panic!("{other:?}"),
    }
}

/// What the Context tab reads of one run: its saved context and the newest page of its
/// requests, each read once before it is timed.
#[test]
#[ignore = "manual performance measurement"]
fn measure_run_context_reads() {
    let rows = std::env::var("USAGE_MEASURE_ROWS")
        .ok()
        .and_then(|rows| rows.parse().ok())
        .unwrap_or(100_000);
    let w = measured_world();
    seed(&w, rows);
    // A live run, whose context the core can state (the ledger's own runs have none saved).
    let _enter = w.rt.enter();
    let live = w.runtime.delegate_background(
        runtime::Role::Worker,
        "measure".into(),
        runtime::RunConfig::default(),
    );
    w.rt.block_on(w.reached.notified());
    let live = live.to_string();
    run_context(&w, "context-warm", &live);
    let at = Instant::now();
    run_context(&w, "context", &live);
    let context_ms = ms(at);
    let own = UsageFilter::default();
    run_trend(&w, "trend-warm", "run-0", UsageRange::AllTime, &own);
    let at = Instant::now();
    let read = run_trend(&w, "trend", "run-0", UsageRange::AllTime, &own);
    let trend_ms = ms(at);
    assert!(read > 0);
    // The same run under a period and a filter, as the Usage tab's Context view asks it.
    let narrowed = UsageFilter {
        role: Some("Worker".into()),
        ..UsageFilter::default()
    };
    run_trend(&w, "scoped-warm", "run-0", UsageRange::Last7Days, &narrowed);
    let at = Instant::now();
    let scoped = run_trend(&w, "scoped", "run-0", UsageRange::Last7Days, &narrowed);
    let scoped_ms = ms(at);
    println!(
        "RESULT rows={rows} run_requests={read} scoped_requests={scoped} run_context_ms={context_ms:.1} run_trend_ms={trend_ms:.1} scoped_trend_ms={scoped_ms:.1}"
    );
}

fn run_usage_read(w: &World, id: &str, run: &str) -> u64 {
    let outcome = w.read(|| {
        w.query(Query::Diagnostics(DiagnosticsQuery::GetRunUsage(
            workbench_protocol::namespaces::diagnostics::GetRunUsage {
                operation_id: operation(id),
                run: workbench_protocol::ids::RunId::new(run).unwrap(),
            },
        )))
    });
    match outcome {
        QueryReply::Diagnostics(DiagnosticsReply::RunUsage(outcome)) => {
            outcome
                .data
                .expect("the run's usage is read")
                .total
                .totals
                .requests
        }
        other => panic!("{other:?}"),
    }
}

/// The read that the Context card's size comes from, on one run that holds a large part of
/// the ledger: `USAGE_MEASURE_ROWS` rows over many runs, and as many more again in `run-0`.
#[test]
#[ignore = "manual performance measurement"]
fn measure_run_usage_of_a_large_run() {
    let rows: usize = std::env::var("USAGE_MEASURE_ROWS")
        .ok()
        .and_then(|rows| rows.parse().ok())
        .unwrap_or(100_000);
    let w = measured_world();
    seed(&w, rows);
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    )
    .unwrap();
    let writer = w.store.handle();
    let mut batch = Vec::new();
    for n in 0..rows {
        let tick = n as u64;
        batch.push(UsageRequestRecord {
            context_tokens: Some(1_000 + tick % 90_000),
            request_id: format!("big-{n:08}"),
            at_ns: now - i64::try_from(n).unwrap() * 1_000_000,
            provider: "main".into(),
            profile: None,
            model: "model-0".into(),
            run_id: Some("run-0".into()),
            parent_run_id: None,
            role: Some("Worker".into()),
            purpose: (n % 7 == 0).then(|| "title".into()),
            status: UsageStatus::Ok,
            failure: None,
            finish_reason: Some("stop".into()),
            input_tokens: 1_000 + tick % 5_000,
            output_tokens: 200 + tick % 700,
            cache_read_tokens: 500,
            cache_write_tokens: 0,
            reasoning_tokens: None,
            ttft_ms: Some(300 + tick % 1_500),
            generation: None,
            duration_ms: 2_000 + tick % 9_000,
            cost_usd: Some(0.01),
            usage_reported: true,
            service_tier: None,
        });
        if batch.len() == 5_000 {
            writer
                .record_usage_requests(std::mem::take(&mut batch))
                .unwrap();
        }
    }
    writer.record_usage_requests(batch).unwrap();
    run_usage_read(&w, "usage-warm", "run-0");
    let at = Instant::now();
    let requests = run_usage_read(&w, "usage", "run-0");
    let usage_ms = ms(at);
    println!("RESULT rows={rows} run_requests={requests} run_usage_ms={usage_ms:.1}");
}
