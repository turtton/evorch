//! The description of a pull request, drawn passively.
//!
//! The text comes from a third party (the core cleaned it: redacted, bounded, no control
//! characters, see ADR 0043), so it is only ever drawn, never acted on: the viewer drops every
//! image and raw HTML event before drawing, so nothing is requested from the network or the
//! disk; a link is opened only by a click and only when it is an absolute `http(s)` address,
//! anything else is plain text. It uses none of the conversation renderer's file resolution,
//! previews or link menu, and it is never read by an agent.

use egui::Ui;
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

use crate::panes::web_link::{is_web_url, retain_web_only};
use crate::theme::tokens::{SP_1, palette};

/// Draws `markdown` at most `width` wide: lines wrap there, and only what cannot (a wide table or
/// code line) is wider, for the caller's scroll area to reach.
pub(super) fn show(ui: &mut Ui, markdown: &str, width: f32) {
    let commands_before = ui.ctx().output(|output| output.commands.len());
    let color = ui.visuals().override_text_color.unwrap_or(palette().TEXT);
    ui.visuals_mut().widgets.noninteractive.fg_stroke.color = color;
    ui.visuals_mut().widgets.active.fg_stroke.color = color;
    ui.visuals_mut().extreme_bg_color = palette().SURFACE_RAISED;
    // Room for glyph ink extending beyond the logical wrapping width.
    ui.set_width((width - SP_1).max(0.0));
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    CommonMarkViewer::new()
        .link_filter_fn(Some(&is_web_url))
        .show_passive(ui, &mut CommonMarkCache::default(), markdown);
    // Whatever the viewer asked the desktop to open, only web addresses may stay.
    retain_web_only(ui.ctx(), commands_before);
}
