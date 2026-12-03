//! A thread whose notification delivery is stalled shows one banner under its conversation
//! header and one icon on its own sidebar row, and nothing on any other thread. Both read the
//! one flag of the thread's summary, so a snapshot carries it to a window opened later and a
//! `ThreadChanged` event takes it away.
use super::history_refresh::replace_with_snapshot;
use super::*;
use crate::panes::lane_widgets::{DELIVERY_STALLED_BANNER_LABEL, DELIVERY_STALLED_ICON_LABEL};
use workbench_protocol::events::{EventEnvelope, UiEvent};
use workbench_protocol::ids::SubscriptionId;
use workbench_protocol::namespaces::workspace::WorkspaceEvent;

const STALLED: &str = "Refactor storage writer";
const OTHER: &str = "Fix login redirect";

fn choose(screen: &mut Screen, title: &str) {
    screen.harness.get_by_label(title).click();
    screen.settle();
    screen.harness.run_steps(2);
}

fn counts(screen: &Screen) -> (usize, usize) {
    let labelled = |label: &str| screen.harness.query_all_by_label(label).count();
    (
        labelled(DELIVERY_STALLED_BANNER_LABEL),
        labelled(DELIVERY_STALLED_ICON_LABEL),
    )
}

/// How many stalled icons sit on the line of the sidebar row titled `title`, right of its start.
fn icons_on_row_of(screen: &Screen, title: &str) -> usize {
    let row = screen.harness.get_by_label(title).rect();
    screen
        .harness
        .query_all_by_label(DELIVERY_STALLED_ICON_LABEL)
        .filter(|icon| {
            let rect = icon.rect();
            rect.center().y >= row.top()
                && rect.center().y <= row.bottom()
                && rect.left() >= row.left()
        })
        .count()
}

/// The window the way a client that connects after the failure starts: its snapshot already
/// has the stalled thread's summary with the flag set.
fn stalled_screen() -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    replace_with_snapshot(&screen, |cache| {
        cache
            .threads
            .get_mut("thr-2")
            .expect("the fixture thread")
            .lane_delivery_scan_stalled = true;
    });
    screen.settle();
    screen
}

#[test]
fn the_banner_is_on_the_stalled_thread_and_the_icon_on_its_row_whatever_is_selected() {
    let mut screen = stalled_screen();

    choose(&mut screen, STALLED);
    screen.harness.get_by_label(&format!("Thread: {STALLED}"));
    assert_eq!(
        counts(&screen),
        (1, 1),
        "banner on it, icon on its row only"
    );
    assert_eq!(icons_on_row_of(&screen, STALLED), 1);
    assert_eq!(icons_on_row_of(&screen, OTHER), 0);

    choose(&mut screen, OTHER);
    screen.harness.get_by_label(&format!("Thread: {OTHER}"));
    assert_eq!(
        counts(&screen),
        (0, 1),
        "no banner elsewhere, the row keeps its icon"
    );
    assert_eq!(icons_on_row_of(&screen, STALLED), 1);
    assert_eq!(icons_on_row_of(&screen, OTHER), 0);
}

#[test]
fn a_thread_changed_event_that_clears_the_flag_removes_both_marks() {
    let mut screen = stalled_screen();
    choose(&mut screen, STALLED);
    assert_eq!(counts(&screen), (1, 1));

    {
        let mut shared = screen.shared.lock().unwrap();
        let mut thread = shared.cache.threads["thr-2"].clone();
        thread.lane_delivery_scan_stalled = false;
        let cursor = shared.cache.cursor().unwrap();
        assert!(shared.cache.event(EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            cursor: EventCursor {
                sequence: Sequence(cursor.sequence.0 + 1),
                ..cursor
            },
            caused_by_request_id: None,
            event: UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }),
        }));
    }
    screen.settle();
    screen.harness.run_steps(2);
    assert_eq!(counts(&screen), (0, 0));

    choose(&mut screen, OTHER);
    assert_eq!(counts(&screen), (0, 0));
}
