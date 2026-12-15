use super::*;
use egui::{Event, Modifiers, OutputCommand, PointerButton, Shape, text::CCursor};

fn message(index: u64) -> workbench_protocol::views::CommittedMessage {
    committed("r", index, "assistant", &format!("Reply number {index}"))
}

fn pointer_at(frame: &egui::FullOutput, label: &str, character: usize) -> Pos2 {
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
        .unwrap_or_else(|| panic!("{label} is not visible"))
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

fn select_with_new_messages(added: u64, released: bool) {
    let (mut fixture, frame) = followed();
    let start = pointer_at(&frame, "Reply number 20", 6);
    let end = pointer_at(&frame, "Reply number 20", 12);
    for events in [
        vec![Event::PointerMoved(start)],
        vec![button(start, true)],
        vec![Event::PointerMoved(end)],
        vec![],
    ] {
        draw(&mut fixture, events);
    }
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
