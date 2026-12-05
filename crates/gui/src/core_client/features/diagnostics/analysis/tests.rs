use super::*;
use workbench_protocol::namespaces::diagnostics::{
    CurrentCost, UsageDay, UsageGroup, UsageMatrix, UsageModel, UsageModelDays, UsageModelGroups,
    UsageRange,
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
        providers: groups(vec![value("p", sum(&[&owned, &unowned]))]),
        models: UsageModelGroups {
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
        rolled_up_requests_excluded: 0,
        older_requests_excluded: 0,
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
