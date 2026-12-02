//! The stacked panes of the subagents that work or wait: one transcript each, top to
//! bottom, none closed or folded. They share the height of the column while each keeps
//! its text lines (see [`super::layout`]); more than fit are scrolled to.
//!
//! The panes are placed before any of them is drawn, and only those that meet the view of
//! the column are drawn at all: one out of view keeps its space and costs nothing else
//! (the history of every one is kept by the caller, so scrolling it in draws from it).
use std::path::Path;

use egui::{Label, Rect, ScrollArea, Sense, Ui, UiBuilder, WidgetInfo, WidgetType, vec2};
use workbench_protocol::ids::{RunId, ThreadId};

use super::layout::{self, Metrics};
use crate::core_client::cache::Cache;
use crate::core_client::conversation::{self, ConversationPane, RunBody};
use crate::core_client::features::pull_requests::PullRequestChips;
use crate::core_client::shell::Effect;
use crate::panes::phase_indicator::phase_indicator_with_ack;
use crate::panes::transcript_widgets::model_line;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::{SP_1, SP_2, ThreadRunPhase, palette};

/// What a pane's heading says of its run.
#[derive(Debug, Clone, Copy)]
pub struct Info<'a> {
    pub name: Option<&'a str>,
    pub model: Option<&'a str>,
    pub phase: ThreadRunPhase,
}

/// What the column draws its panes from.
pub struct Column<'a, 'b> {
    pub thread: &'a ThreadId,
    pub runs: &'a [RunId],
    pub cache: &'a Cache,
    pub info: &'a dyn Fn(&RunId) -> Info<'a>,
    pub base: Option<&'a Path>,
    pub chips: Option<&'a PullRequestChips<'a>>,
    pub connected: bool,
    pub conversation: &'b mut ConversationPane,
    pub effects: &'b mut Vec<Effect>,
}

/// `rect`, which its contents cannot leave nor leave short.
pub fn fixed<R>(ui: &mut Ui, rect: Rect, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
        ui.set_min_size(rect.size());
        ui.set_clip_rect(ui.clip_rect().intersect(rect));
        add(ui)
    })
    .inner
}

/// A pane's heading: how the run is doing, its name and its model; on two rows when the
/// pane is narrow. `extra` is drawn at the end of the first row.
pub fn heading(
    ui: &mut Ui,
    two_rows: bool,
    info: Info<'_>,
    run: &RunId,
    extra: impl FnOnce(&mut Ui),
) {
    let label = info.name.unwrap_or_else(|| run.as_str());
    let model = info.model.map(model_line);
    ui.horizontal(|ui| {
        phase_indicator_with_ack(ui, info.phase, false);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            extra(ui);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(Label::new(medium(label)).truncate())
                    .on_hover_text(label);
                if !two_rows && let Some(model) = &model {
                    ui.add(Label::new(muted(model.as_str())).truncate());
                }
            });
        });
    });
    if two_rows {
        let second = model.as_deref().unwrap_or_else(|| run.as_str());
        ui.add(Label::new(muted(second)).truncate());
    }
}

/// The text of `run` in `rect`, which is named for a screen reader and does not leave it.
pub fn body(ui: &mut Ui, rect: Rect, label: &str, column: &mut Column<'_, '_>, run: &RunId) {
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .id_salt(("subagent-body", run)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(rect));
            let region = ui.interact(rect, ui.id().with("region"), Sense::hover());
            region.widget_info(|| WidgetInfo::labeled(WidgetType::Panel, true, label));
            ui.add_enabled_ui(column.connected, |ui| {
                conversation::run_body(
                    ui,
                    column.conversation,
                    RunBody {
                        cache: column.cache,
                        thread: column.thread,
                        run,
                        name: (column.info)(run).name,
                        base: column.base,
                        chips: column.chips,
                    },
                    None,
                    column.effects,
                );
            });
        },
    );
}

fn pane(ui: &mut Ui, rect: Rect, run: &RunId, column: &mut Column<'_, '_>, metrics: Metrics) {
    let two_rows = layout::two_row_heading(rect.width());
    let info = (column.info)(run);
    let name = info.name.unwrap_or_else(|| run.as_str()).to_owned();
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(rect)
            .id_salt(("subagent-pane", run)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(rect));
            ui.painter().hline(
                rect.x_range(),
                rect.top(),
                egui::Stroke::new(1.0, palette().BORDER),
            );
            let inner = rect.shrink2(vec2(SP_2, SP_1));
            let head =
                Rect::from_min_size(inner.min, vec2(inner.width(), metrics.heading(two_rows)));
            let text = Rect::from_min_max(head.left_bottom(), inner.max);
            ui.scope_builder(UiBuilder::new().max_rect(head), |ui| {
                heading(ui, two_rows, info, run, |_| {});
            });
            body(ui, text, &format!("Transcript of {name}"), column, run);
        },
    );
}

/// Draws the panes of `column` in the room `ui` has left, scrolling when they do not fit.
pub fn show(ui: &mut Ui, mut column: Column<'_, '_>, metrics: Metrics) {
    let count = column.runs.len();
    let viewport = ui.available_height();
    let pane_min = metrics.pane_min(layout::two_row_heading(layout::pane_width(ui)), 0);
    let height = layout::pane_height(viewport, count, pane_min);
    ScrollArea::vertical()
        .id_salt(("subagent-column", column.thread))
        .auto_shrink([false, false])
        .show(ui, |ui| place(ui, &mut column, height, metrics));
}

/// Draws the panes of `column` one under the other, each as tall as it must be, in a `ui`
/// that scrolls as a whole: the part of them in its view is drawn.
pub fn flat(ui: &mut Ui, mut column: Column<'_, '_>, metrics: Metrics) {
    let pane_min = metrics.pane_min(layout::two_row_heading(ui.available_width()), 0);
    place(ui, &mut column, pane_min, metrics);
}

fn place(ui: &mut Ui, column: &mut Column<'_, '_>, height: f32, metrics: Metrics) {
    let count = column.runs.len();
    let (content, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), height * count as f32),
        Sense::hover(),
    );
    let clip = ui.clip_rect();
    let panes = layout::visible_panes(
        height,
        count,
        clip.top() - content.top(),
        clip.bottom() - content.top(),
    );
    let runs = column.runs;
    for index in panes {
        let top = content.top() + height * index as f32;
        let rect = Rect::from_min_size(
            egui::pos2(content.left(), top),
            vec2(content.width(), height),
        );
        pane(ui, rect, &runs[index], column, metrics);
    }
}
