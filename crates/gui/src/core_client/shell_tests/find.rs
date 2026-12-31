//! Ctrl+F in the open conversation: the bar, what it marks and counts, where it moves, what it
//! reads and what it leaves alone. The text searched is what the transcript draws, so each
//! case is driven through the window.
use egui::{Key, Modifiers};
use egui_kittest::kittest::Queryable;
use workbench_protocol::commands::Command;
use workbench_protocol::ids::PageCursor;
use workbench_protocol::namespaces::ExecutionCommand;

use super::*;
use crate::core_client::find::{self, QUERY_LABEL};
use crate::core_client::transcript::message_key;

const SIZE: egui::Vec2 = egui::vec2(1440.0, 900.0);

/// thr-1 with `messages` as its newest page, and nothing waiting on the person (so the
/// transcript holds only them).
fn thread_of(messages: Vec<CommittedMessage>) -> Screen {
    screen_with_cache(messages, |_| ())
}

fn screen_with_cache(
    messages: Vec<CommittedMessage>,
    patch: impl FnOnce(&mut super::super::cache::Cache),
) -> Screen {
    let local = super::super::local::LocalPanes::new(
        Arc::new(crate::diff::FixtureDiffSource::empty()),
        None,
    );
    let mut screen = screen_from(SIZE, local, |shared| {
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        shared.cache.history.insert("thr-1".into(), messages);
        patch(&mut shared.cache);
    });
    screen.settle();
    screen
}

/// The modifiers the window reports for the find chord: Ctrl, where egui also sets `command`.
fn ctrl() -> Modifiers {
    Modifiers {
        ctrl: true,
        command: true,
        ..Modifiers::NONE
    }
}

/// The modifiers the window reports for the find chord on macOS: Cmd.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cmd() -> Modifiers {
    Modifiers {
        mac_cmd: true,
        command: true,
        ..Modifiers::NONE
    }
}

fn open(screen: &mut Screen) {
    open_with(screen, ctrl());
}

fn open_with(screen: &mut Screen, modifiers: Modifiers) {
    screen.harness.key_press_modifiers(modifiers, Key::F);
    screen.harness.run_steps(3);
}

fn type_query(screen: &mut Screen, text: &str) {
    screen.harness.get_by_label(QUERY_LABEL).type_text(text);
    screen.harness.run_steps(4);
}

fn press(screen: &mut Screen, modifiers: Modifiers, key: Key) {
    screen.harness.key_press_modifiers(modifiers, key);
    screen.harness.run_steps(4);
}

fn enter(screen: &mut Screen) {
    press(screen, Modifiers::NONE, Key::Enter);
}

fn shift_enter(screen: &mut Screen) {
    press(screen, Modifiers::SHIFT, Key::Enter);
}

fn find(screen: &Screen) -> &find::Find {
    &screen.harness.state().conversation.find
}

/// Frames until the window is quiet, then the actions sent meanwhile.
fn frames(screen: &mut Screen) -> Vec<Action> {
    screen.harness.run_steps(4);
    screen.settle()
}

fn older_reads(sent: &[Action]) -> usize {
    sent.iter()
        .filter(|action| matches!(action, Action::History(_, None, true)))
        .count()
}

fn key_of(index: u64) -> String {
    message_key(&message(index, "user", ""))
}

/// The text of the marks drawn current, and of all the marks, in drawing order.
fn marked(screen: &Screen) -> (Vec<(String, String)>, Vec<String>) {
    let drawn = find(screen).drawn();
    let current = drawn
        .iter()
        .filter(|mark| mark.current)
        .map(|mark| (mark.message.clone(), mark.text.clone()))
        .collect();
    (
        current,
        drawn.iter().map(|mark| mark.text.clone()).collect(),
    )
}

/// What the last frame painted with the find colors: (text, is the current hit).
fn painted(screen: &Screen) -> Vec<(String, bool)> {
    fn collect(shape: &egui::epaint::Shape, out: &mut Vec<(String, bool)>) {
        match shape {
            egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
            egui::epaint::Shape::Text(text) => {
                let job = &text.galley.job;
                for section in &job.sections {
                    let background = section.format.background;
                    let current = background == find::current_fill();
                    if current || background == find::other_fill() {
                        let range = usize::from(section.byte_range.start)
                            ..usize::from(section.byte_range.end);
                        out.push((job.text[range].to_owned(), current));
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &screen.harness.output().shapes {
        collect(&clipped.shape, &mut out);
    }
    out
}

fn window() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)
}

fn long_thread(count: u64, with: &[(u64, &str)]) -> Vec<CommittedMessage> {
    (0..count)
        .map(|index| {
            let extra = with
                .iter()
                .find(|(at, _)| *at == index)
                .map_or(String::new(), |(_, text)| format!(" {text}"));
            message(
                index,
                "assistant",
                &format!(
                    "entry-{index:02} says hello{extra}\n\nand a second line for entry {index}"
                ),
            )
        })
        .collect()
}

// Given: a user message with three hits of "foo" in one line (with other capitals), and a
//        reply with a hit in bold and one in plain text
// When: Ctrl+F opens the bar and "foo" is typed
// Then: all five are counted and painted, one of them as the current hit, in the order drawn
#[test]
fn every_hit_in_a_line_is_counted_and_painted_and_one_stands_out() {
    let mut screen = thread_of(vec![
        message(0, "user", "Foo bar foo. FOO!"),
        message(1, "assistant", "A **foo** in bold, and more foo."),
    ]);
    open(&mut screen);
    assert!(find(&screen).is_open());
    type_query(&mut screen, "foo");

    assert_eq!(find(&screen).position(), Some((1, 5)));
    let (current, all) = marked(&screen);
    assert_eq!(all, ["Foo", "foo", "FOO", "foo", "foo"]);
    assert_eq!(current, [(key_of(0), "Foo".to_owned())]);
    let painted = painted(&screen);
    assert_eq!(
        painted,
        [
            ("Foo".into(), true),
            ("foo".into(), false),
            ("FOO".into(), false),
            ("foo".into(), false),
            ("foo".into(), false),
        ]
    );
    screen.harness.get_by_label("1/5");
}

// Given: a conversation without the text typed
// When: it is typed, then Enter and Shift+Enter are pressed
// Then: nothing is marked, "No matches" is said, and nothing moves or is sent
#[test]
fn a_text_that_is_not_there_has_no_hits_and_no_effect() {
    let mut screen = thread_of(vec![
        message(0, "user", "hello"),
        message(1, "assistant", "hi"),
    ]);
    open(&mut screen);
    type_query(&mut screen, "zzz");
    assert_eq!(find(&screen).count(), 0);
    assert!(painted(&screen).is_empty());
    screen.harness.get_by_label("No matches");
    enter(&mut screen);
    shift_enter(&mut screen);
    assert_eq!(find(&screen).position(), None);
    assert!(frames(&mut screen).is_empty());
}

// Given: hits in three messages, the middle one with two
// When: Enter is pressed past the last hit, and Shift+Enter before the first
// Then: the current hit follows the order drawn and wraps at both ends, each time the one
//       painted as current
#[test]
fn enter_and_shift_enter_step_through_the_hits_and_wrap() {
    let mut screen = thread_of(vec![
        message(0, "user", "alpha needle"),
        message(1, "assistant", "needle beta needle"),
        message(2, "user", "needle"),
    ]);
    open(&mut screen);
    type_query(&mut screen, "needle");
    let current = |screen: &Screen| marked(screen).0;
    assert_eq!(find(&screen).position(), Some((1, 4)));
    assert_eq!(current(&screen), [(key_of(0), "needle".to_owned())]);

    let mut visited = Vec::new();
    for _ in 0..4 {
        enter(&mut screen);
        visited.push((
            find(&screen).position().unwrap().0,
            current(&screen)[0].0.clone(),
        ));
    }
    assert_eq!(
        visited,
        [
            (2, key_of(1)),
            (3, key_of(1)),
            (4, key_of(2)),
            (1, key_of(0)),
        ],
        "forward wraps to the first"
    );
    shift_enter(&mut screen);
    assert_eq!(find(&screen).position(), Some((4, 4)));
    assert_eq!(current(&screen), [(key_of(2), "needle".to_owned())]);
    shift_enter(&mut screen);
    assert_eq!(find(&screen).position(), Some((3, 4)));
    assert_eq!(
        painted(&screen)
            .iter()
            .filter(|(_, current)| *current)
            .count(),
        1
    );
}

// Given: a long conversation whose first hit is far above the view, which follows the end,
//        and whose second is near the end
// When: the text is typed, then Enter moves to the second, and the view is scrolled away
// Then: the current hit is scrolled into view each time, with its mark; and a view the person
//       moved is not pulled back to it
#[test]
fn the_current_hit_is_scrolled_into_view_and_the_view_is_then_left_alone() {
    let mut screen = thread_of(long_thread(
        30,
        &[(2, "with a rare-top-token"), (28, "with a rare-top-token")],
    ));
    screen.harness.run_steps(4);
    let hit_rects = |screen: &Screen| -> Vec<egui::Rect> {
        screen
            .harness
            .query_all_by_label("rare-top-token")
            .map(|node| node.rect())
            .collect()
    };
    let top = screen.harness.get_by_label_contains("entry-02").rect();
    assert!(
        !window().contains_rect(top),
        "the first entry is above the view: {top:?}"
    );

    open(&mut screen);
    type_query(&mut screen, "rare-top-token");
    assert_eq!(find(&screen).position(), Some((1, 2)));
    let rects = hit_rects(&screen);
    assert_eq!(rects.len(), 2, "both hits are drawn as marks");
    assert!(
        window().contains_rect(rects[0]),
        "the first hit is scrolled to: {:?}",
        rects[0]
    );
    assert!(find(&screen).drawn().iter().any(|mark| mark.current));

    enter(&mut screen);
    assert_eq!(find(&screen).position(), Some((2, 2)));
    let rects = hit_rects(&screen);
    assert!(
        window().contains_rect(rects[1]),
        "the second hit is scrolled to: {:?}",
        rects[1]
    );

    // The person scrolls to the start of the conversation: the marks stay, the view stays.
    screen
        .harness
        .get_by_label_contains("entry-00")
        .scroll_to_me();
    screen.harness.run_steps(6);
    let first = screen.harness.get_by_label_contains("entry-00").rect();
    assert!(window().contains_rect(first), "{first:?}");
    assert_eq!(
        painted(&screen),
        [("rare-top-token".to_owned(), false)],
        "the hit that is in view keeps its mark, the other is not drawn"
    );
}

// Given: a hit inside a long fenced code block, below the visible part of the block
// Then: the view goes to the line of the hit, not just to the block
#[test]
fn a_hit_deep_in_a_code_block_is_scrolled_to() {
    let code: String = (0..120)
        .map(|line| format!("let value_{line} = {line};\n"))
        .collect();
    let mut screen = thread_of(vec![
        message(0, "assistant", &format!("```\n{code}```")),
        message(1, "user", "after the code"),
    ]);
    screen.harness.run_steps(4);
    open(&mut screen);
    type_query(&mut screen, "value_100 ");
    assert_eq!(find(&screen).position(), Some((1, 1)));
    screen.harness.run_steps(6);
    let (current, _) = marked(&screen);
    assert_eq!(current[0].1, "value_100 ");
    let galley = screen
        .harness
        .output()
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::epaint::Shape::Text(text) if text.galley.text().contains("value_100") => {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("the code block is drawn");
    let row = galley
        .galley
        .rows
        .iter()
        .find(|row| row.text().contains("value_100"))
        .expect("the row of the hit");
    let y = galley.pos.y + row.rect().center().y;
    assert!(
        (0.0..SIZE.y).contains(&y),
        "the row of the hit is on screen: {y}"
    );
}

/// The height on screen of the line the current hit is on, from what the last frame painted.
fn current_mark_y(screen: &Screen) -> Option<f32> {
    fn search(shape: &egui::epaint::Shape, found: &mut Option<f32>) {
        match shape {
            egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|s| search(s, found)),
            egui::epaint::Shape::Text(text) => {
                let job = &text.galley.job;
                for section in &job.sections {
                    if section.format.background == find::current_fill() {
                        let chars = job.text[..usize::from(section.byte_range.start)]
                            .chars()
                            .count();
                        let rect = text.galley.pos_from_cursor(egui::text::CCursor::new(chars));
                        *found = Some(text.pos.y + rect.center().y);
                    }
                }
            }
            _ => {}
        }
    }
    let mut found = None;
    for clipped in &screen.harness.output().shapes {
        search(&clipped.shape, &mut found);
    }
    found
}

/// Whether `y` is in the part of the window the transcript is drawn in.
fn in_transcript(screen: &mut Screen, y: f32) -> bool {
    let composer = screen.harness.get_by_label("Message").rect().top();
    (0.0..composer).contains(&y)
}

// Given: one long user message, taller than the view, with a hit near its start and one near
//        its end
// When: the text is typed, Enter moves to the second hit, and Shift+Enter back
// Then: the line of the current hit is on screen each time: the view goes to the hit inside the
//       message, not to the middle of the message
#[test]
fn a_hit_deep_in_one_long_user_message_is_scrolled_to() {
    let body: String = (0..160)
        .map(|line| match line {
            3 => "line 3 has the needle\n".to_owned(),
            150 => "line 150 has the needle\n".to_owned(),
            _ => format!("line {line} is only filler\n"),
        })
        .collect();
    let mut screen = thread_of(vec![
        message(0, "user", &body),
        message(1, "assistant", "done"),
    ]);
    screen.harness.run_steps(4);
    open(&mut screen);
    type_query(&mut screen, "needle");
    assert_eq!(find(&screen).position(), Some((1, 2)));
    screen.harness.run_steps(6);
    let first = current_mark_y(&screen).expect("the current hit is painted");
    assert!(in_transcript(&mut screen, first), "the first hit: {first}");

    enter(&mut screen);
    screen.harness.run_steps(6);
    assert_eq!(find(&screen).position(), Some((2, 2)));
    let second = current_mark_y(&screen).expect("the current hit is painted");
    assert!(
        in_transcript(&mut screen, second),
        "the second hit: {second}"
    );

    shift_enter(&mut screen);
    screen.harness.run_steps(6);
    assert_eq!(find(&screen).position(), Some((1, 2)));
    let back = current_mark_y(&screen).expect("the current hit is painted");
    assert!(
        in_transcript(&mut screen, back),
        "back at the first: {back}"
    );
}

// Given: a long conversation with an older page, whose only hit is near the top of what is read
// When: the text is typed, the bar is closed, the view goes to the end, and Ctrl+F opens the bar
//       again (it keeps the text); then the person scrolls up, and Enter is pressed at the hit
// Then: the search scrolls to the hit but reads no older page by itself, as with the first
//       search; scrolling by the person reads one, and so does Enter on the last hit
#[test]
fn scrolling_to_a_hit_near_the_top_does_not_read_older_pages_by_itself() {
    let mut screen = screen_with_cache(long_thread(30, &[(2, "with a rare-top-token")]), |cache| {
        cache
            .older
            .insert("thr-1".into(), Some(PageCursor::new("c1").unwrap()));
    });
    screen.harness.run_steps(4);
    assert_eq!(older_reads(&frames(&mut screen)), 0);

    open(&mut screen);
    type_query(&mut screen, "rare-top-token");
    let typed = frames(&mut screen);
    assert_eq!(find(&screen).position(), Some((1, 1)));
    let near_top = screen.harness.get_by_label_contains("entry-00").rect();
    assert!(
        window().contains_rect(near_top),
        "the oldest row read is in view, so the older row above it is: {near_top:?}"
    );
    assert_eq!(
        older_reads(&typed),
        0,
        "the hit is scrolled to, nothing is read"
    );

    press(&mut screen, Modifiers::NONE, Key::Escape);
    screen
        .harness
        .get_by_label_contains("entry-29")
        .scroll_to_me();
    screen.harness.run_steps(6);
    assert_eq!(older_reads(&frames(&mut screen)), 0);
    open(&mut screen);
    let reopened = frames(&mut screen);
    assert_eq!(find(&screen).position(), Some((1, 1)));
    assert!(
        window().contains_rect(screen.harness.get_by_label_contains("entry-00").rect()),
        "the first hit is scrolled to again"
    );
    assert_eq!(
        older_reads(&reopened),
        0,
        "opening the bar again reads no older page"
    );

    let at = screen
        .harness
        .get_by_label_contains("entry-00")
        .rect()
        .center();
    screen.harness.event(egui::Event::PointerMoved(at));
    screen.harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, 40.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Modifiers::NONE,
    });
    screen.harness.run_steps(4);
    assert_eq!(
        older_reads(&frames(&mut screen)),
        1,
        "the person scrolling near the top reads the older page, as before"
    );
}

// Given: a search that scrolled to a hit near the top, and Esc, and the view back at the end
// When: the person drags the scroll bar (which lies outside the content) up to the start
// Then: the older page is read: the search's hold ends with the person's own scrolling, also by
//       the bar
#[test]
fn dragging_the_scroll_bar_to_the_top_after_a_search_reads_older_pages() {
    let mut screen = screen_with_cache(long_thread(30, &[(2, "with a rare-top-token")]), |cache| {
        cache
            .older
            .insert("thr-1".into(), Some(PageCursor::new("c1").unwrap()));
    });
    screen.harness.run_steps(4);
    open(&mut screen);
    type_query(&mut screen, "rare-top-token");
    assert_eq!(older_reads(&frames(&mut screen)), 0);
    press(&mut screen, Modifiers::NONE, Key::Escape);
    screen
        .harness
        .get_by_label_contains("entry-29")
        .scroll_to_me();
    screen.harness.run_steps(6);
    assert_eq!(
        older_reads(&frames(&mut screen)),
        0,
        "the search's hold stays"
    );

    let bar = screen
        .harness
        .query_all_by_role(egui::accesskit::Role::ScrollBar)
        .map(|node| node.rect())
        .find(|rect| rect.height() > rect.width())
        .expect("the transcript's scroll bar");
    let x = bar.center().x;
    let grip = egui::pos2(x, bar.bottom() - 10.0);
    screen.harness.event(egui::Event::PointerMoved(grip));
    screen.harness.run_steps(2);
    screen.harness.event(egui::Event::PointerButton {
        pos: grip,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    screen.harness.run_steps(2);
    let mut reads = 0;
    for step in 1..=10 {
        let y = grip.y + (bar.top() + 2.0 - grip.y) * step as f32 / 10.0;
        screen
            .harness
            .event(egui::Event::PointerMoved(egui::pos2(x, y)));
        screen.harness.run_steps(2);
        reads += older_reads(&screen.settle());
    }
    screen.harness.event(egui::Event::PointerButton {
        pos: egui::pos2(x, bar.top() + 2.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    reads += older_reads(&frames(&mut screen));
    assert!(
        window().contains_rect(screen.harness.get_by_label_contains("entry-00").rect()),
        "the bar took the view to the start"
    );
    assert_eq!(reads, 1, "the older page is read once the person scrolls");
}

// Given: a reply that is being composed, with a hit in the preview shown
// When: the text is typed, the preview grows with another hit, and then the reply is committed
// Then: the hits in the preview are counted and painted; the commit does not count them twice
#[test]
fn a_reply_being_composed_is_searched_and_not_counted_twice_once_committed() {
    let thread = ThreadId::new("thr-1").unwrap();
    let run = RunId::new("run-1").unwrap();
    let mut screen = screen_with_cache(vec![message(0, "user", "write the answer")], |cache| {
        cache.composing.replace(
            ThreadId::new("thr-1").unwrap(),
            RunId::new("run-1").unwrap(),
            Some(reply_preview("drafting a needle")),
        );
    });
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Composing…");
    open(&mut screen);
    type_query(&mut screen, "needle");
    assert_eq!(find(&screen).position(), Some((1, 1)));
    assert_eq!(painted(&screen), [("needle".to_owned(), true)]);

    screen.shared.lock().unwrap().cache.composing.replace(
        thread.clone(),
        run.clone(),
        Some(reply_preview("drafting a needle, and another needle")),
    );
    frames(&mut screen);
    assert_eq!(find(&screen).count(), 2);
    assert_eq!(painted(&screen).len(), 2);

    {
        let mut shared = screen.shared.lock().unwrap();
        shared.cache.composing.replace(thread, run, None);
        shared.cache.history.get_mut("thr-1").unwrap().push(message(
            1,
            "assistant",
            "drafting a needle, and another needle",
        ));
    }
    frames(&mut screen);
    assert!(screen.harness.query_by_label("Composing…").is_none());
    assert_eq!(
        find(&screen).count(),
        2,
        "the committed reply is the same two hits"
    );
    assert_eq!(painted(&screen).len(), 2);
}

// Given: a reply whose body could not be read, and an older page
// When: the text is typed and Enter is pressed
// Then: the older page is read: a body that failed is not on its way, so it does not hold the
//       search back
#[test]
fn a_body_that_failed_to_read_does_not_stop_the_search_reading_older_pages() {
    let body: CommittedMessage = view(json!({
        "thread": "thr-1", "run": "run-1", "index": "30", "role": "assistant",
        "content": {"type": "body", "payload": {"body_id": "body-1", "total_bytes": "2048"}},
    }));
    let mut thread = long_thread(30, &[]);
    thread.push(body);
    let mut screen = screen_with_cache(thread, |cache| {
        cache
            .older
            .insert("thr-1".into(), Some(PageCursor::new("c1").unwrap()));
        cache.body_failed("body-1");
    });
    screen.harness.run_steps(4);
    open(&mut screen);
    type_query(&mut screen, "ancient");
    assert!(!find(&screen).scope().in_flight);
    enter(&mut screen);
    assert_eq!(older_reads(&frames(&mut screen)), 1);
}

// Given: a long conversation with an older page that holds the only hit, and the bar open
// When: Ctrl+F is pressed and the text typed, then Enter is pressed
// Then: opening and typing read nothing; the count says nothing is found yet; Enter reads the
//       older page once; when it arrives the hit is counted, painted and scrolled to
#[test]
fn an_older_page_is_read_when_the_search_goes_on_and_its_hit_is_counted() {
    let mut screen = screen_with_cache(long_thread(30, &[]), |cache| {
        cache
            .older
            .insert("thr-1".into(), Some(PageCursor::new("c1").unwrap()));
    });
    screen.harness.run_steps(4);
    let before = frames(&mut screen);
    assert_eq!(older_reads(&before), 0, "the older row is out of view");

    open(&mut screen);
    type_query(&mut screen, "ancient");
    let opened = frames(&mut screen);
    assert_eq!(older_reads(&opened), 0, "typing reads nothing");
    assert!(
        !opened
            .iter()
            .any(|action| matches!(action, Action::History(..) | Action::Body(_))),
        "nothing is read to search"
    );
    assert_eq!(find(&screen).count(), 0);
    screen.harness.get_by_label("No matches yet");

    enter(&mut screen);
    let sent = frames(&mut screen);
    assert_eq!(older_reads(&sent), 1);
    assert!(find(&screen).scope().in_flight);
    assert_eq!(older_reads(&frames(&mut screen)), 0, "one at a time");

    let page = Page {
        items: vec![message(100, "user", "an ancient question")]
            .into_iter()
            .map(|mut message| {
                message.run = RunId::new("run-0").unwrap();
                message.index = workbench_protocol::wire::Sequence(0);
                message
            })
            .collect(),
        next_cursor: None,
        snapshot_revision: Revision(1),
    };
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .history_page("thr-1", page, true);
    frames(&mut screen);
    assert_eq!(find(&screen).position(), Some((1, 1)));
    screen.harness.get_by_label("1/1");
    let (current, _) = marked(&screen);
    assert_eq!(current[0].1, "ancient");
    let rect = screen
        .harness
        .get_by_label("You: an ancient question")
        .rect();
    assert!(window().contains_rect(rect), "{rect:?}");
}

// Given: older pages without the text, more than one search reads
// When: Enter is pressed, and pressed again
// Then: each Enter reads a few pages and stops, with the count saying more could be read
#[test]
fn a_search_reads_a_bounded_number_of_pages_each_time_it_goes_on() {
    let mut screen = screen_with_cache(long_thread(30, &[]), |cache| {
        cache
            .older
            .insert("thr-1".into(), Some(PageCursor::new("c0").unwrap()));
    });
    screen.harness.run_steps(4);
    open(&mut screen);
    type_query(&mut screen, "nowhere");

    let mut serial = 0u64;
    let mut read_all = |screen: &mut Screen| -> usize {
        let mut reads = 0;
        for _ in 0..40 {
            let sent = frames(screen);
            let asked = older_reads(&sent);
            if asked == 0 {
                break;
            }
            reads += asked;
            serial += 1;
            let page = Page {
                items: vec![{
                    let mut message = message(0, "user", "plain text");
                    message.run = RunId::new(format!("run-old-{serial}")).unwrap();
                    message
                }],
                next_cursor: Some(PageCursor::new(format!("c{serial}")).unwrap()),
                snapshot_revision: Revision(1),
            };
            screen
                .shared
                .lock()
                .unwrap()
                .cache
                .history_page("thr-1", page, true);
        }
        reads
    };
    enter(&mut screen);
    let first = read_all(&mut screen);
    assert_eq!(first, 6, "one Enter reads a bounded number of pages");
    assert!(find(&screen).scope().older);
    screen.harness.get_by_label("No matches yet");
    enter(&mut screen);
    assert_eq!(
        read_all(&mut screen),
        6,
        "and the next Enter reads that many more"
    );
}

// Given: a reply whose body is not read yet, and a hit in it
// When: the text is typed, and then the body arrives
// Then: the body's text is not searched before; the count and the mark appear once it is drawn
#[test]
fn a_late_body_is_counted_once_it_is_drawn() {
    let body: CommittedMessage = view(json!({
        "thread": "thr-1", "run": "run-1", "index": "1", "role": "assistant",
        "content": {"type": "body", "payload": {"body_id": "body-1", "total_bytes": "2048"}},
    }));
    let mut screen = thread_of(vec![message(0, "user", "plain question"), body]);
    open(&mut screen);
    type_query(&mut screen, "lateword");
    assert_eq!(find(&screen).count(), 0);
    screen.harness.get_by_label("No matches yet");

    screen.shared.lock().unwrap().cache.bodies.insert(
        "body-1".into(),
        "a long answer with a lateword in it and another lateword".into(),
    );
    frames(&mut screen);
    assert_eq!(find(&screen).position(), Some((1, 2)));
    assert_eq!(marked(&screen).1, ["lateword", "lateword"]);
}

// Given: a reply whose body is not read yet, and no hit anywhere
// When: Enter is pressed, and the body arrives with a hit
// Then: the search waits for the body, then lands on its hit
#[test]
fn enter_waits_for_a_body_in_flight_and_lands_on_its_hit() {
    let body: CommittedMessage = view(json!({
        "thread": "thr-1", "run": "run-1", "index": "1", "role": "assistant",
        "content": {"type": "body", "payload": {"body_id": "body-1", "total_bytes": "2048"}},
    }));
    let mut screen = thread_of(vec![message(0, "user", "plain question"), body]);
    open(&mut screen);
    type_query(&mut screen, "lateword");
    enter(&mut screen);
    assert_eq!(find(&screen).position(), None);
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .bodies
        .insert("body-1".into(), "the answer has a lateword".into());
    frames(&mut screen);
    assert_eq!(find(&screen).position(), Some((1, 1)));
    screen.harness.get_by_label("1/1");
}

// Given: a composer with a draft, in a thread whose run Esc would stop
// When: Ctrl+F opens the bar, a text is typed and Esc is pressed (with the cursor in the bar's
//       field, or back in the composer with the bar still on screen)
// Then: Esc only closes the bar: no command leaves, the draft is as typed, the cursor is back
//       in the composer; and Esc there stops the run again
fn esc_closes_the_bar_and_leaves_the_draft_and_the_running_chat_alone(from_composer: bool) {
    let mut screen = screen(SIZE);
    screen.settle();
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("Message")
        .type_text("keep this draft");
    screen.harness.run_steps(2);

    open(&mut screen);
    assert!(find(&screen).is_open());
    type_query(&mut screen, "redirect");
    assert!(find(&screen).count() > 0);
    if from_composer {
        screen.harness.get_by_label("Message").focus();
        screen.harness.run_steps(3);
        assert!(
            find(&screen).is_open(),
            "the bar stays while the cursor is elsewhere"
        );
        screen.harness.get_by_label(QUERY_LABEL);
    }
    press(&mut screen, Modifiers::NONE, Key::Escape);
    let sent = screen.settle();
    assert!(!find(&screen).is_open());
    assert!(screen.harness.query_by_label(QUERY_LABEL).is_none());
    assert!(
        !sent
            .iter()
            .any(|action| matches!(action, Action::Command { .. })),
        "nothing was sent: {}",
        sent.len()
    );
    assert_eq!(
        screen.shared.lock().unwrap().drafts["thr-1"].text,
        "keep this draft"
    );
    assert!(painted(&screen).is_empty());

    press(&mut screen, Modifiers::NONE, Key::Escape);
    let commands: Vec<_> = screen
        .settle()
        .into_iter()
        .filter_map(|action| match action {
            Action::Command { command, .. } => Some(command),
            _ => None,
        })
        .collect();
    assert!(
        matches!(
            commands.as_slice(),
            [Command::Execution(ExecutionCommand::StopChat(target))] if target.thread.as_str() == "thr-1"
        ),
        "the cursor was returned to the composer, where Esc stops the run: {commands:?}"
    );
}

#[test]
fn esc_in_the_bar_closes_it_and_leaves_the_draft_and_the_running_chat_alone() {
    esc_closes_the_bar_and_leaves_the_draft_and_the_running_chat_alone(false);
}

#[test]
fn esc_in_the_composer_closes_the_bar_instead_of_stopping_the_running_chat() {
    esc_closes_the_bar_and_leaves_the_draft_and_the_running_chat_alone(true);
}

// Given: the composer, where Enter sends, and the bar with a text typed in it
// When: Enter is pressed in the bar
// Then: it steps to the next hit and sends nothing
#[test]
fn enter_in_the_bar_does_not_send_the_draft() {
    let mut screen = screen(SIZE);
    screen.settle();
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Message").type_text("a draft");
    screen.harness.run_steps(2);
    open(&mut screen);
    type_query(&mut screen, "the");
    enter(&mut screen);
    let sent = screen.settle();
    assert!(
        !sent
            .iter()
            .any(|action| matches!(action, Action::Command { .. })),
        "{}",
        sent.len()
    );
    assert_eq!(
        screen.shared.lock().unwrap().drafts["thr-1"].text,
        "a draft"
    );
}

// Given: a conversion open in the bar's field
// When: Enter and Esc, which commit and cancel the conversion, are pressed
// Then: the bar neither steps nor closes
#[test]
fn keys_that_belong_to_a_conversion_do_not_step_or_close_the_bar() {
    let mut screen = thread_of(vec![
        message(0, "user", "one two"),
        message(1, "assistant", "two three two"),
    ]);
    open(&mut screen);
    type_query(&mut screen, "two");
    assert_eq!(find(&screen).position(), Some((1, 3)));
    screen
        .harness
        .event(egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "に".into(),
            active_range_chars: None,
        }));
    screen.harness.run_steps(1);
    enter(&mut screen);
    assert_eq!(
        find(&screen).position(),
        Some((1, 3)),
        "Enter commits the conversion"
    );
    press(&mut screen, Modifiers::NONE, Key::Escape);
    assert!(find(&screen).is_open(), "Esc cancels the conversion");
}

// Given: another modal, the theme picker, or the thread search, open
// When: Ctrl+F is pressed
// Then: the bar does not open over it
#[test]
fn ctrl_f_does_not_open_over_another_modal() {
    let mut screen = thread_of(vec![message(0, "user", "hello")]);
    screen.harness.state_mut().theme.open = true;
    screen.harness.run_steps(2);
    open(&mut screen);
    assert!(!find(&screen).is_open());
    screen.harness.state_mut().theme.open = false;
    screen.harness.run_steps(2);

    screen
        .harness
        .key_press_modifiers(Modifiers::COMMAND, Key::K);
    screen.harness.run_steps(3);
    assert!(screen.harness.state().thread_search.is_open());
    open(&mut screen);
    assert!(!find(&screen).is_open());
}

// Given: a terminal that has the keyboard
// When: Ctrl+F arrives as the window delivers it, through the input hook, and as a key press
// Then: the terminal takes the key (it is queued for the shell, egui never sees it), the bar does
//       not open; once the terminal lost the keyboard the bar opens
#[test]
fn ctrl_f_is_left_to_a_terminal_that_has_the_keyboard() {
    let project = tempfile::tempdir().unwrap();
    let mut screen = screen(SIZE);
    screen.settle_with(&super::local_panes::roots(
        vec![("proj-1", project.path().into())],
        Vec::new(),
    ));
    screen.open_panel("Terminal");
    screen.harness.get_by_label("Terminal").click();
    screen.harness.run_steps(3);
    assert!(screen.harness.state().local.terminals.focused);

    let mut raw = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::F,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: ctrl(),
        }],
        ..egui::RawInput::default()
    };
    screen.harness.state_mut().raw_input_hook(&mut raw);
    assert!(raw.events.is_empty(), "egui does not see the key");
    assert!(
        screen
            .harness
            .state()
            .local
            .terminals
            .pending_events
            .iter()
            .any(|event| matches!(
                event,
                egui::Event::Key { key: Key::F, pressed: true, modifiers, .. } if modifiers.command
            )),
        "the shell gets the key"
    );
    screen.harness.run_steps(3);
    assert!(!find(&screen).is_open(), "the terminal keeps its Ctrl+F");

    open(&mut screen);
    assert!(!find(&screen).is_open(), "also when the key reaches egui");
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(3);
    open(&mut screen);
    assert!(
        find(&screen).is_open(),
        "once the terminal lost the keyboard the bar opens"
    );
}

#[cfg(target_os = "linux")]
/// Serves the renderer until quiet, keeping the page input it was sent as (method, params).
fn serve_page(
    screen: &mut Screen,
    renderer: &mut english_panes::Renderer,
    inputs: &mut Vec<(String, serde_json::Value)>,
) {
    screen.run_preview(renderer);
    inputs.extend(
        renderer
            .inputs
            .drain(..)
            .filter(|(method, _)| method.starts_with("Input.")),
    );
}

// Given: a preview page that the person clicked, so that it has the keyboard
// When: Ctrl+F (and Cmd+F, as macOS reports it) is pressed
// Then: the key reaches the page as a raw key press of F with the Ctrl (or Meta) bit, and the bar
//       does not open; once the cursor is back in the composer the same key opens the bar
#[cfg(target_os = "linux")]
#[test]
fn ctrl_f_is_left_to_a_preview_page_that_has_the_keyboard() {
    let mut screen = screen(SIZE);
    english_panes::open_the_report(&mut screen);
    screen.browser_online(true);
    let mut renderer = english_panes::Renderer::default();
    let mut inputs = Vec::new();
    screen.harness.get_by_label("Open in View").click();
    serve_page(&mut screen, &mut renderer, &mut inputs);

    let toolbar = screen.harness.get_by_label("Capture").rect();
    let on_page = egui::pos2(toolbar.center().x, toolbar.bottom() + 120.0);
    screen.harness.event(egui::Event::PointerMoved(on_page));
    for pressed in [true, false] {
        screen.harness.event(egui::Event::PointerButton {
            pos: on_page,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        screen.harness.run_steps(2);
    }
    assert!(
        crate::core_client::features::browser::page_has_focus(&screen.harness.ctx),
        "a click on the page gives it the keyboard"
    );
    for (chord, bit) in [(ctrl(), 2), (cmd(), 4)] {
        inputs.clear();
        open_with(&mut screen, chord);
        serve_page(&mut screen, &mut renderer, &mut inputs);
        assert!(!find(&screen).is_open(), "the page keeps its find chord");
        assert!(
            inputs.iter().any(|(method, params)| {
                method == "Input.dispatchKeyEvent"
                    && params["type"] == "rawKeyDown"
                    && params["code"] == "KeyF"
                    && params["modifiers"] == bit
            }),
            "the page was sent the chord with its modifier bit {bit}: {inputs:?}"
        );
    }

    shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Conversation);
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(3);
    open_with(&mut screen, cmd());
    assert!(
        find(&screen).is_open(),
        "once the page lost the keyboard the bar opens"
    );
}

// Given: the bar open with hits, and another thread that is selected
// Then: the bar is closed, and nothing is marked in the other thread
#[test]
fn another_thread_does_not_keep_the_bar_or_its_hits() {
    let mut screen = thread_of(vec![message(0, "user", "hello hello")]);
    open(&mut screen);
    type_query(&mut screen, "hello");
    assert_eq!(find(&screen).count(), 2);
    screen.harness.state_mut().selected = Some(ThreadId::new("thr-2").unwrap());
    screen.harness.run_steps(4);
    assert!(!find(&screen).is_open());
    assert!(screen.harness.query_by_label(QUERY_LABEL).is_none());
    assert!(painted(&screen).is_empty());
}

/// Every kind of text a hit can be on. "needle" is in each part once.
fn text_of_every_kind() -> Vec<CommittedMessage> {
    vec![
        message(0, "user", "a user message with a needle"),
        message(
            1,
            "assistant",
            "plain needle and **bold needle**\n\n\
             > a muted needle in a quote\n\n\
             a [needle link](https://example.com) and `needle code`\n\n\
             ```rust\nlet needle = \"text\"; // comment\n```\n",
        ),
    ]
}

/// The text color and the background of each hit the last frame painted, in drawing order.
fn hit_colors(screen: &Screen) -> Vec<(egui::Color32, egui::Color32)> {
    fn collect(shape: &egui::epaint::Shape, out: &mut Vec<(egui::Color32, egui::Color32)>) {
        match shape {
            egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
            egui::epaint::Shape::Text(text) => {
                for section in &text.galley.job.sections {
                    let format = &section.format;
                    if [find::current_fill(), find::other_fill()].contains(&format.background) {
                        let color = match text.override_text_color {
                            Some(color) => color,
                            None if format.color == egui::Color32::PLACEHOLDER => {
                                text.fallback_color
                            }
                            None => format.color,
                        };
                        out.push((color, format.background));
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &screen.harness.output().shapes {
        collect(&clipped.shape, &mut out);
    }
    out
}

// Given: every preset, and a hit on normal, bold, quoted (muted), link, code and highlighted text
// When: each hit in turn is the current one
// Then: the text of every hit, current or not, reaches WCAG AA (4.5:1) on every ground and
//       semantic surface; the current fill stays apart from the others', and the others' from
//       the grounds a message is drawn on
#[test]
fn text_on_every_search_hit_reaches_aa_in_every_preset() {
    use crate::theme::style::tests::contrast_ratio;
    use crate::theme::style::{ThemePreset, install_preset, visuals_for};
    for preset in ThemePreset::ALL {
        let mut screen = thread_of(text_of_every_kind());
        install_preset(&screen.harness.ctx, preset);
        open(&mut screen);
        type_query(&mut screen, "needle");
        assert_eq!(find(&screen).count(), 7, "{preset:?}");
        let p = preset.palette();
        let drawn_on = [
            ("CANVAS", p.CANVAS),
            ("SURFACE", p.SURFACE),
            ("SURFACE_RAISED", p.SURFACE_RAISED),
        ];
        let grounds = [
            ("OVERLAY", p.OVERLAY),
            ("INPUT", p.INPUT),
            ("HOVER_ROW", p.HOVER_ROW),
            ("ACTIVE_ROW", p.ACTIVE_ROW),
            ("SELECTED_ROW", p.SELECTED_ROW),
            ("ERROR_SURFACE", p.ERROR_SURFACE),
            ("WARNING_SURFACE", p.WARNING_SURFACE),
            ("QUESTION_SURFACE", p.QUESTION_SURFACE),
            ("UNREAD_SURFACE", p.UNREAD_SURFACE),
            ("EXTERNAL_WORKING_SURFACE", p.EXTERNAL_WORKING_SURFACE),
        ]
        .into_iter()
        .chain(drawn_on);
        for current in 0..7 {
            assert_eq!(find(&screen).position(), Some((current + 1, 7)));
            let hits = hit_colors(&screen);
            assert_eq!(hits.len(), 7, "{preset:?}: every hit is painted");
            for (at, (color, fill)) in hits.into_iter().enumerate() {
                let is_current = fill == find::current_fill();
                assert_eq!(is_current, at == current, "{preset:?} hit {at}");
                for (ground, behind) in grounds.clone() {
                    let ratio = contrast_ratio(color, behind.blend(fill));
                    assert!(
                        ratio >= 4.5,
                        "{preset:?} hit {at} (current: {is_current}) on {ground}: {ratio}"
                    );
                }
            }
            enter(&mut screen);
        }
        for (ground, behind) in grounds {
            let other = behind.blend(find::other_fill());
            let ratio = contrast_ratio(behind.blend(find::current_fill()), other);
            assert!(ratio >= 2.0, "{preset:?} fills on {ground}: {ratio}");
        }
        for (ground, behind) in drawn_on {
            let ratio = contrast_ratio(behind.blend(find::other_fill()), behind);
            assert!(ratio >= 1.2, "{preset:?} hit on bare {ground}: {ratio}");
        }
        // The transcript finds the selected text by the exact selection fill.
        assert_ne!(find::other_fill(), visuals_for(preset).selection.bg_fill);
    }
}
