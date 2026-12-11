//! The Live view of the Usage tab (ADR 0045 E4), drawn as the legacy Live tab draws it:
//! the recent pace, today's and this month's forecast, and the usage inside each
//! quota window.
//!
//! The core answers with minute buckets and the totals of today and the month, as of
//! one moment; the pace over the chosen window (15 minutes, an hour, three hours) and
//! the forecasts are computed here from them, as the legacy tab computes them from its
//! own data.
use egui::{Ui, vec2};
use egui_plot::{Bar, BarChart, Legend, Plot};
use workbench_protocol::namespaces::diagnostics::{
    LIVE_USAGE_MINUTES, LiveUsage, ProviderQuota, QuotaProvider, QuotaState, QuotaWindowUsage,
    UsageRange, UsageTotals,
};

use super::usage::{CostBasis, add, cells, cells_on};
use crate::format::compact_count as compact_tokens;
use crate::model::local_day::LocalDay;
use crate::model::telemetry::pricing::PARTIAL_COST_HINT;
use crate::panes::usage_widgets::{
    BarHover, CELL_LAYERS, SERIES, Tile, UsageCells, section, segment, stacked_bars, tiles,
};
use crate::theme::text::muted;

/// The recent windows to choose from, in minutes.
pub(super) const WINDOWS: [usize; 3] = [15, 60, LIVE_USAGE_MINUTES];

/// The window the view starts with, as the legacy tab does.
pub(super) const DEFAULT_WINDOW: usize = 60;

const HOUR_MS: f64 = 3_600_000.0;
const MINUTE_MS: u64 = 60_000;
const DAY_MS_FALLBACK: f64 = 86_400_000.0;

/// What the recent pace and the day and month so far add up to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Forecast {
    /// The recent window's totals.
    pub recent: UsageCells,
    /// Everything of today and of the month, as the cost basis reads them.
    pub today_cells: UsageCells,
    pub month_cells: UsageCells,
    /// How long the recent window was observed inside the period, in milliseconds: the whole
    /// window, unless the period starts inside it (the period of today starts at midnight).
    pub observed_ms: u64,
    /// Dollars per hour over the observed time; `None` when nothing was observed.
    pub burn_per_hour: Option<f64>,
    /// Tokens per minute over the observed time; `None` when nothing was observed.
    pub tokens_per_minute: Option<f64>,
    pub today: f64,
    /// Some of today's requests have no known price or reported no usage.
    pub today_lower_bound: bool,
    /// Today's cost if the recent pace continued until the local midnight.
    pub end_of_day: Option<f64>,
    pub month: f64,
    /// Some of the month's requests have no known price or reported no usage.
    pub month_lower_bound: bool,
    /// The month's cost per elapsed day, carried through the month. `None` when the period
    /// starts after the first of the month: the month is then only partly counted.
    pub end_of_month: Option<f64>,
}

impl Forecast {
    /// The day's forecast is built from today's cost and the recent pace.
    pub fn end_of_day_lower_bound(&self) -> bool {
        self.today_lower_bound || self.recent.lower_bound
    }

    /// Whether the month counted is the whole month, so that it can be carried to its end.
    pub fn month_is_whole(&self) -> bool {
        self.end_of_month.is_some()
    }
}

/// The first local day of the period of `range`; `None` for all time.
fn first_day_of(range: UsageRange, today: LocalDay) -> Option<LocalDay> {
    match range {
        UsageRange::Today => Some(today),
        UsageRange::Last7Days => Some(today.add_days(-6)),
        UsageRange::Last30Days => Some(today.add_days(-29)),
        UsageRange::Last90Days => Some(today.add_days(-89)),
        UsageRange::ThisMonth => Some(today.month_start()),
        UsageRange::AllTime => None,
    }
}

/// The last `window` minute buckets, summed.
fn recent_totals(live: &LiveUsage, window: usize) -> UsageTotals {
    let window = window.min(live.minutes.len());
    let mut sum = UsageTotals::default();
    for bucket in &live.minutes[live.minutes.len() - window..] {
        add(&mut sum, bucket);
    }
    sum
}

/// The pace of the last `window` minutes before `live.as_of_ms` and what it carries to the
/// end of the day and the month, counting what lies in the period of `range`.
///
/// The pace is over the time the window overlaps the period: only a period that starts today
/// (Today, or This month on the 1st) cuts the window, at the local midnight, because the
/// ledger counts nothing before it; every other period reaches back past the window.
pub(super) fn forecast(
    live: &LiveUsage,
    window: usize,
    basis: CostBasis,
    range: UsageRange,
) -> Forecast {
    let recent = recent_totals(live, window);
    let recent_cells = cells_on(&recent, basis);
    let today_cells = cells_on(&live.today, basis);
    let month_cells = cells_on(&live.month, basis);
    let (today, month) = (today_cells.cost, month_cells.cost);
    let local_day = LocalDay::parse(&live.local_day);
    let starts_today = local_day
        .zip(local_day.and_then(|today| first_day_of(range, today)))
        .is_some_and(|(today, first)| first == today);
    let window_ms = window.min(live.minutes.len()) as u64 * MINUTE_MS;
    let observed_ms = if starts_today {
        window_ms.min(live.as_of_ms.saturating_sub(live.day_start_ms))
    } else {
        window_ms
    };
    let observed_hours = observed_ms as f64 / HOUR_MS;
    let burn_per_hour = (observed_ms > 0).then(|| recent_cells.cost / observed_hours);
    let tokens_per_minute = (observed_ms > 0)
        .then(|| recent_cells.total_tokens() as f64 / (observed_ms as f64 / MINUTE_MS as f64));
    let day_length = live.day_end_ms.saturating_sub(live.day_start_ms) as f64;
    let day_length = if day_length > 0.0 {
        day_length
    } else {
        DAY_MS_FALLBACK
    };
    let hours_left = live.day_end_ms.saturating_sub(live.as_of_ms) as f64 / HOUR_MS;
    let elapsed_in_day =
        (live.as_of_ms.saturating_sub(live.day_start_ms) as f64 / day_length).min(1.0);
    let end_of_month = local_day.and_then(|today| {
        let month_start = today.month_start();
        let whole = first_day_of(range, today).is_none_or(|first| first <= month_start);
        let month_days = month_start
            .add_days(32)
            .month_start()
            .days_since(month_start) as f64;
        let elapsed_days = today.days_since(month_start) as f64 + elapsed_in_day;
        whole.then(|| {
            if elapsed_days > 0.0 {
                month / elapsed_days * month_days
            } else {
                month
            }
        })
    });
    Forecast {
        recent: recent_cells,
        today_cells,
        month_cells,
        observed_ms,
        burn_per_hour,
        tokens_per_minute,
        today,
        today_lower_bound: today_cells.lower_bound,
        end_of_day: burn_per_hour.map(|rate| today + rate * hours_left),
        month,
        month_lower_bound: month_cells.lower_bound,
        end_of_month,
    }
}

fn usd(cost: f64) -> String {
    crate::format::usd(cost)
}

fn window_label(minutes: usize) -> String {
    if minutes >= 60 {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

/// How the tab counts what it shows: `filtered` says the filter narrows the minutes, today and
/// the month (and not the quotas below them); `basis` is the price the costs are read at.
#[derive(Debug, Clone, Copy)]
pub(super) struct Counting {
    pub basis: CostBasis,
    pub filtered: bool,
    /// The period the live usage was asked for.
    pub range: UsageRange,
}

pub(super) fn render(
    ui: &mut Ui,
    live: &LiveUsage,
    window: &mut usize,
    quotas: &[ProviderQuota],
    counting: Counting,
) {
    ui.horizontal(|ui| {
        ui.label(muted("Window"));
        for minutes in WINDOWS {
            if segment(ui, *window == minutes, &window_label(minutes)) {
                *window = minutes;
            }
        }
    });
    let window = *window;
    let forecast = forecast(live, window, counting.basis, counting.range);
    tile_row(ui, &forecast);
    if !forecast.month_is_whole() {
        ui.label(muted(NO_MONTH_FORECAST));
    }
    let recent: Vec<UsageCells> = live.minutes[live.minutes.len() - window..]
        .iter()
        .map(|minute| cells_on(minute, counting.basis))
        .collect();
    section(
        ui,
        "Requests per minute",
        "Provider attempts in each minute of the window, oldest on the left",
    );
    request_bars(ui, &recent, window);
    section(
        ui,
        "Tokens per minute",
        "Input split by cache use, plus output, per minute",
    );
    token_bars(ui, &recent, window);
    if counting.filtered {
        ui.label(muted(super::filter::ACCOUNT_WIDE_NOTE));
    }
    super::quota::provider_quota_table(ui, quotas);
    if !live.quota_windows.is_empty() {
        section(
            ui,
            "Subscription windows",
            "What each profile used inside its current quota window",
        );
        quota_table(ui, live, quotas);
    }
}

fn tile_row(ui: &mut Ui, forecast: &Forecast) {
    tiles(ui, 170.0, tiles_of(forecast));
}

/// Why the month is not carried to its end, when the period leaves out the start of it.
pub(super) const NO_MONTH_FORECAST: &str =
    "No month-end forecast: the selected period starts after the 1st. Choose This month.";

fn tiles_of(forecast: &Forecast) -> Vec<Tile> {
    let recent = &forecast.recent;
    // The day's forecast is today plus the pace of the window, so it is as uncertain as both.
    let day_end = UsageCells {
        lower_bound: forecast.end_of_day_lower_bound(),
        approximate: forecast.today_cells.approximate || recent.approximate,
        ..forecast.today_cells
    };
    let month = &forecast.month_cells;
    let none_observed = "No time of this window is inside the period".to_owned();
    vec![
        Tile {
            title: "Burn rate".to_owned(),
            value: forecast.burn_per_hour.map_or_else(
                || "—".to_owned(),
                |rate| recent.marked_usd(rate, |cost| format!("${cost:.2}/h")),
            ),
            detail: forecast.tokens_per_minute.map_or(none_observed, |rate| {
                format!("{} tok/min", compact_tokens(rate as u64))
            }),
            sparkline: None,
            hint: recent.cost_hint(),
            extra: Vec::new(),
        },
        Tile {
            title: "In window".to_owned(),
            value: recent.cost_label(),
            detail: format!(
                "{} requests · {} tok",
                recent.requests,
                compact_tokens(recent.total_tokens())
            ),
            sparkline: None,
            hint: recent.cost_hint(),
            extra: Vec::new(),
        },
        Tile {
            title: "Today".to_owned(),
            value: forecast.today_cells.cost_label(),
            detail: forecast.end_of_day.map_or_else(
                || "No pace to forecast from yet".to_owned(),
                |end| {
                    format!(
                        "≈ {} by midnight at this pace",
                        day_end.marked_usd(end, usd)
                    )
                },
            ),
            sparkline: None,
            hint: day_end.cost_hint(),
            extra: Vec::new(),
        },
        Tile {
            title: if forecast.month_is_whole() {
                "This month"
            } else {
                "This month in period"
            }
            .to_owned(),
            value: month.cost_label(),
            detail: forecast.end_of_month.map_or_else(
                || "Only the selected period".to_owned(),
                |end| format!("≈ {} by month end", month.marked_usd(end, usd)),
            ),
            sparkline: None,
            hint: month.cost_hint(),
            extra: Vec::new(),
        },
    ]
}

fn minute_plot(id: &str, window: usize) -> Plot<'static> {
    let window = window as i64;
    Plot::new(id)
        .height(150.0)
        .allow_zoom(false)
        .allow_drag(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .show_grid([false, true])
        .include_x(-0.5)
        .include_x(window as f64 - 0.5)
        .x_axis_formatter(move |mark, _| {
            let ago = window - mark.value.round() as i64;
            if mark.value.fract().abs() > 1e-6 || ago < 0 {
                String::new()
            } else if ago == 0 {
                "now".into()
            } else {
                format!("-{ago}m")
            }
        })
}

fn request_bars(ui: &mut Ui, minutes: &[UsageCells], window: usize) {
    let bars = minutes
        .iter()
        .enumerate()
        .map(|(index, cells)| Bar::new(index as f64, cells.requests as f64).width(0.7))
        .collect();
    let hover = BarHover::default();
    let chart = hover.chart(BarChart::new("Requests", bars).color(SERIES[0]), |bar| {
        format!("{:.0}", bar.value)
    });
    let plot = minute_plot("usage-live-requests", window)
        .include_y(1.0)
        .y_axis_formatter(|mark, _| format!("{:.0}", mark.value))
        .show(ui, |plot| plot.bar_chart(chart));
    hover.paint(ui, &plot.transform);
}

fn token_bars(ui: &mut Ui, minutes: &[UsageCells], window: usize) {
    let window_len = window as i64;
    let hover = BarHover::default();
    let charts = stacked_bars(minutes, &CELL_LAYERS, &hover, move |index| {
        format!("-{}m", window_len - index)
    });
    let plot = minute_plot("usage-live-tokens", window)
        .legend(Legend::default())
        .y_axis_formatter(|mark, _| compact_tokens(mark.value.max(0.0) as u64))
        .show(ui, |plot| {
            for chart in charts {
                plot.bar_chart(chart);
            }
        });
    hover.paint(ui, &plot.transform);
}

/// Scale only a matching Codex window. Below 1% the ratio is not meaningful,
/// as in the legacy Live view. Never combine a new reset period with old totals.
fn efficiency(
    usage: &QuotaWindowUsage,
    as_of_ms: u64,
    quotas: &[ProviderQuota],
) -> Option<(f64, f64)> {
    let quota = quotas.iter().find(|q| {
        q.profile == usage.profile
            && q.provider == QuotaProvider::Codex
            && matches!(q.state, QuotaState::Ready | QuotaState::Stale)
    })?;
    let window = quota.windows.iter().find(|w| w.id == usage.window)?;
    let used = 10_000_u16.checked_sub(window.remaining_basis_points?)?;
    let end = window.resets_at_ms?;
    let start = end.checked_sub(window.duration_seconds?.checked_mul(1000)?)?;
    let totals = cells(&usage.totals);
    if used < 100 || totals.total_tokens() == 0 || !(start..end).contains(&as_of_ms) {
        return None;
    }
    let percent = f64::from(used) / 100.0;
    Some((
        totals.total_tokens() as f64 / percent,
        totals.cost / percent,
    ))
}

const QUOTA_RETENTION_HINT: &str = "Older requests in this window may have been rolled up; profile totals and efficiency are lower bounds.";

fn quota_value(ui: &mut Ui, text: String, incomplete: bool, partial_cost: bool) {
    let lower_bound = incomplete || partial_cost;
    let response = ui.label(format!("{text}{}", if lower_bound { "*" } else { "" }));
    if lower_bound {
        let mut hints = Vec::new();
        if incomplete {
            hints.push(QUOTA_RETENTION_HINT);
        }
        if partial_cost {
            hints.push(PARTIAL_COST_HINT);
        }
        response.on_hover_text(hints.join("\n"));
    }
}

fn quota_table(ui: &mut Ui, live: &LiveUsage, quotas: &[ProviderQuota]) {
    egui::Grid::new("usage-quota-windows")
        .striped(true)
        .spacing(vec2(16.0, 4.0))
        .show(ui, |ui| {
            for title in [
                "Subscription",
                "Window",
                "Tokens",
                "Cost",
                "Tokens / 1%",
                "Cost / 1%",
            ] {
                ui.label(muted(title));
            }
            ui.end_row();
            for window in &live.quota_windows {
                let used = cells(&window.totals);
                ui.label(&window.profile);
                ui.label(&window.window);
                quota_value(
                    ui,
                    compact_tokens(used.total_tokens()),
                    window.incomplete,
                    false,
                );
                quota_value(ui, usd(used.cost), window.incomplete, used.lower_bound);
                if let Some((tokens, cost)) = efficiency(window, live.as_of_ms, quotas) {
                    quota_value(ui, compact_tokens(tokens as u64), window.incomplete, false);
                    quota_value(ui, usd(cost), window.incomplete, used.lower_bound);
                } else {
                    ui.label("—");
                    ui.label("—");
                }
                ui.end_row();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE_MS: u64 = 60_000;

    fn spent(requests: u64, micro: u64) -> UsageTotals {
        UsageTotals {
            requests,
            input_tokens: 1_000 * requests,
            recorded_cost_micro_usd: micro,
            ..Default::default()
        }
    }

    /// 2026-02-10, noon on a 24 hour day, 2 dollars spent in the last 15 minutes and
    /// 1 dollar in the 45 minutes before that.
    fn live() -> LiveUsage {
        let day_start_ms = 1_770_681_600_000;
        let mut minutes = vec![UsageTotals::default(); LIVE_USAGE_MINUTES];
        minutes[LIVE_USAGE_MINUTES - 1] = spent(2, 2_000_000);
        minutes[LIVE_USAGE_MINUTES - 20] = spent(1, 1_000_000);
        LiveUsage {
            as_of_ms: day_start_ms + 12 * 60 * MINUTE_MS,
            minutes,
            local_day: "2026-02-10".into(),
            day_start_ms,
            day_end_ms: day_start_ms + 24 * 60 * MINUTE_MS,
            today: spent(3, 3_000_000),
            month: spent(3, 30_000_000),
            quota_windows: Vec::new(),
        }
    }

    // Given: spending that is 2 dollars in the last 15 minutes and 3 over the last hour
    // When: the forecast is made for each window
    // Then: the burn rate scales to an hour, and the day and the month are carried on at that pace
    #[test]
    fn the_pace_of_the_window_is_carried_to_midnight_and_the_month_end() {
        let live = live();
        let quarter = forecast(&live, 15, CostBasis::Recorded, UsageRange::AllTime);
        assert_eq!(quarter.recent.cost, 2.0);
        assert_eq!(quarter.recent.requests, 2);
        assert_eq!(quarter.burn_per_hour, Some(8.0));
        assert_eq!(quarter.today, 3.0);
        assert_eq!(quarter.end_of_day, Some(3.0 + 8.0 * 12.0));

        let hour = forecast(&live, 60, CostBasis::Recorded, UsageRange::AllTime);
        assert_eq!(hour.recent.cost, 3.0);
        assert_eq!(hour.burn_per_hour, Some(3.0));
        assert_eq!(hour.end_of_day, Some(3.0 + 3.0 * 12.0));

        // 9 full days and half of the tenth are elapsed in a 28 day month.
        assert_eq!(hour.month, 30.0);
        assert_eq!(hour.end_of_month, Some(30.0 / 9.5 * 28.0));
    }

    // Given: a day without spending / When: the forecast is made
    // Then: nothing is forecast and nothing divides by zero
    #[test]
    fn an_empty_ledger_forecasts_nothing() {
        let mut empty = live();
        empty.minutes = vec![UsageTotals::default(); LIVE_USAGE_MINUTES];
        empty.today = UsageTotals::default();
        empty.month = UsageTotals::default();
        let forecast = forecast(&empty, 180, CostBasis::Recorded, UsageRange::AllTime);
        assert_eq!(forecast.burn_per_hour, Some(0.0));
        assert_eq!(forecast.end_of_day, Some(0.0));
        assert_eq!(forecast.end_of_month, Some(0.0));
    }

    fn quota_fixture() -> (LiveUsage, Vec<ProviderQuota>) {
        use workbench_protocol::namespaces::diagnostics::QuotaWindow;
        let mut live = live();
        live.quota_windows.push(QuotaWindowUsage {
            profile: "work".into(),
            window: "primary".into(),
            incomplete: false,
            totals: UsageTotals {
                input_tokens: 100_000,
                recorded_cost_micro_usd: 2_500_000,
                ..Default::default()
            },
        });
        let quotas = vec![ProviderQuota {
            hidden_from_status_bar: false,
            routing: None,
            profile: "work".into(),
            provider: QuotaProvider::Codex,
            state: QuotaState::Ready,
            fetched_at_ms: Some(live.as_of_ms),
            windows: vec![QuotaWindow {
                id: "primary".into(),
                label: "5h".into(),
                remaining_basis_points: Some(7500),
                resets_at_ms: Some(live.as_of_ms + 60 * MINUTE_MS),
                duration_seconds: Some(18000),
                usage_label: None,
            }],
            issue: None,
        }];
        (live, quotas)
    }

    #[test]
    fn quota_efficiency_scales_tokens_and_recorded_cost_at_one_percent_or_more() {
        let (mut live, mut quotas) = quota_fixture();
        let usage = &live.quota_windows[0];
        assert_eq!(
            efficiency(usage, live.as_of_ms, &quotas),
            Some((4000.0, 0.1))
        );
        for remaining in [Some(10_000), Some(9901), None] {
            quotas[0].windows[0].remaining_basis_points = remaining;
            assert_eq!(efficiency(usage, live.as_of_ms, &quotas), None);
        }
        quotas[0].windows[0].remaining_basis_points = Some(9900);
        assert_eq!(
            efficiency(usage, live.as_of_ms, &quotas),
            Some((100_000.0, 2.5))
        );
        quotas[0].windows[0].remaining_basis_points = Some(0);
        assert_eq!(
            efficiency(usage, live.as_of_ms, &quotas),
            Some((1000.0, 0.025))
        );
        live.quota_windows[0].totals.input_tokens = 0;
        assert_eq!(
            efficiency(&live.quota_windows[0], live.as_of_ms, &quotas),
            None
        );
    }

    #[test]
    fn efficiency_never_mixes_profiles_windows_or_reset_periods() {
        let (live, quotas) = quota_fixture();
        let usage = &live.quota_windows[0];
        for (profile, window, provider, state) in [
            (
                "personal",
                "primary",
                QuotaProvider::Codex,
                QuotaState::Ready,
            ),
            ("work", "secondary", QuotaProvider::Codex, QuotaState::Ready),
            ("work", "primary", QuotaProvider::Claude, QuotaState::Ready),
            ("work", "primary", QuotaProvider::Codex, QuotaState::Loading),
        ] {
            let mut wrong = quotas.clone();
            wrong[0].profile = profile.into();
            wrong[0].windows[0].id = window.into();
            wrong[0].provider = provider;
            wrong[0].state = state;
            assert_eq!(efficiency(usage, live.as_of_ms, &wrong), None);
        }
        let end = quotas[0].windows[0].resets_at_ms.unwrap();
        assert_eq!(efficiency(usage, end, &quotas), None);
        assert_eq!(efficiency(usage, end - 18000 * 1000 - 1, &quotas), None);
        let mut stale = quotas;
        stale[0].state = QuotaState::Stale;
        assert_eq!(
            efficiency(usage, live.as_of_ms, &stale),
            Some((4000.0, 0.1))
        );
    }

    #[test]
    fn quota_table_marks_retention_and_partial_price_lower_bounds() {
        use egui_kittest::{Harness, kittest::Queryable};
        for incomplete in [false, true] {
            let (mut live, quotas) = quota_fixture();
            if incomplete {
                // The month includes rolled-up rows plus details, while the profile
                // window only has surviving details (all with known prices).
                live.month = spent(3, 7_500_000);
                live.quota_windows[0].incomplete = true;
            } else {
                live.quota_windows[0].totals.unpriced_tokens = 100;
            }
            let mut screen = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(1000.0, 1200.0))
                .build_ui_state(
                    |ui, (live, quotas)| {
                        ui.ctx().global_style_mut(|style| {
                            style.interaction.tooltip_delay = 0.0;
                            style.interaction.show_tooltips_only_when_still = false;
                        });
                        let mut window = DEFAULT_WINDOW;
                        render(
                            ui,
                            live,
                            &mut window,
                            quotas,
                            Counting {
                                basis: CostBasis::Recorded,
                                filtered: false,
                                range: UsageRange::AllTime,
                            },
                        );
                    },
                    (live, quotas),
                );
            screen.run_steps(2);
            if incomplete {
                screen.get_by_label("$7.50"); // month still includes the rolled-up cost
            }
            screen.get_by_label("Tokens / 1%");
            screen.get_by_label("Cost / 1%");
            let tokens = if incomplete { "4.0K*" } else { "4.0K" };
            screen.get_by_label(tokens);
            screen.get_by_label(if incomplete { "100.0K*" } else { "100.0K" });
            screen.get_by_label("$2.50*");
            screen.get_by_label("$0.10*").hover();
            screen.run_steps(2);
            screen.get_by_label(if incomplete {
                QUOTA_RETENTION_HINT
            } else {
                PARTIAL_COST_HINT
            });
            screen.state_mut().1[0].windows[0].remaining_basis_points = None;
            screen.run_steps(2);
            assert!(screen.query_by_label(tokens).is_none());
            assert!(screen.query_by_label("$0.10*").is_none());
        }
    }

    fn tile<'a>(tiles: &'a [Tile], title: &str) -> &'a Tile {
        tiles.iter().find(|tile| tile.title == title).unwrap()
    }

    // Given: unpriced tokens two hours back, also counted in today and the month
    // When: the forecast is made for the hour and for the three hours
    // Then: the hour's pace is exact while today, the month and the day's forecast are lower
    //       bounds, and the three hours reach the unpriced tokens
    #[test]
    fn unpriced_tokens_outside_the_window_still_bound_the_day_and_the_month() {
        let mut live = live();
        live.minutes[LIVE_USAGE_MINUTES - 100].unpriced_tokens = 5;
        live.today.unpriced_tokens = 5;
        live.month.unpriced_tokens = 5;
        let hour = forecast(&live, 60, CostBasis::Recorded, UsageRange::AllTime);
        assert!(!hour.recent.lower_bound);
        assert!(hour.today_lower_bound && hour.month_lower_bound);
        assert!(hour.end_of_day_lower_bound());
        assert!(
            forecast(&live, 180, CostBasis::Recorded, UsageRange::AllTime)
                .recent
                .lower_bound
        );

        let tiles = tiles_of(&hour);
        assert_eq!(tile(&tiles, "Burn rate").value, "$3.00/h");
        assert_eq!(tile(&tiles, "In window").value, "$3.00");
        assert!(tile(&tiles, "Burn rate").hint.is_none());
        let today = tile(&tiles, "Today");
        assert_eq!(today.value, "$3.00*");
        assert_eq!(today.detail, "≈ $39.00* by midnight at this pace");
        assert_eq!(today.hint.as_deref(), Some(PARTIAL_COST_HINT));
        let month = tile(&tiles, "This month");
        assert_eq!(month.value, "$30.00*");
        assert_eq!(month.detail, "≈ $88.42* by month end");
        assert_eq!(month.hint.as_deref(), Some(PARTIAL_COST_HINT));
    }

    // Given: an unreported request inside the window / When: the tiles are made
    // Then: the pace, the window and the day's forecast say they are lower bounds, with a reason
    #[test]
    fn a_lower_bound_inside_the_window_marks_the_pace_and_the_forecast() {
        let mut live = live();
        live.minutes[LIVE_USAGE_MINUTES - 1].unreported_requests = 1;
        let tiles = tiles_of(&forecast(
            &live,
            15,
            CostBasis::Recorded,
            UsageRange::AllTime,
        ));
        assert_eq!(tile(&tiles, "Burn rate").value, "$8.00/h*");
        assert_eq!(tile(&tiles, "In window").value, "$2.00*");
        assert_eq!(
            tile(&tiles, "Today").detail,
            "≈ $99.00* by midnight at this pace"
        );
        assert_eq!(tile(&tiles, "Today").value, "$3.00");
        assert_eq!(
            tile(&tiles, "Burn rate").hint.as_deref(),
            Some(PARTIAL_COST_HINT)
        );
        assert_eq!(
            tile(&tiles, "In window").hint.as_deref(),
            Some(PARTIAL_COST_HINT)
        );
        assert!(tile(&tiles, "This month").hint.is_none());
        assert!(!tile(&tiles, "This month").value.ends_with('*'));
    }

    // Given: a month that holds unpriced tokens but a clean day / When: the tiles are made
    // Then: only the month and its forecast are lower bounds
    #[test]
    fn a_clean_day_stays_exact_when_only_the_month_has_unpriced_tokens() {
        let mut live = live();
        live.month.unpriced_tokens = 9;
        let forecast = forecast(&live, 60, CostBasis::Recorded, UsageRange::AllTime);
        assert!(!forecast.today_lower_bound && !forecast.end_of_day_lower_bound());
        assert!(forecast.month_lower_bound);
        let tiles = tiles_of(&forecast);
        assert_eq!(tile(&tiles, "Today").value, "$3.00");
        assert!(tile(&tiles, "Today").hint.is_none());
        assert!(tile(&tiles, "This month").value.ends_with('*'));
    }

    // Given: a month that holds rolled-up days priced at base prices, and a day with a request
    //        that has no price at all / When: the tiles are made at current prices
    // Then: the month and its forecast are marked approximate, the day is unknown rather than
    //      zero, and the recorded basis marks neither
    #[test]
    fn current_prices_mark_approximate_months_and_unknown_days() {
        use workbench_protocol::namespaces::diagnostics::CurrentCost;
        let mut live = live();
        live.month.current = Some(CurrentCost {
            cost_micro_usd: 40_000_000,
            approx_cost_micro_usd: 10_000_000,
            approx_requests: 5,
            priced_requests: 8,
            ..CurrentCost::default()
        });
        live.today.unreported_requests = 3;
        live.today.current = Some(CurrentCost::default());
        let current = tiles_of(&forecast(
            &live,
            60,
            CostBasis::Current,
            UsageRange::AllTime,
        ));
        assert_eq!(tile(&current, "This month").value, "~$40.00");
        assert!(tile(&current, "This month").detail.starts_with("≈ ~$"));
        assert_eq!(tile(&current, "Today").value, "—");
        let recorded = tiles_of(&forecast(
            &live,
            60,
            CostBasis::Recorded,
            UsageRange::AllTime,
        ));
        assert_eq!(tile(&recorded, "This month").value, "$30.00");
    }

    /// A live read at `offset_ms` into the local day `day` (which starts at `day_start_ms`): one
    /// request of `cost` micro-dollars and `tokens` tokens in the last minute, the same for
    /// today, and `month` micro-dollars in the month so far.
    fn live_at(day: &str, day_start_ms: u64, offset_ms: u64, cost: u64, month: u64) -> LiveUsage {
        let spent = |micro: u64| UsageTotals {
            requests: 1,
            input_tokens: 6_000,
            recorded_cost_micro_usd: micro,
            ..Default::default()
        };
        let mut minutes = vec![UsageTotals::default(); LIVE_USAGE_MINUTES];
        minutes[LIVE_USAGE_MINUTES - 1] = spent(cost);
        LiveUsage {
            as_of_ms: day_start_ms + offset_ms,
            minutes,
            local_day: day.into(),
            day_start_ms,
            day_end_ms: day_start_ms + 24 * 60 * MINUTE_MS,
            today: spent(cost),
            month: spent(month),
            quota_windows: Vec::new(),
        }
    }

    const MARCH_1: u64 = 1_772_323_200_000;
    const DAY_MS: u64 = 24 * 60 * MINUTE_MS;

    // Given: the same spending on the 7th and on the 8th of a month, period Last 7 days
    // When: the forecast is made
    // Then: the 7th reaches back to the 1st and carries the month to its end; the 8th does not,
    //      so there is no month-end forecast, and the month stays as what the period holds
    #[test]
    fn the_month_is_carried_to_its_end_only_when_the_period_holds_all_of_it() {
        for (day, start, forecast_expected) in [
            ("2026-03-07", MARCH_1 + 6 * DAY_MS, true),
            ("2026-03-08", MARCH_1 + 7 * DAY_MS, false),
        ] {
            let live = live_at(day, start, 12 * 60 * MINUTE_MS, 1_000_000, 9_000_000);
            let figures = forecast(&live, 60, CostBasis::Recorded, UsageRange::Last7Days);
            assert_eq!(figures.end_of_month.is_some(), forecast_expected, "{day}");
            assert_eq!(figures.month, 9.0, "the month so far stays");
            let tiles = tiles_of(&figures);
            let title = if forecast_expected {
                "This month"
            } else {
                "This month in period"
            };
            assert_eq!(tile(&tiles, title).value, "$9.00", "{day}");
            assert!(
                tile(&tiles, title)
                    .detail
                    .starts_with(if forecast_expected {
                        "≈ "
                    } else {
                        "Only the selected"
                    }),
                "{day}"
            );
        }
        let live = live_at("2026-03-20", MARCH_1 + 19 * DAY_MS, 0, 0, 5_000_000);
        let by = |range| forecast(&live, 60, CostBasis::Recorded, range).end_of_month;
        assert!(by(UsageRange::ThisMonth).is_some());
        assert!(by(UsageRange::AllTime).is_some());
        assert!(
            by(UsageRange::Last30Days).is_some(),
            "30 days back reach the 1st"
        );
        assert!(by(UsageRange::Last7Days).is_none());
        assert!(by(UsageRange::Today).is_none());
        let first = live_at("2026-03-01", MARCH_1, 60 * MINUTE_MS, 0, 5_000_000);
        assert!(
            forecast(&first, 60, CostBasis::Recorded, UsageRange::Today)
                .end_of_month
                .is_some(),
            "on the 1st today is the whole month"
        );
    }

    // Given: 5.5 minutes after midnight and 1 dollar in the last minute
    // When: the pace of the last 15 minutes is read for Today, and for Last 7 days
    // Then: Today divides by the 5.5 minutes the period overlaps the window, the other period
    //      by all 15, and the day's forecast is today plus that pace to midnight
    #[test]
    fn the_pace_is_over_the_time_the_window_and_the_period_overlap() {
        let start = MARCH_1 + 9 * DAY_MS;
        let live = live_at(
            "2026-03-10",
            start,
            5 * MINUTE_MS + 30_000,
            1_000_000,
            4_000_000,
        );
        let today = forecast(&live, 15, CostBasis::Recorded, UsageRange::Today);
        assert_eq!(today.observed_ms, 330_000);
        let rate = 1.0 / (5.5 / 60.0);
        assert_eq!(today.burn_per_hour, Some(rate));
        assert_eq!(today.tokens_per_minute, Some(6_000.0 / 5.5));
        let hours_left = 24.0 - 5.5 / 60.0;
        assert_eq!(today.end_of_day, Some(1.0 + rate * hours_left));

        let week = forecast(&live, 15, CostBasis::Recorded, UsageRange::Last7Days);
        assert_eq!(week.observed_ms, 15 * MINUTE_MS);
        assert_eq!(
            week.burn_per_hour,
            Some(4.0),
            "the window is not cut at midnight"
        );
        assert_eq!(week.tokens_per_minute, Some(400.0));
        assert_eq!(week.end_of_day, Some(1.0 + 4.0 * hours_left));

        // A window shorter than the time since midnight is whole for Today as well.
        let later = live_at("2026-03-10", start, 20 * MINUTE_MS, 1_000_000, 4_000_000);
        assert_eq!(
            forecast(&later, 15, CostBasis::Recorded, UsageRange::Today).observed_ms,
            15 * MINUTE_MS
        );
    }

    // Given: a read at the very start of the day, and one a minute later without any usage
    // When: Today's pace is read
    // Then: no observed time gives no pace and no forecast, and observed time without usage is
    //      a pace of zero that carries today unchanged to midnight
    #[test]
    fn no_observed_time_is_no_pace_and_no_usage_is_a_pace_of_zero() {
        let start = MARCH_1 + 9 * DAY_MS;
        let at_midnight = live_at("2026-03-10", start, 0, 0, 0);
        let none = forecast(&at_midnight, 60, CostBasis::Recorded, UsageRange::Today);
        assert_eq!((none.observed_ms, none.burn_per_hour), (0, None));
        assert_eq!((none.tokens_per_minute, none.end_of_day), (None, None));
        let tiles = tiles_of(&none);
        assert_eq!(tile(&tiles, "Burn rate").value, "—");
        assert_eq!(tile(&tiles, "Today").detail, "No pace to forecast from yet");

        let mut quiet = live_at("2026-03-10", start, MINUTE_MS, 0, 0);
        quiet.minutes[LIVE_USAGE_MINUTES - 1] = UsageTotals::default();
        quiet.today = UsageTotals::default();
        let zero = forecast(&quiet, 60, CostBasis::Recorded, UsageRange::Today);
        assert_eq!(zero.burn_per_hour, Some(0.0));
        assert_eq!(zero.end_of_day, Some(0.0));
    }

    // Given: a period that starts after the 1st / When: the view is drawn
    // Then: it says why the month is not carried to its end and what to choose
    #[test]
    fn the_view_says_why_there_is_no_month_end_forecast() {
        use egui_kittest::{Harness, kittest::Queryable};
        let live = live_at(
            "2026-03-08",
            MARCH_1 + 7 * DAY_MS,
            12 * 60 * MINUTE_MS,
            1_000_000,
            9_000_000,
        );
        let mut screen = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(1000.0, 900.0))
            .build_ui_state(
                |ui, live| {
                    let mut window = DEFAULT_WINDOW;
                    render(
                        ui,
                        live,
                        &mut window,
                        &[],
                        Counting {
                            basis: CostBasis::Recorded,
                            filtered: false,
                            range: UsageRange::Last7Days,
                        },
                    );
                },
                live,
            );
        screen.run_steps(2);
        screen.get_by_label(NO_MONTH_FORECAST);
        screen.get_by_label("This month in period");
    }
}
