//! The Web's text input: every text goes through an element of the page, the composer holds the
//! words, locked, while a message is on its way, and a draft is kept in the browser.
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::{commands::Command, ids::RequestId, namespaces::ConversationCommand};

use super::super::super::connection::click_support::{Answer, apply, deliver_action};
use super::super::new_chat::listed;
use super::*;
use crate::core_client::web_shell::{
    dom::{self, fake::FakeDom},
    drafts::MemoryDrafts,
    outbox::State,
};

const COMPOSER: &str = "composer";
const COMPOSER_SEND: &str = "composer-send";

/// A Web window on `thr-1`, with the page's elements and the browser's draft storage faked.
fn typing(size: egui::Vec2) -> (Screen, FakeDom, MemoryDrafts) {
    dom::uninstall();
    let dom = FakeDom::installed();
    let drafts = MemoryDrafts::installed();
    let web = if size.x < 900.0 {
        WebShell::default().with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()))
    } else {
        WebShell::default()
    };
    let mut screen = web_screen_from(size, web, |shared| shared.web_outbox.activate());
    screen.settle();
    {
        let state = screen.harness.state_mut();
        state.project = Some(ProjectId::new("proj-1").unwrap());
        state.selected = Some(ThreadId::new("thr-1").unwrap());
    }
    screen.settle();
    (screen, dom, drafts)
}

impl Screen {
    fn outbox(&self) -> Vec<(String, State)> {
        let shared = self.shared.lock().unwrap();
        shared
            .web_outbox
            .entries()
            .iter()
            .map(|entry| (entry.text.clone(), entry.state.clone()))
            .collect()
    }

    fn stops_sent(&mut self) -> usize {
        let mut stops = 0;
        while let Ok(action) = self.actions.try_recv() {
            if matches!(
                action,
                Action::Command {
                    command: Command::Execution(
                        workbench_protocol::namespaces::ExecutionCommand::StopChat(_)
                    ),
                    ..
                }
            ) {
                stops += 1;
            }
        }
        stops
    }

    fn sent_chats(&mut self) -> Vec<String> {
        let mut sent = Vec::new();
        while let Ok(action) = self.actions.try_recv() {
            if let Action::Command {
                command: Command::Conversation(ConversationCommand::SendChat(chat)),
                ..
            } = action
            {
                sent.push(chat.text);
            }
        }
        sent
    }

    /// The chat message that left the window, as the connection takes it.
    fn take_chat(&mut self) -> Action {
        std::iter::from_fn(|| self.actions.try_recv().ok())
            .find(|action| {
                matches!(
                    action,
                    Action::Command {
                        command: Command::Conversation(ConversationCommand::SendChat(_)),
                        ..
                    }
                )
            })
            .expect("a message was sent")
    }
}

/// The element holds `words` and takes no input, as for a message on its way.
fn assert_locked(dom: &FakeDom, words: &str) {
    let field = dom.field(COMPOSER).unwrap();
    assert_eq!(field.value, words);
    assert!(field.read_only, "{words}");
}

// Given: a Web window at a desktop's width, on a conversation
// Then: the composer is an element of the page over the field egui laid out, and there is no
//       text edit of egui's own for it (egui's would take no keyboard in a browser tab)
#[test]
fn the_composer_is_an_element_of_the_page() {
    let (screen, dom, _) = typing(DESKTOP);
    assert!(dom.is_visible(COMPOSER), "{:?}", dom.visible());
    let field = dom.field(COMPOSER).unwrap();
    assert!(field.rect.width() > 100.0 && field.rect.height() >= 30.0);
    assert_eq!(field.look.font_px, crate::theme::tokens::WEB_INPUT_FONT);
    assert!(field.look.font_px >= 16.0, "iOS zooms into a smaller field");
    assert_eq!(
        screen
            .harness
            .query_all_by_role(egui::accesskit::Role::TextInput)
            .count(),
        0
    );
    assert!(dom.visible_buttons().contains(&"composer-send".to_owned()));
    assert!(dom.visible_buttons().contains(&"composer-paste".to_owned()));
}

// Given: the composer of a conversation
// When: the person types in the page's element
// Then: the words are the draft of the conversation, and the browser keeps them under the key
#[test]
fn typing_in_the_page_is_the_draft_and_is_kept() {
    let (mut screen, dom, drafts) = typing(DESKTOP);
    dom.type_text(COMPOSER, "hello");
    screen.harness.run_steps(2);
    assert_eq!(screen.draft("thr-1"), "hello");
    assert_eq!(drafts.text("thr-1").as_deref(), Some("hello"));
    dom.type_text(COMPOSER, " there");
    screen.harness.run_steps(2);
    assert_eq!(drafts.text("thr-1").as_deref(), Some("hello there"));
}

#[test]
fn history_navigation_keeps_both_drafts_when_the_last_edit_has_not_painted() {
    let (mut screen, dom, drafts) = typing(PHONE);
    let go = |screen: &mut Screen, hash: &str| {
        screen
            .harness
            .state_mut()
            .web_shell_mut()
            .unwrap()
            .apply_hash(hash);
        screen.settle();
    };
    dom.type_text(COMPOSER, "draft A");
    screen.settle();
    go(&mut screen, "#/t/thr-2");
    dom.type_text(COMPOSER, "draft B");
    screen.settle();
    dom.type_text(COMPOSER, "x");
    // No frame before Back: the latest text (and any submit event) is still in the page.
    dom.press_submit(COMPOSER);
    dom.press_button("composer-send");
    go(&mut screen, "#/t/thr-1");
    assert_eq!(dom.value(COMPOSER), "draft A");
    assert_eq!(screen.draft("thr-1"), "draft A");
    assert_eq!(screen.draft("thr-2"), "draft Bx");
    assert_eq!(drafts.text("thr-1").as_deref(), Some("draft A"));
    assert_eq!(drafts.text("thr-2").as_deref(), Some("draft Bx"));
    assert!(screen.sent_chats().is_empty());
    go(&mut screen, "#/t/thr-2");
    assert_eq!(dom.value(COMPOSER), "draft Bx");
}

// Given: an empty composer on a conversation whose run works
// When: the first word is typed, and then all of it is deleted
// Then: the one button is Stop, then Queue in the very paint of the edit, then Stop again, none of
//       them asking for a second paint
#[test]
fn the_first_composer_edit_turns_stop_into_queue_without_another_paint() {
    let (mut screen, dom, drafts) = typing(PHONE);
    screen.harness.step();
    let delay = |screen: &Screen| {
        screen.harness.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
    };
    // The screen can have a periodic wake. Only a request for the next RAF is a second paint.
    let next_raf = std::time::Duration::from_millis(16);
    assert!(delay(&screen) > next_raf);
    let button = dom.button("composer-send").unwrap();
    assert!(button.enabled && button.danger && button.label == "Stop");

    dom.type_text(COMPOSER, "x");
    screen.harness.step();
    let button = dom.button("composer-send").unwrap();
    assert!(button.enabled && !button.danger && button.label == "Queue");
    assert!(delay(&screen) > next_raf);
    assert_eq!(drafts.text("thr-1").as_deref(), Some("x"));

    dom.set_value(COMPOSER, "");
    screen.harness.step();
    assert_eq!(dom.button("composer-send").unwrap().label, "Stop");
    assert!(delay(&screen) > next_raf);
    assert_eq!(drafts.text("thr-1"), None);
}

#[test]
fn submit_in_the_same_frame_as_a_first_edit_sends_that_edit() {
    let (mut screen, dom, _) = typing(PHONE);
    dom.type_text(COMPOSER, "same frame");
    dom.press_submit(COMPOSER);
    screen.harness.step();
    assert_eq!(screen.sent_chats(), ["same frame"]);
}

// Given: a draft kept in the browser for thr-1, and a page that has none of its own
// When: the composer of thr-1 is drawn
// Then: the draft is in the element and in the screen's draft, once (words typed afterwards are
//       not replaced by it)
#[test]
fn a_kept_draft_comes_back_once() {
    dom::uninstall();
    let dom = FakeDom::installed();
    let drafts = MemoryDrafts::installed();
    drafts.set("thr-1", "left unfinished");
    let mut screen = web_screen_from(DESKTOP, WebShell::default(), |shared| {
        shared.web_outbox.activate();
    });
    screen.settle();
    {
        let state = screen.harness.state_mut();
        state.project = Some(ProjectId::new("proj-1").unwrap());
        state.selected = Some(ThreadId::new("thr-1").unwrap());
    }
    screen.settle();
    assert_eq!(screen.draft("thr-1"), "left unfinished");
    assert_eq!(dom.value(COMPOSER), "left unfinished");
    // Restoring it is not an edit: the key is as it was.
    assert_eq!(drafts.text("thr-1").as_deref(), Some("left unfinished"));
    dom.set_value(COMPOSER, "");
    screen.harness.run_steps(2);
    assert_eq!(screen.draft("thr-1"), "");
    assert_eq!(drafts.text("thr-1"), None);
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "", "it does not come back again");
}

// Given: words in the composer
// When: Send is pressed
// Then: the message is sent, the element keeps the words and takes nothing, Send is busy and
//       Paste off with neither faded, the draft is empty with no bubble, and the key of the draft
//       is not touched by the screen
#[test]
fn sending_locks_the_composer_on_the_message() {
    let (mut screen, dom, drafts) = typing(DESKTOP);
    dom.type_text(COMPOSER, "hello");
    screen.harness.run_steps(2);
    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    assert_eq!(screen.sent_chats(), ["hello"]);
    assert_eq!(screen.draft("thr-1"), "");
    assert_locked(&dom, "hello");
    assert!(!dom.field(COMPOSER).unwrap().faded);
    let send = dom.button(COMPOSER_SEND).unwrap();
    assert!(send.busy && !send.enabled && !send.faded);
    let paste = dom.button("composer-paste").unwrap();
    assert!(!paste.enabled && !paste.faded);
    assert_eq!(screen.outbox(), [("hello".to_owned(), State::Sending)]);
    assert!(
        screen.shared.lock().unwrap().web_outbox.entries()[0]
            .submission
            .is_some(),
        "the bubble is bound to its message's submission from the start"
    );
    assert!(screen.harness.query_by_label("Sending…").is_none());
    assert_eq!(
        drafts.text("thr-1").as_deref(),
        Some("hello"),
        "only the sending gate removes the key, when it holds the words sent"
    );
}

#[test]
fn a_full_web_queue_returns_the_unsent_message_to_the_composer() {
    let (mut screen, dom, drafts) = typing(DESKTOP);
    let text = "keep this message";
    dom.type_text(COMPOSER, text);
    screen.harness.run_steps(2);
    screen.settle();
    let tx = &screen.harness.state().actions;
    for _ in 0..tx.max_capacity() {
        tx.try_send(Action::Reconnect).unwrap();
    }

    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    assert!(screen.sent_chats().is_empty());
    assert!(
        screen.outbox().is_empty(),
        "the rejected message is still Sending"
    );
    assert_eq!(screen.draft("thr-1"), text);
    assert_eq!(dom.value(COMPOSER), text);
    assert_eq!(drafts.text("thr-1").as_deref(), Some(text));
    assert!(!screen.shared.lock().unwrap().sending.contains("thr-1"));
}

// Given: nothing typed, on a conversation whose run works, then on one that is done
// Then: the button of the page is Stop and pressing it stops the run and sends no message; once
//       the run is done it is Continue (a press resumes the conversation, and sends no message)
#[test]
fn the_button_is_stop_or_an_off_send_while_the_composer_is_empty() {
    let (mut screen, dom, _) = typing(DESKTOP);
    let stop = dom.button("composer-send").unwrap();
    assert!(stop.enabled && stop.danger && stop.label == "Stop");
    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    assert!(screen.sent_chats().is_empty());

    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .runs
        .get_mut("run-1")
        .unwrap()
        .phase = workbench_protocol::views::RunPhase::Done;
    // The button changed its role, so it is off for a moment (see `primary_action::lock_on_change`).
    for _ in 0..30 {
        screen.harness.run_steps(1);
        if dom
            .button("composer-send")
            .is_some_and(|button| button.enabled)
        {
            break;
        }
    }
    let resume = dom.button("composer-send").unwrap();
    assert!(resume.enabled && !resume.danger && resume.label == "Continue");
    assert_eq!(
        resume.icon,
        Some(crate::core_client::web_shell::dom::Icon::Play)
    );
    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    assert!(screen.sent_chats().is_empty());
}

// Given: words in the composer and a conversation
// When: Ctrl+Enter and the Send button are pressed during an IME conversion, and Ctrl+Enter after it
// Then: during the conversion nothing is sent, by key or by button, and the confirmed words go out
//       with Ctrl+Enter
#[test]
fn ctrl_enter_and_send_do_not_send_during_an_ime_conversion() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.type_text(COMPOSER, "こんにちは");
    screen.harness.run_steps(2);
    dom.compose(COMPOSER, true);
    dom.press_submit(COMPOSER);
    screen.harness.run_steps(3);
    assert!(screen.sent_chats().is_empty());
    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    assert!(
        screen.sent_chats().is_empty(),
        "the button sent unconfirmed words"
    );
    assert_eq!(screen.draft("thr-1"), "こんにちは");
    dom.compose(COMPOSER, false);
    dom.press_submit(COMPOSER);
    screen.harness.run_steps(3);
    assert_eq!(screen.sent_chats(), ["こんにちは"]);
}

// Given: the page's Paste button and text on the clipboard
// When: it is pressed
// Then: the text is in the composer, and Send takes it
#[test]
fn paste_puts_the_clipboard_into_the_composer() {
    let (mut screen, dom, drafts) = typing(DESKTOP);
    dom.type_text(COMPOSER, "a ");
    screen.harness.run_steps(2);
    dom.set_clipboard("pasted");
    dom.press_button("composer-paste");
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "a pasted");
    assert_eq!(drafts.text("thr-1").as_deref(), Some("a pasted"));
}

#[test]
fn paste_during_ime_is_inserted_once_after_the_committed_text() {
    let (mut screen, dom, drafts) = typing(DESKTOP);
    dom.compose(COMPOSER, true);
    dom.set_value(COMPOSER, "かな");
    dom.set_clipboard(" pasted");
    dom.press_button("composer-paste");
    screen.harness.run_steps(3);
    assert_eq!(dom.value(COMPOSER), "かな");
    dom.set_value(COMPOSER, "仮名");
    dom.compose(COMPOSER, false);
    screen.harness.run_steps(3);
    assert_eq!(dom.value(COMPOSER), "仮名 pasted");
    assert_eq!(drafts.text("thr-1").as_deref(), Some("仮名 pasted"));
    dom.press_submit(COMPOSER);
    screen.harness.run_steps(3);
    assert_eq!(screen.sent_chats(), ["仮名 pasted"]);
    assert_locked(&dom, "仮名 pasted");
    assert_eq!(screen.draft("thr-1"), "");
}

#[test]
fn a_paste_resolved_during_ime_is_saved_when_the_composer_leaves_the_screen() {
    for deleted in [false, true] {
        let (mut screen, dom, drafts) = typing(PHONE);
        let go = |screen: &mut Screen, hash: &str| {
            screen
                .harness
                .state_mut()
                .web_shell_mut()
                .unwrap()
                .apply_hash(hash);
            screen.settle();
            screen.harness.run_steps(2);
        };
        dom.compose(COMPOSER, true);
        dom.set_value(COMPOSER, "かな");
        dom.set_clipboard(" pasted");
        dom.press_button("composer-paste");
        screen.harness.run_steps(2);
        assert_eq!(dom.value(COMPOSER), "かな");

        if deleted {
            // A new projection no longer contains the thread that is open.
            assert!(
                screen
                    .shared
                    .lock()
                    .unwrap()
                    .cache
                    .threads
                    .remove("thr-1")
                    .is_some()
            );
            screen.harness.run_steps(3);
        } else {
            go(&mut screen, "#/p/proj-1");
        }
        assert!(!dom.is_visible(COMPOSER), "deleted={deleted}");
        assert_eq!(screen.draft("thr-1"), "かな pasted", "deleted={deleted}");
        assert_eq!(drafts.text("thr-1").as_deref(), Some("かな pasted"));

        go(&mut screen, "#/t/thr-2");
        assert_eq!(dom.value(COMPOSER), "");
        assert_eq!(drafts.text("thr-2"), None);
        if !deleted {
            go(&mut screen, "#/t/thr-1");
            assert_eq!(dom.value(COMPOSER), "かな pasted");
            dom.press_submit(COMPOSER);
            screen.harness.run_steps(3);
            assert_eq!(screen.sent_chats(), ["かな pasted"]);
            assert_locked(&dom, "かな pasted");
            assert_eq!(screen.draft("thr-1"), "");
            // The message is still on its way when the person comes back to it.
            go(&mut screen, "#/p/proj-1");
            go(&mut screen, "#/t/thr-1");
            assert_locked(&dom, "かな pasted");
        }
    }
}

// Given: a message waiting in a bubble as Unconfirmed, and one as Not sent
// Then: Unconfirmed offers Resend and Dismiss, Not sent offers Restore to composer and Dismiss,
//       and both offer Copy
#[test]
fn a_bubble_offers_what_can_be_done_with_its_message() {
    let (mut screen, _, _) = typing(DESKTOP);
    {
        let mut shared = screen.shared.lock().unwrap();
        let thread = ThreadId::new("thr-1").unwrap();
        shared
            .web_outbox
            .begin(thread.clone(), "first".into(), None);
        shared
            .web_outbox
            .unconfirmed("thr-1", &RequestId::new("req-1").unwrap());
        shared.web_outbox.begin(thread, "second".into(), None);
        shared
            .web_outbox
            .refused("thr-1", "the request is too large");
    }
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Resend");
    screen.harness.get_by_label("Restore to composer");
    assert_eq!(screen.harness.query_all_by_label("Dismiss").count(), 2);
    assert_eq!(screen.harness.query_all_by_label("Copy").count(), 2);
    screen
        .harness
        .get_by_label_contains("Unconfirmed: no answer came");
    screen
        .harness
        .get_by_label("Not sent: the request is too large");
    screen.capture("web-outbox");
}

// Given: a message that was not sent, and words already in the composer
// When: Restore to composer is pressed
// Then: the words are added after what the composer holds, the bubble is gone, and the browser
//       keeps the whole as the draft
#[test]
fn restore_adds_the_words_after_the_composer() {
    let (mut screen, dom, drafts) = typing(DESKTOP);
    dom.type_text(COMPOSER, "new words");
    screen.harness.run_steps(2);
    {
        let mut shared = screen.shared.lock().unwrap();
        let thread = ThreadId::new("thr-1").unwrap();
        shared.web_outbox.begin(thread, "old words".into(), None);
        shared.web_outbox.refused("thr-1", "refused");
    }
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Restore to composer").click();
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "new words\nold words");
    assert_eq!(dom.value(COMPOSER), "new words\nold words");
    assert_eq!(
        drafts.text("thr-1").as_deref(),
        Some("new words\nold words")
    );
    assert!(screen.outbox().is_empty());
}

// Given: an Unconfirmed message
// When: Resend is pressed, then Dismiss on another
// Then: Resend asks the connection to send that request again (and the bubble is busy);
//       Dismiss removes the bubble
#[test]
fn resend_asks_the_connection_and_dismiss_removes_the_bubble() {
    let (mut screen, _, _) = typing(DESKTOP);
    let request = RequestId::new("req-1").unwrap();
    {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .web_outbox
            .begin(ThreadId::new("thr-1").unwrap(), "first".into(), None);
        shared.web_outbox.unconfirmed("thr-1", &request);
    }
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Resend").click();
    screen.harness.run_steps(3);
    let mut resent = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Web(crate::core_client::connection::WebAction::Resend(id)) = action {
            resent.push(id);
        }
    }
    assert_eq!(resent, [request]);
    assert!(screen.shared.lock().unwrap().web_outbox.entries()[0].busy);
    assert!(
        screen
            .harness
            .get_by_label("Resend")
            .accesskit_node()
            .is_disabled()
    );
    screen.shared.lock().unwrap().web_outbox.resending(
        &RequestId::new("req-1").unwrap(),
        false,
        None,
    );
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Dismiss").click();
    screen.harness.run_steps(3);
    assert!(screen.outbox().is_empty());
}

// Given: a message was refused the moment it was sent (the connection was down)
// Then: its words are back in the composer when it is empty, and a bubble when it is not
#[test]
fn a_message_that_never_left_goes_back_to_the_composer() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.type_text(COMPOSER, "hello");
    screen.harness.run_steps(2);
    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    assert_locked(&dom, "hello");
    {
        let mut shared = screen.shared.lock().unwrap();
        shared.sending.remove("thr-1");
        shared.web_unsent("thr-1", "Not sent: the core is disconnected.");
    }
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "hello");
    assert_eq!(dom.value(COMPOSER), "hello");
    assert!(!dom.field(COMPOSER).unwrap().read_only);
    assert!(screen.outbox().is_empty());

    // The button is off for a moment after a lock ends; these frames pass it.
    screen.harness.run_steps(8);
    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    assert_locked(&dom, "hello");
    {
        let mut shared = screen.shared.lock().unwrap();
        // The element takes nothing while the message is on its way; a draft that is there
        // all the same must survive the failure.
        shared.drafts.entry("thr-1".into()).or_default().text = "typed meanwhile".into();
        shared.sending.remove("thr-1");
        shared.web_unsent("thr-1", "Not sent: the core is disconnected.");
    }
    screen.harness.run_steps(3);
    assert_eq!(screen.draft("thr-1"), "typed meanwhile");
    assert_eq!(dom.value(COMPOSER), "typed meanwhile");
    assert_eq!(
        screen.outbox(),
        [(
            "hello".to_owned(),
            State::NotSent("Not sent: the core is disconnected.".to_owned())
        )]
    );
}

// Given: the composer at a phone's width
// Then: it is the same page element, with its Send and Paste
#[test]
fn the_phone_composer_is_the_same_element() {
    let (mut screen, dom, _) = typing(PHONE);
    assert!(dom.is_visible(COMPOSER), "{:?}", dom.visible());
    assert!(dom.visible_buttons().contains(&"composer-send".to_owned()));
    screen.capture("web-phone-composer");
}

fn text_inputs(screen: &Screen) -> usize {
    [
        egui::accesskit::Role::TextInput,
        egui::accesskit::Role::MultilineTextInput,
    ]
    .into_iter()
    .map(|role| screen.harness.query_all_by_role(role).count())
    .sum()
}

// Given: a Web window of the dock with the page's elements, on a conversation
// When: Ctrl+F is pressed in the page, then a word typed, then Esc
// Then: the bar's field is an element of the page that takes the focus (and none of egui's own
//       takes a place), the word reaches the bar, and Esc from the element closes it
#[test]
fn the_find_bar_is_typed_in_the_page() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.press_key(egui::Key::F, egui::Modifiers::COMMAND);
    screen.harness.run_steps(3);
    assert!(dom.is_visible("find-query"), "{:?}", dom.visible());
    assert!(dom.focus_requests().contains(&"find-query".to_owned()));
    assert_eq!(text_inputs(&screen), 0, "no text edit of egui's own");
    dom.type_text("find-query", "foo");
    screen.harness.run_steps(3);
    assert_eq!(dom.value("find-query"), "foo");
    dom.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    screen.harness.run_steps(3);
    assert!(
        !dom.is_visible("find-query"),
        "Esc in the element closes the bar"
    );
}

#[test]
fn sending_during_find_works_and_find_reaches_the_last_offscreen_body() {
    use workbench_protocol::{
        ids::BodyId,
        views::{BodyRef, MessageContent},
        wire::ByteOffset,
    };

    const CAPACITY: usize = 64; // The browser connection's bounded queue.
    const BODIES: usize = 109;
    let dom = FakeDom::installed();
    let _drafts = MemoryDrafts::installed();
    let thread = ThreadId::new("thr-1").unwrap();
    let web = WebShell::default().with_route(Route::Conversation(thread.clone()));
    let mut screen = web_screen_with_queue(PHONE, web, CAPACITY, |shared| {
        shared.web_outbox.activate();
        shared.cache.approvals.clear();
        shared.cache.questions.clear();
        shared.cache.history.insert(
            thread.to_string(),
            (0..BODIES + 60)
                .map(|index| {
                    let mut row = message(index as u64, "assistant", "Inline reply");
                    if index < BODIES {
                        row.content = MessageContent::Body(BodyRef {
                            body_id: BodyId::new(format!("body-{index}")).unwrap(),
                            total_bytes: ByteOffset(2048),
                        });
                    }
                    row
                })
                .collect(),
        );
    });
    screen.settle();
    {
        let state = screen.harness.state_mut();
        state.project = Some(ProjectId::new("proj-1").unwrap());
        state.selected = Some(thread);
    }
    let bodies = |actions: Vec<Action>| {
        actions.into_iter().filter_map(|action| match action {
            Action::Body(id) => Some(id),
            _ => None,
        })
    };
    assert_eq!(bodies(screen.settle()).count(), 0, "bodies are offscreen");

    // Model a slow connection by withholding dequeues while Find starts.
    dom.press_key(egui::Key::F, egui::Modifiers::COMMAND);
    screen.harness.run_steps(3);
    dom.type_text("find-query", "last-unique-hit");
    screen.harness.run_steps(3);
    assert!(!screen.actions.is_empty(), "Find must start reading");

    // The browser has not finished any of the reads when the person presses Send.
    dom.type_text(COMPOSER, "Send while Find is working");
    screen.harness.run_steps(2);
    dom.press_button("composer-send");
    screen.harness.run_steps(3);
    let first_batch = screen.settle();
    assert!(
        first_batch.iter().any(|action| matches!(
            action,
            Action::Command {
                command: Command::Conversation(ConversationCommand::SendChat(chat)), ..
            } if chat.text == "Send while Find is working"
        )),
        "Find must leave a queue slot for Send"
    );

    let mut pending = first_batch;
    let mut answered = std::collections::BTreeSet::new();
    loop {
        let batch: Vec<_> = bodies(pending).collect();
        if batch.is_empty() {
            break;
        }
        Shared::web_action_dequeued(&screen.shared, &screen.harness.ctx);
        let mut shared = screen.shared.lock().unwrap();
        for id in batch {
            let text = match id.as_str() {
                "body-108" => "last-unique-hit",
                "body-64" => "deferred-body-is-here",
                _ => "Another reply",
            };
            assert!(answered.insert(id.clone()), "duplicate body request: {id}");
            shared.cache.body_read(id.as_str(), text.into());
        }
        drop(shared);
        pending = screen.settle();
    }
    assert_eq!(
        screen.harness.state().conversation.find.position(),
        Some((1, 1)),
        "Find dropped the tail of the request batch; answered {} of {BODIES}",
        answered.len()
    );
    assert_eq!(answered.len(), BODIES);

    dom.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    screen.harness.run_steps(3);
    let deferred = screen
        .harness
        .get_by_label_contains("deferred-body-is-here");
    assert!(deferred.rect().bottom() < 0.0, "start above the viewport");
    deferred.scroll_to_me();
    screen.harness.run_steps(4);
    assert!(
        egui::Rect::from_min_size(egui::Pos2::ZERO, PHONE).contains_rect(
            screen
                .harness
                .get_by_label_contains("deferred-body-is-here")
                .rect()
        ),
        "scrolling back after Find shows a deferred body"
    );
}

#[test]
fn web_body_backpressure_leaves_room_for_other_actions() {
    use crate::core_client::{connection::WebAction, enqueue, enqueue_web_bodies};
    use workbench_protocol::{
        commands::{
            AnswerUserQuestionGroup, DecideToolApproval, QuestionGroupAnswer, SendChat, StopChat,
        },
        ids::{BodyId, QuestionGroupId, QuestionId, RunId},
        namespaces::{ExecutionCommand, QuestionsCommand},
        wire::Revision,
    };

    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let mut shared = populated();
    assert!(tx.try_send(Action::Reconnect).is_ok());
    enqueue_web_bodies(
        &tx,
        &mut shared,
        (0..109)
            .map(|index| BodyId::new(format!("body-{index}")).unwrap())
            .collect(),
    );
    assert_eq!(rx.len(), 8, "the window includes non-body actions");
    let thread = ThreadId::new("thr-1").unwrap();
    let group = QuestionGroupId::new("group-1").unwrap();
    let approval = shared.cache.approvals["ap-1"].clone();
    let chat: SendChat = serde_json::from_value(serde_json::json!({
        "project": "proj-1", "thread": "thr-1", "submission_id": "sub-1",
        "text": "hello", "attachments": [],
    }))
    .unwrap();
    let command = |command| Action::Command {
        command,
        draft: None,
    };
    let actions = [
        Action::Web(WebAction::Resend(RequestId::new("req-1").unwrap())),
        Action::ApprovalInput(approval.clone()),
        Action::QuestionContext {
            thread: thread.clone(),
            group: group.clone(),
            request: 1,
            projection: 0,
        },
        command(Command::Questions(
            QuestionsCommand::AnswerUserQuestionGroup(AnswerUserQuestionGroup {
                thread: thread.clone(),
                group_id: group,
                answers: vec![QuestionGroupAnswer {
                    question_id: QuestionId::new("q-1").unwrap(),
                    question_revision: Revision(1),
                    answer: "yes".into(),
                }],
            }),
        )),
        command(Command::Approvals(ApprovalsCommand::DecideToolApproval(
            DecideToolApproval {
                approval_id: approval.id,
                core_epoch: approval.core_epoch,
                approval_revision: approval.revision,
                decision: ApprovalDecision::Approve,
            },
        ))),
        command(Command::Execution(ExecutionCommand::StopChat(
            StopChat::root_only(thread.clone(), RunId::new("run-1").unwrap()),
        ))),
        command(Command::Conversation(ConversationCommand::CreateExecution(
            chat.clone(),
        ))),
    ];
    for action in actions {
        let before = rx.len();
        enqueue(&tx, &mut shared, action);
        assert_eq!(rx.len(), before + 1, "a foreground action did not queue");
    }
    // The branch and JS helper use try_send directly as does the clean-stop panel.
    assert!(
        tx.try_send(command(Command::Conversation(
            ConversationCommand::SendChat(chat,)
        )))
        .is_ok()
    );
    assert!(
        tx.try_send(Action::CleanStop {
            projection: shared.projection,
            observation: None,
        })
        .is_ok()
    );
    #[cfg(not(target_arch = "wasm32"))]
    assert!(
        tx.try_send(Action::Update(
            crate::core_client::update::UpdateAction::Targets
        ))
        .is_ok()
    );
}

// Given: the same window
// When: Ctrl+K is pressed in the page
// Then: the thread search's field is an element of the page, with the focus asked for
#[test]
fn the_thread_search_is_typed_in_the_page() {
    let (mut screen, dom, _) = typing(DESKTOP);
    dom.press_key(egui::Key::K, egui::Modifiers::COMMAND);
    screen.harness.run_steps(3);
    assert!(dom.is_visible("thread-search-query"), "{:?}", dom.visible());
    assert!(
        dom.focus_requests()
            .contains(&"thread-search-query".to_owned())
    );
    assert_eq!(text_inputs(&screen), 0);
    dom.press_key(egui::Key::Escape, egui::Modifiers::NONE);
    screen.harness.run_steps(3);
    assert!(!dom.is_visible("thread-search-query"));
}

// Given: the phone's one column on a conversation
// Then: the composer is the only text input on the page, and it is an element of the page
#[test]
fn the_phone_has_no_text_edit_of_egui() {
    let (screen, dom, _) = typing(PHONE);
    assert!(dom.is_visible(COMPOSER));
    assert_eq!(text_inputs(&screen), 0);
}

// Given: a question asked in the conversation, with the Decisions pane beside it in a tall window (the
//        same card is drawn in both places at once)
// Then: each card has its own element of the page for the free-text answer, and the two show the
//       one draft
#[test]
fn the_same_question_in_the_conversation_and_decisions_has_an_element_each() {
    let (mut screen, dom, _) = typing(egui::vec2(1280.0, 1200.0));
    let answers = |dom: &FakeDom| -> Vec<String> {
        dom.visible()
            .into_iter()
            .filter(|key| key.starts_with("answer:"))
            .collect()
    };
    screen.settle();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Login redirect")
        .click();
    screen.harness.run_steps(3);
    let both = answers(&dom);
    assert_eq!(both.len(), 2, "{:?}", dom.visible());
    assert_ne!(both[0], both[1]);
    assert!(
        both.iter().all(|key| key.starts_with("answer:")),
        "{both:?}"
    );
}

// Given: an answer set by pressing an option, then edited in the page's field
// When: the field is brought back to the option's words
// Then: the option is not lit: the words were typed, not picked
#[test]
fn an_edit_of_the_page_field_forgets_what_was_picked() {
    use egui_kittest::kittest::NodeT;
    let (mut screen, dom, _) = typing(DESKTOP);
    screen.harness.run_steps(3);
    let lit = |screen: &Screen| {
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "/home")
            .accesskit_node()
            .toggled()
            == Some(egui::accesskit::Toggled::True)
    };
    screen.harness.get_by_label("/home").click();
    screen.harness.run_steps(3);
    assert!(lit(&screen));
    let field = "answer:conversation:qgroup-1:q-1";
    dom.type_text(field, " please");
    screen.harness.run_steps(3);
    dom.set_value(field, "/home");
    screen.harness.run_steps(3);
    assert_eq!(dom.value(field), "/home");
    assert!(!lit(&screen));
}

// Given: words typed in the composer of a new conversation (a thread id of the tab's own, which
//        the core has not heard of)
// When: the page is opened again in the same tab on the address it left, and on the project's New
//       conversation button; and the New conversation button is pressed in another tab
// Then: the same tab finds the same unsent conversation with the words in its composer (draft
//       acceptance 1); another tab makes a conversation of its own and leaves that draft alone
#[test]
fn the_draft_of_a_new_conversation_is_found_again_after_a_reload() {
    dom::uninstall();
    let dom = FakeDom::installed();
    let drafts = MemoryDrafts::installed();
    let mut screen = web_screen_from(PHONE, WebShell::default(), |shared| {
        shared.web_outbox.activate();
    });
    screen.settle();
    screen.harness.run_steps(2);
    screen.harness.get_by_label_contains("evorch, ").click();
    screen.settle();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label_contains("New conversation")
        .click();
    screen.settle();
    screen.harness.run_steps(3);
    let made = {
        let shared = screen.shared.lock().unwrap();
        shared.new_conversations[&ProjectId::new("proj-1").unwrap()].clone()
    };
    dom.type_text(COMPOSER, "my first words");
    screen.harness.run_steps(3);
    assert_eq!(
        drafts.text(made.as_str()).as_deref(),
        Some("my first words")
    );
    drop(screen);

    // The address of the page the person left, opened in a new window with the same storage.
    dom::uninstall();
    let dom = FakeDom::installed();
    drafts.install_again();
    let mut again = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Conversation(made.clone())),
        |shared| shared.web_outbox.activate(),
    );
    again.settle();
    again.harness.run_steps(4);
    assert_eq!(again.harness.state().selected.as_ref(), Some(&made));
    assert_eq!(dom.value(COMPOSER), "my first words");
    drop(again);

    // The same tab, not through the address: the project's New conversation gives the same id.
    // Another tab of the browser, with its own storage for the tab: its New is a conversation of its
    // own, with an id of its own and an empty composer, and the first tab's draft is not touched.
    for (same_tab, label) in [(true, "the same tab"), (false, "another tab")] {
        dom::uninstall();
        if same_tab {
            drafts.install_again();
        } else {
            drafts.other_tab().install_again();
        }
        let dom = FakeDom::installed();
        let mut third = web_screen_from(PHONE, WebShell::default(), |shared| {
            shared.web_outbox.activate();
        });
        third.settle();
        third.harness.run_steps(2);
        third.harness.get_by_label_contains("evorch, ").click();
        third.settle();
        third.harness.run_steps(3);
        third
            .harness
            .get_by_label_contains("New conversation")
            .click();
        third.settle();
        third.harness.run_steps(4);
        let selected = third.harness.state().selected.clone();
        if same_tab {
            assert_eq!(selected.as_ref(), Some(&made), "{label}");
            assert_eq!(dom.value(COMPOSER), "my first words", "{label}");
        } else {
            assert!(
                selected.is_some() && selected.as_ref() != Some(&made),
                "{label}"
            );
            assert_eq!(dom.value(COMPOSER), "", "{label}");
        }
        assert_eq!(
            drafts.text(made.as_str()).as_deref(),
            Some("my first words"),
            "{label}"
        );
    }
}

// Given: Decisions on a phone with a question, its answer's edit sheet open and typed in
// When: the window grows to the dock's width and Done is pressed
// Then: the words are in the answer Decisions shows now, an element of the page in place (the same
//       card, drawn the other way, is the same field)
#[test]
fn an_answer_typed_in_the_sheet_reaches_the_decisions_card_after_the_window_grows() {
    dom::uninstall();
    let dom = FakeDom::installed();
    let _drafts = MemoryDrafts::installed();
    let mut screen = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Decisions),
        |_| {},
    );
    screen.settle();
    screen.harness.run_steps(3);
    super::open_other_decision(&mut screen, "Login redirect");
    screen
        .harness
        .get_by_label_contains("Type an answer")
        .click();
    screen.harness.run_steps(3);
    dom.type_text(crate::core_client::web_shell::sheet::FIELD_KEY, "SQLite");
    screen.harness.run_steps(2);

    screen.harness.set_size(egui::vec2(1280.0, 1200.0));
    screen.settle();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Done").click();
    screen.settle();
    screen.harness.run_steps(4);
    let decisions_answers: Vec<String> = dom
        .visible()
        .into_iter()
        .filter(|key| key.starts_with("answer:decisions:"))
        .collect();
    assert_eq!(decisions_answers.len(), 1, "{:?}", dom.visible());
    assert_eq!(dom.value(&decisions_answers[0]), "SQLite");
}

// Given: Decisions on a phone with an option of a question pressed
// When: the edit sheet changes the answer, and then writes the option's words again
// Then: the option is no longer lit, as the words are now the person's own
#[test]
fn a_sheet_edit_that_changes_a_picked_answer_unlights_the_option() {
    use egui::accesskit::{Role, Toggled};
    use egui_kittest::kittest::NodeT;
    dom::uninstall();
    let dom = FakeDom::installed();
    let _drafts = MemoryDrafts::installed();
    let mut screen = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Decisions),
        |shared| {
            let question = view::<QuestionView>(json!({
                "id": "q-pick",
                "requester": {"run": "run-4", "thread": "thr-4", "root_run": "run-4"},
                "target": {"type": "user"},
                "management_revision": "1", "routing_revision": "1", "blocking": true,
                "group": {"id": "qgroup-pick", "title": "About pick", "index": 0, "size": 1},
                "heading": "Question", "body": "Which one?", "options": ["Yes", "No"],
                "revision": "1", "sequence": "1",
                "raised_by": {"actor": "agent", "agent_run_id": "run-4", "surface": "none"},
            }));
            shared.cache.questions.clear();
            shared
                .cache
                .questions
                .insert(question.id.to_string(), question);
        },
    );
    screen.settle();
    screen.harness.run_steps(3);
    super::open_other_decision(&mut screen, "About pick");
    let lit = |screen: &Screen| {
        screen
            .harness
            .query_all_by_role_and_label(Role::Button, "Yes")
            .any(|node| node.accesskit_node().toggled() == Some(Toggled::True))
    };
    screen
        .harness
        .get_by_role_and_label(Role::Button, "Yes")
        .click();
    screen.harness.run_steps(3);
    assert!(lit(&screen));

    // The field is the last button that reads the answer: before the first edit the option
    // reads the same.
    for (open, text) in [("Yes", "Yes, later"), ("Yes, later", "Yes")] {
        screen
            .harness
            .query_all_by_role_and_label(Role::Button, open)
            .last()
            .expect("the answer field")
            .click();
        screen.harness.run_steps(3);
        dom.set_value(crate::core_client::web_shell::sheet::FIELD_KEY, text);
        screen.harness.run_steps(2);
        screen.harness.get_by_label("Done").click();
        screen.settle();
        screen.harness.run_steps(4);
    }

    assert_eq!(
        screen
            .harness
            .query_all_by_role_and_label(Role::Button, "Yes")
            .count(),
        2,
        "the option and the field"
    );
    assert!(!lit(&screen));
}

// Given: a message sent from the page's composer on a conversation whose run works
// When: the core accepts it, the composer empties and the button becomes Stop
// Then: the page's button is off for a moment and then on, and pressing it in the moment sends no
//       stop
#[test]
fn the_page_button_is_off_for_a_moment_after_a_send() {
    let (mut screen, dom, _) = typing(PHONE);
    dom.type_text(COMPOSER, "queued");
    dom.press_submit(COMPOSER);
    screen.harness.step();
    let sent = screen.take_chat();
    screen.harness.step();
    let button = dom.button("composer-send").unwrap();
    assert_eq!(button.label, "Queue");
    assert!(button.busy && !button.enabled, "on its way");
    deliver_action(&screen.shared, &screen.harness.ctx, sent, Answer::Accept);
    screen.harness.step();
    let button = dom.button("composer-send").unwrap();
    assert_eq!(button.label, "Stop");
    assert!(!button.enabled, "off right after the send");
    dom.press_button("composer-send");
    screen.harness.step();
    assert_eq!(screen.stops_sent(), 0, "a stop was sent in the moment");

    // The frames of the harness advance egui's time without waiting for it.
    screen.harness.run_steps(8);
    assert!(dom.button("composer-send").unwrap().enabled);
}

// Given: words in the composer of a conversation whose run works, so that the page's button is
//        Queue
// When: the button is pressed, and again while the message is on its way, right after it was
//       accepted, and after the moment
// Then: the first press sends the words and no stop; the next two take nothing, as the button is
//       off; the last, on the Stop it has become, sends exactly one stop
#[test]
fn the_page_button_sends_then_stops_only_after_its_moment() {
    let (mut screen, dom, _) = typing(PHONE);
    dom.type_text(COMPOSER, "queued");
    screen.harness.run_steps(2);
    assert_eq!(dom.button("composer-send").unwrap().label, "Queue");
    dom.press_button(COMPOSER_SEND);
    screen.harness.step();
    let sent = screen.take_chat();
    screen.harness.step();
    let button = dom.button(COMPOSER_SEND).unwrap();
    assert!(button.label == "Queue" && button.busy && !button.enabled);
    dom.press_button(COMPOSER_SEND);
    screen.harness.step();
    assert_eq!(screen.stops_sent(), 0);
    deliver_action(&screen.shared, &screen.harness.ctx, sent, Answer::Accept);
    screen.harness.step();
    let button = dom.button(COMPOSER_SEND).unwrap();
    assert!(button.label == "Stop" && !button.enabled);
    dom.press_button(COMPOSER_SEND);
    screen.harness.step();
    assert_eq!(screen.stops_sent(), 0);

    screen.harness.run_steps(8);
    assert!(dom.button(COMPOSER_SEND).unwrap().enabled);
    dom.press_button(COMPOSER_SEND);
    screen.harness.step();
    assert_eq!(screen.stops_sent(), 1);
}

// Given: words in the composer, so that the page's button is Queue, and a press on it
// When: the words go before the press is read, so that the button is Stop in that frame
// Then: the press is dropped: it was a press on Queue, not on the Stop shown now
#[test]
fn a_press_on_queue_is_not_read_as_a_press_on_stop() {
    let (mut screen, dom, _) = typing(PHONE);
    dom.type_text(COMPOSER, "queued");
    screen.harness.run_steps(2);
    assert_eq!(dom.button(COMPOSER_SEND).unwrap().label, "Queue");
    dom.press_button(COMPOSER_SEND);
    dom.set_value(COMPOSER, "");
    screen.harness.run_steps(2);
    assert_eq!(dom.button(COMPOSER_SEND).unwrap().label, "Stop");
    assert_eq!(screen.stops_sent(), 0);
    assert!(screen.sent_chats().is_empty());
}

mod send_lock;

/// A root that an automatic wake restarted and that failed again, on the Web's page button.
mod auto_restart {
    use workbench_protocol::{commands::ObservedStop, namespaces::ExecutionCommand};

    use super::*;

    /// Everything the screen has sent so far.
    fn sent(screen: &mut Screen) -> Vec<Command> {
        let mut sent = Vec::new();
        while let Ok(action) = screen.actions.try_recv() {
            if let Action::Command { command, .. } = action {
                sent.push(command);
            }
        }
        sent
    }

    fn set_run(screen: &mut Screen, phase: RunPhase, execution: Option<&str>) {
        {
            let mut shared = screen.shared.lock().unwrap();
            shared.cache.approvals.clear();
            shared.cache.questions.clear();
            shared.cache.threads.get_mut("thr-1").unwrap().state =
                workbench_protocol::views::ThreadState::Idle;
            let run = shared.cache.runs.get_mut("run-1").unwrap();
            run.phase = phase;
            run.automatic_wake_failure = execution.map(|id| RunId::new(id).unwrap());
        }
        screen.harness.run_steps(3);
    }

    /// The page button once the moment it was off for (a role that changed) has passed.
    fn settled_button(screen: &mut Screen, dom: &FakeDom) -> dom::fake::ButtonState {
        for _ in 0..30 {
            screen.harness.step();
            if dom
                .button(COMPOSER_SEND)
                .is_some_and(|button| button.enabled)
            {
                break;
            }
        }
        dom.button(COMPOSER_SEND).unwrap()
    }

    fn failed_after_a_restart(execution: &str) -> (Screen, FakeDom) {
        let (mut screen, dom, _) = typing(DESKTOP);
        set_run(&mut screen, RunPhase::Failed, Some(execution));
        let button = settled_button(&mut screen, &dom);
        assert!(button.label == "Stop" && button.danger && button.enabled);
        let _ = sent(&mut screen);
        (screen, dom)
    }

    // Given: the page button of a root that failed after an automatic restart
    // When: it is pressed, and Esc reaches the page's composer
    // Then: it is Stop and sends one StopChat naming the execution shown; Esc sends nothing
    #[test]
    fn the_page_button_stops_the_shown_execution_and_escape_does_not() {
        let (mut screen, dom) = failed_after_a_restart("exec-1");
        dom.press_key(egui::Key::Escape, egui::Modifiers::NONE);
        screen.harness.run_steps(3);
        assert!(sent(&mut screen).is_empty());
        dom.press_button(COMPOSER_SEND);
        screen.harness.run_steps(3);
        let commands = sent(&mut screen);
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Execution(ExecutionCommand::StopChat(stop))]
                    if stop.expected_root.as_str() == "run-1"
                        && stop.expected == ObservedStop::AutomaticWakeFailure {
                            execution: RunId::new("exec-1").unwrap()
                        }
            ),
            "{commands:?}"
        );
    }

    // Given: a root that failed plainly
    // When: the page button is pressed
    // Then: it is Continue, with the play icon, and sends the one ContinueChat the header sent
    #[test]
    fn the_page_button_continues_a_plain_failure() {
        let (mut screen, dom, _) = typing(DESKTOP);
        set_run(&mut screen, RunPhase::Failed, None);
        let button = settled_button(&mut screen, &dom);
        assert!(button.label == "Continue" && !button.danger);
        assert_eq!(button.icon, Some(dom::Icon::Play));
        let _ = sent(&mut screen);
        dom.press_button(COMPOSER_SEND);
        screen.harness.run_steps(3);
        let commands = sent(&mut screen);
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Conversation(ConversationCommand::ContinueChat(chat))]
                    if chat.thread.as_str() == "thr-1"
            ),
            "{commands:?}"
        );
    }

    // Given: the page button drawn for exec-1, the pointer went down on it
    // When: another execution failed (the same word, Stop, on the button), then the pointer is released
    // Then: nothing is sent; pressing what is shown now sends the StopChat of exec-2
    #[test]
    fn a_release_after_the_target_changed_is_not_a_press() {
        let (mut screen, dom) = failed_after_a_restart("exec-1");
        dom.pointer_down(COMPOSER_SEND);
        set_run(&mut screen, RunPhase::Failed, Some("exec-2"));
        dom.release(COMPOSER_SEND);
        let _ = settled_button(&mut screen, &dom);
        screen.harness.run_steps(3);
        assert!(sent(&mut screen).is_empty());

        // Down and release on the same target is a press.
        dom.pointer_down(COMPOSER_SEND);
        dom.release(COMPOSER_SEND);
        screen.harness.run_steps(3);
        let commands = sent(&mut screen);
        assert!(
            matches!(
                commands.as_slice(),
                [Command::Execution(ExecutionCommand::StopChat(stop))]
                    if stop.expected == ObservedStop::AutomaticWakeFailure {
                        execution: RunId::new("exec-2").unwrap()
                    }
            ),
            "{commands:?}"
        );
    }

    // Given: a click on the page button (no pointer down before it) whose frame has not been drawn
    // When: what the button acts on changes before that frame, with the same word on it
    //       (Stop of exec-1 then Stop of exec-2; Continue of one root then of the next)
    // Then: the click is dropped and nothing is sent
    #[test]
    fn a_click_waiting_for_its_frame_is_dropped_when_the_target_changes() {
        let (mut screen, dom) = failed_after_a_restart("exec-1");
        dom.press_button(COMPOSER_SEND);
        // Another execution failed before the frame that makes the command.
        {
            let mut shared = screen.shared.lock().unwrap();
            shared
                .cache
                .runs
                .get_mut("run-1")
                .unwrap()
                .automatic_wake_failure = Some(RunId::new("exec-2").unwrap());
        }
        screen.harness.run_steps(3);
        assert!(sent(&mut screen).is_empty());

        // The same word, Continue, for another thread.
        let (mut screen, dom, _) = typing(DESKTOP);
        set_run(&mut screen, RunPhase::Failed, None);
        let _ = settled_button(&mut screen, &dom);
        let _ = sent(&mut screen);
        dom.press_button(COMPOSER_SEND);
        {
            let state = screen.harness.state_mut();
            state.selected = Some(ThreadId::new("thr-7").unwrap());
        }
        screen.harness.run_steps(3);
        assert!(
            sent(&mut screen).is_empty(),
            "the press of thr-1's Continue must not continue another thread"
        );
    }
}

/// A phone on which the first message of a new conversation of evorch was just sent: the window,
/// the new thread and the message as it left.
fn first_message_on_a_phone() -> (Screen, FakeDom, MemoryDrafts, ThreadId, Action) {
    dom::uninstall();
    let dom = FakeDom::installed();
    let drafts = MemoryDrafts::installed();
    let mut screen = web_screen_from(PHONE, WebShell::default(), |shared| {
        shared.web_outbox.activate();
    });
    screen.settle();
    screen.harness.run_steps(2);
    screen.harness.get_by_label_contains("evorch, ").click();
    screen.settle();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label_contains("New conversation")
        .click();
    screen.settle();
    screen.harness.run_steps(3);
    let made =
        screen.shared.lock().unwrap().new_conversations[&ProjectId::new("proj-1").unwrap()].clone();
    dom.type_text(COMPOSER, "first words");
    screen.harness.run_steps(3);
    screen.settle();
    dom.press_button(COMPOSER_SEND);
    screen.harness.run_steps(3);
    let sent = std::iter::from_fn(|| screen.actions.try_recv().ok())
        .find(|action| matches!(action, Action::Command { .. }))
        .expect("the message left");
    (screen, dom, drafts, made, sent)
}

fn missing(screen: &Screen) -> bool {
    screen
        .harness
        .query_by_label("Conversation not found")
        .is_some()
}

// Given: the first message of a new conversation on a phone
// When: the core accepts it before or after it lists the thread
// Then: the page never says the conversation is not found
#[test]
fn an_accepted_conversation_is_not_reported_missing_on_a_phone() {
    for events_first in [false, true] {
        let (mut screen, _dom, _drafts, made, sent) = first_message_on_a_phone();
        let list = |screen: &mut Screen| {
            let event = listed(screen, made.as_str());
            apply(&screen.shared, vec![event]);
            screen.harness.run_steps(4);
            assert!(!missing(screen), "events first: {events_first}");
        };
        if events_first {
            list(&mut screen);
        }
        deliver_action(&screen.shared, &screen.harness.ctx, sent, Answer::Accept);
        screen.harness.run_steps(4);
        assert!(!missing(&screen), "events first: {events_first}");
        if !events_first {
            list(&mut screen);
        }
    }
}

// Given: a new conversation the core accepted and has not listed
// When: the person opens another conversation and comes back to the new one's address
// Then: the new conversation is the one on screen, and no message goes to the other one, before
//       or after the thread is listed
#[test]
fn the_address_of_an_accepted_conversation_leads_back_to_it_before_it_is_listed() {
    let (mut screen, dom, _drafts, made, sent) = first_message_on_a_phone();
    deliver_action(&screen.shared, &screen.harness.ctx, sent, Answer::Accept);
    screen.harness.run_steps(4);
    for thread in [ThreadId::new("thr-1").unwrap(), made.clone()] {
        screen
            .harness
            .state_mut()
            .web_shell_mut()
            .unwrap()
            .go(Route::Conversation(thread.clone()));
        screen.harness.run_steps(6);
        assert_eq!(screen.harness.state().selected.as_ref(), Some(&thread));
    }

    dom.type_text(COMPOSER, "again");
    screen.harness.run_steps(3);
    dom.press_button(COMPOSER_SEND);
    screen.harness.run_steps(3);
    assert!(screen.sent_chats().is_empty(), "not listed yet");

    let event = listed(&screen, made.as_str());
    apply(&screen.shared, vec![event]);
    screen.harness.run_steps(6);
    dom.press_button(COMPOSER_SEND);
    screen.harness.run_steps(3);
    let sent: Vec<_> = std::iter::from_fn(|| screen.actions.try_recv().ok())
        .filter_map(|action| match action {
            Action::Command {
                command: Command::Conversation(ConversationCommand::SendChat(chat)),
                ..
            } => Some(chat.thread),
            _ => None,
        })
        .collect();
    assert_eq!(sent, [made]);
}
