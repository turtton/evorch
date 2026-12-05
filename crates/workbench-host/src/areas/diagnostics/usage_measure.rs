//! Manual measurement of the usage summary read (never a timing assertion).
//!
//! It reports the wall time and the peak resident-set growth of one
//! `Database::open_read_only` + `usage_summary(Last90Days)` over a synthetic ledger of raw
//! rows and daily roll-ups, so a change of the reduction can be compared with the
//! reduction before it. Only synthetic `TempDir` data is used.
//!
//! ```text
//! cargo test --release --offline -p workbench-host --lib -- --ignored --nocapture \
//!     areas::diagnostics::usage_measure
//! ```
//!
//! Every figure is taken in a fresh child process (the allocator of a process that has
//! already reduced a ledger keeps its heap, which would hide the growth), after one
//! discarded warm-up child that fills the page cache. `EVORCH_USAGE_MEASURE_ROWS` lists the
//! raw row counts (default `100000,1000000`). `EVORCH_USAGE_MEASURE_KEEP=<dir>` only seeds
//! `<dir>/events.db`, so that the children of two builds (the summary before a change and
//! after it) can be run alternately against the very same ledger: a child is
//! `CHILD_ENV=<db> <test binary> --ignored --exact <TEST_NAME> --nocapture`.
use super::*;
use rusqlite::{Connection, params};
use std::{
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

const CHILD_ENV: &str = "EVORCH_USAGE_MEASURE_CHILD";
const ROWS_ENV: &str = "EVORCH_USAGE_MEASURE_ROWS";
const FILTER_ENV: &str = "EVORCH_USAGE_MEASURE_FILTER";
const READ_ENV: &str = "EVORCH_USAGE_MEASURE_READ";
const KEEP_ENV: &str = "EVORCH_USAGE_MEASURE_KEEP";
const TEST_NAME: &str = "areas::diagnostics::usage_measure::usage_summary_measurement";
/// Children whose figures are reported, after the discarded warm-up.
const MEASURED_RUNS: usize = 3;
const RANGE_DAYS: i64 = 90;
const MODELS: i64 = 6;

/// The resident set of this process in KiB, from the kernel.
fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("VmRSS:"))
                .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
        })
        .unwrap_or(0)
}

/// Prices for every model of the fixture, with a size tier and a fast price, so that the
/// current-price work of each row is the most there is (an unpriced model would be a cache
/// hit that does nothing).
fn measured_pricing() -> UsagePricing {
    let models = (0..MODELS)
        .map(|model| config::ModelEntryConfig {
            input_price: Some(3.0),
            output_price: Some(15.0),
            cache_read_price: Some(0.3),
            cache_write_price: Some(3.75),
            fast_price: Some(config::types::provider::ModelPricing {
                input: Some(6.0),
                output: Some(30.0),
                ..Default::default()
            }),
            price_tiers: Some(vec![config::types::provider::PriceTier {
                above_input_tokens: 50_000,
                input: Some(6.0),
                output: Some(22.5),
                cache_read: None,
                cache_write: None,
            }]),
            ..config::ModelEntryConfig::enabled(format!("model-{model}"))
        })
        .collect::<Vec<_>>();
    let profile = config::ProviderProfileConfig {
        models,
        ..Default::default()
    };
    UsagePricing::new(
        ["claude", "openai", "cursor-main"]
            .map(|name| (name.to_owned(), profile.clone()))
            .into(),
        None,
    )
}

/// The filter of the measured read: none, or (`EVORCH_USAGE_MEASURE_FILTER`) `project` /
/// `model`, a filter that counts about a fifth / a sixth of the rows.
fn measured_filter() -> UsageFilter {
    let mut filter = UsageFilter::default();
    match std::env::var(FILTER_ENV).as_deref() {
        Ok("project") => filter.project = workbench_protocol::ids::ProjectId::new("project-0").ok(),
        Ok("model") => filter.model = Some("model-0".into()),
        _ => {}
    }
    filter
}

/// The one call whose cost is measured: what a `get_usage_summary` read does, or with
/// `EVORCH_USAGE_MEASURE_READ=live` what a `get_live_usage` read does, or with `analysis` what a
/// `get_usage_analysis` read does. It returns the number of requests counted.
fn read_measured(database: &Database) -> u64 {
    let filter = measured_filter();
    if std::env::var(READ_ENV).as_deref() == Ok("analysis") {
        return super::usage_analysis::usage_analysis(
            database,
            UsageRange::Last90Days,
            &measured_pricing(),
            &filter,
        )
        .unwrap()
        .totals
        .requests;
    }
    if std::env::var(READ_ENV).as_deref() == Ok("live") {
        let now = storage::system_time_to_ns(SystemTime::now()).unwrap();
        return super::live::live_usage_with_quotas(
            database,
            now,
            &Default::default(),
            90,
            (&filter, UsageRange::AllTime),
            &measured_pricing(),
        )
        .unwrap()
        .month
        .requests;
    }
    usage_summary(
        database,
        UsageRange::Last90Days,
        &measured_pricing(),
        &filter,
    )
    .unwrap()
    .totals
    .requests
}

fn seed(path: &std::path::Path, rows: i64) {
    let config = storage::StorageConfig {
        db_path: path.to_owned(),
        ..Default::default()
    };
    let database = Database::open(&config).unwrap();
    let today = database.usage_local_clock().unwrap().today;
    drop(database);
    let now_ns = storage::system_time_to_ns(SystemTime::now()).unwrap();
    let day_ns: i64 = 86_400 * 1_000_000_000;
    // 88 days of requests ending now keep every raw row inside the 90 local days.
    let span = 88 * day_ns;
    let start = now_ns - span;
    let spacing = span / rows;
    let conn = Connection::open(path).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    tx.execute(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < ?1) \
         INSERT INTO usage_requests (request_id, at_ns, provider, profile, model, run_id, \
             parent_run_id, role, purpose, status, failure, finish_reason, input_tokens, \
             output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, ttft_ms, \
             duration_ms, cost_usd, service_tier, usage_reported, context_tokens) \
         SELECT 'req-' || i, ?2 + i * ?3, \
             CASE i % 3 WHEN 0 THEN 'anthropic' WHEN 1 THEN 'openai' ELSE 'cursor' END, \
             CASE i % 3 WHEN 0 THEN 'claude' WHEN 1 THEN NULL ELSE 'cursor-main' END, \
             'model-' || (i % 6), \
             'run-' || (i % 2000), \
             CASE WHEN i % 4 = 0 THEN 'run-' || ((i + 1) % 2000) END, \
             CASE i % 5 WHEN 0 THEN 'worker' WHEN 1 THEN 'reviewer' ELSE 'orchestrator' END, \
             CASE WHEN i % 7 = 0 THEN 'title' END, \
             CASE WHEN i % 50 = 0 THEN 'failed' ELSE 'ok' END, \
             CASE WHEN i % 50 = 0 THEN 'Timeout' END, \
             CASE WHEN i % 50 = 0 THEN NULL ELSE 'stop' END, \
             1000 + (i * 37) % 90000, \
             50 + (i * 11) % 4000, \
             CASE WHEN i % 3 = 2 THEN 0 ELSE (1000 + (i * 37) % 90000) * 3 / 5 END, \
             CASE WHEN i % 11 = 0 THEN 200 ELSE 0 END, \
             CASE WHEN i % 5 = 0 THEN (i * 3) % 500 END, \
             CASE WHEN i % 6 = 0 THEN NULL ELSE 150 + (i * 13) % 1800 END, \
             400 + (i * 17) % 20000, \
             CASE WHEN i % 9 = 0 THEN NULL \
                  ELSE ((1000 + (i * 37) % 90000) * 3 + (50 + (i * 11) % 4000) * 15) / 1000000.0 END, \
             CASE WHEN i % 40 = 0 THEN 'priority' END, \
             CASE WHEN i % 97 = 0 THEN 0 ELSE 1 END, \
             CASE WHEN i % 3 = 0 THEN 1000 + (i * 37) % 90000 END \
         FROM n",
        params![rows, start, spacing],
    )
    .unwrap();
    tx.execute(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < 2000) \
         INSERT INTO usage_run_threads (run_id, thread_id, project_id) \
         SELECT 'run-' || i, 'thread-' || (i % 300), 'project-' || (i % 5) FROM n",
        [],
    )
    .unwrap();
    // The canonical ownership the reads resolve a run's thread and project from (run to
    // thread to project), which each distinct run costs a lookup of.
    tx.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < 300) \
         INSERT INTO threads (thread_id, project_id, project_root, created_at_ns, updated_at_ns, \
             source) \
         SELECT 'thread-' || i, 'project-' || (i % 5), '/registered', 0, 0, 'host' FROM n; \
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < 2000) \
         INSERT INTO thread_runs (run_id, thread_id, root_run_id, depth) \
         SELECT 'run-' || i, 'thread-' || (i % 300), 'run-' || i, 0 FROM n;",
    )
    .unwrap();
    // The roll-up of the same period: one row per day, model and role.
    let today_number = day_number(&today).unwrap();
    for back in 0..RANGE_DAYS {
        let day = day_label(today_number - back);
        for model in 0..MODELS {
            for role in ["worker", "reviewer"] {
                tx.execute(
                    "INSERT INTO usage_daily (day, provider, profile, model, project_id, role, \
                         purpose, request_count, failed_count, input_tokens, output_tokens, \
                         cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_usd, \
                         unpriced_input_tokens, unpriced_output_tokens, \
                         unpriced_cache_read_tokens, unpriced_cache_write_tokens, \
                         unreported_count, ttft_sum_ms, ttft_count, duration_sum_ms) \
                     VALUES (?1, ?2, '', ?3, '', ?4, '', 400, 8, 8000000, 600000, 4800000, 0, \
                         90000, 12.5, 100000, 5000, 60000, 0, 4, 320000, 360, 5000000)",
                    params![
                        day,
                        ["anthropic", "openai", "cursor"][usize::try_from(model % 3).unwrap()],
                        format!("model-{model}"),
                        role,
                    ],
                )
                .unwrap();
            }
        }
    }
    tx.commit().unwrap();
}

struct Figures {
    wall: Duration,
    rss_delta_kib: u64,
    requests: u64,
}

/// The child: one measured read of the ledger at `path`, printed for the parent.
fn measure_here(path: &std::path::Path) {
    let peak = std::sync::Arc::new(AtomicU64::new(0));
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let before = rss_kib();
    peak.store(before, Ordering::Relaxed);
    // A sampler is the only way to see the peak of a process that frees what it reduced;
    // it never decides a pass or fail.
    let sampler = {
        let peak = peak.clone();
        std::thread::spawn(move || {
            // The wait is the sampling period and ends the moment the reader says it is
            // done, so the sampler never outlives the read by a sleep.
            while stopped
                .recv_timeout(Duration::from_millis(1))
                .is_err_and(|error| error == std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                peak.fetch_max(rss_kib(), Ordering::Relaxed);
            }
        })
    };
    let at = Instant::now();
    let database = Database::open_read_only(path).unwrap();
    let requests = read_measured(&database);
    let wall = at.elapsed();
    peak.fetch_max(rss_kib(), Ordering::Relaxed);
    drop(stop);
    sampler.join().unwrap();
    println!(
        "MEASURE wall_us={} rss_delta_kib={} requests={}",
        wall.as_micros(),
        peak.load(Ordering::Relaxed).saturating_sub(before),
        requests
    );
}

fn child_figures(path: &std::path::Path) -> Figures {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_ENV, path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("MEASURE "))
        .unwrap_or_else(|| {
            panic!(
                "no figures: {text}\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    let field = |name: &str| -> u64 {
        line.split_whitespace()
            .find_map(|part| part.strip_prefix(name))
            .and_then(|value| value.parse().ok())
            .unwrap()
    };
    Figures {
        wall: Duration::from_micros(field("wall_us=")),
        rss_delta_kib: field("rss_delta_kib="),
        requests: field("requests="),
    }
}

#[test]
#[ignore = "manual synthetic benchmark, not a timing correctness test"]
fn usage_summary_measurement() {
    if let Ok(path) = std::env::var(CHILD_ENV) {
        measure_here(std::path::Path::new(&path));
        return;
    }
    println!(
        "usage_summary(Last90Days); optimized={}; fresh child per figure; warm-up discarded",
        !cfg!(debug_assertions)
    );
    let rows_list = std::env::var(ROWS_ENV).unwrap_or_else(|_| "100000,1000000".into());
    for rows in rows_list
        .split(',')
        .map(|rows| rows.trim().parse::<i64>().unwrap())
    {
        if let Ok(keep) = std::env::var(KEEP_ENV) {
            // Only the fixture: `<KEEP>/events.db` is left for children of other builds to read.
            seed(&std::path::Path::new(&keep).join("events.db"), rows);
            println!(
                "fixture raw={rows} daily={} kept in {keep}",
                RANGE_DAYS * MODELS * 2
            );
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.db");
        let seeded = Instant::now();
        seed(&path, rows);
        println!(
            "fixture raw={rows} daily={} (seeded in {:.1}s)",
            RANGE_DAYS * MODELS * 2,
            seeded.elapsed().as_secs_f64()
        );
        let cold = child_figures(&path);
        println!(
            "  warm-up (discarded): {:.3}s, +{} KiB, requests={}",
            cold.wall.as_secs_f64(),
            cold.rss_delta_kib,
            cold.requests
        );
        for run in 1..=MEASURED_RUNS {
            let figures = child_figures(&path);
            println!(
                "  run {run}: wall {:.3}s, peak RSS +{} KiB ({:.1} MiB), requests={}",
                figures.wall.as_secs_f64(),
                figures.rss_delta_kib,
                figures.rss_delta_kib as f64 / 1024.0,
                figures.requests
            );
        }
    }
}
