//! The stacked panes of the subagents that work or wait, top to bottom, none closed or
//! folded. Each shows its run's transcript, or, as its heading's buttons choose, the page
//! of its browser or its shell jobs with the last two lines of the transcript kept under
//! them. They share the height of the column while each keeps its text lines (see
//! [`super::layout`]); more than fit are scrolled to.
//!
//! The panes are placed before any of them is drawn, and only those that meet the view of
//! the column are drawn at all: one out of view keeps its space and costs nothing else
//! (the history of every one is kept by the caller, so scrolling it in draws from it).
use std::path::Path;

use egui::{
    Align, Label, Layout, Rect, ScrollArea, Sense, Ui, UiBuilder, WidgetInfo, WidgetType, pos2,
    vec2,
};
use workbench_protocol::ids::{ProjectId, RunId, ThreadId};
use workbench_protocol::namespaces::browser::observation::ObservationTarget;

use super::browser_mode::{self, Page};
use super::layout::{self, BOTTOM_LINES, Metrics};
use super::modes::{Modes, PaneMode};
use super::shell_mode::{self, Jobs};
use super::tail;
use crate::core_client::cache::Cache;
use crate::core_client::conversation::{self, ConversationPane, RunBody};
use crate::core_client::features::browser::observation::{Availability, ObservationFeature};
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

/// What the panes drawn in a frame asked of the browser: handed to it once, after them.
#[derive(Debug, Default)]
pub struct Outcome {
    /// The runs whose page a pane drew.
    pub watching: Vec<RunId>,
    /// The run the person chose to watch.
    pub chosen: Option<ObservationTarget>,
}

/// What the column draws its panes from.
pub struct Column<'a, 'b> {
    pub thread: &'a ThreadId,
    pub project: Option<&'a ProjectId>,
    pub runs: &'a [RunId],
    pub cache: &'a Cache,
    pub info: &'a dyn Fn(&RunId) -> Info<'a>,
    pub base: Option<&'a Path>,
    pub chips: Option<&'a PullRequestChips<'a>>,
    pub connected: bool,
    pub observation: Option<&'a ObservationFeature>,
    pub modes: &'b mut Modes,
    pub conversation: &'b mut ConversationPane,
    pub effects: &'b mut Vec<Effect>,
    pub outcome: &'b mut Outcome,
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
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            extra(ui);
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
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

/// Which of a pane's modes can be chosen.
#[derive(Debug, Clone, Copy)]
struct Choices {
    browser: bool,
    shell: bool,
}

/// The heading of a stacked pane: its run and the buttons that choose what the pane
/// shows, at the end of the first row, or on a second one when the pane is narrow.
fn pane_heading(
    ui: &mut Ui,
    two_rows: bool,
    info: Info<'_>,
    run: &RunId,
    mode: PaneMode,
    choices: Choices,
) -> Option<PaneMode> {
    let label = info.name.unwrap_or_else(|| run.as_str());
    let model = info.model.map(model_line);
    let mut picked = None;
    ui.horizontal(|ui| {
        phase_indicator_with_ack(ui, info.phase, false);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !two_rows {
                picked = mode_buttons(ui, label, mode, choices, true);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let hover = match (&model, two_rows) {
                    (Some(model), true) => format!("{label}\n{model}"),
                    _ => label.to_owned(),
                };
                ui.add(Label::new(medium(label)).truncate())
                    .on_hover_text(hover);
                if !two_rows && let Some(model) = &model {
                    ui.add(Label::new(muted(model.as_str())).truncate());
                }
            });
        });
    });
    if two_rows {
        ui.horizontal(|ui| {
            picked = mode_buttons(ui, label, mode, choices, false);
        });
    }
    picked
}

/// [Transcript][Browser][Shell], the one shown marked. In a layout from the right they are
/// added last first. Returns the one pressed.
fn mode_buttons(
    ui: &mut Ui,
    name: &str,
    shown: PaneMode,
    choices: Choices,
    from_right: bool,
) -> Option<PaneMode> {
    let mut picked = None;
    let mut modes = [PaneMode::Transcript, PaneMode::Browser, PaneMode::Shell];
    if from_right {
        modes.reverse();
    }
    for mode in modes {
        let enabled = match mode {
            PaneMode::Transcript => true,
            PaneMode::Browser => choices.browser,
            PaneMode::Shell => choices.shell,
        };
        let selected = mode == shown;
        let response = ui
            .add_enabled_ui(enabled, |ui| ui.selectable_label(selected, mode.label()))
            .inner;
        let label = format!("Show {} of {name}", mode.label());
        response.widget_info(|| {
            WidgetInfo::selected(WidgetType::SelectableLabel, enabled, selected, &label)
        });
        let response = if enabled {
            response
        } else {
            response.on_hover_text(match mode {
                PaneMode::Browser => "This run has no browser page",
                _ => "This run has no shell job",
            })
        };
        if response.clicked() && !selected {
            picked = Some(mode);
        }
    }
    picked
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

/// A named region of `rect`, for a screen reader; what is drawn in it does not leave it.
fn region<R>(ui: &mut Ui, rect: Rect, id: &str, label: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    fixed(ui, rect, |ui| {
        ui.interact(rect, ui.id().with(id), Sense::hover())
            .widget_info(|| WidgetInfo::labeled(WidgetType::Panel, true, label));
        add(ui)
    })
}

/// The last lines of the run's transcript, in the foot of a pane that shows something else.
fn foot(ui: &mut Ui, rect: Rect, name: &str, column: &mut Column<'_, '_>, run: &RunId, gap: f32) {
    region(ui, rect, "foot", &format!("Last lines of {name}"), |ui| {
        ui.spacing_mut().item_spacing.y = gap;
        tail::bottom_lines(
            ui,
            column.conversation.requested_bodies(),
            column.cache,
            column.thread,
            run,
            column.effects,
        );
    });
}

fn pane(ui: &mut Ui, rect: Rect, run: &RunId, column: &mut Column<'_, '_>, metrics: Metrics) {
    let two_rows = layout::two_row_heading(rect.width());
    let info = (column.info)(run);
    let name = info.name.unwrap_or_else(|| run.as_str()).to_owned();
    let availability = column
        .observation
        .map_or(Availability::Unknown, |observation| {
            observation.band_availability(run)
        });
    let has_jobs = !column
        .cache
        .shell_jobs
        .of_run(column.thread, run)
        .is_empty();
    // A mode whose page or jobs are gone gives way to the transcript.
    let mut mode = column.modes.get(run);
    if (mode == PaneMode::Browser && availability == Availability::Unavailable)
        || (mode == PaneMode::Shell && !has_jobs)
    {
        mode = PaneMode::Transcript;
        column.modes.set(run, mode);
    }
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
            let choices = Choices {
                browser: availability == Availability::Available,
                shell: has_jobs,
            };
            let picked = ui
                .scope_builder(UiBuilder::new().max_rect(head), |ui| {
                    pane_heading(ui, two_rows, info, run, mode, choices)
                })
                .inner;
            if let Some(picked) = picked {
                mode = picked;
                column.modes.set(run, mode);
                if mode == PaneMode::Browser
                    && let Some(project) = column.project
                {
                    column.outcome.chosen = Some(ObservationTarget {
                        project: project.clone(),
                        thread: column.thread.clone(),
                        run: run.clone(),
                    });
                    ui.ctx().request_repaint();
                }
            }
            match mode {
                PaneMode::Transcript => {
                    body(ui, text, &format!("Transcript of {name}"), column, run);
                }
                PaneMode::Browser | PaneMode::Shell => {
                    let foot_height = metrics.foot(BOTTOM_LINES).min(text.height() / 2.0);
                    let bottom = Rect::from_min_max(
                        pos2(text.left(), text.bottom() - foot_height),
                        text.max,
                    );
                    let main =
                        Rect::from_min_max(text.min, pos2(text.right(), bottom.top() - SP_1));
                    if mode == PaneMode::Browser {
                        browser(ui, main, &name, column, run, availability);
                    } else {
                        shell(ui, main, &name, column, run);
                    }
                    foot(ui, bottom, &name, column, run, metrics.gap);
                }
            }
        },
    );
}

/// The page of `run`: what its pane shows of the one watch of the browser.
fn browser(
    ui: &mut Ui,
    rect: Rect,
    name: &str,
    column: &mut Column<'_, '_>,
    run: &RunId,
    availability: Availability,
) {
    let Some(observation) = column.observation else {
        region(ui, rect, "page", &format!("Browser page of {name}"), |ui| {
            ui.add(Label::new(muted("The browser is not available")).selectable(false));
        });
        return;
    };
    // A page whose body is out of the column's view is neither drawn nor watched, even when
    // the foot of its pane is in view.
    if !ui.clip_rect().intersects(rect) {
        return;
    }
    column.outcome.watching.push(run.clone());
    let page = Page {
        name,
        availability,
        view: observation.band_view(run),
    };
    let observe = region(ui, rect, "page", &format!("Browser page of {name}"), |ui| {
        browser_mode::draw(ui, &page)
    });
    if observe && let Some(project) = column.project {
        column.outcome.chosen = Some(ObservationTarget {
            project: project.clone(),
            thread: column.thread.clone(),
            run: run.clone(),
        });
        ui.ctx().request_repaint();
    }
}

/// The shell jobs of `run`, as chosen in its pane.
fn shell(ui: &mut Ui, rect: Rect, name: &str, column: &mut Column<'_, '_>, run: &RunId) {
    let all = column.cache.shell_jobs.of_run(column.thread, run);
    let chosen = column.modes.job(run).map(str::to_owned);
    let jobs = Jobs {
        cache: column.cache,
        thread: column.thread,
        run,
        name,
        jobs: &all,
        chosen: chosen.as_deref(),
    };
    let picked = region(ui, rect, "jobs", &format!("Shell jobs of {name}"), |ui| {
        shell_mode::draw(ui, &jobs, column.effects)
    });
    if let Some(uid) = picked {
        column.modes.select_job(run, &uid);
    }
}

/// Draws the panes of `column` in the room `ui` has left, scrolling when they do not fit.
pub fn show(ui: &mut Ui, mut column: Column<'_, '_>, metrics: Metrics) {
    let count = column.runs.len();
    let viewport = ui.available_height();
    let foot = column.modes.foot_lines();
    let pane_min = metrics.pane_min(layout::two_row_heading(layout::pane_width(ui)), foot);
    let height = layout::pane_height(viewport, count, pane_min);
    ScrollArea::vertical()
        .id_salt(("subagent-column", column.thread))
        .auto_shrink([false, false])
        .show(ui, |ui| place(ui, &mut column, height, metrics));
}

/// Draws the panes of `column` one under the other, each as tall as it must be, in a `ui`
/// that scrolls as a whole: the part of them in its view is drawn.
pub fn flat(ui: &mut Ui, mut column: Column<'_, '_>, metrics: Metrics) {
    let foot = column.modes.foot_lines();
    let pane_min = metrics.pane_min(layout::two_row_heading(ui.available_width()), foot);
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
