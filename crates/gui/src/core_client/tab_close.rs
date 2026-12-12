//! Shift+click on a tab closes it, before the dock can take the click.
//!
//! The dock brings a clicked tab forward and draws its body in the same frame, so a click
//! that is to close a tab must not reach it. [`ShiftClose`] is an egui plugin: it reads the
//! frame's input before egui does, takes the press and release of a Shift+click on a tab
//! button the dock drew in the last frame out of it, and leaves the tab to the window, which
//! closes it before it draws the dock.
use egui::{Context, Event, LayerId, PointerButton, Pos2, RawInput, Rect};

use super::shell::CoreTab;

/// A tab button as the dock drew it.
#[derive(Clone, Copy)]
struct Button {
    tab: CoreTab,
    rect: Rect,
    layer: LayerId,
}

#[derive(Default)]
pub struct ShiftClose {
    /// The buttons of closable tabs drawn since [`Self::begin_frame`], which are the ones of
    /// the last frame until the next one starts drawing.
    drawn: Vec<Button>,
    /// The button a Shift+press was taken on, until its release.
    pressed: Option<Button>,
    /// The tabs whose Shift+click was completed, not closed yet.
    closes: Vec<CoreTab>,
}

impl egui::Plugin for ShiftClose {
    fn debug_name(&self) -> &'static str {
        "evorch::ShiftClose"
    }

    fn input_hook(&mut self, ctx: &Context, input: &mut RawInput) {
        let events = std::mem::take(&mut input.events);
        input.events = events
            .into_iter()
            .filter(|event| !self.takes(ctx, event))
            .collect();
    }
}

impl ShiftClose {
    /// The plugin of `ctx`, registered when it is not yet.
    pub fn with<R>(ctx: &Context, f: impl FnOnce(&mut Self) -> R) -> R {
        let plugin = ctx.plugin_or_default::<Self>();
        let mut guard = plugin.lock();
        f(&mut guard)
    }

    /// At the start of a frame's drawing: what the dock draws now replaces the last frame's.
    pub fn begin_frame(&mut self) {
        self.drawn.clear();
    }

    /// A closable tab's button, as the dock has just drawn it. `rect` is the part of it that
    /// can be pressed.
    pub fn note(&mut self, tab: CoreTab, rect: Rect, layer: LayerId) {
        self.drawn.push(Button { tab, rect, layer });
    }

    /// The tabs to close now.
    pub fn take_closes(&mut self) -> Vec<CoreTab> {
        std::mem::take(&mut self.closes)
    }

    /// Whether `event` is the press or release of a Shift+click on a tab, which is then not
    /// passed on to egui. A click is complete when the button is released over the tab it was
    /// pressed on.
    fn takes(&mut self, ctx: &Context, event: &Event) -> bool {
        match event {
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers,
            } if modifiers.shift && self.pressed.is_none() => {
                self.pressed = self.button_at(ctx, *pos);
                self.pressed.is_some()
            }
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                ..
            } => match self.pressed.take() {
                Some(button) => {
                    if button.rect.contains(*pos) {
                        self.closes.push(button.tab);
                    }
                    true
                }
                None => false,
            },
            Event::PointerGone => {
                self.pressed = None;
                false
            }
            _ => false,
        }
    }

    /// The button under `pos`, unless something drawn over it is.
    fn button_at(&self, ctx: &Context, pos: Pos2) -> Option<Button> {
        let layer = ctx.layer_id_at(pos)?;
        self.drawn
            .iter()
            .find(|button| button.layer == layer && button.rect.contains(pos))
            .copied()
    }
}
