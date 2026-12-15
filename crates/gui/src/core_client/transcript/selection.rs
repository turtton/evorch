use egui::{Id, Key, PointerButton, Rect, Ui, text_selection::LabelSelectionState};

/// While selecting text, let incoming messages grow below the view without following them.
/// Moving the labels under a stationary pointer can extend the range into another message,
/// or clear it entirely if egui can no longer draw the label at the start of the selection.
pub(super) fn holds_scroll(ui: &Ui, transcript: Id, area: Rect) -> bool {
    let slot = transcript.with("selection-holds-scroll");
    let frame = ui.ctx().cumulative_frame_nr();
    let was_here = ui
        .data(|data| data.get_temp::<u64>(slot))
        .is_some_and(|last| frame.saturating_sub(last) <= 1);
    let (pressed, primary, down, released, plain_click, escape) = ui.input(|input| {
        let pointer = &input.pointer;
        (
            pointer.any_pressed(),
            pointer.primary_pressed(),
            pointer.primary_down(),
            pointer.primary_released(),
            pointer.primary_clicked()
                && !pointer.button_double_clicked(PointerButton::Primary)
                && !pointer.button_triple_clicked(PointerButton::Primary)
                && !input.modifiers.shift,
            input.key_pressed(Key::Escape),
        )
    });
    let here = if pressed {
        primary && ui.rect_contains_pointer(area)
    } else {
        was_here
    };
    let hold = here
        && !escape
        && (down
            || released
            || ui
                .ctx()
                .plugin::<LabelSelectionState>()
                .lock()
                .has_selection());
    // A plain click can leave a collapsed label selection inside egui. Don't let it hold
    // the view after release, nor carry a gesture over after leaving this transcript.
    ui.data_mut(|data| {
        if hold && !plain_click {
            data.insert_temp(slot, frame);
        } else {
            data.remove::<u64>(slot);
        }
    });
    hold
}
