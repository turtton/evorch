//! Local addition: lets a host observe the text it is shown as painted.
//!
//! The host calls [`begin`] before the viewers it wants observed and [`finish`]
//! after them, and wraps each viewer in [`owned_by`]. Every text widget a viewer
//! draws inside [`owned_by`] is then reported as a [`Fragment`]: the galley that
//! egui painted (selection included), where it sits, and the owner. Nothing is
//! laid out twice or drawn differently, and outside [`begin`]/[`finish`] the
//! hooks only call the widget.

use egui::text::CCursor;
use egui::{Context, Galley, Id, LayerId, Pos2, Rect, Response, Ui};
use std::sync::Arc;

/// A text widget as it was painted.
#[derive(Clone)]
pub struct Fragment {
    pub owner: Id,
    pub layer: LayerId,
    /// Where the galley's origin is on screen.
    pub pos: Pos2,
    /// The scale from the galley's points to screen points.
    pub scale: f32,
    pub galley: Arc<Galley>,
    /// The visible area of the widget on screen.
    pub clip: Rect,
    /// The text of a code block, which is a read-only `TextEdit`.
    pub code: bool,
    /// The end of the selection the person moves, which the `TextEdit` of a code block knows.
    pub primary: Option<CCursor>,
}

#[derive(Clone, Default)]
struct Observed {
    fragments: Vec<Fragment>,
}

fn state() -> Id {
    Id::unique("egui_commonmark_backend::text_observer")
}

fn owner_slot() -> Id {
    state().with("owner")
}

/// Tells the code blocks that the pointer is a finger (see [`crate::elements::set_finger_pointer`]).
pub fn set_finger_pointer(ctx: &Context, finger: bool) {
    crate::elements::set_finger_pointer(ctx, finger);
}

/// Starts collecting the fragments of the viewers drawn in [`owned_by`].
pub fn begin(ctx: &Context) {
    ctx.data_mut(|d| d.insert_temp(state(), Observed::default()));
}

/// Stops collecting, and returns what was drawn in draw order.
pub fn finish(ctx: &Context) -> Vec<Fragment> {
    ctx.data_mut(|d| d.remove_temp::<Observed>(state()))
        .map(|observed| observed.fragments)
        .unwrap_or_default()
}

/// Reports the text widgets `draw` makes as belonging to `owner`.
pub fn owned_by(ui: &mut Ui, owner: Id, draw: impl FnOnce(&mut Ui)) {
    let observing = ui.data(|d| d.get_temp::<Observed>(state()).is_some());
    if observing {
        ui.data_mut(|d| d.insert_temp(owner_slot(), owner));
    }
    draw(ui);
    if observing {
        ui.data_mut(|d| d.remove::<Id>(owner_slot()));
    }
}

/// Draws a label, link or the like, and reports it.
pub fn label(ui: &mut Ui, draw: impl FnOnce(&mut Ui) -> Response) -> Response {
    observe(ui, false, draw, |response| (response, None))
}

/// Draws the `TextEdit` of a code block, and reports it.
pub fn code(
    ui: &mut Ui,
    draw: impl FnOnce(&mut Ui) -> egui::text_edit::TextEditOutput,
) -> egui::text_edit::TextEditOutput {
    observe(ui, true, draw, |output| {
        (
            &output.response,
            output.cursor_range.map(|range| range.primary),
        )
    })
}

fn observe<R>(
    ui: &mut Ui,
    code: bool,
    draw: impl FnOnce(&mut Ui) -> R,
    response: impl FnOnce(&R) -> (&Response, Option<CCursor>),
) -> R {
    let Some(owner) = ui.data(|d| d.get_temp::<Id>(owner_slot())) else {
        return draw(ui);
    };
    let layer = ui.layer_id();
    let start = ui
        .ctx()
        .graphics(|layers| layers.get(layer).map_or(0, |list| list.next_idx().0));
    let drawn = draw(ui);
    let (response, primary) = response(&drawn);
    // Read the widget back from the paint list: the text shape it just added.
    let text = ui.ctx().graphics(|layers| {
        layers.get(layer)?.all_entries().skip(start).find_map(|entry| {
            let egui::Shape::Text(text) = &entry.shape else {
                return None;
            };
            Some((text.pos, text.galley.clone(), entry.clip_rect))
        })
    });
    if let Some((pos, galley, clip)) = text {
        let transform = ui
            .ctx()
            .layer_transform_to_global(layer)
            .unwrap_or_default();
        let fragment = Fragment {
            owner,
            layer: response.layer_id,
            pos: transform * pos,
            scale: transform.scaling,
            galley,
            clip: transform * clip,
            code,
            primary,
        };
        ui.data_mut(|d| {
            d.get_temp_mut_or_default::<Observed>(state())
                .fragments
                .push(fragment);
        });
    }
    drawn
}
