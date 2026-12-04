//! The Overview and Breakdown of the Usage tab, from the core's usage summary.
//!
//! The summary lists days with usage (oldest first) and models; the legacy Usage tab
//! reads every request instead. What it groups by that the summary does not carry
//! (project, thread, role, purpose) is not offered.
//!
//! Costs come in two bases, chosen by the reader and carried by the same summary: what
//! the ledger recorded with each request, and the same requests at the prices in force
//! when the summary was read. Switching changes only what is shown, never the question.
use std::collections::BTreeMap;

use egui::Ui;
use workbench_protocol::namespaces::diagnostics::{CurrentCost, UsageSummary, UsageTotals};

use crate::model::local_day::LocalDay;
use crate::panes::usage_widgets::{
    self, ShareRow, SortColumn, TILE_WIDTH, TableRow, Tile, UsageCells, activity_grid,
    breakdown_table, daily_cost_chart, daily_request_health_chart, daily_token_chart, entity_color,
    other_color, overview_tiles_over, section, tiles,
};
use crate::theme::text::muted;

/// Which price the costs of the Overview and Breakdown are at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum CostBasis {
    /// The price recorded with each request when it completed.
    #[default]
    Recorded,
    /// Today's price, applied to the same requests.
    Current,
}

impl CostBasis {
    pub(super) const ALL: [Self; 2] = [Self::Recorded, Self::Current];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Recorded => "Recorded",
            Self::Current => "Current price",
        }
    }

    const fn cost_title(self) -> &'static str {
        match self {
            Self::Recorded => "Cost",
            Self::Current => "Cost now",
        }
    }
}

/// The cost of `totals` on `basis`, in millionths of a dollar.
fn cost_micro(totals: &UsageTotals, basis: CostBasis) -> u64 {
    match (basis, &totals.current) {
        (CostBasis::Current, Some(current)) => current.cost_micro_usd,
        _ => totals.recorded_cost_micro_usd,
    }
}

/// The recorded cost of `totals`; what the footer and the scoped views show.
pub(super) fn cells(totals: &UsageTotals) -> UsageCells {
    cells_on(totals, CostBasis::Recorded)
}

pub(super) fn cells_on(totals: &UsageTotals, basis: CostBasis) -> UsageCells {
    #[allow(clippy::cast_precision_loss)]
    let cost = cost_micro(totals, basis) as f64 / 1_000_000.0;
    let (lower_bound, approximate, cost_unknown) = match (basis, &totals.current) {
        (CostBasis::Current, Some(current)) => {
            // Nothing priced but something missing: the cost is unknown, not zero. A
            // reported-zero request is priced (at zero), so it keeps `$0.00`.
            let missing = current.unpriced_tokens > 0 || totals.unreported_requests > 0;
            (
                missing || current.partial_requests > 0,
                current.approx_requests > 0,
                missing && current.priced_requests == 0,
            )
        }
        _ => (
            totals.unpriced_tokens > 0 || totals.unreported_requests > 0,
            false,
            false,
        ),
    };
    UsageCells {
        requests: totals.requests,
        failed: totals.failed,
        input: totals.input_tokens,
        output: totals.output_tokens,
        cache_read: totals.cache_read_tokens,
        cache_write: totals.cache_write_tokens,
        reasoning: totals.reasoning_tokens,
        cost,
        lower_bound,
        approximate,
        cost_unknown,
        ttft_ms: totals.ttft_sum_ms.checked_div(totals.ttft_count),
        ttft_count: totals.ttft_count,
    }
}

pub(super) fn add(into: &mut UsageTotals, other: &UsageTotals) {
    into.requests += other.requests;
    into.failed += other.failed;
    into.input_tokens += other.input_tokens;
    into.output_tokens += other.output_tokens;
    into.cache_read_tokens += other.cache_read_tokens;
    into.cache_write_tokens += other.cache_write_tokens;
    into.reasoning_tokens += other.reasoning_tokens;
    into.recorded_cost_micro_usd += other.recorded_cost_micro_usd;
    into.unpriced_tokens += other.unpriced_tokens;
    into.unreported_requests += other.unreported_requests;
    into.ttft_sum_ms += other.ttft_sum_ms;
    into.ttft_count += other.ttft_count;
    if let Some(current) = &other.current {
        let into = into.current.get_or_insert_default();
        into.cost_micro_usd += current.cost_micro_usd;
        into.approx_cost_micro_usd += current.approx_cost_micro_usd;
        into.approx_requests += current.approx_requests;
        into.unpriced_tokens += current.unpriced_tokens;
        into.partial_requests += current.partial_requests;
        into.priced_requests += current.priced_requests;
    }
}

pub(super) fn subtract(from: &UsageTotals, part: &UsageTotals) -> UsageTotals {
    let current = |from: &CurrentCost, part: Option<&CurrentCost>| {
        let part = part.cloned().unwrap_or_default();
        CurrentCost {
            cost_micro_usd: from.cost_micro_usd.saturating_sub(part.cost_micro_usd),
            approx_cost_micro_usd: from
                .approx_cost_micro_usd
                .saturating_sub(part.approx_cost_micro_usd),
            approx_requests: from.approx_requests.saturating_sub(part.approx_requests),
            unpriced_tokens: from.unpriced_tokens.saturating_sub(part.unpriced_tokens),
            partial_requests: from.partial_requests.saturating_sub(part.partial_requests),
            priced_requests: from.priced_requests.saturating_sub(part.priced_requests),
        }
    };
    UsageTotals {
        requests: from.requests.saturating_sub(part.requests),
        failed: from.failed.saturating_sub(part.failed),
        input_tokens: from.input_tokens.saturating_sub(part.input_tokens),
        output_tokens: from.output_tokens.saturating_sub(part.output_tokens),
        cache_read_tokens: from
            .cache_read_tokens
            .saturating_sub(part.cache_read_tokens),
        cache_write_tokens: from
            .cache_write_tokens
            .saturating_sub(part.cache_write_tokens),
        reasoning_tokens: from.reasoning_tokens.saturating_sub(part.reasoning_tokens),
        recorded_cost_micro_usd: from
            .recorded_cost_micro_usd
            .saturating_sub(part.recorded_cost_micro_usd),
        unpriced_tokens: from.unpriced_tokens.saturating_sub(part.unpriced_tokens),
        unreported_requests: from
            .unreported_requests
            .saturating_sub(part.unreported_requests),
        ttft_sum_ms: from.ttft_sum_ms.saturating_sub(part.ttft_sum_ms),
        ttft_count: from.ttft_count.saturating_sub(part.ttft_count),
        current: from
            .current
            .as_ref()
            .map(|from_current| current(from_current, part.current.as_ref())),
    }
}

fn total_tokens(totals: &UsageTotals) -> u64 {
    totals.input_tokens + totals.output_tokens
}

fn cost_order(
    basis: CostBasis,
    left: (&str, &UsageTotals),
    right: (&str, &UsageTotals),
) -> std::cmp::Ordering {
    cost_micro(right.1, basis)
        .cmp(&cost_micro(left.1, basis))
        .then_with(|| total_tokens(right.1).cmp(&total_tokens(left.1)))
        .then_with(|| left.0.cmp(right.0))
}

fn by_cost(
    basis: CostBasis,
    left: &(String, UsageTotals),
    right: &(String, UsageTotals),
) -> std::cmp::Ordering {
    cost_order(basis, (&left.0, &left.1), (&right.0, &right.1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Group {
    #[default]
    Day,
    Week,
    Month,
    Provider,
    Model,
}

impl Group {
    pub(super) const ALL: [Self; 5] = [
        Self::Day,
        Self::Week,
        Self::Month,
        Self::Provider,
        Self::Model,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Day => "Day",
            Self::Week => "Week",
            Self::Month => "Month",
            Self::Provider => "Provider",
            Self::Model => "Model",
        }
    }

    const fn is_time(self) -> bool {
        matches!(self, Self::Day | Self::Week | Self::Month)
    }
}

pub(super) struct UsageData {
    pub summary: UsageSummary,
    basis: CostBasis,
    listed: Vec<(LocalDay, UsageTotals)>,
    /// Every day of the range, a day without usage as zeros.
    filled: Vec<(LocalDay, UsageTotals)>,
    first: Option<LocalDay>,
    days: Vec<(LocalDay, UsageCells)>,
    range_days: usize,
}

impl UsageData {
    pub(super) fn new(summary: UsageSummary, basis: CostBasis) -> Self {
        let listed: Vec<(LocalDay, UsageTotals)> = summary
            .days
            .iter()
            .filter_map(|day| Some((LocalDay::parse(&day.day)?, day.totals.clone())))
            .collect();
        let filled = fill_days(&summary, &listed);
        let range_days = match (
            LocalDay::parse(&summary.from_day),
            LocalDay::parse(&summary.to_day),
        ) {
            (Some(from), Some(to)) if to >= from => {
                usize::try_from(to.days_since(from) + 1).unwrap_or(filled.len())
            }
            _ => filled.len(),
        };
        Self {
            range_days,
            first: filled.first().map(|(day, _)| *day),
            days: day_cells(&filled, basis),
            filled,
            basis,
            listed,
            summary,
        }
    }

    pub(super) fn set_basis(&mut self, basis: CostBasis) {
        if self.basis != basis {
            self.basis = basis;
            self.days = day_cells(&self.filled, basis);
        }
    }

    /// What the costs of `basis` leave out or approximate, to say it where they are shown.
    fn price_note(&self) -> Option<String> {
        let current = self.summary.totals.current.as_ref()?;
        if self.basis != CostBasis::Current || current.approx_requests == 0 {
            return None;
        }
        Some(format!(
            "Current price: {} requests from rolled-up days are approximate (~): each day is priced at the standard base price per token kind, because the size and speed tier of its requests are no longer known.",
            current.approx_requests
        ))
    }

    fn overview_tiles(&self) -> Vec<Tile> {
        overview_tiles_over(
            &cells_on(&self.summary.totals, self.basis),
            &self.days,
            self.range_days,
            self.basis.cost_title(),
        )
    }

    pub(super) fn rows(&self, group: Group) -> Vec<TableRow> {
        if group.is_time() {
            let mut groups: BTreeMap<String, UsageTotals> = BTreeMap::new();
            for (day, totals) in &self.listed {
                let key = match group {
                    Group::Week => format!("Week of {}", day.week_start()),
                    Group::Month => day.month_label(),
                    _ => day.to_string(),
                };
                add(groups.entry(key).or_default(), totals);
            }
            return groups
                .into_iter()
                .rev()
                .map(|(label, totals)| TableRow {
                    label,
                    cells: cells_on(&totals, self.basis),
                    children: Vec::new(),
                })
                .collect();
        }
        let mut children: BTreeMap<&str, Vec<(String, UsageTotals)>> = BTreeMap::new();
        if group == Group::Provider {
            for model in &self.summary.models {
                children
                    .entry(&model.provider)
                    .or_default()
                    .push((model.model.clone(), model.totals.clone()));
            }
        }
        self.grouped(group)
            .into_iter()
            .map(|(label, totals)| {
                let mut models = children.remove(label.as_str()).unwrap_or_default();
                models.sort_by(|left, right| by_cost(self.basis, left, right));
                TableRow {
                    cells: cells_on(&totals, self.basis),
                    children: models
                        .iter()
                        .map(|(model, totals)| (model.clone(), cells_on(totals, self.basis)))
                        .collect(),
                    label,
                }
            })
            .collect()
    }

    /// The five largest groups of `group` (Model or Provider) by cost, or by tokens when
    /// nothing is priced, and the rest folded into "Other" with the models the summary
    /// left out.
    pub(super) fn shares(&self, group: Group) -> Vec<ShareRow> {
        const LIMIT: usize = 5;
        let total = &self.summary.totals;
        let basis = self.basis;
        let priced = cost_micro(total, basis) > 0;
        #[allow(clippy::cast_precision_loss)]
        let weight = |totals: &UsageTotals| {
            if priced {
                cost_micro(totals, basis) as f64
            } else {
                total_tokens(totals) as f64
            }
        };
        let whole = weight(total);
        let fraction = |totals: &UsageTotals| {
            if whole > 0.0 {
                weight(totals) / whole
            } else {
                0.0
            }
        };
        let mut ranked = self.grouped(group);
        // Colours follow the cost order, as the legacy tab's stable order does.
        let order: Vec<String> = ranked.iter().map(|(key, _)| key.clone()).collect();
        ranked.sort_by(|left, right| weight(&right.1).total_cmp(&weight(&left.1)));
        let folded = ranked.len() > LIMIT || self.summary.models_omitted > 0;
        let mut shown = UsageTotals::default();
        let mut rows = Vec::new();
        for (key, totals) in ranked.into_iter().take(LIMIT) {
            add(&mut shown, &totals);
            rows.push(ShareRow {
                color: entity_color(&order, &key),
                label: key,
                fraction: fraction(&totals),
                cells: cells_on(&totals, basis),
            });
        }
        if folded {
            let rest = subtract(total, &shown);
            rows.push(ShareRow {
                label: "Other".to_owned(),
                color: other_color(),
                fraction: fraction(&rest),
                cells: cells_on(&rest, basis),
            });
        }
        rows
    }

    fn grouped(&self, group: Group) -> Vec<(String, UsageTotals)> {
        let mut groups: BTreeMap<String, UsageTotals> = BTreeMap::new();
        for model in &self.summary.models {
            let key = if group == Group::Provider {
                &model.provider
            } else {
                &model.model
            };
            add(groups.entry(key.clone()).or_default(), &model.totals);
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by(|left, right| by_cost(self.basis, left, right));
        groups
    }
}

fn day_cells(filled: &[(LocalDay, UsageTotals)], basis: CostBasis) -> Vec<(LocalDay, UsageCells)> {
    filled
        .iter()
        .map(|(day, totals)| (*day, cells_on(totals, basis)))
        .collect()
}

/// Every day from the start of the range (or the oldest listed day when older ones
/// were left out) to its end, a day without usage counting zero.
fn fill_days(
    summary: &UsageSummary,
    listed: &[(LocalDay, UsageTotals)],
) -> Vec<(LocalDay, UsageTotals)> {
    let oldest = listed.first().map(|(day, _)| *day);
    let from = if summary.days_omitted > 0 {
        oldest
    } else {
        LocalDay::parse(&summary.from_day).or(oldest)
    };
    let to = LocalDay::parse(&summary.to_day).or_else(|| listed.last().map(|(day, _)| *day));
    let (Some(from), Some(to)) = (from, to) else {
        return listed.to_vec();
    };
    let mut listed = listed.iter().peekable();
    let mut days = Vec::new();
    let mut day = from;
    while day <= to {
        while listed.next_if(|(listed, _)| *listed < day).is_some() {}
        let totals = listed
            .next_if(|(listed, _)| *listed == day)
            .map(|(_, totals)| totals.clone())
            .unwrap_or_default();
        days.push((day, totals));
        day = day.add_days(1);
    }
    days
}

pub(super) fn render_overview(ui: &mut Ui, data: &UsageData, distribution: &mut Group) {
    tiles(
        ui,
        card_width(ui.available_width(), ui.spacing().item_spacing.x),
        data.overview_tiles(),
    );
    price_note(ui, data);
    if data.summary.days_omitted > 0 {
        ui.label(muted(format!(
            "{} older days are not shown.",
            data.summary.days_omitted
        )));
    }
    if let Some(first) = data.first {
        section(
            ui,
            "Token activity",
            "Input split by cache use, plus output; one bar per day",
        );
        daily_token_chart(ui, "core-usage-daily-tokens", first, &data.days);
        section(
            ui,
            "Request health",
            "Requests per day, the failed ones in red; a day without requests is marked as no data",
        );
        daily_request_health_chart(ui, "core-usage-request-health", first, &data.days);
        section(ui, "Daily cost", "Estimated cost per day in USD");
        daily_cost_chart(ui, "core-usage-daily-cost", first, &data.days);
        section(
            ui,
            "Activity",
            "Total tokens per day; darker cells used less",
        );
        activity_grid(ui, "core-usage-activity", &data.days);
    }
    section(
        ui,
        "Distribution",
        "Share of cost (or tokens when nothing is priced); the top five plus Other",
    );
    ui.horizontal(|ui| {
        ui.label(muted("By"));
        egui::ComboBox::from_id_salt("usage-distribution")
            .selected_text(distribution.label())
            .show_ui(ui, |ui| {
                for candidate in [Group::Model, Group::Provider] {
                    ui.selectable_value(distribution, candidate, candidate.label());
                }
            });
    });
    usage_widgets::share_list(
        ui,
        ("core-usage-shares", distribution.label()),
        &data.shares(*distribution),
    );
    models_note(ui, data);
}

pub(super) struct BreakdownControls<'a> {
    pub group: &'a mut Group,
    pub show_models: &'a mut bool,
    pub sort: &'a mut Option<(SortColumn, bool)>,
}

pub(super) fn render_breakdown(ui: &mut Ui, data: &UsageData, controls: BreakdownControls<'_>) {
    ui.horizontal_wrapped(|ui| {
        ui.label(muted("Group by"));
        egui::ComboBox::from_id_salt("usage-dimension")
            .selected_text(controls.group.label())
            .show_ui(ui, |ui| {
                for group in Group::ALL {
                    ui.selectable_value(&mut *controls.group, group, group.label());
                }
            });
        if *controls.group == Group::Provider {
            ui.checkbox(&mut *controls.show_models, "Model breakdown");
        }
    });
    ui.separator();
    let group = *controls.group;
    let rows = data.rows(group);
    egui::ScrollArea::horizontal()
        .id_salt("core-usage-breakdown-scroll")
        .show(ui, |ui| {
            breakdown_table(
                ui,
                "core-usage-breakdown",
                group.label(),
                &rows,
                &cells_on(&data.summary.totals, data.basis),
                controls.sort,
                group == Group::Provider && *controls.show_models,
                false,
            );
        });
    price_note(ui, data);
    if group.is_time() {
        if data.summary.days_omitted > 0 {
            ui.label(muted(format!(
                "{} older days are not shown.",
                data.summary.days_omitted
            )));
        }
    } else {
        models_note(ui, data);
    }
}

/// The inner width of one of the four cards that share `available` in one row, two rows of
/// two or a column of one when the pane is too narrow for four.
fn card_width(available: f32, spacing: f32) -> f32 {
    /// The padding and margin the frame of a card adds around its content (`tiles`).
    const FRAME: f32 = 20.0;
    let columns =
        (((available + spacing) / (TILE_WIDTH + FRAME + spacing)).floor() as usize).clamp(1, 4);
    let columns = if columns == 3 { 2 } else { columns };
    let share = (available - spacing * (columns - 1) as f32) / columns as f32;
    // A pixel short of the share, so that float rounding never drops the last column.
    (share - FRAME - 1.0).max(TILE_WIDTH)
}

fn price_note(ui: &mut Ui, data: &UsageData) {
    if let Some(note) = data.price_note() {
        ui.label(muted(note));
    }
}

fn models_note(ui: &mut Ui, data: &UsageData) {
    if data.summary.models_omitted > 0 {
        ui.label(muted(format!(
            "{} less used models are not shown.",
            data.summary.models_omitted
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::namespaces::diagnostics::{UsageDay, UsageModel, UsageRange};

    fn totals(requests: u64, input: u64, micro_usd: u64) -> UsageTotals {
        UsageTotals {
            requests,
            input_tokens: input,
            output_tokens: 10,
            recorded_cost_micro_usd: micro_usd,
            ..Default::default()
        }
    }

    fn recorded(summary: UsageSummary) -> UsageData {
        UsageData::new(summary, CostBasis::Recorded)
    }

    fn day(label: &str, totals: UsageTotals) -> UsageDay {
        UsageDay {
            day: label.into(),
            totals,
        }
    }

    fn model(provider: &str, name: &str, totals: UsageTotals) -> UsageModel {
        UsageModel {
            provider: provider.into(),
            model: name.into(),
            totals,
        }
    }

    fn summary(from: &str, to: &str, days: Vec<UsageDay>, models: Vec<UsageModel>) -> UsageSummary {
        let mut total = UsageTotals::default();
        for day in &days {
            add(&mut total, &day.totals);
        }
        UsageSummary {
            range: UsageRange::Last7Days,
            from_day: from.into(),
            to_day: to.into(),
            totals: total,
            days,
            days_omitted: 0,
            models,
            models_omitted: 0,
            facets: Default::default(),
            rolled_up_requests_excluded: 0,
            older_requests_excluded: 0,
        }
    }

    fn day_labels(data: &UsageData) -> Vec<(String, u64)> {
        data.days
            .iter()
            .map(|(day, cells)| (day.to_string(), cells.requests))
            .collect()
    }

    #[test]
    fn days_without_usage_fill_the_range_and_omitted_days_start_it_at_the_oldest_listed() {
        let days = vec![
            day("2026-10-15", totals(2, 100, 0)),
            day("2026-10-17", totals(3, 100, 0)),
        ];
        let data = recorded(summary("2026-10-14", "2026-10-18", days.clone(), vec![]));
        assert_eq!(
            day_labels(&data),
            [
                ("2026-10-14".into(), 0),
                ("2026-10-15".into(), 2),
                ("2026-10-16".into(), 0),
                ("2026-10-17".into(), 3),
                ("2026-10-18".into(), 0),
            ]
        );

        let mut cut = summary("2026-01-01", "2026-10-18", days, vec![]);
        cut.days_omitted = 40;
        assert_eq!(day_labels(&recorded(cut))[0], ("2026-10-15".into(), 2));

        let empty = recorded(summary("2026-10-18", "2026-10-18", vec![], vec![]));
        assert_eq!(day_labels(&empty), [("2026-10-18".into(), 0)]);
    }

    #[test]
    fn the_cost_per_day_spans_the_whole_range_when_older_days_are_omitted() {
        let mut cut = summary(
            "2026-10-09",
            "2026-10-18",
            vec![day("2026-10-17", totals(1, 100, 2_000_000))],
            vec![],
        );
        cut.totals = totals(5, 500, 10_000_000);
        cut.days_omitted = 4;
        let data = recorded(cut);
        assert_eq!(data.days.len(), 2);
        assert_eq!(data.overview_tiles()[2].detail, "$1.00 / day");
    }

    #[test]
    fn micro_dollars_read_as_the_legacy_costs_and_unknown_prices_make_a_lower_bound() {
        assert_eq!(cells(&totals(1, 0, 1_500_000)).cost_label(), "$1.50");
        assert_eq!(cells(&totals(1, 0, 4_200)).cost_label(), "$0.0042");
        let unpriced = UsageTotals {
            unpriced_tokens: 5,
            ..totals(1, 0, 1_500_000)
        };
        assert_eq!(cells(&unpriced).cost_label(), "$1.50*");
        let unreported = UsageTotals {
            unreported_requests: 1,
            ..totals(1, 0, 0)
        };
        assert_eq!(cells(&unreported).cost_label(), "$0.00*");

        let cache = UsageTotals {
            cache_read_tokens: 30,
            cache_write_tokens: 20,
            ..totals(1, 100, 0)
        };
        assert_eq!(cells(&cache).uncached_input(), 50);
        assert_eq!(cells(&totals(1, 0, 0)).cache_hit_rate(), None);
    }

    #[test]
    fn weeks_and_months_group_the_listed_days_newest_first() {
        let data = recorded(summary(
            "2026-09-28",
            "2026-10-05",
            vec![
                day("2026-09-28", totals(1, 10, 0)),
                day("2026-10-04", totals(2, 10, 0)),
                day("2026-10-05", totals(4, 10, 0)),
            ],
            vec![],
        ));
        let rows = |group| {
            data.rows(group)
                .into_iter()
                .map(|row| (row.label, row.cells.requests))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows(Group::Day),
            [
                ("2026-10-05".into(), 4),
                ("2026-10-04".into(), 2),
                ("2026-09-28".into(), 1),
            ]
        );
        assert_eq!(
            rows(Group::Week),
            [
                ("Week of 2026-10-05".into(), 4),
                ("Week of 2026-09-28".into(), 3),
            ]
        );
        assert_eq!(
            rows(Group::Month),
            [("2026-10".into(), 6), ("2026-09".into(), 1)]
        );
    }

    #[test]
    fn providers_sum_their_models_most_expensive_first_and_models_sum_across_providers() {
        let data = recorded(summary(
            "2026-10-14",
            "2026-10-14",
            vec![],
            vec![
                model("anthropic", "opus", totals(1, 10, 3_000_000)),
                model("openrouter", "opus", totals(2, 10, 500_000)),
                model("openrouter", "gpt", totals(4, 10, 1_000_000)),
            ],
        ));
        let providers = data.rows(Group::Provider);
        let view: Vec<_> = providers
            .iter()
            .map(|row| {
                (
                    row.label.as_str(),
                    row.cells.cost_label(),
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
                ("anthropic", "$3.00".to_owned(), vec!["opus"]),
                ("openrouter", "$1.50".to_owned(), vec!["gpt", "opus"]),
            ]
        );
        let models: Vec<_> = data
            .rows(Group::Model)
            .into_iter()
            .map(|row| (row.label, row.cells.requests, row.children.len()))
            .collect();
        assert_eq!(models, [("opus".into(), 3, 0), ("gpt".into(), 4, 0)]);
    }

    fn shares_of(models: Vec<UsageModel>, omitted: u32) -> Vec<(String, String)> {
        let mut summary = summary("2026-10-14", "2026-10-14", vec![], models.clone());
        for model in &models {
            add(&mut summary.totals, &model.totals);
        }
        summary.models_omitted = omitted;
        recorded(summary)
            .shares(Group::Model)
            .into_iter()
            .map(|row| (row.label, format!("{:.2}", row.fraction)))
            .collect()
    }

    #[test]
    fn the_five_largest_models_are_shown_and_the_rest_is_other() {
        let models: Vec<_> = (1..=6)
            .map(|n| model("p", &format!("m{n}"), totals(1, 10, n * 1_000_000)))
            .collect();
        let shares = shares_of(models, 0);
        let labels: Vec<_> = shares.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["m6", "m5", "m4", "m3", "m2", "Other"]);
        assert_eq!(shares[0].1, format!("{:.2}", 6.0 / 21.0));
        assert_eq!(shares[5].1, format!("{:.2}", 1.0 / 21.0));
    }

    #[test]
    fn without_prices_shares_follow_tokens_and_omitted_models_fold_into_other() {
        let shares = shares_of(
            vec![
                model("p", "small", totals(1, 10, 0)),
                model("p", "large", totals(1, 90, 0)),
            ],
            2,
        );
        assert_eq!(
            shares,
            [
                ("large".to_owned(), "0.83".to_owned()),
                ("small".to_owned(), "0.17".to_owned()),
                ("Other".to_owned(), "0.00".to_owned()),
            ]
        );
    }

    #[test]
    fn a_group_keeps_its_colour_by_cost_order() {
        let data = recorded(summary(
            "2026-10-14",
            "2026-10-14",
            vec![],
            vec![
                model("p", "cheap", totals(1, 10, 100)),
                model("p", "dear", totals(1, 10, 900)),
            ],
        ));
        let colours: Vec<_> = data
            .shares(Group::Model)
            .into_iter()
            .map(|row| (row.label, row.color))
            .collect();
        assert_eq!(
            colours,
            [
                ("dear".to_owned(), usage_widgets::SERIES[0]),
                ("cheap".to_owned(), usage_widgets::SERIES[1]),
            ]
        );
    }

    fn priced(recorded: u64, current: CurrentCost) -> UsageTotals {
        UsageTotals {
            requests: 1,
            input_tokens: 10,
            output_tokens: 10,
            recorded_cost_micro_usd: recorded,
            current: Some(current),
            ..Default::default()
        }
    }

    fn now(micro_usd: u64) -> CurrentCost {
        CurrentCost {
            cost_micro_usd: micro_usd,
            priced_requests: 1,
            ..Default::default()
        }
    }

    #[test]
    fn the_basis_decides_the_cost_the_rows_and_the_shares_follow() {
        // `a` cost more when it was recorded, `b` costs more at today's prices.
        let models = vec![
            model("p", "a", priced(900_000, now(100_000))),
            model("p", "b", priced(100_000, now(900_000))),
        ];
        let mut data = recorded(summary("2026-10-14", "2026-10-14", vec![], models.clone()));
        for model in &models {
            add(&mut data.summary.totals, &model.totals);
        }
        let cost_rows = |data: &UsageData| -> Vec<(String, String)> {
            data.rows(Group::Model)
                .into_iter()
                .map(|row| (row.label, row.cells.cost_label()))
                .collect()
        };
        let share_labels = |data: &UsageData| -> Vec<(String, String)> {
            data.shares(Group::Model)
                .into_iter()
                .map(|row| (row.label, format!("{:.2}", row.fraction)))
                .collect()
        };
        let expected = |first: &str, second: &str, big: &str, small: &str| {
            vec![
                (first.to_owned(), big.to_owned()),
                (second.to_owned(), small.to_owned()),
            ]
        };

        assert_eq!(
            cost_rows(&data),
            expected("a", "b", "$0.90", "$0.10"),
            "recorded costs, dearest first"
        );
        assert_eq!(share_labels(&data), expected("a", "b", "0.90", "0.10"));
        data.set_basis(CostBasis::Current);
        assert_eq!(
            cost_rows(&data),
            expected("b", "a", "$0.90", "$0.10"),
            "current costs, dearest first"
        );
        assert_eq!(share_labels(&data), expected("b", "a", "0.90", "0.10"));
        assert_eq!(
            cells_on(&data.summary.totals, CostBasis::Current).cost_label(),
            "$1.00"
        );
    }

    #[test]
    fn the_current_basis_marks_approximate_and_partial_costs() {
        let day = priced(
            50_000,
            CurrentCost {
                cost_micro_usd: 120_000,
                approx_cost_micro_usd: 120_000,
                approx_requests: 30,
                priced_requests: 30,
                ..Default::default()
            },
        );
        let cells = cells_on(&day, CostBasis::Current);
        assert_eq!(cells.cost_label(), "~$0.12");
        assert!(cells.cost_hint().unwrap().contains("approximate"));
        assert_eq!(cells_on(&day, CostBasis::Recorded).cost_label(), "$0.05");

        let partial = priced(
            0,
            CurrentCost {
                cost_micro_usd: 20_000,
                partial_requests: 1,
                priced_requests: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            cells_on(&partial, CostBasis::Current).cost_label(),
            "$0.02*"
        );
        let unpriced = priced(
            0,
            CurrentCost {
                unpriced_tokens: 5,
                ..Default::default()
            },
        );
        // Nothing priced, something missing: unknown, never $0.00.
        let unknown = cells_on(&unpriced, CostBasis::Current);
        assert_eq!(unknown.cost_label(), "—");
        assert!(unknown.cost_hint().unwrap().contains("unknown"));
        // A reported-zero request is priced at zero: a true $0.00 without a mark.
        let free = priced(0, now(0));
        let free = cells_on(&free, CostBasis::Current);
        assert_eq!(free.cost_label(), "$0.00");
        assert_eq!(free.cost_hint(), None);
        // Priced in part and missing the rest: the known part is a lower bound, also at $0.00.
        let floor = priced(
            0,
            CurrentCost {
                priced_requests: 1,
                unpriced_tokens: 5,
                ..Default::default()
            },
        );
        let floor = cells_on(&floor, CostBasis::Current);
        assert_eq!(floor.cost_label(), "$0.00*");
        assert!(floor.cost_hint().unwrap().contains("lower bound"));
        // The derived figures keep the marks, and an unknown cost has no blended price.
        let partial = cells_on(&partial, CostBasis::Current);
        let per_million = partial.cost_per_million().unwrap();
        assert_eq!(
            partial.marked_usd(per_million, |cost| format!("${cost:.2}")),
            "$1000.00*"
        );
        assert_eq!(unknown.marked_usd(1.0, |cost| format!("${cost:.2}")), "—");
    }

    #[test]
    fn the_approximation_is_said_where_the_current_costs_are_shown() {
        let rolled_up = priced(
            0,
            CurrentCost {
                cost_micro_usd: 10,
                approx_cost_micro_usd: 10,
                approx_requests: 7,
                priced_requests: 7,
                ..Default::default()
            },
        );
        let mut data = recorded(summary(
            "2026-10-14",
            "2026-10-14",
            vec![day("2026-10-14", rolled_up.clone())],
            vec![],
        ));
        assert_eq!(data.price_note(), None, "recorded costs are exact");
        data.set_basis(CostBasis::Current);
        assert!(data.price_note().unwrap().contains("7 requests"));
        let exact = priced(0, now(10));
        let data = UsageData::new(
            summary(
                "2026-10-14",
                "2026-10-14",
                vec![day("2026-10-14", exact)],
                vec![],
            ),
            CostBasis::Current,
        );
        assert_eq!(data.price_note(), None, "nothing is approximate");
    }

    #[test]
    fn the_first_token_time_is_a_mean_over_the_requests_that_observed_one() {
        let observed = UsageTotals {
            requests: 5,
            ttft_sum_ms: 3_000,
            ttft_count: 4,
            ..Default::default()
        };
        let mean = cells(&observed);
        assert_eq!((mean.ttft_ms, mean.ttft_count), (Some(750), 4));
        let none = cells(&UsageTotals {
            requests: 5,
            ..Default::default()
        });
        assert_eq!(none.ttft_ms, None, "no observation is not zero");
        // The two parts of a split add up to the whole, whatever the basis.
        let mut whole = observed.clone();
        add(&mut whole, &observed);
        assert_eq!((whole.ttft_sum_ms, whole.ttft_count), (6_000, 8));
        let rest = subtract(&whole, &observed);
        assert_eq!(rest, observed);
    }

    #[test]
    fn subtracting_keeps_the_current_cost_of_the_rest() {
        let whole = priced(900, now(500));
        let part = priced(300, now(200));
        assert_eq!(subtract(&whole, &part).current.unwrap().cost_micro_usd, 300);
        let unpriced_whole = UsageTotals {
            requests: 2,
            ..Default::default()
        };
        assert_eq!(
            subtract(&unpriced_whole, &part).current,
            None,
            "a total that was not priced stays unpriced"
        );
    }
}
