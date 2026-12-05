use super::*;
use workbench_protocol::namespaces::diagnostics::{
    CurrentCost, LatencyPoint, TtftQuantiles, UsageDay, UsageDayLatency, UsageGroup, UsageLatency,
    UsageMatrix, UsageModel, UsageModelDays, UsageModelGroups, UsageRange,
};

fn totals(requests: u64, recorded: u64, current: u64) -> UsageTotals {
    UsageTotals {
        requests,
        input_tokens: requests * 10,
        output_tokens: requests,
        cache_read_tokens: requests * 4,
        recorded_cost_micro_usd: recorded,
        current: Some(CurrentCost {
            cost_micro_usd: current,
            priced_requests: requests,
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn sum(parts: &[&UsageTotals]) -> UsageTotals {
    let mut whole = UsageTotals::default();
    for part in parts {
        add(&mut whole, part);
    }
    whole
}

fn model(provider: &str, name: &str, totals: UsageTotals) -> UsageModel {
    UsageModel {
        provider: provider.into(),
        model: name.into(),
        totals,
    }
}

fn value(name: &str, totals: UsageTotals) -> UsageGroup {
    UsageGroup {
        key: UsageGroupKey::Value(name.into()),
        totals,
    }
}

fn special(key: UsageGroupKey, totals: UsageTotals) -> UsageGroup {
    UsageGroup { key, totals }
}

fn day(label: &str, totals: UsageTotals) -> UsageDay {
    UsageDay {
        day: label.into(),
        totals,
    }
}

fn groups(groups: Vec<UsageGroup>) -> UsageGroups {
    UsageGroups {
        groups,
        ttft: Vec::new(),
        omitted: 0,
        omitted_totals: UsageTotals::default(),
    }
}

/// Six models over two days, a project of its own and one nobody owns, a thread and the
/// requests of rolled-up days. The cheap model of the recorded costs is the dear one now.
fn analysis() -> UsageAnalysis {
    let models = vec![
        model("p", "m1", totals(1, 100, 600)),
        model("p", "m2", totals(1, 200, 500)),
        model("p", "m3", totals(1, 300, 400)),
        model("p", "m4", totals(1, 400, 300)),
        model("p", "m5", totals(1, 500, 200)),
        model("p", "m6", totals(1, 600, 100)),
    ];
    let whole = sum(&models.iter().map(|m| &m.totals).collect::<Vec<_>>());
    let first_day = totals(3, 600, 1_500);
    let second_day = totals(3, 1_500, 600);
    let model_days = models
        .iter()
        .enumerate()
        .map(|(index, model)| UsageModelDays {
            model: UsageModelRef {
                provider: model.provider.clone(),
                model: model.model.clone(),
            },
            days: vec![day(
                if index < 3 {
                    "2026-10-14"
                } else {
                    "2026-10-15"
                },
                model.totals.clone(),
            )],
        })
        .collect();
    let owned = sum(&[&models[0].totals, &models[1].totals, &models[2].totals]);
    let unowned = sum(&[&models[3].totals, &models[4].totals, &models[5].totals]);
    let width = 7;
    let mut cells = vec![UsageTotals::default(); 2 * width];
    for (column, model) in models.iter().take(3).enumerate() {
        cells[column] = model.totals.clone();
    }
    for (column, model) in models.iter().skip(3).enumerate() {
        cells[width + column] = model.totals.clone();
    }
    UsageAnalysis {
        range: UsageRange::Last7Days,
        from_day: "2026-10-14".into(),
        to_day: "2026-10-15".into(),
        totals: whole,
        days: vec![day("2026-10-14", first_day), day("2026-10-15", second_day)],
        days_omitted: 0,
        providers: UsageGroups {
            ttft: vec![Some(quantiles(5, 400, 2_000))],
            ..groups(vec![value("p", sum(&[&owned, &unowned]))])
        },
        models: UsageModelGroups {
            ttft: vec![Some(quantiles(2, 250, 250)), None, None, None, None, None],
            models,
            omitted: 0,
            omitted_totals: UsageTotals::default(),
        },
        projects: groups(vec![
            value("proj", owned),
            special(UsageGroupKey::Unknown, unowned.clone()),
        ]),
        threads: groups(vec![
            value("thr", totals(4, 1_000, 1_000)),
            special(UsageGroupKey::Unknown, totals(1, 500, 100)),
            special(UsageGroupKey::RolledUp, totals(1, 600, 800)),
        ]),
        roles: groups(vec![]),
        purposes: groups(vec![]),
        model_days,
        model_days_from: "2026-10-14".into(),
        matrix: UsageMatrix {
            projects: vec![UsageGroupKey::Value("proj".into()), UsageGroupKey::Unknown],
            models: ["m1", "m2", "m3", "m4", "m5", "m6"]
                .iter()
                .map(|name| UsageModelRef {
                    provider: "p".into(),
                    model: (*name).into(),
                })
                .collect(),
            cells,
            other_projects: Vec::new(),
            projects_omitted: 0,
            models_omitted: 0,
        },
        latency: UsageLatency {
            period: Some(quantiles(5, 400, 2_000)),
            days: vec![UsageDayLatency {
                day: "2026-10-14".into(),
                ttft: quantiles(3, 300, 900),
            }],
            scatter_population: 2,
            scatter: vec![LatencyPoint(100, 900), LatencyPoint(2_000, 7_000)],
            weeks: vec![Some(1_200)],
            months: vec![Some(1_200)],
        },
        rolled_up_requests_excluded: 0,
        older_requests_excluded: 0,
    }
}

fn quantiles(samples: u32, p50_ms: u32, p95_ms: u32) -> TtftQuantiles {
    TtftQuantiles {
        samples,
        p50_ms,
        p95_ms,
    }
}

fn labels(rows: &[ShareRow]) -> Vec<&str> {
    rows.iter().map(|row| row.label.as_str()).collect()
}

fn fractions(rows: &[ShareRow]) -> f64 {
    rows.iter().map(|row| row.fraction).sum()
}

#[test]
fn the_five_dearest_are_shown_and_the_rest_is_other_on_either_basis() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut data = AnalysisData::new(analysis(), CostBasis::Recorded);

    let recorded = data.shares(Dimension::Model, &names);
    assert_eq!(labels(&recorded), ["m6", "m5", "m4", "m3", "m2", "Other"]);
    assert!(
        (fractions(&recorded) - 1.0).abs() < 1e-9,
        "the shares make the whole"
    );

    data.set_basis(CostBasis::Current);
    let current = data.shares(Dimension::Model, &names);
    assert_eq!(labels(&current), ["m1", "m2", "m3", "m4", "m5", "Other"]);
    assert!((fractions(&current) - 1.0).abs() < 1e-9);
}

#[test]
fn unknown_and_rolled_up_are_rows_of_their_own_and_never_part_of_other() {
    let cache = Cache::default();
    let names = Names(&cache);
    let data = AnalysisData::new(analysis(), CostBasis::Recorded);

    let rows = data.shares(Dimension::Thread, &names);
    assert_eq!(labels(&rows), ["thr", "Unknown", "Rolled up"]);
    assert!(rows[1].hint.as_deref().unwrap().contains("no thread owns"));
    assert!(rows[2].hint.as_deref().unwrap().contains("roll-up"));
    let requests: u64 = rows.iter().map(|row| row.cells.requests).sum();
    assert_eq!(requests, data.analysis.totals.requests);
}

#[test]
fn without_a_price_the_shares_follow_the_tokens() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut free = analysis();
    for model in &mut free.models.models {
        model.totals.recorded_cost_micro_usd = 0;
        model.totals.current = None;
    }
    free.totals.recorded_cost_micro_usd = 0;
    free.totals.current = None;
    free.models.models[0].totals.input_tokens = 900;
    free.totals.input_tokens += 890;
    let data = AnalysisData::new(free, CostBasis::Recorded);
    assert_eq!(data.donut_center().1, "tokens");
    let rows = data.shares(Dimension::Model, &names);
    assert_eq!(rows[0].label, "m1", "the largest by tokens leads");
    assert!((fractions(&rows) - 1.0).abs() < 1e-9);
}

#[test]
fn groups_below_the_core_listing_are_folded_into_other_with_their_count() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut cut = analysis();
    let last = cut.models.models.pop().unwrap();
    cut.models.omitted = 1;
    cut.models.omitted_totals = last.totals;
    let data = AnalysisData::new(cut, CostBasis::Recorded);
    let rows = data.shares(Dimension::Model, &names);
    let other = rows.last().unwrap();
    assert_eq!(other.label, "Other");
    assert_eq!(other.cells.requests, 1);
    assert_eq!(other.hint.as_deref(), Some("1 more, folded together."));
    let table = data.rows(Dimension::Model, &names);
    assert_eq!(table.last().unwrap().label, "Other (1 more)");
    assert!(
        data.table_note(Dimension::Model, &names)
            .unwrap()
            .contains("folded")
    );
}

#[test]
fn the_trend_follows_the_basis_and_sums_to_the_days() {
    let mut data = AnalysisData::new(analysis(), CostBasis::Recorded);
    let names: Vec<_> = data.trend.iter().map(|s| s.label.clone()).collect();
    assert_eq!(names, ["m6", "m5", "m4", "m3", "m2", "Other models"]);
    let requests = |data: &AnalysisData| -> Vec<u64> {
        (0..2)
            .map(|day| data.trend.iter().map(|s| s.days[day].requests).sum())
            .collect()
    };
    assert_eq!(
        requests(&data),
        [3, 3],
        "the series are the requests of each day"
    );

    data.set_basis(CostBasis::Current);
    let names: Vec<_> = data.trend.iter().map(|s| s.label.clone()).collect();
    assert_eq!(names, ["m1", "m2", "m3", "m4", "m5", "Other models"]);
    assert_eq!(requests(&data), [3, 3]);
}

#[test]
fn the_table_groups_by_time_and_by_each_dimension() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut spread = analysis();
    spread.days = vec![
        day("2026-09-28", totals(1, 0, 0)),
        day("2026-10-04", totals(2, 0, 0)),
        day("2026-10-05", totals(4, 0, 0)),
    ];
    let data = AnalysisData::new(spread, CostBasis::Recorded);
    let rows = |dimension| {
        data.rows(dimension, &names)
            .into_iter()
            .map(|row| (row.label, row.cells.requests))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        rows(Dimension::Day),
        [
            ("2026-10-05".into(), 4),
            ("2026-10-04".into(), 2),
            ("2026-09-28".into(), 1),
        ]
    );
    assert_eq!(
        rows(Dimension::Week),
        [
            ("Week of 2026-10-05".into(), 4),
            ("Week of 2026-09-28".into(), 3),
        ]
    );
    assert_eq!(
        rows(Dimension::Month),
        [("2026-10".into(), 6), ("2026-09".into(), 1)]
    );
    assert_eq!(
        rows(Dimension::Thread),
        [
            ("thr".into(), 4),
            ("Unknown".into(), 1),
            ("Rolled up".into(), 1)
        ]
    );
    assert_eq!(
        rows(Dimension::Project),
        [("proj".into(), 3), ("Unknown".into(), 3)]
    );
    assert!(rows(Dimension::Role).is_empty());
}

#[test]
fn providers_list_their_models_dearest_first_and_a_shared_model_name_names_its_provider() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut shared = analysis();
    shared.models.models = vec![
        model("anthropic", "opus", totals(1, 3_000_000, 0)),
        model("openrouter", "opus", totals(2, 500_000, 0)),
        model("openrouter", "gpt", totals(4, 1_000_000, 0)),
    ];
    shared.providers = groups(vec![
        value("anthropic", totals(1, 3_000_000, 0)),
        value("openrouter", totals(6, 1_500_000, 0)),
    ]);
    let data = AnalysisData::new(shared, CostBasis::Recorded);
    let rows = data.rows(Dimension::Provider, &names);
    let view: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.label.as_str(),
                row.children
                    .iter()
                    .map(|(model, _)| model.as_str())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        view,
        [
            ("anthropic", vec!["opus"]),
            ("openrouter", vec!["gpt", "opus"]),
        ]
    );
    let models: Vec<_> = data
        .rows(Dimension::Model, &names)
        .into_iter()
        .map(|row| row.label)
        .collect();
    assert_eq!(models, ["anthropic / opus", "gpt", "openrouter / opus"]);
}

#[test]
fn the_matrix_keeps_its_cells_and_its_totals_equal_the_summary() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut data = AnalysisData::new(analysis(), CostBasis::Recorded);
    let view = data.matrix_view(&names);
    assert_eq!(view.columns.first().map(String::as_str), Some("m3"));
    assert_eq!(view.columns.last().map(String::as_str), Some("Total"));
    assert_eq!(
        view.rows
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        ["proj", "Unknown"],
        "Unknown stays last, the named project is its own row"
    );
    let total = view.footer.last().unwrap();
    assert_eq!(total.label, "Total");
    assert_eq!(
        total.cells.last().unwrap().requests,
        data.analysis.totals.requests
    );
    assert_eq!(
        total.cells.last().unwrap().cost_label(),
        data.total_cells().cost_label()
    );

    data.set_basis(CostBasis::Current);
    let view = data.matrix_view(&names);
    assert_eq!(view.columns.first().map(String::as_str), Some("m1"));
}

#[test]
fn what_the_matrix_folds_is_a_column_and_a_row_of_its_own() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut cut = analysis();
    // m6 and the second project fall outside the cells: the last cell of each row, and the row
    // of the other projects.
    let width = cut.matrix.width();
    let folded = cut.matrix.models.pop().unwrap();
    let _ = folded;
    cut.matrix.models_omitted = 1;
    let new_width = cut.matrix.width();
    let mut cells = vec![UsageTotals::default(); 2 * new_width];
    for row in 0..2 {
        for column in 0..new_width {
            cells[row * new_width + column] = cut.matrix.cells[row * width + column].clone();
        }
    }
    let leftover = cut.matrix.cells[width + 5].clone();
    cells[new_width + new_width - 1] = leftover;
    cut.matrix.cells = cells;
    let data = AnalysisData::new(cut, CostBasis::Recorded);
    let view = data.matrix_view(&names);
    assert!(view.columns.iter().any(|title| title == "Other models"));
}

#[test]
fn the_older_days_note_and_the_price_note_say_what_is_left_out() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut cut = analysis();
    cut.days_omitted = 12;
    cut.totals.current.as_mut().unwrap().approx_requests = 3;
    let mut data = AnalysisData::new(cut, CostBasis::Recorded);
    assert_eq!(data.price_note(), None, "recorded costs are exact");
    data.set_basis(CostBasis::Current);
    assert!(data.price_note().unwrap().contains("3 requests"));
    assert_eq!(
        data.table_note(Dimension::Day, &names).as_deref(),
        Some("12 older days are not shown.")
    );
}

#[test]
fn the_trend_draws_only_the_days_the_series_cover() {
    let mut cut = analysis();
    cut.model_days_from = "2026-10-15".into();
    for series in &mut cut.model_days {
        series.days.retain(|day| day.day.as_str() >= "2026-10-15");
    }
    let data = AnalysisData::new(cut, CostBasis::Recorded);
    assert_eq!(
        data.trend_first.map(|day| day.to_string()).as_deref(),
        Some("2026-10-15")
    );
    assert!(data.trend.iter().all(|series| series.days.len() == 1));
    let drawn: u64 = data
        .trend
        .iter()
        .map(|series| series.days[0].requests)
        .sum();
    assert_eq!(
        drawn, 3,
        "the one day drawn is whole: its models and Other models"
    );
}

#[test]
fn a_column_ranks_by_its_total_including_the_projects_that_are_not_rows() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut data = analysis();
    // m1 and m2 have the same cost in the two project rows; the projects that are not rows
    // spent a lot on m2.
    let width = data.matrix.width();
    let mut other = vec![UsageTotals::default(); width];
    other[1] = totals(1, 9_000, 9_000);
    data.matrix.other_projects = other;
    data.matrix.projects_omitted = 1;
    let view = AnalysisData::new(data, CostBasis::Recorded).matrix_view(&names);
    assert_eq!(view.columns[0], "m2", "{:?}", view.columns);
}

fn p95s(rows: &[TableRow]) -> Vec<(String, Option<u64>)> {
    rows.iter()
        .map(|row| (row.label.clone(), row.cells.ttft_p95_ms))
        .collect()
}

// Given: days where only some have a ranked request, and groups with and without one
// Then: a day row, a group row and the Total row carry the p95 of their own requests and how many
//       were ranked; a group nothing was observed in is blank; the Total is the period's, not the
//       days' average
#[test]
fn the_table_reads_the_p95_of_a_day_a_group_and_the_period_and_blanks_what_cannot_be_ranked() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut spread = analysis();
    spread.days = vec![
        day("2026-10-13", totals(1, 0, 0)),
        day("2026-10-14", totals(2, 0, 0)),
    ];
    spread.latency.days = vec![UsageDayLatency {
        day: "2026-10-14".into(),
        ttft: quantiles(3, 300, 900),
    }];
    let data = AnalysisData::new(spread, CostBasis::Recorded);

    let days = data.rows(Dimension::Day, &names);
    assert_eq!(
        p95s(&days),
        [
            ("2026-10-14".into(), Some(900)),
            ("2026-10-13".into(), None)
        ],
        "a day nothing ranked is blank, not zero"
    );
    assert_eq!(days[0].cells.ttft_ranked, 3);
    let providers = data.rows(Dimension::Provider, &names);
    assert_eq!(p95s(&providers), [("p".into(), Some(2_000))]);
    let models = data.rows(Dimension::Model, &names);
    let by_label: BTreeMap<_, _> = models
        .iter()
        .map(|row| (row.label.as_str(), row.cells.ttft_p95_ms))
        .collect();
    assert_eq!(by_label["m1"], Some(250));
    assert_eq!(
        by_label["m2"], None,
        "no request of m2 observed a first token"
    );
    let children = &data.rows(Dimension::Provider, &names)[0].children;
    assert_eq!(
        children
            .iter()
            .filter_map(|(_, cells)| cells.ttft_p95_ms)
            .collect::<Vec<_>>(),
        [250],
        "a provider's models carry their own p95"
    );

    let total = data.total_cells();
    assert_eq!((total.ttft_p95_ms, total.ttft_ranked), (Some(2_000), 5));
    let average_of_days = (900 + 2_000) / 2;
    assert_ne!(total.ttft_p95_ms, Some(average_of_days));
}

// Given: two days of one week and one month whose requests, ranked together, have a p95 that is not
//        the mean of the two daily p95s, and an older week and month nothing was ranked in
// Then: the week and the month rows carry the p95 the host ranked over their own requests and how
//       many, paired with their rows by the day they start on; the older ones are blank (not
//       zero, not a mean of days)
#[test]
fn a_week_and_a_month_read_the_p95_of_their_own_requests_not_the_mean_of_their_days() {
    let cache = Cache::default();
    let names = Names(&cache);
    let mut spread = analysis();
    spread.days = vec![
        day("2026-09-30", totals(1, 0, 0)),
        day("2026-10-13", totals(1, 0, 0)),
        day("2026-10-14", totals(2, 0, 0)),
    ];
    spread.latency.days = vec![
        UsageDayLatency {
            day: "2026-10-13".into(),
            ttft: quantiles(4, 50, 100),
        },
        UsageDayLatency {
            day: "2026-10-14".into(),
            ttft: quantiles(3, 300, 900),
        },
    ];
    // Ascending: the weeks of 2026-09-28 and 2026-10-12, the months 2026-09 and 2026-10.
    spread.latency.weeks = vec![None, Some(1_200)];
    spread.latency.months = vec![None, Some(1_200)];
    let data = AnalysisData::new(spread, CostBasis::Recorded);

    let mean_of_days = (100 + 900) / 2;
    for (dimension, ranked_label, blank_label) in [
        (Dimension::Week, "Week of 2026-10-12", "Week of 2026-09-28"),
        (Dimension::Month, "2026-10", "2026-09"),
    ] {
        let rows = data.rows(dimension, &names);
        assert_eq!(
            p95s(&rows),
            [
                (ranked_label.into(), Some(1_200)),
                (blank_label.into(), None)
            ],
            "{dimension:?}"
        );
        assert_ne!(rows[0].cells.ttft_p95_ms, Some(mean_of_days));
        assert_eq!(rows[0].cells.ttft_ranked, 7);
        assert_eq!(rows[1].cells.ttft_ranked, 0);
    }
}

// Given: 90 weeks (about 21 months) with a different p95 for each, some without one, whose rows
//        the table lists newest first while the host answers oldest first
// When: the Week and Month tables are read
// Then: every row down to the oldest one has the p95 of its own week or month and the number of
//       requests its days ranked, a row nothing was ranked in is blank (its neighbours' values do
//       not move into it), and none of this depends on how many rows there are
#[test]
fn every_row_of_a_long_week_and_month_table_pairs_with_its_own_figure() {
    const WEEKS: usize = 90;
    let cache = Cache::default();
    let names = Names(&cache);
    let first = LocalDay::parse("2024-06-03").unwrap();
    let mondays: Vec<LocalDay> = (0..WEEKS).map(|i| first.add_days(7 * i as i64)).collect();
    let mut long = analysis();
    long.days = mondays
        .iter()
        .map(|monday| day(&monday.to_string(), totals(1, 0, 0)))
        .collect();
    // A week i has 1 + i ranked requests, except the ones with a rolled-up day only.
    let unranked = |i: usize| i % 10 == 3;
    long.latency.days = mondays
        .iter()
        .enumerate()
        .filter(|(i, _)| !unranked(*i))
        .map(|(i, monday)| UsageDayLatency {
            day: monday.to_string(),
            ttft: quantiles(1 + i as u32, 100, 5_000),
        })
        .collect();
    long.latency.weeks = (0..WEEKS)
        .map(|i| (!unranked(i)).then_some(1_000 + i as u32))
        .collect();
    let (_, months) = span_starts(long.days.iter().map(|day| day.day.as_str())).unwrap();
    assert!(months.len() > 18, "{} months", months.len());
    long.latency.months = (0..months.len())
        .map(|i| (i % 4 != 1).then_some(7_000 + i as u32))
        .collect();
    let data = AnalysisData::new(long, CostBasis::Recorded);

    let weeks = data.rows(Dimension::Week, &names);
    assert_eq!(weeks.len(), WEEKS);
    for (row, i) in weeks.iter().zip((0..WEEKS).rev()) {
        assert_eq!(row.label, format!("Week of {}", mondays[i]));
        let expected = (!unranked(i)).then_some(1_000 + i as u64);
        assert_eq!(row.cells.ttft_p95_ms, expected, "{}", row.label);
        assert_eq!(
            row.cells.ttft_ranked,
            if unranked(i) { 0 } else { 1 + i as u64 },
            "{}",
            row.label
        );
    }
    let oldest = weeks.last().unwrap();
    assert_eq!(
        (oldest.label.as_str(), oldest.cells.ttft_p95_ms),
        ("Week of 2024-06-03", Some(1_000))
    );

    let rows = data.rows(Dimension::Month, &names);
    assert_eq!(rows.len(), months.len());
    for (row, i) in rows.iter().zip((0..months.len()).rev()) {
        assert_eq!(row.label, months[i][..7], "the month of row {i}");
        let expected = (i % 4 != 1).then_some(7_000 + i as u64);
        assert_eq!(row.cells.ttft_p95_ms, expected, "{}", row.label);
    }
    // A month adds up the requests its weeks' days ranked.
    let june = rows.last().unwrap();
    assert_eq!(june.label, "2024-06");
    assert_eq!(
        june.cells.ttft_ranked,
        1 + 2 + 3,
        "2024-06-03, 10 and 17; the 24th has a rolled-up day only"
    );
}

// Given: more first-token observations than the percentiles rank, and a week grouping
// Then: the notes say that the rest are in rolled-up days and what a week or a month ranks
#[test]
fn the_p95_notes_say_what_is_not_ranked() {
    let mut data = analysis();
    data.totals.ttft_count = 5;
    let data = AnalysisData::new(data, CostBasis::Recorded);
    assert_eq!(data.unranked_observations(), None, "all five are ranked");
    assert_eq!(data.p95_note(Dimension::Day), None);
    assert!(
        data.p95_note(Dimension::Week)
            .is_some_and(|note| note.contains("A week or a month ranks"))
    );

    let mut older = analysis();
    older.totals.ttft_count = 12;
    let data = AnalysisData::new(older, CostBasis::Recorded);
    assert_eq!(data.unranked_observations(), Some(7));
    let note = data.p95_note(Dimension::Provider).unwrap();
    assert!(
        note.contains("7 more observations are in rolled-up days"),
        "{note}"
    );
}

// Given: days where only one was ranked / Then: the chart's series follows the days of the other
// charts, a gap where nothing was ranked
#[test]
fn the_day_percentiles_follow_the_charts_days_with_gaps() {
    let mut spread = analysis();
    spread.days = vec![
        day("2026-10-14", totals(1, 0, 0)),
        day("2026-10-16", totals(1, 0, 0)),
    ];
    spread.latency.days = vec![UsageDayLatency {
        day: "2026-10-16".into(),
        ttft: quantiles(4, 200, 700),
    }];
    spread.to_day = "2026-10-16".into();
    let data = AnalysisData::new(spread, CostBasis::Recorded);
    assert_eq!(
        data.day_quantiles(),
        [
            None,
            None,
            Some(Quantiles {
                samples: 4,
                p50_ms: 200,
                p95_ms: 700
            })
        ],
        "the day without a request between them is a gap too"
    );
}

#[test]
fn the_scatter_says_how_much_of_the_population_it_draws() {
    assert_eq!(scatter_caption(3, 3), "All 3 requests drawn.");
    let caption = scatter_caption(2_000, 6_005);
    assert!(
        caption.starts_with("2000 of 6005 requests drawn") && caption.contains("rank all of them"),
        "{caption}"
    );
}
