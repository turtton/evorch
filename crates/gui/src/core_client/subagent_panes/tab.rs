//! The Subagents tab as the dock draws it: the list of runs the tab always had, then the
//! band of finished subagents, then the text of the one opened, then the stacked panes of
//! the subagents that work or wait. The tab is one dock tab: nothing here opens, moves or
//! focuses another.
//!
//! The list is the feature's own tab body, drawn once, with the same buttons and paging as
//! ever. While there is something below it that uses height (a pane, or an opened text) the
//! tab splits at a border the person can drag; with nothing but the band's row the list
//! keeps the rest of the tab.
use egui::{
    Frame, Id, Panel, Rect, ScrollArea, Sense, Ui, UiBuilder, WidgetInfo, WidgetType, pos2, vec2,
};
use workbench_protocol::ids::RunId;

use super::band::{self, Band, Candidate};
use super::column::{self, Column, Info, Outcome};
use super::layout::{self, Below, Metrics};
use crate::core_client::conversation::{self, RunBody};
use crate::core_client::shell::Viewer;
use crate::panes::tab_attention::run_phase;
use crate::theme::tokens::{SP_1, SP_2};
use crate::theme::widgets::ghost;

/// What the band offers: the finished subagents, newest first, with how each ended and
/// whether that was read.
fn candidates(viewer: &Viewer<'_, '_>) -> Vec<Candidate> {
    let execution = viewer.pass.execution();
    viewer
        .subagents
        .finished()
        .iter()
        .filter_map(|run| {
            let summary = viewer.io.cache.runs.get(run.as_str())?;
            let (phase, unread) = viewer
                .attention
                .finished(run.as_str())
                .unwrap_or((run_phase(summary), false));
            Some(Candidate {
                run: run.clone(),
                name: execution
                    .and_then(|execution| execution.run_name(run))
                    .unwrap_or(run.as_str())
                    .to_owned(),
                phase,
                unread,
            })
        })
        .collect()
}

pub fn show(viewer: &mut Viewer<'_, '_>, ui: &mut Ui) {
    viewer.subagents.mark_drawn();
    let metrics = Metrics::of(ui);
    let tab = ui.available_rect_before_wrap();
    ui.interact(tab, ui.id().with("subagents-tab"), Sense::hover())
        .widget_info(|| WidgetInfo::labeled(WidgetType::Panel, true, "Subagents tab content"));

    let candidates = candidates(viewer);
    let running = viewer.subagents.running().len();
    let open = viewer.subagents.open().cloned();
    let below = Below {
        band: !candidates.is_empty(),
        open: open.is_some(),
        running: running > 0,
    };
    if !below.band && !below.running {
        list(viewer, ui);
        return;
    }
    let two_rows = layout::two_row_heading(layout::pane_width(ui));
    let pane_min = metrics.pane_min(two_rows, viewer.subagents.modes.foot_lines());
    if below.splits() {
        let range = layout::split_range(tab.height(), below, metrics, pane_min);
        Panel::top(ui.id().with("subagents-list"))
            .resizable(true)
            .frame(Frame::NONE)
            .default_size(range.default)
            .size_range(range.min..=range.max)
            .show(ui, |ui| list(viewer, ui));
    } else {
        let rect = Rect::from_min_size(
            tab.min,
            vec2(tab.width(), (tab.height() - metrics.band_row()).max(0.0)),
        );
        column::fixed(ui, rect, |ui| list(viewer, ui));
    }
    let lower = ui.available_rect_before_wrap();
    column::fixed(ui, lower, |ui| {
        stack(
            viewer,
            ui,
            &candidates,
            open.as_ref(),
            below,
            metrics,
            pane_min,
        );
    });
}

/// The list as the feature draws it. Whatever holds it (the tab, a fixed room or the border's
/// panel), its scroll areas are the same ones, so a change of what is below the list leaves
/// where it was read as it was.
fn list(viewer: &mut Viewer<'_, '_>, ui: &mut Ui) {
    ui.scope_builder(UiBuilder::new().id(Id::new("subagents-list-body")), |ui| {
        viewer.execution_list(ui);
    });
}

/// The rows under the list, placed one under the other from the room left: the band, the
/// opened text, the panes.
fn stack(
    viewer: &mut Viewer<'_, '_>,
    ui: &mut Ui,
    candidates: &[Candidate],
    open: Option<&RunId>,
    below: Below,
    metrics: Metrics,
    pane_min: f32,
) {
    let mut room = ui.max_rect();
    if below.band {
        let row = Rect::from_min_size(room.min, vec2(room.width(), metrics.band_row()));
        let band_rect = row.shrink2(vec2(0.0, SP_1));
        let picked = column::fixed(ui, band_rect, |ui| {
            let unread = viewer
                .attention
                .finished_attention(candidates.iter().map(|c| c.run.as_str()));
            band::row(
                ui,
                &Band {
                    candidates,
                    open,
                    unread,
                },
            )
        });
        if let Some(run) = picked {
            viewer.subagents.toggle(&run);
            ui.ctx().request_repaint();
        }
        room.min.y = row.max.y;
    }
    let needed =
        if below.open { pane_min } else { 0.0 } + if below.running { pane_min } else { 0.0 };
    if let Some(run) = open.filter(|_| room.height() < needed) {
        // Too short for the text and a pane: each keeps its least and the part under the
        // band scrolls, so every one is reached.
        column::fixed(ui, room, |ui| {
            ScrollArea::vertical()
                .id_salt("subagents-lower")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let (rect, _) = ui
                        .allocate_exact_size(vec2(ui.available_width(), pane_min), Sense::hover());
                    // Out of the view, the text keeps its room and is not laid out.
                    if ui.clip_rect().intersects(rect) {
                        column::fixed(ui, rect, |ui| open_text(viewer, ui, run, metrics));
                    }
                    if below.running {
                        panes(viewer, ui, metrics, true);
                    }
                });
        });
        return;
    }
    if let Some(run) = open {
        let height = layout::open_height(room.height(), below.running, pane_min);
        let rect = Rect::from_min_size(room.min, vec2(room.width(), height));
        column::fixed(ui, rect, |ui| open_text(viewer, ui, run, metrics));
        room.min.y = rect.max.y;
    }
    if below.running {
        column::fixed(ui, room, |ui| panes(viewer, ui, metrics, false));
    }
}

/// The text of the finished subagent `run` under the band, with a button to close it.
/// Reading it, with the window focused, marks how the run ended read.
fn open_text(viewer: &mut Viewer<'_, '_>, ui: &mut Ui, run: &RunId, metrics: Metrics) {
    let rect = ui.max_rect().shrink2(vec2(SP_2, SP_1));
    let two_rows = layout::two_row_heading(rect.width());
    let displayed = viewer.attention.displayed_finished(run.as_str());
    let Some(thread) = viewer.selection.thread.clone() else {
        return;
    };
    let summary = viewer.io.cache.runs.get(run.as_str());
    let phase = summary.map(run_phase);
    let execution = viewer.pass.execution();
    let name = execution.and_then(|execution| execution.run_name(run));
    let model = execution.and_then(|execution| execution.run_model(run));
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), metrics.heading(two_rows)));
    let text = Rect::from_min_max(pos2(rect.min.x, head.max.y), rect.max);
    let mut close = false;
    if let Some(phase) = phase {
        let info = Info { name, model, phase };
        column::fixed(ui, head, |ui| {
            column::heading(ui, two_rows, info, run, |ui| {
                close = ui.add(ghost("Close")).clicked();
            });
        });
    }
    let chips = viewer.pass.pull_requests().and_then(|prs| prs.chips());
    let label = format!("Transcript of {}", name.unwrap_or(run.as_str()));
    let visible = ui.is_visible() && ui.clip_rect().intersects(text);
    column::fixed(ui, text, |ui| {
        ui.interact(text, ui.id().with("open-region"), Sense::hover())
            .widget_info(|| WidgetInfo::labeled(WidgetType::Panel, true, &label));
        ui.scope_builder(
            UiBuilder::new()
                .id_salt(("subagent-open", run))
                .max_rect(text),
            |ui| {
                ui.add_enabled_ui(viewer.io.connected, |ui| {
                    conversation::run_body(
                        ui,
                        viewer.conversation,
                        RunBody {
                            cache: viewer.io.cache,
                            thread: &thread,
                            run,
                            name,
                            base: viewer.io.link_base,
                            chips: chips.as_ref(),
                        },
                        None,
                        viewer.effects,
                    );
                });
            },
        );
    });
    let focused = ui.input(|input| input.viewport().focused);
    if visible && viewer.attention.acknowledge(displayed, focused) {
        ui.ctx().request_repaint();
    }
    if close {
        viewer.subagents.close();
    }
}

/// The stacked panes of the subagents that work or wait.
///
/// The browser feature is told first that the tab is on screen with panes, so that it keeps
/// the list of runs that tells which have a page, and takes in a frame already bound. What
/// the panes drew goes to it afterwards, in one piece: it is maintained once in the pass,
/// with the Browser tab's own wants, and no pane draws or chooses by itself.
fn panes(viewer: &mut Viewer<'_, '_>, ui: &mut Ui, metrics: Metrics, flat: bool) {
    let Some(thread) = viewer.selection.thread.clone() else {
        return;
    };
    viewer.pass.band_begin(ui.ctx());
    let mut outcome = Outcome::default();
    {
        let cache = viewer.io.cache;
        let execution = viewer.pass.execution();
        let info = |run: &RunId| Info {
            name: execution.and_then(|execution| execution.run_name(run)),
            model: execution.and_then(|execution| execution.run_model(run)),
            phase: cache
                .runs
                .get(run.as_str())
                .map_or(crate::theme::tokens::ThreadRunPhase::Running, run_phase),
        };
        let chips = viewer.pass.pull_requests().and_then(|prs| prs.chips());
        let column = Column {
            thread: &thread,
            project: viewer.selection.project.as_ref(),
            runs: &viewer.subagents.running,
            cache,
            info: &info,
            base: viewer.io.link_base,
            chips: chips.as_ref(),
            connected: viewer.io.connected,
            observation: viewer.pass.browser_observation(),
            modes: &mut viewer.subagents.modes,
            conversation: viewer.conversation,
            effects: viewer.effects,
            outcome: &mut outcome,
        };
        if flat {
            column::flat(ui, column, metrics);
        } else {
            column::show(ui, column, metrics);
        }
    }
    viewer.pass.band_end(outcome.watching, outcome.chosen);
}
