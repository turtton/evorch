//! Typing into the composer in the frames in which the followed transcript grows (issue #1766):
//! such a frame is laid out again to show the end, and the pass drawn again gets no input.
use workbench_protocol::{
    events::{EventCursor, EventEnvelope, UiEvent},
    ids::SubscriptionId,
    namespaces::ConversationEvent,
    views::{RunPhase, ThreadState},
};

use super::*;
use crate::core_client::transcript::take_frame_totals;

const HISTORY_ROWS: u64 = 600;
const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);

/// A running thr-1 with a long history, shown at its end.
pub(super) fn busy_screen() -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(SIZE, local, |shared| {
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        shared.cache.seed_history(
            "thr-1",
            (0..HISTORY_ROWS)
                .map(|index| match index % 4 {
                    0 => message(index, "user", &format!("Please inspect item {index}.")),
                    1 => message(index, "tool", &format!("exit code: 0\nresult {index}")),
                    _ => message(index, "assistant", &format!("Completed item {index}.")),
                })
                .collect(),
        );
        shared.cache.threads.get_mut("thr-1").unwrap().state = ThreadState::Running;
        shared.cache.runs.get_mut("run-1").unwrap().phase = RunPhase::Running;
        shared
            .cache
            .at(view(json!({"core_epoch": "1", "sequence": "1"})));
    });
    screen.settle();
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(3);
    screen
}

/// The commit of the assistant reply `index` of run-1, through the event that brings it.
pub(super) fn commit_reply(shared: &mut Shared, index: u64) {
    let last = shared.cache.cursor().expect("busy_screen set the cursor");
    let reply = message(
        index,
        "assistant",
        &format!("Reply {index}, with a second line.\n\nAnd a second paragraph."),
    );
    assert!(shared.cache.event(EventEnvelope {
        subscription_id: SubscriptionId::new("sub").unwrap(),
        cursor: EventCursor {
            sequence: Sequence(last.sequence.0 + 1),
            ..last
        },
        caused_by_request_id: None,
        event: UiEvent::Conversation(ConversationEvent::MessageCommitted { message: reply }),
    }));
}

/// The change of step `step`: a committed row and a longer composing reply by turns.
fn change(screen: &Screen, step: u64, preview: &mut String) {
    let mut shared = screen.shared.lock().unwrap();
    if step.is_multiple_of(2) {
        commit_reply(&mut shared, HISTORY_ROWS + step);
    } else {
        preview.push_str(&format!("Composed paragraph {step}.\n\n"));
        shared.cache.replace_composing(
            ThreadId::new("thr-1").unwrap(),
            RunId::new("run-1").unwrap(),
            Some(reply_preview(preview)),
        );
    }
}

// Given: a long followed transcript of a running thread, with the composer focused
// When: a character arrives in the same frame as a committed row or a longer composing reply,
//       and in one last frame as a narrower window
// Then: each changing frame lays the transcript out again to show the end, the draft is
//       exactly what was typed, and the composer keeps the focus
#[test]
fn typing_while_the_transcript_grows_loses_and_repeats_nothing() {
    let mut screen = busy_screen();
    let mut typed = String::new();
    let mut preview = String::new();
    take_frame_totals(&screen.harness.ctx);

    for (step, key) in ('a'..='o').enumerate() {
        change(&screen, step as u64, &mut preview);
        screen.harness.event(egui::Event::Text(key.to_string()));
        screen.harness.step();
        typed.push(key);

        let totals = take_frame_totals(&screen.harness.ctx);
        assert!(
            totals.passes >= 2,
            "step {step}: {} transcript passes, the frame was not laid out again",
            totals.passes
        );
        assert_eq!(screen.draft("thr-1"), typed, "step {step}");
        assert!(
            screen.harness.get_by_label("Message").is_focused(),
            "step {step}"
        );
    }

    change(&screen, 15, &mut preview);
    screen.harness.set_size(egui::vec2(1100.0, SIZE.y));
    screen.harness.event(egui::Event::Text("p".to_owned()));
    screen.harness.step();
    typed.push('p');
    assert_eq!(screen.draft("thr-1"), typed);
}
