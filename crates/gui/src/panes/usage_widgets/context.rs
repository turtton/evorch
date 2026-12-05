//! The charts of a run's Context view: how full its window is, and the context size of each
//! of its requests over time.
use egui::{Stroke, Ui, pos2, vec2};
use egui_plot::{HLine, Line, Plot, PlotPoint, PlotPoints, Points};

use super::{SERIES, paint_hover_label};
use crate::format::compact_count as tokens_text;
use crate::theme::text::muted;
use crate::theme::tokens::palette;

const BAR_HEIGHT: f32 = 14.0;
const TREND_HEIGHT: f32 = 190.0;
/// How near (in points) the pointer must be to a request for the tooltip to name it.
const PICK_RADIUS: f32 = 14.0;
const MEASURED: usize = 0;
const ESTIMATE: usize = 1;

/// The window of a run with what is known to fill it. Every figure is in tokens, and each is
/// a different thing: the provider's measurement of a request, the estimate from the saved
/// history, and the size at which compaction would start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Occupancy {
    pub window: u64,
    pub measured: Option<u64>,
    pub estimate: Option<u64>,
    pub threshold: Option<u64>,
}

/// `part` as a whole percent of `whole`, rounded.
pub fn percent(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return 0;
    }
    u64::try_from((u128::from(part) * 100 + u128::from(whole) / 2) / u128::from(whole))
        .unwrap_or(u64::MAX)
}

/// `part` of `whole` as text: a whole percent, and `<1%` for a part that is there but rounds to none.
pub fn share_text(part: u64, whole: u64) -> String {
    match percent(part, whole) {
        0 if part > 0 => "<1%".to_owned(),
        percent => format!("{percent}%"),
    }
}

fn share(part: u64, window: u64) -> f32 {
    (part as f64 / window.max(1) as f64).clamp(0.0, 1.0) as f32
}

/// The measured context as a bar over the window, the estimate and the compaction threshold as
/// marks on it, each named and counted in the text under it, so that no figure is told by
/// colour alone.
pub fn occupancy_bar(ui: &mut Ui, occupancy: Occupancy) {
    let Occupancy {
        window,
        measured,
        estimate,
        threshold,
    } = occupancy;
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), BAR_HEIGHT), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, palette().BORDER);
    if let Some(measured) = measured {
        let width = rect.width() * share(measured, window);
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, vec2(width, rect.height())),
            3.0,
            SERIES[MEASURED],
        );
    }
    let mark = |at: u64, color: egui::Color32| {
        let x = rect.left() + rect.width() * share(at, window);
        painter.line_segment(
            [pos2(x, rect.top() - 2.0), pos2(x, rect.bottom() + 2.0)],
            Stroke::new(2.0, color),
        );
    };
    if let Some(estimate) = estimate {
        mark(estimate, SERIES[ESTIMATE]);
    }
    if let Some(threshold) = threshold {
        mark(threshold, palette().WARNING);
    }
    response.on_hover_text(legend_lines(occupancy).join("\n"));
    ui.horizontal_wrapped(|ui| {
        if let Some(measured) = measured {
            ui.label(egui::RichText::new("■").color(SERIES[MEASURED]));
            ui.label(muted(format!(
                "Provider-measured {} ({})",
                tokens_text(measured),
                share_text(measured, window)
            )));
        }
        if let Some(estimate) = estimate {
            ui.label(egui::RichText::new("┃").color(SERIES[ESTIMATE]));
            ui.label(muted(format!(
                "Estimate {} ({})",
                tokens_text(estimate),
                share_text(estimate, window)
            )));
        }
        if let Some(threshold) = threshold {
            ui.label(egui::RichText::new("┃").color(palette().WARNING));
            ui.label(muted(format!(
                "Compaction threshold {} ({})",
                tokens_text(threshold),
                share_text(threshold, window)
            )));
        }
    });
}

fn legend_lines(occupancy: Occupancy) -> Vec<String> {
    let window = occupancy.window;
    let mut lines = vec![format!("Window: {}", tokens_text(window))];
    for (name, value) in [
        ("Provider-measured", occupancy.measured),
        ("Estimate", occupancy.estimate),
        ("Compaction threshold", occupancy.threshold),
    ] {
        if let Some(value) = value {
            lines.push(format!(
                "{name}: {} ({})",
                tokens_text(value),
                share_text(value, window)
            ));
        }
    }
    lines
}

/// What a point of the trend is, which decides how it is drawn and told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointKind {
    /// The context the provider reported as occupied.
    ProviderContext,
    /// The input a successful request reported, the cached part included.
    ReportedInput,
    /// A failed attempt that reported a context.
    Failed,
}

impl PointKind {
    const fn color_slot(self) -> usize {
        match self {
            Self::ProviderContext => MEASURED,
            Self::ReportedInput => 2,
            Self::Failed => 7,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::ProviderContext => "Provider context",
            Self::ReportedInput => "Reported input incl. cache",
            Self::Failed => "Failed attempt",
        }
    }
}

/// One request of the trend, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrendPoint {
    pub tokens: u64,
    pub kind: PointKind,
    /// When the request ended, on the ledger's local clock.
    pub time: String,
}

/// What a point says on hover.
pub fn point_label(point: &TrendPoint) -> String {
    format!(
        "{} · {} tokens · {}",
        point.time,
        tokens_text(point.tokens),
        point.kind.name().to_lowercase()
    )
}

/// The trend of the context size of a run's requests: a point per request, in time order, with
/// the window and the compaction threshold as lines when they are known. Hovering near a
/// request names its time, its size and what the size is.
pub fn trend_chart(
    ui: &mut Ui,
    id: &str,
    points: &[TrendPoint],
    window: Option<u64>,
    threshold: Option<u64>,
) {
    ui.horizontal_wrapped(|ui| {
        for kind in [
            PointKind::ProviderContext,
            PointKind::ReportedInput,
            PointKind::Failed,
        ] {
            if points.iter().any(|point| point.kind == kind) {
                ui.label(egui::RichText::new("●").color(SERIES[kind.color_slot()]));
                ui.label(muted(kind.name()));
            }
        }
        if let Some(window) = window {
            ui.label(egui::RichText::new("━").color(palette().TEXT_MUTED));
            ui.label(muted(format!("Window {}", tokens_text(window))));
        }
        if let Some(threshold) = threshold {
            ui.label(egui::RichText::new("━").color(palette().WARNING));
            ui.label(muted(format!(
                "Compaction threshold {}",
                tokens_text(threshold)
            )));
        }
    });
    let last = points.len().saturating_sub(1) as f64;
    let times: Vec<String> = points.iter().map(|point| point.time.clone()).collect();
    let mut plot = Plot::new(id)
        .height(TREND_HEIGHT)
        .allow_zoom(false)
        .allow_drag(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .show_grid([false, true])
        .include_x(0.0)
        .include_x(last)
        // Room at the ends, so that the label of the last request is not cut at the pane's edge.
        .set_margin_fraction(vec2(0.12, 0.05))
        .include_y(0.0)
        .show_x(false)
        .show_y(false)
        .label_formatter(|_| None)
        .x_axis_formatter(move |mark, _| {
            let nearest = mark.value.round();
            if (mark.value - nearest).abs() > 1e-6 || nearest < 0.0 {
                return String::new();
            }
            // The date and the minute of the request's local time (`YYYY-MM-DD HH:MM:SS`).
            times
                .get(nearest as usize)
                .map(|time| time.get(5..16).unwrap_or(time).to_owned())
                .unwrap_or_default()
        })
        .y_axis_formatter(|mark, _| tokens_text(mark.value.max(0.0) as u64));
    if let Some(top) = window.into_iter().chain(threshold).max() {
        plot = plot.include_y(top as f64);
    }
    let shown = plot.show(ui, |plot| {
        if let Some(window) = window {
            plot.hline(
                HLine::new("Window", window as f64)
                    .color(palette().TEXT_MUTED)
                    .width(1.5),
            );
        }
        if let Some(threshold) = threshold {
            plot.hline(
                HLine::new("Compaction threshold", threshold as f64)
                    .color(palette().WARNING)
                    .width(1.5),
            );
        }
        let line: Vec<[f64; 2]> = points
            .iter()
            .enumerate()
            .map(|(index, point)| [index as f64, point.tokens as f64])
            .collect();
        plot.line(
            Line::new("Context", PlotPoints::from(line))
                .color(SERIES[MEASURED].gamma_multiply(0.6))
                .width(1.5),
        );
        for kind in [
            PointKind::ProviderContext,
            PointKind::ReportedInput,
            PointKind::Failed,
        ] {
            let dots: Vec<[f64; 2]> = points
                .iter()
                .enumerate()
                .filter(|(_, point)| point.kind == kind)
                .map(|(index, point)| [index as f64, point.tokens as f64])
                .collect();
            if !dots.is_empty() {
                plot.points(
                    Points::new(kind.name(), PlotPoints::from(dots))
                        .radius(3.0)
                        .color(SERIES[kind.color_slot()]),
                );
            }
        }
    });
    let Some(pointer) = shown.response.hover_pos() else {
        return;
    };
    let transform = &shown.transform;
    let nearest = points
        .iter()
        .enumerate()
        .map(|(index, point)| {
            let at =
                transform.position_from_point(&PlotPoint::new(index as f64, point.tokens as f64));
            (at.distance(pointer), index, at)
        })
        .filter(|(distance, ..)| *distance <= PICK_RADIUS)
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let Some((_, index, at)) = nearest else {
        return;
    };
    let point = &points[index];
    ui.painter_at(*transform.frame()).circle(
        pos2(at.x, at.y),
        5.0,
        SERIES[point.kind.color_slot()],
        Stroke::new(1.5, palette().TEXT),
    );
    paint_hover_label(
        ui,
        transform,
        PlotPoint::new(index as f64, point.tokens as f64),
        point_label(point),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_is_rounded_and_an_empty_window_is_zero() {
        assert_eq!(percent(142_000, 200_000), 71);
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(5, 0), 0);
        assert_eq!(share_text(100, 200_000), "<1%");
        assert_eq!(share_text(0, 200_000), "0%");
        assert_eq!(share_text(142_000, 200_000), "71%");
    }

    #[test]
    fn a_point_names_its_time_size_and_kind() {
        let point = TrendPoint {
            tokens: 142_000,
            kind: PointKind::ReportedInput,
            time: "2026-10-20 10:03:00".into(),
        };
        assert_eq!(
            point_label(&point),
            "2026-10-20 10:03:00 · 142.0K tokens · reported input incl. cache"
        );
    }
}
