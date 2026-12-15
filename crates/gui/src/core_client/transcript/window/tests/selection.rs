use super::*;
use egui::{Event, Modifiers, OutputCommand, PointerButton, Shape, text::CCursor};

fn message(index: u64) -> workbench_protocol::views::CommittedMessage {
    committed("r", index, "assistant", &format!("Reply number {index}"))
}

fn pointer_at(frame: &egui::FullOutput, label: &str, character: usize) -> Pos2 {
    visible_at(frame, label, character).unwrap_or_else(|| panic!("{label} is not visible"))
}

fn visible_at(frame: &egui::FullOutput, label: &str, character: usize) -> Option<Pos2> {
    frame
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            Shape::Text(text) if text.galley.text() == label => {
                let pos = text.pos
                    + text
                        .galley
                        .pos_from_cursor(CCursor::new(character))
                        .center()
                        .to_vec2();
                clipped.clip_rect.contains(pos).then_some(pos)
            }
            _ => None,
        })
}

fn copied(output: &egui::FullOutput) -> Option<&str> {
    output
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            OutputCommand::CopyText(text) => Some(text.as_str()),
            _ => None,
        })
}

fn draw(fixture: &mut Fixture, events: Vec<Event>) -> egui::FullOutput {
    fixture.draw(None, 1.0, false, None, events).1
}

fn followed() -> (Fixture, egui::FullOutput) {
    let mut fixture = Fixture::windowed(history((0..24).map(message).collect()));
    draw(&mut fixture, vec![]);
    let frame = draw(&mut fixture, vec![]);
    pointer_at(&frame, "Reply number 23", 0);
    (fixture, frame)
}

fn button(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

#[test]
fn native_selection_does_not_extend_into_another_message_when_the_end_grows() {
    select_with_new_messages(1, false);
}

#[test]
fn native_selection_does_not_disappear_when_the_end_grows_beyond_the_view() {
    select_with_new_messages(24, false);
}

#[test]
fn native_selection_waiting_to_be_copied_does_not_disappear_on_new_messages() {
    select_with_new_messages(24, true);
}

fn start_drag(fixture: &mut Fixture, frame: &egui::FullOutput) -> (Pos2, Pos2) {
    let start = pointer_at(frame, "Reply number 20", 6);
    let end = pointer_at(frame, "Reply number 20", 12);
    for events in [
        vec![Event::PointerMoved(start)],
        vec![button(start, true)],
        vec![Event::PointerMoved(end)],
        vec![],
    ] {
        draw(fixture, events);
    }
    (start, end)
}

fn select_with_new_messages(added: u64, released: bool) {
    let (mut fixture, frame) = followed();
    let (_, end) = start_drag(&mut fixture, &frame);
    if released {
        draw(&mut fixture, vec![button(end, false)]);
    }
    assert_eq!(
        copied(&draw(&mut fixture, vec![Event::Copy])),
        Some("number")
    );

    fixture
        .cache
        .seed_history("thr", (0..24 + added).map(message).collect());
    draw(&mut fixture, vec![]);
    draw(&mut fixture, vec![]);
    if !released {
        draw(&mut fixture, vec![button(end, false)]);
    }
    let frame = draw(&mut fixture, vec![Event::Copy]);
    assert_eq!(copied(&frame), Some("number"), "after {added} new messages");
}

fn escape() -> Event {
    Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn append(fixture: &mut Fixture, message: workbench_protocol::views::CommittedMessage) {
    let mut history = fixture.cache.history["thr"].clone();
    history.push(message);
    fixture.cache.seed_history("thr", history);
}

fn assert_following(fixture: &mut Fixture, index: u64) {
    append(fixture, message(index));
    draw(fixture, vec![]);
    let frame = draw(fixture, vec![]);
    pointer_at(&frame, &format!("Reply number {index}"), 0);
}

#[test]
fn cancelling_a_selection_restores_follow_end() {
    let (mut fixture, frame) = followed();
    let (_, end) = start_drag(&mut fixture, &frame);
    draw(&mut fixture, vec![button(end, false)]);
    fixture
        .cache
        .seed_history("thr", (0..48).map(message).collect());
    assert_eq!(
        copied(&draw(&mut fixture, vec![Event::Copy])),
        Some("number")
    );
    draw(&mut fixture, vec![escape()]);
    assert_following(&mut fixture, 48);
    assert_following(&mut fixture, 49);
}

#[test]
fn returning_to_a_transcript_after_its_selection_was_hidden_restores_follow_end() {
    let (mut fixture, frame) = followed();
    let (_, end) = start_drag(&mut fixture, &frame);
    draw(&mut fixture, vec![button(end, false)]);
    fixture
        .cache
        .seed_history("thr", (0..48).map(message).collect());
    assert_eq!(
        copied(&draw(&mut fixture, vec![Event::Copy])),
        Some("number")
    );
    for _ in 0..3 {
        fixture
            .ctx
            .run_ui(RawInput::default(), |ui| {
                ui.label("Another tab");
            })
            .textures_delta
            .clear();
    }
    assert_following(&mut fixture, 48);
    assert_following(&mut fixture, 49);
}

#[test]
fn releasing_a_drag_back_at_its_start_restores_follow_end() {
    let (mut fixture, frame) = followed();
    let (start, _) = start_drag(&mut fixture, &frame);
    fixture
        .cache
        .seed_history("thr", (0..48).map(message).collect());
    draw(&mut fixture, vec![Event::PointerMoved(start)]);
    draw(&mut fixture, vec![button(start, false)]);
    assert_following(&mut fixture, 48);
    assert_following(&mut fixture, 49);
}

#[test]
fn releasing_a_long_press_without_selecting_restores_follow_end() {
    let (mut fixture, frame) = followed();
    let point = pointer_at(&frame, "Reply number 20", 6);
    fixture.time = Some(1.0);
    draw(&mut fixture, vec![Event::PointerMoved(point)]);
    draw(&mut fixture, vec![button(point, true)]);
    fixture.time = Some(2.0);
    draw(&mut fixture, vec![]);
    fixture.time = Some(3.0);
    draw(&mut fixture, vec![button(point, false)]);
    assert_following(&mut fixture, 24);
    assert_following(&mut fixture, 25);
}

#[test]
fn scrolling_away_with_a_selection_leaves_the_view_above_the_end_after_escape() {
    let (mut fixture, frame) = followed();
    let (_, end) = start_drag(&mut fixture, &frame);
    draw(&mut fixture, vec![button(end, false)]);
    draw(
        &mut fixture,
        vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, 240.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
            source: egui::MouseWheelSource::Wheel,
        }],
    );
    draw(&mut fixture, vec![escape()]);
    append(&mut fixture, message(24));
    let frame = draw(&mut fixture, vec![]);
    assert!(visible_at(&frame, "Reply number 24", 0).is_none());
}

#[test]
fn a_selection_can_start_in_the_same_frame_that_the_end_grows() {
    let (mut fixture, frame) = followed();
    let start = pointer_at(&frame, "Reply number 20", 6);
    let end = pointer_at(&frame, "Reply number 20", 12);
    draw(&mut fixture, vec![Event::PointerMoved(start)]);
    fixture
        .cache
        .seed_history("thr", (0..48).map(message).collect());
    draw(&mut fixture, vec![button(start, true)]);
    draw(&mut fixture, vec![Event::PointerMoved(end)]);
    draw(&mut fixture, vec![button(end, false)]);
    assert_eq!(
        copied(&draw(&mut fixture, vec![Event::Copy])),
        Some("number")
    );
}

#[test]
fn expanding_a_tool_card_does_not_turn_off_follow_end() {
    let tool = tool_row(
        "r",
        8,
        serde_json::json!({}),
        inline(&"result\n".repeat(80)),
    );
    let mut fixture = Fixture::windowed(history((0..8).map(message).chain([tool]).collect()));
    draw(&mut fixture, vec![]);
    let frame = draw(&mut fixture, vec![]);
    let point = pointer_at(&frame, "summary 8", 2);
    let before = frame
        .shapes
        .iter()
        .any(|shape| matches!(&shape.shape, Shape::Text(text) if text.galley.text() == "Output"));
    assert!(!before, "tool is collapsed");
    for event in [
        Event::PointerMoved(point),
        button(point, true),
        button(point, false),
    ] {
        draw(&mut fixture, vec![event]);
    }
    let frame = draw(&mut fixture, vec![]);
    pointer_at(&frame, "Output", 0);
    append(
        &mut fixture,
        committed("another-run", 9, "assistant", "New reply after tool"),
    );
    draw(&mut fixture, vec![]);
    let frame = draw(&mut fixture, vec![]);
    pointer_at(&frame, "New reply after tool", 0);
}

#[test]
fn a_plain_click_in_transcript_text_does_not_hold_the_view_on_new_messages() {
    let (mut fixture, frame) = followed();
    let point = pointer_at(&frame, "Reply number 20", 6);
    for event in [
        Event::PointerMoved(point),
        button(point, true),
        button(point, false),
    ] {
        draw(&mut fixture, vec![event]);
    }
    fixture
        .cache
        .seed_history("thr", (0..48).map(message).collect());
    draw(&mut fixture, vec![]);
    let frame = draw(&mut fixture, vec![]);
    pointer_at(&frame, "Reply number 47", 0);
}
