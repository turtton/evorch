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
    Align, ComboBox, Label, Layout, Rect, ScrollArea, Sense, Ui, UiBuilder, WidgetInfo, WidgetType,
    pos2, vec2,
};
use workbench_protocol::ids::{ProjectId, RunId, ThreadId};
use workbench_protocol::namespaces::browser::observation::ObservationTarget;
use workbench_protocol::views::RunRole;

use super::browser_mode::{self, Page};
use super::layout::{self, BOTTOM_LINES, Metrics};
use super::modes::{Modes, PaneMode};
use super::scope::{AgentsAction, Entry, role_name};
use super::shell_mode::{self, Jobs};
use super::tail;
use crate::core_client::cache::Cache;
use crate::core_client::conversation::{self, ConversationPane, RunBody};
use crate::core_client::features::browser::observation::{
    Availability, LanePage, ObservationFeature,
};
use crate::core_client::features::pull_requests::PullRequestChips;
use crate::core_client::shell::Effect;
use crate::panes::phase_indicator::phase_indicator_with_ack;
use crate::panes::transcript_widgets::model_line;
use crate::theme::icons;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::{SP_1, SP_2, ThreadRunPhase, palette};
use crate::theme::widgets::{accessible, ghost, reason_label};

/// What a pane's heading says of its run.
#[derive(Debug, Clone, Copy)]
pub struct Info<'a> {
    pub name: Option<&'a str>,
    pub model: Option<&'a str>,
    pub phase: ThreadRunPhase,
    pub role: RunRole,
}

/// What the panes drawn in a frame asked of the browser: handed to it once, after them.
#[derive(Debug, Default)]
pub struct Outcome {
    /// The runs whose page a pane drew.
    pub watching: Vec<RunId>,
    /// The run the person chose to watch.
    pub chosen: Option<ObservationTarget>,
    /// The lane thread whose mark the person pressed.
    pub lane: Option<AgentsAction>,
}

/// What the column draws its panes from.
pub struct Column<'a, 'b> {
    /// The thread the tab is on: the one whose scroll position the column keeps.
    pub selected: &'a ThreadId,
    pub project: Option<&'a ProjectId>,
    pub runs: &'a [Entry],
    pub cache: &'a Cache,
    pub info: &'a dyn Fn(&Entry) -> Info<'a>,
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

/// What was pressed on a pane's heading.
#[derive(Debug, Default)]
struct Pressed {
    mode: Option<PaneMode>,
    /// The mark of the lane thread that owns the run.
    lane: bool,
}

/// The heading of a stacked pane, on one row: its title, a button that opens the lane thread
/// when the run belongs to one other than the one the tab is on, its role, and what chooses
/// what the pane shows. Nothing of how the run is doing is in it: that is the list's.
fn pane_heading(
    ui: &mut Ui,
    narrow: bool,
    info: Info<'_>,
    entry: &Entry,
    mode: PaneMode,
    choices: Choices,
) -> Pressed {
    let label = info.name.unwrap_or_else(|| entry.run.as_str());
    let role = role_name(info.role);
    let mut pressed = Pressed::default();
    ui.horizontal(|ui| {
        // The title keeps a share of the row: the role gives way to it, and is cut where the
        // pane is narrow.
        let title_min = (ui.available_width() * 0.35).clamp(48.0, 140.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            pressed.mode = if narrow {
                mode_menu(ui, &entry.run, label, mode, choices)
            } else {
                mode_buttons(ui, label, mode, choices)
            };
            let mark_width = if entry.external() {
                ui.spacing().interact_size.x.min(24.0) + ui.spacing().item_spacing.x
            } else {
                0.0
            };
            let role_width =
                (ui.available_width() - mark_width - title_min - 2.0 * ui.spacing().item_spacing.x)
                    .max(32.0);
            ui.scope(|ui| {
                ui.set_max_width(role_width);
                ui.add(Label::new(muted(role)).truncate())
                    .on_hover_text(format!("Role: {role}"));
            });
            if let Some(lane) = &entry.lane {
                let hint = format!("Open lane: {}", lane.title);
                let mark = ui
                    .add(ghost(muted(icons::STACK)).small())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                accessible(&mark, &hint);
                pressed.lane = mark.on_hover_text(hint).clicked();
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(Label::new(medium(label)).truncate())
                    .on_hover_text(label);
            });
        });
    });
    pressed
}

fn mode_enabled(mode: PaneMode, choices: Choices) -> bool {
    match mode {
        PaneMode::Transcript => true,
        PaneMode::Browser => choices.browser,
        PaneMode::Shell => choices.shell,
    }
}

fn mode_disabled_hint(mode: PaneMode) -> &'static str {
    match mode {
        PaneMode::Browser => "This run has no browser page",
        _ => "This run has no shell job",
    }
}

/// [Transcript][Browser][Shell], the one shown marked, added from the right. Returns the one
/// pressed.
fn mode_buttons(ui: &mut Ui, name: &str, shown: PaneMode, choices: Choices) -> Option<PaneMode> {
    let mut picked = None;
    for mode in [PaneMode::Shell, PaneMode::Browser, PaneMode::Transcript] {
        let enabled = mode_enabled(mode, choices);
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
            response.on_disabled_hover_text(mode_disabled_hint(mode))
        };
        if response.clicked() && !selected {
            picked = Some(mode);
        }
    }
    picked
}

/// The same choice as one menu that names the mode shown, for a pane too narrow for three
/// buttons next to its title.
fn mode_menu(
    ui: &mut Ui,
    run: &RunId,
    name: &str,
    shown: PaneMode,
    choices: Choices,
) -> Option<PaneMode> {
    let mut picked = None;
    let response = ComboBox::from_id_salt(("pane-mode", run))
        .selected_text(shown.label())
        .width(0.0)
        .show_ui(ui, |ui| {
            for mode in [PaneMode::Transcript, PaneMode::Browser, PaneMode::Shell] {
                let enabled = mode_enabled(mode, choices);
                let item = ui
                    .add_enabled_ui(enabled, |ui| {
                        ui.selectable_label(mode == shown, mode.label())
                    })
                    .inner;
                let selected = mode == shown;
                let item_name = format!("Show {} of {name}", mode.label());
                item.widget_info(|| {
                    WidgetInfo::selected(WidgetType::SelectableLabel, enabled, selected, &item_name)
                });
                let item = if enabled {
                    item
                } else {
                    item.on_disabled_hover_text(mode_disabled_hint(mode))
                };
                if item.clicked() && mode != shown {
                    picked = Some(mode);
                    ui.close();
                }
            }
        });
    let label = format!("View of {name}: {}", shown.label());
    let enabled = response.response.enabled();
    response
        .response
        .widget_info(|| WidgetInfo::labeled(WidgetType::ComboBox, enabled, &label));
    picked
}

/// The text of `run` of `thread` in `rect`, which is named for a screen reader and does not
/// leave it.
pub fn body(
    ui: &mut Ui,
    rect: Rect,
    label: &str,
    column: &mut Column<'_, '_>,
    thread: &ThreadId,
    run: &RunId,
    name: Option<&str>,
) {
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
                        thread,
                        run,
                        name,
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
fn foot(ui: &mut Ui, rect: Rect, name: &str, column: &mut Column<'_, '_>, entry: &Entry, gap: f32) {
    region(ui, rect, "foot", &format!("Last lines of {name}"), |ui| {
        ui.spacing_mut().item_spacing.y = gap;
        tail::bottom_lines(
            ui,
            column.conversation.requested_bodies(),
            column.cache,
            &entry.thread,
            &entry.run,
            column.effects,
        );
    });
}

fn pane(ui: &mut Ui, rect: Rect, entry: &Entry, column: &mut Column<'_, '_>, metrics: Metrics) {
    let run = &entry.run;
    let narrow = layout::two_row_heading(rect.width());
    let info = (column.info)(entry);
    let name = info.name.unwrap_or_else(|| run.as_str()).to_owned();
    // The page of a run of a lane thread is read through that thread, once the person chooses
    // it: nothing is known before, and no lane is listed on a period for it.
    let availability = if entry.external() {
        if column.observation.is_some() {
            Availability::Available
        } else {
            Availability::Unknown
        }
    } else {
        column
            .observation
            .map_or(Availability::Unknown, |observation| {
                observation.band_availability(run)
            })
    };
    let has_jobs = !column
        .cache
        .shell_jobs
        .of_run(&entry.thread, run)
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
            let head = Rect::from_min_size(inner.min, vec2(inner.width(), metrics.heading(false)));
            let text = Rect::from_min_max(head.left_bottom(), inner.max);
            let choices = Choices {
                browser: availability == Availability::Available,
                shell: has_jobs,
            };
            let pressed = ui
                .scope_builder(UiBuilder::new().max_rect(head), |ui| {
                    pane_heading(ui, narrow, info, entry, mode, choices)
                })
                .inner;
            if pressed.lane
                && let Some(lane) = &entry.lane
            {
                column.outcome.lane = Some(AgentsAction::OpenLane {
                    project: lane.project.clone(),
                    thread: entry.thread.clone(),
                });
                ui.ctx().request_repaint();
            }
            if let Some(picked) = pressed.mode {
                mode = picked;
                column.modes.set(run, mode);
                if mode == PaneMode::Browser
                    && let Some(project) = column.project
                {
                    column.outcome.chosen = Some(ObservationTarget {
                        project: project.clone(),
                        thread: entry.thread.clone(),
                        run: run.clone(),
                    });
                    ui.ctx().request_repaint();
                }
            }
            match mode {
                PaneMode::Transcript => {
                    body(
                        ui,
                        text,
                        &format!("Transcript of {name}"),
                        column,
                        &entry.thread,
                        run,
                        info.name,
                    );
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
                        browser(ui, main, &name, column, entry, availability);
                    } else {
                        shell(ui, main, &name, column, entry);
                    }
                    foot(ui, bottom, &name, column, entry, metrics.gap);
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
    entry: &Entry,
    availability: Availability,
) {
    let run = &entry.run;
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
    let target = column.project.map(|project| ObservationTarget {
        project: project.clone(),
        thread: entry.thread.clone(),
        run: run.clone(),
    });
    let lane = if entry.external() {
        observation.band_lane_page(run)
    } else {
        LanePage::Unasked
    };
    let region_name = format!("Browser page of {name}");
    match lane {
        LanePage::Checking => {
            region(ui, rect, "page", &region_name, |ui| {
                ui.add(Label::new(muted("Looking for this run's page…")).selectable(false));
            });
            return;
        }
        LanePage::Absent | LanePage::Failed(_) => {
            let (reason, failed) = match lane {
                LanePage::Failed(message) => (message, true),
                _ => ("This run has no browser page open.", false),
            };
            let (retry, back) = region(ui, rect, "page", &region_name, |ui| {
                lane_reason(ui, name, reason, failed)
            });
            if back {
                column.modes.set(run, PaneMode::Transcript);
            } else if retry && let Some(target) = target {
                column.outcome.chosen = Some(target);
                ui.ctx().request_repaint();
            }
            return;
        }
        LanePage::Unasked | LanePage::Present => {}
    }
    let page = Page {
        name,
        availability,
        view: observation.band_view(run),
    };
    let observe = region(ui, rect, "page", &region_name, |ui| {
        browser_mode::draw(ui, &page)
    });
    if observe && let Some(target) = target {
        column.outcome.chosen = Some(target);
        ui.ctx().request_repaint();
    }
}

/// Why a lane run's page is not shown: the core found none, or could not say. The way back
/// to the transcript is always offered, and a failure may be tried again. Returns
/// (try again, back to the transcript).
fn lane_reason(ui: &mut Ui, name: &str, reason: &str, failed: bool) -> (bool, bool) {
    let (mut retry, mut back) = (false, false);
    if failed {
        reason_label(ui, palette().ERROR_FG, reason);
    } else {
        ui.add(Label::new(muted(reason)).selectable(false));
    }
    ui.horizontal(|ui| {
        if failed {
            let response = ui.button("Retry");
            let label = format!("Retry the browser page of {name}");
            response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, label.clone()));
            retry = response.clicked();
        }
        let response = ui.button("Back to Transcript");
        let label = format!("Back to the transcript of {name}");
        response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, label.clone()));
        back = response.clicked();
    });
    (retry, back)
}

/// The shell jobs of `run`, as chosen in its pane.
fn shell(ui: &mut Ui, rect: Rect, name: &str, column: &mut Column<'_, '_>, entry: &Entry) {
    let run = &entry.run;
    let all = column.cache.shell_jobs.of_run(&entry.thread, run);
    let chosen = column.modes.job(run).map(str::to_owned);
    let jobs = Jobs {
        cache: column.cache,
        thread: &entry.thread,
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
    let pane_min = metrics.pane_min(false, foot);
    let height = layout::pane_height(viewport, count, pane_min);
    ScrollArea::vertical()
        .id_salt(("subagent-column", column.selected))
        .auto_shrink([false, false])
        .show(ui, |ui| place(ui, &mut column, height, metrics));
}

/// Draws the panes of `column` one under the other, each as tall as it must be, in a `ui`
/// that scrolls as a whole: the part of them in its view is drawn.
pub fn flat(ui: &mut Ui, mut column: Column<'_, '_>, metrics: Metrics) {
    let foot = column.modes.foot_lines();
    let pane_min = metrics.pane_min(false, foot);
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
