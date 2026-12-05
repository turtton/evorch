//! The charts and lists of the Usage Analysis: a distribution donut with its ranking, the
//! daily cost of the leading models, the cache hit rate over time and the Project x Model
//! cells. Pure over egui, the theme and [`UsageCells`], like the rest of the module.
use std::rc::Rc;

use egui::{Color32, Mesh, Pos2, Sense, Stroke, Ui, Vec2, vec2};
use egui_plot::{Bar, BarChart, Line, PlotPoint, PlotPoints, Points};

use super::{BarHover, SERIES, UsageCells, day_plot, paint_hover_label};
use crate::format::compact_count as compact_tokens;
use crate::model::local_day::LocalDay;
use crate::theme::text::muted;
use crate::theme::tokens::palette;

/// One slice of a distribution: what it is, how much of the whole, and what it used.
pub struct ShareRow {
    pub label: String,
    pub color: Color32,
    pub fraction: f64,
    pub cells: UsageCells,
    /// What the label means when it is not self-evident (Unknown, Rolled up, Other).
    pub hint: Option<String>,
}

impl ShareRow {
    fn tooltip(&self) -> String {
        let mut text = format!(
            "{}: {:.1}% · {} · {} tok",
            self.label,
            self.fraction * 100.0,
            self.cells.cost_label(),
            compact_tokens(self.cells.total_tokens())
        );
        if let Some(hint) = &self.hint {
            text = format!("{text}\n{hint}");
        }
        text
    }
}

pub const NO_SHARES: &str = "No usage for these filters.";

const DONUT_DIAMETER: f32 = 168.0;
const HOLE: f32 = 0.62;
/// The width of the gap left between two slices, in radians.
const GAP: f32 = 0.02;

/// A triangle strip for the ring between `inner` and `outer` from angle `from` to `to`.
fn ring_slice(
    center: Pos2,
    (inner, outer): (f32, f32),
    (from, to): (f32, f32),
    color: Color32,
) -> Mesh {
    let steps = (((to - from) / std::f32::consts::TAU * 96.0).ceil() as usize).max(2);
    let mut mesh = Mesh::default();
    for step in 0..=steps {
        let angle = from + (to - from) * step as f32 / steps as f32;
        let direction = vec2(angle.cos(), angle.sin());
        mesh.colored_vertex(center + direction * outer, color);
        mesh.colored_vertex(center + direction * inner, color);
        if step > 0 {
            let at = (step * 2) as u32;
            mesh.add_triangle(at - 2, at - 1, at);
            mesh.add_triangle(at - 1, at + 1, at);
        }
    }
    mesh
}

/// The slice under `pointer`, if it is over the ring. Slices start at the top and run
/// clockwise, as [`donut`] draws them.
fn slice_at(rows: &[ShareRow], center: Pos2, pointer: Pos2) -> Option<usize> {
    let offset = pointer - center;
    let outer = DONUT_DIAMETER / 2.0;
    if offset.length() > outer || offset.length() < outer * HOLE {
        return None;
    }
    let total: f64 = rows.iter().map(|row| row.fraction).sum();
    if total <= 0.0 {
        return None;
    }
    let turn =
        (offset.y.atan2(offset.x) + std::f32::consts::FRAC_PI_2).rem_euclid(std::f32::consts::TAU);
    let mut end = 0.0_f64;
    rows.iter().position(|row| {
        end += row.fraction / total * f64::from(std::f32::consts::TAU);
        f64::from(turn) < end
    })
}

/// A ring split by `rows` with `center` (a headline and a caption) in the hole. A slice
/// reads its share, cost and tokens on hover; the ranking beside it says the same in text.
pub fn donut(ui: &mut Ui, rows: &[ShareRow], center: (&str, &str), name: &str) {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(DONUT_DIAMETER), Sense::hover());
    let colors = palette();
    let middle = rect.center();
    let outer = DONUT_DIAMETER / 2.0 - 3.0;
    let hovered = ui
        .input(|input| input.pointer.hover_pos())
        .filter(|_| response.hovered())
        .and_then(|pointer| slice_at(rows, middle, pointer));
    let total: f64 = rows.iter().map(|row| row.fraction).sum();
    let painter = ui.painter();
    if total <= 0.0 {
        painter.add(ring_slice(
            middle,
            (outer * HOLE, outer),
            (0.0, std::f32::consts::TAU),
            colors.SURFACE_RAISED,
        ));
    } else {
        let gap = if rows.len() > 1 { GAP } else { 0.0 };
        let mut start = -std::f32::consts::FRAC_PI_2;
        for (index, row) in rows.iter().enumerate() {
            let sweep = (row.fraction / total) as f32 * std::f32::consts::TAU;
            if sweep > 0.0 {
                let bump = if hovered == Some(index) { 3.0 } else { 0.0 };
                let from = start + gap / 2.0;
                let to = (start + sweep - gap / 2.0).max(from + 0.001);
                painter.add(ring_slice(
                    middle,
                    (outer * HOLE - bump, outer + bump),
                    (from, to),
                    row.color,
                ));
            }
            start += sweep;
        }
    }
    painter.text(
        middle - vec2(0.0, 8.0),
        egui::Align2::CENTER_CENTER,
        center.0,
        egui::TextStyle::Heading.resolve(ui.style()),
        colors.TEXT,
    );
    painter.text(
        middle + vec2(0.0, 12.0),
        egui::Align2::CENTER_CENTER,
        center.1,
        egui::TextStyle::Small.resolve(ui.style()),
        colors.TEXT_MUTED,
    );
    let summary = rows
        .iter()
        .map(|row| format!("{} {:.1}%", row.label, row.fraction * 100.0))
        .collect::<Vec<_>>()
        .join(", ");
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Other, true, format!("{name}: {summary}"))
    });
    if let Some(index) = hovered {
        response.on_hover_text(rows[index].tooltip());
    }
}

/// One row per slice: its swatch and name, share, cost, tokens and cache hit rate.
pub fn ranking(ui: &mut Ui, id_salt: impl std::hash::Hash + std::fmt::Debug, rows: &[ShareRow]) {
    if rows.is_empty() {
        ui.label(muted(NO_SHARES));
        return;
    }
    egui::Grid::new(id_salt).striped(true).show(ui, |ui| {
        for row in rows {
            ui.horizontal(|ui| {
                ui.set_max_width(220.0);
                let (swatch, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().rect_filled(swatch, 2.0, row.color);
                ui.add(egui::Label::new(&row.label).truncate())
                    .on_hover_text(row.tooltip());
            });
            ui.label(format!("{:.1}%", row.fraction * 100.0));
            let cost = ui.label(row.cells.cost_label());
            if let Some(hint) = row.cells.cost_hint() {
                cost.on_hover_text(hint);
            }
            ui.label(format!("{} tok", compact_tokens(row.cells.total_tokens())));
            ui.label(
                row.cells
                    .cache_hit_rate()
                    .map_or_else(|| "cache —".into(), |rate| format!("cache {rate:.0}%")),
            );
            ui.end_row();
        }
    });
}

/// The cost of one model (or of the rest) on every day from the first one of the chart.
pub struct CostSeries {
    pub label: String,
    pub color: Color32,
    pub days: Vec<UsageCells>,
}

/// One stacked bar per day, a layer per model, in USD. A tooltip names the day, the model
/// and its cost as the tables write it (`*` a lower bound, `~` an approximation, `—` unknown).
pub fn model_cost_chart(ui: &mut Ui, id: &str, first: LocalDay, series: &[CostSeries]) {
    let hover = BarHover::default();
    let mut charts: Vec<BarChart> = Vec::new();
    for layer in series {
        let bars = layer
            .days
            .iter()
            .enumerate()
            .map(|(day, cells)| Bar::new(day as f64, cells.cost).width(0.7))
            .collect();
        let labels: Rc<Vec<String>> = Rc::new(
            layer
                .days
                .iter()
                .enumerate()
                .map(|(day, cells)| {
                    format!(
                        "{} · {}: {}",
                        first.add_days(day as i64),
                        layer.label,
                        cells.cost_label()
                    )
                })
                .collect(),
        );
        let mut chart = hover.chart(
            BarChart::new(layer.label.clone(), bars).color(layer.color),
            move |bar| {
                labels
                    .get(bar.argument as usize)
                    .cloned()
                    .unwrap_or_default()
            },
        );
        let below: Vec<&BarChart> = charts.iter().collect();
        if !below.is_empty() {
            chart = chart.stack_on(&below);
        }
        charts.push(chart);
    }
    // The legend sits above the plot, where it cannot cover the newest bars.
    ui.horizontal_wrapped(|ui| {
        for layer in series {
            let (rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
            ui.painter().rect_filled(rect, 2.0, layer.color);
            ui.label(&layer.label);
        }
    });
    let plot = day_plot(id, first, 190.0)
        .y_axis_formatter(|mark, _| format!("${:.2}", mark.value.max(0.0)))
        .show(ui, |plot| {
            for chart in charts {
                plot.bar_chart(chart);
            }
        });
    hover.paint(ui, &plot.transform);
}

/// What a day of the cache hit chart says on hover.
pub fn cache_hit_label(day: LocalDay, cells: &UsageCells) -> String {
    match cells.cache_hit_rate() {
        Some(rate) => format!(
            "{day} · cache hit {rate:.1}% · {} of {} input tokens",
            compact_tokens(cells.cache_read),
            compact_tokens(cells.input)
        ),
        None => format!("{day} · No data"),
    }
}

/// The share of input served from cache, a point per day with input; a day without input
/// has no rate and breaks the line instead of falling to zero. `days` must be contiguous.
pub fn cache_hit_chart(ui: &mut Ui, id: &str, first: LocalDay, days: &[(LocalDay, UsageCells)]) {
    let mut runs: Vec<Vec<[f64; 2]>> = Vec::new();
    let mut previous_had_rate = false;
    for (index, (_, cells)) in days.iter().enumerate() {
        match cells.cache_hit_rate() {
            Some(rate) => {
                if !previous_had_rate {
                    runs.push(Vec::new());
                }
                if let Some(run) = runs.last_mut() {
                    run.push([index as f64, rate]);
                }
                previous_had_rate = true;
            }
            None => previous_had_rate = false,
        }
    }
    let color = SERIES[2];
    let points: Vec<[f64; 2]> = runs.iter().flatten().copied().collect();
    let plot = day_plot(id, first, 170.0)
        .include_y(0.0)
        .include_y(100.0)
        .show_x(false)
        .show_y(false)
        .label_formatter(|_| None)
        .y_axis_formatter(|mark, _| format!("{:.0}%", mark.value))
        .show(ui, |plot| {
            for run in runs {
                plot.line(
                    Line::new("Cache hit rate", PlotPoints::from(run))
                        .color(color)
                        .width(2.0),
                );
            }
            plot.points(
                Points::new("Cache hit rate", PlotPoints::from(points))
                    .radius(3.0)
                    .color(color),
            );
        });
    let Some(pointer) = plot.response.hover_pos().filter(|_| !days.is_empty()) else {
        return;
    };
    let at = plot.transform.value_from_position(pointer).x.round();
    let index = (at.max(0.0) as usize).min(days.len() - 1);
    let (day, cells) = &days[index];
    let rate = cells.cache_hit_rate();
    let anchor = PlotPoint::new(index as f64, rate.unwrap_or(0.0));
    if rate.is_some() {
        ui.painter_at(*plot.transform.frame()).circle(
            plot.transform.position_from_point(&anchor),
            5.0,
            color,
            Stroke::new(1.5, palette().TEXT),
        );
    }
    paint_hover_label(ui, &plot.transform, anchor, cache_hit_label(*day, cells));
}

/// One row of the Project x Model cells: what it is and its cells, one per model column,
/// then the other models (when there are any) and the row's total.
pub struct MatrixRow {
    pub label: String,
    pub cells: Vec<UsageCells>,
}

pub struct MatrixView {
    pub row_title: &'static str,
    pub columns: Vec<String>,
    pub rows: Vec<MatrixRow>,
    /// The projects that are not rows, and the total of all.
    pub footer: Vec<MatrixRow>,
}

/// The narrowest a project or model column is, so that a name is not cut to a few letters.
const MATRIX_COLUMN: f32 = 96.0;

/// A grid with a cost per project and model. A cell with no request is a dash, so that it is
/// not read as a cost of zero; every other cell is written as a table writes a cost.
pub fn matrix(ui: &mut Ui, id: &str, view: &MatrixView) {
    egui::ScrollArea::horizontal().id_salt(id).show(ui, |ui| {
        egui::Grid::new(id)
            .striped(true)
            .spacing(vec2(12.0, 4.0))
            .min_col_width(MATRIX_COLUMN)
            .show(ui, |ui| {
                ui.strong(view.row_title);
                for column in &view.columns {
                    ui.add(egui::Label::new(egui::RichText::new(column).strong()).truncate())
                        .on_hover_text(column);
                }
                ui.end_row();
                for (index, row) in view.rows.iter().chain(&view.footer).enumerate() {
                    let total_row = index >= view.rows.len();
                    ui.add(egui::Label::new(&row.label).truncate())
                        .on_hover_text(&row.label);
                    for (cells, column) in row.cells.iter().zip(&view.columns) {
                        matrix_cell(ui, cells, &row.label, column, total_row);
                    }
                    ui.end_row();
                }
            });
    });
}

fn matrix_cell(ui: &mut Ui, cells: &UsageCells, row: &str, column: &str, strong: bool) {
    if cells.requests == 0 {
        ui.label(muted("–"));
        return;
    }
    let text = egui::RichText::new(cells.cost_label());
    let response = ui.label(if strong { text.strong() } else { text });
    let mut hover = format!(
        "{row} × {column}: {} · {} requests · {} tok",
        cells.cost_label(),
        cells.requests,
        compact_tokens(cells.total_tokens())
    );
    if let Some(hint) = cells.cost_hint() {
        hover = format!("{hover}\n{hint}");
    }
    response.on_hover_text(hover);
}
