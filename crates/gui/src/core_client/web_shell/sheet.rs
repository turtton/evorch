//! The edit sheet: where a one-column screen edits a text that is not the composer's. It rises
//! from the bottom edge over an opaque backdrop, repeats what the field is for (the backdrop hides
//! the card it came from), and writes the text back only when Done is pressed. Cancel leaves the
//! field as it was.
//!
//! The sheet holds the frame and the way in and out. Its field is an element of the page
//! ([`super::dom`]): a browser tab gives egui's own text edit no keyboard. (Where the page has no
//! elements, as in the tests of the desktop, it is egui's text edit.)
//!
//! An outcome belongs to the field that opened the sheet, and to the instance of that field (the
//! dialog or card that was open then): leaving the screen discards the sheet and whatever it
//! closed with that no field has taken yet.
use egui::{Align2, Id, Modal, Vec2};

use crate::theme::tokens::*;
use crate::theme::widgets::primary_button;

/// The key of the sheet's own field among the page's elements: there is one sheet at a time.
pub const FIELD_KEY: &str = "edit-sheet";

/// What closed the sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Done: the text to write back to the field the sheet was opened for.
    Done(String),
    Cancelled,
}

#[derive(Debug, Default)]
pub struct EditSheet {
    open: Option<Open>,
}

#[derive(Debug)]
struct Open {
    /// Names the field the sheet edits, for the caller to match the outcome with.
    key: String,
    /// The instance of that field (see [`super::field_instance`]).
    instance: u64,
    label: String,
    value: String,
    /// Not drawn yet: its field takes the focus on the first frame.
    fresh: bool,
}

impl EditSheet {
    /// Opens the sheet over `value`, the text of the field `key` (its instance `instance`), which
    /// `label` names.
    pub fn open(
        &mut self,
        key: impl Into<String>,
        instance: u64,
        label: impl Into<String>,
        value: &str,
    ) {
        self.open = Some(Open {
            key: key.into(),
            instance,
            label: label.into(),
            value: value.to_owned(),
            fresh: true,
        });
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Closes the sheet without an outcome: the screen it was opened on is gone.
    pub fn discard(&mut self) {
        self.open = None;
    }

    /// Draws the sheet while it is open. The outcome comes once, with the key and the instance it
    /// was opened for.
    pub fn show(&mut self, ctx: &egui::Context) -> Option<(String, u64, Outcome)> {
        let open = self.open.as_mut()?;
        let id = Id::unique("web-edit-sheet");
        let mut outcome = None;
        let palette = crate::theme::tokens::palette();
        let sheet = Modal::new(id)
            .backdrop_color(palette.OVERLAY)
            .area(Modal::default_area(id).anchor(Align2::CENTER_BOTTOM, Vec2::ZERO))
            .frame(
                egui::Frame::new()
                    .fill(palette.SURFACE_RAISED)
                    .stroke(egui::Stroke::new(STATUS_STROKE, palette.BORDER))
                    .corner_radius(egui::CornerRadius {
                        nw: R_XL,
                        ne: R_XL,
                        sw: 0,
                        se: 0,
                    })
                    .inner_margin(egui::Margin::symmetric(SP_3 as i8, SP_3 as i8)),
            )
            .show(ctx, |ui| {
                ui.set_width(ctx.content_rect().width() - 2.0 * SP_3);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = SP_2;
                    ui.label(crate::theme::text::h3(&open.label));
                    let fresh = std::mem::take(&mut open.fresh);
                    if super::dom::available(ui.ctx()) {
                        let size = egui::vec2(ui.available_width(), super::dom::field_height(3.0));
                        super::dom::Field::new(FIELD_KEY, super::dom::Kind::Multiline, &open.label)
                            .focus(fresh)
                            .show(ui, &mut open.value, size);
                        if super::dom::consume_key(
                            ui.ctx(),
                            egui::Modifiers::NONE,
                            egui::Key::Escape,
                        ) {
                            outcome = Some(false);
                        }
                    } else {
                        let field = ui.add(
                            egui::TextEdit::multiline(&mut open.value)
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                        if fresh {
                            field.request_focus();
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().button_padding.y = (TOUCH_TARGET - FONT_BODY) / 2.0;
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if primary_button(ui, "Done").clicked() {
                                outcome = Some(true);
                            }
                            if ui.button("Cancel").clicked() {
                                outcome = Some(false);
                            }
                        });
                    });
                });
            });
        let finished = match outcome {
            Some(done) => Some(done),
            None => sheet.should_close().then_some(false),
        }?;
        let closed = self.open.take()?;
        Some((
            closed.key,
            closed.instance,
            if finished {
                Outcome::Done(closed.value)
            } else {
                Outcome::Cancelled
            },
        ))
    }
}
