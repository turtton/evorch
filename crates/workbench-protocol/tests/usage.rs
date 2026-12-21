//! The bounds of the scoped and live usage vocabulary (ADR 0045 E4).
use workbench_protocol::{
    events::UiEvent,
    handshake::{Capability, WireLimits},
    ids::{OperationId, RunId, ThreadId},
    namespaces::diagnostics::{
        DiagnosticsEvent, DiagnosticsQuery, DiagnosticsReply, GetLiveUsage, GetRunUsage,
        GetThreadUsage, LIVE_USAGE_MINUTES, LiveUsage, MAX_ANALYSIS_SERIES_DAYS,
        MAX_QUOTA_WINDOW_USAGES, MAX_USAGE_CHANGED_RUNS, QuotaWindowUsage, ReadOutcome,
        UsageChange, UsageDay, UsageFilter, UsageModelDays, UsageModelRef, UsageRange, UsageTotals,
    },
    operation::{OperationState, OperationView},
    wire::Revision,
};

fn live() -> LiveUsage {
    LiveUsage {
        as_of_ms: 1_700_000_000_000,
        minutes: vec![UsageTotals::default(); LIVE_USAGE_MINUTES],
        local_day: "2026-01-07".into(),
        day_start_ms: 1_699_999_000_000,
        day_end_ms: 1_700_085_400_000,
        today: UsageTotals::default(),
        month: UsageTotals::default(),
        quota_windows: Vec::new(),
    }
}

fn change(runs: usize, all_runs: bool) -> UsageChange {
    UsageChange {
        runs: (0..runs)
            .map(|index| RunId::new(format!("run-{index}")).unwrap())
            .collect(),
        all_runs,
    }
}

#[test]
fn a_live_usage_holds_one_bucket_per_minute_of_the_window() {
    live().validate().unwrap();
    for len in [0, LIVE_USAGE_MINUTES - 1, LIVE_USAGE_MINUTES + 1] {
        let mut usage = live();
        usage.minutes = vec![UsageTotals::default(); len];
        assert!(usage.validate().is_err(), "{len} buckets");
    }
}

#[test]
fn a_live_usage_names_a_day_that_has_a_length_and_bounded_quota_windows() {
    let mut usage = live();
    usage.day_end_ms = usage.day_start_ms;
    assert!(usage.validate().is_err());

    let window = |index: usize| QuotaWindowUsage {
        profile: format!("profile-{index}"),
        window: "5h".into(),
        totals: UsageTotals::default(),
        incomplete: false,
    };
    let mut usage = live();
    usage.quota_windows = (0..MAX_QUOTA_WINDOW_USAGES).map(window).collect();
    usage.validate().unwrap();
    usage.quota_windows.push(window(MAX_QUOTA_WINDOW_USAGES));
    assert!(usage.validate().is_err());

    let mut usage = live();
    usage.quota_windows = vec![window(0)];
    usage.quota_windows[0].profile.clear();
    assert!(usage.validate().is_err());
}

#[test]
fn a_usage_change_names_its_runs_or_says_that_all_changed() {
    change(1, false).validate().unwrap();
    change(MAX_USAGE_CHANGED_RUNS, false).validate().unwrap();
    change(0, true).validate().unwrap();
    for bad in [
        change(MAX_USAGE_CHANGED_RUNS + 1, false),
        change(0, false),
        change(2, true),
    ] {
        assert!(bad.validate().is_err(), "{bad:?}");
        assert!(
            DiagnosticsEvent::UsageChanged {
                change: bad.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            UiEvent::Diagnostics(DiagnosticsEvent::UsageChanged { change: bad })
                .validate()
                .is_err()
        );
    }
}

#[test]
fn the_usage_queries_are_plain_queries_and_data_only_comes_from_a_ready_operation() {
    let id = OperationId::new("op-1").unwrap();
    for query in [
        DiagnosticsQuery::GetThreadUsage(GetThreadUsage {
            operation_id: id.clone(),
            thread: ThreadId::new("thr-1").unwrap(),
        }),
        DiagnosticsQuery::GetRunUsage(GetRunUsage {
            operation_id: id.clone(),
            run: RunId::new("run-1").unwrap(),
        }),
        DiagnosticsQuery::GetLiveUsage(GetLiveUsage {
            operation_id: id.clone(),
            range: UsageRange::Last7Days,
            filter: UsageFilter::default(),
        }),
    ] {
        assert_eq!(query.required_capability(), Capability::Queries);
        query.validate(&WireLimits::default()).unwrap();
    }

    let outcome = |state| ReadOutcome {
        operation: OperationView {
            operation_id: id.clone(),
            state,
            revision: Revision(1),
            result: None,
        },
        data: Some(live()),
    };
    DiagnosticsReply::LiveUsage(Box::new(outcome(OperationState::Ready)))
        .validate(&WireLimits::default())
        .unwrap();
    assert!(
        DiagnosticsReply::LiveUsage(Box::new(outcome(OperationState::Pending)))
            .validate(&WireLimits::default())
            .is_err()
    );
    let mut invalid = outcome(OperationState::Ready);
    invalid.data.as_mut().unwrap().minutes.clear();
    assert!(
        DiagnosticsReply::LiveUsage(Box::new(invalid))
            .validate(&WireLimits::default())
            .is_err()
    );
}

#[test]
fn the_wall_time_of_a_thread_and_a_run_is_required_and_nothing_else_is_accepted() {
    use serde_json::json;
    use workbench_protocol::namespaces::diagnostics::{RunUsage, ThreadUsage};

    let value = json!({"totals": {"requests": 0, "failed": 0, "input_tokens": 0,
        "output_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0,
        "reasoning_tokens": 0, "recorded_cost_micro_usd": 0, "unpriced_tokens": 0,
        "unreported_requests": 0}, "incomplete": false});
    let run = json!({"run": "run-1", "total": value, "latest": {}, "average": {},
        "wall_ms": 5_000, "running": true});
    let decoded: RunUsage = serde_json::from_value(run.clone()).unwrap();
    assert_eq!((decoded.wall_ms, decoded.running), (5_000, true));
    let thread = json!({"thread": "thr-1", "total": value, "conversation": value,
        "current_root_latest": null, "conversation_average": {},
        "lanes": {"lanes": 0, "total": value}, "wall_ms": 0, "running": false});
    let decoded: ThreadUsage = serde_json::from_value(thread.clone()).unwrap();
    assert_eq!((decoded.wall_ms, decoded.running), (0, false));

    // A value without either field, from a core of an earlier version, does not decode.
    for field in ["wall_ms", "running"] {
        let mut broken = run.clone();
        broken.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<RunUsage>(broken).is_err(),
            "{field} is required of a run"
        );
        let mut broken = thread.clone();
        broken.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<ThreadUsage>(broken).is_err(),
            "{field} is required of a thread"
        );
    }
}

#[test]
fn a_usage_filter_is_omitted_when_empty_and_its_words_are_bounded_lines() {
    use serde_json::json;
    use workbench_protocol::namespaces::diagnostics::{
        GetUsageSummary, MAX_USAGE_FACETS, UsageFacets, UsageModelRef,
    };

    let ask = |filter: UsageFilter| GetUsageSummary {
        operation_id: OperationId::new("op-1").unwrap(),
        range: UsageRange::Last7Days,
        filter,
    };
    let wire = serde_json::to_value(ask(UsageFilter::default())).unwrap();
    assert!(
        wire.get("filter").is_none(),
        "an empty filter is not sent: {wire}"
    );
    let decoded: GetUsageSummary = serde_json::from_value(json!({
        "operation_id": "op-1", "range": "today"}))
    .unwrap();
    assert!(
        decoded.filter.is_empty(),
        "a question without a filter counts everything"
    );

    let words = |filter: UsageFilter| {
        DiagnosticsQuery::GetUsageSummary(ask(filter)).validate(&WireLimits::default())
    };
    let named = |value: &str| UsageFilter {
        model: Some(value.into()),
        ..UsageFilter::default()
    };
    words(named("claude-opus")).unwrap();
    assert!(words(named("")).is_err(), "an empty word names nothing");
    assert!(words(named("two\nlines")).is_err());
    assert!(words(named(&"m".repeat(10_000))).is_err());
    assert!(
        serde_json::from_value::<UsageFilter>(json!({"thread": ""})).is_err(),
        "an id is an id"
    );
    assert!(serde_json::from_value::<UsageFilter>(json!({"team": "x"})).is_err());

    let facets = |models: usize| UsageFacets {
        models: (0..models)
            .map(|index| UsageModelRef {
                provider: "p".into(),
                model: format!("m{index}"),
            })
            .collect(),
        ..UsageFacets::default()
    };
    facets(MAX_USAGE_FACETS).validate().unwrap();
    assert!(facets(MAX_USAGE_FACETS + 1).validate().is_err());
}

#[test]
fn a_request_page_is_bounded_and_its_ask_defaults_to_the_first_page_of_every_request() {
    use serde_json::json;
    use workbench_protocol::{
        limits::MAX_PAGE_SIZE,
        namespaces::diagnostics::{
            GetUsageRequests, UsageRequestEvent, UsageRequestPage, UsageRequestStatus,
        },
    };

    let decoded: GetUsageRequests = serde_json::from_value(json!({
        "operation_id": "op-1", "range": "today"}))
    .unwrap();
    assert_eq!(decoded.status, UsageRequestStatus::All);
    assert!(decoded.run.is_none() && decoded.filter.is_empty());
    assert!(decoded.page.cursor.is_none());
    let wire = serde_json::to_value(&decoded).unwrap();
    assert!(wire.get("filter").is_none() && wire.get("run").is_none());

    let ask = |page: serde_json::Value| {
        let get: GetUsageRequests = serde_json::from_value(json!({
            "operation_id": "op-1", "range": "today", "page": page}))
        .unwrap();
        DiagnosticsQuery::ListUsageRequests(get).validate(&WireLimits::default())
    };
    ask(json!({"limit": MAX_PAGE_SIZE})).unwrap();
    assert!(ask(json!({"limit": 0})).is_err());
    assert!(ask(json!({"limit": MAX_PAGE_SIZE + 1})).is_err());

    let event = || -> UsageRequestEvent {
        serde_json::from_value(json!({
            "request_id": "req-1", "at_ms": 1, "local_time": "2026-01-07 12:00:00",
            "provider": "openai", "model": "gpt", "failed": false, "usage_reported": true,
            "duration_ms": 10,
            "usage": {"requests": 1, "failed": 0, "input_tokens": 1, "output_tokens": 1,
                "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
                "recorded_cost_micro_usd": 0, "unpriced_tokens": 0, "unreported_requests": 0}}))
        .unwrap()
    };
    let page = |items: Vec<UsageRequestEvent>| UsageRequestPage {
        items,
        next_cursor: None,
    };
    page(vec![event(); MAX_PAGE_SIZE as usize])
        .validate()
        .unwrap();
    assert!(
        page(vec![event(); MAX_PAGE_SIZE as usize + 1])
            .validate()
            .is_err()
    );
    let mut long = event();
    long.model = "m".repeat(10_000);
    assert!(page(vec![long]).validate().is_err());
    let mut multiline = event();
    multiline.failure = Some("two\nlines".into());
    assert!(page(vec![multiline]).validate().is_err());
}

#[test]
fn an_analysis_is_bounded_and_its_matrix_keeps_its_shape() {
    use serde_json::json;
    use workbench_protocol::namespaces::diagnostics::{
        GetUsageAnalysis, MAX_ANALYSIS_GROUPS, UsageAnalysis, UsageGroup, UsageGroupKey,
    };

    let decoded: GetUsageAnalysis =
        serde_json::from_value(json!({"operation_id": "op-1", "range": "today"})).unwrap();
    assert!(decoded.filter.is_empty());
    assert!(
        serde_json::to_value(&decoded)
            .unwrap()
            .get("filter")
            .is_none()
    );
    let bad_filter: GetUsageAnalysis = serde_json::from_value(
        json!({"operation_id": "op-1", "range": "today", "filter": {"role": "two\nlines"}}),
    )
    .unwrap();
    assert!(
        DiagnosticsQuery::GetUsageAnalysis(bad_filter)
            .validate(&WireLimits::default())
            .is_err()
    );

    let totals = json!({"requests": 0, "failed": 0, "input_tokens": 0, "output_tokens": 0,
        "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
        "recorded_cost_micro_usd": 0, "unpriced_tokens": 0, "unreported_requests": 0});
    let groups = json!({"groups": [], "omitted": 0, "omitted_totals": totals});
    let analysis = || -> UsageAnalysis {
        serde_json::from_value(json!({
            "range": "today", "from_day": "2026-01-07", "to_day": "2026-01-07",
            "totals": totals, "days": [], "days_omitted": 0,
            "providers": groups, "projects": groups, "threads": groups, "roles": groups,
            "purposes": groups,
            "models": {"models": [], "omitted": 0, "omitted_totals": totals},
            "model_days": [], "model_days_from": "",
            "latency": {"period": null, "days": [], "weeks": [], "months": [],
                "scatter_population": 0, "scatter": []},
            "matrix": {"projects": ["unknown"], "models": [],
                "cells": [totals], "other_projects": [],
                "projects_omitted": 0, "models_omitted": 0}}))
        .unwrap()
    };
    analysis().validate().unwrap();

    let mut ragged = analysis();
    ragged.matrix.cells.clear();
    assert!(
        ragged.validate().is_err(),
        "a row has a cell per column and one more"
    );
    let mut other = analysis();
    other.matrix.other_projects = vec![other.totals.clone(), other.totals.clone()];
    assert!(
        other.validate().is_err(),
        "the other-projects row is as wide as a row"
    );

    let group = |key| UsageGroup {
        key,
        totals: analysis().totals,
    };
    let mut crowded = analysis();
    crowded.threads.groups = vec![group(UsageGroupKey::Unknown); MAX_ANALYSIS_GROUPS];
    crowded.validate().unwrap();
    crowded.threads.groups.push(group(UsageGroupKey::RolledUp));
    assert!(crowded.validate().is_err());
    let mut windowed = analysis();
    windowed.model_days = vec![UsageModelDays {
        model: UsageModelRef {
            provider: "p".into(),
            model: "m".into(),
        },
        days: vec![
            UsageDay {
                day: "2026-01-07".into(),
                totals: analysis().totals,
            };
            MAX_ANALYSIS_SERIES_DAYS
        ],
    }];
    windowed.validate().unwrap();
    let one_more = windowed.model_days[0].days[0].clone();
    windowed.model_days[0].days.push(one_more);
    assert!(
        windowed.validate().is_err(),
        "a series covers a bounded window, so that the answer fits one frame"
    );
    let mut long = analysis();
    long.projects.groups = vec![group(UsageGroupKey::Value("p".repeat(10_000)))];
    assert!(long.validate().is_err());
}

#[test]
fn the_latency_of_an_analysis_keeps_its_shape_and_its_bounds() {
    use serde_json::json;
    use workbench_protocol::namespaces::diagnostics::{
        LatencyPoint, MAX_LATENCY_POINTS, TtftQuantiles, UsageAnalysis, UsageDayLatency,
    };

    let totals = json!({"requests": 0, "failed": 0, "input_tokens": 0, "output_tokens": 0,
        "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
        "recorded_cost_micro_usd": 0, "unpriced_tokens": 0, "unreported_requests": 0});
    let groups = json!({"groups": [], "omitted": 0, "omitted_totals": totals});
    let analysis = || -> UsageAnalysis {
        serde_json::from_value(json!({
            "range": "today", "from_day": "2026-01-07", "to_day": "2026-01-07",
            "totals": totals, "days": [], "days_omitted": 0,
            "providers": groups, "projects": groups, "threads": groups, "roles": groups,
            "purposes": groups,
            "models": {"models": [], "omitted": 0, "omitted_totals": totals},
            "model_days": [], "model_days_from": "",
            "latency": {"period": null, "days": [], "weeks": [], "months": [],
                "scatter_population": 0, "scatter": []},
            "matrix": {"projects": [], "models": [], "cells": [], "other_projects": [],
                "projects_omitted": 0, "models_omitted": 0}}))
        .unwrap()
    };
    let quantiles = |samples, p50_ms, p95_ms| TtftQuantiles {
        samples,
        p50_ms,
        p95_ms,
    };
    analysis().validate().unwrap();

    // The scatter is a list of `[ttft_ms, duration_ms]` pairs, and the percentiles of a day
    // are an object: the shape the golden file and the client read.
    let mut shaped = analysis();
    shaped.latency.period = Some(quantiles(3, 100, 900));
    shaped.latency.days = vec![UsageDayLatency {
        day: "2026-01-07".into(),
        ttft: quantiles(3, 100, 900),
    }];
    // One listed day (a Wednesday): one week from Monday the 5th and one month.
    shaped.days = vec![workbench_protocol::namespaces::diagnostics::UsageDay {
        day: "2026-01-07".into(),
        totals: shaped.totals.clone(),
    }];
    shaped.latency.weeks = vec![Some(900)];
    shaped.latency.months = vec![Some(900)];
    shaped.latency.scatter_population = 2;
    shaped.latency.scatter = vec![LatencyPoint(120, 800), LatencyPoint(950, 4_000)];
    shaped.validate().unwrap();
    let wire = serde_json::to_value(&shaped.latency).unwrap();
    assert_eq!(wire["scatter"], json!([[120, 800], [950, 4000]]));
    assert_eq!(wire["weeks"], json!([900]));
    assert_eq!(wire["months"], json!([900]));
    assert_eq!(
        wire["period"],
        json!({"samples": 3, "p50_ms": 100, "p95_ms": 900})
    );

    let mut zero = shaped.clone();
    zero.latency.period = Some(quantiles(0, 0, 0));
    assert!(zero.validate().is_err(), "a percentile ranks a request");
    let mut inverted = shaped.clone();
    inverted.latency.days[0].ttft = quantiles(3, 900, 100);
    assert!(inverted.validate().is_err(), "p50 does not exceed p95");

    // A week or a month has no entry of its own to spare or to miss: one per week and month the
    // listed days fall in, and a missing figure is a null, not a shorter list.
    let mut missing = shaped.clone();
    missing.latency.weeks.clear();
    assert!(missing.validate().is_err(), "a week without its entry");
    let mut extra = shaped.clone();
    extra.latency.months.push(None);
    assert!(extra.validate().is_err(), "a month nobody listed");
    let mut unranked = shaped.clone();
    unranked.latency.weeks = vec![None];
    unranked.latency.months = vec![None];
    unranked.validate().unwrap();
    let mut spread = shaped.clone();
    spread
        .days
        .push(workbench_protocol::namespaces::diagnostics::UsageDay {
            day: "2026-02-01".into(),
            totals: shaped.totals.clone(),
        });
    // Sunday 2026-02-01 closes the week of Monday 2026-01-26 and starts February.
    assert!(
        spread.validate().is_err(),
        "two weeks and two months need two entries each"
    );
    spread.latency.weeks = vec![Some(1), None];
    spread.latency.months = vec![None, Some(2)];
    spread.validate().unwrap();
    let mut undated = shaped.clone();
    undated.days[0].day = "yesterday".into();
    assert!(undated.validate().is_err(), "the days are dates");

    let mut counted = shaped.clone();
    counted.latency.scatter_population = 5;
    assert!(
        counted.validate().is_err(),
        "the scatter holds every qualifying request while the population is within the bound"
    );
    let mut full = analysis();
    full.latency.scatter_population = 10_000;
    full.latency.scatter = vec![LatencyPoint(1, 2); MAX_LATENCY_POINTS];
    full.validate().unwrap();
    full.latency.scatter.push(LatencyPoint(1, 2));
    assert!(full.validate().is_err(), "at most 2,000 points");

    let mut listed = analysis();
    listed.threads.ttft = vec![Some(quantiles(1, 1, 1))];
    assert!(
        listed.validate().is_err(),
        "one entry per listed group, or none at all"
    );
}

#[test]
fn the_time_of_a_runs_measured_size_is_one_short_line() {
    use serde_json::json;
    use workbench_protocol::namespaces::diagnostics::RunUsage;

    let usage = |time: &str| -> RunUsage {
        serde_json::from_value(json!({
            "run": "run-1",
            "total": {"totals": {"requests": 0, "failed": 0, "input_tokens": 0, "output_tokens": 0,
                "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
                "recorded_cost_micro_usd": 0, "unpriced_tokens": 0, "unreported_requests": 0},
                "incomplete": false},
            "latest": {}, "average": {},
            "measured": {"tokens": 1, "source": "provider_context", "local_time": time},
            "wall_ms": 0, "running": false}))
        .unwrap()
    };
    // The same shape as a request's own time: `YYYY-MM-DD HH:MM:SS`.
    usage("2026-01-07 12:00:00").validate().unwrap();
    assert!(usage("2026-01-07\n12:00:00").validate().is_err());
    assert!(usage(&"x".repeat(33)).validate().is_err());
    assert!(usage("").validate().is_err());
}

// Given: an old RequestTiming payload without the generation fields, one with them, and a
//        payload carrying an unknown field
// When: each is deserialized and the new one round-trips
// Then: the old payload reads with both new fields absent, the new values survive the round
//       trip without disturbing the old fields, a measured zero stays present, and the
//       strict unknown-field refusal is unchanged
#[test]
fn a_request_timing_reads_the_generation_fields_additively_and_keeps_its_old_ones() {
    use serde_json::json;
    use workbench_protocol::namespaces::diagnostics::RequestTiming;
    let old: RequestTiming =
        serde_json::from_value(json!({"tokens_per_second_x10": 333, "ttft_ms": 840})).unwrap();
    assert_eq!(old.tokens_per_second_x10, Some(333));
    assert_eq!(old.ttft_ms, Some(840));
    assert_eq!(old.generation_tokens_per_second_x10, None);
    assert_eq!(old.generation_ttft_ms, None);

    let new = RequestTiming {
        tokens_per_second_x10: Some(333),
        ttft_ms: Some(840),
        generation_tokens_per_second_x10: Some(0),
        generation_ttft_ms: Some(0),
        input_tokens: Some(200),
        cache_read_tokens: Some(150),
    };
    let wire = serde_json::to_value(new).unwrap();
    assert_eq!(wire["generation_tokens_per_second_x10"], 0);
    assert_eq!(wire["generation_ttft_ms"], 0);
    assert_eq!(wire["ttft_ms"], 840);
    assert_eq!(wire["tokens_per_second_x10"], 333);
    assert_eq!(serde_json::from_value::<RequestTiming>(wire).unwrap(), new);

    // Absent generation fields are omitted from the wire, not sent as nulls.
    let old_wire = serde_json::to_value(old).unwrap();
    assert!(
        !old_wire
            .as_object()
            .unwrap()
            .contains_key("generation_ttft_ms")
    );
    assert!(
        !old_wire
            .as_object()
            .unwrap()
            .contains_key("generation_tokens_per_second_x10")
    );

    // The two TTFTs are distinct fields: a new TTFT never stands in for the old one.
    let split: RequestTiming =
        serde_json::from_value(json!({"ttft_ms": 840, "generation_ttft_ms": 300})).unwrap();
    assert_eq!(
        (split.ttft_ms, split.generation_ttft_ms),
        (Some(840), Some(300))
    );

    assert!(
        serde_json::from_value::<RequestTiming>(
            json!({"tokens_per_second_x10": 333, "unexpected": 1})
        )
        .is_err(),
        "unknown fields are still refused"
    );
}
