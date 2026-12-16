//! Release policy for the coarse-Web transcript background. Let ScrollArea
//! own the drag and prefer its own kinetic velocity when it has one.
use egui::{Event, Id, Rect, TouchDeviceId, TouchId, TouchPhase, Ui};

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

#[derive(Clone, Copy, Default)]
struct TouchScroll {
    frame: u64,
    finger: Option<Finger>,
    coast: f32,
}

fn can_move(velocity: f32, offset: f32, end: f32) -> bool {
    (velocity < 0.0 && offset > 0.0) || (velocity > 0.0 && offset < end)
}

/// Return whether to turn off egui's kinetic step and an optional fallback offset.
pub(super) fn prepare(
    ui: &Ui,
    transcript: Id,
    area: Rect,
    previous: Option<(Id, f32, f32)>,
    stable_layout: bool,
) -> (bool, Option<f32>) {
    let Some((scroll_id, offset, end)) = previous else {
        return (false, None);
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
    let (stop_native, fallback) = ui.input(|input| {
        let native_velocity = -input.pointer.velocity().y;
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
                    state.coast = 0.0;
                    move_y = None;
                    state.finger = Some(Finger {
                        id: (device_id, id),
                        last_y: pos.y,
                        last_time: input.time,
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
                                finger.moved(input.time, y);
                            }
                            let cancel = phase == TouchPhase::Cancel || input.pointer.any_click();
                            stop_native |= cancel
                                || (released_background && !can_move(native_velocity, offset, end));
                            if !cancel
                                && released_background
                                && native_velocity == 0.0
                                && finger.stationary_frames < STATIONARY_FRAMES
                                && input.time - finger.last_time <= SPARSE_SAMPLE_WINDOW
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
            let moved = move_y.is_some_and(|y| finger.moved(input.time, y));
            // Missing frames mean sparse input, not stillness. Observe only
            // actual held drag frames, once per frame, never the release.
            if !moved && dragging_background && state.frame != frame {
                finger.stationary_frames = finger.stationary_frames.saturating_add(1);
            }
        }
        if input.multi_touch().is_some() {
            state.finger = None;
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
        (stop_native, fallback)
    });
    state.frame = frame;
    ui.data_mut(|data| data.insert_temp(key, state));
    if state.coast != 0.0 {
        ctx.request_repaint();
    }
    (stop_native, fallback)
}
