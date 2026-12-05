//! The latency charts of the Analysis: the first-token percentiles by day, and the first-token
//! time of each request against its duration.
use egui::{Stroke, Ui, pos2, vec2};
use egui_plot::{Line, Plot, PlotPoint, PlotPoints, Points};

use super::{SERIES, day_plot, paint_hover_label};
use crate::format::latency as latency_text;
use crate::model::local_day::LocalDay;
use crate::theme::tokens::palette;

/// The median and the 95th percentile (nearest rank) of the first-token times of the requests
/// of a day, and how many requests were ranked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quantiles {
    pub samples: u32,
    pub p50_ms: u32,
    pub p95_ms: u32,
}

/// A line of the percentile chart: its name, its colour slot and the value it plots.
type Series = (&'static str, usize, fn(&Quantiles) -> u32);

const P50: usize = 0;
const P95: usize = 3;
const SCATTER_HEIGHT: f32 = 230.0;
/// How near (in points) the pointer must be to a request for the tooltip to name it.
const PICK_RADIUS: f32 = 12.0;

/// What a day of the percentile chart says on hover; a day without a ranked request has no
/// percentile, which is not zero.
pub fn day_label(day: LocalDay, quantiles: Option<&Quantiles>) -> String {
    match quantiles {
        Some(q) => format!(
            "{day} · p50 {} · p95 {} · {} requests",
            latency_text(f64::from(q.p50_ms)),
            latency_text(f64::from(q.p95_ms)),
            q.samples
        ),
        None => format!("{day} · No data"),
    }
}

/// What a request of the scatter says on hover.
pub fn point_label(ttft_ms: u32, duration_ms: u32) -> String {
    format!(
        "TTFT {} · duration {}",
        latency_text(f64::from(ttft_ms)),
        latency_text(f64::from(duration_ms))
    )
}

/// The p50 and the p95 of the first-token time, a point per day that has a ranked request; a
/// day without one breaks the lines instead of falling to zero. `days` must be contiguous
/// from `first`.
pub fn percentile_chart(ui: &mut Ui, id: &str, first: LocalDay, days: &[Option<Quantiles>]) {
    let series: [Series; 2] = [("p50", P50, |q| q.p50_ms), ("p95", P95, |q| q.p95_ms)];
    ui.horizontal_wrapped(|ui| {
        for (name, color, _) in series {
            let (rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 2.0, SERIES[color]);
            ui.label(name);
        }
    });
    let plot = day_plot(id, first, 190.0)
        .include_y(0.0)
        // Both ends of the period, so that a gap at either end keeps the span of the other charts.
        .include_x(0.0)
        .include_x(days.len().saturating_sub(1) as f64)
        .show_x(false)
        .show_y(false)
        .label_formatter(|_| None)
        .y_axis_formatter(|mark, _| latency_text(mark.value.max(0.0)))
        .show(ui, |plot| {
            for (name, color, value) in series {
                let mut runs: Vec<Vec<[f64; 2]>> = Vec::new();
                let mut previous = false;
                for (index, quantiles) in days.iter().enumerate() {
                    match quantiles {
                        Some(q) => {
                            if !previous {
                                runs.push(Vec::new());
                            }
                            if let Some(run) = runs.last_mut() {
                                run.push([index as f64, f64::from(value(q))]);
                            }
                            previous = true;
                        }
                        None => previous = false,
                    }
                }
                let points: Vec<[f64; 2]> = runs.iter().flatten().copied().collect();
                for run in runs {
                    plot.line(
                        Line::new(name, PlotPoints::from(run))
                            .color(SERIES[color])
                            .width(2.0),
                    );
                }
                plot.points(
                    Points::new(name, PlotPoints::from(points))
                        .radius(3.0)
                        .color(SERIES[color]),
                );
            }
        });
    let Some(pointer) = plot.response.hover_pos().filter(|_| !days.is_empty()) else {
        return;
    };
    let at = plot.transform.value_from_position(pointer).x.round();
    let index = (at.max(0.0) as usize).min(days.len() - 1);
    let quantiles = days[index].as_ref();
    let anchor_y = quantiles.map_or(0.0, |q| f64::from(q.p95_ms));
    let anchor = PlotPoint::new(index as f64, anchor_y);
    if let Some(q) = quantiles {
        for (_, color, value) in series {
            ui.painter_at(*plot.transform.frame()).circle(
                plot.transform
                    .position_from_point(&PlotPoint::new(index as f64, f64::from(value(q)))),
                5.0,
                SERIES[color],
                Stroke::new(1.5, palette().TEXT),
            );
        }
    }
    paint_hover_label(
        ui,
        &plot.transform,
        anchor,
        day_label(first.add_days(index as i64), quantiles),
    );
}

/// One dot per request: its time to first token (x) against its whole duration (y). Hovering
/// near a dot names its two times.
pub fn scatter_chart(ui: &mut Ui, id: &str, points: &[(u32, u32)]) {
    let color = SERIES[P50];
    let plot = Plot::new(id)
        .height(SCATTER_HEIGHT)
        .allow_zoom(false)
        .allow_drag(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .show_grid([true, true])
        .include_x(0.0)
        .include_y(0.0)
        .show_x(false)
        .show_y(false)
        .label_formatter(|_| None)
        .x_axis_label("Time to first token")
        .y_axis_label("Request duration")
        .x_axis_formatter(|mark, _| latency_text(mark.value.max(0.0)))
        .y_axis_formatter(|mark, _| latency_text(mark.value.max(0.0)))
        .show(ui, |plot| {
            let dots: Vec<[f64; 2]> = points
                .iter()
                .map(|&(ttft, duration)| [f64::from(ttft), f64::from(duration)])
                .collect();
            plot.points(
                Points::new("Requests", PlotPoints::from(dots))
                    .radius(2.0)
                    .color(color.gamma_multiply(0.7)),
            );
        });
    let Some(pointer) = plot.response.hover_pos() else {
        return;
    };
    let transform = &plot.transform;
    let nearest = points
        .iter()
        .map(|&(ttft, duration)| {
            let at = transform
                .position_from_point(&PlotPoint::new(f64::from(ttft), f64::from(duration)));
            (at.distance(pointer), ttft, duration, at)
        })
        .filter(|(distance, ..)| *distance <= PICK_RADIUS)
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let Some((_, ttft, duration, at)) = nearest else {
        return;
    };
    ui.painter_at(*transform.frame()).circle(
        pos2(at.x, at.y),
        5.0,
        color,
        Stroke::new(1.5, palette().TEXT),
    );
    paint_hover_label(
        ui,
        transform,
        PlotPoint::new(f64::from(ttft), f64::from(duration)),
        point_label(ttft, duration),
    );
}
