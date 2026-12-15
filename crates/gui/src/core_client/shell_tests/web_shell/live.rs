use super::*;
use crate::core_client::connection::web::apply_live_event_for_test;
use workbench_protocol::{
    events::{EventCursor, EventEnvelope, UiEvent},
    ids::SubscriptionId,
    namespaces::ConversationEvent,
    wire::{InstanceEpoch, Sequence},
};

fn drawn_text(screen: &Screen, label: &str) -> Option<(egui::Rect, egui::Rect)> {
    fn find(shape: &egui::Shape, label: &str) -> Option<egui::Rect> {
        match shape {
            egui::Shape::Text(text) if text.galley.text().contains(label) => {
                Some(text.visual_bounding_rect())
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, label)),
            _ => None,
        }
    }
    screen
        .harness
        .output()
        .shapes
        .iter()
        .find_map(|clipped| find(&clipped.shape, label).map(|rect| (rect, clipped.clip_rect)))
}

fn followed_phone() -> Screen {
    const OLD: &str = "OldTail";
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    let mut screen = web_screen_from(egui::vec2(412.0, 915.0), web, |shared| {
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        let mut items: Vec<_> = (0..59)
            .map(|index| message(index, "user", &format!("Question {index}")))
            .collect();
        items.push(message(59, "assistant", OLD));
        shared.cache.history_page(
            "thr-1",
            Page {
                items,
                next_cursor: None,
                snapshot_revision: Revision(1),
            },
            false,
        );
    });
    screen
        .harness
        .input_mut()
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .unwrap()
        .native_pixels_per_point = Some(2.6);
    screen.settle();
    screen.harness.run();
    let ctx = screen.harness.ctx.clone();
    assert!(crate::core_client::web_shell::compact(&ctx));
    assert_eq!(ctx.viewport_rect().size(), egui::vec2(412.0, 915.0));
    assert_eq!(ctx.pixels_per_point(), 2.6);
    let (text, clip) = drawn_text(&screen, OLD).unwrap_or_else(|| {
        panic!(
            "the old end is not painted; AccessKit bounds: {:?}",
            screen
                .harness
                .query_by_label_contains(OLD)
                .map(|node| node.rect())
        )
    });
    assert!(clip.contains_rect(text), "{text:?} outside {clip:?}");
    screen
}

fn visible_on_first_paint(label: &str, change: ConversationEvent) {
    let mut screen = followed_phone();
    let ctx = screen.harness.ctx.clone();
    let epoch = InstanceEpoch(7);
    let cursor = |sequence| EventCursor {
        core_epoch: epoch,
        sequence: Sequence(sequence),
    };
    screen.shared.lock().unwrap().cache.at(cursor(1));
    assert!(drawn_text(&screen, label).is_none());
    let event = EventEnvelope {
        subscription_id: SubscriptionId::new("sub-1").unwrap(),
        cursor: cursor(2),
        caused_by_request_id: None,
        event: UiEvent::Conversation(change),
    };
    apply_live_event_for_test(&screen.shared, &ctx, event);
    assert_eq!(
        screen.shared.lock().unwrap().cache.cursor(),
        Some(cursor(2))
    );
    let before = ctx.cumulative_frame_nr();
    // Do not run another frame to bring the tail into view: this is the first paint.
    screen.harness.step();
    assert_eq!(ctx.cumulative_frame_nr(), before + 1);
    let (text, clip) = drawn_text(&screen, label)
        .unwrap_or_else(|| panic!("{label:?} is absent from the event's frame"));
    assert!(
        clip.contains_rect(text),
        "{label:?} is clipped: {text:?} outside {clip:?}"
    );
}

#[test]
fn a_lone_tool_commit_is_visible_on_the_first_mobile_paint() {
    const LABEL: &str = "ToolTail";
    visible_on_first_paint(
        LABEL,
        ConversationEvent::MessageCommitted {
            message: message(60, "tool", LABEL),
        },
    );
}

#[test]
fn a_lone_composing_preview_is_visible_on_the_first_mobile_paint() {
    const LABEL: &str = "PreviewTail";
    visible_on_first_paint(
        LABEL,
        ConversationEvent::ComposingChanged {
            thread: ThreadId::new("thr-1").unwrap(),
            run: RunId::new("run-1").unwrap(),
            preview: Some(reply_preview(LABEL)),
        },
    );
}
