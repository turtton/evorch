//! The analysis against the summary: every dimension is the same requests, so each adds up
//! to the same totals, on both costs, and what no dimension may drop is kept.
use super::*;
use crate::areas::diagnostics::{UsageSummary, reduce};
use config::{ModelEntryConfig, ProviderProfileConfig};
use std::collections::BTreeMap;
use storage::usage::{UsageRequestRecord, UsageStatus};
use workbench_protocol::namespaces::diagnostics::{
    CurrentCost, LatencyPoint, MAX_ANALYSIS_GROUPS, MAX_LATENCY_POINTS, UsageDayLatency,
};

const TODAY: &str = "2026-01-07";
/// The longest name the wire accepts: the widest answer uses names of exactly this length.
const MAX_NAME_BYTES: usize = workbench_protocol::limits::MAX_NAME_BYTES;
const FILLER: &str = "x";

/// `m-a` costs $1 / $10 per million tokens of input / output, `m-b` $5 / $50, so a request
/// is worth five times as much on `m-b` at current prices whatever was recorded.
fn pricing() -> UsagePricing {
    let model = |name: &str, input: f64, output: f64| ModelEntryConfig {
        input_price: Some(input),
        output_price: Some(output),
        ..ModelEntryConfig::enabled(name)
    };
    UsagePricing::new(
        [(
            "main".to_owned(),
            ProviderProfileConfig {
                models: vec![model("m-a", 1.0, 10.0), model("m-b", 5.0, 50.0)],
                ..ProviderProfileConfig::default()
            },
        )]
        .into(),
        None,
    )
}

struct Row<'a> {
    day: &'a str,
    model: &'a str,
    project: Option<&'a str>,
    thread: Option<&'a str>,
    role: Option<&'a str>,
    recorded_micro_usd: u64,
}

fn request(row: &Row<'_>) -> UsageRequestRow {
    UsageRequestRow {
        record: UsageRequestRecord {
            request_id: "request".into(),
            at_ns: 0,
            provider: "openai".into(),
            profile: Some("main".into()),
            model: row.model.into(),
            run_id: None,
            parent_run_id: None,
            role: row.role.map(str::to_owned),
            purpose: None,
            status: UsageStatus::Ok,
            failure: None,
            finish_reason: None,
            input_tokens: 1_000,
            output_tokens: 100,
            cache_read_tokens: 400,
            cache_write_tokens: 0,
            reasoning_tokens: None,
            ttft_ms: Some(300),
            generation: None,
            context_tokens: None,
            duration_ms: 0,
            cost_usd: Some(row.recorded_micro_usd as f64 / 1_000_000.0),
            service_tier: None,
            usage_reported: true,
        },
        day: row.day.into(),
        time: "12:00:00".into(),
        thread_id: row.thread.map(str::to_owned),
        project_id: row.project.map(str::to_owned),
    }
}

fn rolled_up(day: &str, model: &str, project: Option<&str>, role: Option<&str>) -> UsageDailyRow {
    UsageDailyRow {
        day: day.into(),
        provider: "openai".into(),
        profile: Some("main".into()),
        model: model.into(),
        project_id: project.map(str::to_owned),
        role: role.map(str::to_owned),
        purpose: None,
        request_count: 10,
        failed_count: 1,
        input_tokens: 10_000,
        output_tokens: 1_000,
        cache_read_tokens: 4_000,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        cost_usd: 0.5,
        unpriced_input_tokens: 0,
        unpriced_output_tokens: 0,
        unpriced_cache_read_tokens: 0,
        unpriced_cache_write_tokens: 0,
        unreported_count: 0,
        ttft_sum_ms: 3_000,
        ttft_count: 10,
        duration_sum_ms: 0,
    }
}

fn read(requests: &[UsageRequestRow], daily: &[UsageDailyRow]) -> (UsageAnalysis, UsageSummary) {
    let range = UsageRange::Last7Days;
    let all = Resolved::all();
    (
        analyse(
            range,
            "2026-01-01",
            TODAY,
            (requests, daily),
            &pricing(),
            &all,
        ),
        reduce(
            range,
            "2026-01-01",
            TODAY,
            requests,
            daily,
            &pricing(),
            &all,
        ),
    )
}

fn plain(totals: &UsageTotals) -> UsageTotals {
    UsageTotals {
        current: Some(totals.current.clone().unwrap_or_default()),
        ..totals.clone()
    }
}

fn sum<'a>(parts: impl IntoIterator<Item = &'a UsageTotals>) -> UsageTotals {
    let mut total = UsageTotals::default();
    for part in parts {
        merge(&mut total, part);
    }
    plain(&total)
}

fn adds_up(dimension: &UsageGroups, whole: &UsageTotals) {
    let parts = dimension
        .groups
        .iter()
        .map(|group| &group.totals)
        .chain([&dimension.omitted_totals]);
    assert_eq!(sum(parts), plain(whole));
}

fn mixed() -> (Vec<UsageRequestRow>, Vec<UsageDailyRow>) {
    let row = |day, model, project, thread, role, recorded_micro_usd| {
        request(&Row {
            day,
            model,
            project,
            thread,
            role,
            recorded_micro_usd,
        })
    };
    (
        vec![
            row(
                "2026-01-06",
                "m-a",
                Some("p1"),
                Some("t1"),
                Some("worker"),
                40_000,
            ),
            row(
                "2026-01-06",
                "m-b",
                Some("p1"),
                Some("t1"),
                Some("worker"),
                10_000,
            ),
            row(
                "2026-01-07",
                "m-b",
                Some("p2"),
                Some("t2"),
                Some("reviewer"),
                70_000,
            ),
            row("2026-01-07", "m-a", None, None, None, 5_000),
        ],
        vec![
            rolled_up("2026-01-02", "m-a", Some("p1"), Some("worker")),
            rolled_up("2026-01-02", "m-b", None, None),
        ],
    )
}

// Given: retained requests and rolled-up days, with and without a project, thread and role
// When: they are analysed
// Then: the totals are exactly the summary's, and every dimension adds up to them, the
//       recorded cost and the cost at current prices alike
#[test]
fn every_dimension_adds_up_to_the_totals_of_the_summary() {
    let (requests, daily) = mixed();
    let (analysis, summary) = read(&requests, &daily);
    assert_eq!(analysis.totals, summary.totals);
    assert_eq!(analysis.totals.requests, 24);
    assert_eq!(analysis.days, summary.days);
    for dimension in [
        &analysis.providers,
        &analysis.projects,
        &analysis.threads,
        &analysis.roles,
        &analysis.purposes,
    ] {
        adds_up(dimension, &analysis.totals);
    }
    let models = UsageGroups {
        groups: analysis
            .models
            .models
            .iter()
            .map(|model| UsageGroup {
                key: UsageGroupKey::Value(model.model.clone()),
                totals: model.totals.clone(),
            })
            .collect(),
        ttft: Vec::new(),
        omitted: analysis.models.omitted,
        omitted_totals: analysis.models.omitted_totals.clone(),
    };
    adds_up(&models, &analysis.totals);
    assert_eq!(analysis.models.models.len(), summary.models.len());
    analysis
        .validate()
        .expect("the analysis is within its wire bounds");
}

// Given: a request with no project, thread or role, and rolled-up days that kept no thread
// Then: no project, role or purpose is Unknown, a thread no one owns is Unknown, a day the
//       roll-up folded is Rolled up (the thread dimension only), and none is a named group
#[test]
fn unknown_and_rolled_up_are_not_values_and_not_each_other() {
    let (requests, daily) = mixed();
    let (analysis, _) = read(&requests, &daily);
    let requests_of = |dimension: &UsageGroups, key: &UsageGroupKey| {
        dimension
            .groups
            .iter()
            .find(|group| &group.key == key)
            .map(|group| group.totals.requests)
    };
    let named = |name: &str| UsageGroupKey::Value(name.to_owned());
    let (unknown, rolled) = (UsageGroupKey::Unknown, UsageGroupKey::RolledUp);
    assert_eq!(requests_of(&analysis.threads, &rolled), Some(20));
    assert_eq!(requests_of(&analysis.threads, &unknown), Some(1));
    assert_eq!(requests_of(&analysis.threads, &named("t1")), Some(2));
    assert_eq!(requests_of(&analysis.threads, &named("t2")), Some(1));
    assert_eq!(requests_of(&analysis.projects, &unknown), Some(11));
    assert_eq!(requests_of(&analysis.projects, &named("p1")), Some(12));
    assert_eq!(requests_of(&analysis.roles, &unknown), Some(11));
    assert_eq!(requests_of(&analysis.roles, &named("worker")), Some(12));
    for dimension in [
        &analysis.providers,
        &analysis.projects,
        &analysis.roles,
        &analysis.purposes,
    ] {
        assert_eq!(requests_of(dimension, &rolled), None);
    }
    assert_eq!(requests_of(&analysis.providers, &unknown), None);
    assert_eq!(requests_of(&analysis.purposes, &unknown), Some(24));
}

// Given: far more threads than a dimension lists, the Unknown one the cheapest of all
// Then: the tail is folded into `omitted_totals` and counted, Unknown and Rolled up are still
//       listed, and nothing is lost from the sum
#[test]
fn a_long_tail_is_folded_and_the_special_groups_are_never_folded() {
    let mut requests: Vec<UsageRequestRow> = (0..100_u64)
        .map(|n| {
            let thread = format!("t{n:03}");
            request(&Row {
                day: TODAY,
                model: "m-a",
                project: None,
                thread: Some(&thread),
                role: None,
                recorded_micro_usd: 1_000 + n,
            })
        })
        .collect();
    requests.push(request(&Row {
        day: TODAY,
        model: "m-a",
        project: None,
        thread: None,
        role: None,
        recorded_micro_usd: 0,
    }));
    let daily = [rolled_up(TODAY, "m-a", None, None)];
    let (analysis, _) = read(&requests, &daily);
    let threads = &analysis.threads;
    let keys: Vec<_> = threads.groups.iter().map(|group| &group.key).collect();
    assert!(keys.contains(&&UsageGroupKey::Unknown));
    assert!(keys.contains(&&UsageGroupKey::RolledUp));
    assert!(keys.contains(&&UsageGroupKey::Value("t099".into())));
    assert!(threads.groups.len() <= MAX_ANALYSIS_GROUPS);
    assert_eq!(threads.groups.len() as u32 + threads.omitted, 102);
    assert_eq!(threads.omitted_totals.requests, u64::from(threads.omitted));
    assert!(threads.omitted > 0);
    adds_up(threads, &analysis.totals);
}

// Given: groups whose recorded and current costs rank differently
// Then: the first of each ranking is listed, so the reader can switch the basis and still find
//       the group that leads on it
#[test]
fn the_listed_groups_lead_by_either_cost() {
    let with = |recorded: u64, current: u64| UsageTotals {
        requests: 1,
        recorded_cost_micro_usd: recorded,
        current: Some(CurrentCost {
            cost_micro_usd: current,
            ..Default::default()
        }),
        ..UsageTotals::default()
    };
    let items = vec![
        ("a", with(90, 1)),
        ("b", with(50, 50)),
        ("c", with(1, 90)),
        ("d", with(0, 0)),
    ];
    assert_eq!(
        select(&items, 1, |_| false),
        [0, 2],
        "a leads by recorded, c by current"
    );
    assert_eq!(
        select(&items, 2, |_| false),
        [0, 1, 2],
        "d ranks last by both"
    );
    assert_eq!(
        select(&items, 1, |key| *key == "d"),
        [0, 2, 3],
        "d is special"
    );
}

// Given: the mixed ledger
// Then: the matrix and the daily series are the same requests again: all its cells are the
//       totals, and a series is the days of one listed model
#[test]
fn the_matrix_and_the_series_hold_the_same_requests() {
    let (requests, daily) = mixed();
    let (analysis, _) = read(&requests, &daily);
    let matrix = &analysis.matrix;
    assert_eq!(matrix.cells.len(), matrix.projects.len() * matrix.width());
    assert!(matrix.other_projects.is_empty(), "every project is a row");
    assert!(matrix.projects.contains(&UsageGroupKey::Unknown));
    assert_eq!(sum(&matrix.cells), plain(&analysis.totals));
    assert!(!analysis.model_days.is_empty());
    for series in &analysis.model_days {
        let model = analysis
            .models
            .models
            .iter()
            .find(|model| {
                model.provider == series.model.provider && model.model == series.model.model
            })
            .expect("a series is of a listed model");
        assert_eq!(
            sum(series.days.iter().map(|day| &day.totals)),
            plain(&model.totals)
        );
        assert!(series.days.windows(2).all(|pair| pair[0].day < pair[1].day));
    }
}

// Given: more projects than the matrix holds
// Then: the others are folded into the other-projects row and counted, and the sum is the same
#[test]
fn what_is_outside_the_matrix_is_folded_not_dropped() {
    let requests: Vec<UsageRequestRow> = (0..40_u64)
        .map(|n| {
            let project = format!("p{n:02}");
            request(&Row {
                day: TODAY,
                model: if n % 2 == 0 { "m-a" } else { "m-b" },
                project: Some(&project),
                thread: None,
                role: None,
                recorded_micro_usd: 100 + n,
            })
        })
        .collect();
    let (analysis, _) = read(&requests, &[]);
    let matrix = &analysis.matrix;
    assert!(matrix.projects.len() < 40);
    assert!(!matrix.other_projects.is_empty());
    assert_eq!(matrix.projects.len() as u32 + matrix.projects_omitted, 40);
    let cells = matrix.cells.iter().chain(&matrix.other_projects);
    assert_eq!(sum(cells), plain(&analysis.totals));
    analysis.validate().unwrap();
}

fn long(prefix: &str, n: usize) -> String {
    let head = format!("{prefix}{n:04}");
    let filler = FILLER.repeat(MAX_NAME_BYTES - head.len());
    format!("{head}{filler}")
}

/// The largest question the reduction can answer: the longest period of days, many more
/// projects, threads, roles, purposes and models than are listed, names at their longest, and
/// costs that rank the models differently by each basis.
fn widest_spread(spacing: i64) -> (Vec<UsageRequestRow>, Vec<UsageDailyRow>) {
    let models: Vec<String> = (0..60).map(|n| long("model", n)).collect();
    let mut requests = Vec::new();
    for back in 0..400_u32 {
        // 400 different days, as many as the wire lists, `spacing` days apart: 1 is a ledger
        // without a gap, 32 puts every day in a week and a month of its own.
        let day = day_label(day_number("2026-01-07").unwrap() - spacing * i64::from(back));
        for (index, model) in models.iter().enumerate() {
            let n = (back as usize * 7 + index) % 100;
            let mut one = request(&Row {
                day: &day,
                model,
                project: None,
                thread: None,
                role: None,
                recorded_micro_usd: 1_000 + ((index * 37) % 61) as u64 * 1_000,
            });
            // Every request is a distinct scatter point of the widest width, so that the
            // percentiles of the days and of the groups, and the 2,000 points, are all at
            // their longest.
            one.record.request_id = format!("request-{back}-{index}");
            one.record.ttft_ms = Some(4_000_000_000 + (back as u64 * 61 + index as u64) % 100_000);
            one.record.duration_ms = 4_200_000_000 + (back as u64 * 59 + index as u64) % 90_000;
            one.project_id = Some(long("project", n));
            one.thread_id = Some(long("thread", n));
            one.record.role = Some(long("role", n));
            one.record.purpose = Some(long("purpose", n));
            one.record.profile = Some("main".into());
            one.record.input_tokens = 10_000_000_000 + ((index * 53) % 59) as u64 * 100_000_000;
            one.record.output_tokens = 1_000_000_000;
            one.record.cache_read_tokens = 4_000_000_000;
            one.record.model = if index % 2 == 0 {
                "m-a".into()
            } else {
                "m-b".into()
            };
            one.record.model.push_str(&model[..MAX_NAME_BYTES - 3]);
            requests.push(one);
        }
    }
    (requests, Vec::new())
}

// Given: the widest question, over 400 consecutive days and over 400 days a month apart / When: its
//       answer is framed as the core sends it
// Then: it fits the default frame, so no client is disconnected by a large ledger. It has the
//       full scatter (2,000 points), a percentile entry for each of 400 days, a week and a month
//       entry for each listed row (400 each when no two days share one), every listed group,
//       names of the full 256 bytes, and durations as long as the first-token times.
#[test]
fn the_widest_answer_fits_one_wire_frame() {
    for spacing in [1, 32] {
        let bytes = widest_frame_bytes(spacing);
        eprintln!("WIDEST spacing {spacing}: {bytes} bytes");
    }
}

fn widest_frame_bytes(spacing: i64) -> usize {
    use workbench_protocol::{
        envelope::{ReplyEnvelope, ReplyPayload, ReplyResult, ServerFrame},
        framing::encode_frame,
        ids::RequestId,
        limits::DEFAULT_FRAME_BYTES,
        namespaces::diagnostics::{DiagnosticsReply, ReadOutcome},
        operation::{OperationState, OperationView},
        queries::QueryReply,
        wire::Revision,
    };
    let (requests, daily) = widest_spread(spacing);
    let analysis = analyse(
        UsageRange::AllTime,
        "2024-01-01",
        "2026-01-07",
        (&requests, &daily),
        &pricing(),
        &Resolved::all(),
    );
    analysis.validate().unwrap();
    assert_eq!(analysis.latency.scatter.len(), MAX_LATENCY_POINTS);
    assert_eq!(analysis.days.len(), 400);
    assert_eq!(analysis.latency.days.len(), 400);
    if spacing == 1 {
        // 400 consecutive days: 58 or 59 weeks and 14 months.
        assert!((58..=59).contains(&analysis.latency.weeks.len()));
        assert_eq!(analysis.latency.months.len(), 14);
    } else {
        assert_eq!(analysis.latency.weeks.len(), 400);
        assert_eq!(analysis.latency.months.len(), 400);
    }
    assert!(analysis.latency.weeks.iter().all(Option::is_some));
    assert!(analysis.latency.period.is_some());
    for dimension in [
        &analysis.providers,
        &analysis.projects,
        &analysis.threads,
        &analysis.roles,
        &analysis.purposes,
    ] {
        assert_eq!(dimension.ttft.len(), dimension.groups.len());
    }
    assert_eq!(analysis.models.ttft.len(), analysis.models.models.len());
    let frame = ServerFrame::Reply(ReplyEnvelope {
        request_id: RequestId::new("request").unwrap(),
        result: ReplyResult::Success(ReplyPayload::Query(QueryReply::Diagnostics(
            DiagnosticsReply::UsageAnalysis(Box::new(ReadOutcome {
                operation: OperationView {
                    operation_id: workbench_protocol::ids::OperationId::new("operation").unwrap(),
                    state: OperationState::Ready,
                    revision: Revision(1),
                    result: None,
                },
                data: Some(analysis),
            })),
        ))),
    });
    let framed =
        encode_frame(&frame, DEFAULT_FRAME_BYTES).expect("the widest analysis fits one frame");
    framed.len()
}

fn analysed_all(requests: &[UsageRequestRow]) -> UsageAnalysis {
    read(requests, &[]).0
}

// Given: detail on both sides of a thread's window, which is the last 90 local days (today
//        2026-01-07, so from 2025-10-10) / When: it is analysed with no thread filter
// Then: the day before the window is counted but belongs to no named thread, the first day of
//       the window and today belong to theirs
#[test]
fn a_named_thread_owns_the_detail_from_the_first_day_of_its_window() {
    let row = |day, thread| {
        request(&Row {
            day,
            model: "m-a",
            project: Some("p1"),
            thread: Some(thread),
            role: None,
            recorded_micro_usd: 1_000,
        })
    };
    let analysis = analysed_all(&[
        row("2025-10-09", "t-old"),
        row("2025-10-10", "t-edge"),
        row(TODAY, "t-new"),
    ]);
    assert_eq!(analysis.totals.requests, 3);
    let requests_of = |key: UsageGroupKey| {
        analysis
            .threads
            .groups
            .iter()
            .find(|group| group.key == key)
            .map(|group| group.totals.requests)
    };
    let named = |name: &str| UsageGroupKey::Value(name.to_owned());
    assert_eq!(requests_of(UsageGroupKey::RolledUp), Some(1));
    assert_eq!(requests_of(named("t-old")), None);
    assert_eq!(requests_of(named("t-edge")), Some(1));
    assert_eq!(requests_of(named("t-new")), Some(1));
    assert_eq!(requests_of(UsageGroupKey::Unknown), None);
    adds_up(&analysis.threads, &analysis.totals);
}

// Given: 150 days of usage whose dearest model was used only in the oldest 30
// When: it is analysed
// Then: the series cover the newest 120 days and say where they start, they are ranked over
//       those days (the old model is not among them), and the days still list all 150
#[test]
fn the_series_cover_the_newest_days_and_lead_by_what_those_days_hold() {
    let today = day_number(TODAY).unwrap();
    let mut requests = Vec::new();
    for back in 0..150 {
        let day = day_label(today - back);
        let row = |model, cost| {
            request(&Row {
                day: &day,
                model,
                project: None,
                thread: None,
                role: None,
                recorded_micro_usd: cost,
            })
        };
        requests.push(row("m-a", 1_000));
        if back < 120 {
            requests.push(row("m-b", 2_000));
        } else {
            requests.push(row("m-old", 1_000_000));
        }
    }
    let analysis = analysed_all(&requests);
    assert_eq!(analysis.days.len(), 150);
    assert_eq!(analysis.model_days_from, day_label(today - 119));
    let listed: Vec<&str> = analysis
        .model_days
        .iter()
        .map(|series| series.model.model.as_str())
        .collect();
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed.contains(&"m-a") && listed.contains(&"m-b"));
    for series in &analysis.model_days {
        assert_eq!(series.days.len(), 120);
        assert!(
            series
                .days
                .iter()
                .all(|day| day.day >= analysis.model_days_from)
        );
    }
    analysis.validate().unwrap();
}

fn timed(id: &str, day: &str, model: &str, ttft: Option<u64>, duration: u64) -> UsageRequestRow {
    let mut one = request(&Row {
        day,
        model,
        project: Some("p1"),
        thread: Some("t1"),
        role: Some("worker"),
        recorded_micro_usd: 1_000,
    });
    one.record.request_id = id.into();
    one.record.ttft_ms = ttft;
    one.record.duration_ms = duration;
    one
}

fn quantiles_of(samples: u32, p50_ms: u32, p95_ms: u32) -> TtftQuantiles {
    TtftQuantiles {
        samples,
        p50_ms,
        p95_ms,
    }
}

// Given: a calm day of 100 requests and a bad day of 10 slow ones
// When: it is analysed
// Then: each day has its own nearest-rank percentiles, the period's p95 is the 105th of all 110
//       requests (a slow one), not the average of the two daily p95s, and the daily rows
//       (which keep no request) add nothing to the sample count
#[test]
fn the_period_percentile_is_ranked_over_all_requests_not_averaged_from_the_days() {
    let mut requests: Vec<UsageRequestRow> = (1..=100)
        .map(|n| timed(&format!("calm-{n}"), "2026-01-06", "m-a", Some(n), 1_000))
        .collect();
    requests.extend((0..10).map(|n| {
        timed(
            &format!("bad-{n}"),
            "2026-01-07",
            "m-a",
            Some(10_000 + n),
            20_000,
        )
    }));
    let daily = [rolled_up("2026-01-02", "m-a", Some("p1"), Some("worker"))];
    let (analysis, _) = read(&requests, &daily);
    let latency = &analysis.latency;
    assert_eq!(
        latency.days,
        vec![
            UsageDayLatency {
                day: "2026-01-06".into(),
                ttft: quantiles_of(100, 50, 95),
            },
            UsageDayLatency {
                day: "2026-01-07".into(),
                ttft: quantiles_of(10, 10_004, 10_009),
            },
        ],
        "the rolled-up day has no request to rank"
    );
    // Of the sorted 110 values, rank 105 (= ceil(0.95 * 110)) is the 5th slow request.
    assert_eq!(latency.period, Some(quantiles_of(110, 55, 10_004)));
    let average_of_days = (95 + 10_009) / 2;
    assert_ne!(latency.period.unwrap().p95_ms, average_of_days);
    assert_eq!(
        analysis.totals.ttft_count,
        110 + 10,
        "the observation count includes the rolled-up day; the percentile sample does not"
    );
    analysis.validate().unwrap();
}

// Given: requests over two weeks that share a month (the first week starts on a Monday, the last
//        day of the second is a Sunday of the next month), 100 calm and 10 slow ones in the first
// When: it is analysed
// Then: a week (from Monday) and a month have the nearest-rank p95 of all their own requests,
//       which differs from the daily p95s (never a mean of them), one entry for each week and
//       month the listed days fall in, in ascending order, and a single request is its own
//       percentile
#[test]
fn a_week_and_a_month_are_ranked_over_their_own_requests() {
    let mut requests: Vec<UsageRequestRow> = (1..=100)
        .map(|n| timed(&format!("calm-{n}"), "2026-01-06", "m-a", Some(n), 1_000))
        .collect();
    requests.extend((0..10).map(|n| {
        timed(
            &format!("bad-{n}"),
            "2026-01-07",
            "m-a",
            Some(10_000 + n),
            20_000,
        )
    }));
    requests.push(timed("monday", "2026-01-12", "m-a", Some(7), 100));
    requests.push(timed("saturday", "2026-01-31", "m-a", Some(9), 100));
    requests.push(timed("sunday", "2026-02-01", "m-a", Some(11), 100));
    let (analysis, _) = read(&requests, &[]);
    let latency = &analysis.latency;
    // Rank 105 of the first week's 110 values is the 5th slow request, whatever the days say.
    // The weeks start on 2026-01-05, 01-12 and 01-26 (the 1st of February is a Sunday).
    assert_eq!(latency.weeks, vec![Some(10_004), Some(7), Some(11)]);
    // January: 112 values, rank 107 is again the 5th slow request; February is one request.
    assert_eq!(latency.months, vec![Some(10_004), Some(11)]);
    let days: Vec<(&str, u32)> = latency
        .days
        .iter()
        .map(|day| (day.day.as_str(), day.ttft.p95_ms))
        .collect();
    assert_eq!(days[..2], [("2026-01-06", 95), ("2026-01-07", 10_009)]);
    assert_ne!(latency.weeks[0], Some((95 + 10_009) / 2));
    analysis.validate().unwrap();
}

/// The nearest-rank percentile written out again, so that the host is not checked against itself.
fn rank(values: &mut [u32], percent: usize) -> u32 {
    values.sort_unstable();
    let rank = (percent * values.len()).div_ceil(100).max(1);
    values[rank - 1]
}

// Given: 90 consecutive weeks (about 21 months, more than the 64 weeks and 18 months an earlier
//        cap listed), one request on the Monday of each, whose first-token times are all
//        different; some weeks have only a rolled-up day, some only requests that observed
//        nothing, one a first-token time of 0 ms
// When: it is analysed
// Then: every week and every month down to the oldest has its own p95 in the ascending order
//       of the list, a week that nothing could be ranked in is null (never its neighbour's
//       value), and 0 ms is a value
#[test]
fn every_week_and_month_of_a_long_period_has_its_own_p95_down_to_the_oldest() {
    const WEEKS: i64 = 90;
    let first = day_number("2024-06-03").unwrap();
    assert_eq!(
        (first + 3).rem_euclid(7),
        0,
        "2024-06-03 is a Monday, so the fixture starts one"
    );
    let mut requests = Vec::new();
    let mut daily = Vec::new();
    let mut expected_weeks = Vec::new();
    let mut by_month: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for week in 0..WEEKS {
        let day = day_label(first + 7 * week);
        let ttft: Option<u64> = match week % 10 {
            3 => {
                daily.push(rolled_up(&day, "m-a", Some("p1"), Some("worker")));
                None
            }
            7 => {
                requests.push(timed(&format!("quiet-{week}"), &day, "m-a", None, 500));
                None
            }
            _ if week == 5 => Some(0),
            _ => Some(1_000 + week as u64),
        };
        if week % 10 != 3 && week % 10 != 7 {
            requests.push(timed(&format!("w-{week}"), &day, "m-a", ttft, 500));
        }
        expected_weeks.push(ttft.map(|ttft| ttft as u32));
        if let Some(ttft) = ttft {
            by_month
                .entry(format!("{}-01", &day[..7]))
                .or_default()
                .push(ttft as u32);
        }
    }
    let analysis = analyse(
        UsageRange::AllTime,
        "2024-01-01",
        "2026-01-07",
        (&requests, &daily),
        &pricing(),
        &Resolved::all(),
    );
    analysis.validate().unwrap();
    assert_eq!(analysis.latency.weeks, expected_weeks);
    assert!(analysis.latency.weeks.len() > 64);
    assert_eq!(analysis.latency.weeks[0], Some(1_000), "the oldest week");
    assert_eq!(analysis.latency.weeks[5], Some(0), "0 ms is a value");
    assert_eq!(
        analysis.latency.weeks[3], None,
        "a rolled-up day is not ranked"
    );
    assert_eq!(analysis.latency.weeks[7], None, "nothing was observed");
    let months: Vec<Option<u32>> = {
        let starts = workbench_protocol::namespaces::diagnostics::span_starts(
            analysis.days.iter().map(|day| day.day.as_str()),
        )
        .unwrap()
        .1;
        starts
            .iter()
            .map(|start| by_month.get_mut(start).map(|values| rank(values, 95)))
            .collect()
    };
    assert!(months.len() > 18);
    assert_eq!(analysis.latency.months, months);
}

// Given: 401 consecutive days, the oldest of which is outside the 400 the answer lists but falls
//        in the same week and the same month as the first listed day, with a slow first-token
//        time (and one more slow day at the end of that month)
// Then: the oldest listed week and month do not rank that day: their p95 is that of the listed
//       days alone
#[test]
fn a_day_outside_the_listed_window_is_not_ranked_in_the_oldest_week_or_month() {
    let today = day_number("2026-01-07").unwrap();
    let outside = day_label(today - 400);
    assert_eq!(outside, "2024-12-03");
    let requests: Vec<UsageRequestRow> = (0..=400)
        .map(|back| {
            let day = day_label(today - back);
            let ttft = match day.as_str() {
                "2024-12-03" => 900_000,
                "2024-12-31" => 800_000,
                _ => 100,
            };
            timed(&format!("d-{back}"), &day, "m-a", Some(ttft), 500)
        })
        .collect();
    let analysis = analyse(
        UsageRange::AllTime,
        "2024-01-01",
        "2026-01-07",
        (&requests, &[]),
        &pricing(),
        &Resolved::all(),
    );
    analysis.validate().unwrap();
    assert_eq!(analysis.days.len(), 400);
    assert_eq!(analysis.days[0].day, "2024-12-04", "the first listed day");
    // The week of Monday 2024-12-02 lists 12-04 ... 12-08, which are five requests of 100 ms:
    // with the outside day it would be 6 values and the p95 the slow one.
    assert_eq!(analysis.latency.weeks[0], Some(100));
    // December 2024 lists 12-04 ... 12-31: 28 values with one slow day at the top, so rank 27 is
    // 100 ms; with the outside day the two slow days would take ranks 28 and 29.
    assert_eq!(analysis.latency.months[0], Some(100));
    assert_eq!(analysis.latency.days.len(), 400);
    // The daily list is over the listed days too: 400 requests, not 401.
    let samples: u32 = analysis.latency.days.iter().map(|d| d.ttft.samples).sum();
    assert_eq!(samples, 400);
}

// Given: a ledger spread so that no two of its 400 listed days share a week or a month
// Then: the list holds one entry for each of the 400 weeks and 400 months (a count that no
//       reasonable cap covers), all ranked
#[test]
fn a_ledger_with_gaps_has_a_week_and_a_month_entry_for_every_listed_row() {
    let (requests, daily) = widest_spread(32);
    let analysis = analyse(
        UsageRange::AllTime,
        "2024-01-01",
        "2026-01-07",
        (&requests, &daily),
        &pricing(),
        &Resolved::all(),
    );
    analysis.validate().unwrap();
    assert_eq!(analysis.days.len(), 400);
    assert_eq!(analysis.latency.weeks.len(), 400);
    assert_eq!(analysis.latency.months.len(), 400);
    assert!(analysis.latency.weeks.iter().all(Option::is_some));
    assert!(analysis.latency.months.iter().all(Option::is_some));
}

// Given: requests that observed no first-token time, and one that did
// Then: without an observation there is no percentile (not zero), and with one that single
//       observation is every percentile
#[test]
fn no_observation_has_no_percentile_and_one_is_all_of_them() {
    let none = analysed_all(&[
        timed("a", TODAY, "m-a", None, 500),
        timed("b", TODAY, "m-a", None, 700),
    ]);
    assert_eq!(none.latency.period, None);
    assert!(none.latency.days.is_empty());
    assert_eq!(
        (none.latency.weeks.clone(), none.latency.months.clone()),
        (vec![None], vec![None]),
        "the one listed day has a week and a month, and nothing in them was ranked"
    );
    assert!(
        none.providers.ttft.is_empty() && none.models.ttft.is_empty(),
        "no list of nones when nothing was observed"
    );
    assert_eq!(none.latency.scatter_population, 0);
    assert!(none.latency.scatter.is_empty());
    assert_eq!(none.totals.ttft_count, 0);
    none.validate().unwrap();

    let one = analysed_all(&[
        timed("a", TODAY, "m-a", None, 500),
        timed("b", TODAY, "m-a", Some(730), 900),
    ]);
    assert_eq!(one.latency.period, Some(quantiles_of(1, 730, 730)));
    assert_eq!(one.latency.days.len(), 1);
    assert_eq!(one.latency.scatter, vec![LatencyPoint(730, 900)]);
    one.validate().unwrap();
}

// Given: two models with different first-token times, one of them with no observation at all
// Then: every listed group has the percentiles of its own requests, in the order of the list,
//       and the group without one has none
#[test]
fn a_group_has_the_percentiles_of_its_own_requests_in_the_order_it_is_listed() {
    let mut requests: Vec<UsageRequestRow> = (1..=20)
        .map(|n| timed(&format!("a-{n}"), TODAY, "m-a", Some(n * 10), 1_000))
        .collect();
    requests.extend((1..=4).map(|n| timed(&format!("b-{n}"), TODAY, "m-b", None, 1_000)));
    let analysis = analysed_all(&requests);
    assert_eq!(analysis.models.ttft.len(), analysis.models.models.len());
    for (model, ttft) in analysis.models.models.iter().zip(&analysis.models.ttft) {
        let expected = (model.model == "m-a").then(|| quantiles_of(20, 100, 190));
        assert_eq!(*ttft, expected, "{}", model.model);
    }
    for dimension in [
        &analysis.providers,
        &analysis.projects,
        &analysis.threads,
        &analysis.roles,
    ] {
        assert_eq!(dimension.ttft, vec![Some(quantiles_of(20, 100, 190))]);
    }
    analysis.validate().unwrap();
}

// Given: more qualifying requests than the scatter holds
// Then: it holds exactly the bound, says how many qualified, is the same set whichever order
//       the rows were read in, and a request without a duration is not a point; the percentiles
//       still rank every request, not the drawn ones
#[test]
fn the_scatter_is_bounded_deterministic_and_does_not_decide_the_percentiles() {
    let total = 3 * MAX_LATENCY_POINTS as u64 + 5;
    let mut requests: Vec<UsageRequestRow> = (1..=total)
        .map(|n| timed(&format!("r-{n}"), TODAY, "m-a", Some(n), n + 10))
        .collect();
    requests.push(timed("no-duration", TODAY, "m-a", Some(5), 0));
    let forward = analysed_all(&requests);
    requests.reverse();
    let backward = analysed_all(&requests);
    let latency = &forward.latency;
    assert_eq!(latency.scatter_population as u64, total);
    assert_eq!(latency.scatter.len(), MAX_LATENCY_POINTS);
    assert_eq!(latency.scatter, backward.latency.scatter);
    assert!(
        latency
            .scatter
            .windows(2)
            .all(|pair| pair[0].0 <= pair[1].0),
        "ascending"
    );
    assert!(latency.scatter.iter().all(|point| point.1 == point.0 + 10));
    assert_eq!(latency.period.unwrap().samples as u64, total + 1);
    assert_eq!(latency.period, backward.latency.period);
    // Nearest rank over all of them: ceil(0.95 * 6006) = 5706, and the lone 5 ms request
    // (no duration) is the smallest value, so it shifts every rank by one.
    assert_eq!(latency.period.unwrap().p95_ms as u64, 5_706 - 1);
    forward.validate().unwrap();
}

// Given: retained requests only / Then: the percentiles rank exactly the requests whose
// first-token time the totals count, so the figures describe the same population
#[test]
fn the_ranked_requests_are_the_ones_the_totals_count() {
    let (requests, _) = mixed();
    let (analysis, _) = read(&requests, &[]);
    assert_eq!(
        u64::from(analysis.latency.period.unwrap().samples),
        analysis.totals.ttft_count
    );
}
