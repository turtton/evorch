//! The browser feature of a build with no local preview renderer (the wasm32 build, which has no
//! helper process to start): only what the Subagents tab reads of the agents' pages, which the
//! core's observation data feeds. The Browser pane and its local preview are not in this build.
// What the preview shares with the observation but this build does not reach.
#[allow(dead_code)]
mod clock;
#[allow(dead_code)]
mod frame;
// The observation's empty state; the modes themselves are the desktop pane's.
#[allow(dead_code)]
mod mode;
pub mod observation;

/// No page is drawn in this build, so none holds the keyboard.
pub(in crate::core_client) fn page_has_focus(_ctx: &egui::Context) -> bool {
    false
}

/// No page runs in this build, so no card offers one; the size is only what the card would ask for.
pub(in crate::core_client) fn page_size_for(
    _ctx: &egui::Context,
    width: f32,
    height: f32,
) -> crate::core_client::inline_live::PageSize {
    crate::core_client::inline_live::PageSize {
        width: width.round() as u32,
        height: height.round() as u32,
    }
}
