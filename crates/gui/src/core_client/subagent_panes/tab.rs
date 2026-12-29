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
    Frame, Id, Panel, Rect, Role, ScrollArea, Sense, Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use workbench_protocol::ids::RunId;

use super::band::{self, Band, Candidate, EvalCandidate, EvalSection, Pick};
use super::column::{self, Column, Info, Outcome};
use super::layout::{self, Below, Metrics};
use super::scope::Scope;
use crate::core_client::conversation::{self, RunBody};
use crate::core_client::features::FeatureId;
use crate::core_client::features::diagnostics::read::{Phase, phase_label};
use crate::core_client::features::evaluation::related::{EvalKey, Related};
use crate::core_client::features::evaluation::{MemberTab, MemberView, member_view};
use crate::core_client::shell::{CoreTab, Effect, Viewer};
use crate::core_client::web_shell;
use crate::panes::tab_attention::run_phase;
use crate::theme::text::{medium, muted};
use crate::theme::tokens::{SP_1, SP_2};
use crate::theme::widgets::ghost;

/// What the band offers: the finished subagents, newest first, with how each ended and
/// whether that was read. A run is named as the core named it, and by its id until then.
fn candidates(viewer: &Viewer<'_, '_>) -> Vec<Candidate> {
    let execution = viewer.pass.execution();
    viewer
        .subagents
        .finished()
        .iter()
        .filter_map(|entry| {
            let run = &entry.run;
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

/// What the band offers of the evaluations: the members of the selected thread that were
/// found, and what the reading of them confirmed. None while the evaluations cannot be read.
struct Evals {
    candidates: Vec<EvalCandidate>,
    summary: String,
    note: String,
    failed: bool,
}

fn evals(viewer: &Viewer<'_, '_>) -> Option<Evals> {
    // The evaluations are of the thread itself: the lanes' subagents have none to show here.
    let view = viewer.subagents.list_view();
    if view.lanes && !view.local {
        return None;
    }
    let related = viewer.pass.related_evaluations()?;
    let thread = viewer.selection.thread.as_ref()?;
    if related.subject() != Some(thread) {
        return None;
    }
    Some(Evals {
        candidates: related
            .found()
            .iter()
            .map(|found| EvalCandidate::new(found.key.clone(), found.member.phase))
            .collect(),
        summary: related.summary(),
        note: related.note(),
        failed: related.failed(),
    })
}

pub fn show(viewer: &mut Viewer<'_, '_>, ui: &mut Ui) {
    // The first frame the tab is drawn, the lanes it lists are not asked for yet: the next
    // frame does.
    if !viewer.subagents.was_drawn() {
        ui.ctx().request_repaint();
    }
    viewer.subagents.mark_drawn();
    if let Some(thread) = viewer.selection.thread.clone() {
        viewer.pass.related_observe(&thread, ui.ctx());
    }
    let metrics = Metrics::of(ui);
    let tab = ui.available_rect_before_wrap();
    ui.interact(tab, ui.scope_id().with("subagents-tab"), Sense::hover())
        .widget_info(|| WidgetInfo::labeled(Role::Pane, true, "Subagents tab content"));

    let candidates = candidates(viewer);
    let evals = evals(viewer);
    let running = viewer.subagents.running().len();
    let below = Below {
        // The band is also there with no candidate at all while the evaluations can be read:
        // what the reading confirmed is in it.
        band: !candidates.is_empty() || evals.is_some(),
        open: viewer.subagents.is_open(),
        running: running > 0,
    };
    if !below.band && !below.running {
        list(viewer, ui);
        return;
    }
    let two_rows = layout::two_row_heading(layout::pane_width(ui));
    // A pane's heading is one row; only the open text's, which names the run as before, is
    // on two rows when narrow.
    let pane_min = metrics.pane_min(two_rows && below.open, viewer.subagents.modes.foot_lines());
    if below.splits() {
        let head = if viewer.subagents.filter_offered() {
            // The filter's row (a selectable label with its padding, and the gap under it),
            // and room for the first card's buttons not to sit on the border.
            metrics.row
                + 2.0 * ui.spacing().button_padding.y
                + ui.spacing().item_spacing.y
                + 3.0 * SP_1
        } else {
            0.0
        };
        let range = layout::split_range(tab.height(), below, metrics, pane_min, head);
        Panel::top(ui.scope_id().with("subagents-list"))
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
            evals.as_ref(),
            below,
            metrics,
            pane_min,
        );
    });
}

/// The list as the feature draws it, under the filter that chooses what the tab shows.
/// Whatever holds it (the tab, a fixed room or the border's panel), its scroll areas are the
/// same ones, so a change of what is below the list leaves where it was read as it was.
fn list(viewer: &mut Viewer<'_, '_>, ui: &mut Ui) {
    filter(viewer, ui);
    ui.scope_builder(
        UiBuilder::new().scope_id(Id::unique("subagents-list-body")),
        |ui| {
            viewer.execution_list(ui);
        },
    );
}

/// All, This thread, Lanes: one choice for the list, the Finished band and the panes. A lane
/// thread has no lanes of its own to choose from, so it offers none.
fn filter(viewer: &mut Viewer<'_, '_>, ui: &mut Ui) {
    if !viewer.subagents.filter_offered() {
        return;
    }
    let current = viewer.subagents.scope();
    let mut picked = None;
    ui.horizontal(|ui| {
        for scope in Scope::CHOICES {
            let selected = scope == current;
            let response = ui.selectable_label(selected, scope.label());
            let name = format!("Agents scope: {}", scope.label());
            response.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, &name));
            if response.clicked() && !selected {
                picked = Some(scope);
            }
        }
    });
    let Some(scope) = picked else {
        return;
    };
    viewer.subagents.set_scope(scope);
    // The lanes' subagents have no evaluations, so the one open is closed with the band's.
    if scope == Scope::Lanes && viewer.subagents.open_eval().is_some() {
        viewer.subagents.close_eval();
        viewer.pass.related_select(None);
    }
    ui.ctx().request_repaint();
}

/// The rows under the list, placed one under the other from the room left: the band, the
/// opened text, the panes.
fn stack(
    viewer: &mut Viewer<'_, '_>,
    ui: &mut Ui,
    candidates: &[Candidate],
    evals: Option<&Evals>,
    below: Below,
    metrics: Metrics,
    pane_min: f32,
) {
    let opened = viewer
        .subagents
        .open()
        .cloned()
        .map(Opened::Run)
        .or_else(|| viewer.subagents.open_eval().cloned().map(Opened::Eval));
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
                    open: match &opened {
                        Some(Opened::Run(run)) => Some(run),
                        _ => None,
                    },
                    unread,
                    evals: evals.map(|evals| EvalSection {
                        candidates: &evals.candidates,
                        open: match &opened {
                            Some(Opened::Eval(key)) => Some(key),
                            _ => None,
                        },
                        summary: &evals.summary,
                        note: &evals.note,
                        failed: evals.failed,
                    }),
                },
            )
        });
        if let Some(pick) = picked {
            apply(viewer, pick);
            ui.ctx().request_repaint();
        }
        room.min.y = row.max.y;
    }
    let needed =
        if below.open { pane_min } else { 0.0 } + if below.running { pane_min } else { 0.0 };
    if let Some(opened) = opened.as_ref().filter(|_| room.height() < needed) {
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
                        column::fixed(ui, rect, |ui| open_content(viewer, ui, opened, metrics));
                    }
                    if below.running {
                        panes(viewer, ui, metrics, true);
                    }
                });
        });
        return;
    }
    if let Some(opened) = &opened {
        let height = layout::open_height(room.height(), below.running, pane_min);
        let rect = Rect::from_min_size(room.min, vec2(room.width(), height));
        column::fixed(ui, rect, |ui| open_content(viewer, ui, opened, metrics));
        room.min.y = rect.max.y;
    }
    if below.running {
        column::fixed(ui, room, |ui| panes(viewer, ui, metrics, false));
    }
}

/// What the band has open under it.
enum Opened {
    Run(RunId),
    Eval(EvalKey),
}

/// What the person picked in the band. An evaluation's report is read when it is opened, and
/// the one of an evaluation that is closed or left is forgotten.
fn apply(viewer: &mut Viewer<'_, '_>, pick: Pick) {
    match pick {
        Pick::Run(run) => {
            let left_eval = viewer.subagents.open_eval().is_some();
            viewer.subagents.toggle(&run);
            if left_eval && viewer.subagents.open_eval().is_none() {
                viewer.pass.related_select(None);
            }
        }
        Pick::Eval(key) => {
            let open = viewer.subagents.toggle_eval(&key);
            viewer.pass.related_select(open.then_some(key));
        }
        Pick::Retry => viewer.pass.related_refresh(),
    }
}

fn open_content(viewer: &mut Viewer<'_, '_>, ui: &mut Ui, opened: &Opened, metrics: Metrics) {
    match opened {
        Opened::Run(run) => open_text(viewer, ui, run, metrics),
        Opened::Eval(key) => open_eval(viewer, ui, key, metrics),
    }
}

/// The page of the evaluation member `key` under the band, with a button to close it: its
/// progress and report as the Evaluations tab shows them, what the reading of the thread's
/// evaluations did and did not confirm, and two links that open the member in the Evaluations
/// tab, on its Report or on its Trials (neither is offered where the Web does not have that
/// tab).
fn open_eval(viewer: &mut Viewer<'_, '_>, ui: &mut Ui, key: &EvalKey, metrics: Metrics) {
    let rect = ui.max_rect().shrink2(vec2(SP_2, SP_1));
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), metrics.heading(false)));
    let text = Rect::from_min_max(pos2(rect.min.x, head.max.y), rect.max);
    let linked = evaluations_offered(ui);
    let mut close = false;
    let mut link = None;
    column::fixed(ui, head, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = ui.add(ghost("Close")).clicked();
                if linked && ui.add(ghost("Open in Evaluations \u{2197}")).clicked() {
                    link = Some(MemberTab::Report);
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let label = format!(
                        "Evaluation {} · {}",
                        key.group.as_str(),
                        key.member.as_str()
                    );
                    ui.add(egui::Label::new(medium(&label)).truncate())
                        .on_hover_text(label);
                });
            });
        });
    });
    let label = format!(
        "Page of evaluation {} · {}",
        key.group.as_str(),
        key.member.as_str()
    );
    column::fixed(ui, text, |ui| {
        ui.interact(text, ui.scope_id().with("eval-region"), Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Pane, true, &label));
        ui.scope_builder(
            UiBuilder::new()
                .id_salt(("subagent-eval", key.group.as_str(), key.member.as_str()))
                .max_rect(text),
            |ui| {
                ScrollArea::vertical()
                    .id_salt("subagent-eval-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(related) = viewer.pass.related_evaluations() {
                            link = eval_page(ui, related, key, linked).or(link);
                        }
                    });
            },
        );
    });
    if let Some(tab) = link
        && let Some(evaluation) = viewer.pass.evaluation_mut()
    {
        evaluation.open_member(key.group.clone(), key.member.clone(), tab);
        viewer
            .effects
            .push(Effect::Open(CoreTab::Feature(FeatureId::Evaluation)));
    }
    if close {
        viewer.subagents.close();
        viewer.pass.related_select(None);
    }
}

/// Whether the Evaluations tab can be opened from here: always on the desktop, and on the Web
/// only if the Web offers it.
fn evaluations_offered(ui: &Ui) -> bool {
    !web_shell::is_web(ui.ctx()) || web_shell::allow::feature_allowed(FeatureId::Evaluation)
}

/// The member's page; returns the tab of the Evaluations tab that a link in it asked for.
fn eval_page(ui: &mut Ui, related: &Related, key: &EvalKey, linked: bool) -> Option<MemberTab> {
    let own = related.selected() == Some(key);
    let shown = related.member(key);
    let link = member_view(
        ui,
        &MemberView {
            group: &key.group,
            member: &key.member,
            shown,
            report: related.report().filter(|_| own),
            id_prefix: "subagent-band-evaluation-report",
            trials_link: linked,
        },
    );
    // A report read again stays, and no "Loading…" flashes under it.
    if own && !(related.report().is_some() && related.report_phase() == &Phase::Waiting) {
        phase_label(ui, related.report_phase());
    }
    if shown.is_none() && !related.reading() {
        ui.label(muted(
            "Not among the members the latest reading confirmed for this thread.",
        ));
    }
    ui.separator();
    ui.label(muted(related.note()));
    link
}

/// The text of the finished subagent `run` under the band, with a button to close it.
/// Reading it, with the window focused, marks how the run ended read.
fn open_text(viewer: &mut Viewer<'_, '_>, ui: &mut Ui, run: &RunId, metrics: Metrics) {
    let rect = ui.max_rect().shrink2(vec2(SP_2, SP_1));
    let two_rows = layout::two_row_heading(rect.width());
    let displayed = viewer.attention.displayed_finished(run.as_str());
    let Some(thread) = viewer.subagents.owner(run).cloned() else {
        return;
    };
    let summary = viewer.io.cache.runs.get(run.as_str());
    let phase = summary.map(run_phase);
    let role = summary.map(|summary| summary.role);
    let execution = viewer.pass.execution();
    let name = execution.and_then(|execution| execution.run_name(run));
    let model = execution.and_then(|execution| execution.run_model(run));
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), metrics.heading(two_rows)));
    let text = Rect::from_min_max(pos2(rect.min.x, head.max.y), rect.max);
    let mut close = false;
    if let (Some(phase), Some(role)) = (phase, role) {
        let info = Info {
            name,
            model,
            phase,
            role,
        };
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
        ui.interact(text, ui.scope_id().with("open-region"), Sense::hover())
            .widget_info(|| WidgetInfo::labeled(Role::Pane, true, &label));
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
    let Some(selected) = viewer.selection.thread.clone() else {
        return;
    };
    viewer.pass.band_begin(ui.ctx());
    let mut outcome = Outcome::default();
    {
        let cache = viewer.io.cache;
        let execution = viewer.pass.execution();
        let info = |entry: &super::scope::Entry| {
            let run = &entry.run;
            let summary = cache.runs.get(run.as_str());
            Info {
                name: execution.and_then(|execution| execution.run_name(run)),
                model: None,
                phase: summary.map_or(crate::theme::tokens::ThreadRunPhase::Running, run_phase),
                role: summary.map_or(workbench_protocol::views::RunRole::Other, |s| s.role),
            }
        };
        let chips = viewer.pass.pull_requests().and_then(|prs| prs.chips());
        let column = Column {
            selected: &selected,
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
    if let Some(action) = outcome.lane {
        viewer.apply_agents_action(action);
    }
}
