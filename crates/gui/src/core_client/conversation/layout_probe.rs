//! Where the conversation's panels were drawn in the last pass, for the tests of its layout.
//! Outside tests (and builds with `test-support`) this does nothing.
use egui::Context;
#[cfg(any(test, feature = "test-support"))]
use egui::{Id, Rect};

/// A panel of the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::core_client) enum Slot {
    /// The composer with its status line.
    Composer,
    /// The band of the queue, goal, plan, pull requests and the /btw card.
    Band,
    /// The question dock.
    Dock,
    /// The conversation log.
    Log,
    /// The references of the lane card. The card is drawn before the panels are reset, so
    /// this one is not forgotten with them.
    LaneRefs,
}

#[cfg(any(test, feature = "test-support"))]
fn id(slot: Slot) -> Id {
    Id::unique(("conversation-layout-probe", slot as u8))
}

#[cfg(any(test, feature = "test-support"))]
const SLOTS: [Slot; 4] = [Slot::Composer, Slot::Band, Slot::Dock, Slot::Log];

/// Forgets the previous pass: a panel that is not drawn now has no rect.
#[cfg(any(test, feature = "test-support"))]
pub(in crate::core_client) fn reset(ctx: &Context) {
    ctx.data_mut(|data| {
        for slot in SLOTS {
            data.remove::<Rect>(id(slot));
        }
    });
}

#[cfg(not(any(test, feature = "test-support")))]
pub(in crate::core_client) fn reset(_: &Context) {}

#[cfg(any(test, feature = "test-support"))]
pub(in crate::core_client) fn record(ctx: &Context, slot: Slot, rect: Rect) {
    ctx.data_mut(|data| data.insert_temp(id(slot), rect));
}

#[cfg(not(any(test, feature = "test-support")))]
pub(in crate::core_client) fn record(_: &Context, _: Slot, _: egui::Rect) {}

/// The panel's rect in the last pass, `None` when it was not drawn.
#[cfg(any(test, feature = "test-support"))]
pub(in crate::core_client) fn rect(ctx: &Context, slot: Slot) -> Option<Rect> {
    ctx.data(|data| data.get_temp::<Rect>(id(slot)))
}
