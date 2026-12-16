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
    fixture.time = Some(fixture.time.unwrap_or_default() + 1.0 / 60.0);
    fixture
        .draw(None, 2.6, false, None, events)
        .0
        .pass
        .unwrap()
        .origin
}

#[test]
fn coarse_web_transcript_coasts_stops_on_touch_and_follows_again_at_the_end() {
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
    let stopped = frame(&mut fixture, Vec::new());
    frame(&mut fixture, finger(TouchPhase::End, 178.0));
    assert_eq!(
        stopped,
        frame(&mut fixture, Vec::new()),
        "a tap must cancel the coast"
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
