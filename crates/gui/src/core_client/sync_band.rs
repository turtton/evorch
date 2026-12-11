//! What the window shows while the cut on screen is being replaced for long enough to be
//! noticed: the last state dimmed, a blue band across its top with a spinner and one word.
//! Neither takes input: the person keeps navigating, scrolling, copying and typing; only
//! what changes state waits (see `Shared::syncing`).
use crate::theme::{
    text::muted,
    tokens::{FONT_SMALL, SP_1, SP_2, palette},
    widgets::spinner_with,
};

/// How much of the dimmed state shows through.
const DIM_ALPHA: u8 = 70;
const SPINNER_SIZE: f32 = 14.0;

/// Draws the dimming over `rect` and the band along its top edge.
pub(super) fn show(ctx: &egui::Context, rect: egui::Rect) {
    // A painter is not an area: nothing under it stops receiving the pointer.
    let dim = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("core-sync-dim"));
    ctx.layer_painter(dim)
        .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(DIM_ALPHA));
    egui::Area::new(egui::Id::unique("core-sync-band"))
        .order(egui::Order::Foreground)
        .fixed_pos(rect.min)
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(palette().INFO)
                .inner_margin(egui::vec2(SP_2, SP_1))
                .show(ui, |ui| {
                    ui.set_width(rect.width() - 2.0 * SP_2);
                    ui.horizontal(|ui| {
                        spinner_with(ui, SPINNER_SIZE, Some(palette().ACCENT_FG));
                        ui.label(
                            muted(super::SYNCING)
                                .size(FONT_SMALL)
                                .color(palette().ACCENT_FG),
                        );
                    });
                });
        });
}
