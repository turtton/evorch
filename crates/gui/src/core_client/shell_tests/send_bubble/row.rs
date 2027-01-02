//! Which place draws the words of a sent message as the reply, its receipt and its row arrive:
//! exactly one in every frame. Each step is one thing the core says followed by one frame, and
//! the deadline of a bubble is judged on a clock the test sets.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::json;
use web_time::Instant;
use workbench_protocol::ids::SubmissionId;
use workbench_protocol::views::InputReceipt;

use super::super::history_refresh::replace_with_snapshot;
use super::*;

const WORDS: &str = "zebra crossing words";
const NOT_SHOWN: &str = "Sent — not shown yet";
const WIDE: egui::Vec2 = egui::vec2(1440.0, 900.0);

fn before() -> Duration {
    Duration::from_secs(29)
}

fn after() -> Duration {
    Duration::from_secs(31)
}

/// Where a frame draws the words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum At {
    Row,
    Queue,
    /// The pending row of an accepted message.
    Bubble,
    /// The input of the composer.
    Composer,
}

/// A message just sent from the composer, on a clock that stands still.
struct Sent {
    screen: Screen,
    thread: String,
    submission: String,
    accepted: Instant,
}

fn screen_of(web: bool, size: egui::Vec2) -> Screen {
    let mut screen = screen_from(
        size,
        super::super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.runs.remove("run-1");
            shared.cache.approvals.clear();
            shared.cache.questions.clear();
            if web {
                shared.web_outbox.activate();
            }
        },
    );
    screen.settle();
    screen
}

fn send(mut screen: Screen, thread: String) -> Sent {
    let accepted = Instant::now();
    screen.harness.state_mut().clock_at = Some(accepted);
    type_message(&mut screen, WORDS);
    click_frame(&mut screen, "Send");
    screen.harness.run_steps(2);
    queued_now(&mut screen);
    let submission = submission(&screen);
    Sent {
        screen,
        thread,
        submission,
        accepted,
    }
}

/// A follow-up of thr-1.
fn follow_up(web: bool, size: egui::Vec2) -> Sent {
    send(screen_of(web, size), "thr-1".into())
}

/// The first message of a new conversation.
fn first_message(web: bool, size: egui::Vec2) -> Sent {
    let mut screen = screen_of(web, size);
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    send(screen, thread)
}

impl Sent {
    /// The core's reply that it took the message in, as the connection records it.
    fn reply(&self) {
        let mut shared = self.screen.shared.lock().unwrap();
        shared.web_outbox.accepted(&self.submission, self.accepted);
        shared.sending.remove(&self.thread);
        // The connection takes a new conversation off its screen in the same step.
        shared
            .new_conversations
            .retain(|_, new| new.as_str() != self.thread);
    }

    fn receipt(&self, state: &str, preview: bool) {
        let mut value = json!({
            "submission_id": self.submission, "thread": self.thread, "run": "run-1",
            "state": state, "revision": "1",
            "sent_by": {"actor": "human", "surface": "desktop", "client_id": "c-1"},
        });
        if preview {
            value["preview"] = json!({
                "text": WORDS, "truncated": false, "image_count": 0, "attachment_count": 0,
            });
        }
        self.screen
            .shared
            .lock()
            .unwrap()
            .cache
            .merge_receipt(view::<InputReceipt>(value));
    }

    /// The committed row of the message, its words inline or in a body not read yet.
    fn committed(&self, inline: bool) -> CommittedMessage {
        let mut row = message(1, "user", WORDS);
        row.thread = ThreadId::new(self.thread.as_str()).unwrap();
        row.submission_id = Some(SubmissionId::new(self.submission.clone()).unwrap());
        if !inline {
            row.content = view(
                json!({"type": "body", "payload": {"body_id": "long", "total_bytes": "2048"}}),
            );
        }
        row
    }

    fn row(&self, inline: bool) {
        let row = self.committed(inline);
        self.screen
            .shared
            .lock()
            .unwrap()
            .cache
            .history
            .entry(self.thread.clone())
            .or_default()
            .push(row);
    }

    fn body_read(&self) {
        self.screen
            .shared
            .lock()
            .unwrap()
            .cache
            .bodies
            .insert("long".into(), WORDS.into());
    }

    fn clock(&mut self, since_accept: Duration) {
        self.screen.harness.state_mut().clock_at = Some(self.accepted + since_accept);
    }

    /// One frame, and where it drew the words.
    fn frame(&mut self) -> Vec<At> {
        self.screen.harness.step();
        drawn_at(&self.screen)
    }

    fn entries(&self) -> usize {
        self.screen
            .shared
            .lock()
            .unwrap()
            .web_outbox
            .entries()
            .len()
    }

    fn accepted_at(&self) -> Option<Instant> {
        self.screen.shared.lock().unwrap().web_outbox.entries()[0].accepted_at
    }
}

fn texts(shape: &egui::Shape, clip: egui::Rect, found: &mut Vec<egui::Pos2>) {
    match shape {
        egui::Shape::Text(text) if text.galley.text().contains(WORDS) => {
            let rect = text.visual_bounding_rect();
            if clip.intersects(rect) {
                found.push(rect.center());
            }
        }
        egui::Shape::Vec(shapes) => {
            for shape in shapes {
                texts(shape, clip, found);
            }
        }
        _ => {}
    }
}

/// Where the last frame painted the words, one entry per painting.
fn drawn_at(screen: &Screen) -> Vec<At> {
    let mut found = Vec::new();
    for clipped in &screen.harness.output().shapes {
        texts(&clipped.shape, clipped.clip_rect, &mut found);
    }
    let band = layout_probe::rect(&screen.harness.ctx, layout_probe::Slot::Band);
    // The group of a pending row has no rectangle of its own: the label of its words stands for
    // it.
    let bubbles: Vec<_> = screen
        .harness
        .query_all_by_label(BUBBLE)
        .flat_map(|bubble| {
            bubble
                .query_all_by_label(&format!("You: {WORDS}"))
                .map(|words| words.rect())
                .collect::<Vec<_>>()
        })
        .collect();
    let composer = screen
        .harness
        .query_by_label("Message")
        .map(|input| input.rect());
    found
        .into_iter()
        .map(|at| {
            if band.is_some_and(|band| band.contains(at)) {
                At::Queue
            } else if composer.is_some_and(|composer| composer.contains(at)) {
                At::Composer
            } else if bubbles.iter().any(|bubble| bubble.contains(at)) {
                At::Bubble
            } else {
                At::Row
            }
        })
        .collect()
}

fn has(screen: &Screen, label: &str) -> bool {
    screen.harness.query_all_by_label(label).next().is_some()
}

#[test]
fn reply_then_queue_then_delivery_then_row_shows_the_words_once_in_every_frame() {
    let mut sent = follow_up(false, WIDE);
    assert_eq!(drawn_at(&sent.screen), [At::Composer]);
    sent.reply();
    assert_eq!(sent.frame(), [At::Bubble]);
    sent.receipt("accepted", true);
    assert_eq!(sent.frame(), [At::Queue]);
    sent.receipt("delivered", true);
    assert_eq!(sent.frame(), [At::Bubble]);
    sent.row(true);
    assert_eq!(sent.frame(), [At::Row]);
    assert_eq!(sent.entries(), 0);
    assert_eq!(sent.frame(), [At::Row]);
}

// Given: a queued follow-up whose row arrives while it is still queued, inline or in a body
//        that is read later
// Then: the queue keeps the words until the row draws them, and its line keeps its buttons
#[test]
fn a_row_that_arrives_while_queued_takes_the_words_from_the_queue() {
    for inline in [true, false] {
        let mut sent = follow_up(false, WIDE);
        sent.reply();
        assert_eq!(sent.frame(), [At::Bubble]);
        sent.receipt("accepted", true);
        assert_eq!(sent.frame(), [At::Queue]);
        sent.row(inline);
        if !inline {
            assert_eq!(sent.frame(), [At::Queue]);
            assert_eq!(sent.entries(), 1);
            sent.body_read();
        }
        assert_eq!(sent.frame(), [At::Row], "inline: {inline}");
        assert!(has(&sent.screen, "Withdraw"));
        assert_eq!(sent.entries(), 0);
        sent.receipt("delivered", true);
        assert_eq!(sent.frame(), [At::Row]);
        assert!(!has(&sent.screen, "Withdraw"));
    }
}

// Given: a follow-up on its way
// When: its receipt arrives before the reply
// Then: the queue draws the words and the composer stays locked without them; the reply ends
//       the lock
#[test]
fn a_receipt_ahead_of_the_reply_keeps_the_words_in_the_queue_until_the_row() {
    for web in [false, true] {
        let mut sent = follow_up(web, WIDE);
        sent.receipt("accepted", true);
        assert_eq!(sent.frame(), [At::Queue], "web {web}");
        assert_eq!(sent.entries(), 1);
        assert!(composer_locked(&sent.screen));
        assert_eq!(composer_text(&sent.screen), "");
        let edit = sent.screen.harness.get_by_label("Edit");
        assert!(edit.accesskit_node().is_disabled(), "web {web}");
        sent.reply();
        assert_eq!(sent.frame(), [At::Queue], "web {web}");
        assert!(!composer_locked(&sent.screen));
        sent.row(true);
        assert_eq!(sent.frame(), [At::Row], "web {web}");
        assert_eq!(sent.entries(), 0);
    }
}

#[test]
fn a_row_ahead_of_the_reply_takes_the_words_from_the_locked_composer() {
    for (web, inline) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut sent = follow_up(web, WIDE);
        sent.row(inline);
        let (waiting, answered) = if inline {
            (At::Row, At::Row)
        } else {
            (At::Composer, At::Bubble)
        };
        let case = format!("web {web}, inline {inline}");
        assert_eq!(sent.frame(), [waiting], "{case}");
        assert_eq!(sent.entries(), 1);
        assert!(composer_locked(&sent.screen));
        sent.reply();
        assert_eq!(sent.frame(), [answered], "{case}");
        assert!(!composer_locked(&sent.screen));
        if !inline {
            assert_eq!(sent.entries(), 1);
            sent.body_read();
            assert_eq!(sent.frame(), [At::Row], "{case}");
        }
        assert_eq!(sent.entries(), 0);
    }
}

// Given: an accepted message whose long row arrives after the queue no longer holds its words
// Then: the bubble holds them until the body of the row is read
#[test]
fn a_long_row_without_a_queue_line_leaves_the_words_in_the_bubble_until_read() {
    for (state, preview) in [("accepted", false), ("delivered", true)] {
        let mut sent = follow_up(false, WIDE);
        sent.reply();
        sent.receipt(state, preview);
        sent.row(false);
        assert_eq!(sent.frame(), [At::Bubble], "{state}");
        sent.body_read();
        assert_eq!(sent.frame(), [At::Row], "{state}");
        assert_eq!(sent.entries(), 0);
    }
}

#[test]
fn a_dropped_message_without_a_preview_stays_in_the_bubble() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    sent.receipt("dropped", false);
    assert_eq!(sent.frame(), [At::Bubble]);
    assert_eq!(sent.entries(), 1);
}

#[test]
fn a_withdrawn_message_leaves_no_bubble() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    sent.receipt("accepted", true);
    assert_eq!(sent.frame(), [At::Queue]);
    sent.receipt("withdrawn", true);
    assert_eq!(sent.frame(), []);
    assert_eq!(sent.entries(), 0);
}

/// Makes the first pass of the next frame a discarded one, and records at the end of every pass
/// whether it was discarded and how many messages still wait.
fn discard_next_first_pass(sent: &Sent) -> Arc<Mutex<Vec<(bool, usize)>>> {
    let armed = Arc::new(AtomicBool::new(true));
    let passes = Arc::new(Mutex::new(Vec::new()));
    sent.screen.harness.ctx.on_begin_pass(
        "discard-once",
        Arc::new(move |ui| {
            if ui.ctx().current_pass_index() == 0 && armed.swap(false, Ordering::SeqCst) {
                ui.ctx().request_discard("a pass that is not shown");
            }
        }),
    );
    let (record, shared) = (passes.clone(), sent.screen.shared.clone());
    sent.screen.harness.ctx.on_end_pass(
        "record-entries",
        Arc::new(move |ui| {
            let entries = shared.lock().unwrap().web_outbox.entries().len();
            record
                .lock()
                .unwrap()
                .push((ui.ctx().will_discard(), entries));
        }),
    );
    passes
}

#[test]
fn a_row_drawn_in_a_discarded_pass_keeps_the_bubble_until_a_shown_one() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    assert_eq!(sent.frame(), [At::Bubble]);
    sent.row(true);
    let passes = discard_next_first_pass(&sent);
    assert_eq!(sent.frame(), [At::Row]);
    assert_eq!(passes.lock().unwrap()[..2], [(true, 1), (false, 0)]);
}

// Given: an accepted message whose withdrawal is seen in a pass that is discarded, and then a new
//        cut that does not hold its receipt
// Then: the bubble left in that pass and never comes back
#[test]
fn a_withdrawal_seen_in_a_discarded_pass_ends_the_bubble_at_once() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    sent.receipt("accepted", true);
    assert_eq!(sent.frame(), [At::Queue]);
    sent.receipt("withdrawn", true);
    let passes = discard_next_first_pass(&sent);
    assert_eq!(sent.frame(), []);
    assert_eq!(passes.lock().unwrap()[0], (true, 0));
    replace_with_snapshot(&sent.screen, |_| {});
    assert_eq!(sent.frame(), []);
    assert_eq!(sent.entries(), 0);
}

/// Shows an earlier row, then replaces the cut: the old one is held until the first page of the
/// new one is read.
fn hold_the_cut(sent: &mut Sent, old: Vec<CommittedMessage>) {
    sent.screen
        .shared
        .lock()
        .unwrap()
        .cache
        .history
        .insert(sent.thread.clone(), old);
    sent.screen.harness.run_steps(2);
    replace_with_snapshot(&sent.screen, |_| {});
}

/// The first page of the new cut: the row of the message.
fn first_page(sent: &Sent, inline: bool) {
    let row = sent.committed(inline);
    sent.screen.shared.lock().unwrap().cache.history_page(
        &sent.thread,
        Page {
            items: vec![row],
            next_cursor: None,
            snapshot_revision: Revision(1),
        },
        false,
    );
}

#[test]
fn a_row_only_in_the_live_cut_leaves_the_bubble_while_the_old_one_is_held() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    hold_the_cut(&mut sent, vec![message(0, "assistant", "an earlier reply")]);
    sent.row(true);
    assert_eq!(sent.frame(), [At::Bubble]);
    assert!(has(&sent.screen, "an earlier reply"));
    assert_eq!(sent.entries(), 1);
    first_page(&sent, true);
    assert_eq!(sent.frame(), [At::Row]);
    assert_eq!(sent.entries(), 0);
}

// Given: a held cut that has the row of the message but not its long body
// Then: the queue line or the bubble holds the words, until the live cut draws the row
#[test]
fn a_held_row_without_its_body_leaves_the_words_where_they_were() {
    for (preview, held_at) in [(true, At::Queue), (false, At::Bubble)] {
        for read in [true, false] {
            let mut sent = follow_up(false, WIDE);
            sent.reply();
            let old = vec![sent.committed(false)];
            hold_the_cut(&mut sent, old);
            sent.receipt("accepted", preview);
            assert_eq!(sent.frame(), [held_at]);
            if read {
                sent.body_read();
            }
            first_page(&sent, false);
            let live = if read { At::Row } else { held_at };
            assert_eq!(sent.frame(), [live], "preview {preview}, read {read}");
            assert_eq!(sent.entries(), usize::from(!read));
        }
    }
}

// Given: the first message of a new conversation, whose screen draws no transcript and no queue
// When: its receipt or its row arrives before the reply
// Then: the locked composer keeps the words until the core takes them in; then the conversation
//       is shown and one place there draws them
#[test]
fn the_new_conversation_keeps_the_words_in_its_composer_until_the_core_takes_them_in() {
    for web in [false, true] {
        for row_first in [false, true] {
            let mut sent = first_message(web, WIDE);
            if row_first {
                sent.row(true);
            } else {
                sent.receipt("accepted", true);
            }
            assert_eq!(sent.frame(), [At::Composer], "web {web}, row {row_first}");
            assert!(composer_locked(&sent.screen));
            assert!(!has(&sent.screen, "Withdraw"));
            sent.reply();
            let drawn = sent.frame();
            assert_eq!(drawn.len(), 1, "web {web}, row {row_first}: {drawn:?}");
            assert_ne!(drawn, [At::Composer]);
            assert_eq!(has(&sent.screen, "Withdraw"), !row_first);
            assert_eq!(sent.entries(), usize::from(!row_first));
        }
    }
}

// Given: an accepted message of which no row comes
// Then: after thirty seconds, and not before, a text-only notice above the composer says so; the
//       pending row stays as it was, and the notice is not dimmed while disconnected
#[test]
fn a_notice_above_the_composer_says_after_thirty_seconds_that_the_row_is_not_shown() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    sent.clock(before());
    assert_eq!(sent.frame(), [At::Bubble]);
    assert!(!has(&sent.screen, NOT_SHOWN));

    sent.clock(after());
    assert_eq!(sent.frame(), [At::Bubble]);
    let notice = sent.screen.harness.get_by_label(NOT_SHOWN).rect();
    let composer = layout_probe::rect(&sent.screen.harness.ctx, layout_probe::Slot::Composer)
        .expect("the composer was drawn");
    assert!(notice.bottom() <= composer.top(), "{notice:?} {composer:?}");
    assert!(!has(&sent.screen, "Dismiss"));
    let connected = text_colour(&sent.screen, NOT_SHOWN);
    sent.screen.shared.lock().unwrap().connected = false;
    sent.screen.harness.run_steps(2);
    assert_eq!(text_colour(&sent.screen, NOT_SHOWN), connected);
    assert!(queued_now(&mut sent.screen).is_empty(), "nothing is resent");
}

#[test]
fn an_overdue_bubble_still_gives_way_to_its_row() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    sent.clock(after());
    assert_eq!(sent.frame(), [At::Bubble]);
    sent.row(true);
    assert_eq!(sent.frame(), [At::Row]);
    assert_eq!(sent.entries(), 0);
}

// Given: an accepted message hidden behind its queue line until just before the deadline
// When: the next frame, past the deadline, no longer has the line
// Then: that frame says the row is not shown; the deadline never moved
#[test]
fn a_bubble_hidden_across_its_deadline_is_overdue_in_its_first_frame() {
    for web in [false, true] {
        let mut sent = follow_up(web, WIDE);
        if web {
            // A Resend under way is over once the core takes the message in.
            let request = RequestId::new("r-1").unwrap();
            let mut shared = sent.screen.shared.lock().unwrap();
            shared.web_outbox.unconfirmed("thr-1", &request);
            shared.web_outbox.resending(&request, true, None);
        }
        sent.reply();
        sent.receipt("accepted", true);
        sent.clock(before());
        assert_eq!(sent.frame(), [At::Queue], "web {web}");
        assert!(!has(&sent.screen, NOT_SHOWN));
        sent.receipt("delivered", true);
        sent.clock(after());
        assert_eq!(sent.frame(), [At::Bubble], "web {web}");
        assert!(has(&sent.screen, NOT_SHOWN));
        assert_eq!(sent.accepted_at(), Some(sent.accepted));
        assert!(!has(&sent.screen, "Dismiss"));
    }
}

// Given: an accepted message whose receipt is first seen already withdrawn
// Then: neither a bubble nor a queue line stays
#[test]
fn a_message_first_seen_withdrawn_leaves_neither_bubble_nor_queue_line() {
    let mut sent = follow_up(false, WIDE);
    sent.reply();
    assert_eq!(sent.frame(), [At::Bubble]);
    sent.receipt("withdrawn", false);
    assert_eq!(sent.frame(), []);
    assert_eq!(sent.entries(), 0);
    assert_eq!(sent.frame(), []);
    assert!(!has(&sent.screen, "Withdraw"));
}

// Given: the Web, where the reply now arrives ahead of the receipt and the row
// Then: every frame draws the words in exactly one place
#[test]
fn on_the_web_a_reply_ahead_of_the_receipt_and_row_shows_the_words_once_in_every_frame() {
    let mut sent = follow_up(true, WIDE);
    assert_eq!(drawn_at(&sent.screen).len(), 1);
    sent.reply();
    assert_eq!(sent.frame().len(), 1, "after the reply");
    sent.receipt("accepted", true);
    assert_eq!(sent.frame().len(), 1, "with the receipt");
    sent.receipt("delivered", true);
    assert_eq!(sent.frame().len(), 1, "delivered");
    sent.row(true);
    assert_eq!(sent.frame(), [At::Row]);
    assert_eq!(sent.entries(), 0);
}
