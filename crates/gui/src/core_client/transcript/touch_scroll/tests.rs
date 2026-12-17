use super::*;
use crate::core_client::web_shell::{Layout, WebShell};
use egui::{Context, Modifiers, PointerButton, Pos2, RawInput};

/// A phone-sized window with one list in it, drawn with the theme's style (no inertia of its own).
struct Phone {
    ctx: Context,
    web: WebShell,
    time: f64,
    clicks: std::cell::Cell<u32>,
    open: std::cell::Cell<Rect>,
}

impl Phone {
    fn new() -> Self {
        let ctx = Context::default();
        crate::theme::install(&ctx);
        Self {
            ctx,
            web: WebShell::default().with_coarse_pointer(true),
            time: 0.0,
            clicks: std::cell::Cell::new(0),
            open: std::cell::Cell::new(Rect::NOTHING),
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
                let open = ui.button("Open");
                self.open.set(open.rect);
                if open.clicked() {
                    self.clicks.set(self.clicks.get() + 1);
                }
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

    /// A flick upwards whose samples are 61 ms apart, and the offset when the finger is lifted;
    /// after a tap (so that egui knows of the touch screen) if `after_a_tap`.
    fn flick(&mut self, after_a_tap: bool) -> f32 {
        self.frame(0.017, Vec::new());
        self.frame(0.017, Vec::new());
        if after_a_tap {
            self.touch(0.017, TouchPhase::Start, 400.0);
            self.lift(400.0);
            self.frame(0.017, Vec::new());
        }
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
    phone.flick(true);
    let released = phone.lift(300.0);
    let mut offset = released;
    for _ in 0..4 {
        let next = phone.frame(0.017, Vec::new());
        assert!(next > offset, "the coast must go on: {offset} -> {next}");
        offset = next;
    }
    assert!(offset > released + 20.0, "{released} -> {offset}");
}

#[test]
fn the_first_flick_of_a_fresh_page_drags_and_coasts_the_list() {
    let mut phone = Phone::new();
    phone.flick(false);
    let released = phone.lift(300.0);
    let coasting = phone.frame(0.017, Vec::new());
    assert!(coasting > released, "{released} -> {coasting}");
}

fn button(pressed: bool, y: f32) -> Event {
    Event::PointerButton {
        pos: Pos2::new(100.0, y),
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

impl Phone {
    /// A mouse drag upwards of 100 points with a velocity egui would coast from: the offsets
    /// after the moves, after the release and 4 frames later.
    fn mouse_drag(&mut self) -> (f32, f32, f32, egui::Vec2) {
        self.frame(0.017, Vec::new());
        self.frame(0.017, Vec::new());
        self.frame(
            0.017,
            vec![
                Event::PointerMoved(Pos2::new(100.0, 500.0)),
                button(true, 500.0),
            ],
        );
        let mut moved = 0.0;
        for y in [480.0, 460.0, 440.0, 420.0, 400.0] {
            moved = self.frame(0.017, vec![Event::PointerMoved(Pos2::new(100.0, y))]);
        }
        let released = self.frame(0.017, vec![button(false, 400.0)]);
        let velocity = self.ctx.input(|i| i.pointer.velocity());
        let mut later = released;
        for _ in 0..4 {
            later = self.frame(0.017, Vec::new());
        }
        (moved, released, later, velocity)
    }

    fn tap(&mut self) {
        self.frame(0.017, Vec::new());
        self.touch(0.017, TouchPhase::Start, 400.0);
        self.lift(400.0);
        self.frame(0.017, Vec::new());
    }
}

#[test]
fn a_mouse_on_a_page_no_finger_touched_does_not_drag_the_list() {
    let mut phone = Phone::new();
    let (moved, released, later, _) = phone.mouse_drag();
    assert_eq!((moved, released, later), (0.0, 0.0, 0.0));
}

#[test]
fn a_mouse_dragging_the_list_of_a_touch_device_is_left_without_inertia() {
    let mut phone = Phone::new();
    phone.tap();
    let (moved, released, later, velocity) = phone.mouse_drag();
    assert!(
        moved > 60.0,
        "the mouse must have dragged the list: {moved}"
    );
    assert!(velocity.y < 0.0, "egui would coast from this release");
    assert_eq!(released, later, "the mouse release must not coast");
}

#[test]
fn the_first_flick_works_when_the_press_and_the_touch_come_in_two_passes() {
    // eframe runs egui for the `pointerdown` at once, and the `touchstart` is drawn later.
    let mut phone = Phone::new();
    phone.frame(0.017, Vec::new());
    phone.frame(0.017, Vec::new());
    let pos = Pos2::new(100.0, 400.0);
    phone.frame(0.001, vec![Event::PointerMoved(pos), button(true, 400.0)]);
    phone.frame(
        0.016,
        vec![Event::Touch {
            device_id: TouchDeviceId(0),
            id: TouchId(0),
            phase: TouchPhase::Start,
            pos,
            force: None,
        }],
    );
    let mut offset = 0.0;
    for y in [380.0, 360.0, 340.0, 320.0, 300.0] {
        offset = phone.touch(0.061, TouchPhase::Move, y);
    }
    assert!(
        offset > 60.0,
        "the finger must have dragged the list: {offset}"
    );
    let released = phone.lift(300.0);
    assert!(phone.frame(0.017, Vec::new()) > released);
}

#[test]
fn a_row_in_the_list_is_clicked_by_a_mouse_and_by_a_finger() {
    let mut phone = Phone::new();
    phone.frame(0.017, Vec::new());
    phone.frame(0.017, Vec::new());
    let at = phone.open.get().center();
    phone.frame(0.017, vec![Event::PointerMoved(at), button_at(true, at)]);
    phone.frame(0.017, vec![Event::PointerMoved(at), button_at(false, at)]);
    phone.frame(0.017, Vec::new());
    assert_eq!(
        phone.clicks.get(),
        1,
        "a mouse click on a page no finger touched"
    );

    phone.tap();
    let touch = |phase| Event::Touch {
        device_id: TouchDeviceId(0),
        id: TouchId(0),
        phase,
        pos: at,
        force: None,
    };
    phone.frame(0.001, vec![Event::PointerMoved(at), button_at(true, at)]);
    phone.frame(0.016, vec![touch(TouchPhase::Start)]);
    phone.frame(
        0.05,
        vec![
            button_at(false, at),
            Event::PointerGone,
            touch(TouchPhase::End),
        ],
    );
    phone.frame(0.017, Vec::new());
    assert_eq!(phone.clicks.get(), 2, "a tap with a finger");
}

fn button_at(pressed: bool, pos: Pos2) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}
