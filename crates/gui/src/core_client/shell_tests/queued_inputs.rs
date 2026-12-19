//! Edit and Restore of queued follow-ups in the conversation (ADR 0045 E7): what the rows
//! offer, what reaches the composer and when, and the "Re-attach" hint.
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;
use workbench_protocol::commands::{Command, CommandReply};
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::namespaces::conversation::InputDraft;
use workbench_protocol::namespaces::{ConversationCommand, ConversationQuery, ConversationReply};
use workbench_protocol::views::InputReceipt;

use super::*;
use crate::attachments::AttachmentFile;
use crate::core_client::attachments::ClientAttachmentDraft;
use crate::core_client::conversation::SEND_SOONER_ABOUT;

fn receipt(id: &str, state: &str, images: u32, attachments: u32) -> InputReceipt {
    view(json!({
        "submission_id": id, "thread": "thr-1", "run": "run-1", "state": state,
        "revision": "1", "sent_by": {"actor": "human", "surface": "desktop", "client_id": "c-1"},
        "preview": {
            "text": format!("words of {id}"), "truncated": false,
            "image_count": images, "attachment_count": attachments,
        },
    }))
}

fn queue_screen() -> Screen {
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            for (id, state, images, attachments) in [
                ("sub-a", "accepted", 2, 3),
                ("sub-b", "dropped", 0, 0),
                ("sub-c", "unknown", 1, 1),
            ] {
                shared
                    .cache
                    .merge_receipt(receipt(id, state, images, attachments));
            }
        },
    );
    screen.settle();
    screen
}

fn draft_of(id: &str, state: &str, images: u32, attachments: u32) -> InputDraft {
    view(json!({
        "thread": "thr-1", "submission_id": id, "run": "run-1", "state": state,
        "text": format!("words of {id}"), "image_count": images, "attachment_count": attachments,
    }))
}

impl Screen {
    /// What the execution feature sent since the last call, as (tag, request).
    fn execution_requests(&mut self) -> Vec<(u64, FeatureRequest)> {
        self.harness.run_steps(2);
        self.settle()
            .into_iter()
            .filter_map(|action| match action {
                Action::Feature(FeatureAction {
                    feature: FeatureId::Execution,
                    tag,
                    request,
                }) => Some((tag, request)),
                _ => None,
            })
            .collect()
    }

    fn answer(&mut self, tag: u64, reply: FeatureReply) {
        self.shared
            .lock()
            .unwrap()
            .features
            .reply(FeatureId::Execution, tag, reply);
        self.harness.run_steps(3);
    }

    fn composer_text(&self) -> String {
        self.shared
            .lock()
            .unwrap()
            .drafts
            .get("thr-1")
            .map(|draft| draft.text.clone())
            .unwrap_or_default()
    }

    /// Presses `button` and answers the read of the words with `draft`; returns what is sent
    /// next.
    fn press_and_read(
        &mut self,
        button: &str,
        nth: usize,
        draft: InputDraft,
    ) -> Vec<(u64, FeatureRequest)> {
        self.press_and_read_without_drawing(button, nth, draft);
        self.execution_requests()
    }

    fn request_draft(&mut self, button: &str, nth: usize, draft: &InputDraft) -> u64 {
        self.harness
            .get_all_by_label(button)
            .nth(nth)
            .unwrap()
            .click();
        let sent = self.execution_requests();
        let [
            (
                tag,
                FeatureRequest::Query(Query::Conversation(ConversationQuery::GetInputDraft(get))),
            ),
        ] = sent.as_slice()
        else {
            panic!("one read of the words, got {} requests", sent.len());
        };
        assert_eq!(get.submission_id, draft.submission_id);
        *tag
    }

    fn reply_draft(&mut self, tag: u64, draft: InputDraft) {
        self.shared.lock().unwrap().features.reply(
            FeatureId::Execution,
            tag,
            FeatureReply::Query(Ok(QueryReply::Conversation(ConversationReply::InputDraft(
                draft,
            )))),
        );
    }

    /// Reply without drawing a frame so the caller controls when it is handled.
    fn press_and_read_without_drawing(&mut self, button: &str, nth: usize, draft: InputDraft) {
        let tag = self.request_draft(button, nth, &draft);
        self.reply_draft(tag, draft);
    }
}

fn is_withdraw(request: &FeatureRequest) -> bool {
    matches!(
        request,
        FeatureRequest::Command(Command::Conversation(
            ConversationCommand::WithdrawFollowUp(_)
        ))
    )
}

// Given: queued, dropped and unknown follow-ups of thr-1 with their previews
// Then: the queued one offers Withdraw and Edit, the others Restore, each with its text
#[test]
fn the_queue_shows_previews_and_the_buttons_of_each_state() {
    let screen = queue_screen();

    screen.harness.get_by_label_contains("words of sub-a");
    screen.harness.get_by_label_contains("[3 attachments]");
    screen.harness.get_by_label("Withdraw");
    screen.harness.get_by_label("Edit");
    assert_eq!(screen.harness.get_all_by_label("Restore").count(), 2);
}

// Given: dropped follow-ups of thr-1: one the intake check refused with its words kept, one
//        refused whose words the core does not hold, and one dropped without a reason
// Then: both refused rows say they were not delivered; only the ones with words offer Restore
#[test]
fn a_refused_follow_up_says_so_and_offers_restore_only_when_its_words_are_kept() {
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        super::super::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            let refused = |id: &str, preview: Option<&str>| {
                let mut value = json!({
                    "submission_id": id, "thread": "thr-1", "run": "run-1", "state": "dropped",
                    "revision": "1",
                    "sent_by": {"actor": "human", "surface": "desktop", "client_id": "c-1"},
                    "not_delivered": "intake_unverified",
                });
                if let Some(text) = preview {
                    value["preview"] = json!({
                        "text": text, "truncated": false, "image_count": 0, "attachment_count": 0,
                    });
                }
                view::<InputReceipt>(value)
            };
            shared
                .cache
                .merge_receipt(refused("sub-kept", Some("words kept")));
            shared.cache.merge_receipt(refused("sub-bare", None));
            shared
                .cache
                .merge_receipt(receipt("sub-plain", "dropped", 0, 0));
        },
    );
    screen.settle();

    assert_eq!(
        screen
            .harness
            .get_all_by_label_contains("Not delivered \u{2014} the intake could not be verified")
            .count(),
        2
    );
    assert_eq!(
        screen
            .harness
            .get_all_by_label_contains("Follow-up dropped")
            .count(),
        1
    );
    assert_eq!(screen.harness.get_all_by_label("Restore").count(), 2);
}

// Given: dropped and unknown inputs in the queue, but no accepted input
// Then: Send sooner is absent; after an accepted input appears it is shown and sends the
//       same next-turn delivery command as the header action
#[test]
fn send_sooner_requires_an_accepted_queue_and_delivers_it_next_turn() {
    let mut screen = queue_screen();
    screen.shared.lock().unwrap().cache.receipts.remove("sub-a");
    screen.harness.run_steps(3);
    assert!(screen.harness.query_by_label("Send sooner").is_none());

    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .merge_receipt(receipt("sub-a", "accepted", 2, 3));
    screen.harness.run_steps(3);
    screen.capture("queued-input-send-sooner");
    let sooner = screen.harness.get_by_label("Send sooner");
    assert_eq!(
        sooner.accesskit_node().description().as_deref(),
        Some(SEND_SOONER_ABOUT)
    );
    sooner.hover();
    screen.harness.run_steps(6);
    screen.harness.get_by_label(SEND_SOONER_ABOUT);

    while screen.actions.try_recv().is_ok() {}
    screen.harness.get_by_label("Send sooner").click();
    screen.harness.run_steps(3);
    let mut sent = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Command { command, .. } = action {
            sent.push(command);
        }
    }
    assert!(
        matches!(
            sent.as_slice(),
            [Command::Conversation(
                ConversationCommand::DeliverFollowUpsNextTurn(target)
            )] if target.thread.as_str() == "thr-1"
        ),
        "{sent:?}"
    );
}

// Given: a queued follow-up with two images and a file
// When: Edit is pressed and the core takes the input back
// Then: the composer is untouched until the withdrawal is confirmed, then holds the text,
//       and the hint asks for the 2 images and the other file again
#[test]
fn edit_puts_the_text_in_the_composer_only_after_the_withdrawal_succeeded() {
    let mut screen = queue_screen();

    let next = screen.press_and_read("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    let [(tag, request)] = next.as_slice() else {
        panic!("one withdrawal, got {} requests", next.len());
    };
    assert!(is_withdraw(request), "{request:?}");
    assert_eq!(
        screen.composer_text(),
        "",
        "nothing changes before the core answers"
    );

    screen.answer(*tag, FeatureReply::Command(Ok(CommandReply::accepted())));

    assert_eq!(screen.composer_text(), "words of sub-a");
    screen.harness.get_by_label("Re-attach 2 images");
    screen.harness.get_by_label("Re-attach 1 file");
}

// Given: an Edit whose withdrawal found no matching input (even if the receipt still says
//        Accepted), or conflicted because the input had already been consumed
// Then: the composer, hint and queue row are unchanged, and the notice does not assume delivery
#[test]
fn a_refused_withdrawal_leaves_the_composer_and_queue_alone() {
    for (code, reason, notice) in [
        (
            ErrorCode::NotFound,
            "unknown queued message",
            "The input to take back was not found. Edit was not applied, and delivery could not be confirmed.",
        ),
        (
            ErrorCode::Conflict,
            "message already consumed or withdrawn",
            "The input is no longer available to take back. Edit was not applied, and delivery could not be confirmed.",
        ),
    ] {
        let mut screen = queue_screen();
        let next = screen.press_and_read("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
        let [(tag, request)] = next.as_slice() else {
            panic!("one withdrawal, got {} requests", next.len());
        };
        assert!(is_withdraw(request), "{request:?}");
        let refused = FeatureError {
            code: Some(code),
            ..FeatureError::new(reason)
        };

        screen.answer(*tag, FeatureReply::Command(Err(refused)));

        assert_eq!(screen.composer_text(), "");
        screen.harness.get_by_label(notice);
        assert!(
            screen
                .harness
                .query_by_label_contains("Re-attach")
                .is_none()
        );
        assert_eq!(
            screen.shared.lock().unwrap().cache.receipts.get("sub-a"),
            Some(&receipt("sub-a", "accepted", 2, 3)),
        );
        screen.harness.get_by_label_contains("Queued follow-up");
        screen.harness.get_by_label_contains("words of sub-a");
        screen.harness.get_by_label("Edit");
    }
}

// Given: a dropped and an unknown follow-up
// When: each is restored
// Then: the text is copied without any withdrawal and nothing is sent
#[test]
fn restore_copies_the_text_of_a_dropped_or_unknown_input_without_withdrawing() {
    for (nth, id, state, images, attachments) in
        [(0, "sub-b", "dropped", 0, 0), (1, "sub-c", "unknown", 1, 1)]
    {
        let mut screen = queue_screen();

        let next = screen.press_and_read("Restore", nth, draft_of(id, state, images, attachments));

        assert!(next.is_empty(), "{id}: nothing else is sent: {next:?}");
        assert_eq!(screen.composer_text(), format!("words of {id}"));
        if images > 0 {
            screen.harness.get_by_label("Re-attach 1 image");
        } else {
            assert!(
                screen
                    .harness
                    .query_by_label_contains("Re-attach")
                    .is_none()
            );
        }
    }
}

#[test]
fn a_dropped_follow_up_restored_on_the_web_survives_reloading() {
    use crate::core_client::web_shell::{WebShell, drafts::MemoryDrafts, route::Route};
    let width = egui::vec2(390.0, 844.0);
    let open = || {
        super::web_shell::web_screen(
            width,
            WebShell::default().with_route(Route::Conversation(ThreadId::new("thr-1").unwrap())),
        )
    };
    let store = MemoryDrafts::installed();
    let mut screen = open();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .merge_receipt(receipt("sub-b", "dropped", 0, 0));
    screen.settle();
    assert!(screen.composer_text().is_empty());
    let sent = screen.press_and_read("Restore", 0, draft_of("sub-b", "dropped", 0, 0));
    assert!(sent.is_empty(), "{sent:?}");
    assert_eq!(screen.composer_text(), "words of sub-b");
    drop(screen);

    store.install_again();
    let mut reloaded = open();
    reloaded.settle();
    assert_eq!(reloaded.composer_text(), "words of sub-b");
}

// Given: Restore pressed, then the person types before the core answers
// Then: the answer is not applied over what was typed
#[test]
fn a_late_answer_does_not_overwrite_what_the_person_typed() {
    let mut screen = queue_screen();
    screen
        .harness
        .get_all_by_label("Restore")
        .next()
        .unwrap()
        .click();
    let sent = screen.execution_requests();
    let [(tag, _)] = sent.as_slice() else {
        panic!()
    };
    {
        let mut shared = screen.shared.lock().unwrap();
        let draft = shared.drafts.entry("thr-1".into()).or_default();
        draft.text = "typed meanwhile".into();
        draft.revision += 1;
    }

    screen.answer(
        *tag,
        FeatureReply::Query(Ok(QueryReply::Conversation(ConversationReply::InputDraft(
            draft_of("sub-b", "dropped", 0, 0),
        )))),
    );

    assert_eq!(screen.composer_text(), "typed meanwhile");
    screen.harness.get_by_label_contains("composer changed");
}

// Given: a restored input that carried 2 images and a file
// When: an image, then a text file, are attached
// Then: the missing images go down by the image only; the file does not stand in for one
#[test]
fn the_reattach_hint_counts_each_kind_of_file_apart() {
    let mut screen = queue_screen();
    let next = screen.press_and_read("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    let [(tag, _)] = next.as_slice() else {
        panic!()
    };
    screen.answer(*tag, FeatureReply::Command(Ok(CommandReply::accepted())));
    screen.harness.get_by_label("Re-attach 2 images");

    let attach = |screen: &Screen, id: &str, media_type: &str| {
        let draft = ClientAttachmentDraft::new(
            ProjectId::new("proj-1").unwrap(),
            AttachmentFile {
                draft_id: id.into(),
                filename: id.into(),
                media_type: media_type.into(),
                bytes: vec![1],
            },
        );
        screen
            .shared
            .lock()
            .unwrap()
            .attachment_drafts
            .entry("thr-1".into())
            .or_default()
            .push(draft);
    };
    attach(&screen, "a.png", "image/png");
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Re-attach 1 image");
    screen.harness.get_by_label("Re-attach 1 file");

    attach(&screen, "notes.txt", "text/plain");
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Re-attach 1 image");
    assert!(screen.harness.query_by_label("Re-attach 1 file").is_none());
}

// Given: a composer with text, then one with a file
// Then: Edit and Restore are off, and nothing is sent when they are pressed
#[test]
fn edit_and_restore_wait_for_an_empty_composer() {
    let mut screen = queue_screen();
    {
        let mut shared = screen.shared.lock().unwrap();
        let draft = shared.drafts.entry("thr-1".into()).or_default();
        draft.text = "half written".into();
        draft.revision += 1;
    }
    screen.harness.run_steps(2);

    screen.harness.get_by_label("Edit").click();
    for restore in screen.harness.get_all_by_label("Restore") {
        restore.click();
    }

    assert!(screen.execution_requests().is_empty());
    assert_eq!(screen.composer_text(), "half written");
}

// Given: an edited input that carried 2 images, whose text is in the composer
// When: the person deletes all the words
// Then: the hint to attach the images again goes with them, so the next message does not
//       inherit it
#[test]
fn deleting_all_the_restored_words_clears_the_reattach_hint() {
    let mut screen = queue_screen();
    let next = screen.press_and_read("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    let [(tag, _)] = next.as_slice() else {
        panic!()
    };
    screen.answer(*tag, FeatureReply::Command(Ok(CommandReply::accepted())));
    screen.harness.get_by_label("Re-attach 2 images");

    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen
        .harness
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    screen.harness.run_steps(2);
    screen.harness.key_press(egui::Key::Backspace);
    screen.harness.run_steps(2);

    assert_eq!(screen.composer_text(), "");
    assert!(
        screen
            .harness
            .query_by_label_contains("Re-attach")
            .is_none()
    );
}

// Given: an Edit whose withdrawal reply was lost, in a window that is showing another thread
//        when the connection comes back
// Then: the receipts of the thread the Edit started in are asked for, once, whatever is
//       selected, and the operation ends from what they say
#[test]
fn a_lost_withdrawal_reads_the_receipts_of_its_own_thread_after_reconnecting() {
    let mut screen = queue_screen();
    let next = screen.press_and_read("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    let [(tag, _)] = next.as_slice() else {
        panic!()
    };
    screen.answer(
        *tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("lost"))),
    );
    screen.harness.get_by_label("Taking it back…");

    screen
        .shared
        .lock()
        .unwrap()
        .features
        .begin_session(&[], Vec::new());
    screen.harness.run_steps(3);
    let actions = screen.settle();

    let asked: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Receipts(thread) => Some(thread.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(asked, ["thr-1"]);
    assert_eq!(
        screen.composer_text(),
        "",
        "nothing is applied before it is known"
    );
    // The read fails: the operation ends, showing why, and the queue is usable again.
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .receipts_read("thr-1", Err("offline".into()));
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label_contains("could not be confirmed");
    assert_eq!(screen.composer_text(), "");
}

// Given: an Edit whose words were read and whose composer was found unchanged by the frame
//        that made the withdrawal due, but not yet sent
// When: the person types before the next frame, whose pass builds the withdrawal
// Then: the withdrawal does not leave (the input stays queued), nothing reaches the composer
//       and the queue says the composer changed
#[test]
fn typing_before_the_withdrawal_leaves_keeps_the_input_queued() {
    let mut screen = queue_screen();
    screen.press_and_read_without_drawing("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    screen.harness.step();
    {
        let mut shared = screen.shared.lock().unwrap();
        let draft = shared.drafts.entry("thr-1".into()).or_default();
        draft.text = "typed meanwhile".into();
        draft.revision += 1;
    }

    let sent = screen.execution_requests();

    assert!(
        !sent.iter().any(|(_, request)| is_withdraw(request)),
        "no withdrawal may leave: {sent:?}"
    );
    assert_eq!(screen.composer_text(), "typed meanwhile");
    screen.harness.get_by_label_contains("composer changed");
}

// Given: the same, with a file added and taken away again before the next frame
// Then: the composer looks as before, but the withdrawal still does not leave
#[test]
fn an_attachment_added_and_removed_before_the_withdrawal_leaves_keeps_it_queued() {
    let mut screen = queue_screen();
    screen.press_and_read_without_drawing("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    screen.harness.step();
    {
        let mut shared = screen.shared.lock().unwrap();
        let file = AttachmentFile {
            draft_id: "a.png".into(),
            filename: "a.png".into(),
            media_type: "image/png".into(),
            bytes: vec![1],
        };
        shared.attachment_draft(ProjectId::new("proj-1").unwrap(), "thr-1", file);
        assert!(shared.remove_attachment_draft("thr-1", "a.png").is_some());
        assert!(!shared.attachment_drafts.contains_key("thr-1"));
    }

    let sent = screen.execution_requests();

    assert!(
        !sent.iter().any(|(_, request)| is_withdraw(request)),
        "no withdrawal may leave: {sent:?}"
    );
    assert_eq!(screen.composer_text(), "");
    screen.harness.get_by_label_contains("composer changed");
}

// Given: an Edit whose withdrawal succeeded
// When: in the frame that gets the answer the person picks another thread in the sidebar
// Then: the words reach no composer: the selection the answer meets is the new one
#[test]
fn an_answer_and_a_thread_switch_in_one_frame_apply_to_no_composer() {
    let mut screen = queue_screen();
    screen.press_and_read_without_drawing("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    screen.harness.run_steps(2);
    let sent = screen.execution_requests();
    let [(tag, request)] = sent.as_slice() else {
        panic!("one withdrawal, got {sent:?}");
    };
    assert!(is_withdraw(request));
    // The pointer presses on the other thread; the answer comes before the button is let go,
    // which is the frame the click is handled in.
    let at = {
        let node = screen.harness.get_by_label("Refactor storage writer");
        node.hover();
        node.rect().center()
    };
    screen.harness.run_steps(2);
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    };
    screen.harness.event(button(true));
    screen.harness.step();
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Execution,
        *tag,
        FeatureReply::Command(Ok(CommandReply::accepted())),
    );
    screen.harness.event(button(false));

    screen.harness.step();

    assert_eq!(
        screen.harness.state().selected,
        Some(ThreadId::new("thr-2").unwrap()),
        "the click was handled in that frame"
    );
    let shared = screen.shared.lock().unwrap();
    assert!(
        shared.drafts.values().all(|draft| draft.text.is_empty()),
        "no composer got the words"
    );
    assert!(
        shared
            .drafts
            .values()
            .all(|draft| draft.reattach.is_empty())
    );
}

#[test]
fn a_thread_search_selection_preempts_a_due_withdrawal_or_restore_in_that_frame() {
    for (button, draft) in [
        ("Edit", draft_of("sub-a", "accepted", 2, 3)),
        ("Restore", draft_of("sub-b", "dropped", 0, 0)),
    ] {
        let mut screen = queue_screen();
        let tag = screen.request_draft(button, 0, &draft);
        screen
            .harness
            .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
        screen.harness.run_steps(3);
        screen
            .harness
            .get_by_label(crate::core_client::thread_search::QUERY_LABEL)
            .type_text("Refactor storage writer");
        screen.harness.run_steps(2);
        screen.reply_draft(tag, draft);
        if button == "Edit" {
            // The answer has made the withdrawal due; it must not leave on Enter's frame.
            screen.harness.step();
        }

        screen.harness.key_press(egui::Key::Enter);
        screen.harness.step();

        assert_eq!(
            screen
                .harness
                .state()
                .selected
                .as_ref()
                .map(ThreadId::as_str),
            Some("thr-2"),
            "{button}: the search changed the selection in that frame"
        );
        assert!(
            !screen
                .execution_requests()
                .iter()
                .any(|(_, request)| is_withdraw(request)),
            "{button}: no withdrawal may leave"
        );
        assert!(
            screen
                .shared
                .lock()
                .unwrap()
                .drafts
                .values()
                .all(|draft| draft.text.is_empty()),
            "{button}: no composer got the words"
        );
    }
}

const WITHDRAW_HOVER: &str = "Withdraw — Remove it from the queue";

impl Screen {
    fn hover_text_of(&mut self, button: &str, nth: usize) {
        self.harness
            .get_all_by_role_and_label(egui::accesskit::Role::Button, button)
            .nth(nth)
            .unwrap()
            .hover();
        self.harness.run_steps(6);
    }

    fn has_label(&self, text: &str) -> bool {
        self.harness
            .query_all_by_role_and_label(egui::accesskit::Role::Label, text)
            .next()
            .is_some()
    }
}

// Given: queued, dropped and unknown follow-ups
// Then: each follow-up is one line of the height of a row: the state mark first, the preview
//       after it, and the actions at the end, Edit left of Withdraw; the actions are
//       frameless icon buttons of the compact side
#[test]
fn the_row_actions_sit_at_the_end_of_the_row() {
    let mut screen = queue_screen();
    let rect = |label: &str, nth: usize| {
        screen
            .harness
            .get_all_by_label(label)
            .nth(nth)
            .unwrap()
            .rect()
    };
    let (withdraw, edit) = (rect("Withdraw", 0), rect("Edit", 0));
    let restores = [rect("Restore", 0), rect("Restore", 1)];
    assert!(edit.max.x <= withdraw.min.x, "{edit:?} {withdraw:?}");
    assert_eq!(withdraw.max.x, restores[0].max.x);
    assert_eq!(withdraw.max.x, restores[1].max.x);
    let queued = screen
        .harness
        .get_by_label_contains("Queued follow-up")
        .rect();
    assert!(queued.max.x <= edit.min.x, "{queued:?} {edit:?}");
    let preview = screen
        .harness
        .get_by_label_contains("words of sub-a")
        .rect();
    assert!(
        queued.max.x <= preview.min.x && preview.max.x <= edit.min.x,
        "{queued:?} {preview:?} {edit:?}"
    );
    assert!(
        (preview.center().y - edit.center().y).abs() < 1.0
            && (queued.center().y - edit.center().y).abs() < 1.0,
        "one line: {queued:?} {preview:?} {edit:?}"
    );
    assert_eq!(withdraw.size(), egui::vec2(20.0, 20.0));
    assert_eq!(edit.size(), egui::vec2(20.0, 20.0));
    let next = rect("Restore", 0);
    assert!(
        (next.center().y - withdraw.center().y - 22.0).abs() < 0.5,
        "a line is 22 high: {withdraw:?} {next:?}"
    );
    let sooner = rect("Send sooner", 0);
    assert!((sooner.height() - 20.0).abs() < 0.5, "{sooner:?}");
    assert!(
        sooner.max.x > withdraw.max.x,
        "Send sooner is at the end of the header, above the rows: {sooner:?} {withdraw:?}"
    );
    assert!(sooner.max.y <= queued.min.y, "{sooner:?} {queued:?}");
    screen.harness.get_by_label_contains("Queued \u{b7} ");
    screen.capture("queue-rows");
}

// Given: dropped and unknown follow-ups
// When: each Restore is hovered
// Then: it says it copies the text, and only the unknown one warns that sending it again can
//       duplicate it
#[test]
fn restore_of_an_unknown_input_warns_about_sending_it_twice() {
    let mut screen = queue_screen();
    screen.hover_text_of("Restore", 0);
    assert!(screen.has_label("Restore — Copy the text to the composer"));

    let mut screen = queue_screen();
    screen.hover_text_of("Restore", 1);
    assert!(screen.has_label(
        "Restore — Copy the text to the composer. It may already have reached the agent: sending it again can duplicate it."
    ));
}

// Given: a composer with text
// When: Edit is hovered
// Then: it says what to do first; and an edited input's re-attach hint explains itself
#[test]
fn a_disabled_edit_and_the_reattach_hint_say_why() {
    let mut screen = queue_screen();
    {
        let mut shared = screen.shared.lock().unwrap();
        let draft = shared.drafts.entry("thr-1".into()).or_default();
        draft.text = "half written".into();
        draft.revision += 1;
    }
    screen.harness.run_steps(2);
    screen.hover_text_of("Edit", 0);
    assert!(screen.has_label("Clear the composer first, or wait for the other edit"));

    let mut screen = queue_screen();
    let next = screen.press_and_read("Edit", 0, draft_of("sub-a", "accepted", 2, 3));
    let [(tag, _)] = next.as_slice() else {
        panic!()
    };
    screen.answer(*tag, FeatureReply::Command(Ok(CommandReply::accepted())));
    screen.harness.get_by_label("Re-attach 2 images").hover();
    screen.harness.run_steps(6);
    assert!(screen.has_label("Attachments aren't queued. Add them again."));
}

// Given: a failed Edit, then a failed read of the receipts
// Then: Dismiss removes only the failure; Retry reads the receipts of the thread again
#[test]
fn dismiss_and_retry_of_the_queue_act_on_their_own_row() {
    let mut screen = queue_screen();
    screen
        .harness
        .get_all_by_label("Restore")
        .next()
        .unwrap()
        .click();
    let sent = screen.execution_requests();
    let [(tag, _)] = sent.as_slice() else {
        panic!()
    };
    screen.answer(*tag, FeatureReply::Query(Err(FeatureError::new("boom"))));
    screen
        .harness
        .get_by_label("The words could not be read: boom");
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Dismiss")
        .click();
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .query_by_label("The words could not be read: boom")
            .is_none()
    );
    screen.harness.get_by_label_contains("words of sub-a");

    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .receipts_read("thr-1", Err("connection reset".into()));
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("Queue unavailable: connection reset");
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Retry")
        .click();
    screen.harness.run_steps(2);
    let actions = screen.settle();
    assert_eq!(
        actions
            .iter()
            .filter(
                |action| matches!(action, Action::Receipts(thread) if thread.as_str() == "thr-1")
            )
            .count(),
        1,
    );
}

// Given: a queued follow-up and a failed read of the receipts while disconnected
// Then: Withdraw and Retry are off, and each still says what it does when hovered
#[test]
fn disabled_withdraw_and_retry_are_named_on_hover() {
    let mut screen = queue_screen();
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .receipts_read("thr-1", Err("connection reset".into()));
    screen.shared.lock().unwrap().connected = false;
    screen.harness.run_steps(3);
    let button = |screen: &Screen, name: &str| {
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, name)
            .accesskit_node()
            .is_disabled()
    };
    assert!(button(&screen, "Withdraw"));
    assert!(button(&screen, "Retry"));

    screen.hover_text_of("Withdraw", 0);
    assert!(screen.has_label(WITHDRAW_HOVER));
    screen.capture("queue-offline-withdraw");
    screen.hover_text_of("Retry", 0);
    assert!(screen.has_label("Read the queued inputs again"));
}
