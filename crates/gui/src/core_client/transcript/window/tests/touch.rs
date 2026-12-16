use super::*;
use egui::{Event, Modifiers, PointerButton, TouchDeviceId, TouchId, TouchPhase};

fn finger(phase: TouchPhase, y: f32) -> Vec<Event> {
    let pos = Pos2::new(100.0, y);
    let mut events = match phase {
        TouchPhase::Start | TouchPhase::End => vec![Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: phase == TouchPhase::Start,
            modifiers: Modifiers::NONE,
        }],
        TouchPhase::Move => vec![Event::PointerMoved(pos)],
        TouchPhase::Cancel => unreachable!(),
    };
    if phase == TouchPhase::End {
        events.push(Event::PointerGone);
    }
    events.push(Event::Touch {
        device_id: TouchDeviceId(0),
        id: TouchId(0),
        phase,
        pos,
        force: None,
    });
    events
}

fn frame(fixture: &mut Fixture, events: Vec<Event>) -> f32 {
    step(fixture, 1.0 / 60.0, events).0
}

fn step(fixture: &mut Fixture, elapsed: f64, events: Vec<Event>) -> (f32, std::time::Duration) {
    fixture.time = Some(fixture.time.unwrap_or_default() + elapsed);
    let (measurements, output) = fixture.draw(None, 2.6, false, None, events);
    (
        measurements.pass.unwrap().origin,
        output.viewport_output[&ViewportId::ROOT].repaint_delay,
    )
}

fn coarse_web() -> Fixture {
    let mut cache = Cache::default();
    cache.seed_history(
        "thr",
        (0..100)
            .map(|i| committed("r", i, "assistant", &format!("Line {i}")))
            .collect(),
    );
    let mut fixture = Fixture::windowed(cache);
    fixture.web = Some((
        WebShell::default().with_coarse_pointer(true),
        WebLayout::Compact,
    ));
    fixture
}

#[test]
fn coarse_web_transcript_coasts_stops_on_touch_and_follows_again_at_the_end() {
    let mut fixture = coarse_web();
    frame(&mut fixture, Vec::new());
    let end = frame(&mut fixture, Vec::new());

    frame(&mut fixture, finger(TouchPhase::Start, 130.0));
    let mut origin = end;
    for y in [148.0, 166.0, 184.0, 202.0] {
        let next = frame(&mut fixture, finger(TouchPhase::Move, y));
        assert!(
            (next - origin - 18.0).abs() <= 1.0 / 2.6,
            "each move must be drawn in its own frame and applied once: {origin} -> {next}"
        );
        origin = next;
    }
    let released = frame(&mut fixture, finger(TouchPhase::End, 202.0));
    assert!(
        released > end,
        "the swipe must unstick the transcript: {end} -> {released}"
    );
    let first = frame(&mut fixture, Vec::new());
    let coasting = frame(&mut fixture, Vec::new());
    assert!(
        coasting > first,
        "the transcript must move without a finger"
    );

    frame(&mut fixture, finger(TouchPhase::Start, 178.0));
    frame(&mut fixture, finger(TouchPhase::Move, 180.0));
    let last_move = frame(&mut fixture, finger(TouchPhase::Move, 183.0));
    let stopped = frame(&mut fixture, finger(TouchPhase::End, 183.0));
    assert!(
        fixture
            .ctx
            .input(|i| i.pointer.any_click() && i.pointer.velocity().y > 0.0)
    );
    assert!((stopped - last_move).abs() <= 1.0 / 2.6);
    assert_eq!(
        stopped,
        frame(&mut fixture, Vec::new()),
        "a tap with 5 points of finger drift must not restart the coast"
    );

    frame(&mut fixture, finger(TouchPhase::Start, 320.0));
    for y in [270.0, 220.0, 170.0, 120.0, 70.0] {
        frame(&mut fixture, finger(TouchPhase::Move, y));
    }
    frame(&mut fixture, finger(TouchPhase::End, 70.0));
    assert_eq!(
        end,
        frame(&mut fixture, Vec::new()),
        "the end is in view again"
    );

    fixture
        .cache
        .history
        .get_mut("thr")
        .unwrap()
        .push(committed("r", 100, "assistant", "New at the end"));
    assert!(
        frame(&mut fixture, Vec::new()) < end,
        "a new row is followed"
    );
}

#[test]
fn flick_into_the_bottom_stops_requesting_repaints() {
    let mut fixture = coarse_web();
    frame(&mut fixture, Vec::new());
    let end = frame(&mut fixture, Vec::new());

    frame(&mut fixture, finger(TouchPhase::Start, 320.0));
    for y in [270.0, 220.0, 170.0, 120.0, 70.0] {
        let origin = frame(&mut fixture, finger(TouchPhase::Move, y));
        assert!((end - origin).abs() <= 1.0 / 2.6);
    }
    frame(&mut fixture, finger(TouchPhase::End, 70.0));
    assert!(fixture.ctx.input(|i| i.pointer.velocity().y < 0.0));

    // Advance past the normal ScrollArea visuals, but not a multi-second kinetic coast.
    for _ in 0..60 {
        let (origin, repaint) = step(&mut fixture, 1.0 / 60.0, Vec::new());
        assert!((end - origin).abs() <= 1.0 / 2.6);
        if repaint == std::time::Duration::MAX {
            return;
        }
    }
    panic!("a flick into the bottom should not keep the transcript repainting");
}

fn background_swipe(move_interval: f64) -> (Fixture, f32, f32) {
    let mut fixture = coarse_web();
    step(&mut fixture, 0.017, Vec::new());
    let end = step(&mut fixture, 0.017, Vec::new()).0;
    step(&mut fixture, 0.017, finger(TouchPhase::Start, 130.0));
    let before = [150.0, 170.0, 190.0, 210.0, 230.0]
        .into_iter()
        .map(|y| step(&mut fixture, move_interval, finger(TouchPhase::Move, y)).0)
        .last()
        .unwrap();
    (fixture, end, before)
}

fn assert_stays_put(fixture: &mut Fixture, before: f32, end: f32, release_delay: f64) {
    assert!(
        before > end + 60.0,
        "the swipe must be away from the bottom"
    );
    let release = step(fixture, release_delay, finger(TouchPhase::End, 230.0)).0;
    assert_eq!(
        fixture.ctx.input(|i| i.pointer.velocity()),
        egui::Vec2::ZERO
    );
    assert!(
        (release - before).abs() <= 1.0 / 2.6,
        "{before} -> {release} on release"
    );
    for _ in 0..4 {
        assert_eq!(release, step(fixture, 0.017, Vec::new()).0);
    }
}

#[test]
fn held_touch_does_not_restart_at_release() {
    let (mut fixture, end, mut before) = background_swipe(0.017);
    for _ in 0..4 {
        before = step(&mut fixture, 0.017, Vec::new()).0;
    }
    assert_stays_put(&mut fixture, before, end, 0.017);
}

#[test]
fn observed_stillness_is_not_a_sparse_flick() {
    let (mut fixture, end, _) = background_swipe(0.061);
    step(&mut fixture, 0.020, Vec::new());
    let before = step(&mut fixture, 0.020, Vec::new()).0;
    assert_stays_put(&mut fixture, before, end, 0.021);
}

#[test]
fn release_after_long_pause_does_not_coast() {
    let (mut fixture, end, before) = background_swipe(0.061);
    assert_stays_put(&mut fixture, before, end, 0.180);
}

#[test]
fn sparse_flick_coasts_if_no_stationary_frames_preceded_release() {
    let (mut fixture, end, before) = background_swipe(0.061);
    let release = step(&mut fixture, 0.061, finger(TouchPhase::End, 230.0)).0;
    assert_eq!(
        fixture.ctx.input(|i| i.pointer.velocity()),
        egui::Vec2::ZERO
    );
    assert!(end < before && before < release);
    assert!(step(&mut fixture, 0.017, Vec::new()).0 > release);

    step(&mut fixture, 0.017, finger(TouchPhase::Start, 178.0));
    step(&mut fixture, 0.017, finger(TouchPhase::Move, 181.0));
    let stopped = step(&mut fixture, 0.017, finger(TouchPhase::End, 181.0)).0;
    assert_eq!(stopped, step(&mut fixture, 0.017, Vec::new()).0);
}

#[test]
fn movement_after_a_pause_can_flick_in_the_new_direction() {
    let (mut fixture, end, _) = background_swipe(0.061);
    for _ in 0..3 {
        step(&mut fixture, 0.017, Vec::new());
    }
    for y in [220.0, 210.0, 200.0] {
        step(&mut fixture, 0.061, finger(TouchPhase::Move, y));
    }
    let release = step(&mut fixture, 0.061, finger(TouchPhase::End, 200.0)).0;
    assert_eq!(
        fixture.ctx.input(|i| i.pointer.velocity()),
        egui::Vec2::ZERO
    );
    let next = step(&mut fixture, 0.017, Vec::new()).0;
    assert!(end < next && next < release);
}
