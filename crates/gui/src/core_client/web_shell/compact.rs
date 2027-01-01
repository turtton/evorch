//! The Web's one column: a top bar over one screen at a time. The screens are the projects, a
//! project's threads, a conversation, the Inbox and the other panes (each drawn by the same
//! `TabViewer::ui` the dock uses), and the page that says management is off. Where the person is
//! comes from the address ([`Route`]), so the back button of the phone or the browser goes up one
//! screen.
use egui::{Align, Layout, Rect, Sense, Ui, UiBuilder, vec2};
use std::borrow::Cow;
use std::collections::BTreeMap;
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::execution::LearningStage;
use workbench_protocol::views::ThreadState;

use super::Route;
use crate::core_client::ReloadNotice;
use crate::core_client::cache::{Cache, Revision};
use crate::core_client::connection::Action;
use crate::core_client::conversation;
use crate::core_client::decisions::{self, Counts};
use crate::core_client::features::execution::learning_stage_label;
use crate::core_client::features::pull_requests::PullRequestIntent;
use crate::core_client::features::workspace::{
    Intent, LaneGroup, NarrowLine, NarrowSection, RunIndex, narrow_row_state,
};
use crate::core_client::features::{FeatureId, Navigation, Selection};
use crate::core_client::shell::{CoreTab, Effect, Viewer};
use crate::core_client::transcript::touch_scroll;
use crate::panes::phase_glyph::{GLYPH_SIZE, Glyph, glyph};
use crate::panes::sidebar_widgets::{
    Attention, RowAttention, RowStatus, learning_glyph, learning_note,
};
use crate::theme::icons;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::{
    RowTone, accessible, empty_state, ghost, icon_text, reason_label, row_fill,
};

/// What a frame of the column was asked to do.
#[derive(Default)]
pub(in crate::core_client) struct Output {
    /// The person went forward to this screen.
    pub go: Option<Route>,
    /// The ‹ button was pressed.
    pub back: bool,
    /// Search threads was chosen from the ⋯ list.
    pub search: bool,
}

pub(in crate::core_client) struct Input<'a> {
    pub route: &'a Route,
    pub selection: &'a Selection,
    pub connected: bool,
    pub status: &'a str,
    /// Why the core refused the last Stop of a conversation, until it is dismissed.
    pub stop_notice: Option<&'a str>,
    pub reload_notice: Option<ReloadNotice>,
    /// The conversation of the address is not one the core has.
    pub missing: bool,
}

pub(in crate::core_client) fn show(
    ui: &mut Ui,
    viewer: &mut Viewer<'_, '_>,
    input: Input<'_>,
    thread_lists: &mut ThreadLists,
) -> Output {
    let mut out = Output::default();
    let counts = decisions::counts(viewer.io.cache);
    top_bar(ui, viewer, &input, counts, &mut out);
    if let Some(notice) = input.reload_notice {
        super::reload_banner(ui, notice);
    }
    if !matches!(input.reload_notice, Some(ReloadNotice::Incompatible { .. })) {
        banner(ui, viewer, &input);
    }
    stop_notice_banner(ui, viewer, &input);
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(SP_2 as i8, 0)))
        .show(ui, |ui| match input.route {
            Route::Projects | Route::Threads(_) => {
                thread_lists.refresh(viewer.io.cache);
                match input.route {
                    Route::Threads(project) => {
                        threads(
                            ui,
                            viewer,
                            project,
                            thread_lists.projects.get(project),
                            &mut thread_lists.menu_thread,
                            &mut out,
                        );
                    }
                    _ => projects(ui, viewer, counts, thread_lists, &mut out),
                }
            }
            Route::Conversation(_) | Route::Pane { .. } | Route::Decisions => {
                if input.missing {
                    if empty_state(
                        ui,
                        "Conversation not found",
                        "It may have been archived or removed.",
                        Some("Back to projects"),
                    ) {
                        out.go = Some(Route::Projects);
                    }
                } else if let Some(mut tab) = input.route.tab() {
                    egui_dock::TabViewer::ui(viewer, ui, &mut tab);
                }
            }
            Route::Admin => {
                if empty_state(
                    ui,
                    "Management is disabled on the Web",
                    "Use the desktop app or the admin CLI.",
                    Some("Back to projects"),
                ) {
                    out.go = Some(Route::Projects);
                }
            }
        });
    out
}

/// The title of the top bar for the screen.
fn title(viewer: &Viewer<'_, '_>, route: &Route) -> String {
    let cache = viewer.io.cache;
    let thread_title = |thread: &ThreadId| {
        cache
            .threads
            .get(thread.as_str())
            .map_or_else(|| "New conversation".to_owned(), |t| t.title.clone())
    };
    match route {
        Route::Projects => "evorch".to_owned(),
        Route::Threads(project) => cache
            .projects
            .get(project.as_str())
            .map_or_else(|| project.to_string(), |p| p.display_name.clone()),
        Route::Conversation(thread) => thread_title(thread),
        Route::Pane {
            thread: Some(thread),
            tab,
        } => format!("{} · {}", viewer.name(*tab), thread_title(thread)),
        Route::Pane { thread: None, tab } => viewer.name(*tab).into_owned(),
        Route::Decisions => "Decisions".to_owned(),
        Route::Admin => "Management".to_owned(),
    }
}

fn top_bar(
    ui: &mut Ui,
    viewer: &mut Viewer<'_, '_>,
    input: &Input<'_>,
    counts: Counts,
    out: &mut Output,
) {
    let p = palette();
    let name = title(viewer, input.route);
    let at_root = *input.route == Route::Projects;
    egui::Panel::top("web-top-bar")
        .exact_size(TOPBAR)
        .frame(
            egui::Frame::new()
                .fill(p.SURFACE)
                .inner_margin(egui::Margin::symmetric(SP_2 as i8, 0)),
        )
        .show(ui, |ui| {
            ui.with_layout(
                Layout::left_to_right(Align::Center).with_cross_justify(false),
                |ui| {
                    ui.spacing_mut().item_spacing.x = SP_1;
                    if !at_root {
                        let back = ui.add_sized(
                            [TOUCH_TARGET, TOUCH_TARGET],
                            ghost(icon_text(icons::CARET_LEFT)),
                        );
                        accessible(&back, "Back");
                        if back.clicked() {
                            out.back = true;
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        more_menu(ui, viewer, input, out);
                        if *input.route != Route::Decisions {
                            let label = if counts.total() > 0 {
                                format!("{} Decisions {}", icons::TRAY, counts.total())
                            } else {
                                format!("{} Decisions", icons::TRAY)
                            };
                            let button = ui.add_sized(
                                [TOUCH_TARGET, TOUCH_TARGET],
                                ghost(label.as_str()).selected(false),
                            );
                            accessible(&button, "Decisions");
                            if button.clicked() {
                                out.go = Some(Route::Decisions);
                            }
                        }
                        connection(ui, input, viewer);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(h3(name.as_str()).color(p.TEXT)).truncate());
                        });
                    });
                },
            );
        });
}

/// The dot that tells whether the core is reachable; pressing it says so in words and offers
/// Reconnect.
fn connection(ui: &mut Ui, input: &Input<'_>, viewer: &mut Viewer<'_, '_>) {
    // The top bar's widgets have ids of their own, so that a popup stays with its button when the
    // bar gains or loses a widget before it (the back button, between screens).
    let (rect, _) = ui.allocate_exact_size(vec2(TOUCH_TARGET, TOUCH_TARGET), Sense::hover());
    let response = ui.interact(rect, ui.scope_id().with("web-connection"), Sense::click());
    let color = if input.connected {
        palette().SUCCESS
    } else {
        palette().WARNING
    };
    ui.painter()
        .circle_filled(rect.center(), DOT_SIZE / 2.0, color);
    accessible(&response, "Connection");
    egui::Popup::menu(&response).show(|ui| {
        ui.label(input.status);
        if ui
            .add_sized(
                [ui.available_width(), TOUCH_TARGET],
                egui::Button::new("Reconnect"),
            )
            .clicked()
        {
            viewer.effects.push(Effect::send(Action::Reconnect));
            ui.close();
        }
    });
}

/// Appears under the top bar while the core cannot be reached, whatever the screen.
fn banner(ui: &mut Ui, viewer: &mut Viewer<'_, '_>, input: &Input<'_>) {
    if input.connected {
        return;
    }
    let p = palette();
    egui::Panel::top("web-banner")
        .frame(
            egui::Frame::new()
                .fill(p.WARNING_SURFACE)
                .inner_margin(egui::Margin::symmetric(SP_3 as i8, SP_2 as i8)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(input.status).color(p.WARNING_FG)).wrap(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let button =
                        ui.add_sized([TOUCH_TARGET, TOUCH_TARGET], egui::Button::new("Reconnect"));
                    if button.clicked() {
                        viewer.effects.push(Effect::send(Action::Reconnect));
                    }
                });
            });
        });
}

/// Says why the last Stop was refused. The one column has no footer, so the reason would otherwise
/// not be seen; it stays until it is dismissed, a command is sent or the connection is lost.
fn stop_notice_banner(ui: &mut Ui, viewer: &mut Viewer<'_, '_>, input: &Input<'_>) {
    let Some(notice) = input.stop_notice else {
        return;
    };
    let p = palette();
    egui::Panel::top("web-stop-notice")
        .frame(
            egui::Frame::new()
                .fill(p.WARNING_SURFACE)
                .inner_margin(egui::Margin::symmetric(SP_3 as i8, SP_2 as i8)),
        )
        .show(ui, |ui| {
            // The button takes its place at the trailing edge first, so that the words wrap in what is left.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let button =
                    ui.add_sized([TOUCH_TARGET, TOUCH_TARGET], egui::Button::new("Dismiss"));
                if button.clicked() {
                    viewer.effects.push(Effect::DismissStopNotice);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(notice).color(p.WARNING_FG)).wrap(),
                    );
                });
            });
        });
}

/// The ⋯ list: the panes of the screen's thread that the Web offers, then those of no thread.
fn more_menu(ui: &mut Ui, viewer: &mut Viewer<'_, '_>, input: &Input<'_>, out: &mut Output) {
    let button = ui
        .push_id("web-more", |ui| {
            ui.add_sized(
                [TOUCH_TARGET, TOUCH_TARGET],
                ghost(icon_text(icons::DOTS_THREE)),
            )
        })
        .inner;
    accessible(&button, "More");
    let thread = input
        .route
        .thread()
        .cloned()
        .or_else(|| input.selection.thread.clone())
        .filter(|thread| viewer.io.cache.threads.contains_key(thread.as_str()));
    egui::Popup::menu(&button).show(|ui| {
        ui.set_min_width(220.0);
        if let Some(thread) = &thread {
            // Stops the run and leaves the draft as it is. Only the thread the screen's route
            // names: the retained selection (the Inbox keeps it) is not on screen.
            let stop = input.route.thread().and_then(|routed| {
                let root = crate::core_client::shell::root_of(viewer.pass, routed);
                conversation::stop_chat(viewer.io.cache, routed, root.as_ref())
            });
            if let Some(stop) = stop {
                let label = conversation::stop_run_label(&stop);
                // Named by what it stops, so a press that began on the item of another run or
                // scope is not a click of this one.
                let item = ui
                    .push_id(conversation::stop_target(&stop), |ui| {
                        ui.add_enabled(
                            !viewer.io.sync_shown,
                            egui::Button::new(icons::with_icon(icons::STOP, label))
                                .min_size(vec2(ui.available_width(), TOUCH_TARGET)),
                        )
                    })
                    .inner;
                accessible(&item, label);
                if item.clicked() {
                    viewer
                        .effects
                        .push(Effect::send(conversation::stop_action(&stop)));
                    ui.close();
                }
            }
            ui.label(muted("This thread"));
            for tab in [
                CoreTab::Plan,
                CoreTab::Feature(FeatureId::Execution),
                CoreTab::ShellJobs,
                CoreTab::WorkingNote,
            ] {
                pane_item(ui, viewer, tab);
            }
            if menu_item(ui, &format!("{} Agent context", icons::STACK)) {
                viewer.effects.push(Effect::OpenContext(
                    crate::core_client::features::diagnostics::ContextTarget::LatestOf(
                        thread.clone(),
                    ),
                ));
                ui.close();
            }
            for feature in [
                FeatureId::Artifacts,
                FeatureId::PullRequests,
                FeatureId::Lanes,
            ] {
                pane_item(ui, viewer, CoreTab::Feature(feature));
            }
            ui.separator();
        }
        if menu_item(ui, &format!("{} Search threads", icons::MAGNIFYING_GLASS)) {
            out.search = true;
            ui.close();
        }
        pane_item(ui, viewer, CoreTab::Notifications);
        pane_item(ui, viewer, CoreTab::Feature(FeatureId::Diagnostics));
        pane_item(ui, viewer, CoreTab::Feature(FeatureId::Memory));
        if menu_item(ui, &format!("{} Appearance", icons::PALETTE)) {
            viewer.effects.push(Effect::ThemeSettings);
            ui.close();
        }
    });
}

fn menu_item(ui: &mut Ui, label: &str) -> bool {
    ui.add_sized(
        [ui.available_width(), TOUCH_TARGET],
        egui::Button::new(label).frame_when_inactive(false),
    )
    .clicked()
}

/// A pane of the list, opened as the dock's menus open it, which is by the effect; the screen
/// then follows the pane the effect brought forward.
fn pane_item(ui: &mut Ui, viewer: &mut Viewer<'_, '_>, tab: CoreTab) {
    let (icon, name) = viewer.label(tab);
    if menu_item(ui, &icons::with_icon(icon, name.as_ref())) {
        viewer.effects.push(Effect::Open(tab));
        ui.close();
    }
}

const LANE_INDENT_LEVELS: usize = 3;

/// How far a lane's row is set in under its lead's, per level; deeper levels share the last.
fn lane_indent(depth: usize) -> f32 {
    SP_4 * depth.min(LANE_INDENT_LEVELS) as f32
}

/// A row a finger can press: [`TOUCH_TARGET`] high, tinted when it asks for the person. `key`
/// names what the row is of (a project, a thread): the row's id, and with it the id of the menu
/// it opens, follow that and not the place the row is drawn in, which changes when the list
/// is reordered.
fn touch_row(
    ui: &mut Ui,
    key: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    tone: Option<RowTone>,
    add: impl FnOnce(&mut Ui),
) -> egui::Response {
    indented_touch_row(ui, 0.0, key, label, tone, add)
}

/// [`touch_row`] set in from the left by `indent`.
fn indented_touch_row(
    ui: &mut Ui,
    indent: f32,
    key: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    tone: Option<RowTone>,
    add: impl FnOnce(&mut Ui),
) -> egui::Response {
    let width = ui.available_width();
    let (mut rect, _) = ui.allocate_exact_size(vec2(width, TOUCH_TARGET), Sense::hover());
    rect.min.x += indent;
    let response = ui.interact(rect, ui.scope_id().with(("web-row", key)), Sense::click());
    accessible(&response, label);
    let fill = match tone {
        Some(tone) => tone.surface,
        None => row_fill(ui, response.id, response.hovered(), false),
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(R_SM), fill);
    if let Some(tone) = tone {
        ui.painter().rect_filled(
            Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
            egui::CornerRadius::same(R_SM),
            tone.stripe,
        );
    }
    let mut content = ui.new_child(
        UiBuilder::new()
            .scope_id(response.id.with("content"))
            .max_rect(rect.shrink2(vec2(SP_3, 0.0)))
            .layout(Layout::right_to_left(Align::Center)),
    );
    add(&mut content);
    response
}

fn projects(
    ui: &mut Ui,
    viewer: &mut Viewer<'_, '_>,
    counts: Counts,
    thread_lists: &ThreadLists,
    out: &mut Output,
) {
    let cache = viewer.io.cache;
    let by_project = decisions::by_project(cache);
    let listed: Vec<_> = match viewer.pass.workspace() {
        Some(workspace) => workspace.model().project_list(cache),
        None => cache.projects.values().collect(),
    };
    // In the order the sidebar lists them, with the category each is in; what is wrong with the
    // saved order is told above the list.
    let notice = viewer
        .pass
        .workspace()
        .and_then(|workspace| workspace.layout_notice());
    let ordered = match viewer.pass.workspace() {
        Some(workspace) => workspace.display_order(&listed),
        None => listed,
    };
    let rows: Vec<_> = ordered
        .into_iter()
        .filter(|project| !viewer.pass.project_hidden(&project.id))
        .map(|project| {
            let category = viewer
                .pass
                .workspace()
                .and_then(|workspace| workspace.category_of(&project.id))
                .map(str::to_owned);
            (project.id.clone(), project.display_name.clone(), category)
        })
        .collect();
    let lines: Vec<_> = rows
        .into_iter()
        .map(|(id, name, category)| {
            let waiting = by_project.get(&id).copied().unwrap_or_default();
            let count = thread_lists
                .projects
                .get(&id)
                .map_or(0, |rows| rows.live.len());
            (id, name, category, waiting, count)
        })
        .collect();
    touch_scroll::list(ui, "web-projects", |ui| {
        ui.spacing_mut().item_spacing.y = SP_1;
        if counts.total() > 0 {
            let text = format!(
                "Needs you · {} · {}",
                plural(counts.questions, "question"),
                plural(counts.approvals, "approval")
            );
            let p = palette();
            let tone = RowAttention::Approval.colors(&p).map(|(_, tone)| tone);
            if touch_row(ui, "needs-you", &text, tone, |ui| {
                ui.label(icon_text(icons::CARET_RIGHT));
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&text).color(p.WARNING_FG)).truncate(),
                    );
                });
            })
            .clicked()
            {
                out.go = Some(Route::Decisions);
            }
            ui.add_space(SP_2);
        }
        if let Some(notice) = &notice {
            reason_label(ui, palette().ERROR_FG, notice);
        }
        ui.label(muted("PROJECTS"));
        if lines.is_empty() {
            empty_state(
                ui,
                "No projects yet",
                "Add a project in the desktop app; it appears here.",
                None,
            );
        }
        for (id, name, category, waiting, count) in lines {
            let label = format!("{name}, {}", plural(count, "thread"));
            let response = touch_row(ui, ("project", &id), &label, None, |ui| {
                ui.label(icon_text(icons::CARET_RIGHT));
                if waiting.approvals > 0 {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {}",
                            icons::SHIELD_WARNING,
                            waiting.approvals
                        ))
                        .color(palette().WARNING_FG),
                    );
                }
                if waiting.questions > 0 {
                    ui.label(
                        egui::RichText::new(format!("{} {}", icons::QUESTION, waiting.questions))
                            .color(palette().QUESTION_FG),
                    );
                }
                ui.label(muted(count.to_string()));
                if let Some(category) = &category {
                    // The project's name has its width first; the category is cut to what
                    // is left.
                    let name_width = ui
                        .painter()
                        .layout_no_wrap(
                            name.clone(),
                            egui::TextStyle::Body.resolve(ui.style()),
                            ui.visuals().text_color(),
                        )
                        .size()
                        .x;
                    let room = ui.available_width() - name_width - ui.spacing().item_spacing.x;
                    if room >= 24.0 {
                        ui.scope(|ui| {
                            ui.set_max_width(room);
                            ui.add(egui::Label::new(muted(category)).truncate());
                        });
                    }
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(name.as_str()).truncate());
                });
            });
            if response.clicked() {
                out.go = Some(Route::Threads(id));
            }
        }
    });
}

fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

/// What stands after the title of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Dot(ThreadRunPhase),
    Learning,
    LearningFailed,
}

/// What a row of the threads list says of its thread: the state the sidebar's row has, in
/// words, or the learning from its root run in the state's place.
struct RowWords {
    mark: Mark,
    text: &'static str,
    /// The words for the row's accessible name, which has no bulb or triangle to go by.
    spoken: Cow<'static, str>,
}

impl RowWords {
    /// `asks` tells that the row, or a lane it does not show, asks for the person: its learning
    /// is not shown then, as in the sidebar.
    fn new(
        status: RowStatus,
        learning: Option<LearningStage>,
        thread: ThreadState,
        asks: bool,
    ) -> Self {
        let state = |phase| Self {
            mark: Mark::Dot(phase),
            text: phase_label(phase),
            spoken: phase_label(phase).into(),
        };
        // The row has one place for words: what the thread asks of the person comes first.
        match thread {
            ThreadState::WaitingForUser => return state(ThreadRunPhase::Question),
            ThreadState::WaitingForApproval => return state(ThreadRunPhase::Approval),
            ThreadState::Idle | ThreadState::Running | ThreadState::Failed => {}
        }
        if let Some(stage) = learning.filter(|_| !asks) {
            let label = learning_stage_label(stage);
            return Self {
                mark: Mark::Learning,
                // "waiting" alone would read as waiting for the person.
                text: match stage {
                    LearningStage::Waiting => "Learning: waiting",
                    _ => label,
                },
                spoken: learning_note(status, label).into(),
            };
        }
        match status {
            RowStatus::DoneLearningFailed if !asks => Self {
                mark: Mark::LearningFailed,
                text: "Learning failed",
                spoken: "Done · Learning failed".into(),
            },
            RowStatus::FailedAutoRestart => Self {
                mark: Mark::Dot(ThreadRunPhase::Error),
                text: "Failed · restarted automatically",
                spoken: "Failed · restarted automatically".into(),
            },
            RowStatus::Running => state(ThreadRunPhase::Running),
            RowStatus::Failed => state(ThreadRunPhase::Error),
            RowStatus::Done | RowStatus::DoneLearningFailed => state(ThreadRunPhase::Done),
            // The sidebar marks nothing on a thread that never ran; nothing of it works.
            RowStatus::Other => state(ThreadRunPhase::Idle),
            RowStatus::Idle | RowStatus::Asking | RowStatus::Stopped => {
                state(status.settled_phase().unwrap_or(ThreadRunPhase::Idle))
            }
        }
    }

    fn color(&self) -> egui::Color32 {
        match self.mark {
            Mark::Dot(phase) => phase_color(phase),
            Mark::Learning | Mark::LearningFailed => palette().TEXT_MUTED,
        }
    }
}

/// The title, cut so that `mark` still has its place before what stands at the row's end.
fn title_with_mark(ui: &mut Ui, title: &str, mark: Mark) {
    let size = match mark {
        Mark::Dot(_) => DOT_SIZE,
        Mark::Learning | Mark::LearningFailed => GLYPH_SIZE,
    };
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        let room = ui.available_width() - size - ui.spacing().item_spacing.x;
        ui.scope(|ui| {
            ui.set_max_width(room.max(0.0));
            ui.add(egui::Label::new(title).truncate());
        });
        match mark {
            Mark::Dot(phase) => crate::theme::widgets::status_dot(ui, phase_color(phase)),
            Mark::Learning => learning_glyph(ui),
            Mark::LearningFailed => glyph(ui, Glyph::Triangle, palette().TEXT_MUTED),
        }
    });
}

/// What a row of the threads list can be asked for.
struct ThreadRow<'a> {
    thread: &'a workbench_protocol::views::ThreadSummary,
    pinned: bool,
    archived: bool,
}

#[derive(Debug, Default)]
struct ProjectRows {
    live: Vec<ThreadId>,
    archived: Vec<ThreadId>,
}

/// Cache only membership and order. Paint visible rows from the current summary and detail.
#[derive(Debug, Default)]
pub(in crate::core_client) struct ThreadLists {
    revision: Option<Revision>,
    projects: BTreeMap<ProjectId, ProjectRows>,
    menu_thread: Option<ThreadId>,
}

impl ThreadLists {
    fn refresh(&mut self, cache: &Cache) {
        let revision = cache.thread_list_revision;
        if self.revision == Some(revision) {
            return;
        }
        self.revision = Some(revision);
        let mut projects: BTreeMap<ProjectId, Vec<_>> = BTreeMap::new();
        for thread in cache.threads.values() {
            projects
                .entry(thread.project.clone())
                .or_default()
                .push(thread);
        }
        self.projects = projects
            .into_iter()
            .map(|(project, mut threads)| {
                threads.sort_unstable_by(|a, b| {
                    b.updated_at
                        .cmp(&a.updated_at)
                        .then_with(|| a.id.as_str().cmp(b.id.as_str()))
                });
                let mut rows = ProjectRows::default();
                for thread in threads {
                    let group = if thread.archived {
                        &mut rows.archived
                    } else {
                        &mut rows.live
                    };
                    group.push(thread.id.clone());
                }
                (project, rows)
            })
            .collect();
    }
}

/// Unlike `show_rows`, the height reserved here is only one section inside the outer scroll
/// area. The new-conversation button and the animated archive header keep their normal layout.
fn visible_rows<T>(ui: &mut Ui, lines: &[T], mut row: impl FnMut(&mut Ui, &T)) {
    let stride = TOUCH_TARGET + ui.spacing().item_spacing.y;
    let top = ui.cursor().top();
    let clip = ui.clip_rect();
    let start = (((clip.top() - top) / stride).floor() as usize)
        .saturating_sub(1)
        .min(lines.len());
    let end = (((clip.bottom() - top) / stride).ceil() as usize)
        .saturating_add(1)
        .clamp(start, lines.len());
    let skip = |ui: &mut Ui, count| {
        if count != 0 {
            let rect = Rect::from_min_size(
                ui.next_widget_position(),
                vec2(
                    ui.available_width(),
                    stride * count as f32 - ui.spacing().item_spacing.y,
                ),
            );
            ui.advance_cursor_after_rect(rect);
        }
    };
    skip(ui, start);
    for line in &lines[start..end] {
        row(ui, line);
    }
    skip(ui, lines.len() - end);
}

/// The live and the archived lines of the list: flat, or with the lanes under their lead when
/// the project has any.
fn sections(
    ctx: &egui::Context,
    viewer: &Viewer<'_, '_>,
    project: &ProjectId,
    rows: &[ThreadId],
    archived: &[ThreadId],
) -> [NarrowSection; 2] {
    let cache = viewer.io.cache;
    let has_lanes = rows
        .iter()
        .chain(archived)
        .any(|id| cache.threads[id.as_str()].lead_thread.is_some());
    if let Some(workspace) = viewer.pass.workspace().filter(|_| has_lanes) {
        return workspace.narrow_threads(ctx, cache, project.as_str());
    }
    [rows, archived].map(|ids| NarrowSection {
        lines: ids
            .iter()
            .map(|id| NarrowLine::Thread {
                id: id.clone(),
                depth: 0,
                hidden: Attention::default(),
            })
            .collect(),
        threads: ids.len(),
    })
}

/// The controls of a lane list, in a row as high as a thread's so that the rows out of sight
/// keep their height.
fn lane_controls_row(
    ui: &mut Ui,
    viewer: &mut Viewer<'_, '_>,
    project: &ProjectId,
    lead: &ThreadId,
    group: &LaneGroup,
) {
    let (mut rect, _) =
        ui.allocate_exact_size(vec2(ui.available_width(), TOUCH_TARGET), Sense::hover());
    rect.min.x += lane_indent(group.depth);
    let mut content = ui.new_child(
        UiBuilder::new()
            .id_salt(("web-lane-controls", lead))
            .max_rect(rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    content.spacing_mut().interact_size = vec2(TOUCH_TARGET, TOUCH_TARGET);
    if let Some(workspace) = viewer.pass.workspace_mut() {
        workspace.narrow_lane_controls(&mut content, project, lead, group);
    }
}

fn threads(
    ui: &mut Ui,
    viewer: &mut Viewer<'_, '_>,
    project: &ProjectId,
    project_rows: Option<&ProjectRows>,
    menu_thread: &mut Option<ThreadId>,
    out: &mut Output,
) {
    let cache = viewer.io.cache;
    let (rows, archived) = project_rows.map_or((&[][..], &[][..]), |rows| {
        (rows.live.as_slice(), rows.archived.as_slice())
    });
    viewer.pass.share_lane_menu();
    let [live, shelved] = sections(ui.ctx(), viewer, project, rows, archived);
    let runs = RunIndex::new(cache);
    let mut navigation = None;
    let mut asks: Vec<(String, Intent)> = Vec::new();
    // Rename was chosen in a row's menu: the sheet is opened after the list is drawn.
    let mut rename: Option<(String, String)> = None;
    // Link PR… was chosen in a row's menu: the thread's pull request screen shows its dialog.
    let mut link: Option<ThreadId> = None;
    let mut open_menu = None;
    let mut menu_widget = None;
    let mut row_menu = |id: &ThreadId, response: &egui::Response| {
        // egui also reports a touch long press as a secondary click.
        if response.secondary_clicked() {
            open_menu = Some(id.clone());
            menu_widget = Some(response.id);
        } else if open_menu.is_none() && menu_thread.as_ref() == Some(id) {
            menu_widget = Some(response.id);
        }
    };
    let link_offered = viewer
        .pass
        .pull_requests()
        .is_some_and(|feature| feature.menu().link_offered());
    touch_scroll::list(ui, ("web-threads", project.as_str()), |ui| {
        ui.spacing_mut().item_spacing.y = SP_1;
        ui.add_space(SP_1);
        let new = ui.add_sized(
            [ui.available_width(), TOUCH_TARGET],
            egui::Button::new(icons::with_icon(icons::PLUS, "New conversation")),
        );
        if new.clicked() {
            navigation = Some(Navigation::NewConversation(project.clone()));
        }
        ui.add_space(SP_1);
        if rows.is_empty() && archived.is_empty() {
            empty_state(
                ui,
                "No conversations",
                "Start one with New conversation.",
                None,
            );
        }
        visible_rows(ui, &live.lines, |ui, line| {
            let (id, depth, hidden) = match line {
                NarrowLine::Thread { id, depth, hidden } => (id, *depth, *hidden),
                NarrowLine::Lanes { lead, group } => {
                    lane_controls_row(ui, viewer, project, lead, group);
                    return;
                }
            };
            let thread = &cache.threads[id.as_str()];
            let p = palette();
            // Lanes not shown keep what they ask on their lead's row, as in the sidebar.
            let attention = Attention {
                question: thread.state == ThreadState::WaitingForUser,
                approval: thread.state == ThreadState::WaitingForApproval,
                ..Attention::default()
            }
            .merge(Attention {
                unread: false,
                ..hidden
            });
            let tone = attention.resolve().colors(&p).map(|(_, tone)| tone);
            // The summary's own state says Running while the root only waits for the next
            // message, and never says Failed: the runs decide, as in the sidebar.
            let state = narrow_row_state(viewer.pass.workspace(), &runs, thread);
            let words = RowWords::new(state.status, state.learning, thread.state, attention.asks());
            let label = format!("{}, {}", thread.title, words.spoken);
            let key = ("thread", &thread.id);
            let response = indented_touch_row(ui, lane_indent(depth), key, &label, tone, |ui| {
                ui.label(icon_text(icons::CARET_RIGHT));
                ui.label(
                    egui::RichText::new(words.text)
                        .size(FONT_SMALL)
                        .color(words.color()),
                );
                if thread.lane {
                    ui.label(muted("Lane"));
                }
                title_with_mark(ui, &thread.title, words.mark);
            });
            if ui.is_rect_visible(response.rect)
                && let Some(root) = state.learning_root()
                && let Some(workspace) = viewer.pass.workspace_mut()
            {
                workspace.want_learning(id, root);
            }
            row_menu(id, &response);
            if response.clicked() {
                out.go = Some(Route::Conversation(thread.id.clone()));
            }
            if let Some(lookup) = viewer
                .pass
                .workspace()
                .and_then(|workspace| workspace.narrow_lane_lookup(ui, thread))
            {
                viewer.pass.lane(lookup);
            }
        });
        if shelved.threads > 0 {
            egui::CollapsingHeader::new(format!("Archived ({})", shelved.threads))
                .id_salt(("web-archived", project.as_str()))
                .show(ui, |ui| {
                    visible_rows(ui, &shelved.lines, |ui, line| {
                        let (id, depth) = match line {
                            NarrowLine::Thread { id, depth, .. } => (id, *depth),
                            NarrowLine::Lanes { lead, group } => {
                                lane_controls_row(ui, viewer, project, lead, group);
                                return;
                            }
                        };
                        let thread = &cache.threads[id.as_str()];
                        let label = format!("{}, archived", thread.title);
                        let mut restore = false;
                        let key = ("archived", &thread.id);
                        let indent = lane_indent(depth);
                        let response = indented_touch_row(ui, indent, key, &label, None, |ui| {
                            restore = ui
                                .add(
                                    egui::Button::new(icons::with_icon(
                                        icons::ARROW_U_UP_LEFT,
                                        "Restore",
                                    ))
                                    .min_size(vec2(TOUCH_TARGET, TOUCH_TARGET - SP_2)),
                                )
                                .clicked();
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(egui::Label::new(muted(thread.title.as_str())).truncate());
                            });
                        });
                        row_menu(id, &response);
                        if let Some(lookup) = viewer
                            .pass
                            .workspace()
                            .and_then(|workspace| workspace.narrow_lane_lookup(ui, thread))
                        {
                            viewer.pass.lane(lookup);
                        }
                        if restore {
                            asks.push((thread.id.to_string(), Intent::Archive(false)));
                        } else if response.clicked() {
                            out.go = Some(Route::Conversation(thread.id.clone()));
                        }
                    });
                });
        }
    });
    let ctx = ui.ctx().clone();
    let opening = open_menu.is_some();
    if opening {
        *menu_thread = open_menu;
    }
    if let Some(target) = menu_thread.as_ref() {
        let thread = cache
            .threads
            .get(target.as_str())
            .filter(|thread| &thread.project == project);
        // A row move keeps the same actions; changing between Pin and Restore does not.
        let archived = thread.is_some_and(|thread| thread.archived);
        let menu_id = ui.make_persistent_id(("web-thread-menu", project, target, archived));
        if let Some(thread) = thread {
            // The menu follows the thread, not the virtual row. Keep its original pointer anchor
            // and the usual egui dismissal rules even when the row is clipped or reordered away.
            let mut popup = egui::Popup::new(
                menu_id,
                ctx.clone(),
                egui::PopupAnchor::PointerFixed,
                ui.layer_id(),
            )
            .kind(egui::PopupKind::Menu)
            .layout(Layout::top_down_justified(Align::Min))
            .style(egui::containers::menu::menu_style)
            .open_memory(opening.then_some(egui::SetOpenCommand::Bool(true)));
            if let Some(widget) = menu_widget {
                popup = popup.anchor_widget(widget);
            }
            popup.show(|ui| {
                thread_menu(
                    ui,
                    &ThreadRow {
                        thread,
                        pinned: thread.pinned,
                        archived: thread.archived,
                    },
                    (&mut asks, &mut rename, &mut link),
                    link_offered,
                );
            });
        } else {
            egui::Popup::close_id(&ctx, menu_id);
        }
        if !egui::Popup::is_id_open(&ctx, menu_id) {
            *menu_thread = None;
        }
    }
    if let Some((thread, title)) = rename {
        super::ask_edit(
            &ctx,
            &format!("rename:{thread}"),
            "Rename conversation",
            &title,
        );
    }
    // What the sheet closed with: Done renames the thread, as the desktop's own field does.
    if let Some((key, super::sheet::Outcome::Done(text))) = super::take_closed(&ctx, "rename:")
        && let Some(thread) = key.strip_prefix("rename:")
    {
        let title = text.trim().to_owned();
        let unchanged = cache
            .threads
            .get(thread)
            .is_some_and(|summary| summary.title == title);
        if !title.is_empty() && !unchanged {
            asks.push((thread.to_owned(), Intent::Rename(title)));
        }
    }
    for (thread, intent) in asks {
        viewer.pass.ask_thread(&ctx, &thread, intent);
    }
    if let Some(thread) = menu_thread.as_ref() {
        viewer.pass.want_thread_detail(thread);
    }
    if let Some(thread) = link {
        viewer
            .pass
            .pull_request(PullRequestIntent::OpenLink(thread.clone()));
        out.go = Some(Route::Pane {
            thread: Some(thread),
            tab: CoreTab::Feature(FeatureId::PullRequests),
        });
    }
    if let Some(navigation) = navigation {
        viewer.pass.navigate(navigation);
        viewer.effects.push(Effect::Open(CoreTab::Conversation));
    }
}

/// Where a row's menu leaves what was chosen: what to ask of the thread, a rename to type, a pull
/// request to link.
type MenuPicks<'a> = (
    &'a mut Vec<(String, Intent)>,
    &'a mut Option<(String, String)>,
    &'a mut Option<ThreadId>,
);

/// The menu a thread's row opens: the desktop's row menu without what needs a text field or a
/// dialog of its own (those are on the desktop).
fn thread_menu(
    ui: &mut Ui,
    row: &ThreadRow<'_>,
    (asks, rename, link): MenuPicks<'_>,
    link_offered: bool,
) {
    let thread = row.thread;
    ui.spacing_mut().button_padding.y = (TOUCH_TARGET - FONT_BODY) / 2.0;
    if ui
        .button(icons::with_icon(icons::PENCIL_SIMPLE, "Rename…"))
        .clicked()
    {
        *rename = Some((thread.id.to_string(), thread.title.clone()));
        ui.close();
    }
    if row.archived {
        if ui
            .button(icons::with_icon(icons::ARROW_U_UP_LEFT, "Restore"))
            .clicked()
        {
            asks.push((thread.id.to_string(), Intent::Archive(false)));
            ui.close();
        }
    } else {
        let pin = if row.pinned { "Unpin" } else { "Pin" };
        if ui.button(icons::with_icon(icons::PUSH_PIN, pin)).clicked() {
            asks.push((thread.id.to_string(), Intent::Pin(!row.pinned)));
            ui.close();
        }
        if ui
            .button(icons::with_icon(icons::ARCHIVE, "Archive"))
            .clicked()
        {
            asks.push((thread.id.to_string(), Intent::Archive(true)));
            ui.close();
        }
    }
    // As on the desktop: while the pull request feature can link, and not for an archived thread.
    if link_offered
        && !row.archived
        && ui
            .button(icons::with_icon(icons::LINK, "Link PR…"))
            .clicked()
    {
        *link = Some(thread.id.clone());
        ui.close();
    }
    if ui
        .button(icons::with_icon(icons::COPY, "Copy thread title"))
        .clicked()
    {
        ui.ctx().copy_text(thread.title.clone());
        ui.close();
    }
    if ui
        .button(icons::with_icon(icons::HASH, "Copy thread ID"))
        .clicked()
    {
        ui.ctx().copy_text(thread.id.to_string());
        ui.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::events::SnapshotItem;

    fn thread(id: &str, project: &str, updated_at: &str) -> SnapshotItem {
        serde_json::from_value(serde_json::json!({
            "type": "thread",
            "payload": {
                "id": id, "project": project, "title": id, "state": "idle",
                "revision": "1", "updated_at": updated_at
            }
        }))
        .unwrap()
    }

    #[test]
    fn thread_order_follows_the_current_cut_and_breaks_timestamp_ties_by_id() {
        let mut cache = Cache::default();
        cache.snapshot(thread("a", "p", "1"));
        cache.snapshot(thread("b", "p", "1"));
        cache.snapshot(thread("c", "p", "2"));
        cache.snapshot(thread("d", "other", "3"));
        let project = ProjectId::new("p").unwrap();
        let ordered = |lists: &ThreadLists| {
            lists.projects[&project]
                .live
                .iter()
                .map(ThreadId::to_string)
                .collect::<Vec<_>>()
        };
        let mut lists = ThreadLists::default();
        lists.refresh(&cache);
        assert_eq!(ordered(&lists), ["c", "a", "b"]);

        let SnapshotItem::Thread(thread) = thread("b", "p", "4") else {
            unreachable!()
        };
        let cursor = |seq| {
            serde_json::from_value(serde_json::json!({"core_epoch": "7", "sequence": seq})).unwrap()
        };
        cache.at(cursor("1"));
        assert!(cache.event(workbench_protocol::events::EventEnvelope {
            subscription_id: workbench_protocol::ids::SubscriptionId::new("sub").unwrap(),
            cursor: cursor("2"),
            caused_by_request_id: None,
            event: workbench_protocol::events::UiEvent::Workspace(
                workbench_protocol::namespaces::WorkspaceEvent::ThreadChanged { thread },
            ),
        }));
        lists.refresh(&cache);
        assert_eq!(ordered(&lists), ["b", "c", "a"]);

        lists.refresh(&Cache::default());
        assert!(lists.projects.is_empty());
    }

    #[test]
    fn skipping_rows_preserves_height_and_positions_without_visiting_offscreen_rows() {
        let ids: Vec<_> = (0..2000)
            .map(|i| ThreadId::new(format!("thread-{i}")).unwrap())
            .collect();
        egui::__run_test_ui(|ui| {
            let width = ui.available_width();
            let size = vec2(width, TOUCH_TARGET);
            let cursor = ui.cursor().top();
            let stride = TOUCH_TARGET + ui.spacing().item_spacing.y;
            let inset = 996.0 * stride + 1.0;
            ui.set_clip_rect(Rect::from_min_size(
                egui::pos2(ui.clip_rect().left(), cursor + inset),
                vec2(width, stride * 4.0),
            ));
            let mut visited = 0;
            visible_rows(ui, &ids, |ui, id| {
                let i: usize = id.as_str()["thread-".len()..].parse().unwrap();
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                assert_eq!(rect.top(), cursor + stride * i as f32);
                assert!((995..=1001).contains(&i));
                visited += 1;
            });
            assert_eq!(visited, 7);
            assert_eq!(ui.cursor().top(), cursor + stride * ids.len() as f32);
        });
    }
}
