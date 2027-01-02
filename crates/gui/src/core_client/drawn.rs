//! Where parts of the screen were drawn, for the crops of the README screenshots
//! (`visual-support/readme.rs`). The screen only records them; nothing of it reads them back.
//! The panes of the dock are not recorded here: [`super::CoreClientScreen::pane_rect`] reads
//! them from the dock.

use egui::{Context, Id, Rect, Ui};

/// A part of the screen that is not a pane of the dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Part<'a> {
    /// The status line under the composer.
    StatusLine,
    /// The band of the queue, goal, plan and pull requests above the composer.
    Band,
    /// The card of one run in a list of subagents, by run id.
    RunCard(&'a str),
    /// The footer of the window.
    Footer,
    /// The provider quotas of the footer.
    Quota,
    /// The footer of the Model Settings modal.
    ModalFooter,
}

fn id(part: Part<'_>) -> Id {
    Id::unique(("core-drawn-part", part))
}

/// Notes that `part` was drawn whole at `rect`; one that `ui` cuts off is not noted.
pub(in crate::core_client) fn record(ui: &Ui, part: Part<'_>, rect: Rect) {
    if ui.is_visible() && ui.clip_rect().expand(1.0).contains_rect(rect) {
        let pass = ui.ctx().cumulative_pass_nr();
        ui.ctx()
            .data_mut(|data| data.insert_temp(id(part), (pass, rect)));
    }
}

/// Where `part` was drawn in the last pass, `None` when it was not drawn whole.
pub fn rect(ctx: &Context, part: Part<'_>) -> Option<Rect> {
    let (pass, rect) = ctx.data(|data| data.get_temp::<(u64, Rect)>(id(part)))?;
    (pass + 1 >= ctx.cumulative_pass_nr()).then_some(rect)
}
