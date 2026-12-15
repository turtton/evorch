use egui::{
    CursorIcon, Id, Key, Rect, Shape, Ui,
    scroll_area::{ScrollAreaOutput, State},
    text_selection::LabelSelectionState,
};

#[derive(Clone, Copy)]
struct Pin {
    frame: u64,
    follow_state: Option<State>,
}

/// Keep the view still while text is selected without giving up its intent to follow the end.
pub(super) struct ScrollHold {
    slot: Id,
    previous: Option<Pin>,
    first_shape: usize,
    press_inside: bool,
}

impl ScrollHold {
    pub fn new(ui: &Ui, transcript: Id, area: Rect) -> Self {
        let slot = transcript.with("selection-holds-scroll");
        Self {
            slot,
            previous: ui.data(|data| data.get_temp::<Pin>(slot)),
            first_shape: ui.ctx().graphics(|layers| {
                layers
                    .get(ui.layer_id())
                    .map_or(0, |list| list.next_idx().0)
            }),
            press_inside: ui.input(|i| i.pointer.primary_pressed())
                && ui.rect_contains_pointer(area),
        }
    }

    pub fn held(&self) -> bool {
        self.previous.is_some()
    }

    /// Inspect what this transcript actually drew at the old scroll offset. Return that offset
    /// if the automatic follow moved it in the same pass that a selection started.
    pub fn finish(
        self,
        ui: &Ui,
        output: &ScrollAreaOutput<()>,
        layout_offset: f32,
        follow_enabled: bool,
        was_above_end: bool,
        max_offset: f32,
    ) -> Option<f32> {
        let (pressed, down, escape) = ui.input(|input| {
            (
                input.pointer.any_pressed(),
                input.pointer.primary_down(),
                input.key_pressed(Key::Escape),
            )
        });
        // A press on selectable text asks for the I-beam as it draws, before the range
        // becomes nonempty. Pressing a button or scrollbar doesn't start this hold.
        let started =
            self.press_inside && ui.ctx().output(|out| out.cursor_icon == CursorIcon::Text);
        let frame = ui.ctx().cumulative_frame_nr();
        let still_here = self
            .previous
            .is_some_and(|pin| frame.saturating_sub(pin.frame) <= 1);
        // If a click dismisses an existing selection, don't take the target out from under it
        // before release (e.g. the "Explain this" button next to the selection).
        let waiting_for_release = down && (started || still_here);
        let label_selection = || {
            ui.ctx()
                .plugin::<LabelSelectionState>()
                .lock()
                .has_selection()
        };
        // egui keeps a collapsed cursor too. The paint, limited to this transcript, tells
        // whether there is really a nonempty range to preserve after release.
        let held = !escape
            && (waiting_for_release
                || ((!pressed || started)
                    && (self.held() || label_selection())
                    && self.painted_selection(ui)));
        let offset = output.state.clamped_offset().y;
        // While sticky scrolling is disabled, a change away from the laid-out offset is a
        // scroll, not the end growing. Clamping on shrink alone must not cancel follow mode.
        let scrolled = offset != layout_offset.clamp(0.0, max_offset);
        let follow_state = match self.previous {
            _ if !follow_enabled => None,
            Some(pin) if !scrolled => pin.follow_state,
            // Normal follow still ran in the pass that started the hold. Save egui's
            // sticky state, not just its current offset, which will get stale as rows arrive.
            previous if offset == max_offset && (previous.is_some() || !was_above_end) => {
                Some(output.state)
            }
            _ => None,
        };
        ui.data_mut(|data| {
            if held {
                data.insert_temp(
                    self.slot,
                    Pin {
                        frame,
                        follow_state,
                    },
                );
            } else {
                data.remove::<Pin>(self.slot);
            }
        });
        let follow_state = follow_state?;
        if self.held() && !held {
            // Restore sticky follow for the next frame, not a guessed end offset. Don't discard
            // the current frame: a click on the old view can still need to be handled in it.
            follow_state.store(ui.ctx(), output.id);
            ui.ctx().request_repaint();
            None
        } else if !self.held() && held && offset > layout_offset.max(0.0) {
            // A selection and growth can first appear in the same pass. The labels were
            // laid out at the old offset; undo the automatic move before relaying them out.
            Some(layout_offset.max(0.0))
        } else {
            None
        }
    }

    fn painted_selection(&self, ui: &Ui) -> bool {
        let fill = ui.visuals().selection.bg_fill;
        ui.ctx().graphics(|layers| {
            layers.get(ui.layer_id()).is_some_and(|list| {
                list.all_entries().skip(self.first_shape).any(|entry| {
                    matches!(&entry.shape, Shape::Text(text) if super::explain::has_selection(&text.galley, fill))
                })
            })
        })
    }
}
