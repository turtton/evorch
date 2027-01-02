//! The desktop's send: the composer keeps the words, locked, from the frame of the click until
//! the core answers; what was not taken in waits in a bubble. Waits are frames and the client's
//! queue only.
use egui::Key;
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::commands::{Command, CommandDisposition, CommandReply};
use workbench_protocol::envelope::{ReplyPayload, ReplyResult};
use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
use workbench_protocol::ids::RequestId;
use workbench_protocol::namespaces::ConversationCommand;

use super::composer::file;
use super::*;
use crate::core_client::connection::test_paths;
use crate::core_client::conversation::{Reattach, layout_probe};

mod lock;
mod row;

const BUBBLE: &str = "Message not yet in the conversation";
const RESTORE: &str = "Restore to composer";

/// thr-1 with no run, so that the composer's button is Send.
fn idle_from(patch: impl FnOnce(&mut Shared)) -> Screen {
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.runs.remove("run-1");
            shared.cache.approvals.clear();
            shared.cache.questions.clear();
            patch(shared);
        },
    );
    screen.settle();
    screen
}

fn idle() -> Screen {
    idle_from(|_| ())
}

/// The screen of a new conversation of the project, and its thread.
fn new_conversation() -> (Screen, String) {
    let mut screen = idle();
    screen.open_new_conversation("evorch");
    let thread = screen.new_thread_of("proj-1");
    (screen, thread)
}

fn type_message(screen: &mut Screen, text: &str) {
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Message").type_text(text);
    screen.harness.run_steps(2);
}

/// The frame that handles a click of `label`.
fn click_frame(screen: &mut Screen, label: &str) {
    screen.harness.get_by_label(label).click();
    screen.harness.step();
}

/// The frame that handles Enter going down; the key is released in a frame of its own.
fn enter_down(screen: &mut Screen) {
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.harness.key_down(Key::Enter);
    screen.harness.step();
}

fn enter_up(screen: &mut Screen) {
    screen.harness.key_up(Key::Enter);
    screen.harness.step();
}

/// Makes what would be two passes of a frame two frames, to act between them.
fn one_pass(screen: &Screen) {
    screen
        .harness
        .ctx
        .options_mut(|options| options.max_passes = std::num::NonZeroUsize::MIN);
}

/// The commands queued so far.
fn queued_now(screen: &mut Screen) -> Vec<Command> {
    std::iter::from_fn(|| screen.actions.try_recv().ok())
        .filter_map(|action| match action {
            Action::Command { command, .. } => Some(command),
            _ => None,
        })
        .collect()
}

/// The next queued command, with the draft it was made from, as the connection takes it.
fn take_queued(screen: &mut Screen) -> (Command, Option<(String, u64)>) {
    std::iter::from_fn(|| screen.actions.try_recv().ok())
        .find_map(|action| match action {
            Action::Command { command, draft } => Some((command, draft)),
            _ => None,
        })
        .expect("a command was queued")
}

fn accepted(disposition: CommandDisposition) -> ReplyResult {
    let mut reply = CommandReply::accepted();
    reply.disposition = disposition;
    ReplyResult::Success(ReplyPayload::Command(reply))
}

fn rejected(reason: &str) -> ReplyResult {
    ReplyResult::Error(WorkbenchError::new(
        ErrorCode::Internal,
        reason,
        RetryAdvice::Never,
    ))
}

fn run<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// The connection sends the queued command and the core answers it with `reply`.
fn answer_queued(screen: &mut Screen, reply: ReplyResult) {
    let (command, draft) = take_queued(screen);
    let ctx = screen.harness.ctx.clone();
    run(test_paths::settle_queued(
        &screen.shared,
        &ctx,
        command,
        draft,
        reply,
    ));
    screen.harness.run_steps(2);
}

/// The connection sends the queued command and is cut before the answer.
fn lose_queued(screen: &mut Screen) {
    let (command, draft) = take_queued(screen);
    let ctx = screen.harness.ctx.clone();
    run(test_paths::lose_queued(
        &screen.shared,
        &ctx,
        command,
        draft,
    ));
    screen.harness.run_steps(2);
}

/// The colour a painted text has on screen, its opacity included.
fn text_colour(screen: &Screen, words: &str) -> egui::Color32 {
    fn colour(shape: &egui::Shape, words: &str) -> Option<egui::Color32> {
        match shape {
            egui::Shape::Text(text) if text.galley.text() == words => {
                // Fading rewrites the painted vertices, not the job the text was laid out from.
                let painted = text.galley.rows[0].row.visuals.mesh.vertices[0].color;
                let base =
                    text.override_text_color
                        .unwrap_or(if painted == egui::Color32::PLACEHOLDER {
                            text.fallback_color
                        } else {
                            painted
                        });
                Some(base.gamma_multiply(text.opacity_factor))
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| colour(shape, words)),
            _ => None,
        }
    }
    screen
        .harness
        .output()
        .shapes
        .iter()
        .find_map(|clipped| colour(&clipped.shape, words))
        .unwrap_or_else(|| panic!("{words} is painted"))
}

fn composer_locked(screen: &Screen) -> bool {
    screen
        .harness
        .get_by_label("Message")
        .accesskit_node()
        .is_read_only()
}

/// The texts the last frame put on the clipboard.
fn copied(screen: &Screen) -> Vec<String> {
    screen
        .harness
        .output()
        .platform_output
        .commands
        .iter()
        .filter_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn bubbles(screen: &Screen) -> usize {
    screen.harness.query_all_by_label(BUBBLE).count()
}

fn bubble_shows(screen: &Screen, part: &str) -> bool {
    screen
        .harness
        .query_all_by_label(BUBBLE)
        .any(|bubble| bubble.query_all_by_label_contains(part).next().is_some())
}

fn shows_part(screen: &Screen, part: &str) -> bool {
    screen
        .harness
        .query_all_by_label_contains(part)
        .next()
        .is_some()
}

fn click_in_bubble(screen: &mut Screen, button: &str) {
    screen
        .harness
        .get_by_label(BUBBLE)
        .get_by_label(button)
        .click();
    screen.harness.step();
}

fn composer_text(screen: &Screen) -> String {
    screen
        .harness
        .get_by_label("Message")
        .accesskit_node()
        .value()
        .unwrap_or_default()
}

fn reattach_of(screen: &Screen, thread: &str) -> Reattach {
    screen.shared.lock().unwrap().drafts[thread]
        .reattach
        .clone()
}

fn set_reattach(screen: &Screen, thread: &str, reattach: Reattach) {
    let mut shared = screen.shared.lock().unwrap();
    shared.drafts.get_mut(thread).unwrap().reattach = reattach;
}

fn submission(screen: &Screen) -> String {
    let shared = screen.shared.lock().unwrap();
    shared.web_outbox.entries()[0].submission.clone().unwrap()
}

/// What the actor does when the core refuses the only waiting message.
fn refuse(screen: &mut Screen, thread: &str, reason: &str) {
    let submission = submission(screen);
    let mut shared = screen.shared.lock().unwrap();
    shared.sending.remove(thread);
    shared.web_outbox.desktop_refused(&submission, reason);
    drop(shared);
    screen.harness.run_steps(2);
    assert!(!composer_locked(screen));
}

/// What the actor does when the reply to the only waiting message is lost with the connection.
fn lose_reply(screen: &mut Screen) {
    let submission = submission(screen);
    let request = RequestId::new("r-1").unwrap();
    let mut shared = screen.shared.lock().unwrap();
    shared.outcome_unknown.insert(request.to_string());
    shared.web_outbox.desktop_unconfirmed(&submission, &request);
    shared.disconnect();
    drop(shared);
    screen.harness.run_steps(2);
    assert!(!composer_locked(screen));
}

fn chats(commands: &[Command]) -> usize {
    commands
        .iter()
        .filter(|command| {
            matches!(
                command,
                Command::Conversation(
                    ConversationCommand::SendChat(_) | ConversationCommand::CreateExecution(_)
                )
            )
        })
        .count()
}

// Given: a typed message
// When: Send is clicked, and separately Enter is pressed
// Then: that frame keeps it in the composer, read-only, with the button off and spinning; no
//       bubble says it is sending, and one message is queued
#[test]
fn a_sent_message_stays_in_the_locked_composer_in_the_click_frame() {
    for by_enter in [false, true] {
        let mut screen = idle();
        type_message(&mut screen, "held words");
        queued_now(&mut screen);
        if by_enter {
            enter_down(&mut screen);
        } else {
            click_frame(&mut screen, "Send");
        }
        screen.capture(if by_enter { "enter" } else { "locked" });
        assert_eq!(bubbles(&screen), 0, "enter: {by_enter}");
        assert!(!shows_part(&screen, "Sending…"));
        assert_eq!(composer_text(&screen), "held words");
        assert!(composer_locked(&screen));
        assert!(is_off(&screen, "Send"));
        screen.harness.get_by_label("Sending the message");
        assert_eq!(screen.draft("thr-1"), "");
        let sent = queued_now(&mut screen);
        let [Command::Conversation(ConversationCommand::SendChat(chat))] = sent.as_slice() else {
            panic!("one message was expected: {sent:?}");
        };
        assert_eq!(chat.submission_id.to_string(), submission(&screen));
        assert_eq!(chat.text, "held words");
    }
}

#[test]
fn a_sent_message_is_at_the_end_of_a_long_followed_conversation_once_accepted() {
    let mut screen = idle_from(|shared| {
        shared.cache.history.insert(
            "thr-1".into(),
            (0..200)
                .map(|index| message(index, "user", &format!("earlier row {index}")))
                .collect(),
        );
    });
    screen.harness.run_steps(4);
    type_message(&mut screen, "newest words");
    click_frame(&mut screen, "Send");
    answer_queued(&mut screen, accepted(CommandDisposition::Accepted));
    let log = layout_probe::rect(&screen.harness.ctx, layout_probe::Slot::Log).unwrap();
    let text = screen
        .harness
        .get_by_label(BUBBLE)
        .get_by_label("You: newest words")
        .rect();
    assert!(log.contains_rect(text), "{text:?} in {log:?}");
}

#[test]
fn nothing_is_queued_in_the_pass_that_handles_the_click() {
    let mut screen = idle();
    one_pass(&screen);
    type_message(&mut screen, "held words");
    queued_now(&mut screen);
    click_frame(&mut screen, "Send");
    assert!(queued_now(&mut screen).is_empty());
    assert!(screen.harness.state().conversation.held.is_some());
    // The input was drawn before the send was decided: it holds the words, once.
    assert_eq!(composer_text(&screen), "held words");
    assert_eq!(bubbles(&screen), 0);
    screen.harness.step();
    assert_eq!(chats(&queued_now(&mut screen)), 1);
    assert!(screen.harness.state().conversation.held.is_none());
    assert!(composer_locked(&screen));
    assert_eq!(composer_text(&screen), "held words");
}

// Given: a sent message the core has not answered
// When: more is typed and Enter is pressed again, at once and after the button's own lock ran out
// Then: nothing more enters the composer, and one message was sent
#[test]
fn pressing_send_twice_sends_one_message() {
    let mut screen = idle();
    type_message(&mut screen, "first");
    queued_now(&mut screen);
    enter_down(&mut screen);
    assert_eq!(chats(&queued_now(&mut screen)), 1);
    enter_up(&mut screen);
    type_message(&mut screen, "second");
    enter_down(&mut screen);
    enter_up(&mut screen);
    // Simulated time passes the button's lock, in frames only.
    screen.harness.run_steps(8);
    assert!(is_off(&screen, "Send"));
    enter_down(&mut screen);
    enter_up(&mut screen);
    assert_eq!(chats(&queued_now(&mut screen)), 0);
    assert_eq!(screen.draft("thr-1"), "");
    assert_eq!(composer_text(&screen), "first");
    assert_eq!(bubbles(&screen), 0);
}

fn is_off(screen: &Screen, button: &str) -> bool {
    screen
        .harness
        .get_by_label(button)
        .accesskit_node()
        .is_disabled()
}

#[test]
fn a_message_the_queue_could_not_take_is_not_sent_and_keeps_its_files() {
    let mut screen = idle_from(|shared| {
        shared
            .attachment_drafts
            .insert("thr-1".into(), vec![file("a", true, false)]);
    });
    type_message(&mut screen, "held words");
    queued_now(&mut screen);
    while screen
        .harness
        .state()
        .actions
        .try_send(Action::Reconnect)
        .is_ok()
    {}
    click_frame(&mut screen, "Send");
    assert!(bubble_shows(&screen, "held words"));
    assert!(bubble_shows(
        &screen,
        "Not sent: The client's send queue is full"
    ));
    assert!(queued_now(&mut screen).is_empty());
    assert!(!composer_locked(&screen));
    let shared = screen.shared.lock().unwrap();
    assert!(!shared.sending.contains("thr-1"));
    assert_eq!(shared.attachment_drafts["thr-1"].len(), 1);
}

// Given: a refused message that carried a reattach note, and new words in the composer
// When: Restore to composer is pressed
// Then: the words follow the new ones and the note is back, once
#[test]
fn restore_merges_the_words_and_the_reattach_note_once() {
    let mut screen = idle();
    type_message(&mut screen, "old words");
    set_reattach(&screen, "thr-1", Reattach::from_counts(1, 2));
    click_frame(&mut screen, "Send");
    assert!(reattach_of(&screen, "thr-1").is_empty());
    refuse(&mut screen, "thr-1", "nope");
    assert!(bubble_shows(&screen, "Not sent: nope"));
    type_message(&mut screen, "new");
    click_in_bubble(&mut screen, RESTORE);
    screen.harness.run_steps(2);
    assert_eq!(composer_text(&screen), "new\nold words");
    assert_eq!(reattach_of(&screen, "thr-1"), Reattach::from_counts(1, 2));
    assert_eq!(bubbles(&screen), 0);
    assert!(screen.harness.query_by_label(RESTORE).is_none());
}

// Given: a message on its way in one conversation
// When: another one is opened, typed in, and the first one is opened again
// Then: only the first one's composer is locked
#[test]
fn the_lock_belongs_to_the_conversation_that_sent() {
    let mut screen = idle();
    type_message(&mut screen, "held words");
    click_frame(&mut screen, "Send");
    screen.select_thread("Refactor storage writer");
    assert_eq!(bubbles(&screen), 0);
    assert!(!composer_locked(&screen));
    assert_eq!(composer_text(&screen), "");
    type_message(&mut screen, "elsewhere");
    assert_eq!(composer_text(&screen), "elsewhere");
    screen.select_thread("Fix login redirect");
    assert!(composer_locked(&screen));
    assert_eq!(composer_text(&screen), "held words");
}

#[test]
fn a_refusal_after_switching_threads_stays_with_its_thread() {
    let mut screen = idle();
    type_message(&mut screen, "held words");
    click_frame(&mut screen, "Send");
    screen.select_thread("Refactor storage writer");
    refuse(&mut screen, "thr-1", "nope");
    assert_eq!(bubbles(&screen), 0);
    screen.select_thread("Fix login redirect");
    assert!(bubble_shows(&screen, "Not sent: nope"));
}

#[test]
fn the_first_message_of_a_new_conversation_stays_in_the_locked_composer() {
    let (mut screen, thread) = new_conversation();
    type_message(&mut screen, "first words");
    queued_now(&mut screen);
    enter_down(&mut screen);
    assert_eq!(bubbles(&screen), 0);
    assert!(!shows_part(&screen, "Sending…"));
    assert!(composer_locked(&screen));
    assert_eq!(composer_text(&screen), "first words");
    let painted: Vec<_> = screen
        .harness
        .output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) if text.galley.text().contains("first words") => {
                Some((text.visual_bounding_rect(), clipped.clip_rect))
            }
            _ => None,
        })
        .collect();
    assert_eq!(painted.len(), 1, "{painted:?}");
    assert!(painted[0].1.contains_rect(painted[0].0), "{painted:?}");
    let sent = queued_now(&mut screen);
    assert!(
        matches!(
            sent.as_slice(),
            [Command::Conversation(ConversationCommand::CreateExecution(chat))]
                if chat.thread.as_str() == thread
        ),
        "{sent:?}"
    );
}

#[test]
fn a_refused_first_message_is_not_sent_on_the_new_conversation() {
    let (mut screen, thread) = new_conversation();
    type_message(&mut screen, "first words");
    click_frame(&mut screen, "Send");
    refuse(&mut screen, &thread, "nope");
    assert!(bubble_shows(&screen, "Not sent: nope"));
    assert_eq!(screen.new_thread_of("proj-1"), thread);
    click_in_bubble(&mut screen, RESTORE);
    screen.harness.run_steps(2);
    assert_eq!(composer_text(&screen), "first words");
    assert_eq!(bubbles(&screen), 0);
}

/// The folded bubble of an unconfirmed message: its status and Copy, and nothing else.
fn assert_folded(screen: &mut Screen, text: &str) {
    screen.capture("unconfirmed");
    assert_eq!(bubbles(screen), 1);
    assert!(!shows_part(screen, text));
    assert!(bubble_shows(screen, "Unconfirmed: no answer came"));
    let bubble = screen.harness.get_by_label(BUBBLE);
    bubble.get_by_label("Copy");
    for button in [RESTORE, "Resend", "Dismiss"] {
        assert!(bubble.query_by_label(button).is_none(), "{button}");
    }
}

#[test]
fn an_unconfirmed_first_message_is_folded_with_copy_only_on_the_new_conversation() {
    let (mut screen, thread) = new_conversation();
    type_message(&mut screen, "first words");
    click_frame(&mut screen, "Send");
    queued_now(&mut screen);
    lose_reply(&mut screen);
    assert_eq!(screen.new_thread_of("proj-1"), thread);
    assert_folded(&mut screen, "first words");
    click_in_bubble(&mut screen, "Copy");
    assert_eq!(copied(&screen), ["first words"]);
    assert!(queued_now(&mut screen).is_empty());
    assert!(!screen.shared.lock().unwrap().connected);
}

#[test]
fn an_unconfirmed_message_on_a_thread_is_folded_with_copy_only() {
    let mut screen = idle();
    type_message(&mut screen, "held words");
    click_frame(&mut screen, "Send");
    queued_now(&mut screen);
    lose_reply(&mut screen);
    assert_folded(&mut screen, "held words");
    click_in_bubble(&mut screen, "Copy");
    assert_eq!(copied(&screen), ["held words"]);
    assert!(queued_now(&mut screen).is_empty());

    // Connected again, and the receipt still does not say.
    screen.shared.lock().unwrap().connected = true;
    screen.harness.run_steps(2);
    assert!(screen.shared.lock().unwrap().sending.contains("thr-1"));
    type_message(&mut screen, "second");
    screen.harness.run_steps(8);
    assert!(is_off(&screen, "Send"));
    enter_down(&mut screen);
    enter_up(&mut screen);
    assert_eq!(chats(&queued_now(&mut screen)), 0);
    assert_eq!(screen.draft("thr-1"), "second");
    assert_folded(&mut screen, "held words");
}

/// What can happen between the pass that holds a message and the pass that would queue it.
#[derive(Debug, Clone, Copy)]
enum Between {
    Install,
    Disconnect,
    EpochChange,
    FileChange,
}

fn happen(screen: &Screen, thread: &str, between: Between) {
    if matches!(between, Between::Install) {
        super::history_refresh::replace_with_snapshot(screen, |_| {});
        return;
    }
    let mut shared = screen.shared.lock().unwrap();
    match between {
        Between::Disconnect => shared.disconnect(),
        Between::EpochChange => shared.cache.at(EventCursor {
            core_epoch: InstanceEpoch(99),
            sequence: Sequence(0),
        }),
        Between::FileChange => {
            shared.attachment_drafts.get_mut(thread).unwrap()[0].reference = None;
        }
        Between::Install => unreachable!(),
    }
}

/// Holds "held words" of `thread` with a ready file and a reattach note, and lets `between`
/// happen before the next pass.
fn hold_then(screen: &mut Screen, thread: &str, between: Between) {
    screen
        .shared
        .lock()
        .unwrap()
        .attachment_drafts
        .insert(thread.into(), vec![file("a", true, false)]);
    one_pass(screen);
    type_message(screen, "held words");
    set_reattach(screen, thread, Reattach::from_counts(1, 2));
    queued_now(screen);
    click_frame(screen, "Send");
    assert!(screen.harness.state().conversation.held.is_some());
    happen(screen, thread, between);
    screen.harness.step();
}

fn assert_held_back(screen: &mut Screen, thread: &str, between: Between) {
    let reason = match between {
        Between::Install | Between::EpochChange => "the session was read again",
        Between::Disconnect => "the core is disconnected",
        Between::FileChange => "its files changed",
    };
    assert!(
        bubble_shows(screen, &format!("Not sent: {reason}")),
        "{between:?}"
    );
    assert!(bubble_shows(screen, "held words"));
    assert!(queued_now(screen).is_empty(), "{between:?}");
    let shared = screen.shared.lock().unwrap();
    assert!(!shared.sending.contains(thread));
    assert_eq!(shared.attachment_drafts[thread].len(), 1);
}

/// Copy and Restore to composer work while the window is not connected, and send nothing.
fn assert_local_buttons_work_disconnected(screen: &mut Screen, thread: &str) {
    screen.harness.run_steps(2);
    screen.capture("not-sent-disconnected");
    click_in_bubble(screen, "Copy");
    assert_eq!(copied(screen), ["held words"]);
    click_in_bubble(screen, RESTORE);
    screen.harness.run_steps(2);
    assert_eq!(screen.draft(thread), "held words");
    assert_eq!(reattach_of(screen, thread), Reattach::from_counts(1, 2));
    assert_eq!(bubbles(screen), 0);
    assert!(queued_now(screen).is_empty());
    assert!(!screen.shared.lock().unwrap().connected);
}

#[test]
fn a_held_message_is_not_sent_after_install() {
    let mut screen = idle();
    hold_then(&mut screen, "thr-1", Between::Install);
    assert_held_back(&mut screen, "thr-1", Between::Install);
}

#[test]
fn a_held_message_is_not_sent_after_disconnect() {
    let mut screen = idle();
    hold_then(&mut screen, "thr-1", Between::Disconnect);
    assert_held_back(&mut screen, "thr-1", Between::Disconnect);
    assert_local_buttons_work_disconnected(&mut screen, "thr-1");
}

#[test]
fn a_held_message_is_not_sent_after_epoch_change() {
    let mut screen = idle();
    hold_then(&mut screen, "thr-1", Between::EpochChange);
    assert_held_back(&mut screen, "thr-1", Between::EpochChange);
}

#[test]
fn a_held_message_is_not_sent_after_file_change() {
    let mut screen = idle();
    hold_then(&mut screen, "thr-1", Between::FileChange);
    assert_held_back(&mut screen, "thr-1", Between::FileChange);
}

#[test]
fn a_held_message_keeps_new_typing_and_its_own_reattach_note() {
    let mut screen = idle();
    one_pass(&screen);
    type_message(&mut screen, "held words");
    set_reattach(&screen, "thr-1", Reattach::from_counts(1, 2));
    // The reattach note moves the button; with one pass a frame, draw it before aiming.
    screen.harness.run_steps(2);
    queued_now(&mut screen);
    click_frame(&mut screen, "Send");
    assert!(screen.harness.state().conversation.held.is_some());
    {
        let mut shared = screen.shared.lock().unwrap();
        let draft = shared.drafts.get_mut("thr-1").unwrap();
        draft.text = "new".into();
        draft.revision += 1;
    }
    screen.harness.step();
    assert!(bubble_shows(&screen, "Not sent: the message changed"));
    assert!(bubble_shows(&screen, "held words"));
    assert!(queued_now(&mut screen).is_empty());
    assert_eq!(screen.draft("thr-1"), "new");
    assert!(reattach_of(&screen, "thr-1").is_empty());
    screen.harness.run_steps(2);
    click_in_bubble(&mut screen, RESTORE);
    assert_eq!(screen.draft("thr-1"), "new\nheld words");
    assert_eq!(reattach_of(&screen, "thr-1"), Reattach::from_counts(1, 2));
}

#[test]
fn a_held_first_message_is_not_sent_after_install() {
    let (mut screen, thread) = new_conversation();
    hold_then(&mut screen, &thread, Between::Install);
    assert_held_back(&mut screen, &thread, Between::Install);
    assert_eq!(screen.new_thread_of("proj-1"), thread);
}

#[test]
fn a_held_first_message_is_not_sent_after_disconnect() {
    let (mut screen, thread) = new_conversation();
    hold_then(&mut screen, &thread, Between::Disconnect);
    assert_held_back(&mut screen, &thread, Between::Disconnect);
    assert_local_buttons_work_disconnected(&mut screen, &thread);
    assert_eq!(screen.new_thread_of("proj-1"), thread);
}

#[test]
fn a_held_first_message_is_not_sent_after_epoch_change() {
    let (mut screen, thread) = new_conversation();
    hold_then(&mut screen, &thread, Between::EpochChange);
    assert_held_back(&mut screen, &thread, Between::EpochChange);
    assert_eq!(screen.new_thread_of("proj-1"), thread);
}
