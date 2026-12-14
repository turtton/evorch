//! The Web's one column: a top bar over one screen at a time. The screens are the projects, a
//! project's threads, a conversation, the Inbox and the other panes (each drawn by the same
//! `TabViewer::ui` the dock uses), and the page that says management is off. Where the person is
//! comes from the address ([`Route`]), so the back button of the phone or the browser goes up one
//! screen.
use egui::{Align, Layout, Rect, Sense, Ui, UiBuilder, vec2};
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::views::ThreadState;

use super::Route;
use super::inbox::{self, Counts};
use crate::core_client::cache::Cache;
use crate::core_client::connection::Action;
use crate::core_client::features::pull_requests::PullRequestIntent;
use crate::core_client::features::workspace::Intent;
use crate::core_client::features::{FeatureId, Navigation, Selection};
use crate::core_client::shell::{CoreTab, Effect, Viewer};
use crate::panes::sidebar_widgets::{Attention, RowAttention};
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
    /// The conversation of the address is not one the core has.
    pub missing: bool,
}

pub(in crate::core_client) fn show(
    ui: &mut Ui,
    viewer: &mut Viewer<'_, '_>,
    input: Input<'_>,
) -> Output {
    let mut out = Output::default();
    let counts = inbox::counts(viewer.io.cache);
    top_bar(ui, viewer, &input, counts, &mut out);
    banner(ui, viewer, &input);
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(SP_2 as i8, 0)))
        .show(ui, |ui| match input.route {
            Route::Projects => projects(ui, viewer, counts, &mut out),
            Route::Threads(project) => threads(ui, viewer, project, &mut out),
            Route::Conversation(_) | Route::Pane { .. } | Route::Inbox => {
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
        Route::Inbox => "Inbox".to_owned(),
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
                        if *input.route != Route::Inbox {
                            let label = if counts.total() > 0 {
                                format!("{} Inbox {}", icons::TRAY, counts.total())
                            } else {
                                format!("{} Inbox", icons::TRAY)
                            };
                            let button = ui.add_sized(
                                [TOUCH_TARGET, TOUCH_TARGET],
                                ghost(label.as_str()).selected(false),
                            );
                            accessible(&button, "Inbox");
                            if button.clicked() {
                                out.go = Some(Route::Inbox);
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
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, TOUCH_TARGET), Sense::hover());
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
            .max_rect(rect.shrink2(vec2(SP_3, 0.0)))
            .layout(Layout::right_to_left(Align::Center)),
    );
    add(&mut content);
    response
}

fn projects(ui: &mut Ui, viewer: &mut Viewer<'_, '_>, counts: Counts, out: &mut Output) {
    let cache = viewer.io.cache;
    let by_project = inbox::by_project(cache);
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
    let archived = |thread: &str| {
        viewer
            .pass
            .workspace()
            .is_some_and(|workspace| workspace.model().archived(thread))
    };
    let live = |project: &ProjectId| {
        cache
            .threads
            .values()
            .filter(|thread| &thread.project == project && !archived(thread.id.as_str()))
            .count()
    };
    let lines: Vec<_> = rows
        .into_iter()
        .map(|(id, name, category)| {
            let waiting = by_project.get(&id).copied().unwrap_or_default();
            let count = live(&id);
            (id, name, category, waiting, count)
        })
        .collect();
    egui::ScrollArea::vertical()
        .id_salt("web-projects")
        .auto_shrink([false, false])
        .show(ui, |ui| {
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
                            egui::Label::new(egui::RichText::new(&text).color(p.WARNING_FG))
                                .truncate(),
                        );
                    });
                })
                .clicked()
                {
                    out.go = Some(Route::Inbox);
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
                            egui::RichText::new(format!(
                                "{} {}",
                                icons::QUESTION,
                                waiting.questions
                            ))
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

/// What a row of the threads list says of a thread's state, in the desktop's words and colors.
fn phase(state: ThreadState) -> crate::theme::tokens::ThreadRunPhase {
    use crate::theme::tokens::ThreadRunPhase as Phase;
    match state {
        ThreadState::Idle => Phase::Idle,
        ThreadState::Running => Phase::Running,
        ThreadState::WaitingForUser => Phase::Question,
        ThreadState::WaitingForApproval => Phase::Approval,
        ThreadState::Failed => Phase::Error,
    }
}

/// What a row of the threads list can be asked for.
struct ThreadRow<'a> {
    thread: &'a workbench_protocol::views::ThreadSummary,
    pinned: bool,
    archived: bool,
}

fn threads(ui: &mut Ui, viewer: &mut Viewer<'_, '_>, project: &ProjectId, out: &mut Output) {
    let cache: &Cache = viewer.io.cache;
    let workspace = viewer.pass.workspace();
    let mut rows: Vec<ThreadRow<'_>> = cache
        .threads
        .values()
        .filter(|thread| &thread.project == project)
        .map(|thread| ThreadRow {
            thread,
            pinned: workspace.is_some_and(|w| w.model().pinned(thread.id.as_str())),
            archived: workspace.is_some_and(|w| w.model().archived(thread.id.as_str())),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.thread
            .updated_at
            .cmp(&a.thread.updated_at)
            .then_with(|| a.thread.id.as_str().cmp(b.thread.id.as_str()))
    });
    let (archived, rows): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.archived);
    let mut navigation = None;
    let mut asks: Vec<(String, Intent)> = Vec::new();
    // Rename was chosen in a row's menu: the sheet is opened after the list is drawn.
    let mut rename: Option<(String, String)> = None;
    // Link PR… was chosen in a row's menu: the thread's pull request screen shows its dialog.
    let mut link: Option<ThreadId> = None;
    let link_offered = viewer
        .pass
        .pull_requests()
        .is_some_and(|feature| feature.menu().link_offered());
    egui::ScrollArea::vertical()
        .id_salt(("web-threads", project.as_str()))
        .auto_shrink([false, false])
        .show(ui, |ui| {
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
            for row in &rows {
                let thread = row.thread;
                let state = phase(thread.state);
                let p = palette();
                let attention = Attention {
                    question: thread.state == ThreadState::WaitingForUser,
                    approval: thread.state == ThreadState::WaitingForApproval,
                    ..Attention::default()
                }
                .resolve();
                let tone = attention.colors(&p).map(|(_, tone)| tone);
                let label = format!("{}, {}", thread.title, phase_label(state));
                let response = touch_row(ui, ("thread", &thread.id), &label, tone, |ui| {
                    ui.label(icon_text(icons::CARET_RIGHT));
                    ui.label(
                        egui::RichText::new(phase_label(state))
                            .size(FONT_SMALL)
                            .color(phase_color(state)),
                    );
                    if thread.lane {
                        ui.label(muted("Lane"));
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(thread.title.as_str()).truncate());
                        crate::theme::widgets::status_dot(ui, phase_color(state));
                    });
                });
                // A long press on a finger, a right click elsewhere.
                response.context_menu(|ui| {
                    thread_menu(ui, row, (&mut asks, &mut rename, &mut link), link_offered);
                });
                if response.clicked() {
                    out.go = Some(Route::Conversation(thread.id.clone()));
                }
            }
            if !archived.is_empty() {
                egui::CollapsingHeader::new(format!("Archived ({})", archived.len()))
                    .id_salt(("web-archived", project.as_str()))
                    .show(ui, |ui| {
                        for row in &archived {
                            let thread = row.thread;
                            let label = format!("{}, archived", thread.title);
                            let mut restore = false;
                            let response =
                                touch_row(ui, ("archived", &thread.id), &label, None, |ui| {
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
                                        ui.add(
                                            egui::Label::new(muted(thread.title.as_str()))
                                                .truncate(),
                                        );
                                    });
                                });
                            response.context_menu(|ui| {
                                thread_menu(
                                    ui,
                                    row,
                                    (&mut asks, &mut rename, &mut link),
                                    link_offered,
                                );
                            });
                            if restore {
                                asks.push((thread.id.to_string(), Intent::Archive(false)));
                            } else if response.clicked() {
                                out.go = Some(Route::Conversation(thread.id.clone()));
                            }
                        }
                    });
            }
        });
    let ctx = ui.ctx().clone();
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
