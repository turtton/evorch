//! Rename, the model picker, archive, restore and pin of a thread, a goal's two switches and
//! a side question's close:
//! each shows that it was pressed in the frame of the click, keeps its place and size, and says
//! what came of it. Nothing is sent twice.
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::commands::{Command, CommandReply, CommandResult};
use workbench_protocol::namespaces::workspace::{
    Applied, WorkspaceCommand, WorkspaceRejection, WorkspaceResult,
};
use workbench_protocol::namespaces::{ExecutionCommand, ExecutionQuery, ExecutionReply};

use super::super::connection::click_support::{Answer, deliver_feature};
use super::composer::offer_models;
use super::progress_band::{reply as execution_reply, shell_jobs_in_front};
use super::side_commands::btw_view;
use super::*;

const REASON: &str = "the target is busy";
/// A thread of the fixture that can be archived, pinned and renamed.
const TITLE: &str = "Migrate the lane table";
const THREAD: &str = "thr-7";

fn open() -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.run_steps(4);
    screen.settle();
    screen
}

fn pointer(screen: &mut Screen, at: egui::Pos2, button: egui::PointerButton, pressed: bool) {
    screen.harness.event(egui::Event::PointerButton {
        pos: at,
        button,
        pressed,
        modifiers: egui::Modifiers::NONE,
    });
    screen.harness.run_steps(1);
}

/// Clicks `at` and stops at the frame that took the release.
fn click_at(screen: &mut Screen, at: egui::Pos2, button: egui::PointerButton) {
    screen.harness.event(egui::Event::PointerMoved(at));
    screen.harness.run_steps(1);
    pointer(screen, at, button, true);
    pointer(screen, at, button, false);
}

fn click(screen: &mut Screen, at: egui::Rect) {
    click_at(screen, at.center(), egui::PointerButton::Primary);
}

#[track_caller]
fn rect(screen: &Screen, label: &str) -> egui::Rect {
    screen.harness.get_by_label(label).rect()
}

/// The control named `label` on the row of the thread titled `title`.
#[track_caller]
fn beside(screen: &Screen, title: &str, label: &str) -> egui::Rect {
    let row = rect(screen, title).y_range().expand(4.0);
    screen
        .harness
        .query_all_by_label(label)
        .map(|node| node.rect())
        .find(|rect| row.contains(rect.center().y))
        .unwrap_or_else(|| panic!("no {label} beside {title}"))
}

/// Whether the control named `label` at `at` takes a press.
fn enabled(screen: &Screen, label: &str, at: egui::Rect) -> bool {
    !screen
        .harness
        .query_all_by_label(label)
        .find(|node| node.rect() == at)
        .unwrap_or_else(|| panic!("no {label} at {at:?}"))
        .accesskit_node()
        .is_disabled()
}

fn shows(screen: &Screen, part: &str) -> bool {
    screen
        .harness
        .query_all_by_label_contains(part)
        .next()
        .is_some()
}

/// The next command a feature asks for, with the workspace's reads answered from the fixture
/// on the way; none when nothing is asked any more.
fn next_command(screen: &mut Screen) -> Option<FeatureAction> {
    next_command_reading(screen, |_| ())
}

/// [`next_command`], with each thread detail it reads changed by `patch`: what the core holds
/// after it took a command.
fn next_command_reading(
    screen: &mut Screen,
    patch: impl Fn(&mut ThreadDetail),
) -> Option<FeatureAction> {
    for _ in 0..6 {
        screen.harness.run_steps(1);
        while let Ok(action) = screen.actions.try_recv() {
            let Action::Feature(action) = action else {
                continue;
            };
            match &action.request {
                FeatureRequest::Command(_) => return Some(action),
                FeatureRequest::Query(Query::Workspace(query)) => {
                    let mut held = answer(query);
                    if let WorkspaceReply::ThreadDetail(detail) = &mut held {
                        patch(detail);
                    }
                    let reply = FeatureReply::Query(Ok(QueryReply::Workspace(held)));
                    let mut shared = screen.shared.lock().unwrap();
                    shared.features.reply(action.feature, action.tag, reply);
                }
                FeatureRequest::Query(_) => {}
            }
        }
    }
    None
}

fn command_of(action: &FeatureAction) -> &Command {
    let FeatureRequest::Command(command) = &action.request else {
        panic!("a command");
    };
    command
}

/// Clicks the control named `label` at `idle` and checks what each must do in that frame: a
/// spinner named `progress` inside it, the control off, at exactly the same place and size.
/// Returns the one command the click sends.
fn press(screen: &mut Screen, label: &str, idle: egui::Rect, progress: &str) -> FeatureAction {
    assert!(enabled(screen, label, idle));
    assert!(!shows(screen, progress));
    click(screen, idle);
    waits(screen, label, idle, progress);
    let action = next_command(screen).expect("the command");
    assert!(next_command(screen).is_none(), "one command for one click");
    waits(screen, label, idle, progress);
    action
}

#[track_caller]
fn waits(screen: &Screen, label: &str, at: egui::Rect, progress: &str) {
    let spinner = rect(screen, progress);
    assert!(at.contains_rect(spinner), "{spinner:?} in {at:?}");
    assert!(!enabled(screen, label, at), "{label} at its place is off");
}

fn reply(screen: &mut Screen, action: FeatureAction, answer: Answer) {
    deliver_feature(&screen.shared, &screen.harness.ctx, action, answer);
    screen.harness.run_steps(4);
}

fn result(result: WorkspaceResult) -> Answer {
    Answer::With(Box::new(CommandReply::with_result(
        CommandResult::Workspace(result),
    )))
}

fn applied() -> Answer {
    result(WorkspaceResult::Applied(Applied {
        revision: Revision(2),
        changed: true,
        project: None,
    }))
}

fn set_row(screen: &mut Screen, patch: impl FnOnce(&mut ThreadSummary)) {
    patch(
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .threads
            .get_mut(THREAD)
            .unwrap(),
    );
    screen.harness.run_steps(4);
}

// Given: a thread row's Pin
// When: it is pressed, refused, pressed again, taken and shown by the row
// Then: it waits in place with a spinner, says why it was not pinned, waits for the row after
//       being taken and then offers Unpin in the same place
#[test]
fn pin_waits_in_place_until_the_row_shows_it() {
    let mut screen = open();
    let idle = beside(&screen, TITLE, "☆");

    let action = press(&mut screen, "☆", idle, "Pinning…");
    assert!(matches!(
        command_of(&action),
        Command::Workspace(WorkspaceCommand::SetFamilyPinned(pin)) if pin.pinned
    ));
    reply(&mut screen, action, Answer::Refuse(REASON));
    screen.harness.get_by_label_contains("Not pinned:");
    assert_eq!(beside(&screen, TITLE, "☆"), idle);
    assert!(enabled(&screen, "☆", idle));
    assert!(next_command(&mut screen).is_none(), "nothing is resent");

    let action = press(&mut screen, "☆", idle, "Pinning…");
    assert!(
        !shows(&screen, "Not pinned:"),
        "a new press settles the line"
    );
    reply(&mut screen, action, applied());
    next_command_reading(&mut screen, |detail| detail.pinned = true);
    waits(&screen, "☆", idle, "Pinning…");

    set_row(&mut screen, |row| row.pinned = true);
    assert!(!shows(&screen, "Pinning…"));
    let pinned = beside(&screen, TITLE, "★");
    assert!(enabled(&screen, "★", pinned));
}

// Given: a pinned thread's row, whose Unpin is the filled pin
// When: it is pressed and the request never leaves the window
// Then: it waited in the same place, then says why and offers Unpin again
#[test]
fn unpin_waits_in_place_with_the_filled_pin() {
    let mut screen = open();
    let title = "Refactor storage writer";
    let idle = beside(&screen, title, "★");

    let action = press(&mut screen, "★", idle, "Unpinning…");
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .refuse(&action, "disconnected");
    screen.harness.run_steps(4);

    screen.harness.get_by_label("Not unpinned: disconnected");
    assert_eq!(beside(&screen, title, "★"), idle);
    assert!(enabled(&screen, "★", idle));
}

// Given: a thread row's Archive
// When: it is pressed and the reply is lost
// Then: it waits in place, says the archive is unconfirmed, and once the thread is read again
//       says it was not confirmed and offers Archive again; nothing is resent
#[test]
fn a_lost_archive_is_settled_by_reading_the_thread_again() {
    let mut screen = open();
    let idle = beside(&screen, TITLE, "Archive");

    let action = press(&mut screen, "Archive", idle, "Archiving…");
    assert!(matches!(
        command_of(&action),
        Command::Workspace(WorkspaceCommand::SetFamilyArchived(archive)) if archive.archived
    ));
    deliver_feature(&screen.shared, &screen.harness.ctx, action, Answer::Lose);
    screen.harness.run_steps(1);
    screen.harness.get_by_label_contains("Archive unconfirmed");
    waits(&screen, "Archive", idle, "Archiving…");

    assert!(next_command(&mut screen).is_none(), "nothing is resent");
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label_contains("Archive not confirmed");
    assert!(!shows(&screen, "Archiving…"));
    assert_eq!(beside(&screen, TITLE, "Archive"), idle);
    assert!(enabled(&screen, "Archive", idle));
}

// Given: an archived thread's Restore
// When: it is pressed and the core rejects it as changed elsewhere
// Then: it waits in place with a spinner, then says why and offers Restore again
#[test]
fn restore_waits_in_place_and_says_why_it_was_not_restored() {
    let mut screen = open();
    if screen.harness.query_by_label("Restore").is_none() {
        screen
            .harness
            .get_all_by_label_contains("Archived")
            .next()
            .expect("the archived section")
            .click();
        screen.harness.run_steps(8);
        screen.settle();
    }
    let idle = rect(&screen, "Restore");

    let action = press(&mut screen, "Restore", idle, "Restoring…");
    reply(
        &mut screen,
        action,
        result(WorkspaceResult::Rejected(WorkspaceRejection::Conflict {
            expected: Revision(1),
            actual: Revision(2),
        })),
    );
    next_command(&mut screen);

    screen
        .harness
        .get_by_label_contains("Not restored: changed elsewhere");
    assert_eq!(rect(&screen, "Restore"), idle);
    assert!(enabled(&screen, "Restore", idle));
}

/// Opens the row's Rename field, types `text` and confirms with Enter; returns the field.
fn rename_to(screen: &mut Screen, text: &str) -> egui::Rect {
    let title = rect(screen, TITLE);
    click_at(screen, title.center(), egui::PointerButton::Secondary);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Rename…").click();
    screen.harness.run_steps(3);
    let field = |screen: &Screen| {
        screen
            .harness
            .get_all_by_role(Role::TextInput)
            .find(|node| node.rect().y_range().contains(title.center().y))
            .expect("the rename field")
            .rect()
    };
    let idle = field(screen);
    screen.harness.event(egui::Event::Key {
        key: egui::Key::A,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    });
    screen.harness.event(egui::Event::Text(text.into()));
    screen.harness.run_steps(2);
    screen.harness.key_press(egui::Key::Enter);
    screen.harness.run_steps(1);
    assert_eq!(field(screen), idle, "the field keeps its place and size");
    idle
}

// Given: a thread row's rename field
// When: a new title is confirmed, refused, confirmed again and shown by the row
// Then: the field stays in place, off and with a spinner; a refusal says why and brings the
//       title back; the row's new title ends the wait
#[test]
fn a_confirmed_rename_keeps_the_field_until_it_is_settled() {
    let mut screen = open();
    let field = rename_to(&mut screen, "Lane table");
    let spinner = rect(&screen, "Renaming…");
    assert!(field.contains_rect(spinner), "{spinner:?} in {field:?}");
    let action = next_command(&mut screen).expect("the rename");
    assert!(matches!(
        command_of(&action),
        Command::Workspace(WorkspaceCommand::RenameThread(rename)) if rename.title == "Lane table"
    ));

    reply(&mut screen, action, Answer::Refuse(REASON));
    screen.harness.get_by_label_contains("Not renamed:");
    screen.harness.get_by_label(TITLE);
    assert!(!shows(&screen, "Renaming…"));
    assert!(next_command(&mut screen).is_none(), "nothing is resent");

    rename_to(&mut screen, "Lane table");
    let action = next_command(&mut screen).expect("the rename");
    reply(&mut screen, action, applied());
    next_command_reading(&mut screen, |detail| detail.title = "Lane table".into());
    screen.harness.get_by_label("Renaming…");
    set_row(&mut screen, |row| row.title = "Lane table".into());
    assert!(!shows(&screen, "Renaming…"));
    screen.harness.get_by_label("Lane table");
}

// Given: a thread row's rename field
// When: a new title is confirmed and the reply is lost
// Then: the field waits, says so, and the next read of the thread says it was not confirmed
#[test]
fn a_lost_rename_is_settled_by_reading_the_thread_again() {
    let mut screen = open();
    rename_to(&mut screen, "Lane table");
    let action = next_command(&mut screen).expect("the rename");

    deliver_feature(&screen.shared, &screen.harness.ctx, action, Answer::Lose);
    screen.harness.run_steps(1);
    screen.harness.get_by_label_contains("Rename unconfirmed");
    screen.harness.get_by_label("Renaming…");

    assert!(next_command(&mut screen).is_none(), "nothing is resent");
    screen.harness.run_steps(4);
    screen.harness.get_by_label_contains("Rename not confirmed");
    screen.harness.get_by_label(TITLE);
}

/// A conversation whose model picker offers `m1` and `m2`.
fn with_models() -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    offer_models("fixture/default");
    screen.settle();
    screen.harness.run_steps(4);
    screen.settle();
    screen
}

/// Chooses `m1` in the picker and stops at the frame that took the choice.
fn choose_m1(screen: &mut Screen, idle: egui::Rect) {
    click(screen, idle);
    screen.harness.run_steps(3);
    let row = screen
        .harness
        .get_all_by_label_contains("m1")
        .next()
        .expect("the model in the list")
        .rect();
    click(screen, row);
}

// Given: the composer's model button
// When: a model is chosen, refused, chosen again and the reply lost
// Then: the button waits in place with a spinner, says why the model did not change, and after
//       a lost reply reads the thread again without resending
#[test]
fn a_chosen_model_waits_on_the_picker_button() {
    let mut screen = with_models();
    let idle = rect(&screen, "fixture/default");

    choose_m1(&mut screen, idle);
    waits(&screen, "fixture/default", idle, "Changing model…");
    let action = next_command(&mut screen).expect("the choice");
    assert!(matches!(
        command_of(&action),
        Command::Workspace(WorkspaceCommand::SetThreadModelChoice(_))
    ));
    waits(&screen, "fixture/default", idle, "Changing model…");
    reply(&mut screen, action, Answer::Refuse(REASON));
    next_command(&mut screen);
    screen.harness.get_by_label_contains("Model not changed:");
    assert!(!shows(&screen, "Changing model…"));
    let again = rect(&screen, "fixture/default");
    assert_eq!(again.size(), idle.size());
    assert!(enabled(&screen, "fixture/default", again));

    choose_m1(&mut screen, again);
    waits(&screen, "fixture/default", again, "Changing model…");
    let action = next_command(&mut screen).expect("the choice");
    deliver_feature(&screen.shared, &screen.harness.ctx, action, Answer::Lose);
    screen.harness.run_steps(1);
    screen
        .harness
        .get_by_label_contains("Model change unconfirmed");
    assert!(next_command(&mut screen).is_none(), "nothing is resent");
    screen.harness.run_steps(4);
    screen
        .harness
        .get_by_label_contains("Model change not confirmed");
    assert!(!shows(&screen, "Changing model…"));
}

/// Answers the execution feature's reads until it asks for none, the goal's switches as given.
fn read_goal(screen: &mut Screen, review: bool, paused: bool) {
    for _ in 0..6 {
        screen.harness.run_steps(2);
        for action in screen.settle() {
            let Action::Feature(FeatureAction {
                feature: FeatureId::Execution,
                tag,
                request: FeatureRequest::Query(Query::Execution(query)),
            }) = action
            else {
                continue;
            };
            let Some(mut answer) = execution_reply(&query) else {
                continue;
            };
            if let ExecutionReply::ThreadExecution(execution) = &mut answer {
                let goal = execution.goal.as_mut().unwrap();
                goal.review_enabled = review;
                goal.checks_paused = paused;
            }
            let reply = FeatureReply::Query(Ok(QueryReply::Execution(answer)));
            let mut shared = screen.shared.lock().unwrap();
            shared.features.reply(FeatureId::Execution, tag, reply);
        }
    }
}

// Given: the goal band's Pause goal checks
// When: it is pressed, refused, pressed again and the core's goal says paused
// Then: it waits in place, says why, and then offers Resume in the same place
#[test]
fn pausing_goal_checks_waits_in_place_until_the_goal_shows_it() {
    let mut screen = shell_jobs_in_front();
    let label = "Pause goal checks";
    let idle = rect(&screen, label);

    let action = press(&mut screen, label, idle, "Pausing goal checks…");
    assert!(matches!(
        command_of(&action),
        Command::Execution(ExecutionCommand::SetGoalChecksPaused(pause)) if pause.paused
    ));
    reply(&mut screen, action, Answer::Refuse(REASON));
    read_goal(&mut screen, false, false);
    screen
        .harness
        .get_by_label_contains("Goal checks not paused:");
    let again = rect(&screen, label);
    assert_eq!(again.size(), idle.size());
    assert!(enabled(&screen, label, again));

    let action = press(&mut screen, label, again, "Pausing goal checks…");
    reply(&mut screen, action, Answer::Accept);
    read_goal(&mut screen, false, true);
    assert!(!shows(&screen, "Pausing goal checks…"));
    let resume = rect(&screen, "Resume goal checks");
    assert_eq!(resume.size(), idle.size());
    assert!(enabled(&screen, "Resume goal checks", resume));
}

// Given: the goal band's review switch
// When: it is pressed and the reply is lost
// Then: it waits in place, says so, and a read of the goal says it was not confirmed
#[test]
fn a_lost_review_switch_is_settled_by_reading_the_goal_again() {
    let mut screen = shell_jobs_in_front();
    let label = "Enable independent review before completion";
    let idle = rect(&screen, label);

    let action = press(&mut screen, label, idle, "Enabling review…");
    assert!(matches!(
        command_of(&action),
        Command::Execution(ExecutionCommand::SetGoalReview(review)) if review.enabled
    ));
    deliver_feature(&screen.shared, &screen.harness.ctx, action, Answer::Lose);
    screen.harness.run_steps(1);
    screen
        .harness
        .get_by_label_contains("Enabling review unconfirmed");
    screen.harness.get_by_label("Enabling review…");

    read_goal(&mut screen, false, false);
    screen.harness.get_by_label_contains("Review not confirmed");
    assert!(!shows(&screen, "Enabling review…"));
    let again = rect(&screen, label);
    assert_eq!(again.size(), idle.size());
    assert!(enabled(&screen, label, again));
}

/// Answers the side question's reads with "still being answered" until nothing is asked, and
/// returns the cancels the feature asked for.
fn read_pending_question(screen: &mut Screen) -> Vec<FeatureAction> {
    let mut cancels = Vec::new();
    for _ in 0..6 {
        screen.harness.run_steps(2);
        for action in screen.settle() {
            let Action::Feature(action) = action else {
                continue;
            };
            match &action.request {
                FeatureRequest::Command(_) => cancels.push(action),
                FeatureRequest::Query(Query::Execution(ExecutionQuery::GetBtw(get))) => {
                    let view = btw_view(&get.operation_id, "pending", None, true);
                    let reply = FeatureReply::Query(Ok(QueryReply::Execution(
                        ExecutionReply::Btw(Box::new(view)),
                    )));
                    let mut shared = screen.shared.lock().unwrap();
                    shared.features.reply(action.feature, action.tag, reply);
                }
                FeatureRequest::Query(_) => {}
            }
        }
    }
    cancels
}

// Given: the card of a side question still being answered
// When: it is closed and refused, closed again and the reply lost, then closed and taken
// Then: the close button waits in place with a spinner, the card says why nothing was
//       cancelled or that it is not known, and goes once the cancel is taken
#[test]
fn closing_a_side_question_waits_for_the_cancel_on_its_button() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.send_text("/btw first?");
    read_pending_question(&mut screen);
    let label = "Close side question";
    let progress = "Cancelling…";
    let idle = rect(&screen, label);

    let close = |screen: &mut Screen, at: egui::Rect| {
        click(screen, at);
        waits(screen, label, at, progress);
        let mut cancels = read_pending_question(screen);
        assert_eq!(cancels.len(), 1, "one cancel for one click");
        waits(screen, label, at, progress);
        cancels.remove(0)
    };
    let cancel = close(&mut screen, idle);
    reply(&mut screen, cancel, Answer::Refuse(REASON));
    screen.harness.get_by_label_contains("Not cancelled:");
    let again = rect(&screen, label);
    assert_eq!(again.size(), idle.size());
    assert!(enabled(&screen, label, again));

    let cancel = close(&mut screen, again);
    deliver_feature(&screen.shared, &screen.harness.ctx, cancel, Answer::Lose);
    screen.harness.run_steps(1);
    screen.harness.get_by_label_contains("Cancel unconfirmed");
    assert!(
        read_pending_question(&mut screen).is_empty(),
        "nothing is resent"
    );
    screen.harness.get_by_label_contains("Cancel not confirmed");

    let last = rect(&screen, label);
    let cancel = close(&mut screen, last);
    reply(&mut screen, cancel, Answer::Accept);
    assert!(screen.harness.query_by_label(label).is_none());
}
