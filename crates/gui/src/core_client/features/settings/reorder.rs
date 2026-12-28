//! Reordering the entries of a settings list by dragging a handle.
//!
//! The handle picks an entry up; while it is held a line shows where it would go, and releasing
//! there moves it, the others keeping their order. Releasing outside the list changes nothing,
//! and neither does Escape (egui drops the payload and consumes the key) or a touch the system
//! cancels. A focused handle moves its entry one place with Up and Down.

use crate::theme::{
    icons,
    tokens::*,
    widgets::{ICON_BUTTON_SIDE, accessible},
};
use egui::{
    Align2, CornerRadius, CursorIcon, DragAndDrop, Event, EventFilter, FontId, Id, Key, Modifiers,
    PointerButton, Rect, Sense, Stroke, StrokeKind, TouchPhase, Ui, vec2,
};

/// The entry held in the air.
#[derive(Clone, Copy)]
struct Held {
    list: Id,
    from: usize,
    /// The list's length when picked up: a list that changed since then takes no drop.
    len: usize,
}

/// One list while it is drawn: each entry draws its handle in order, then [`Reorder::finish`].
pub(super) struct Reorder {
    list: Id,
    len: usize,
    /// The top of each entry drawn so far.
    tops: Vec<f32>,
    step: Option<(usize, usize)>,
}

impl Reorder {
    pub fn new(list: Id, len: usize) -> Self {
        Self {
            list,
            len,
            tops: Vec::with_capacity(len),
            step: None,
        }
    }

    /// The handle of the next entry, called `name`. A list of one entry has none.
    pub fn handle(&mut self, ui: &mut Ui, name: &str) {
        if self.len < 2 {
            return;
        }
        let index = self.tops.len();
        let (_, rect) = ui.allocate_space(vec2(ICON_BUTTON_SIDE, ICON_BUTTON_SIDE));
        self.tops
            .push(rect.top() - ui.spacing().item_spacing.y / 2.0);
        let id = self.list.with(("handle", index));
        let response = ui
            .interact(rect, id, Sense::click_and_drag())
            .on_hover_cursor(CursorIcon::Grab);
        accessible(&response, &format!("Reorder {name}"));
        response.dnd_set_drag_payload(Held {
            list: self.list,
            from: index,
            len: self.len,
        });
        if response.has_focus() {
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    id,
                    EventFilter {
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
            let to = ui.input_mut(|input| {
                if input.consume_key(Modifiers::NONE, Key::ArrowUp) {
                    index.checked_sub(1)
                } else if input.consume_key(Modifiers::NONE, Key::ArrowDown) {
                    Some(index + 1).filter(|to| *to < self.len)
                } else {
                    None
                }
            });
            if let Some(to) = to {
                self.step = Some((index, to));
                // The focus follows the entry, so it can be moved again.
                ui.memory_mut(|memory| memory.request_focus(self.list.with(("handle", to))));
            }
        }
        let visuals = ui.style().interact(&response);
        if response.hovered() || response.has_focus() || response.dragged() {
            ui.painter().rect(
                rect,
                CornerRadius::same(R_SM),
                visuals.weak_bg_fill,
                if response.has_focus() {
                    Stroke::new(1.0, palette().ACCENT)
                } else {
                    Stroke::NONE
                },
                StrokeKind::Inside,
            );
        }
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            icons::DOTS_SIX_VERTICAL,
            FontId::proportional(FONT_ICON),
            visuals.fg_stroke.color,
        );
        response.on_hover_text("Drag to reorder, or focus and press Up or Down");
    }

    /// The move asked for, as `(from, to)` for [`move_entry`]; while an entry is held, paints
    /// where it would go. `area` covers the entries. Call it once every entry is drawn.
    pub fn finish(self, ui: &Ui, area: Rect) -> Option<(usize, usize)> {
        if self.step.is_some() {
            return self.step;
        }
        let ctx = ui.ctx();
        let held = *DragAndDrop::payload::<Held>(ctx)?;
        // A cancelled touch sends `PointerGone` but no release, so egui would go on holding the
        // entry and drop it at the next tap.
        let cancelled = ctx.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    Event::Touch {
                        phase: TouchPhase::Cancel,
                        ..
                    }
                )
            })
        });
        if cancelled {
            DragAndDrop::clear_payload(ctx);
            ctx.stop_dragging();
            return None;
        }
        if held.list != self.list
            || held.len != self.len
            || self.tops.len() != self.len
            || !ui.is_enabled()
        {
            return None;
        }
        // A touch release is followed by `PointerGone`, so the release says where it was.
        let released = ctx.input(|input| {
            input.events.iter().find_map(|event| match event {
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    ..
                } => Some(*pos),
                _ => None,
            })
        });
        let pointer = released.or_else(|| ctx.pointer_latest_pos())?;
        if !area.expand(SP_2).contains(pointer) || !ui.clip_rect().contains(pointer) {
            return None;
        }
        let gap = gap_at(&self.tops, area.bottom(), pointer.y);
        let to = destination(held.from, gap);
        if to == held.from {
            return None;
        }
        if released.is_some() {
            DragAndDrop::clear_payload(ctx);
            return Some((held.from, to));
        }
        ctx.set_cursor_icon(CursorIcon::Grabbing);
        let y = self.tops.get(gap).copied().unwrap_or(area.bottom());
        ui.painter()
            .hline(area.x_range(), y, Stroke::new(2.0, palette().ACCENT));
        None
    }
}

/// How many entries have their middle above `y`: the gap a release at `y` puts an entry in.
fn gap_at(tops: &[f32], bottom: f32, y: f32) -> usize {
    let ends = tops.iter().skip(1).copied().chain([bottom]);
    tops.iter()
        .zip(ends)
        .filter(|(top, end)| (**top + end) / 2.0 < y)
        .count()
}

/// Where the entry at `from` ends up when put in `gap` (0 is before the first): the gaps on
/// both sides of an entry leave it where it is.
fn destination(from: usize, gap: usize) -> usize {
    gap - usize::from(gap > from)
}

/// Moves the entry at `from` so that it ends up at `to`; the others keep their order.
pub(super) fn move_entry<T>(entries: &mut Vec<T>, from: usize, to: usize) {
    let entry = entries.remove(from);
    entries.insert(to, entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(from: usize, gap: usize) -> String {
        let mut entries: Vec<char> = "abcd".chars().collect();
        move_entry(&mut entries, from, destination(from, gap));
        entries.into_iter().collect()
    }

    // Given: four entries
    // When: one is put in a gap
    // Then: it goes there and the others keep their order; the gaps beside it change nothing
    #[test]
    fn an_entry_is_inserted_into_the_gap_it_is_put_in() {
        assert_eq!(moved(0, 4), "bcda", "first to last");
        assert_eq!(moved(3, 0), "dabc", "last to first");
        assert_eq!(moved(1, 3), "acbd", "down past one");
        assert_eq!(moved(2, 1), "acbd", "up past one");
        assert_eq!(moved(1, 1), "abcd", "the gap above itself");
        assert_eq!(moved(1, 2), "abcd", "the gap below itself");
    }

    // Given: entries of different heights
    // Then: the middle of each decides the gap, and a height past either end is that end
    #[test]
    fn the_gap_is_decided_by_the_middle_of_each_entry() {
        let tops = [0.0, 100.0, 130.0];
        assert_eq!(gap_at(&tops, 160.0, -5.0), 0);
        assert_eq!(gap_at(&tops, 160.0, 49.0), 0);
        assert_eq!(gap_at(&tops, 160.0, 51.0), 1);
        assert_eq!(gap_at(&tops, 160.0, 116.0), 2);
        assert_eq!(gap_at(&tops, 160.0, 500.0), 3);
    }
}
