use super::*;
use crate::core_client::web_shell::{Layout, WebShell};
use egui::{Context, Modifiers, PointerButton, Pos2, RawInput};

/// A phone-sized window with one list in it, drawn with the theme's style (no inertia of its own).
struct Phone {
    ctx: Context,
    web: WebShell,
    time: f64,
}

impl Phone {
    fn new() -> Self {
        let ctx = Context::default();
        crate::theme::install(&ctx);
        Self {
            ctx,
            web: WebShell::default().with_coarse_pointer(true),
            time: 0.0,
        }
    }

    fn frame(&mut self, elapsed: f64, events: Vec<Event>) -> f32 {
        self.time += elapsed;
        let input = RawInput {
            time: Some(self.time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(390.0, 600.0))),
            events,
            ..RawInput::default()
        };
        let mut offset = 0.0;
        let mut output = self.ctx.run_ui(input, |ui| {
            self.web.begin_frame(ui.ctx(), Layout::Compact);
            let output = list(ui, "rows", |ui| {
                for row in 0..200 {
                    ui.label(format!("Row {row}"));
                }
            });
            offset = output.state.unclamped_offset().y;
        });
        output.textures_delta.clear();
        offset
    }

    fn touch(&mut self, elapsed: f64, phase: TouchPhase, y: f32) -> f32 {
        let pos = Pos2::new(100.0, y);
        let mut events = match phase {
            TouchPhase::Start => vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            _ => vec![Event::PointerMoved(pos)],
        };
        events.push(Event::Touch {
            device_id: TouchDeviceId(0),
            id: TouchId(0),
            phase,
            pos,
            force: None,
        });
        self.frame(elapsed, events)
    }

    /// What Chromium on Android sends when the finger lifts: the `pointerup` that eframe hands to
    /// egui at once, and the `touchend` that is drawn in the next frame.
    fn lift(&mut self, y: f32) -> f32 {
        let pos = Pos2::new(100.0, y);
        let release = Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        };
        self.frame(0.061, vec![release.clone()]);
        self.frame(
            0.016,
            vec![
                release,
                Event::PointerGone,
                Event::Touch {
                    device_id: TouchDeviceId(0),
                    id: TouchId(0),
                    phase: TouchPhase::End,
                    pos,
                    force: None,
                },
            ],
        )
    }

    /// A tap (so that egui knows of the touch screen), then a flick upwards whose samples are
    /// 61 ms apart, and the offset when the finger is lifted.
    fn flick(&mut self) -> f32 {
        self.frame(0.017, Vec::new());
        self.frame(0.017, Vec::new());
        self.touch(0.017, TouchPhase::Start, 400.0);
        self.lift(400.0);
        self.frame(0.017, Vec::new());
        self.touch(0.017, TouchPhase::Start, 400.0);
        let mut offset = 0.0;
        for y in [380.0, 360.0, 340.0, 320.0, 300.0] {
            offset = self.touch(0.061, TouchPhase::Move, y);
        }
        assert!(
            offset > 60.0,
            "the finger must have dragged the list: {offset}"
        );
        offset
    }
}

#[test]
fn a_list_coasts_after_a_flick_lifted_in_the_order_of_chromium_on_android() {
    let mut phone = Phone::new();
    phone.flick();
    let released = phone.lift(300.0);
    let mut offset = released;
    for _ in 0..4 {
        let next = phone.frame(0.017, Vec::new());
        assert!(next > offset, "the coast must go on: {offset} -> {next}");
        offset = next;
    }
    assert!(offset > released + 20.0, "{released} -> {offset}");
}
