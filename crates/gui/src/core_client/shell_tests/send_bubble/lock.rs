//! The desktop's locked composer while a message is on its way: no way in writes the draft,
//! nothing of it fades unless the window is disconnected, and the core's answer ends the lock.
use egui::Event;
use workbench_protocol::conversation::{
    ConversationQuery, ConversationReply, ReminderDefaultZone, ReminderPage, ReminderZoneOrigin,
    ThreadReminderSummary,
};
use workbench_protocol::views::{InputReceipt, Page};

use super::*;
use crate::core_client::features::execution::queued_input::{
    Guard, Intent as QueueIntent, Kind, Request,
};
use crate::core_client::features::{FeatureAction, FeatureId, FeatureReply, FeatureRequest};
use crate::core_client::shell::Effect;
use crate::core_client::web_shell::outbox::Intent as OutboxIntent;
use crate::theme::tokens::palette;

use super::super::composer::apply_press;

const SENDING: &str = "Sending the message";

/// thr-1, idle, with "held words" on its way.
fn sent() -> Screen {
    let mut screen = idle();
    type_message(&mut screen, "held words");
    queued_now(&mut screen);
    click_frame(&mut screen, "Send");
    screen.harness.run_steps(2);
    screen
}

fn draft_state(screen: &Screen, thread: &str) -> (String, u64, Reattach) {
    let shared = screen.shared.lock().unwrap();
    let draft = &shared.drafts[thread];
    (draft.text.clone(), draft.revision, draft.reattach.clone())
}

fn off(screen: &Screen, label: &str) -> bool {
    screen
        .harness
        .get_by_label_contains(label)
        .accesskit_node()
        .is_disabled()
}

fn circle_filled_with(screen: &Screen, fill: egui::Color32) -> bool {
    screen
        .harness
        .output()
        .shapes
        .iter()
        .any(|clipped| matches!(&clipped.shape, egui::Shape::Circle(circle) if circle.fill == fill))
}

// Given: words in the composer
// When: they are sent, and later the window is disconnected
// Then: while only the send holds it, the words and the button keep their colours; disconnected,
//       both are dimmed
#[test]
fn the_send_fades_nothing_and_a_disconnected_window_dims_it() {
    let mut screen = idle();
    type_message(&mut screen, "held words");
    let typed = text_colour(&screen, "held words");
    queued_now(&mut screen);
    click_frame(&mut screen, "Send");
    screen.harness.run_steps(2);
    assert_eq!(text_colour(&screen, "held words"), typed);
    assert!(circle_filled_with(&screen, palette().ACCENT));
    screen.capture("locked");

    screen.shared.lock().unwrap().connected = false;
    screen.harness.run_steps(2);
    assert!(composer_locked(&screen));
    assert_ne!(text_colour(&screen, "held words"), typed);
    assert!(!circle_filled_with(&screen, palette().ACCENT));
    screen.capture("locked-disconnected");
}

// Given: a sent message, with its queued command
// When: the core accepts it, or says it had already applied it
// Then: the lock ends, the composer is empty and takes typing with the focus it had, and the
//       words are one pending row until their own row
#[test]
fn the_cores_acceptance_unlocks_an_empty_composer() {
    for disposition in [
        CommandDisposition::Accepted,
        CommandDisposition::AlreadyApplied,
    ] {
        let mut screen = sent();
        let submission = submission(&screen);
        answer_queued(&mut screen, accepted(disposition));
        assert!(!composer_locked(&screen));
        assert_eq!(composer_text(&screen), "");
        assert!(!shows_part(&screen, "Sending…"));
        assert!(screen.harness.query_by_label(SENDING).is_none());
        assert_eq!(bubbles(&screen), 1);
        screen
            .harness
            .get_by_label(BUBBLE)
            .get_by_label("You: held words");
        assert!(screen.harness.query_by_label("Copy").is_none());
        screen.harness.event(Event::Text("next".into()));
        screen.harness.run_steps(2);
        assert_eq!(composer_text(&screen), "next");

        let mut row = message(1, "user", "held words");
        row.submission_id =
            Some(workbench_protocol::ids::SubmissionId::new(submission.clone()).unwrap());
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .history
            .entry("thr-1".into())
            .or_default()
            .push(row);
        screen.harness.run_steps(2);
        assert_eq!(bubbles(&screen), 0);
        assert_eq!(
            screen.harness.query_all_by_label("You: held words").count(),
            1
        );
    }
}

/// thr-1, idle, with a file and with its reminders read, so that their button is on the row.
fn idle_with_a_file_and_reminders() -> Screen {
    let mut screen = screen_from(
        egui::vec2(1440.0, 900.0),
        crate::core_client::local::LocalPanes::new(
            Arc::new(crate::diff::FixtureDiffSource::empty()),
            None,
        ),
        |shared| {
            shared.cache.runs.remove("run-1");
            shared.cache.approvals.clear();
            shared.cache.questions.clear();
            shared
                .attachment_drafts
                .insert("thr-1".into(), vec![file("a", true, false)]);
        },
    );
    let tag = screen
        .settle()
        .into_iter()
        .find_map(|action| match action {
            Action::Feature(FeatureAction {
                feature: FeatureId::Workspace,
                tag,
                request:
                    FeatureRequest::Query(Query::Conversation(ConversationQuery::ListReminders(_))),
            }) => Some(tag),
            _ => None,
        })
        .expect("a reminders read for thr-1");
    let page = ReminderPage {
        summary: ThreadReminderSummary {
            can_schedule: true,
            ..Default::default()
        },
        default_zone: ReminderDefaultZone {
            name: "UTC".into(),
            origin: ReminderZoneOrigin::Host,
        },
        reminders: Page {
            items: Vec::new(),
            next_cursor: None,
            snapshot_revision: Revision(1),
        },
    };
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Workspace,
        tag,
        FeatureReply::Query(Ok(QueryReply::Conversation(ConversationReply::Reminders(
            page,
        )))),
    );
    screen.harness.run_steps(3);
    screen
}

// Given: a sent message of a thread whose composer has a file and the reattach note
// When: text is typed and pasted into it, and the controls around it are looked at
// Then: the draft, its revision and its note stay; the controls are off; Reminders still opens
#[test]
fn a_locked_composer_takes_no_input_and_its_controls_are_off() {
    let mut screen = idle_with_a_file_and_reminders();
    type_message(&mut screen, "held words");
    set_reattach(&screen, "thr-1", Reattach::from_counts(1, 2));
    screen.harness.run_steps(2);
    queued_now(&mut screen);
    click_frame(&mut screen, "Send");
    screen.harness.run_steps(2);
    let before = draft_state(&screen, "thr-1");
    screen.harness.get_by_label("Message").focus();
    for event in [Event::Text("more".into()), Event::Paste("pasted".into())] {
        screen.harness.event(event);
        screen.harness.run_steps(2);
    }
    assert_eq!(draft_state(&screen, "thr-1"), before);
    assert_eq!(composer_text(&screen), "held words");
    for label in ["Attach files", "Remove", "Role:", "Sandbox review"] {
        assert!(off(&screen, label), "{label}");
    }
    // The button carries the spinner, whose name also starts with "Send".
    assert!(is_off(&screen, "Send"));
    screen.harness.get_by_label(SENDING);
    assert!(!is_off(&screen, "Reminders"));
}

// Given: a sent message
// When: the core refuses it, or the reply is lost
// Then: the lock ends and the message waits in the bubble of today
#[test]
fn a_refused_or_unconfirmed_send_unlocks_into_the_bubble() {
    let mut screen = sent();
    answer_queued(&mut screen, rejected("nope"));
    assert!(!composer_locked(&screen));
    assert_eq!(composer_text(&screen), "");
    assert!(bubble_shows(
        &screen,
        "Not sent: core refused the request: Internal: nope"
    ));
    assert!(bubble_shows(&screen, "held words"));

    let mut screen = sent();
    lose_queued(&mut screen);
    assert!(!composer_locked(&screen));
    assert_eq!(composer_text(&screen), "");
    assert!(bubble_shows(&screen, "Unconfirmed: no answer came"));
}

fn receipt(screen: &Screen, submission: &str, state: &str) {
    let value = serde_json::json!({
        "submission_id": submission, "thread": "thr-1", "run": "run-1",
        "state": state, "revision": "1",
        "sent_by": {"actor": "human", "surface": "desktop", "client_id": "c-1"},
        "preview": {"text": "an older follow-up", "truncated": false, "image_count": 0,
                    "attachment_count": 0},
    });
    screen
        .shared
        .lock()
        .unwrap()
        .cache
        .merge_receipt(view::<InputReceipt>(value));
}

/// Applies the press of `intent` as the end of a frame does, and says whether an Edit or Restore
/// is under way then.
fn press_queue(screen: &mut Screen, intent: QueueIntent) -> bool {
    apply_press(screen, Effect::Queue(intent));
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .execution_mut()
        .expect("the execution feature")
        .queue_view()
        .busy
        .is_some()
}

fn edit_of_older() -> QueueIntent {
    let thread = ThreadId::new("thr-1").unwrap();
    QueueIntent::Start(Request {
        kind: Kind::Edit,
        thread: thread.clone(),
        submission: workbench_protocol::ids::SubmissionId::new("older").unwrap(),
        run: workbench_protocol::ids::RunId::new("run-1").unwrap(),
        // Taken again when the press is applied.
        guard: Guard {
            thread,
            draft_revision: 0,
            files: Vec::new(),
            loading: 0,
            attachments: 0,
        },
    })
}

// Given: a queued follow-up, and a message on its way or held for the next pass
// When: its Edit is looked at, and a press made before the lock is applied
// Then: it is off, and the press starts nothing
#[test]
fn queued_follow_ups_do_not_write_into_a_locked_composer() {
    let mut screen = idle();
    receipt(&screen, "older", "accepted");
    screen.harness.run_steps(3);
    assert!(!off(&screen, "Edit"));
    assert!(press_queue(&mut screen, edit_of_older()), "a free composer");

    let mut screen = idle();
    receipt(&screen, "older", "accepted");
    screen.harness.run_steps(3);
    type_message(&mut screen, "held words");
    click_frame(&mut screen, "Send");
    screen.harness.run_steps(2);
    assert!(off(&screen, "Edit"));
    assert!(!press_queue(&mut screen, edit_of_older()), "on its way");

    let mut screen = idle();
    receipt(&screen, "older", "accepted");
    screen.harness.run_steps(3);
    one_pass(&screen);
    type_message(&mut screen, "held words");
    screen.harness.run_steps(2);
    click_frame(&mut screen, "Send");
    assert!(screen.harness.state().conversation.held.is_some());
    assert!(!press_queue(&mut screen, edit_of_older()), "held");
}

// Given: completions open under the words of a composer
// When: the words are sent and Tab is pressed
// Then: no completion is offered and the draft stays
#[test]
fn a_locked_composer_offers_no_completion() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    type_message(&mut screen, "run @rev");
    screen.harness.get_by_label("@review");
    click_frame(&mut screen, "Send");
    screen.harness.run_steps(2);
    assert!(composer_locked(&screen));
    assert!(screen.harness.query_by_label("@review").is_none());
    let before = draft_state(&screen, "thr-1");
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    let mut raw = egui::RawInput {
        events: vec![Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
        ..egui::RawInput::default()
    };
    screen.harness.state_mut().raw_input_hook(&mut raw);
    screen.harness.run_steps(2);
    assert_eq!(draft_state(&screen, "thr-1"), before);
    assert_eq!(composer_text(&screen), "run @rev");
}

// Given: a message on its way in a conversation whose run works, in a narrow window
// When: Stop run is chosen in the header's menu
// Then: one stop goes out
#[test]
fn the_header_stops_the_run_while_the_composer_is_locked() {
    let mut screen = screen(egui::vec2(520.0, 900.0));
    screen.settle();
    type_message(&mut screen, "queued");
    enter_down(&mut screen);
    enter_up(&mut screen);
    screen.harness.run_steps(2);
    assert!(composer_locked(&screen));
    queued_now(&mut screen);
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Stop run").click();
    screen.harness.run_steps(3);
    assert!(matches!(
        queued_now(&mut screen).as_slice(),
        [Command::Execution(
            workbench_protocol::namespaces::ExecutionCommand::StopChat(_)
        )]
    ));
}

// Given: a message that was not sent, and another one held for the next pass
// When: a press on Restore to composer made before that is applied
// Then: it changes nothing
#[test]
fn restore_does_not_write_into_a_held_composer() {
    let mut screen = idle();
    type_message(&mut screen, "old words");
    click_frame(&mut screen, "Send");
    refuse(&mut screen, "thr-1", "nope");
    screen.harness.run_steps(8);
    let old = screen.shared.lock().unwrap().web_outbox.entries()[0].id;
    one_pass(&screen);
    type_message(&mut screen, "held words");
    click_frame(&mut screen, "Send");
    assert!(screen.harness.state().conversation.held.is_some());
    apply_press(&mut screen, Effect::Outbox(OutboxIntent::Restore(old)));
    assert_eq!(screen.draft("thr-1"), "");
    assert_eq!(screen.shared.lock().unwrap().web_outbox.entries().len(), 1);
}

// Given: an idle conversation
// When: a command is sent
// Then: nothing is locked
#[test]
fn a_command_does_not_lock_the_composer() {
    let mut screen = idle();
    type_message(&mut screen, "/run do it");
    queued_now(&mut screen);
    click_frame(&mut screen, "Send");
    screen.harness.run_steps(2);
    assert_eq!(queued_now(&mut screen).len(), 1);
    assert!(!composer_locked(&screen));
    assert!(
        screen
            .shared
            .lock()
            .unwrap()
            .web_outbox
            .entries()
            .is_empty()
    );
}
