//! The page's elements while a message is on its way: held from the moment it goes out, so that
//! nothing done in the locked time is an edit or a send, and dimmed only while disconnected.
use std::num::NonZeroUsize;

use super::*;
use crate::core_client::connection::test_paths;
use crate::core_client::shell::Effect;
use crate::core_client::web_shell::{outbox::Intent, sheet};

use super::super::super::composer::{apply_press, file};

const PASTE: &str = "composer-paste";
const FULL_SCREEN: &str = "Edit message full screen";

/// Types `words` and presses Send; the message that left.
fn send(screen: &mut Screen, dom: &FakeDom, words: &str) -> Action {
    dom.type_text(COMPOSER, words);
    screen.harness.run_steps(2);
    dom.press_button(COMPOSER_SEND);
    screen.harness.run_steps(3);
    screen.take_chat()
}

fn answer(screen: &mut Screen, sent: Action, answer: Answer) {
    deliver_action(&screen.shared, &screen.harness.ctx, sent, answer);
    screen.harness.run_steps(3);
}

/// The connection drops before the core answers `sent`.
fn lose(screen: &mut Screen, sent: Action) {
    let Action::Command { command, draft } = sent else {
        panic!("a command was expected");
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test_paths::lose_queued(
            &screen.shared,
            &screen.harness.ctx,
            command,
            draft,
        ));
    screen.harness.run_steps(3);
}

fn connected(screen: &mut Screen, connected: bool) {
    screen.shared.lock().unwrap().connected = connected;
    screen.harness.run_steps(3);
}

fn open(screen: &mut Screen, thread: &str) {
    screen
        .harness
        .state_mut()
        .web_shell_mut()
        .unwrap()
        .apply_hash(&format!("#/t/{thread}"));
    screen.settle();
    screen.harness.run_steps(2);
}

fn one_pass(screen: &Screen) {
    screen
        .harness
        .ctx
        .options_mut(|options| options.max_passes = NonZeroUsize::MIN);
}

fn commands(screen: &mut Screen) -> usize {
    std::iter::from_fn(|| screen.actions.try_recv().ok())
        .filter(|action| matches!(action, Action::Command { .. }))
        .count()
}

fn revision(screen: &Screen, thread: &str) -> u64 {
    screen
        .shared
        .lock()
        .unwrap()
        .drafts
        .get(thread)
        .map_or(0, |draft| draft.revision)
}

fn off(screen: &Screen, label: &str) -> bool {
    screen
        .harness
        .get_by_label_contains(label)
        .accesskit_node()
        .is_disabled()
}

// Given: words in the composer
// When: Send is pressed
// Then: the element, Send and Paste are off before the next frame, and what had started on the
//       element is to resolve into nothing
#[test]
fn the_page_is_held_before_the_next_frame() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.type_text(COMPOSER, "hello");
    screen.harness.run_steps(2);
    one_pass(&screen);
    let mount = dom.field(COMPOSER).unwrap().mount;
    dom.press_button(COMPOSER_SEND);
    screen.harness.step();
    let field = dom.field(COMPOSER).unwrap();
    assert!(field.read_only && field.mount > mount);
    let button = dom.button(COMPOSER_SEND).unwrap();
    assert!(button.busy && !button.enabled);
    assert!(!dom.button(PASTE).unwrap().enabled);
}

// Given: a sent message of a thread whose composer has a file
// When: text is typed into the element
// Then: the draft and its revision stay, and the controls around the composer are off
#[test]
fn a_held_composer_takes_no_input_and_its_controls_are_off() {
    let (mut screen, dom, _) = typing(DESKTOP);
    screen
        .shared
        .lock()
        .unwrap()
        .attachment_drafts
        .insert("thr-1".into(), vec![file("a", true, false)]);
    send(&mut screen, &dom, "hello");
    let before = revision(&screen, "thr-1");
    dom.type_text(COMPOSER, " more");
    screen.harness.run_steps(2);
    assert_eq!(screen.draft("thr-1"), "");
    assert_eq!(revision(&screen, "thr-1"), before);
    assert_locked(&dom, "hello");
    for label in ["Remove", "Role:"] {
        assert!(off(&screen, label), "{label}");
    }
}

// Given: a paste that has started when a message goes out
// When: it resolves while the message is on its way, or after the core accepted it
// Then: it lands nowhere; nothing is pasted or written into the locked element either
#[test]
fn a_paste_from_around_a_send_never_lands() {
    for after_the_answer in [false, true] {
        let (mut screen, dom, _) = typing(DESKTOP);
        dom.type_text(COMPOSER, "a");
        screen.harness.run_steps(2);
        dom.set_clipboard(" late");
        dom.press_paste_later(PASTE);
        dom.press_button(COMPOSER_SEND);
        screen.harness.run_steps(3);
        let sent = screen.take_chat();
        if !after_the_answer {
            dom.resolve_pastes();
            screen.harness.run_steps(2);
            assert_locked(&dom, "a");
        }
        dom.press_paste_later(PASTE);
        dom.press_button(PASTE);
        dom.set_value(COMPOSER, "script");
        screen.harness.run_steps(2);
        assert_eq!(screen.draft("thr-1"), "");
        answer(&mut screen, sent, Answer::Accept);
        dom.resolve_pastes();
        screen.harness.run_steps(3);
        assert_eq!(dom.value(COMPOSER), "", "after: {after_the_answer}");
        assert_eq!(screen.draft("thr-1"), "", "after: {after_the_answer}");
        assert!(!dom.field(COMPOSER).unwrap().read_only);
    }
}

// Given: a sent message
// When: the core accepts it before the next frame, and the element is still written
// Then: the next frame starts from the empty draft: the sent words do not come back
#[test]
fn an_answer_before_the_next_frame_brings_nothing_back() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.type_text(COMPOSER, "hello");
    screen.harness.run_steps(2);
    one_pass(&screen);
    dom.press_button(COMPOSER_SEND);
    screen.harness.step();
    let sent = screen.take_chat();
    deliver_action(&screen.shared, &screen.harness.ctx, sent, Answer::Accept);
    dom.set_value(COMPOSER, "hello");
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "");
    assert_eq!(dom.value(COMPOSER), "");
    assert!(!dom.field(COMPOSER).unwrap().read_only);
}

// Given: the first message of a new conversation on its way
// When: Ctrl+Enter is pressed, and again right as the core's refusal arrives
// Then: the words are back in an editable composer and no second message goes out
#[test]
fn a_submit_of_a_locked_composer_sends_nothing_after_a_refusal() {
    let (mut screen, dom, _, _, sent) = first_message_on_a_phone();
    assert_locked(&dom, "first words");
    dom.press_submit(COMPOSER);
    screen.harness.run_steps(2);
    deliver_action(
        &screen.shared,
        &screen.harness.ctx,
        sent,
        Answer::Refuse("nope"),
    );
    dom.press_submit(COMPOSER);
    screen.harness.run_steps(3);
    assert_eq!(dom.value(COMPOSER), "first words");
    assert!(!dom.field(COMPOSER).unwrap().read_only);
    assert_eq!(commands(&mut screen), 0);
}

// Given: a message on its way, with a submit and a paste left on the element
// When: another conversation is opened
// Then: its element takes input and holds nothing of the first one, which is still locked on
//       the way back
#[test]
fn switching_threads_carries_nothing_of_a_locked_composer_over() {
    let (mut screen, dom, _) = typing(PHONE);
    dom.type_text(COMPOSER, "hello");
    screen.harness.run_steps(2);
    dom.set_clipboard(" late");
    dom.press_paste_later(PASTE);
    dom.press_button(COMPOSER_SEND);
    screen.harness.run_steps(3);
    screen.take_chat();
    dom.press_submit(COMPOSER);
    open(&mut screen, "thr-2");
    dom.resolve_pastes();
    screen.harness.run_steps(3);
    assert!(!dom.field(COMPOSER).unwrap().read_only);
    assert_eq!(dom.value(COMPOSER), "");
    assert_eq!(screen.draft("thr-2"), "");
    assert_eq!(screen.sent_chats(), Vec::<String>::new());
    open(&mut screen, "thr-1");
    assert_locked(&dom, "hello");
}

// Given: a message on its way in a conversation whose run works, on a phone
// When: Stop run is chosen in the header's menu
// Then: one stop goes out
#[test]
fn the_header_stops_the_run_while_the_composer_is_locked() {
    let (mut screen, dom, _) = typing(PHONE);
    send(&mut screen, &dom, "queued");
    // A phone has more than one "More"; the conversation's is the one at the top.
    screen
        .harness
        .query_all_by_label("More")
        .min_by(|a, b| a.rect().top().total_cmp(&b.rect().top()))
        .expect("the header's menu")
        .click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Stop run").click();
    screen.harness.run_steps(3);
    assert_eq!(screen.stops_sent(), 1);
}

// Given: words not sent, then a message on its way
// When: the window is disconnected at either time, and the outcome is lost while it is
// Then: the element takes nothing and is dimmed; the draft stays; the lock ends with the send,
//       and the element takes input again only once the window is connected
#[test]
fn a_disconnected_page_takes_nothing_and_is_dimmed() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.type_text(COMPOSER, "draft");
    screen.harness.run_steps(2);
    connected(&mut screen, false);
    let field = dom.field(COMPOSER).unwrap();
    assert!(field.read_only && field.faded);
    for key in [COMPOSER_SEND, PASTE] {
        let button = dom.button(key).unwrap();
        assert!(!button.enabled && button.faded && !button.busy, "{key}");
    }
    dom.set_clipboard(" pasted");
    dom.type_text(COMPOSER, " typed");
    dom.press_button(PASTE);
    dom.press_button(COMPOSER_SEND);
    dom.press_submit(COMPOSER);
    dom.set_value(COMPOSER, "script");
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "draft");
    assert_eq!(commands(&mut screen), 0);

    connected(&mut screen, true);
    let field = dom.field(COMPOSER).unwrap();
    assert!(!field.read_only && !field.faded);
    assert_eq!(field.value, "draft");

    dom.press_button(COMPOSER_SEND);
    screen.harness.run_steps(3);
    let sent = screen.take_chat();
    connected(&mut screen, false);
    assert_locked(&dom, "draft");
    assert!(dom.field(COMPOSER).unwrap().faded);
    let button = dom.button(COMPOSER_SEND).unwrap();
    assert!(button.busy && button.faded);
    assert!(dom.button(PASTE).unwrap().faded);

    lose(&mut screen, sent);
    let field = dom.field(COMPOSER).unwrap();
    assert!(field.read_only && field.faded, "still disconnected");
    assert_eq!(field.value, "");
    assert!(!dom.button(COMPOSER_SEND).unwrap().busy);

    connected(&mut screen, true);
    let field = dom.field(COMPOSER).unwrap();
    assert!(!field.read_only && !field.faded);
    screen.harness.get_by_label("Resend");
}

// Given: a sent message
// When: the core refuses it, or the reply is lost
// Then: the lock ends and the message waits in the bubble of today
#[test]
fn a_refused_or_unconfirmed_send_unlocks_the_page_into_the_bubble() {
    for refused in [true, false] {
        let (mut screen, dom, _) = typing(DESKTOP);
        let sent = send(&mut screen, &dom, "hello");
        if refused {
            answer(&mut screen, sent, Answer::Refuse("nope"));
        } else {
            lose(&mut screen, sent);
        }
        let field = dom.field(COMPOSER).unwrap();
        assert!(!field.read_only, "refused: {refused}");
        assert_eq!(field.value, "");
        assert!(!dom.button(COMPOSER_SEND).unwrap().busy);
        screen.harness.get_by_label_contains(if refused {
            "Not sent:"
        } else {
            "Unconfirmed: no answer came"
        });
    }
}

// Given: a message that was not sent, and another one on its way
// When: Restore to composer is looked at, and a press made before the lock is applied
// Then: it is off, and the press changes nothing
#[test]
fn restore_does_not_write_into_a_locked_composer() {
    let (mut screen, dom, _) = typing(DESKTOP);
    let old = {
        let mut shared = screen.shared.lock().unwrap();
        let thread = ThreadId::new("thr-1").unwrap();
        shared.web_outbox.begin(thread, "old words".into(), None);
        shared.web_outbox.refused("thr-1", "refused");
        shared.web_outbox.entries()[0].id
    };
    screen.harness.run_steps(3);
    send(&mut screen, &dom, "hello");
    assert!(off(&screen, "Restore to composer"));
    apply_press(&mut screen, Effect::Outbox(Intent::Restore(old)));
    screen.harness.run_steps(2);
    assert_eq!(screen.draft("thr-1"), "");
    assert_eq!(screen.outbox().len(), 2);
}

// Given: a conversation whose run works
// When: a command is sent
// Then: nothing is locked
#[test]
fn a_command_does_not_lock_the_page() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.type_text(COMPOSER, "/run do it");
    screen.harness.run_steps(2);
    dom.press_button(COMPOSER_SEND);
    screen.harness.run_steps(3);
    assert_eq!(commands(&mut screen), 1);
    assert!(!dom.field(COMPOSER).unwrap().read_only);
    assert!(screen.outbox().is_empty());
}

// Given: a kept draft of a conversation whose composer has not been drawn, and a message of it
//        on its way
// When: the conversation is opened, and the core then accepts the message
// Then: the kept draft does not go into the locked composer, and comes back once it is free
#[test]
fn a_kept_draft_waits_for_the_lock_to_end() {
    let (mut screen, dom, drafts) = typing(PHONE);
    drafts.set("thr-2", "kept");
    screen.shared.lock().unwrap().web_outbox.begin(
        ThreadId::new("thr-2").unwrap(),
        "on its way".into(),
        Some("s-2".into()),
    );
    open(&mut screen, "thr-2");
    assert_locked(&dom, "on its way");
    assert_eq!(screen.draft("thr-2"), "");
    screen
        .shared
        .lock()
        .unwrap()
        .web_outbox
        .accepted("s-2", web_time::Instant::now());
    screen.harness.run_steps(3);
    assert_eq!(dom.value(COMPOSER), "kept");
    assert_eq!(screen.draft("thr-2"), "kept");
}

/// [`typing`] on a lane's conversation, whose composer opens a full-screen editor.
fn lane_typing() -> (Screen, FakeDom) {
    let (mut screen, dom, _) = typing(PHONE);
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .threads
        .get_mut("thr-1")
        .unwrap()
        .lane = true;
    screen.harness.run_steps(4);
    (screen, dom)
}

fn open_editor(screen: &mut Screen, dom: &FakeDom, words: &str) {
    screen.harness.get_by_label(FULL_SCREEN).click();
    screen.settle();
    screen.harness.run_steps(3);
    dom.set_value(sheet::FIELD_KEY, words);
    screen.harness.run_steps(2);
}

fn done(screen: &mut Screen) {
    screen.harness.get_by_label("Done").click();
    screen.harness.run_steps(4);
}

// Given: the full-screen editor of a lane's composer
// When: it closes while a message is on its way, or while the window is disconnected
// Then: the first result is dropped, the second one waits for the connection
#[test]
fn a_full_screen_editor_writes_nothing_into_a_locked_composer() {
    let (mut screen, dom) = lane_typing();
    open_editor(&mut screen, &dom, "from the sheet");
    screen.shared.lock().unwrap().web_outbox.begin(
        ThreadId::new("thr-1").unwrap(),
        "on its way".into(),
        Some("s-1".into()),
    );
    screen.harness.run_steps(2);
    done(&mut screen);
    assert_eq!(screen.draft("thr-1"), "");
    assert_locked(&dom, "on its way");
    assert!(off(&screen, FULL_SCREEN));

    let (mut screen, dom) = lane_typing();
    open_editor(&mut screen, &dom, "from the sheet");
    connected(&mut screen, false);
    done(&mut screen);
    assert_eq!(screen.draft("thr-1"), "");
    connected(&mut screen, true);
    assert_eq!(screen.draft("thr-1"), "from the sheet");
}

// Given: words in a lane's composer
// When: Send and the full-screen button are pressed in the same pass
// Then: the message goes out and no editor opens over it
#[test]
fn no_editor_opens_over_a_message_that_goes_out() {
    for send_too in [false, true] {
        let (mut screen, dom) = lane_typing();
        dom.type_text(COMPOSER, "hello");
        screen.harness.run_steps(2);
        screen.harness.get_by_label(FULL_SCREEN).click_accesskit();
        if send_too {
            dom.press_button(COMPOSER_SEND);
        }
        screen.harness.run_steps(4);
        assert_eq!(commands(&mut screen), usize::from(send_too));
        assert_eq!(
            screen.harness.query_by_label("Done").is_none(),
            send_too,
            "send: {send_too}"
        );
    }
}

// Given: a lane's conversation on a phone with a blocking question, and an accepted message of
//        which no row comes
// When: thirty seconds have passed, on a tall screen and on one with no room for the notice
// Then: the layout settles with the row of the questions above the composer, and the notice
//       between them where it fits
#[test]
fn the_notice_leaves_a_lane_its_question_row_and_the_layout_settles() {
    for height in [844.0, 260.0] {
        let (mut screen, dom) = lane_typing();
        {
            let mut shared = screen.shared.lock().unwrap();
            shared.cache.runs.remove("run-1");
            let mut question = populated().cache.questions.into_values().next().unwrap();
            question.blocking = true;
            shared
                .cache
                .questions
                .insert(question.id.to_string(), question);
        }
        screen.harness.run_steps(4);
        let sent = send(&mut screen, &dom, "hello");
        answer(&mut screen, sent, Answer::Accept);
        screen.harness.set_size(egui::vec2(390.0, height));
        screen.harness.run_steps(6);
        screen.harness.state_mut().clock_at =
            Some(web_time::Instant::now() + std::time::Duration::from_secs(31));
        // `run` fails when the frames never stop asking for another one.
        screen.harness.run();
        let notice = screen.harness.get_by_label("Sent — not shown yet").rect();
        let questions = screen.harness.get_by_label("Open questions").rect();
        let field = dom.field(COMPOSER).unwrap();
        assert!(dom.is_visible(COMPOSER), "{height}");
        assert!(questions.height() >= 44.0, "{height}: {questions:?}");
        assert!(
            questions.bottom() <= field.rect.top(),
            "{height}: {questions:?} {field:?}"
        );
        if height > 600.0 {
            assert!(
                questions.bottom() <= notice.top() && notice.bottom() <= field.rect.top(),
                "{questions:?} {notice:?} {field:?}"
            );
        }
    }
}
