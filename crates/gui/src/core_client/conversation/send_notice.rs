//! The notice above the composer about a message the core took in whose row is not shown yet.
use egui::Ui;
use workbench_protocol::ids::ThreadId;

use super::ConversationIo;
use crate::core_client::web_shell::outbox::{self, Place, State};
use crate::theme::tokens::*;

/// Docks the notice above what is already docked at the bottom, only while there is something to
/// say. `keep_question_row` leaves a compact lane the row of its questions, as the panels beside
/// it do.
pub(super) fn send_notice(
    ui: &mut Ui,
    io: &ConversationIo<'_>,
    thread: &ThreadId,
    places: &[(u64, Place)],
    (id, frame): (egui::Id, egui::Frame),
    keep_question_row: bool,
) {
    // Every entry is asked, also after a late one: asking schedules the frame of its deadline.
    let mut late = false;
    for entry in io.web_outbox.of_thread(thread).filter(|entry| {
        entry.state == State::Accepted && outbox::place_in(places, entry) == Place::Bubble
    }) {
        late |= outbox::overdue(ui, entry, io.frame_at);
    }
    if !late {
        return;
    }
    let panel = egui::Panel::bottom(id)
        .resizable(false)
        .show_separator_line(false)
        .frame(frame);
    let panel = if keep_question_row {
        panel.max_size((ui.available_height() - TOUCH_TARGET).max(0.0))
    } else {
        panel
    };
    panel.show(ui, |ui| {
        // A bare label keeps its height past the panel's limit and pushes the question row into
        // the composer on a very short screen; a scroll area gives way.
        egui::ScrollArea::vertical()
            .min_scrolled_height(0.0)
            .show(ui, |ui| {
                outbox::undimmed(ui, "send-notice", |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(outbox::NOT_SHOWN_YET)
                                .size(FONT_SMALL)
                                .color(palette().TEXT_MUTED),
                        )
                        .wrap(),
                    );
                });
            });
    });
}
