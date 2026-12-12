//! The list of a thread's linked pull requests on the Pull requests tab: one row per link
//! (selection, title, state, CI, where the link came from, Unlink) under a `Linked N` heading,
//! with "Link PR…" for another one.
//!
//! The state word of a row is made from the state the core stored for that pull request, apart
//! from the CI mark: a pull request that was not fetched yet and an open one whose checks are
//! unknown both read `unknown` as a glyph, and a person must be able to tell them apart.
use egui::RichText;
use workbench_protocol::ids::ThreadId;
use workbench_protocol::namespaces::pull_requests::{
    PullRequestsCommand, ThreadPullRequest, UnlinkPullRequest,
};
use workbench_protocol::wire::Revision;

use super::{FeatureContext, PullRequestsFeature, VIEW_CHANGED, new_operation, view};
use crate::panes::pull_request_widgets::{
    AUTO_LINK_NOTE, LINK_PR_LABEL, UNLINK_LABEL, auto_mark, glyph_style,
};
use crate::theme::icons;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::{FONT_SMALL, SP_1, palette};
use crate::theme::widgets::ghost;

/// The tallest the list grows before it scrolls.
const LIST_HEIGHT: f32 = 168.0;

/// What was pressed on the list.
enum Pressed {
    Select(Revision),
    Unlink(Revision),
    LinkAnother,
}

impl PullRequestsFeature {
    pub(super) fn draw_links(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        thread: &ThreadId,
        view: &ThreadPullRequest,
        can_write: bool,
    ) {
        let rows = view::tab_rows(view);
        let shown = view::focus_revision(view);
        let total = view.links.len().saturating_add(view.omitted_links as usize);
        let mut pressed = None;
        ui.horizontal(|ui| {
            ui.label(h3(format!("Linked {total}")));
            let link = ui.add_enabled(
                can_write,
                ghost(RichText::new(icons::with_icon(icons::PLUS, LINK_PR_LABEL))),
            );
            link.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Button, can_write, LINK_PR_LABEL)
            });
            if link.clicked() {
                pressed = Some(Pressed::LinkAnother);
            }
        });
        egui::ScrollArea::vertical()
            .id_salt("pull-request-links")
            .max_height(LIST_HEIGHT)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for row in &rows {
                    ui.push_id(row.revision.get(), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = SP_1 * 2.0;
                            let is_shown = shown == Some(row.revision);
                            if ui.selectable_label(is_shown, &row.label).clicked() && !is_shown {
                                pressed = Some(Pressed::Select(row.revision));
                            }
                            if let Some(title) = &row.title {
                                ui.add(egui::Label::new(title).truncate());
                            }
                            ui.label(row.state.as_str());
                            if let Some(note) = row.note {
                                ui.label(RichText::new(note).color(palette().WARNING_FG));
                            }
                            if let Some((glyph, words)) = &row.ci {
                                let (icon, color) = glyph_style(*glyph);
                                ui.label(RichText::new(icons::with_icon(icon, words)).color(color));
                            }
                            if row.auto {
                                ui.label(auto_mark(row.origin).size(FONT_SMALL))
                                    .on_hover_text(AUTO_LINK_NOTE);
                            } else {
                                ui.label(muted(row.origin).size(FONT_SMALL));
                            }
                            if row.unreadable {
                                ui.label(
                                    RichText::new("Some details could not be read")
                                        .size(FONT_SMALL)
                                        .color(palette().WARNING_FG),
                                );
                            }
                            let name = format!("{UNLINK_LABEL} {}", row.label);
                            let unlink =
                                ui.add_enabled(can_write, ghost(RichText::new(icons::LINK_BREAK)));
                            unlink.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Button, can_write, &name)
                            });
                            if unlink.on_hover_text(&name).clicked() {
                                pressed = Some(Pressed::Unlink(row.revision));
                            }
                        });
                    });
                }
            });
        if view.omitted_links > 0 {
            ui.label(muted(format!(
                "{} more linked pull requests are not listed here.",
                view.omitted_links
            )));
        }
        let Some(pressed) = pressed else {
            return;
        };
        match pressed {
            Pressed::Select(revision) => self.select_link(thread, revision),
            Pressed::LinkAnother => {
                if can_write {
                    self.open_link(thread.clone());
                }
            }
            Pressed::Unlink(revision) => {
                let listed = view
                    .links
                    .iter()
                    .any(|summary| summary.link.link_revision == revision);
                if !can_write {
                    return;
                }
                if !listed {
                    self.say(thread, VIEW_CHANGED);
                    return;
                }
                self.send(
                    ctx,
                    PullRequestsCommand::UnlinkPullRequest(UnlinkPullRequest {
                        operation_id: new_operation(),
                        thread: thread.clone(),
                        expected_revision: view.lifecycle_revision,
                        link_revision: Some(revision),
                    }),
                );
            }
        }
    }
}
