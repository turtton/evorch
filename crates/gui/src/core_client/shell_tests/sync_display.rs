//! While the cut on screen is being replaced: what the window shows (the band, after a
//! moment), what it refuses (what changes state, from the first moment) and what it keeps
//! (navigation, drafts). Time is the frame's injected clock, never a wait.
use std::time::Duration;
use web_time::Instant;

use egui::Key;
use egui_kittest::kittest::{NodeT, Queryable};

use super::*;
use crate::core_client::{NOT_SENT_SYNCING, SYNC_VISIBLE_AFTER, SYNCING};
use workbench_protocol::{
    commands::Command,
    events::UiEvent,
    namespaces::{
        WorkspaceEvent,
        workspace::{ThreadReviewOrigin, WorkspaceCommand},
    },
};

fn syncing_at(screen: &mut Screen, start: Instant, elapsed: Duration) {
    screen.shared.lock().unwrap().begin_resync_at(start);
    screen.harness.state_mut().clock_at = Some(start + elapsed);
}

fn band(screen: &Screen) -> bool {
    screen.harness.query_by_label(SYNCING).is_some()
}

fn read_requests(actions: &[Action]) -> Vec<&Action> {
    actions
        .iter()
        .filter(|action| {
            matches!(
                action,
                Action::History(..)
                    | Action::Body(_)
                    | Action::Receipts(_)
                    | Action::ApprovalInput(_)
                    | Action::QuestionContext { .. }
                    | Action::OldQuestions { .. }
                    | Action::ShellOutput { .. }
            )
        })
        .collect()
}

fn stop_chat(thread: &str) -> Action {
    use workbench_protocol::{commands::StopChat, namespaces::ExecutionCommand};
    Action::Command {
        command: workbench_protocol::commands::Command::Execution(ExecutionCommand::StopChat(
            StopChat::root_only(
                ThreadId::new(thread).unwrap(),
                workbench_protocol::ids::RunId::new("run-1").unwrap(),
            ),
        )),
        draft: Some((thread.into(), 1)),
    }
}

fn type_message(screen: &mut Screen, text: &str) {
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Message").type_text(text);
    screen.harness.run_steps(2);
}

// Given: a cut being replaced for 399 ms, and then for 400 ms
// When: the window is drawn
// Then: the band shows at 400 ms and not before; a replacement that ends earlier never shows it
#[test]
fn the_band_shows_at_400_ms_and_not_at_399() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let footer = screen.shared.lock().unwrap().status.clone();
    let start = Instant::now();
    syncing_at(
        &mut screen,
        start,
        SYNC_VISIBLE_AFTER - Duration::from_millis(1),
    );
    screen.harness.run_steps(3);
    assert!(!band(&screen), "nothing is drawn at 399 ms");

    screen.harness.state_mut().clock_at = Some(start + SYNC_VISIBLE_AFTER);
    screen.harness.run_steps(3);
    assert!(band(&screen), "the band shows at 400 ms");
    screen.capture("");
    assert_eq!(
        screen.shared.lock().unwrap().status,
        footer,
        "no counts, ids or reasons are written to the footer"
    );

    // Installed before the time came: nothing was drawn, and nothing is drawn afterwards.
    let mut quick = self::screen(egui::vec2(1440.0, 900.0));
    quick.settle();
    syncing_at(&mut quick, start, Duration::from_millis(100));
    quick.harness.run_steps(3);
    super::history_refresh::replace_with_snapshot(&quick, |_| {});
    quick.harness.state_mut().clock_at = Some(start + SYNC_VISIBLE_AFTER * 2);
    quick.harness.run_steps(3);
    assert!(!band(&quick));
}

// Given: a replacement shorter than the time it takes to be shown, and a typed message
// When: Enter is pressed
// Then: nothing is sent and no band is drawn; the words wait as not sent with the reason, and
//       once restored the same Enter after the new cut is installed is sent
#[test]
fn a_message_refused_while_the_session_is_read_again_is_not_sent_with_its_reason() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    type_message(&mut screen, "hello there");
    syncing_at(&mut screen, Instant::now(), Duration::from_millis(50));
    screen.harness.key_press(Key::Enter);
    screen.harness.run_steps(2);

    let actions = screen.settle();
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Command { .. })),
        "a message was sent from the cut that is being replaced"
    );
    assert!(!band(&screen));
    {
        let shared = screen.shared.lock().unwrap();
        assert!(!shared.sending.contains("thr-1"));
        assert_eq!(shared.status, NOT_SENT_SYNCING);
    }
    screen
        .harness
        .get_by_label_contains("Not sent: the session was read again before it went out");

    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Restore to composer").click();
    screen.harness.run_steps(2);
    assert_eq!(screen.draft("thr-1"), "hello there");
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.harness.key_press(Key::Enter);
    screen.harness.run_steps(2);
    let sent: Vec<_> = screen
        .settle()
        .into_iter()
        .filter(|action| matches!(action, Action::Command { .. }))
        .collect();
    assert_eq!(sent.len(), 1, "a new send after the replacement goes out");
}

// Given: a replacement under way, and a stop queued from the old cut
// When: they reach the queue
// Then: none is sent, the input they came from is kept, and what is refused is said as
//       "not sent", never as a lost connection
#[test]
fn what_changes_state_is_refused_while_the_cut_is_replaced() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut shared = Shared::default();
    shared.begin_resync_at(Instant::now());
    shared.drafts.insert(
        "t".into(),
        crate::core_client::Draft {
            text: "keep me".into(),
            revision: 1,
            ..Default::default()
        },
    );
    crate::core_client::enqueue(&tx, &mut shared, stop_chat("t"));
    assert!(rx.try_recv().is_err(), "the stop was not queued");
    assert!(!shared.sending.contains("t"));
    assert_eq!(shared.drafts["t"].text, "keep me");
    assert_eq!(shared.status, NOT_SENT_SYNCING);

    // A navigation is not a change of state and goes through.
    crate::core_client::enqueue(&tx, &mut shared, Action::Reconnect);
    assert!(matches!(rx.try_recv(), Ok(Action::Reconnect)));
}

// Given: a replacement under way, and a conversation that was not read yet
// When: another thread is selected, and several frames are drawn
// Then: the selection moves, the conversation stays loading, no read of it is made or marked as
//       asked; once the new cut is installed the selected thread's first page is asked for
//       once, the previous one's never, and further frames ask for nothing more
#[test]
fn a_selection_during_the_replacement_is_read_once_after_it() {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    let start = Instant::now();
    syncing_at(&mut screen, start, SYNC_VISIBLE_AFTER);
    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    // The sidebar is answered on the new cut; a replacement that began again holds its reads.
    screen.settle();
    syncing_at(&mut screen, start, SYNC_VISIBLE_AFTER);

    screen
        .harness
        .get_by_label("Refactor storage writer")
        .click();
    let mut during = Vec::new();
    for _ in 0..4 {
        during.extend(screen.settle());
    }
    let thr_2 = ThreadId::new("thr-2").unwrap();
    assert_eq!(screen.harness.state().selected, Some(thr_2.clone()));
    assert!(
        read_requests(&during).is_empty(),
        "the conversation asked {} reads while the cut was replaced",
        read_requests(&during).len()
    );
    {
        let shared = screen.shared.lock().unwrap();
        assert!(!shared.cache.history_loading("thr-2"));
        assert!(shared.cache.want_history("thr-2"), "still to be asked");
    }

    super::history_refresh::replace_with_snapshot(&screen, |_| {});
    let mut after = screen.settle();
    after.extend(screen.settle());
    let firsts: Vec<_> = after
        .iter()
        .filter_map(|action| match action {
            Action::History(thread, None, false) => Some(thread.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(firsts, ["thr-2"], "the current selection, once");
    assert!(screen.shared.lock().unwrap().cache.history_loading("thr-2"));
}

// Given: a replacement that is shown, at a wide and at a narrow window
// When: a thread in the sidebar is clicked
// Then: the band and the dimming do not take the click: it selects the thread
#[test]
fn the_band_does_not_take_the_navigation() {
    for width in [1440.0, 720.0] {
        let mut screen = screen(egui::vec2(width, 900.0));
        screen.settle();
        syncing_at(&mut screen, Instant::now(), SYNC_VISIBLE_AFTER);
        screen.harness.run_steps(3);
        assert!(band(&screen), "{width}");
        if width < 800.0 {
            continue;
        }
        screen
            .harness
            .get_by_label("Refactor storage writer")
            .click();
        screen.harness.run_steps(3);
        assert_eq!(
            screen.harness.state().selected,
            Some(ThreadId::new("thr-2").unwrap())
        );
        assert!(band(&screen), "the band stays until the new cut is in");
    }
}

// Given: a running conversation with an approval waiting, and a replacement that is shown
// When: the conversation is drawn
// Then: Attach, Queue and Reject are off while the replacement is shown, and on before; so is
//       Stop, the one button of an empty draft
#[test]
fn a_shown_replacement_turns_the_change_controls_off() {
    use egui::accesskit::Role;
    let controls = |screen: &Screen| -> Vec<(String, bool)> {
        ["Attach files", "Queue", "Reject"]
            .into_iter()
            .flat_map(|label| {
                screen
                    .harness
                    .get_all_by_role_and_label(Role::Button, label)
                    .map(|node| (label.to_owned(), node.accesskit_node().is_disabled()))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    type_message(&mut screen, "hello there");
    let before = controls(&screen);
    assert!(before.len() >= 3, "{before:?}");
    assert!(before.iter().all(|(_, off)| !off), "{before:?}");

    syncing_at(
        &mut screen,
        Instant::now(),
        SYNC_VISIBLE_AFTER - Duration::from_millis(1),
    );
    screen.harness.run_steps(3);
    assert!(
        controls(&screen).iter().all(|(_, off)| !off),
        "nothing is drawn off before the band"
    );

    screen.harness.state_mut().clock_at = Some(Instant::now() + SYNC_VISIBLE_AFTER * 2);
    screen.harness.run_steps(3);
    let during = controls(&screen);
    assert_eq!(during.len(), before.len());
    assert!(during.iter().all(|(_, off)| *off), "{during:?}");
    screen.shared.lock().unwrap().drafts.clear();
    screen.harness.run_steps(3);
    let stops: Vec<_> = screen
        .harness
        .get_all_by_role_and_label(Role::Button, "Stop")
        .map(|node| node.accesskit_node().is_disabled())
        .collect();
    assert!(
        !stops.is_empty() && stops.iter().all(|off| *off),
        "{stops:?}"
    );
}

fn workspace_commands(actions: &[Action]) -> Vec<&WorkspaceCommand> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Feature(FeatureAction {
                request: FeatureRequest::Command(Command::Workspace(command)),
                ..
            }) => Some(command),
            _ => None,
        })
        .collect()
}

/// The workspace feature has to read its threads' details again.
fn details_out_of_date(screen: &Screen) {
    screen
        .shared
        .lock()
        .unwrap()
        .features
        .event(&UiEvent::Workspace(WorkspaceEvent::WorkspaceChanged {
            revision: Revision(99),
        }));
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Rename,
    ModelChoice,
    SandboxReview,
}

impl Change {
    fn screen(self) -> Screen {
        use workbench_protocol::namespaces::settings::SandboxEscalationMode;
        let size = egui::vec2(1440.0, 900.0);
        let mut screen = match self {
            Self::SandboxReview => {
                return super::composer::review_screen(
                    size,
                    SandboxEscalationMode::Auto,
                    Some((SandboxEscalationMode::Off, ThreadReviewOrigin::Explicit)),
                );
            }
            _ => self::screen(size),
        };
        super::composer::offer_models("fixture/default");
        screen.settle();
        screen.harness.run_steps(2);
        screen
    }

    fn make(self, screen: &mut Screen) {
        use egui::accesskit::Role;
        match self {
            Self::Rename => {
                screen
                    .harness
                    .get_by_label("Refactor storage writer")
                    .click_secondary();
                screen.harness.run_steps(2);
                screen.harness.get_by_label("Rename…").click();
                screen.harness.run_steps(2);
                screen.harness.event(egui::Event::Text("!".into()));
                screen.harness.run_steps(2);
                screen.harness.key_press(Key::Enter);
                screen.harness.run_steps(2);
            }
            Self::ModelChoice => {
                screen.harness.get_by_label("fixture/default").click();
                screen.harness.run_steps(2);
                screen.harness.key_press(Key::ArrowDown);
                screen.harness.key_press(Key::Enter);
                screen.harness.run_steps(2);
            }
            Self::SandboxReview => {
                screen
                    .harness
                    .get_by_label("Sandbox review: Deny, own setting for this thread")
                    .click();
                screen.harness.run_steps(3);
                screen
                    .harness
                    .get_by_role_and_label(
                        Role::RadioButton,
                        "Yolo \u{2014} No review or confirmation",
                    )
                    .click();
                screen.harness.run_steps(3);
            }
        }
    }
}

// Given: a thread whose detail has to be read again, and a change that waits for that detail
// When: the change is made while the cut is being replaced, the queries of the old cut are
//       refused, the new cut is installed and its details are read
// Then: nothing was sent meanwhile and the change was not kept: no command comes out when the
//       detail arrives. Made on an ordinary cut, the same change is sent once the detail is read.
#[test]
fn a_change_decided_during_the_replacement_is_not_kept_for_the_detail() {
    for change in [Change::Rename, Change::ModelChoice, Change::SandboxReview] {
        let mut screen = change.screen();
        details_out_of_date(&screen);
        screen.harness.run_steps(2);
        change.make(&mut screen);
        let sent = workspace_commands_of(pump(&mut screen));
        assert_eq!(
            sent.len(),
            1,
            "{change:?}: the control sends the change once"
        );

        let mut screen = change.screen();
        details_out_of_date(&screen);
        screen.harness.run_steps(2);
        syncing_at(&mut screen, Instant::now(), Duration::from_millis(50));
        change.make(&mut screen);
        screen.harness.run_steps(3);
        let held: Vec<Action> = std::iter::from_fn(|| screen.actions.try_recv().ok()).collect();
        assert!(
            workspace_commands(&held).is_empty()
                && !held
                    .iter()
                    .any(|action| matches!(action, Action::Command { .. })),
            "{change:?}: nothing changing state is queued while the cut is replaced"
        );
        {
            let mut shared = screen.shared.lock().unwrap();
            for action in held {
                crate::core_client::connection::refuse_in(&mut shared, action);
            }
        }
        super::history_refresh::replace_with_snapshot(&screen, |_| {});
        let after = pump(&mut screen);
        assert!(
            workspace_commands(&after).is_empty(),
            "{change:?}: the change decided on the old cut is sent with the new detail"
        );
    }
}

fn workspace_commands_of(actions: Vec<Action>) -> Vec<WorkspaceCommand> {
    workspace_commands(&actions).into_iter().cloned().collect()
}

/// Answers the workspace's queries as the fixture does for a few frames, whether or not a
/// command of the workspace is left unanswered; returns the other actions.
fn pump(screen: &mut Screen) -> Vec<Action> {
    let mut others = Vec::new();
    for _ in 0..8 {
        screen.harness.run_steps(1);
        while let Ok(action) = screen.actions.try_recv() {
            match action {
                Action::Feature(FeatureAction {
                    feature: FeatureId::Workspace,
                    tag,
                    request: FeatureRequest::Query(Query::Workspace(query)),
                }) if !matches!(query, WorkspaceQuery::SearchThreads(_)) => {
                    let reply = FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query))));
                    screen
                        .shared
                        .lock()
                        .unwrap()
                        .features
                        .reply(FeatureId::Workspace, tag, reply);
                }
                other => others.push(other),
            }
        }
    }
    others
}
