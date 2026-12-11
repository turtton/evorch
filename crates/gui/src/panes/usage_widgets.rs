//! Usage charts, stat tiles, the breakdown table and the context budget bar, shared by
//! the embedded workbench's Usage and Context tabs and the core client's Usage tab
//! (ADR 0045).
//!
//! Pure over egui, the theme and plain numbers ([`UsageCells`]): nothing here reads the
//! usage ledger or prices. Each side turns what it read into cells.
//!
//! Both workbench themes are dark, so the categorical slots are the dark steps
//! of the reference data-viz palette, validated against both theme surfaces.

use std::cell::Cell;
use std::rc::Rc;

use egui::{Color32, Rect, Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2, pos2, vec2};
use egui_extras::{Column, TableBuilder};
use egui_plot::{Bar, BarChart, Legend, Plot, PlotPoint, PlotTransform};

use crate::format::compact_count as compact_tokens;
use crate::model::local_day::LocalDay;
use crate::theme::text::muted;
use crate::theme::tokens::palette;

mod analysis;
pub use analysis::{
    CostSeries, MatrixRow, MatrixView, ShareRow, cache_hit_chart, donut, matrix, model_cost_chart,
    ranking,
};
mod context;
pub use context::{Occupancy, PointKind, TrendPoint, occupancy_bar, trend_chart};
mod latency;
pub use latency::{Quantiles, percentile_chart, scatter_chart};

/// Categorical slots in fixed order; a ninth entity folds into "Other".
pub const SERIES: [Color32; 8] = [
    Color32::from_rgb(0x39, 0x87, 0xe5),
    Color32::from_rgb(0xd9, 0x59, 0x26),
    Color32::from_rgb(0x19, 0x9e, 0x70),
    Color32::from_rgb(0xc9, 0x85, 0x00),
    Color32::from_rgb(0xd5, 0x51, 0x81),
    Color32::from_rgb(0x00, 0x83, 0x00),
    Color32::from_rgb(0x90, 0x85, 0xe9),
    Color32::from_rgb(0xe6, 0x67, 0x67),
];

/// Color for a folded tail ("Other"): neutral, never a series hue.
pub fn other_color() -> Color32 {
    palette().TEXT_MUTED
}

/// Single-hue blue ramp for magnitude; dark (near zero) to light (high) so
/// low values recede into the dark surface.
const SEQUENTIAL: [Color32; 6] = [
    Color32::from_rgb(0x10, 0x42, 0x81),
    Color32::from_rgb(0x1c, 0x5c, 0xab),
    Color32::from_rgb(0x2a, 0x78, 0xd6),
    Color32::from_rgb(0x55, 0x98, 0xe7),
    Color32::from_rgb(0x86, 0xb6, 0xef),
    Color32::from_rgb(0xb7, 0xd3, 0xf6),
];

/// Sequential color for `value / max`; zero is the raised surface.
pub fn sequential(value: f64, max: f64) -> Color32 {
    if value <= 0.0 || max <= 0.0 {
        return palette().SURFACE_RAISED;
    }
    let ratio = (value / max).clamp(0.0, 1.0);
    let index = ((ratio * SEQUENTIAL.len() as f64).ceil() as usize).clamp(1, SEQUENTIAL.len());
    SEQUENTIAL[index - 1]
}

/// A small line drawn under a stat tile; no axes, single series.
pub fn sparkline(ui: &mut Ui, values: &[f64], color: Color32, size: Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let max = values
        .iter()
        .copied()
        .filter(|value| value.is_finite())
        .fold(0.0_f64, f64::max);
    let drawn = values.iter().filter(|value| value.is_finite()).count();
    if drawn < 2 || max <= 0.0 {
        ui.painter().hline(
            rect.x_range(),
            rect.bottom() - 1.0,
            Stroke::new(1.0, palette().BORDER),
        );
        return;
    }
    let step = rect.width() / (values.len() - 1) as f32;
    let points: Vec<_> = values
        .iter()
        .enumerate()
        .filter(|(_, value)| value.is_finite())
        .map(|(index, value)| {
            pos2(
                rect.left() + step * index as f32,
                rect.bottom() - (value / max) as f32 * (rect.height() - 2.0) - 1.0,
            )
        })
        .collect();
    ui.painter()
        .add(egui::Shape::line(points, Stroke::new(2.0, color)));
}

/// A grid of cells colored by `values[row][column] / max`, with row labels on
/// the left. Each cell carries a hover tooltip.
/// `column_labels` may be empty to omit the header row.
pub fn heat_grid(
    ui: &mut Ui,
    id: &str,
    row_labels: &[String],
    column_labels: &[String],
    values: &[Vec<f64>],
    tooltips: &dyn Fn(usize, usize) -> String,
    cell: Vec2,
) {
    let max = values.iter().flatten().copied().fold(0.0_f64, f64::max);
    egui::Grid::new(id).spacing(vec2(2.0, 2.0)).show(ui, |ui| {
        if !column_labels.is_empty() {
            ui.label("");
            for label in column_labels {
                let short: String = label.chars().take(10).collect();
                ui.label(muted(short)).on_hover_text(label);
            }
            ui.end_row();
        }
        for (row, label) in row_labels.iter().enumerate() {
            ui.label(muted(label.clone()));
            for (column, value) in values[row].iter().enumerate() {
                let (rect, response) = ui.allocate_exact_size(cell, Sense::hover());
                ui.painter().rect_filled(rect, 2.0, sequential(*value, max));
                if response.hovered() {
                    ui.painter().rect_stroke(
                        rect,
                        2.0,
                        Stroke::new(1.0, palette().TEXT),
                        StrokeKind::Inside,
                    );
                }
                response.on_hover_text(tooltips(row, column));
            }
            ui.end_row();
        }
    });
}

/// `MM-DD` labels for a day-indexed x axis starting at `first`.
pub fn day_axis_label(first: LocalDay, value: f64) -> String {
    if value.fract().abs() > 1e-6 || value < 0.0 {
        return String::new();
    }
    let (_, month, day) = first.add_days(value as i64).ymd();
    format!("{month:02}-{day:02}")
}

/// Section heading used above each chart.
pub fn section(ui: &mut Ui, title: &str, hint: &str) {
    ui.add_space(8.0);
    ui.label(crate::theme::text::h4(title)).on_hover_text(hint);
}

/// A segmented-control button. The theme's selection stroke matches its fill,
/// so the selected state sets accent foreground text explicitly.
pub fn segment(ui: &mut Ui, selected: bool, label: &str) -> bool {
    let colors = palette();
    let text = egui::RichText::new(label).color(if selected {
        colors.ACCENT_FG
    } else {
        colors.TEXT
    });
    let fill = if selected {
        colors.ACCENT
    } else {
        Color32::TRANSPARENT
    };
    ui.add(egui::Button::new(text).fill(fill).selected(selected))
        .clicked()
}

pub type Layer<T> = (&'static str, fn(&T) -> u64);

pub const UNCACHED_INPUT: &str = "Uncached input";
pub const CACHE_WRITE: &str = "Cache write";
pub const CACHE_READ: &str = "Cache read";
pub const OUTPUT: &str = "Output";

/// Captures the hover label from egui_plot without reimplementing its bar hit testing.
#[derive(Default)]
pub(crate) struct BarHover(Rc<Cell<Option<(PlotPoint, String)>>>);

impl BarHover {
    pub(crate) fn chart(
        &self,
        chart: BarChart,
        label: impl Fn(&Bar) -> String + 'static,
    ) -> BarChart {
        let hover = Rc::clone(&self.0);
        chart.element_formatter(Box::new(move |bar, _| {
            let top_right = PlotPoint::new(
                bar.argument + bar.bar_width / 2.0,
                bar.base_offset.unwrap_or(0.0) + bar.value.max(0.0),
            );
            hover.set(Some((top_right, label(bar))));
            // Suppress only the plot-clipped text, not the bar's highlight or rulers.
            String::new()
        }))
    }

    pub(crate) fn paint(self, ui: &Ui, transform: &PlotTransform) {
        let Some((anchor, text)) = self.0.take() else {
            return;
        };
        paint_hover_label(ui, transform, anchor, text);
    }
}

/// Paints `text` beside `anchor`, kept inside the visible panel and the plot, whatever the edge
/// the anchor is at.
pub(crate) fn paint_hover_label(
    ui: &Ui,
    transform: &PlotTransform,
    anchor: PlotPoint,
    text: String,
) {
    let padding = 3.0;
    let panel = ui.clip_rect().intersect(ui.ctx().content_rect());
    let inner = panel.shrink(padding);
    if !inner.is_positive() {
        return;
    }

    let painter = ui.painter();
    let font = TextStyle::Body.resolve(ui.style());
    let color = ui.visuals().text_color();
    let mut wrap_width = inner.width();
    let mut galley = painter.layout(text, font.clone(), color, wrap_width);
    let text_rect = loop {
        let rect = galley.rect.union(galley.mesh_bounds);
        let overflow = rect.width() - inner.width();
        if overflow <= 0.0 {
            break rect;
        }
        // Wrap width governs glyph advances, not the painted glyph bounds.
        // Step past egui's sub-point wrap allowance even for tiny overhangs.
        wrap_width -= overflow.max(1.0);
        if wrap_width <= 0.0 {
            return;
        }
        galley = painter.layout(galley.text().to_owned(), font.clone(), color, wrap_width);
    };
    let fit = |rect: Rect| {
        Rect::from_min_max(
            rect.min - text_rect.min.to_vec2(),
            rect.max - text_rect.max.to_vec2(),
        )
    };
    let plot_limits = fit(panel.intersect(*transform.frame()).shrink(padding));
    let limits = if plot_limits.is_negative() {
        // A partly scrolled-out plot can be shorter than the label.
        fit(inner)
    } else {
        plot_limits
    };
    if limits.is_negative() {
        return;
    }

    let preferred = transform.position_from_point(&anchor) + vec2(3.0, -2.0 - galley.size().y);
    let pos = limits.clamp(preferred);
    // At an edge the label can move over the bars or legend, so back it with the UI fill.
    painter.rect_filled(
        text_rect.translate(pos.to_vec2()).expand(padding),
        ui.visuals().window_corner_radius,
        ui.visuals().window_fill(),
    );
    painter.galley(pos, galley, color);
}

/// One stacked bar per day, a layer per categorical slot in order.
fn stacked_day_bars<T: Copy>(
    days: &[(LocalDay, T)],
    first: LocalDay,
    layers: &[Layer<T>],
    hover: &BarHover,
) -> Vec<BarChart> {
    let buckets: Vec<T> = days.iter().map(|(_, bucket)| *bucket).collect();
    stacked_bars(&buckets, layers, hover, move |index| {
        first.add_days(index).to_string()
    })
}

/// One stacked bar per bucket; `bucket_label` names a bucket in tooltips.
pub(crate) fn stacked_bars<T>(
    buckets: &[T],
    layers: &[Layer<T>],
    hover: &BarHover,
    bucket_label: impl Fn(i64) -> String + Clone + 'static,
) -> Vec<BarChart> {
    let mut charts: Vec<BarChart> = Vec::new();
    for (index, &(name, value)) in layers.iter().enumerate() {
        let bars = buckets
            .iter()
            .enumerate()
            .map(|(bucket, totals)| Bar::new(bucket as f64, value(totals) as f64).width(0.7))
            .collect();
        let label = bucket_label.clone();
        let mut chart = hover.chart(BarChart::new(name, bars).color(SERIES[index]), move |bar| {
            format!(
                "{} · {name}: {}",
                label(bar.argument as i64),
                compact_tokens(bar.value as u64)
            )
        });
        let below: Vec<&BarChart> = charts.iter().collect();
        if !below.is_empty() {
            chart = chart.stack_on(&below);
        }
        charts.push(chart);
    }
    charts
}

/// A static plot whose x axis counts days from `first`.
pub fn day_plot(id: &str, first: LocalDay, height: f32) -> Plot<'static> {
    Plot::new(id)
        .height(height)
        .allow_zoom(false)
        .allow_drag(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .show_grid([false, true])
        .x_axis_formatter(move |mark, _| day_axis_label(first, mark.value))
}

/// A stat tile: muted title, headline value, muted detail and an optional sparkline.
pub struct Tile {
    pub title: String,
    pub value: String,
    pub detail: String,
    /// Further muted lines under `detail`.
    pub extra: Vec<String>,
    pub sparkline: Option<Vec<f64>>,
    /// Why the value is what it is (a lower bound, say), added to its tooltips.
    pub hint: Option<String>,
}

impl Tile {
    fn tooltip(&self, text: &str) -> String {
        match &self.hint {
            Some(hint) => format!("{text}\n{hint}"),
            None => text.to_owned(),
        }
    }
}

/// Lays tiles out in rows that fit the available width. Frames report their
/// size only after drawing, so the column count is computed up front.
pub fn tiles(ui: &mut Ui, width: f32, tiles: Vec<Tile>) {
    let spacing = ui.spacing().item_spacing.x;
    let outer = width + 20.0 + spacing;
    let columns = ((ui.available_width() + spacing) / outer).floor().max(1.0) as usize;
    let mut tiles = tiles.into_iter().peekable();
    while tiles.peek().is_some() {
        ui.horizontal(|ui| {
            for tile in tiles.by_ref().take(columns) {
                egui::Frame::new()
                    .fill(palette().SURFACE_RAISED)
                    .corner_radius(8)
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(width);
                            ui.label(muted(tile.title.clone()));
                            ui.add(
                                egui::Label::new(crate::theme::text::h2(tile.value.clone()))
                                    .truncate(),
                            )
                            .on_hover_text(tile.tooltip(&tile.value));
                            ui.add(egui::Label::new(muted(tile.detail.clone())).truncate())
                                .on_hover_text(tile.tooltip(&tile.detail));
                            for line in &tile.extra {
                                ui.add(egui::Label::new(muted(line.clone())).truncate())
                                    .on_hover_text(tile.tooltip(line));
                            }
                            if let Some(values) = &tile.sparkline {
                                sparkline(ui, values, SERIES[0], vec2(width, 26.0));
                            }
                        });
                    });
            }
        });
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UsageCells {
    pub requests: u64,
    pub failed: u64,
    /// All input, cache reads and writes included.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub cost: f64,
    /// Some tokens had no known price, or some requests reported no usage.
    pub lower_bound: bool,
    /// Part of the cost is an approximation (rolled-up days at current prices).
    pub approximate: bool,
    /// No request of these cells has a known price: the cost is unknown, not zero.
    pub cost_unknown: bool,
    /// Mean first-token time over the requests that observed one.
    pub ttft_ms: Option<u64>,
    /// How many requests `ttft_ms` is the mean of.
    pub ttft_count: u64,
    /// Mean duration over the requests; none without a recorded duration.
    pub duration_ms: Option<u64>,
    /// 95th percentile (nearest rank) of the first-token time of the retained requests, and how
    /// many were ranked. Only the Analysis table fills them; rolled-up days are not ranked.
    pub ttft_p95_ms: Option<u64>,
    pub ttft_ranked: u64,
    /// The row folds several groups together (Other), whose percentiles cannot be combined.
    pub p95_folded: bool,
}

impl UsageCells {
    /// Input tokens that were neither read from nor written to the cache.
    pub fn uncached_input(&self) -> u64 {
        self.input
            .saturating_sub(self.cache_read)
            .saturating_sub(self.cache_write)
    }

    pub fn total_tokens(&self) -> u64 {
        self.input + self.output
    }

    /// Share of input served from cache, in percent.
    pub fn cache_hit_rate(&self) -> Option<f64> {
        (self.input > 0).then(|| (self.cache_read as f64 / self.input as f64 * 100.0).min(100.0))
    }

    /// Share of requests that failed, in percent; `None` without a request.
    pub fn failure_rate(&self) -> Option<f64> {
        (self.requests > 0)
            .then(|| self.failed.min(self.requests) as f64 / self.requests as f64 * 100.0)
    }

    /// Blended dollars per million total tokens.
    pub fn cost_per_million(&self) -> Option<f64> {
        let total = self.total_tokens();
        (total > 0 && self.cost > 0.0).then(|| self.cost / total as f64 * 1_000_000.0)
    }

    /// USD with a `*` when the cost is a lower bound and a leading `~` when part of it is
    /// an approximation; `—` when no price is known at all.
    pub fn cost_label(&self) -> String {
        self.marked_usd(self.cost, crate::format::usd)
    }

    /// `amount` (a figure derived from the cost) written as `format` says, with the marks
    /// of the cost it comes from.
    pub fn marked_usd(&self, amount: f64, format: impl Fn(f64) -> String) -> String {
        if self.cost_unknown {
            return "—".to_owned();
        }
        let label = format(amount);
        let label = if self.lower_bound {
            format!("{label}*")
        } else {
            label
        };
        if self.approximate {
            format!("~{label}")
        } else {
            label
        }
    }

    /// Why the cost is not exact, if it is not.
    pub fn cost_hint(&self) -> Option<String> {
        let hints: Vec<&str> = [
            self.cost_unknown.then_some(UNKNOWN_HINT),
            self.lower_bound.then_some(LOWER_BOUND_HINT),
            self.approximate.then_some(APPROXIMATE_HINT),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!hints.is_empty()).then(|| hints.join("\n"))
    }
}

/// Input split by cache use, then output. Cache charts use the first three.
pub const CELL_LAYERS: [Layer<UsageCells>; 4] = [
    (UNCACHED_INPUT, UsageCells::uncached_input),
    (CACHE_WRITE, |cells| cells.cache_write),
    (CACHE_READ, |cells| cells.cache_read),
    (OUTPUT, |cells| cells.output),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Requests,
    Input,
    CacheWrite,
    CacheRead,
    Output,
    Total,
    CacheHit,
    Cost,
    AvgTtft,
    P95Ttft,
}

impl SortColumn {
    pub fn format(self, cells: &UsageCells) -> String {
        match self {
            Self::Requests => cells.requests.to_string(),
            Self::Input => compact_tokens(cells.uncached_input()),
            Self::CacheWrite => compact_tokens(cells.cache_write),
            Self::CacheRead => compact_tokens(cells.cache_read),
            Self::Output => compact_tokens(cells.output),
            Self::Total => compact_tokens(cells.total_tokens()),
            Self::CacheHit => cells
                .cache_hit_rate()
                .map_or_else(|| "—".into(), |rate| format!("{rate:.1}%")),
            Self::Cost => cells.cost_label(),
            Self::AvgTtft => cells
                .ttft_ms
                .map_or_else(|| "—".into(), |ttft| crate::format::latency(ttft as f64)),
            Self::P95Ttft => cells
                .ttft_p95_ms
                .map_or_else(|| "—".into(), |ttft| crate::format::latency(ttft as f64)),
        }
    }

    pub fn value(self, cells: &UsageCells) -> f64 {
        match self {
            Self::Requests => cells.requests as f64,
            Self::Input => cells.uncached_input() as f64,
            Self::CacheWrite => cells.cache_write as f64,
            Self::CacheRead => cells.cache_read as f64,
            Self::Output => cells.output as f64,
            Self::Total => cells.total_tokens() as f64,
            Self::CacheHit => cells.cache_hit_rate().unwrap_or_default(),
            Self::Cost => cells.cost,
            Self::AvgTtft => cells.ttft_ms.unwrap_or_default() as f64,
            Self::P95Ttft => cells.ttft_p95_ms.unwrap_or_default() as f64,
        }
    }
}

// Cost and totals first: they stay visible when the tab is narrow.
pub const COLUMNS: [(&str, SortColumn, &str); 10] = [
    ("Cost", SortColumn::Cost, "Estimated cost in USD"),
    ("Total", SortColumn::Total, "All input and output tokens"),
    (
        "Cache hit",
        SortColumn::CacheHit,
        "Cache read share of all input tokens",
    ),
    (
        "Requests",
        SortColumn::Requests,
        "Provider attempts, including failures",
    ),
    (
        "Input",
        SortColumn::Input,
        "Input tokens not served from or written to cache",
    ),
    (
        "Cache write",
        SortColumn::CacheWrite,
        "Input tokens written to the prompt cache",
    ),
    (
        "Cache read",
        SortColumn::CacheRead,
        "Input tokens served from the prompt cache",
    ),
    (
        "Output",
        SortColumn::Output,
        "Output tokens, including reasoning",
    ),
    (
        "Avg TTFT",
        SortColumn::AvgTtft,
        "Mean time to first token over the requests that observed one, rolled-up days included",
    ),
    (
        "p95 TTFT",
        SortColumn::P95Ttft,
        "95th percentile (nearest rank) of the time to first token over the retained requests; rolled-up days keep no request to rank, and a week or a month does not combine daily percentiles",
    ),
];

pub const LOWER_BOUND_HINT: &str =
    "Some requests have no known price or reported no usage; the cost is a lower bound.";

pub const UNKNOWN_HINT: &str =
    "No price is known for these requests at today's prices; the cost is unknown, not zero.";

pub const APPROXIMATE_HINT: &str = "Part of this cost is approximate: rolled-up days are priced at the standard base price per token kind.";

pub struct TableRow {
    pub label: String,
    pub cells: UsageCells,
    pub children: Vec<(String, UsageCells)>,
}

/// `vscroll` is off when the table already sits in a vertical scroll area, as nested
/// vertical scroll areas would leave the table a fixed, cramped height.
#[allow(clippy::too_many_arguments)]
pub fn breakdown_table(
    ui: &mut Ui,
    id: &str,
    dimension_label: &str,
    rows: &[TableRow],
    total: &UsageCells,
    sort: &mut Option<(SortColumn, bool)>,
    show_children: bool,
    vscroll: bool,
) {
    let current = *sort;
    let mut order: Vec<&TableRow> = rows.iter().collect();
    if let Some((column, descending)) = current {
        order.sort_by(|left, right| {
            let ordering = column
                .value(&left.cells)
                .total_cmp(&column.value(&right.cells));
            if descending {
                ordering.reverse()
            } else {
                ordering
            }
        });
    }
    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
    TableBuilder::new(ui)
        .id_salt(id)
        .striped(true)
        .resizable(true)
        .vscroll(vscroll)
        .cell_layout(egui::Layout::right_to_left(egui::Align::Center))
        .column(Column::initial(150.0).at_least(110.0).clip(true))
        .columns(Column::auto().at_least(56.0), COLUMNS.len())
        .header(row_height, |mut header| {
            header.col(|ui| {
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.strong(dimension_label);
                });
            });
            for (title, column, hint) in COLUMNS {
                header.col(|ui| {
                    let marker = match current {
                        Some((sorted, true)) if sorted == column => " ▼",
                        Some((sorted, false)) if sorted == column => " ▲",
                        _ => "",
                    };
                    let clicked = ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(format!("{title}{marker}")).strong(),
                            )
                            .frame(false),
                        )
                        .on_hover_text(hint)
                        .clicked();
                    if clicked {
                        *sort = match current {
                            Some((sorted, true)) if sorted == column => Some((column, false)),
                            Some((sorted, false)) if sorted == column => None,
                            _ => Some((column, true)),
                        };
                    }
                });
            }
        })
        .body(|mut body| {
            for row in order {
                body.row(row_height, |mut table_row| {
                    cells_row(&mut table_row, &row.label, &row.cells, false);
                });
                if show_children {
                    for (model, cells) in &row.children {
                        body.row(row_height, |mut table_row| {
                            cells_row(&mut table_row, &format!("    └ {model}"), cells, false);
                        });
                    }
                }
            }
            body.row(row_height, |mut table_row| {
                cells_row(&mut table_row, "Total", total, true);
            });
        });
}

fn cells_row(
    row: &mut egui_extras::TableRow<'_, '_>,
    label: &str,
    cells: &UsageCells,
    strong: bool,
) {
    let text = |value: String| {
        let text = egui::RichText::new(value);
        if strong { text.strong() } else { text }
    };
    row.col(|ui| {
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.label(text(label.to_owned())).on_hover_text(label);
        });
    });
    for (_, column, _) in COLUMNS {
        row.col(|ui| {
            let response = ui.label(text(column.format(cells)));
            if column == SortColumn::Cost
                && let Some(hint) = cells.cost_hint()
            {
                response.on_hover_text(hint);
            } else if column == SortColumn::P95Ttft {
                response.on_hover_text(p95_hint(cells));
            }
        });
    }
}

pub const TILE_WIDTH: f32 = 132.0;

/// What a p95 cell is computed from, so that its sample is never hidden.
fn p95_hint(cells: &UsageCells) -> String {
    match cells.ttft_p95_ms {
        Some(_) => format!(
            "Nearest-rank p95 of {} retained requests; {} observed a first-token time in all.",
            cells.ttft_ranked, cells.ttft_count
        ),
        None if cells.p95_folded => {
            "Not shown: this row folds several groups together, and percentiles of groups cannot be combined.".to_owned()
        }
        None if cells.ttft_count > 0 => format!(
            "No percentile: none of the {} observations has a retained request to rank (rolled-up days keep only a sum and a count).",
            cells.ttft_count
        ),
        None => "No request observed a first-token time.".to_owned(),
    }
}

/// The four cards of the Overview: Requests, Tokens, Cost and Latency. `day_count` is the
/// number of days `total` covers, which can exceed `days` when older days are left out of
/// the charts. Latency is the mean first-token time and the mean duration, each with the
/// number of requests it covers; the percentiles are in the Analysis.
pub fn overview_tiles_over(
    total: &UsageCells,
    days: &[(LocalDay, UsageCells)],
    day_count: usize,
    cost_title: &str,
) -> Vec<Tile> {
    let daily = |metric: fn(&UsageCells) -> f64| -> Vec<f64> {
        days.iter().map(|(_, cells)| metric(cells)).collect()
    };
    let day_count = day_count.max(1) as f64;
    let rate =
        |rate: Option<f64>| rate.map_or_else(|| "—".to_owned(), |rate| format!("{rate:.1}%"));
    let ttft_hint = if total.ttft_count == 0 {
        "No request observed a first-token time.".to_owned()
    } else {
        format!(
            "Mean first-token time of the {} requests that observed one; the others are not counted.",
            total.ttft_count
        )
    };
    vec![
        Tile {
            title: "Requests".to_owned(),
            value: total.requests.to_string(),
            detail: match total.failure_rate() {
                Some(failure) => format!(
                    "{} failed · {} failure rate",
                    total.failed,
                    rate(Some(failure))
                ),
                None => "—".to_owned(),
            },
            extra: Vec::new(),
            sparkline: Some(daily(|cells| cells.requests as f64)),
            hint: None,
        },
        Tile {
            title: "Tokens".to_owned(),
            value: compact_tokens(total.total_tokens()),
            detail: format!(
                "in {} · out {}",
                compact_tokens(total.input),
                compact_tokens(total.output)
            ),
            extra: vec![
                format!("cache hit {}", rate(total.cache_hit_rate())),
                format!("{} reasoning", compact_tokens(total.reasoning)),
            ],
            sparkline: Some(daily(|cells| cells.total_tokens() as f64)),
            hint: None,
        },
        Tile {
            title: cost_title.to_owned(),
            value: total.cost_label(),
            detail: total.marked_usd(total.cost / day_count, |cost| format!("${cost:.2} / day")),
            extra: vec![total.cost_per_million().map_or_else(
                || "— per 1M tokens".to_owned(),
                |cost| {
                    format!(
                        "{} per 1M tokens",
                        total.marked_usd(cost, |cost| format!("${cost:.2}"))
                    )
                },
            )],
            sparkline: Some(daily(|cells| {
                if cells.cost_unknown {
                    f64::NAN
                } else {
                    cells.cost
                }
            })),
            hint: total.cost_hint(),
        },
        Tile {
            title: "Latency".to_owned(),
            value: total
                .ttft_ms
                .map_or_else(|| "—".into(), |ttft| crate::format::latency(ttft as f64)),
            detail: "avg time to first token".to_owned(),
            extra: vec![
                format!("{} of {} requests", total.ttft_count, total.requests),
                format!(
                    "avg duration {} · {} requests",
                    total.duration_ms.map_or_else(
                        || "—".into(),
                        |ms| if ms == 0 {
                            // A real sum under one request-millisecond: not the same as no duration.
                            "<1ms".to_owned()
                        } else {
                            crate::format::latency(ms as f64)
                        }
                    ),
                    total.requests
                ),
            ],
            sparkline: Some(daily(|cells| {
                cells.ttft_ms.map_or(f64::NAN, |ttft| ttft as f64)
            })),
            hint: Some(ttft_hint),
        },
    ]
}

/// What a day of the request health chart says on hover: its failure rate, or that it has
/// no data (a day without a request has no rate, not a rate of zero).
pub fn health_label(day: LocalDay, cells: &UsageCells) -> String {
    match cells.failure_rate() {
        Some(failure) => format!(
            "{day} · {} requests · {} failed · {failure:.1}% failure rate",
            cells.requests, cells.failed
        ),
        None => format!("{day} · No data"),
    }
}

/// Requests per day, split into the ones that succeeded and the ones that failed. A day
/// without a request has no bar of requests, only a short grey marker that says so.
pub fn daily_request_health_chart(
    ui: &mut Ui,
    id: &str,
    first: LocalDay,
    days: &[(LocalDay, UsageCells)],
) {
    let colors = palette();
    let busiest = days
        .iter()
        .map(|(_, cells)| cells.requests)
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    let labels: Rc<Vec<String>> = Rc::new(
        days.iter()
            .map(|(day, cells)| health_label(*day, cells))
            .collect(),
    );
    let bars = |value: &dyn Fn(&UsageCells) -> f64| -> Vec<Bar> {
        days.iter()
            .enumerate()
            .map(|(index, (_, cells))| Bar::new(index as f64, value(cells)).width(0.7))
            .collect()
    };
    let ok = bars(&|cells| cells.requests.saturating_sub(cells.failed) as f64);
    let failed = bars(&|cells| cells.failed.min(cells.requests) as f64);
    let hover = BarHover::default();
    let label_of = |labels: Rc<Vec<String>>| {
        move |bar: &Bar| {
            labels
                .get(bar.argument as usize)
                .cloned()
                .unwrap_or_default()
        }
    };
    let succeeded_chart = hover.chart(
        BarChart::new("Succeeded", ok).color(SERIES[0]),
        label_of(Rc::clone(&labels)),
    );
    let failed_chart = hover
        .chart(
            BarChart::new("Failed", failed).color(colors.ERROR_FG),
            label_of(Rc::clone(&labels)),
        )
        .stack_on(&[&succeeded_chart]);
    // A marker, not a measurement: a day with requests has none.
    let marker = busiest * 0.04;
    let none: Vec<Bar> = days
        .iter()
        .enumerate()
        .filter(|(_, (_, cells))| cells.requests == 0)
        .map(|(index, _)| Bar::new(index as f64, marker).width(0.7))
        .collect();
    let no_data = hover.chart(
        BarChart::new("No data", none).color(colors.BORDER),
        label_of(labels),
    );
    let plot = day_plot(id, first, 170.0)
        .legend(Legend::default())
        .y_axis_formatter(|mark, _| format!("{:.0}", mark.value.max(0.0)))
        .show(ui, |plot| {
            plot.bar_chart(succeeded_chart);
            plot.bar_chart(failed_chart);
            plot.bar_chart(no_data);
        });
    hover.paint(ui, &plot.transform);
}

pub fn daily_token_chart(ui: &mut Ui, id: &str, first: LocalDay, days: &[(LocalDay, UsageCells)]) {
    let hover = BarHover::default();
    let charts = stacked_day_bars(days, first, &CELL_LAYERS, &hover);
    let plot = day_plot(id, first, 170.0)
        .legend(Legend::default())
        .y_axis_formatter(|mark, _| compact_tokens(mark.value.max(0.0) as u64))
        .show(ui, |plot| {
            for chart in charts {
                plot.bar_chart(chart);
            }
        });
    hover.paint(ui, &plot.transform);
}

pub fn daily_cost_chart(ui: &mut Ui, id: &str, first: LocalDay, days: &[(LocalDay, UsageCells)]) {
    let bars = days
        .iter()
        .enumerate()
        .map(|(day, (_, cells))| Bar::new(day as f64, cells.cost).width(0.7))
        .collect();
    let hover = BarHover::default();
    let labels: Vec<String> = days.iter().map(|(_, cells)| cells.cost_label()).collect();
    let chart = hover.chart(BarChart::new("Cost", bars).color(SERIES[0]), move |bar| {
        let label = labels
            .get(bar.argument as usize)
            .cloned()
            .unwrap_or_default();
        format!("{} · {label}", first.add_days(bar.argument as i64))
    });
    let plot = day_plot(id, first, 170.0)
        .y_axis_formatter(|mark, _| format!("${:.2}", mark.value))
        .show(ui, |plot| plot.bar_chart(chart));
    hover.paint(ui, &plot.transform);
}

/// `days` must be contiguous: each one is placed by its offset from the first.
pub fn activity_grid(ui: &mut Ui, id: &str, days: &[(LocalDay, UsageCells)]) {
    let (Some((first, _)), Some((last, _))) = (days.first(), days.last()) else {
        return;
    };
    let start = first.week_start();
    let weeks = (last.days_since(start) / 7 + 1) as usize;
    let mut values = vec![vec![0.0; weeks]; 7];
    let mut labels = vec![vec![String::new(); weeks]; 7];
    for (day, cells) in days {
        let offset = day.days_since(start);
        let (week, weekday) = ((offset / 7) as usize, (offset % 7) as usize);
        values[weekday][week] = cells.total_tokens() as f64;
        labels[weekday][week] = format!(
            "{day}: {} tokens · {}",
            compact_tokens(cells.total_tokens()),
            cells.cost_label()
        );
    }
    let rows: Vec<String> = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        .into_iter()
        .map(String::from)
        .collect();
    let tooltip = |row: usize, column: usize| {
        let text = &labels[row][column];
        if text.is_empty() {
            "Outside the period".into()
        } else {
            text.clone()
        }
    };
    let grid = format!("{id}-grid");
    egui::ScrollArea::horizontal().id_salt(id).show(ui, |ui| {
        heat_grid(ui, &grid, &rows, &[], &values, &tooltip, vec2(14.0, 14.0));
    });
}

pub fn segment_color(index: usize) -> Color32 {
    SERIES[index % SERIES.len()]
}

/// Heading of a run's message list, plus a note when `hidden` replay-only messages are
/// not listed. `listed` falls short of `total` without a note while pages remain.
pub fn message_heading(listed: usize, hidden: usize, total: usize) -> (String, Option<String>) {
    let heading = if listed == total {
        format!("Messages ({listed})")
    } else {
        format!("Messages ({listed} of {total})")
    };
    let noun = if hidden == 1 { "message" } else { "messages" };
    let note =
        (hidden > 0).then(|| format!("{hidden} replay-only {noun} hidden · counted in the budget"));
    (heading, note)
}

/// [`budget_bar`] without a free share when the context window is not known.
pub fn segments_bar(ui: &mut Ui, segments: &[(&str, u64)], window: Option<u64>) {
    let used: u64 = segments.iter().map(|(_, tokens)| tokens).sum();
    let scale = window.unwrap_or(used).max(used).max(1) as f32;
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 14.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, palette().BORDER);
    let mut x = rect.left();
    for (index, (_, tokens)) in segments.iter().enumerate() {
        let w = rect.width() * *tokens as f32 / scale;
        let part = Rect::from_min_max(
            pos2(x, rect.top()),
            pos2((x + w).min(rect.right()), rect.bottom()),
        );
        painter.rect_filled(part, 0.0, segment_color(index));
        x += w;
    }
    response.on_hover_text(
        segments
            .iter()
            .map(|(label, tokens)| format!("{label}: {tokens}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    ui.horizontal_wrapped(|ui| {
        for (index, (label, tokens)) in segments.iter().enumerate() {
            ui.label(egui::RichText::new("■").color(segment_color(index)));
            ui.label(muted(format!("{label} {}", compact_tokens(*tokens))));
        }
        if let Some(window) = window {
            ui.label(egui::RichText::new("■").color(palette().BORDER));
            ui.label(muted(format!(
                "Free {}",
                compact_tokens(window.saturating_sub(used))
            )));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(input: u64, cache_read: u64, cost: f64, lower_bound: bool) -> UsageCells {
        UsageCells {
            requests: 4,
            failed: 1,
            input,
            output: 30,
            cache_read,
            cache_write: 10,
            reasoning: 7,
            cost,
            lower_bound,
            approximate: false,
            cost_unknown: false,
            ttft_ms: None,
            ttft_count: 0,
            duration_ms: None,
            ttft_p95_ms: None,
            ttft_ranked: 0,
            p95_folded: false,
        }
    }

    fn rightmost_bar(harness: &egui_kittest::Harness<'_>, color: Color32) -> (Rect, Rect) {
        harness
            .output()
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(bar) if bar.stroke.color == color => {
                    Some((bar.rect, shape.clip_rect))
                }
                _ => None,
            })
            .max_by(|(a, _), (b, _)| a.center().x.total_cmp(&b.center().x))
            .expect("chart bar")
    }

    fn hover_labels<'a>(
        harness: &'a egui_kittest::Harness<'_>,
        expected: &'a str,
    ) -> impl Iterator<Item = (&'a egui::epaint::TextShape, Rect)> + 'a {
        harness
            .output()
            .shapes
            .iter()
            .filter_map(move |shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == expected => {
                    Some((text, shape.clip_rect))
                }
                _ => None,
            })
    }

    fn check_rightmost_bar_hover(
        chart: impl Fn(&mut Ui, &str, LocalDay, &[(LocalDay, UsageCells)]),
        color: Color32,
        expected: &str,
    ) {
        let day = LocalDay::parse("2026-10-14").unwrap();
        let days = [
            (day, UsageCells::default()),
            (
                day.add_days(1),
                UsageCells {
                    output: 123,
                    cost: 1.5,
                    ..UsageCells::default()
                },
            ),
        ];
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(vec2(320.0, 190.0))
            .build_ui(|ui| chart(ui, "daily-hover", day, &days));

        let (bar, plot_clip) = rightmost_bar(&harness, color);
        harness.hover_at(bar.center());
        harness.step();
        let (label, clip_rect) = hover_labels(&harness, expected)
            .next()
            .expect("complete hover label for the last bar");
        let label = label.visual_bounding_rect();
        assert!(
            clip_rect.intersect(plot_clip).contains_rect(label),
            "{expected:?} at {label:?} must fit within the visible plot {plot_clip:?}"
        );

        harness.remove_cursor();
        harness.step();
        assert!(hover_labels(&harness, expected).next().is_none());
    }

    #[test]
    fn daily_token_hover_label_is_visible_at_the_top_right() {
        check_rightmost_bar_hover(daily_token_chart, SERIES[3], "2026-10-15 · Output: 123");
    }

    #[test]
    fn daily_cost_hover_label_is_visible_at_the_top_right() {
        check_rightmost_bar_hover(daily_cost_chart, SERIES[0], "2026-10-15 · $1.50");
    }

    #[test]
    fn the_model_cost_hover_label_is_visible_at_the_top_right() {
        check_rightmost_bar_hover(
            |ui, id, first, days| {
                let series = CostSeries {
                    label: "opus".to_owned(),
                    color: SERIES[0],
                    days: days.iter().map(|(_, cells)| *cells).collect(),
                };
                model_cost_chart(ui, id, first, &[series]);
            },
            SERIES[0],
            "2026-10-15 · opus: $1.50",
        );
    }

    #[test]
    fn the_cache_hit_label_is_visible_at_the_right_edge_and_a_day_without_input_is_no_data() {
        let day = LocalDay::parse("2026-10-14").unwrap();
        let days = [
            (day, UsageCells::default()),
            (day.add_days(1), cells(400, 100, 0.0, false)),
        ];
        let expected = "2026-10-15 · cache hit 25.0% · 100 of 400 input tokens";
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(vec2(320.0, 190.0))
            .build_ui(|ui| cache_hit_chart(ui, "cache-hover", day, &days));
        harness.hover_at(pos2(300.0, 60.0));
        harness.step();
        let (label, clip_rect) = hover_labels(&harness, expected)
            .next()
            .expect("complete hover label for the last day");
        assert!(
            clip_rect.contains_rect(label.visual_bounding_rect()),
            "{expected:?} must fit within {clip_rect:?}"
        );
        assert_eq!(
            analysis::cache_hit_label(day, &UsageCells::default()),
            "2026-10-14 · No data"
        );
        harness.remove_cursor();
        harness.step();
        assert!(hover_labels(&harness, expected).next().is_none());
    }

    #[test]
    fn the_percentile_hover_label_is_visible_at_the_right_edge_and_a_gap_day_is_no_data() {
        let day = LocalDay::parse("2026-10-14").unwrap();
        let days = [
            None,
            Some(Quantiles {
                samples: 3,
                p50_ms: 300,
                p95_ms: 900,
            }),
        ];
        let expected = "2026-10-15 · p50 300ms · p95 900ms · 3 requests";
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(vec2(320.0, 220.0))
            .build_ui(|ui| percentile_chart(ui, "ttft-days-hover", day, &days));
        harness.hover_at(pos2(300.0, 90.0));
        harness.step();
        let (label, clip_rect) = hover_labels(&harness, expected)
            .next()
            .expect("complete hover label for the last day");
        assert!(
            clip_rect.contains_rect(label.visual_bounding_rect()),
            "{expected:?} must fit within {clip_rect:?}"
        );
        assert_eq!(
            latency::day_label(day, days[0].as_ref()),
            "2026-10-14 · No data"
        );
        harness.remove_cursor();
        harness.step();
        assert!(hover_labels(&harness, expected).next().is_none());
    }

    #[test]
    fn the_scatter_names_the_two_times_of_the_request_under_the_pointer_even_at_the_edge() {
        let points = [(100, 900), (2_300, 9_000)];
        let expected = "TTFT 2.3s · duration 9.0s";
        let mut harness = egui_kittest::Harness::builder()
            .allow_missing_glyphs()
            .with_size(vec2(320.0, 300.0))
            .build_ui(|ui| scatter_chart(ui, "ttft-scatter-hover", &points));
        harness.step();
        let (dot, plot_clip) = harness
            .output()
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Circle(circle) if circle.radius < 3.0 => {
                    Some((circle.center, shape.clip_rect))
                }
                _ => None,
            })
            .max_by(|(a, _), (b, _)| a.x.total_cmp(&b.x))
            .expect("a dot for the slowest request");
        assert!(hover_labels(&harness, expected).next().is_none());
        harness.hover_at(dot);
        harness.step();
        let (label, clip_rect) = hover_labels(&harness, expected)
            .next()
            .expect("the label of the request under the pointer");
        assert!(
            clip_rect
                .intersect(plot_clip)
                .contains_rect(label.visual_bounding_rect()),
            "{expected:?} must fit within the visible plot {plot_clip:?}"
        );
        harness.hover_at(pos2(dot.x - 60.0, dot.y + 60.0));
        harness.step();
        assert!(
            hover_labels(&harness, expected).next().is_none(),
            "far from every dot nothing is named"
        );
    }

    #[test]
    fn a_day_without_requests_says_no_data_on_hover_at_the_edge() {
        check_rightmost_bar_hover(
            daily_request_health_chart,
            palette().BORDER,
            "2026-10-15 · No data",
        );
    }

    #[test]
    fn a_day_of_the_request_health_reads_failed_over_requests_and_no_data_is_not_zero() {
        let day = LocalDay::parse("2026-10-14").unwrap();
        let busy = UsageCells {
            requests: 8,
            failed: 2,
            ..UsageCells::default()
        };
        assert_eq!(
            health_label(day, &busy),
            "2026-10-14 · 8 requests · 2 failed · 25.0% failure rate"
        );
        assert_eq!(
            health_label(day, &UsageCells::default()),
            "2026-10-14 · No data"
        );
        assert_eq!(busy.failure_rate(), Some(25.0));
        assert_eq!(UsageCells::default().failure_rate(), None);
    }

    #[test]
    fn daily_token_hover_label_fits_when_glyphs_overhang_the_wrap_width() {
        let day = LocalDay::parse("2026-10-14").unwrap();
        let usage = |cache_write| UsageCells {
            input: cache_write,
            cache_write,
            ..UsageCells::default()
        };
        let days = [(day, usage(10)), (day.add_days(1), usage(12_300))];
        let expected = "2026-10-15 · Cache write: 12.3K";
        // With the bundled font, glyphs overhang the initial wrap width at 216pt
        // on one line and at 128pt even after wrapping.
        for width in [216.0, 128.0] {
            let mut harness = egui_kittest::Harness::builder()
                .allow_missing_glyphs()
                .with_size(vec2(width, 190.0))
                .build_ui(|ui| {
                    crate::theme::install(ui.ctx());
                    ui.set_style(ui.ctx().global_style());
                    daily_token_chart(ui, "daily-hover", day, &days);
                });

            let (bar, _) = rightmost_bar(&harness, SERIES[1]);
            harness.hover_at(pos2(bar.center().x, bar.bottom() - 12.0));
            harness.step();
            let mut labels = hover_labels(&harness, expected);
            let (label, clip_rect) = labels
                .next()
                .unwrap_or_else(|| panic!("{width}pt: missing hover label"));
            assert!(labels.next().is_none(), "{width}pt: duplicate hover label");
            assert!(!label.galley.elided, "{width}pt: hover label was shortened");
            assert!(
                clip_rect.contains_rect(label.visual_bounding_rect()),
                "{width}pt: hover label extends outside {clip_rect:?}"
            );
        }
    }

    #[test]
    fn columns_read_cells_as_the_usage_tab_shows_them() {
        let none = cells(0, 0, 0.0042, true);
        assert_eq!(SortColumn::CacheHit.format(&none), "—");
        assert_eq!(SortColumn::Cost.format(&none), "$0.0042*");
        assert_eq!(SortColumn::Input.format(&none), "0");

        let some = cells(400, 100, 1.5, false);
        assert_eq!(SortColumn::CacheHit.format(&some), "25.0%");
        assert_eq!(SortColumn::Cost.format(&some), "$1.50");
        assert_eq!(SortColumn::Input.format(&some), "290");
        assert_eq!(SortColumn::Total.format(&some), "430");
        assert_eq!(SortColumn::CacheHit.value(&some), 25.0);
    }

    #[test]
    fn overview_cards_name_each_measure_and_an_unknown_latency_is_a_dash() {
        let day = LocalDay::parse("2026-10-14").unwrap();
        let total = cells(400, 100, 1.5, true);
        let tiles = overview_tiles_over(
            &total,
            &[(day, total), (day.add_days(1), UsageCells::default())],
            2,
            "Cost",
        );
        let text: Vec<_> = tiles
            .iter()
            .map(|tile| {
                format!(
                    "{} | {} | {} | {}",
                    tile.title,
                    tile.value,
                    tile.detail,
                    tile.extra.join(" | ")
                )
            })
            .collect();
        assert_eq!(
            text,
            [
                "Requests | 4 | 1 failed · 25.0% failure rate | ",
                "Tokens | 430 | in 400 · out 30 | cache hit 25.0% | 7 reasoning",
                "Cost | $1.50* | $0.75 / day* | $3488.37* per 1M tokens",
                "Latency | — | avg time to first token | 0 of 4 requests | avg duration — · 4 requests",
            ]
        );
        assert_eq!(tiles[2].sparkline.as_deref(), Some(&[1.5, 0.0][..]));
        assert_eq!(tiles[0].sparkline.as_deref(), Some(&[4.0, 0.0][..]));
    }

    #[test]
    fn the_latency_card_reads_the_mean_duration_with_the_requests_it_covers() {
        let total = UsageCells {
            ttft_ms: Some(840),
            ttft_count: 3,
            duration_ms: Some(3_200),
            ..cells(400, 100, 1.5, false)
        };
        let tiles = overview_tiles_over(&total, &[], 1, "Cost");
        assert_eq!(tiles[3].value, "840ms");
        assert_eq!(
            tiles[3].extra,
            ["3 of 4 requests", "avg duration 3.2s · 4 requests"]
        );
        // A real sum below one request-millisecond is not the same as no duration at all.
        let tiny = UsageCells {
            duration_ms: Some(0),
            ..total
        };
        assert_eq!(
            overview_tiles_over(&tiny, &[], 1, "Cost")[3].extra[1],
            "avg duration <1ms · 4 requests"
        );
        let none = UsageCells {
            duration_ms: None,
            ..total
        };
        assert_eq!(
            overview_tiles_over(&none, &[], 1, "Cost")[3].extra[1],
            "avg duration — · 4 requests"
        );
    }

    #[test]
    fn the_ttft_columns_read_a_mean_and_a_p95_and_a_missing_one_is_a_dash_not_zero() {
        let some = UsageCells {
            ttft_ms: Some(840),
            ttft_count: 4,
            ttft_p95_ms: Some(2_300),
            ttft_ranked: 3,
            ..cells(400, 100, 1.5, false)
        };
        assert_eq!(SortColumn::AvgTtft.format(&some), "840ms");
        assert_eq!(SortColumn::P95Ttft.format(&some), "2.3s");
        assert_eq!(SortColumn::P95Ttft.value(&some), 2_300.0);
        let zero = UsageCells {
            ttft_p95_ms: Some(0),
            ttft_ranked: 1,
            ttft_count: 1,
            ..cells(400, 100, 1.5, false)
        };
        assert_eq!(
            SortColumn::P95Ttft.format(&zero),
            "0ms",
            "0 ms is a value, not a dash"
        );
        assert!(
            p95_hint(&zero).contains("1 retained requests"),
            "{}",
            p95_hint(&zero)
        );
        let none = cells(400, 100, 1.5, false);
        assert_eq!(SortColumn::AvgTtft.format(&none), "—");
        assert_eq!(SortColumn::P95Ttft.format(&none), "—");
        assert!(
            p95_hint(&some).contains("3 retained requests")
                && p95_hint(&some).contains("4 observed"),
            "{}",
            p95_hint(&some)
        );
        let in_rolled_up_days = UsageCells {
            ttft_count: 9,
            ..none
        };
        assert!(
            p95_hint(&in_rolled_up_days)
                .contains("none of the 9 observations has a retained request"),
            "{}",
            p95_hint(&in_rolled_up_days)
        );
        let folded = UsageCells {
            p95_folded: true,
            ttft_count: 9,
            ..none
        };
        let hint = p95_hint(&folded);
        assert!(hint.contains("folds several groups"), "{hint}");
        assert!(
            !hint.contains("rolled-up"),
            "a folded row is not a rolled-up one: {hint}"
        );
        assert!(p95_hint(&none).contains("No request observed"));
    }
}
