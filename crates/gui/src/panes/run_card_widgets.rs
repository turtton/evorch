//! One agent run as a card of the Subagents column, and the working note of a thread's
//! root.
//!
//! Pure drawing shared by the embedded workbench and the core client: the run
//! arrives as borrowed text ([`RunCardHeader`], [`WorkingNote`]) whatever it
//! was read from, and a press comes back as a `bool` for the owner to act on.
use std::path::Path;

use super::markdown_render::render_markdown_in_workspace;
use super::phase_glyph::{Glyph, glyph};
use crate::theme::icons;
use crate::theme::text::{muted, semibold};
use crate::theme::tokens::{SP_2, palette};
use crate::theme::widgets::{
    copy_id_button, empty_state, ghost, halo_dot, hidden_text, pending_button, soft_frame,
};

/// The first line of a run card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCardHeader<'a> {
    pub run_id: &'a str,
    pub name: &'a str,
    /// `Some` draws the name as a link with this hover; `None` as plain text.
    pub drill_hint: Option<&'a str>,
    pub mark: RunMark<'a>,
    /// `{role} · {status}`.
    pub status: &'a str,
    pub status_tone: StatusTone,
    pub status_hover: Option<String>,
    pub model: &'a str,
    pub model_hover: Option<String>,
}

/// The mark in front of a card's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMark<'a> {
    /// A dot, with a halo while the run is working.
    Dot { color: egui::Color32, active: bool },
    /// A glyph that tells the state by its shape; `hint` is its hover text and accessible name.
    Glyph {
        glyph: Glyph,
        color: egui::Color32,
        hint: &'a str,
    },
}

/// How the status text of a card is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Muted,
    /// The run needs the user: warning colour, bold.
    Attention,
}

/// A card of the column: its own id scope, a soft surface, the full width.
pub fn run_card<R>(ui: &mut egui::Ui, run_id: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.push_id(run_id, |ui| {
        soft_frame(palette().SURFACE)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                add(ui)
            })
            .inner
    })
    .inner
}

/// The dot, the name, the copy button, the role and status, and the model.
/// Returns whether the name was clicked; a plain name never is.
pub fn run_card_header(ui: &mut egui::Ui, header: &RunCardHeader<'_>) -> bool {
    let mut clicked = false;
    ui.horizontal_wrapped(|ui| {
        match &header.mark {
            RunMark::Dot { color, active } => {
                halo_dot(ui, *color, *active);
            }
            RunMark::Glyph {
                glyph: shape,
                color,
                hint,
            } => {
                let response = glyph(ui, *shape, *color);
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, *hint));
                response.on_hover_text(*hint);
            }
        }
        match header.drill_hint {
            Some(hint) => {
                clicked = ui
                    .add(egui::Link::new(semibold(header.name).color(palette().TEXT)))
                    .on_hover_text(hint)
                    .clicked();
            }
            None => {
                ui.label(semibold(header.name).color(palette().TEXT));
            }
        }
        copy_id_button(ui, "Copy run ID", header.run_id);
        let status_text = match header.status_tone {
            StatusTone::Muted => muted(header.status),
            StatusTone::Attention => semibold(header.status).color(palette().WARNING_FG),
        };
        let status = ui.label(status_text);
        if let Some(hover) = &header.status_hover {
            status.on_hover_text(hover);
        }
        let model = ui.label(muted(header.model));
        if let Some(hover) = &header.model_hover {
            model.on_hover_text(hover);
        }
    });
    clicked
}

pub fn open_pane_button(ui: &mut egui::Ui) -> bool {
    let open = ui.add(ghost(muted(icons::with_icon(
        icons::ARROW_SQUARE_OUT,
        "Open pane",
    ))));
    open.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Open pane"));
    open.clicked()
}

/// Stop with a two-click confirmation per run, using egui's frame time. A run
/// that cannot be stopped draws nothing and forgets a pending confirmation. While `waiting`
/// names what the confirmed Stop waits for, the button shows a spinner and cannot be pressed.
///
/// The button is as wide as its confirmation in every state, so that it never changes size.
pub fn stop_run_button(
    ui: &mut egui::Ui,
    run_id: &str,
    stoppable: bool,
    waiting: Option<&str>,
) -> bool {
    let id = ui.make_persistent_id(("stop-run-confirmation", run_id));
    if !stoppable {
        ui.ctx().data_mut(|data| data.remove::<f64>(id));
        return false;
    }
    let confirm = egui::WidgetText::from("Confirm?").into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Button,
    );
    let size = egui::vec2(confirm.size().x + 2.0 * ui.spacing().button_padding.x, 0.0);
    if let Some(progress) = waiting {
        let button = ghost(hidden_text("Stop")).min_size(size);
        pending_button(ui, button, progress);
        return false;
    }
    let now = ui.input(|input| input.time);
    let deadline = ui.ctx().data_mut(|data| {
        let deadline = data.get_temp::<f64>(id);
        if deadline.is_some_and(|deadline| now >= deadline) {
            data.remove::<f64>(id);
            None
        } else {
            deadline
        }
    });
    let text = if deadline.is_some() {
        egui::RichText::new("Confirm?").color(palette().WARNING_FG)
    } else {
        muted("Stop")
    };
    let response = ui
        .add(ghost(text).min_size(size))
        .on_hover_text("Stop this agent run");
    if response.clicked() {
        if deadline.is_some() {
            ui.ctx().data_mut(|data| data.remove::<f64>(id));
            return true;
        }
        ui.ctx().data_mut(|data| data.insert_temp(id, now + 2.0));
        ui.ctx().request_repaint();
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(2));
    } else if let Some(deadline) = deadline {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs_f64(deadline - now));
    }
    false
}

/// A worker's role names its category: `Worker(quick)`.
pub fn role_label(role: &str, category: Option<&str>) -> String {
    match category {
        Some(category) if role.eq_ignore_ascii_case("worker") => format!("Worker({category})"),
        _ => role.to_owned(),
    }
}

/// What the Working note tab has to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkingNote<'a> {
    /// No thread is selected.
    NoThread,
    /// The note of the selected thread was not read yet.
    Reading,
    /// The thread's current root wrote no note.
    Empty,
    /// The latest revision of the note emptied it.
    Cleared { run: &'a str, seq: u64 },
    /// The latest revision of the note; `truncated` says `body` is only its start.
    Note {
        run: &'a str,
        seq: u64,
        body: &'a str,
        truncated: bool,
    },
}

/// The Working note tab: the note drawn as Markdown, open from the start and scrolling
/// inside the tab. A relative link resolves against `workspace`, the working tree of the
/// conversation, and is never handed to the desktop.
pub fn working_note_panel(ui: &mut egui::Ui, note: WorkingNote<'_>, workspace: Option<&Path>) {
    let (run, seq) = match note {
        WorkingNote::NoThread => {
            empty_state(
                ui,
                "No conversation selected",
                "Select a conversation to see its working note.",
                None,
            );
            return;
        }
        WorkingNote::Reading => {
            ui.label(muted("Reading the working note…"));
            return;
        }
        WorkingNote::Empty => {
            empty_state(
                ui,
                "No working note",
                "The agent has not written a note in this conversation.",
                None,
            );
            return;
        }
        WorkingNote::Cleared { run, seq } | WorkingNote::Note { run, seq, .. } => (run, seq),
    };
    egui::Frame::new()
        .inner_margin(egui::Margin::same(SP_2 as i8))
        .show(ui, |ui| {
            ui.label(muted(format!("Revision {seq} · {run}")));
            let WorkingNote::Note {
                body, truncated, ..
            } = note
            else {
                ui.label("Current note cleared");
                return;
            };
            if truncated {
                ui.label(muted("Only the start of this note is shown."));
            }
            egui::ScrollArea::vertical()
                .id_salt(("working-note", run, seq))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    render_markdown_in_workspace(
                        ui,
                        body,
                        &format!("working-note-{run}-{seq}"),
                        workspace,
                    );
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    #[test]
    fn a_worker_names_its_category_and_other_roles_stay_as_they_are() {
        assert_eq!(role_label("worker", Some("quick")), "Worker(quick)");
        assert_eq!(role_label("Worker", Some("wide")), "Worker(wide)");
        assert_eq!(role_label("worker", None), "worker");
        assert_eq!(role_label("reviewer", Some("quick")), "reviewer");
    }

    fn note(note: WorkingNote<'static>, workspace: Option<&'static Path>) -> Harness<'static> {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(400.0, 300.0))
            .build_ui(move |ui| working_note_panel(ui, note, workspace));
        harness.run_steps(3);
        harness
    }

    const MARKDOWN: &str = "# Plan of record\n\n- first step\n- second step with **weight**\n\nSee [the spec](docs/spec.md).";

    // Given: a note of Markdown with a heading, a list, emphasis and a relative link
    // When: the tab is drawn
    // Then: it is drawn as Markdown, not laid out as the source, and says which revision of
    //       which run it is, without a fold to open first
    #[test]
    fn a_working_note_is_drawn_as_markdown_from_the_start() {
        let harness = note(
            WorkingNote::Note {
                run: "run-a",
                seq: 4,
                body: MARKDOWN,
                truncated: false,
            },
            Some(Path::new("/work/evorch")),
        );

        harness.get_by_label("Revision 4 · run-a");
        harness.get_by_label("Plan of record");
        harness.get_by_label("the spec");
        for source in ["# Plan", "- first", "**weight**", "](docs/spec.md)"] {
            assert!(
                harness.query_by_label_contains(source).is_none(),
                "{source} is drawn as the source"
            );
        }
        assert!(
            harness
                .query_by_label("Only the start of this note is shown.")
                .is_none()
        );
    }

    // Given: a cut note, then a note a revision emptied, then no note, nothing read yet and
    //        no thread
    // When: each is drawn
    // Then: each says what it is, and only the first says it is cut
    #[test]
    fn a_working_note_says_when_it_is_cut_cleared_missing_or_not_read() {
        let cut = note(
            WorkingNote::Note {
                run: "run-a",
                seq: 4,
                body: "the start",
                truncated: true,
            },
            None,
        );
        cut.get_by_label("the start");
        cut.get_by_label("Only the start of this note is shown.");

        let cleared = note(
            WorkingNote::Cleared {
                run: "run-a",
                seq: 5,
            },
            None,
        );
        cleared.get_by_label("Revision 5 · run-a");
        cleared.get_by_label("Current note cleared");
        assert!(
            cleared
                .query_by_label("Only the start of this note is shown.")
                .is_none()
        );

        for (state, label) in [
            (WorkingNote::Empty, "No working note"),
            (WorkingNote::Reading, "Reading the working note…"),
            (WorkingNote::NoThread, "No conversation selected"),
        ] {
            let harness = note(state, None);
            harness.get_by_label(label);
            assert!(harness.query_by_label_contains("Revision").is_none());
        }
    }
}
