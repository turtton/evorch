//! The Overview of the Usage tab, from the core's usage summary.
//!
//! The summary lists days with usage (oldest first). Its cost basis is shared with the
//! Analysis view (`super::analysis`), which reads the groups the summary does not carry.
//!
//! Costs come in two bases, chosen by the reader and carried by the same summary: what
//! the ledger recorded with each request, and the same requests at the prices in force
//! when the summary was read. Switching changes only what is shown, never the question.

use egui::Ui;
use workbench_protocol::namespaces::diagnostics::{CurrentCost, UsageSummary, UsageTotals};

use crate::model::local_day::LocalDay;
use crate::panes::usage_widgets::{
    TILE_WIDTH, Tile, UsageCells, activity_grid, daily_cost_chart, daily_request_health_chart,
    daily_token_chart, overview_tiles_over, section, tiles,
};
use crate::theme::text::muted;

/// Which price the costs of the Overview and the Analysis are at.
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
pub(super) fn cost_micro(totals: &UsageTotals, basis: CostBasis) -> u64 {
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
        duration_ms: totals
            .duration_sum_ms
            .checked_div(totals.requests)
            .filter(|_| totals.duration_sum_ms > 0),
        ttft_p95_ms: None,
        ttft_ranked: 0,
        p95_folded: false,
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
    into.duration_sum_ms += other.duration_sum_ms;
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
        duration_sum_ms: from.duration_sum_ms.saturating_sub(part.duration_sum_ms),
        current: from
            .current
            .as_ref()
            .map(|from_current| current(from_current, part.current.as_ref())),
    }
}

fn total_tokens(totals: &UsageTotals) -> u64 {
    totals.input_tokens + totals.output_tokens
}

pub(super) fn cost_order(
    basis: CostBasis,
    left: (&str, &UsageTotals),
    right: (&str, &UsageTotals),
) -> std::cmp::Ordering {
    cost_micro(right.1, basis)
        .cmp(&cost_micro(left.1, basis))
        .then_with(|| total_tokens(right.1).cmp(&total_tokens(left.1)))
        .then_with(|| left.0.cmp(right.0))
}

pub(super) struct UsageData {
    pub summary: UsageSummary,
    basis: CostBasis,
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
        let filled = fill_days(
            &summary.from_day,
            &summary.to_day,
            summary.days_omitted > 0,
            &listed,
        );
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
        price_note_text(&self.summary.totals, self.basis)
    }

    fn overview_tiles(&self) -> Vec<Tile> {
        overview_tiles_over(
            &cells_on(&self.summary.totals, self.basis),
            &self.days,
            self.range_days,
            self.basis.cost_title(),
        )
    }
}

/// What the costs of `basis` leave out or approximate, to say it where they are shown.
pub(super) fn price_note_text(totals: &UsageTotals, basis: CostBasis) -> Option<String> {
    let current = totals.current.as_ref()?;
    if basis != CostBasis::Current || current.approx_requests == 0 {
        return None;
    }
    Some(format!(
        "Current price: {} requests from rolled-up days are approximate (~): each day is priced at the standard base price per token kind, because the size and speed tier of its requests are no longer known.",
        current.approx_requests
    ))
}

fn day_cells(filled: &[(LocalDay, UsageTotals)], basis: CostBasis) -> Vec<(LocalDay, UsageCells)> {
    filled
        .iter()
        .map(|(day, totals)| (*day, cells_on(totals, basis)))
        .collect()
}

/// Every day from the start of the range (or the oldest listed day when older ones
/// were left out) to its end, a day without usage counting zero.
pub(super) fn fill_days(
    from_day: &str,
    to_day: &str,
    older_omitted: bool,
    listed: &[(LocalDay, UsageTotals)],
) -> Vec<(LocalDay, UsageTotals)> {
    let oldest = listed.first().map(|(day, _)| *day);
    let from = if older_omitted {
        oldest
    } else {
        LocalDay::parse(from_day).or(oldest)
    };
    let to = LocalDay::parse(to_day).or_else(|| listed.last().map(|(day, _)| *day));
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

pub(super) fn render_overview(ui: &mut Ui, data: &UsageData) {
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
            duration_sum_ms: 20_000,
            ..Default::default()
        };
        let mean = cells(&observed);
        assert_eq!((mean.ttft_ms, mean.ttft_count), (Some(750), 4));
        assert_eq!(
            mean.duration_ms,
            Some(4_000),
            "the mean duration is over every request"
        );
        let none = cells(&UsageTotals {
            requests: 5,
            ..Default::default()
        });
        assert_eq!(none.ttft_ms, None, "no observation is not zero");
        assert_eq!(none.duration_ms, None, "no recorded duration is not 0 ms");
        assert_eq!(
            cells(&UsageTotals::default()).duration_ms,
            None,
            "no request is no mean"
        );
        // The two parts of a split add up to the whole, whatever the basis.
        let mut whole = observed.clone();
        add(&mut whole, &observed);
        assert_eq!((whole.ttft_sum_ms, whole.ttft_count), (6_000, 8));
        assert_eq!(whole.duration_sum_ms, 40_000);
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
