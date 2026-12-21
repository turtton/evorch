//! The Analysis view of the Usage tab, from the core's usage analysis: where the usage of the
//! period went (a donut and its ranking), how the cost of the leading models moved, the cache
//! hit rate over time, what each project used of each model, and the table that groups all of
//! it by day, week, month or any dimension.
//!
//! Everything comes from one answer of the core, so the ranking, the series, the cells and the
//! table are the same requests and add up to the same totals. The core lists the groups that
//! lead by either cost; the cost basis chosen here ranks them again, and everything that is not
//! shown (the groups it folded, and those below the top five) is **Other**. A request whose
//! project, role or purpose the ledger does not know is **Unknown**, and the requests of days
//! the roll-up folded, which kept no thread, are **Rolled up**: neither is part of Other.
use std::collections::{BTreeMap, BTreeSet};

use egui::Ui;
use workbench_protocol::namespaces::diagnostics::{
    THREAD_USAGE_DAYS, TtftQuantiles, UsageAnalysis, UsageGroupKey, UsageGroups, UsageModelRef,
    UsageTotals, span_starts,
};

use super::usage::{
    CostBasis, add, cells_on, cost_micro, cost_order, fill_days, price_note_text, subtract,
};
use crate::core_client::cache::Cache;
use crate::model::local_day::LocalDay;
use crate::panes::usage_widgets::{
    self, CostSeries, MatrixRow, MatrixView, Quantiles, SERIES, ShareRow, SortColumn, TableRow,
    UsageCells, breakdown_table, other_color, section,
};
use crate::theme::text::muted;
use crate::theme::tokens::palette;

/// The groups a distribution shows before the rest is folded into Other.
const TOP: usize = 5;
/// The pane width from which the donut and its ranking sit side by side.
const SIDE_BY_SIDE: f32 = 560.0;
/// The pane width from which two charts share a row.
const TWO_COLUMNS: f32 = 840.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Dimension {
    #[default]
    Day,
    Week,
    Month,
    Provider,
    Model,
    Project,
    Thread,
    Role,
    Purpose,
}

impl Dimension {
    pub(super) const TABLE: [Self; 9] = [
        Self::Day,
        Self::Week,
        Self::Month,
        Self::Provider,
        Self::Model,
        Self::Project,
        Self::Thread,
        Self::Role,
        Self::Purpose,
    ];

    pub(super) const DISTRIBUTION: [Self; 6] = [
        Self::Model,
        Self::Provider,
        Self::Project,
        Self::Thread,
        Self::Role,
        Self::Purpose,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Day => "Day",
            Self::Week => "Week",
            Self::Month => "Month",
            Self::Provider => "Provider",
            Self::Model => "Model",
            Self::Project => "Project",
            Self::Thread => "Thread",
            Self::Role => "Role",
            Self::Purpose => "Purpose",
        }
    }

    const fn is_time(self) -> bool {
        matches!(self, Self::Day | Self::Week | Self::Month)
    }
}

/// The two parts of the Analysis view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Page {
    #[default]
    Charts,
    Table,
}

impl Page {
    pub(super) const ALL: [Self; 2] = [Self::Charts, Self::Table];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Charts => "Charts",
            Self::Table => "Table",
        }
    }
}

/// How a project or a thread is written: by the name the client holds, else by its id.
pub(super) struct Names<'a>(pub &'a Cache);

impl Names<'_> {
    fn label(&self, dimension: Dimension, value: &str) -> String {
        let named = match dimension {
            Dimension::Project => self.0.projects.get(value).map(|p| p.display_name.clone()),
            Dimension::Thread => self.0.threads.get(value).map(|t| t.title.clone()),
            _ => None,
        };
        named.unwrap_or_else(|| value.to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Named,
    Unknown,
    RolledUp,
}

struct Entry {
    label: String,
    kind: Kind,
    totals: UsageTotals,
    ttft: Option<TtftQuantiles>,
    /// The folded rest of a dimension: its percentiles cannot be combined.
    folded: bool,
}

/// A dimension as the core listed it.
struct Listing {
    entries: Vec<Entry>,
    omitted: u32,
    omitted_totals: UsageTotals,
}

pub(super) struct AnalysisData {
    pub analysis: UsageAnalysis,
    basis: CostBasis,
    listed: Vec<(LocalDay, UsageTotals)>,
    first: Option<LocalDay>,
    filled: Vec<(LocalDay, UsageTotals)>,
    days: Vec<(LocalDay, UsageCells)>,
    trend: Vec<CostSeries>,
    /// The first day of `trend`: the series cover the newest days only.
    trend_first: Option<LocalDay>,
    /// Model names several providers have, which are then written with their provider.
    shared_names: BTreeSet<String>,
}

fn weight(totals: &UsageTotals, basis: CostBasis, priced: bool) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    if priced {
        cost_micro(totals, basis) as f64
    } else {
        (totals.input_tokens + totals.output_tokens) as f64
    }
}

impl AnalysisData {
    pub(super) fn new(analysis: UsageAnalysis, basis: CostBasis) -> Self {
        let listed: Vec<(LocalDay, UsageTotals)> = analysis
            .days
            .iter()
            .filter_map(|day| Some((LocalDay::parse(&day.day)?, day.totals.clone())))
            .collect();
        let filled = fill_days(
            &analysis.from_day,
            &analysis.to_day,
            analysis.days_omitted > 0,
            &listed,
        );
        let mut owners: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let models = analysis
            .models
            .models
            .iter()
            .map(|m| (&m.provider, &m.model))
            .chain(
                analysis
                    .model_days
                    .iter()
                    .map(|s| (&s.model.provider, &s.model.model)),
            )
            .chain(
                analysis
                    .matrix
                    .models
                    .iter()
                    .map(|m| (&m.provider, &m.model)),
            );
        for (provider, model) in models {
            owners.entry(model).or_default().insert(provider);
        }
        let shared_names = owners
            .into_iter()
            .filter(|(_, providers)| providers.len() > 1)
            .map(|(model, _)| model.to_owned())
            .collect();
        let mut data = Self {
            first: filled.first().map(|(day, _)| *day),
            days: Vec::new(),
            trend: Vec::new(),
            trend_first: None,
            filled,
            listed,
            basis,
            shared_names,
            analysis,
        };
        data.rebuild();
        data
    }

    pub(super) fn set_basis(&mut self, basis: CostBasis) {
        if self.basis != basis {
            self.basis = basis;
            self.rebuild();
        }
    }

    fn rebuild(&mut self) {
        self.days = self
            .filled
            .iter()
            .map(|(day, totals)| (*day, cells_on(totals, self.basis)))
            .collect();
        (self.trend, self.trend_first) = self.trend_series();
    }

    fn model_name(&self, model: &UsageModelRef) -> String {
        if self.shared_names.contains(&model.model) {
            format!("{} / {}", model.provider, model.model)
        } else {
            model.model.clone()
        }
    }

    pub(super) fn price_note(&self) -> Option<String> {
        price_note_text(&self.analysis.totals, self.basis)
    }

    pub(super) fn excluded(&self) -> (u64, u64) {
        (
            self.analysis.rolled_up_requests_excluded,
            self.analysis.older_requests_excluded,
        )
    }

    fn total_cells(&self) -> UsageCells {
        with_p95(
            cells_on(&self.analysis.totals, self.basis),
            self.analysis.latency.period,
        )
    }

    /// Whether a day of the series has a cost that is a lower bound or unknown, which the
    /// bars draw at what is known.
    fn trend_unpriced(&self) -> bool {
        self.trend
            .iter()
            .flat_map(|series| &series.days)
            .any(|cells| cells.lower_bound || cells.cost_unknown)
    }

    /// The daily cost of the five models that lead on the basis in use, and of every other
    /// model together, one entry per day of the period.
    fn trend_series(&self) -> (Vec<CostSeries>, Option<LocalDay>) {
        // The core lists each series over the newest days only, ranked over those days; the
        // chart draws that window, so that no day is drawn with a model missing from it.
        let start = LocalDay::parse(&self.analysis.model_days_from)
            .and_then(|from| self.filled.iter().position(|(day, _)| *day >= from))
            .unwrap_or(0);
        let window = &self.filled[start..];
        let mut ranked: Vec<(String, UsageTotals, BTreeMap<LocalDay, &UsageTotals>)> = self
            .analysis
            .model_days
            .iter()
            .map(|series| {
                let mut whole = UsageTotals::default();
                let mut by_day = BTreeMap::new();
                for day in &series.days {
                    add(&mut whole, &day.totals);
                    if let Some(parsed) = LocalDay::parse(&day.day) {
                        by_day.insert(parsed, &day.totals);
                    }
                }
                (self.model_name(&series.model), whole, by_day)
            })
            .collect();
        ranked.sort_by(|left, right| {
            cost_order(self.basis, (&left.0, &left.1), (&right.0, &right.1))
        });
        ranked.truncate(TOP);
        let mut rest: Vec<UsageTotals> = window.iter().map(|(_, totals)| totals.clone()).collect();
        let mut series: Vec<CostSeries> = Vec::new();
        for (index, (label, _, by_day)) in ranked.iter().enumerate() {
            let mut cells = Vec::with_capacity(window.len());
            for ((day, _), rest) in window.iter().zip(rest.iter_mut()) {
                let totals = by_day.get(day).copied().cloned().unwrap_or_default();
                *rest = subtract(rest, &totals);
                cells.push(cells_on(&totals, self.basis));
            }
            series.push(CostSeries {
                label: label.clone(),
                color: SERIES[index],
                days: cells,
            });
        }
        let other: Vec<UsageCells> = rest
            .iter()
            .map(|totals| cells_on(totals, self.basis))
            .collect();
        if other.iter().any(|cells| cells.requests > 0) {
            series.push(CostSeries {
                label: "Other models".to_owned(),
                color: other_color(),
                days: other,
            });
        }
        (series, window.first().map(|(day, _)| *day))
    }

    fn groups_listing(
        &self,
        dimension: Dimension,
        groups: &UsageGroups,
        names: &Names<'_>,
    ) -> Listing {
        let ttft_of = |index: usize| groups.ttft.get(index).copied().flatten();
        Listing {
            entries: groups
                .groups
                .iter()
                .enumerate()
                .map(|(index, group)| match &group.key {
                    UsageGroupKey::Value(value) => Entry {
                        label: names.label(dimension, value),
                        kind: Kind::Named,
                        totals: group.totals.clone(),
                        ttft: ttft_of(index),
                        folded: false,
                    },
                    UsageGroupKey::Unknown => Entry {
                        label: "Unknown".to_owned(),
                        kind: Kind::Unknown,
                        totals: group.totals.clone(),
                        ttft: ttft_of(index),
                        folded: false,
                    },
                    UsageGroupKey::RolledUp => Entry {
                        label: "Rolled up".to_owned(),
                        kind: Kind::RolledUp,
                        totals: group.totals.clone(),
                        ttft: ttft_of(index),
                        folded: false,
                    },
                })
                .collect(),
            omitted: groups.omitted,
            omitted_totals: groups.omitted_totals.clone(),
        }
    }

    fn listing(&self, dimension: Dimension, names: &Names<'_>) -> Listing {
        let analysis = &self.analysis;
        match dimension {
            Dimension::Model => Listing {
                entries: analysis
                    .models
                    .models
                    .iter()
                    .enumerate()
                    .map(|(index, model)| Entry {
                        label: self.model_name(&UsageModelRef {
                            provider: model.provider.clone(),
                            model: model.model.clone(),
                        }),
                        kind: Kind::Named,
                        totals: model.totals.clone(),
                        ttft: analysis.models.ttft.get(index).copied().flatten(),
                        folded: false,
                    })
                    .collect(),
                omitted: analysis.models.omitted,
                omitted_totals: analysis.models.omitted_totals.clone(),
            },
            Dimension::Provider => self.groups_listing(dimension, &analysis.providers, names),
            Dimension::Project => self.groups_listing(dimension, &analysis.projects, names),
            Dimension::Thread => self.groups_listing(dimension, &analysis.threads, names),
            Dimension::Role => self.groups_listing(dimension, &analysis.roles, names),
            Dimension::Purpose => self.groups_listing(dimension, &analysis.purposes, names),
            Dimension::Day | Dimension::Week | Dimension::Month => Listing {
                entries: Vec::new(),
                omitted: 0,
                omitted_totals: UsageTotals::default(),
            },
        }
    }

    /// The listed groups of `dimension`: the named ones dearest first, then the folded rest as
    /// Other, then Unknown, then Rolled up.
    fn ordered(&self, listing: Listing) -> Vec<Entry> {
        let Listing {
            entries,
            omitted,
            omitted_totals,
        } = listing;
        let (mut named, special): (Vec<Entry>, Vec<Entry>) = entries
            .into_iter()
            .partition(|entry| entry.kind == Kind::Named);
        named.sort_by(|a, b| cost_order(self.basis, (&a.label, &a.totals), (&b.label, &b.totals)));
        if omitted > 0 {
            named.push(Entry {
                label: format!("Other ({omitted} more)"),
                kind: Kind::Named,
                totals: omitted_totals,
                ttft: None,
                folded: true,
            });
        }
        let mut special = special;
        special.sort_by_key(|entry| entry.kind == Kind::RolledUp);
        named.extend(special);
        named
    }

    /// The five dearest groups of `dimension`, Other, Unknown and Rolled up, each with its share
    /// of the cost (of the tokens when nothing is priced).
    pub(super) fn shares(&self, dimension: Dimension, names: &Names<'_>) -> Vec<ShareRow> {
        let totals = &self.analysis.totals;
        let basis = self.basis;
        let priced = cost_micro(totals, basis) > 0;
        let whole = weight(totals, basis, priced);
        let fraction = |totals: &UsageTotals| {
            if whole > 0.0 {
                weight(totals, basis, priced) / whole
            } else {
                0.0
            }
        };
        let listing = self.listing(dimension, names);
        let (mut named, special): (Vec<Entry>, Vec<Entry>) = listing
            .entries
            .into_iter()
            .partition(|entry| entry.kind == Kind::Named);
        named.sort_by(|a, b| cost_order(basis, (&a.label, &a.totals), (&b.label, &b.totals)));
        let mut rest = listing.omitted_totals;
        let mut rest_count = listing.omitted as usize;
        for entry in named.split_off(named.len().min(TOP)) {
            add(&mut rest, &entry.totals);
            rest_count += 1;
        }
        let row = |entry: Entry, color, hint: Option<String>| ShareRow {
            fraction: fraction(&entry.totals),
            cells: cells_on(&entry.totals, basis),
            label: entry.label,
            color,
            hint,
        };
        let mut rows: Vec<ShareRow> = named
            .into_iter()
            .enumerate()
            .map(|(index, entry)| row(entry, SERIES[index], None))
            .collect();
        if rest_count > 0 {
            let other = Entry {
                label: "Other".to_owned(),
                kind: Kind::Named,
                totals: rest,
                ttft: None,
                folded: true,
            };
            rows.push(row(
                other,
                other_color(),
                Some(format!("{rest_count} more, folded together.")),
            ));
        }
        for entry in special {
            let (color, hint) = match entry.kind {
                Kind::RolledUp => (palette().OVERLAY, rolled_up_hint()),
                _ => (palette().BORDER, unknown_hint(dimension).to_owned()),
            };
            rows.push(row(entry, color, Some(hint)));
        }
        rows
    }

    /// The headline and caption of the donut's hole: the whole, by the measure the shares use.
    pub(super) fn donut_center(&self) -> (String, &'static str) {
        let totals = &self.analysis.totals;
        if cost_micro(totals, self.basis) > 0 {
            (self.total_cells().cost_label(), "cost")
        } else {
            (
                crate::format::compact_count(totals.input_tokens + totals.output_tokens),
                "tokens",
            )
        }
    }

    /// For the rows of a day, week or month table, by the day each starts on: its p95 of the
    /// first-token time (none when nothing of it was ranked) and how many requests that ranks.
    /// A day has its own percentiles. The host ranks a week and a month over their own
    /// requests (never from the days' percentiles) and answers one p95 per week or month the
    /// listed days fall in, in ascending order, so they are paired with their starts here
    /// rather than with the order of the rows; the number of requests they rank is the sum of
    /// the ranked requests of their days.
    fn span_percentiles(
        &self,
        dimension: Dimension,
    ) -> (BTreeMap<String, Option<u32>>, BTreeMap<String, u64>) {
        let latency = &self.analysis.latency;
        let start_of = |day: LocalDay| match dimension {
            Dimension::Week => day.week_start(),
            Dimension::Month => day.month_start(),
            _ => day,
        };
        let mut ranked: BTreeMap<String, u64> = BTreeMap::new();
        for day in &latency.days {
            if let Some(parsed) = LocalDay::parse(&day.day) {
                *ranked.entry(start_of(parsed).to_string()).or_default() +=
                    u64::from(day.ttft.samples);
            }
        }
        let p95: BTreeMap<String, Option<u32>> = match dimension {
            Dimension::Day => latency
                .days
                .iter()
                .map(|day| (day.day.clone(), Some(day.ttft.p95_ms)))
                .collect(),
            _ => {
                let (weeks, months) =
                    span_starts(self.analysis.days.iter().map(|day| day.day.as_str()))
                        .unwrap_or_default();
                let (starts, values) = if dimension == Dimension::Week {
                    (weeks, &latency.weeks)
                } else {
                    (months, &latency.months)
                };
                starts.into_iter().zip(values.iter().copied()).collect()
            }
        };
        (p95, ranked)
    }

    /// The rows of the table grouped by `dimension`.
    pub(super) fn rows(&self, dimension: Dimension, names: &Names<'_>) -> Vec<TableRow> {
        if dimension.is_time() {
            let (p95_of, ranked_of) = self.span_percentiles(dimension);
            // Label -> (the span's starting day, its totals).
            let mut groups: BTreeMap<String, (String, UsageTotals)> = BTreeMap::new();
            for (day, totals) in &self.listed {
                let (key, start) = match dimension {
                    Dimension::Week => (
                        format!("Week of {}", day.week_start()),
                        day.week_start().to_string(),
                    ),
                    Dimension::Month => (day.month_label(), day.month_start().to_string()),
                    _ => (day.to_string(), day.to_string()),
                };
                add(
                    &mut groups
                        .entry(key)
                        .or_insert_with(|| (start, UsageTotals::default()))
                        .1,
                    totals,
                );
            }
            return groups
                .into_iter()
                .rev()
                .map(|(label, (start, totals))| TableRow {
                    cells: UsageCells {
                        ttft_p95_ms: p95_of.get(&start).copied().flatten().map(u64::from),
                        ttft_ranked: ranked_of.get(&start).copied().unwrap_or(0),
                        ..cells_on(&totals, self.basis)
                    },
                    label,
                    children: Vec::new(),
                })
                .collect();
        }
        let mut models: BTreeMap<&str, Vec<ModelRow>> = BTreeMap::new();
        if dimension == Dimension::Provider {
            for (index, model) in self.analysis.models.models.iter().enumerate() {
                models.entry(&model.provider).or_default().push((
                    model.model.clone(),
                    model.totals.clone(),
                    self.analysis.models.ttft.get(index).copied().flatten(),
                ));
            }
        }
        let providers = dimension == Dimension::Provider;
        self.ordered(self.listing(dimension, names))
            .into_iter()
            .map(|entry| {
                let mut children = models.remove(entry.label.as_str()).unwrap_or_default();
                children.sort_by(|a, b| cost_order(self.basis, (&a.0, &a.1), (&b.0, &b.1)));
                TableRow {
                    cells: UsageCells {
                        p95_folded: entry.folded,
                        ..with_p95(cells_on(&entry.totals, self.basis), entry.ttft)
                    },
                    children: children
                        .iter()
                        .filter(|_| providers)
                        .map(|(model, totals, ttft)| {
                            (model.clone(), with_p95(cells_on(totals, self.basis), *ttft))
                        })
                        .collect(),
                    label: entry.label,
                }
            })
            .collect()
    }

    /// What the Unknown, Rolled up and folded rows of `dimension` are, when it has any.
    fn table_note(&self, dimension: Dimension, names: &Names<'_>) -> Option<String> {
        if dimension.is_time() {
            return (self.analysis.days_omitted > 0)
                .then(|| format!("{} older days are not shown.", self.analysis.days_omitted));
        }
        let listing = self.listing(dimension, names);
        let mut notes = Vec::new();
        if listing.omitted > 0 {
            notes.push(format!(
                "Other: the {} groups below the first ones are folded together.",
                listing.omitted
            ));
        }
        if listing
            .entries
            .iter()
            .any(|entry| entry.kind == Kind::Unknown)
        {
            notes.push(format!("Unknown: {}", unknown_hint(dimension)));
        }
        if listing
            .entries
            .iter()
            .any(|entry| entry.kind == Kind::RolledUp)
        {
            notes.push(format!("Rolled up: {}", rolled_up_hint()));
        }
        (!notes.is_empty()).then(|| notes.join(" "))
    }

    /// What the p95 TTFT column is computed from and where it is blank, under the table.
    fn p95_note(&self, dimension: Dimension) -> Option<String> {
        let mut notes = Vec::new();
        if matches!(dimension, Dimension::Week | Dimension::Month) {
            notes.push(
                "A week or a month ranks its own retained requests together; a span with none is blank."
                    .to_owned(),
            );
        }
        if let Some(unranked) = self.unranked_observations() {
            notes.push(format!(
                "p95 TTFT ranks the retained requests; {unranked} more observations are in rolled-up days, which keep no individual request."
            ));
        }
        (!notes.is_empty()).then(|| notes.join(" "))
    }

    /// How many first-token observations the percentiles do not rank: the ones in rolled-up
    /// days, which keep a sum and a count but no individual request.
    fn unranked_observations(&self) -> Option<u64> {
        let ranked = self
            .analysis
            .latency
            .period
            .map_or(0, |period| u64::from(period.samples));
        let unranked = self.analysis.totals.ttft_count.saturating_sub(ranked);
        (unranked > 0).then_some(unranked)
    }

    /// The percentiles of each day of the day charts, in the order of `self.days`.
    fn day_quantiles(&self) -> Vec<Option<Quantiles>> {
        let by_day: BTreeMap<&str, TtftQuantiles> = self
            .analysis
            .latency
            .days
            .iter()
            .map(|day| (day.day.as_str(), day.ttft))
            .collect();
        self.days
            .iter()
            .map(|(day, _)| {
                by_day.get(day.to_string().as_str()).map(|q| Quantiles {
                    samples: q.samples,
                    p50_ms: q.p50_ms,
                    p95_ms: q.p95_ms,
                })
            })
            .collect()
    }

    /// The Project x Model cells, projects and models dearest first on the basis in use, a
    /// column for the models that are not columns, and a row of totals.
    fn matrix_view(&self, names: &Names<'_>) -> MatrixView {
        let matrix = &self.analysis.matrix;
        let width = matrix.width();
        let cell = |row: usize, column: usize| &matrix.cells[row * width + column];
        let sum_of = |parts: &[&UsageTotals]| {
            let mut sum = UsageTotals::default();
            for part in parts {
                add(&mut sum, part);
            }
            sum
        };
        let cost = |totals: &UsageTotals| {
            (
                cost_micro(totals, self.basis),
                totals.input_tokens + totals.output_tokens,
            )
        };
        let mut columns: Vec<usize> = (0..matrix.models.len()).collect();
        columns.sort_by_key(|&column| {
            // The cells of the projects that are not rows count as much as the rows, so that the
            // order of the columns is the order of their totals.
            let mut parts: Vec<&UsageTotals> = (0..matrix.projects.len())
                .map(|row| cell(row, column))
                .collect();
            parts.extend(matrix.other_projects.get(column));
            std::cmp::Reverse(cost(&sum_of(&parts)))
        });
        let has_other_column = matrix.models_omitted > 0
            || (0..matrix.projects.len()).any(|row| cell(row, width - 1).requests > 0)
            || matrix
                .other_projects
                .last()
                .is_some_and(|other| other.requests > 0);
        let mut order: Vec<usize> = columns.clone();
        if has_other_column {
            order.push(width - 1);
        }
        let mut rows: Vec<usize> = (0..matrix.projects.len()).collect();
        rows.sort_by_key(|&row| {
            let parts: Vec<&UsageTotals> = (0..width).map(|column| cell(row, column)).collect();
            (
                matrix.projects[row] == UsageGroupKey::Unknown,
                std::cmp::Reverse(cost(&sum_of(&parts))),
            )
        });
        let mut titles: Vec<String> = columns
            .iter()
            .map(|&column| self.model_name(&matrix.models[column]))
            .collect();
        if has_other_column {
            titles.push("Other models".to_owned());
        }
        titles.push("Total".to_owned());
        let build = |label: String, parts: Vec<&UsageTotals>| {
            let mut cells: Vec<UsageCells> = order
                .iter()
                .map(|&column| cells_on(parts[column], self.basis))
                .collect();
            cells.push(cells_on(&sum_of(&parts), self.basis));
            MatrixRow { label, cells }
        };
        let mut view_rows = Vec::new();
        let mut column_totals: Vec<UsageTotals> = vec![UsageTotals::default(); width];
        for &row in &rows {
            let label = match &matrix.projects[row] {
                UsageGroupKey::Value(project) => names.label(Dimension::Project, project),
                UsageGroupKey::Unknown => "Unknown".to_owned(),
                UsageGroupKey::RolledUp => "Rolled up".to_owned(),
            };
            let parts: Vec<&UsageTotals> = (0..width).map(|column| cell(row, column)).collect();
            for (total, part) in column_totals.iter_mut().zip(&parts) {
                add(total, part);
            }
            view_rows.push(build(label, parts));
        }
        let mut footer = Vec::new();
        if !matrix.other_projects.is_empty() {
            let parts: Vec<&UsageTotals> = matrix.other_projects.iter().collect();
            for (total, part) in column_totals.iter_mut().zip(&parts) {
                add(total, part);
            }
            footer.push(build(
                format!("Other projects ({} more)", matrix.projects_omitted),
                parts,
            ));
        }
        footer.push(build("Total".to_owned(), column_totals.iter().collect()));
        MatrixView {
            row_title: "Project",
            columns: titles,
            rows: view_rows,
            footer,
        }
    }
}

/// What Rolled up holds: what no named thread owns although it is counted.
fn rolled_up_hint() -> String {
    format!(
        "requests of days the roll-up already folded, and retained detail older than {THREAD_USAGE_DAYS} days; neither can be attributed to a thread."
    )
}

const fn unknown_hint(dimension: Dimension) -> &'static str {
    match dimension {
        Dimension::Thread => "requests whose run no thread owns.",
        Dimension::Project => "requests whose thread has no project, or that no thread owns.",
        Dimension::Role => "requests recorded without an agent role.",
        Dimension::Purpose => "requests recorded without a purpose.",
        _ => "requests the ledger records no value for.",
    }
}

/// A model of a provider, with the percentiles of its first-token times.
type ModelRow = (String, UsageTotals, Option<TtftQuantiles>);

/// What a p95 cell says: the figure and how many requests it ranks.
fn with_p95(cells: UsageCells, ttft: Option<TtftQuantiles>) -> UsageCells {
    UsageCells {
        ttft_p95_ms: ttft.map(|q| u64::from(q.p95_ms)),
        ttft_ranked: ttft.map_or(0, |q| u64::from(q.samples)),
        ..cells
    }
}

/// The Latency section of the Charts page: the percentiles of the period, of each day, and a
/// scatter of the first-token time against the duration. The percentiles rank every retained
/// request that observed a first-token time, never the scatter's sample.
fn render_latency(ui: &mut Ui, data: &AnalysisData) {
    let latency = &data.analysis.latency;
    section(
        ui,
        "Latency",
        "Time to first token (TTFT) of the retained requests; percentiles are nearest rank. This TTFT counts visible output only, not reasoning.",
    );
    let Some(period) = latency.period else {
        let observed = data.analysis.totals.ttft_count;
        ui.label(muted(if observed > 0 {
            format!(
                "{observed} requests observed a first-token time, all in rolled-up days; those keep no individual request, so there is no percentile."
            )
        } else {
            "No request observed a first-token time in this period.".to_owned()
        }));
        return;
    };
    ui.label(format!(
        "p50 {} · p95 {} over {} retained requests",
        crate::format::latency(f64::from(period.p50_ms)),
        crate::format::latency(f64::from(period.p95_ms)),
        period.samples
    ));
    if let Some(unranked) = data.unranked_observations() {
        ui.label(muted(format!(
            "{unranked} more observations are in rolled-up days, which keep no individual request, so they are not ranked."
        )));
    }
    let days = |ui: &mut Ui| {
        section(
            ui,
            "TTFT by day",
            "p50 and p95 of each day; a day without a ranked request is a gap, not zero",
        );
        if let Some(first) = data.first {
            usage_widgets::percentile_chart(
                ui,
                "core-usage-analysis-ttft-days",
                first,
                &data.day_quantiles(),
            );
        }
    };
    let scatter = |ui: &mut Ui| {
        section(
            ui,
            "TTFT vs duration",
            "Each dot is one request: time to first token against its whole duration",
        );
        let points: Vec<(u32, u32)> = latency.scatter.iter().map(|p| (p.0, p.1)).collect();
        usage_widgets::scatter_chart(ui, "core-usage-analysis-ttft-scatter", &points);
        ui.label(muted(scatter_caption(
            latency.scatter.len(),
            latency.scatter_population,
        )));
    };
    if ui.available_width() >= TWO_COLUMNS {
        ui.columns(2, |columns| {
            days(&mut columns[0]);
            scatter(&mut columns[1]);
        });
    } else {
        days(ui);
        scatter(ui);
    }
}

/// How much of the population the scatter draws; the statistics above it are never from it.
fn scatter_caption(drawn: usize, population: u32) -> String {
    if (drawn as u64) < u64::from(population) {
        format!(
            "{drawn} of {population} requests drawn, always the same ones for the same ledger; the percentiles rank all of them."
        )
    } else {
        format!("All {population} requests drawn.")
    }
}

/// The price note and the older-days note, under the charts and the table alike.
fn notes(ui: &mut Ui, data: &AnalysisData) {
    if let Some(note) = data.price_note() {
        ui.label(muted(note));
    }
}

/// The Charts page: distribution, the leading models by day, the cache hit rate, and the
/// Project x Model cells.
pub(super) fn render_charts(
    ui: &mut Ui,
    data: &AnalysisData,
    distribution: &mut Dimension,
    names: &Names<'_>,
) {
    notes(ui, data);
    section(
        ui,
        "Distribution",
        "Share of cost (or tokens when nothing is priced): the top five, Other, Unknown and Rolled up",
    );
    ui.horizontal(|ui| {
        ui.label(muted("By"));
        egui::ComboBox::from_id_salt("usage-analysis-distribution")
            .selected_text(distribution.label())
            .show_ui(ui, |ui| {
                for candidate in Dimension::DISTRIBUTION {
                    ui.selectable_value(distribution, candidate, candidate.label());
                }
            });
    });
    let rows = data.shares(*distribution, names);
    let (headline, caption) = data.donut_center();
    let name = format!("Distribution by {}", distribution.label().to_lowercase());
    let ranking = |ui: &mut Ui| {
        usage_widgets::ranking(ui, ("usage-analysis-ranking", distribution.label()), &rows);
    };
    if ui.available_width() >= SIDE_BY_SIDE {
        ui.horizontal_top(|ui| {
            usage_widgets::donut(ui, &rows, (&headline, caption), &name);
            ui.vertical(ranking);
        });
    } else {
        usage_widgets::donut(ui, &rows, (&headline, caption), &name);
        ranking(ui);
    }
    if let Some(note) = data.table_note(*distribution, names) {
        ui.label(muted(note));
    }
    if let Some(first) = data.first {
        let models = |ui: &mut Ui| {
            section(
                ui,
                "Top models by day",
                "Cost per day of the five dearest models; the other models are summed as Other models",
            );
            if let Some(from) = data.trend_first {
                usage_widgets::model_cost_chart(
                    ui,
                    "core-usage-analysis-models",
                    from,
                    &data.trend,
                );
                if data.trend_first != data.first {
                    ui.label(muted(format!(
                        "The models are listed for the newest days only, from {from}; older days are in the totals."
                    )));
                }
                if data.trend_unpriced() {
                    ui.label(muted(
                        "A model's day with an unknown or partial price is drawn at its known cost (marked * on hover).",
                    ));
                }
            }
        };
        let cache = |ui: &mut Ui| {
            section(
                ui,
                "Cache hit rate",
                "Share of the input served from cache, per day; a day without input is a gap, not zero",
            );
            usage_widgets::cache_hit_chart(ui, "core-usage-analysis-cache", first, &data.days);
        };
        if ui.available_width() >= TWO_COLUMNS {
            ui.columns(2, |columns| {
                models(&mut columns[0]);
                cache(&mut columns[1]);
            });
        } else {
            models(ui);
            cache(ui);
        }
        if data.analysis.days_omitted > 0 {
            ui.label(muted(format!(
                "{} older days are not shown.",
                data.analysis.days_omitted
            )));
        }
    }
    render_latency(ui, data);
    section(
        ui,
        "Project × Model",
        "What each project used of each model, in the cost of the basis in use",
    );
    usage_widgets::matrix(ui, "core-usage-analysis-matrix", &data.matrix_view(names));
}

pub(super) struct TableControls<'a> {
    pub dimension: &'a mut Dimension,
    pub show_models: &'a mut bool,
    pub sort: &'a mut Option<(SortColumn, bool)>,
}

/// The Table page: the old Breakdown, by day, week, month or one of the dimensions.
pub(super) fn render_table(
    ui: &mut Ui,
    data: &AnalysisData,
    controls: TableControls<'_>,
    names: &Names<'_>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(muted("Group by"));
        egui::ComboBox::from_id_salt("usage-dimension")
            .selected_text(controls.dimension.label())
            .show_ui(ui, |ui| {
                for dimension in Dimension::TABLE {
                    ui.selectable_value(&mut *controls.dimension, dimension, dimension.label());
                }
            });
        if *controls.dimension == Dimension::Provider {
            ui.checkbox(&mut *controls.show_models, "Model breakdown");
        }
    });
    ui.separator();
    let dimension = *controls.dimension;
    let rows = data.rows(dimension, names);
    egui::ScrollArea::horizontal()
        .id_salt("core-usage-breakdown-scroll")
        .show(ui, |ui| {
            breakdown_table(
                ui,
                "core-usage-breakdown",
                dimension.label(),
                &rows,
                &data.total_cells(),
                controls.sort,
                dimension == Dimension::Provider && *controls.show_models,
                false,
            );
        });
    notes(ui, data);
    if let Some(note) = data.table_note(dimension, names) {
        ui.label(muted(note));
    }
    if let Some(note) = data.p95_note(dimension) {
        ui.label(muted(note));
    }
}

#[cfg(test)]
mod tests;
