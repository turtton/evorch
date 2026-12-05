//! The analysis against the summary: every dimension is the same requests, so each adds up
//! to the same totals, on both costs, and what no dimension may drop is kept.
use super::*;
use crate::areas::diagnostics::{UsageSummary, reduce};
use config::{ModelEntryConfig, ProviderProfileConfig};
use storage::usage::{UsageRequestRecord, UsageStatus};
use workbench_protocol::namespaces::diagnostics::{CurrentCost, MAX_ANALYSIS_GROUPS};

const TODAY: &str = "2026-01-07";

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
    format!("{prefix}{n:04}{}", "x".repeat(240))
}

/// The largest question the reduction can answer: the longest period of days, many more
/// projects, threads, roles, purposes and models than are listed, names at their longest, and
/// costs that rank the models differently by each basis.
fn widest() -> (Vec<UsageRequestRow>, Vec<UsageDailyRow>) {
    let models: Vec<String> = (0..60).map(|n| long("model", n)).collect();
    let mut requests = Vec::new();
    for back in 0..400_u32 {
        let day = format!("2025-{:02}-{:02}", 1 + back / 28 % 12, 1 + back % 28);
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
            one.record.model.push_str(&model[..200]);
            requests.push(one);
        }
    }
    (requests, Vec::new())
}

// Given: the widest question / When: its answer is framed as the core sends it
// Then: it fits the default frame, so no client is disconnected by a large ledger
#[test]
fn the_widest_answer_fits_one_wire_frame() {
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
    let (requests, daily) = widest();
    let analysis = analyse(
        UsageRange::AllTime,
        "2024-01-01",
        "2026-01-07",
        (&requests, &daily),
        &pricing(),
        &Resolved::all(),
    );
    analysis.validate().unwrap();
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
    encode_frame(&frame, DEFAULT_FRAME_BYTES).expect("the widest analysis fits one frame");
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
