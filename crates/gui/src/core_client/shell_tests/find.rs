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

fn open(screen: &mut Screen) {
    screen
        .harness
        .key_press_modifiers(Modifiers::COMMAND, Key::F);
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
// When: Ctrl+F opens the bar, a text is typed and Esc is pressed
// Then: Esc only closes the bar: no command leaves, the draft is as typed, the cursor is back
//       in the composer; and Esc there stops the run again
#[test]
fn esc_closes_the_bar_and_leaves_the_draft_and_the_running_chat_alone() {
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

// Given: a terminal, or a page of the preview, with the keyboard
// When: Ctrl+F is pressed
// Then: the bar does not open, and the key is left in the input for them
#[test]
fn ctrl_f_is_left_to_a_terminal_and_a_page_that_has_the_keyboard() {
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
    open(&mut screen);
    assert!(!find(&screen).is_open(), "the terminal keeps its Ctrl+F");
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(3);
    open(&mut screen);
    assert!(
        find(&screen).is_open(),
        "once the terminal lost the keyboard the bar opens"
    );
    press(&mut screen, Modifiers::NONE, Key::Escape);
    assert!(!find(&screen).is_open());

    // A page: whatever has the keyboard is the one the preview named.
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    let ctx = screen.harness.ctx.clone();
    let focused = ctx
        .memory(|memory| memory.focused())
        .expect("a focused widget");
    ctx.data_mut(|data| {
        data.insert_temp(egui::Id::new("core-browser-page-focus"), focused);
    });
    open(&mut screen);
    assert!(!find(&screen).is_open());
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
