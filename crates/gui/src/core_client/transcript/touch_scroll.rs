//! Release policy for the coarse-Web transcript background. Let ScrollArea
//! own the drag and prefer its own kinetic velocity when it has one. [`list`]
//! gives the same release to the plain lists of the compact Web shell.
use egui::{Event, Id, Rect, TouchDeviceId, TouchId, TouchPhase, Ui};

use crate::core_client::web_shell;

pub(super) mod dom_time;
use dom_time::event_time;

// Egui needs three positions within 100 ms. With a busy renderer we may
// only have two move samples, but their interval and the gap to release
// must still be recent to distinguish a flick from lifting after a pause.
const SPARSE_SAMPLE_WINDOW: f64 = 0.1;
const STATIONARY_FRAMES: u8 = 2;

#[derive(Clone, Copy)]
struct Finger {
    id: (TouchDeviceId, TouchId),
    last_y: f32,
    last_time: f64,
    velocity: f32,
    stationary_frames: u8,
}

impl Finger {
    fn moved(&mut self, time: f64, y: f32) -> bool {
        let moved = y != self.last_y;
        if moved {
            self.stationary_frames = 0;
        }
        let elapsed = time - self.last_time;
        if elapsed > 0.0 {
            self.velocity = if elapsed <= SPARSE_SAMPLE_WINDOW {
                (self.last_y - y) / elapsed as f32
            } else {
                0.0
            };
            self.last_time = time;
        }
        self.last_y = y;
        moved
    }
}

/// The release of a finger's background drag that egui saw before the finger's `Touch::End`.
/// Chromium on Android runs `pointerup` before `touchend`, and eframe runs egui right away for
/// it: `drag_stopped_id` shows in that pass (with a velocity of zero when the samples were
/// sparse), but not in the pass that brings the `Touch::End`.
#[derive(Clone, Copy)]
struct EarlyRelease {
    id: (TouchDeviceId, TouchId),
    native_velocity: f32,
    clicked: bool,
    time: f64,
}

#[derive(Clone, Copy, Default)]
struct TouchScroll {
    frame: u64,
    finger: Option<Finger>,
    early: Option<EarlyRelease>,
    coast: f32,
}

fn can_move(velocity: f32, offset: f32, end: f32) -> bool {
    (velocity < 0.0 && offset > 0.0) || (velocity > 0.0 && offset < end)
}

/// Return whether to turn off egui's kinetic step, an optional fallback offset, and whether the
/// drag that stops in this pass was a mouse's (no finger touched the area).
pub(super) fn prepare(
    ui: &Ui,
    transcript: Id,
    area: Rect,
    previous: Option<(Id, f32, f32)>,
    stable_layout: bool,
) -> (bool, Option<f32>, bool) {
    let Some((scroll_id, offset, end)) = previous else {
        return (false, None, false);
    };
    let ctx = ui.ctx();
    let key = transcript.with("touch-scroll");
    let mut state = ui
        .data(|data| data.get_temp::<TouchScroll>(key))
        .unwrap_or_default();
    let frame = ctx.cumulative_frame_nr();
    if frame > state.frame + 1 {
        // Don't resurrect a release from a conversation that was off screen.
        state = TouchScroll::default();
    }
    let background = scroll_id.with("area");
    let dragging_background = ctx.is_being_dragged(background);
    let released_background = ctx.drag_stopped_id() == Some(background);
    let kinetic = egui::style::KineticScrollStyle::default();
    // Also stop an already coasting ScrollArea when it runs into a hard edge.
    let stopped_at_edge = !released_background
        && (offset <= 0.0 || offset >= end)
        && egui::scroll_area::State::load(ctx, scroll_id).is_some_and(|state| {
            let velocity = state.velocity().y;
            velocity != 0.0 && !can_move(velocity, offset, end)
        });
    #[cfg(target_arch = "wasm32")]
    dom_time::install();
    let stamps = dom_time::stamps();
    let (stop_native, fallback, mouse_release) = ui.input(|input| {
        let native_velocity = -input.pointer.velocity().y;
        let mut touched = state.finger.is_some();
        let mut stop_native = stopped_at_edge;
        let mut move_y = None;
        for event in &input.raw.events {
            match *event {
                Event::Touch {
                    device_id,
                    id,
                    phase: TouchPhase::Start,
                    pos,
                    ..
                } if area.contains(pos) => {
                    stop_native = true;
                    touched = true;
                    state.coast = 0.0;
                    state.early = None;
                    move_y = None;
                    state.finger = Some(Finger {
                        id: (device_id, id),
                        last_y: pos.y,
                        last_time: event_time(stamps.start, input.time - 1.0, input.time),
                        velocity: 0.0,
                        stationary_frames: 0,
                    });
                }
                Event::Touch {
                    device_id,
                    id,
                    phase,
                    pos,
                    ..
                } if state
                    .finger
                    .is_some_and(|finger| finger.id == (device_id, id)) =>
                {
                    match phase {
                        TouchPhase::Move => move_y = Some(pos.y),
                        TouchPhase::End | TouchPhase::Cancel => {
                            let mut finger = state.finger.take().unwrap();
                            if let Some(y) = move_y.take() {
                                let time = event_time(stamps.moved, finger.last_time, input.time);
                                finger.moved(time, y);
                            }
                            let early = state.early.take().filter(|early| early.id == finger.id);
                            let released = released_background || early.is_some();
                            let native_velocity =
                                early.map_or(native_velocity, |early| early.native_velocity);
                            let released_at = early.map_or_else(
                                || event_time(stamps.release, finger.last_time, input.time),
                                |early| early.time,
                            );
                            let cancel = phase == TouchPhase::Cancel
                                || input.pointer.any_click()
                                || early.is_some_and(|early| early.clicked);
                            stop_native |=
                                cancel || (released && !can_move(native_velocity, offset, end));
                            if !cancel
                                && released
                                && native_velocity == 0.0
                                && finger.stationary_frames < STATIONARY_FRAMES
                                && released_at - finger.last_time <= SPARSE_SAMPLE_WINDOW
                            {
                                state.coast = finger.velocity;
                            }
                        }
                        TouchPhase::Start => {}
                    }
                }
                Event::MouseWheel { .. } => state.coast = 0.0,
                _ => {}
            }
        }
        // Multiple DOM moves can be drained in one frame. Use the final position
        // since the raw touch events don't supply their individual timestamps.
        if let Some(finger) = &mut state.finger {
            let time = event_time(stamps.moved, finger.last_time, input.time);
            let moved = move_y.is_some_and(|y| finger.moved(time, y));
            // Missing frames mean sparse input, not stillness. Observe only
            // actual held drag frames, once per frame, never the release.
            if !moved && dragging_background && state.frame != frame {
                finger.stationary_frames = finger.stationary_frames.saturating_add(1);
            }
        }
        // The finger's `Touch::End` is still to come: keep what this pass knows of its release.
        // ScrollArea starts its own coast in this very pass, so a tap or a coast into an edge
        // is stopped now, as it would be at the `Touch::End`.
        if released_background && let Some(finger) = state.finger {
            let clicked = input.pointer.any_click();
            stop_native |= clicked || !can_move(native_velocity, offset, end);
            state.early = Some(EarlyRelease {
                id: finger.id,
                native_velocity,
                clicked,
                time: event_time(stamps.release, finger.last_time, input.time),
            });
        }
        if input.multi_touch().is_some() {
            state.finger = None;
            state.early = None;
            state.coast = 0.0;
        }
        if !stable_layout
            || !state.coast.is_finite()
            || !can_move(state.coast, offset, end)
            || state.coast.abs() * kinetic.decay_time < kinetic.stop_distance
        {
            state.coast = 0.0;
        }
        let fallback = if state.coast != 0.0 && state.frame != frame {
            // Same exponential decay and frame-delta cap as ScrollArea.
            let velocity = state.coast * (-input.stable_dt.min(0.1) / kinetic.decay_time).exp();
            let next = (offset + kinetic.decay_time * (state.coast - velocity)).clamp(0.0, end);
            state.coast = if can_move(velocity, next, end) {
                velocity
            } else {
                0.0
            };
            Some(next)
        } else {
            None
        };
        (stop_native, fallback, released_background && !touched)
    });
    state.frame = frame;
    ui.data_mut(|data| data.insert_temp(key, state));
    if state.coast != 0.0 {
        ctx.request_repaint();
    }
    (stop_native, fallback, mouse_release)
}

/// A plain vertical list in a `ScrollArea` that keeps its inertia on a touch screen: the
/// transcript's policy, without the transcript's layout. Anywhere else it is the `ScrollArea`.
pub(in crate::core_client) fn list<R>(
    ui: &mut Ui,
    salt: impl std::hash::Hash + std::fmt::Debug,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt(&salt)
        .auto_shrink([false, false]);
    if !web_shell::coarse_pointer(ui.ctx()) {
        return scroll.show(ui, add_contents);
    }
    // egui hit-tests with the widgets of the previous pass, and a ScrollArea that does not yet
    // allow dragging (no touch seen) leaves the first finger with no drag target. Until a touch
    // or a press comes it registers the drag target as if a finger were there; a mouse press
    // then finds dragging off, as it did, and a touch turns it on.
    let touch_possible = ui.input(|i| i.has_touch_screen() || i.pointer.any_down());
    if !touch_possible {
        scroll = scroll.scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Always,
            ..Default::default()
        });
    }
    let key = ui.make_persistent_id(&salt);
    let memory = key.with("drag-viewport");
    let previous = ui.data(|data| data.get_temp::<(Id, f32, f32)>(memory));
    let area = ui.available_rect_before_wrap();
    let style = ui.style().clone();
    let (stop_native, coast_offset, mouse_release) = prepare(ui, key, area, previous, true);
    // A mouse on a touch device drags the list as it did, without inertia.
    ui.spacing_mut().scroll.kinetic.decay_time = if stop_native || mouse_release {
        0.0
    } else {
        egui::style::KineticScrollStyle::default().decay_time
    };
    if let Some(offset) = coast_offset {
        scroll = scroll.vertical_scroll_offset(offset);
    }
    let output = scroll.show(ui, |ui| {
        // Only the list itself coasts, not what is nested in it.
        ui.set_style(style.clone());
        add_contents(ui)
    });
    ui.set_style(style);
    let max_offset = (output.content_size.y - output.inner_rect.height()).max(0.0);
    let offset = output.state.unclamped_offset().y;
    ui.data_mut(|data| data.insert_temp(memory, (output.id, offset, max_offset)));
    output
}

#[cfg(test)]
mod tests;
