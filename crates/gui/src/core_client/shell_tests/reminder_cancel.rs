//! The Cancel of a reminder, shown on its row at once and settled by the core's answers.
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::commands::{CommandReply, CommandResult};
use workbench_protocol::conversation::{
    ConversationCommand, ConversationEvent, ConversationQuery, ConversationReply,
    ConversationResult, GetReminderTemplate, ListReminders, ReminderCreator, ReminderDefaultZone,
    ReminderFailure, ReminderListStatus, ReminderPage, ReminderState, ReminderTemplate,
    ReminderTiming, ReminderView, ReminderZoneOrigin, ThreadReminderSummary,
};
use workbench_protocol::events::UiEvent;
use workbench_protocol::ids::{PageCursor, ReminderId};
use workbench_protocol::wire::UnixMillis;

use super::super::features::HeldReply;
use super::*;

/// A row of the upcoming reminders; `series` is what manages it.
fn row(id: &str, series: &str, body: &str) -> ReminderView {
    ReminderView {
        id: ReminderId::new(id).unwrap(),
        management_id: ReminderId::new(series).unwrap(),
        body: body.into(),
        creator: ReminderCreator::Human,
        due_at: UnixMillis(1_808_000_000_000),
        state: ReminderState::Scheduled,
        revision: Revision(1),
        held: None,
        failure: None,
        delivery: None,
        repeat: None,
    }
}

fn first() -> ReminderView {
    row("one", "one", "First reminder")
}

fn second() -> ReminderView {
    row("two", "two", "Second reminder")
}

#[derive(Clone)]
struct Listing {
    items: Vec<ReminderView>,
    more: bool,
    can_schedule: bool,
}

fn listing(items: &[ReminderView]) -> Listing {
    Listing {
        items: items.to_vec(),
        more: false,
        can_schedule: false,
    }
}

impl Listing {
    fn reply(self) -> FeatureReply {
        FeatureReply::Query(Ok(QueryReply::Conversation(ConversationReply::Reminders(
            ReminderPage {
                summary: ThreadReminderSummary {
                    active_count: self.items.len() as u32,
                    can_schedule: self.can_schedule,
                    has_history: true,
                    ..Default::default()
                },
                default_zone: ReminderDefaultZone {
                    name: "UTC".into(),
                    origin: ReminderZoneOrigin::Host,
                },
                reminders: Page {
                    items: self.items,
                    next_cursor: self.more.then(|| PageCursor::new("older").unwrap()),
                    snapshot_revision: Revision(1),
                },
            },
        ))))
    }
}

enum Sent {
    List(u64, ListReminders),
    Template(u64, GetReminderTemplate),
    Cancel(u64, String),
}

/// What the screen asked of the reminders since the last call.
fn sent(screen: &mut Screen) -> Vec<Sent> {
    let mut sent = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        let Action::Feature(FeatureAction { tag, request, .. }) = action else {
            continue;
        };
        match request {
            FeatureRequest::Query(Query::Conversation(ConversationQuery::ListReminders(query))) => {
                sent.push(Sent::List(tag, query));
            }
            FeatureRequest::Query(Query::Conversation(ConversationQuery::GetReminderTemplate(
                query,
            ))) => sent.push(Sent::Template(tag, query)),
            FeatureRequest::Command(workbench_protocol::commands::Command::Conversation(
                ConversationCommand::CancelReminder(command),
            )) => sent.push(Sent::Cancel(tag, command.id.to_string())),
            _ => {}
        }
    }
    sent
}

fn cancels(sent: &[Sent]) -> Vec<(u64, &str)> {
    sent.iter()
        .filter_map(|sent| match sent {
            Sent::Cancel(tag, id) => Some((*tag, id.as_str())),
            _ => None,
        })
        .collect()
}

/// The one read of the upcoming reminders the screen asked for.
fn list_tag(screen: &mut Screen) -> u64 {
    let reads: Vec<u64> = sent(screen)
        .iter()
        .filter_map(|sent| match sent {
            Sent::List(tag, query) if query.status == ReminderListStatus::Active => Some(*tag),
            _ => None,
        })
        .collect();
    let [tag] = reads[..] else {
        panic!("one read of the upcoming reminders: {reads:?}");
    };
    tag
}

fn reply(screen: &mut Screen, tag: u64, reply: FeatureReply) {
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .reply(FeatureId::Workspace, tag, reply);
    screen.harness.run_steps(2);
}

/// The core says the reminders of thr-1 changed.
fn changed(screen: &mut Screen) {
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Conversation(ConversationEvent::ReminderChanged {
            thread: ThreadId::new("thr-1").unwrap(),
            id: ReminderId::new("one").unwrap(),
            revision: Revision(2),
        }));
    screen.harness.run_steps(2);
}

fn cancelled(id: &str) -> FeatureReply {
    FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Conversation(
        ConversationResult::ReminderCancelled {
            id: ReminderId::new(id).unwrap(),
            state: ReminderState::Cancelled,
            revision: Revision(2),
        },
    ))))
}

fn refused(message: &str) -> FeatureReply {
    FeatureReply::Command(Err(FeatureError::new(message)))
}

fn lost() -> FeatureReply {
    FeatureReply::Command(Err(FeatureError::outcome_unknown("the reply was lost")))
}

fn template(active: bool) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Conversation(
        ConversationReply::ReminderTemplate(ReminderTemplate {
            id: ReminderId::new("one").unwrap(),
            active,
            creator: ReminderCreator::Human,
            body: "First reminder".into(),
            timing: ReminderTiming::Once {
                due_at: UnixMillis(1_808_000_000_000),
            },
            zone_origin: None,
        }),
    )))
}

/// The screen of thr-1 with the reminders popup open on `page`.
fn popup(page: Listing) -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    let reads: Vec<u64> = screen
        .settle()
        .into_iter()
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                tag,
                request:
                    FeatureRequest::Query(Query::Conversation(ConversationQuery::ListReminders(_))),
                ..
            }) => Some(tag),
            _ => None,
        })
        .collect();
    reply(&mut screen, reads[0], page.reply());
    open(&mut screen);
    screen
}

/// Lets a press held while the list is read again still be a click: a frame of the harness
/// lasts a quarter of a second.
fn hold_presses(screen: &mut Screen) {
    screen
        .harness
        .ctx
        .options_mut(|options| options.input_options.max_click_duration = f64::INFINITY);
}

fn open(screen: &mut Screen) {
    screen.harness.get_by_label("Reminders").click();
    screen.harness.run_steps(3);
}

fn pointer(screen: &mut Screen, at: egui::Pos2, pressed: bool) {
    screen.harness.event(egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(1);
}

/// Presses on the `nth` button named `label` and leaves the pointer down.
fn press(screen: &mut Screen, label: &str, nth: usize) -> egui::Pos2 {
    let at = screen
        .harness
        .get_all_by_label(label)
        .nth(nth)
        .unwrap()
        .rect()
        .center();
    screen.harness.event(egui::Event::PointerMoved(at));
    screen.harness.run_steps(1);
    pointer(screen, at, true);
    at
}

/// A click whose release is the last frame drawn.
fn click(screen: &mut Screen, label: &str, nth: usize) {
    let at = press(screen, label, nth);
    pointer(screen, at, false);
}

fn shows(screen: &Screen, part: &str) -> bool {
    screen
        .harness
        .query_all_by_label_contains(part)
        .next()
        .is_some()
}

fn cancel_buttons(screen: &Screen) -> usize {
    // A waiting button keeps its name; its spinner tells it apart.
    screen.harness.query_all_by_label("Cancel").count()
        - screen.harness.query_all_by_label("Cancelling…").count()
}

/// Cancels the first reminder and returns the tag the command left under.
fn cancel_first(screen: &mut Screen) -> u64 {
    click(screen, "Cancel", 0);
    let sent = sent(screen);
    let cancels = cancels(&sent);
    let [(tag, "one")] = cancels[..] else {
        panic!("one Cancel of the first reminder: {cancels:?}");
    };
    tag
}

// Given: two upcoming reminders in the open popup
// When: Cancel is clicked on the first
// Then: the frame that took the release already shows that row as cancelling, the command
//       has left once, and no other Cancel is sent while it is unsettled
#[test]
fn the_frame_of_the_release_shows_the_row_as_cancelling() {
    let mut screen = popup(listing(&[first(), second()]));
    let at = press(&mut screen, "Cancel", 0);
    assert!(!shows(&screen, "Cancelling…"));
    pointer(&mut screen, at, false);

    screen.harness.get_by_label("Cancelling…");
    assert_eq!(
        cancel_buttons(&screen),
        1,
        "only the other row's button is left"
    );
    let first_sent = sent(&mut screen);
    assert!(matches!(cancels(&first_sent)[..], [(_, "one")]));

    pointer(&mut screen, at, true);
    pointer(&mut screen, at, false);
    click(&mut screen, "Cancel", 0);
    screen.harness.run_steps(2);
    assert!(
        cancels(&sent(&mut screen)).is_empty(),
        "one in flight at a time"
    );
}

// Given: a Cancel whose list read, issued before the core's answer, is still out
// When: the answer arrives, then that older read, then the read made after the answer
// Then: the mark stays through the older read and goes with the newer one
#[test]
fn a_confirmed_cancel_is_settled_by_a_read_made_after_the_answer() {
    let mut screen = popup(listing(&[first(), second()]));
    let cancel = cancel_first(&mut screen);
    changed(&mut screen);
    let older = list_tag(&mut screen);

    reply(&mut screen, cancel, cancelled("one"));
    assert!(sent(&mut screen).is_empty(), "the older read is still out");
    reply(&mut screen, older, listing(&[second()]).reply());
    let newer = list_tag(&mut screen);
    screen.harness.get_by_label("Second reminder");
    reply(&mut screen, newer, listing(&[second()]).reply());

    assert!(!shows(&screen, "Cancelling…"));
    assert_eq!(cancel_buttons(&screen), 1);
}

// Given: a confirmed Cancel, and a fresh first page that does not hold the row but is not
//        the whole list
// When: the registration is read
// Then: the Cancel is settled by the registration, not by the missing row
#[test]
fn a_row_missing_from_a_first_page_is_checked_against_the_registration() {
    let mut screen = popup(listing(&[first(), second()]));
    let cancel = cancel_first(&mut screen);
    reply(&mut screen, cancel, cancelled("one"));
    let read = list_tag(&mut screen);
    let mut paged = listing(&[second()]);
    paged.more = true;
    reply(&mut screen, read, paged.reply());

    let asked = sent(&mut screen);
    let [Sent::Template(tag, query)] = &asked[..] else {
        panic!("the registration is asked about");
    };
    assert_eq!(query.id.as_str(), "one");
    assert!(
        screen
            .harness
            .get_all_by_label("Cancel")
            .all(|b| b.accesskit_node().is_disabled()),
        "not settled yet"
    );
    reply(&mut screen, *tag, template(false));

    assert!(
        screen
            .harness
            .get_all_by_label("Cancel")
            .all(|b| !b.accesskit_node().is_disabled())
    );
}

// Given: a Cancel the core refuses
// When: the refusal arrives
// Then: the row offers Cancel again and the popup says why, naming the reminder
#[test]
fn a_refused_cancel_is_rolled_back_with_its_reason() {
    let mut screen = popup(listing(&[first(), second()]));
    let cancel = cancel_first(&mut screen);
    reply(&mut screen, cancel, refused("already delivered"));

    assert!(!shows(&screen, "Cancelling…"));
    assert_eq!(cancel_buttons(&screen), 2);
    screen
        .harness
        .get_by_label("Not cancelled: “First reminder”: already delivered");
}

// Given: a Cancel whose reply was lost
// When: the connection installs a new cut and then delivers the core's refusal
// Then: the refusal reaches the popup of the conversation it was asked in
#[test]
fn a_refusal_delivered_after_a_reset_reaches_its_conversation() {
    let mut screen = popup(listing(&[first(), second()]));
    let cancel = cancel_first(&mut screen);
    reply(&mut screen, cancel, lost());
    screen
        .harness
        .get_by_label("Cancel unconfirmed… Reading the latest state.");
    sent(&mut screen);

    screen.shared.lock().unwrap().features.begin_session(
        &[],
        vec![HeldReply {
            feature: FeatureId::Workspace,
            tag: cancel,
            reply: refused("not allowed"),
        }],
    );
    screen.harness.run_steps(2);
    let read = list_tag(&mut screen);
    reply(&mut screen, read, listing(&[first(), second()]).reply());
    if !shows(&screen, "Fires while evorch") {
        open(&mut screen);
    }

    assert_eq!(cancel_buttons(&screen), 2);
    screen
        .harness
        .get_by_label("Not cancelled: “First reminder”: not allowed");
}

// Given: a Cancel whose reply was lost
// When: the reminders are read again and the row is gone
// Then: the Cancel is settled with no message and nothing was sent twice
#[test]
fn a_lost_reply_is_settled_by_reading_again() {
    let mut screen = popup(listing(&[first(), second()]));
    let cancel = cancel_first(&mut screen);
    reply(&mut screen, cancel, lost());
    screen
        .harness
        .get_by_label("Cancel unconfirmed… Reading the latest state.");
    let after = sent(&mut screen);
    assert!(cancels(&after).is_empty(), "nothing is sent again");
    let [Sent::List(read, _)] = after[..] else {
        panic!("the reminders are read again");
    };
    reply(&mut screen, read, listing(&[second()]).reply());

    assert!(!shows(&screen, "unconfirmed"));
    assert!(!shows(&screen, "not confirmed"));
    assert_eq!(cancel_buttons(&screen), 1);
}

// Given: a lost reply settled by a read that still lists the reminder, and a second Cancel
// When: the refusal of the first one arrives late
// Then: it is told, and the second Cancel stays as it is
#[test]
fn a_late_refusal_does_not_disturb_a_newer_cancel() {
    let mut screen = popup(listing(&[first(), second()]));
    let older = cancel_first(&mut screen);
    reply(&mut screen, older, lost());
    let read = list_tag(&mut screen);
    reply(&mut screen, read, listing(&[first(), second()]).reply());
    screen
        .harness
        .get_by_label("Cancel not confirmed: “First reminder” is still scheduled");

    let newer = cancel_first(&mut screen);
    assert_ne!(older, newer);
    reply(&mut screen, older, refused("too late"));

    screen.harness.get_by_label("Cancelling…");
    screen
        .harness
        .get_by_label("Not cancelled: “First reminder”: too late");
    assert!(cancels(&sent(&mut screen)).is_empty());
}

// Given: a confirmed Cancel whose read after the answer fails
// When: Retry is pressed and that read succeeds
// Then: the failed read left the mark and a Retry, and the success settles it
#[test]
fn a_failed_read_is_retried() {
    let mut screen = popup(listing(&[first(), second()]));
    let cancel = cancel_first(&mut screen);
    reply(&mut screen, cancel, cancelled("one"));
    let read = list_tag(&mut screen);
    reply(
        &mut screen,
        read,
        FeatureReply::Query(Err(FeatureError::new("storage is busy"))),
    );
    screen.harness.get_by_label("Cancelling…");
    assert!(sent(&mut screen).is_empty(), "no loop of reads");

    click(&mut screen, "Retry checking the cancel", 0);
    screen.harness.run_steps(2);
    let retried = list_tag(&mut screen);
    reply(&mut screen, retried, listing(&[second()]).reply());

    assert!(!shows(&screen, "Cancelling…"));
    assert!(!shows(&screen, "Retry checking"));
    assert_eq!(cancel_buttons(&screen), 1);
}

// Given: a failed read after a lost reply
// When: a change of the reminders reads the list again, successfully
// Then: that read settles the Cancel without Retry
#[test]
fn the_next_successful_read_settles_a_cancel_after_a_failed_one() {
    let mut screen = popup(listing(&[first(), second()]));
    let cancel = cancel_first(&mut screen);
    reply(&mut screen, cancel, lost());
    let read = list_tag(&mut screen);
    reply(
        &mut screen,
        read,
        FeatureReply::Query(Err(FeatureError::new("storage is busy"))),
    );
    changed(&mut screen);
    let next = list_tag(&mut screen);
    reply(&mut screen, next, listing(&[second()]).reply());

    assert!(!shows(&screen, "unconfirmed"));
    assert_eq!(cancel_buttons(&screen), 1);
}

// Given: a press held on the first reminder's Cancel
// When: the list is read again unchanged, in another order, or with another reminder in
//       its place, before the release
// Then: the unchanged list takes the click, and no other reminder is ever cancelled
#[test]
fn a_press_is_never_a_cancel_of_the_row_that_took_its_place() {
    let third = row("three", "three", "Third reminder");
    for (replacement, unchanged) in [
        (vec![first(), second()], true),
        (vec![second(), first()], false),
        (vec![third, second()], false),
    ] {
        let mut screen = popup(listing(&[first(), second()]));
        hold_presses(&mut screen);
        let at = press(&mut screen, "Cancel", 0);
        changed(&mut screen);
        let read = list_tag(&mut screen);
        reply(&mut screen, read, listing(&replacement).reply());
        pointer(&mut screen, at, false);
        screen.harness.run_steps(2);

        let sent = sent(&mut screen);
        assert!(
            cancels(&sent).iter().all(|(_, id)| *id == "one"),
            "{:?}",
            cancels(&sent)
        );
        assert!(
            !unchanged || cancels(&sent).len() == 1,
            "the press is a click"
        );
    }
}

// Given: a press held on Re-register
// When: the reminder stops offering it, so that Cancel takes its place, before the release
// Then: nothing is cancelled
#[test]
fn a_press_on_re_register_is_never_a_cancel() {
    let mut page = listing(&[first()]);
    page.can_schedule = true;
    let mut screen = popup(page);
    hold_presses(&mut screen);
    // Near its left edge, which the narrower Cancel will cover once it moves there.
    let button = screen.harness.get_by_label("Re-register…").rect();
    let at = button.left_center() + egui::vec2(8.0, 0.0);
    screen.harness.event(egui::Event::PointerMoved(at));
    screen.harness.run_steps(1);
    pointer(&mut screen, at, true);
    changed(&mut screen);
    let read = list_tag(&mut screen);
    let mut unreusable = first();
    unreusable.failure = Some(ReminderFailure::ProjectChanged);
    let mut page = listing(&[unreusable]);
    page.can_schedule = true;
    reply(&mut screen, read, page.reply());
    assert!(screen.harness.query_by_label("Re-register…").is_none());
    assert!(
        screen.harness.get_by_label("Cancel").rect().contains(at),
        "Cancel now sits where the press began"
    );
    pointer(&mut screen, at, false);
    screen.harness.run_steps(2);

    assert!(cancels(&sent(&mut screen)).is_empty());
    assert!(!shows(&screen, "Cancelling…"));
}

// Given: the upcoming row of a recurring reminder and a delivered row of the same series
// When: Cancel is clicked, and the history is shown
// Then: only the upcoming row is marked, and only the series is named to the core
#[test]
fn only_the_upcoming_row_of_a_recurring_reminder_is_marked() {
    let upcoming = row("occurrence-2", "one", "Daily check");
    let mut delivered = row("one", "one", "Daily check");
    delivered.state = ReminderState::Delivered;
    let mut screen = popup(listing(std::slice::from_ref(&upcoming)));
    cancel_first(&mut screen);
    screen.harness.get_by_label("Cancelling…");

    click(&mut screen, "History", 0);
    screen.harness.run_steps(2);
    // The upcoming ones are read first.
    let active = list_tag(&mut screen);
    reply(&mut screen, active, listing(&[upcoming]).reply());
    let history = sent(&mut screen);
    let [Sent::List(read, query)] = &history[..] else {
        panic!("the history is read");
    };
    assert_eq!(query.status, ReminderListStatus::History);
    reply(&mut screen, *read, listing(&[delivered]).reply());
    screen.harness.get_by_label("Delivered");
    assert!(!shows(&screen, "Cancelling…"));

    click(&mut screen, "Upcoming", 0);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Cancelling…");
}

// Given: an unsettled Cancel in thr-1
// When: thr-2 is shown and a reminder cancelled there, then thr-1 is shown again
// Then: thr-2 is not blocked, and thr-1's refusal shows in thr-1's popup, not in thr-2's
#[test]
fn an_unsettled_cancel_does_not_block_another_conversation() {
    let mut screen = popup(listing(&[first()]));
    let older = cancel_first(&mut screen);

    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label_contains("Refactor storage writer")
        .click();
    screen.harness.run_steps(2);
    let read = list_tag(&mut screen);
    reply(&mut screen, read, listing(&[second()]).reply());
    open(&mut screen);
    click(&mut screen, "Cancel", 0);
    let other = sent(&mut screen);
    let [(newer, "two")] = cancels(&other)[..] else {
        panic!("thr-2 cancels its own reminder");
    };
    assert_ne!(older, newer);
    reply(&mut screen, older, refused("already delivered"));
    screen.harness.get_by_label("Cancelling…");
    assert!(!shows(&screen, "already delivered"));

    screen.harness.key_press(egui::Key::Escape);
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label_contains("Fix login redirect")
        .click();
    screen.harness.run_steps(2);
    let read = list_tag(&mut screen);
    reply(&mut screen, read, listing(&[first()]).reply());
    open(&mut screen);
    screen
        .harness
        .get_by_label("Not cancelled: “First reminder”: already delivered");
    assert_eq!(cancel_buttons(&screen), 1);
}

// Given: two upcoming reminders in the open popup
// When: Cancel is clicked on the first, its reply is lost, and the list still holds it
// Then: the button keeps its place and size while it waits, and its size afterwards
#[test]
fn the_cancel_button_keeps_its_place_and_size_while_it_waits() {
    let mut screen = popup(listing(&[first(), second()]));
    let button = |screen: &Screen| {
        let button = screen.harness.get_all_by_label("Cancel").next().unwrap();
        (button.rect(), button.accesskit_node().is_disabled())
    };
    let (idle, _) = button(&screen);

    let tag = cancel_first(&mut screen);

    let spinner = screen.harness.get_by_label("Cancelling…").rect();
    assert!(idle.contains_rect(spinner), "{spinner:?} in {idle:?}");
    assert_eq!(button(&screen), (idle, true));
    screen
        .harness
        .event(egui::Event::PointerMoved(egui::Pos2::ZERO));
    screen.harness.run_steps(2);
    screen.capture("reminder-pending");

    reply(&mut screen, tag, lost());
    screen
        .harness
        .get_by_label("Cancel unconfirmed… Reading the latest state.");
    // The popup grows upwards for the new line, so only the size is the button's own.
    let (unconfirmed, disabled) = button(&screen);
    assert_eq!((unconfirmed.size(), disabled), (idle.size(), true));
    screen.capture("reminder-unconfirmed");

    let read = list_tag(&mut screen);
    reply(&mut screen, read, listing(&[first(), second()]).reply());
    let (after, disabled) = button(&screen);
    assert_eq!(after.size(), idle.size());
    assert!(!disabled);
}

/// So many reminders that the popup's list is at its greatest height: a new line then leaves
/// the list where it is, so a change of its first button's place is the button's own.
fn full_list() -> Listing {
    let mut items = vec![first()];
    items.extend((2..=12).map(|n| {
        let id = format!("other-{n}");
        row(&id, &id, &format!("Reminder {n}"))
    }));
    listing(&items)
}

// Given: a popup whose list does not grow
// When: a Cancel is refused, or its reply is lost and the list is then read again
// Then: the line is shown, and the button is exactly where it was before the press
#[test]
fn a_resolved_cancel_leaves_the_button_where_it_was() {
    let button = |screen: &Screen| {
        let button = screen.harness.get_all_by_label("Cancel").next().unwrap();
        (button.rect(), button.accesskit_node().is_disabled())
    };

    let mut screen = popup(full_list());
    let (idle, _) = button(&screen);
    let tag = cancel_first(&mut screen);
    reply(&mut screen, tag, refused("already delivered"));
    screen
        .harness
        .get_by_label("Not cancelled: “First reminder”: already delivered");
    assert_eq!(button(&screen), (idle, false));

    let mut screen = popup(full_list());
    let (idle, _) = button(&screen);
    let tag = cancel_first(&mut screen);
    assert_eq!(button(&screen), (idle, true));
    reply(&mut screen, tag, lost());
    screen
        .harness
        .get_by_label("Cancel unconfirmed… Reading the latest state.");
    assert_eq!(button(&screen), (idle, true));
    let read = list_tag(&mut screen);
    reply(&mut screen, read, full_list().reply());
    screen
        .harness
        .get_by_label("Cancel not confirmed: “First reminder” is still scheduled");
    assert_eq!(button(&screen), (idle, false));
}

#[test]
fn a_refused_cancel_button_keeps_its_size() {
    let mut screen = popup(listing(&[first(), second()]));
    let size = |screen: &Screen| {
        screen
            .harness
            .get_all_by_label("Cancel")
            .next()
            .unwrap()
            .rect()
            .size()
    };
    let idle = size(&screen);

    let tag = cancel_first(&mut screen);
    reply(&mut screen, tag, refused("already delivered"));

    assert_eq!(size(&screen), idle);
    screen.capture("reminder-refused");
}
