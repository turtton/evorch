//! The Web's shell drawn by the same code the desktop compiles: the dock of the panes the Web
//! offers at a wide window, one column at a narrow one, and what neither may open.
use egui_kittest::kittest::Queryable;
use workbench_protocol::{
    commands::{ApprovalDecision, Command},
    ids::PageCursor,
    namespaces::ApprovalsCommand,
};

use super::*;
use crate::core_client::persistence::{
    ClientStateStore, Layout, SavedNode, SavedState, SavedTab, SplitDirection,
};
use crate::core_client::web_shell::{Route, WebShell, allow, sheet::Outcome};

const PHONE: egui::Vec2 = egui::vec2(390.0, 844.0);
const DESKTOP: egui::Vec2 = egui::vec2(1280.0, 800.0);

fn local() -> super::super::local::LocalPanes {
    super::super::local::LocalPanes::new(Arc::new(crate::diff::FixtureDiffSource::empty()), None)
}

fn web_screen(size: egui::Vec2, web: WebShell) -> Screen {
    web_screen_from(size, web, |_| ())
}

fn web_screen_from(size: egui::Vec2, web: WebShell, patch: impl FnOnce(&mut Shared)) -> Screen {
    let (tx, actions) = tokio::sync::mpsc::channel(256);
    let mut populated = populated();
    patch(&mut populated);
    let shared = Arc::new(Mutex::new(populated));
    let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
        .with_local_panes(local())
        .with_web_shell(web);
    build(size, screen, shared, actions)
}

fn build(
    size: egui::Vec2,
    screen: CoreClientScreen,
    shared: Arc<Mutex<Shared>>,
    actions: tokio::sync::mpsc::Receiver<Action>,
) -> Screen {
    let harness = Harness::builder()
        .with_accessibility_check(false)
        .allow_missing_glyphs()
        .with_size(size)
        .build_ui_state(|ui, screen: &mut CoreClientScreen| screen.ui(ui), screen);
    crate::theme::style::install_preset(&harness.ctx, crate::theme::style::ThemePreset::Graphite);
    Screen {
        harness,
        shared,
        actions,
    }
}

/// A Web window already on the thread `thr-1` of `proj-1`, settled.
fn selected(size: egui::Vec2, web: WebShell) -> Screen {
    let mut screen = web_screen(size, web);
    screen.settle();
    {
        let state = screen.harness.state_mut();
        state.project = Some(ProjectId::new("proj-1").unwrap());
        state.selected = Some(ThreadId::new("thr-1").unwrap());
    }
    screen.settle();
    screen
}

fn every_tab(screen: &Screen) -> Vec<CoreTab> {
    let state = screen.harness.state();
    let mut tabs: Vec<CoreTab> = state.dock.iter_all_tabs().map(|(_, tab)| *tab).collect();
    for dock in state.side.docks() {
        tabs.extend(dock.iter_all_tabs().map(|(_, tab)| *tab));
    }
    tabs
}

fn assert_only_offered_panes(screen: &Screen) {
    for tab in every_tab(screen) {
        assert!(allow::tab_allowed(&tab), "{tab:?} is in the Web's dock");
    }
}

fn commands(sent: &[Action]) -> Vec<&Command> {
    sent.iter()
        .filter_map(|action| match action {
            Action::Command { command, .. } => Some(command),
            _ => None,
        })
        .collect()
}

// Given: a Web window wide enough for the dock, with nothing saved
// Then: the dock is the desktop's without the Terminal, the Diff, the Browser and the problem
//       report, with the Inbox first below the projects, and the conversation keeps the height
#[test]
fn the_web_dock_starts_without_the_panes_the_web_does_not_offer() {
    let mut screen = web_screen(DESKTOP, WebShell::default());
    screen.settle();
    screen.capture("web-dock-1280");
    assert_only_offered_panes(&screen);
    let [projects, bottom_left, centre, right_top, right_bottom] = shell::web_leaves();
    assert_eq!(projects, [CoreTab::Projects]);
    assert_eq!(
        bottom_left,
        [
            CoreTab::Inbox,
            CoreTab::Notifications,
            CoreTab::Feature(FeatureId::Lanes),
            CoreTab::Feature(FeatureId::Memory),
        ]
    );
    assert_eq!(centre, [CoreTab::Conversation]);
    assert_eq!(
        right_top,
        [
            CoreTab::Feature(FeatureId::Execution),
            CoreTab::ShellJobs,
            CoreTab::WorkingNote,
        ]
    );
    assert_eq!(
        right_bottom,
        [
            CoreTab::Feature(FeatureId::Artifacts),
            CoreTab::Feature(FeatureId::PullRequests),
        ]
    );
    let harness = &screen.harness;
    harness.get_by_label("Inbox tab");
    for gone in ["Terminal tab", "Diff tab", "Browser tab", "Problems tab"] {
        assert!(harness.query_by_label(gone).is_none(), "{gone}");
    }
    // The desktop keeps its own dock.
    let native = screen_from(DESKTOP, local(), |_| ());
    assert!(
        native
            .harness
            .state()
            .dock
            .find_tab(&CoreTab::Inbox)
            .is_none()
    );
    assert!(
        native
            .harness
            .state()
            .dock
            .find_tab(&CoreTab::Terminal)
            .is_some()
    );
}

// Given: layouts a desktop or an older page saved, holding panes the Web does not offer in every
//        column, a folded column and a window
// When: the Web restores them
// Then: no such pane is in any dock, the panes it offers stay, and a layout that held only
//       panes it does not offer in a column loses the column
#[test]
fn a_saved_layout_cannot_open_a_pane_the_web_does_not_offer() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let tabs = |tabs: Vec<SavedTab>| SavedNode::Tabs {
        tabs,
        active: 0,
        collapsed: false,
    };
    let feature = |feature| SavedTab::Feature { feature };
    let layout = Layout {
        main: SavedNode::Split {
            direction: SplitDirection::Horizontal,
            fraction: 0.3,
            first: Box::new(tabs(vec![
                SavedTab::Projects,
                SavedTab::Terminal,
                SavedTab::Diff,
                SavedTab::Notifications,
                feature(FeatureId::Settings),
                feature(FeatureId::Mcp),
                feature(FeatureId::Lanes),
            ])),
            second: Box::new(SavedNode::Split {
                direction: SplitDirection::Vertical,
                fraction: 0.5,
                first: Box::new(tabs(vec![
                    SavedTab::Conversation,
                    SavedTab::Questions,
                    feature(FeatureId::Browser),
                    SavedTab::Discord,
                ])),
                second: Box::new(tabs(vec![
                    feature(FeatureId::Evaluation),
                    feature(FeatureId::Improvement),
                    feature(FeatureId::Maintenance),
                ])),
            }),
        },
        windows: vec![],
        collapsed: vec![],
    };
    store
        .save(&SavedState {
            layout: Some(layout),
            ..SavedState::default()
        })
        .unwrap();

    let (tx, actions) = tokio::sync::mpsc::channel(256);
    let shared = Arc::new(Mutex::new(populated()));
    let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
        .with_local_panes(local())
        .with_web_shell(WebShell::default())
        .with_state_store(store.clone());
    let mut web = build(DESKTOP, screen, shared, actions);
    web.settle();
    assert_only_offered_panes(&web);
    let tabs = every_tab(&web);
    for kept in [
        CoreTab::Projects,
        CoreTab::Conversation,
        CoreTab::Notifications,
        CoreTab::Feature(FeatureId::Lanes),
    ] {
        assert!(tabs.contains(&kept), "{kept:?} was dropped");
    }
    assert!(
        !tabs
            .iter()
            .any(|tab| matches!(tab, CoreTab::Feature(_)) && !allow::tab_allowed(tab)),
        "{tabs:?}"
    );

    // The same file on the desktop keeps what it holds: the Web's rule is the Web's alone.
    let (tx, actions) = tokio::sync::mpsc::channel(256);
    let shared = Arc::new(Mutex::new(populated()));
    let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
        .with_local_panes(local())
        .with_state_store(store);
    let mut native = build(DESKTOP, screen, shared, actions);
    native.settle();
    assert!(every_tab(&native).contains(&CoreTab::Terminal));
}

fn visible_labels(screen: &Screen, labels: &[&str]) -> Vec<String> {
    labels
        .iter()
        .filter(|label| screen.harness.query_all_by_label(label).count() > 0)
        .map(|label| (*label).to_owned())
        .collect()
}

// Given: the Web's dock with the ⚙ menu and the Panels menu opened in turn
// Then: Model Settings, Features, MCP servers, the Config file, the core's restart and update,
//       Maintenance, Evaluations, the settings assistant and the problem report are in neither,
//       and Appearance, Usage, the agent context and Reset layout are; the Panels menu lists the
//       Inbox and the offered areas, never the Diff or the Terminal
#[test]
fn the_menus_list_only_what_the_web_offers() {
    let mut screen = web_screen(DESKTOP, WebShell::default());
    screen.settle();
    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(3);
    let denied = [
        "Model Settings",
        "Features",
        "MCP servers",
        "Config file",
        "Restart · Stop · Update…",
        "Maintenance",
        "Evaluations",
        "Settings assistant…",
        "Report a problem…",
    ];
    assert_eq!(visible_labels(&screen, &denied), Vec::<String>::new());
    let offered = [
        "Appearance",
        "Usage",
        "Agent context",
        "Reset layout",
        "Panels",
    ];
    assert_eq!(visible_labels(&screen, &offered).len(), offered.len());
    screen.capture("web-menu");

    screen.harness.get_by_label("Panels").click();
    screen.harness.run_steps(3);
    let panels = visible_labels(
        &screen,
        &[
            "Projects",
            "Conversation",
            "Inbox",
            "Notifications",
            "Plan",
            "Shell jobs",
            "Working note",
            "Diff",
            "Terminal",
            "Problems",
            "Evaluations",
            "MCP servers",
            "Browser",
            "Maintenance",
        ],
    );
    assert!(panels.contains(&"Inbox".to_owned()), "{panels:?}");
    for gone in [
        "Diff",
        "Terminal",
        "Problems",
        "Evaluations",
        "MCP servers",
        "Browser",
    ] {
        assert!(
            !panels.contains(&gone.to_owned()),
            "{gone} is in the Panels menu"
        );
    }
}

// Given: the Web's dock
// When: the chord that opens the Terminal is pressed, and so is the one that searches threads
// Then: no pane the Web does not offer is opened, and the search opens
#[test]
fn chords_open_no_pane_the_web_does_not_offer() {
    let mut screen = web_screen(DESKTOP, WebShell::default());
    screen.settle();
    screen
        .harness
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num2);
    screen.harness.run_steps(3);
    assert!(
        !every_tab(&screen).contains(&CoreTab::Terminal),
        "the Terminal chord opened the Terminal"
    );
    assert_only_offered_panes(&screen);
    screen
        .harness
        .key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::K);
    screen.harness.run_steps(3);
    assert!(screen.harness.state().thread_search.is_open());
    assert_only_offered_panes(&screen);
}

// Given: windows around the size the dock needs
// Then: the dock needs 900 × 600 points, and a phone on its side stays in one column
#[test]
fn the_dock_is_drawn_from_900_by_600_and_one_column_below() {
    for (size, dock) in [
        (egui::vec2(900.0, 600.0), true),
        (egui::vec2(1280.0, 800.0), true),
        (egui::vec2(899.0, 800.0), false),
        (egui::vec2(900.0, 599.0), false),
        (egui::vec2(932.0, 430.0), false),
        (egui::vec2(390.0, 844.0), false),
    ] {
        let mut screen = web_screen(size, WebShell::default());
        screen.settle();
        if dock && size.x == 900.0 {
            screen.capture("web-dock-900");
        }
        let has_tab = screen.harness.query_by_label("Projects tab").is_some();
        assert_eq!(has_tab, dock, "{size:?}");
    }
}

// Given: a phone-sized window on the projects screen
// When: a project, then one of its threads is pressed, and ‹ is pressed twice
// Then: each screen is its own address (#/p/<project>, #/t/<thread>), the conversation is drawn
//       whole, and ‹ goes up one screen at a time
#[test]
fn one_column_walks_from_the_projects_to_a_conversation_and_back() {
    let mut screen = web_screen(PHONE, WebShell::default());
    screen.settle();
    screen.capture("web-phone-projects");
    assert!(screen.harness.query_all_by_label("evorch").count() >= 1);
    assert!(
        screen
            .harness
            .query_all_by_label_contains("Needs you · 1 question · 2 approvals")
            .count()
            >= 1
    );
    assert_eq!(screen.harness.state_mut().take_web_hash(), None);

    screen.harness.get_by_label_contains("evorch, ").click();
    screen.settle();
    assert_eq!(
        screen.harness.state_mut().take_web_hash().as_deref(),
        Some("#/p/proj-1")
    );
    screen.harness.run_steps(4);
    screen.capture("web-phone-threads");
    screen.harness.get_by_label_contains("New conversation");
    screen
        .harness
        .query_all_by_label_contains("Fix login redirect")
        .next()
        .expect("the thread row")
        .click();
    screen.settle();
    assert_eq!(
        screen.harness.state_mut().take_web_hash().as_deref(),
        Some("#/t/thr-1")
    );
    screen.harness.run_steps(4);
    screen.capture("web-phone-conversation");
    screen.harness.get_by_label("Message");
    assert_eq!(
        screen
            .harness
            .state()
            .selected
            .as_ref()
            .map(ThreadId::as_str),
        Some("thr-1")
    );

    screen.harness.get_by_label("Back").click();
    screen.settle();
    assert_eq!(
        screen.harness.state_mut().take_web_hash().as_deref(),
        Some("#/p/proj-1")
    );
    screen.harness.get_by_label("Back").click();
    screen.settle();
    assert_eq!(
        screen.harness.state_mut().take_web_hash().as_deref(),
        Some("#/")
    );
    screen.harness.run_steps(3);
    assert!(screen.harness.query_by_label("Back").is_none());
}

// Given: the page opened on the address of a thread's plan, with the core already connected
// When: the plan is drawn, then the browser's back button returns to the conversation's address
// Then: the thread is selected, the pane is the plan with the thread named in the top bar, and
//       the conversation comes back with its composer
#[test]
fn an_address_opens_the_pane_of_its_thread_and_back_returns_to_the_conversation() {
    let route = Route::parse("#/t/thr-1/plan");
    let mut screen = web_screen(PHONE, WebShell::default().with_route(route));
    screen.settle();
    screen.harness.run_steps(3);
    assert_eq!(
        screen
            .harness
            .state()
            .selected
            .as_ref()
            .map(ThreadId::as_str),
        Some("thr-1")
    );
    screen.harness.get_by_label("Plan · Fix login redirect");
    screen.capture("web-phone-plan");
    screen
        .harness
        .state_mut()
        .web_shell_mut()
        .unwrap()
        .apply_hash("#/t/thr-1");
    screen.settle();
    screen.harness.get_by_label("Message");
    assert_eq!(screen.harness.state_mut().take_web_hash(), None);
}

// Given: the address #/admin, at a phone and at a laptop size
// Then: the page says management is off, offers only the way back, and sends no command
#[test]
fn the_admin_address_says_management_is_off() {
    for size in [PHONE, DESKTOP] {
        let mut screen = web_screen(size, WebShell::default().with_route(Route::Admin));
        let sent = screen.settle();
        screen.harness.run_steps(2);
        screen
            .harness
            .get_by_label("Management is disabled on the Web");
        screen
            .harness
            .get_by_label_contains("Use the desktop app or the admin CLI.");
        assert!(commands(&sent).is_empty());
        screen.capture(&format!("web-admin-{}", size.x));
        screen.harness.get_by_label("Back to projects").click();
        screen.settle();
        screen.harness.run_steps(3);
        assert!(screen.harness.query_by_label("Back to projects").is_none());
    }
}

// Given: the Inbox with two tool approvals and a question waiting in different threads
// When: Reject is pressed once, and Approve once after the whole input was read
// Then: each sends its decision at that one press, as the desktop does, with no second step
#[test]
fn the_inbox_decides_an_approval_with_one_press() {
    let mut screen = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Inbox),
        |shared| {
            shared
                .cache
                .approval_inputs
                .insert("ap-1".into(), "cargo test -p auth".into());
        },
    );
    screen.settle();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Questions · 1");
    screen.harness.get_by_label("Approvals · 2");
    screen.capture("web-phone-inbox");

    let decide = |sent: &[Action]| -> Vec<ApprovalDecision> {
        commands(sent)
            .into_iter()
            .filter_map(|command| match command {
                Command::Approvals(ApprovalsCommand::DecideToolApproval(decision)) => {
                    Some(decision.decision)
                }
                _ => None,
            })
            .collect()
    };
    let mut buttons = screen.harness.get_all_by_label("Approve");
    buttons.next().expect("an Approve button").click();
    drop(buttons);
    let sent = screen.settle();
    assert_eq!(decide(&sent), [ApprovalDecision::Approve]);
    let mut rejects = screen.harness.get_all_by_label("Reject");
    rejects.next().expect("a Reject button").click();
    drop(rejects);
    let sent = screen.settle();
    assert_eq!(decide(&sent), [ApprovalDecision::Deny]);
}

// Given: the Web's dock with the footer
// Then: its Inbox button counts what waits, and opens the Inbox pane in front
#[test]
fn the_footer_inbox_button_opens_the_inbox_pane() {
    let mut screen = web_screen(DESKTOP, WebShell::default());
    screen.settle();
    screen.harness.run_steps(3);
    screen.harness.get_by_label_contains("Inbox 3").click();
    screen.settle();
    let dock = &screen.harness.state().dock;
    let path = dock.find_tab(&CoreTab::Inbox).expect("the Inbox pane");
    let leaf = dock.leaf(path.node_path()).unwrap();
    assert_eq!(leaf.tabs[leaf.active.0], CoreTab::Inbox);
    screen.harness.get_by_label("Questions · 1");
    screen.capture("web-dock-inbox");
}

// Given: the same conversation on the desktop and on the Web
// Then: the Web's composer has no attach button, no sandbox review shield and no reminders
#[test]
fn the_web_composer_leaves_out_attachments_the_shield_and_reminders() {
    let mut native = screen_from(DESKTOP, local(), |_| ());
    native.settle();
    native.harness.run_steps(3);
    let controls = ["Reminders"];
    let attach_on_desktop = native.harness.query_all_by_label_contains("Attach").count();
    let shield_on_desktop = native
        .harness
        .query_all_by_label_contains("Sandbox review")
        .count();
    assert!(
        attach_on_desktop + shield_on_desktop > 0,
        "the desktop lost its controls"
    );

    let mut screen = selected(DESKTOP, WebShell::default());
    screen.harness.run_steps(3);
    assert!(visible_labels(&screen, &controls).is_empty());
    assert_eq!(
        screen.harness.query_all_by_label_contains("Attach").count(),
        0
    );
    assert_eq!(
        screen
            .harness
            .query_all_by_label_contains("Sandbox review")
            .count(),
        0
    );
}

// Given: the edit sheet opened for a field of a one-column screen
// When: Cancel is pressed, then it is opened again and Done is pressed
// Then: Cancel returns the field as it was, and Done returns the text to write back
#[test]
fn the_edit_sheet_returns_the_text_only_on_done() {
    let mut screen = web_screen(PHONE, WebShell::default());
    screen.settle();
    fn web(screen: &mut Screen) -> &mut WebShell {
        screen.harness.state_mut().web_shell_mut().unwrap()
    }
    web(&mut screen).request_edit("answer", "Answer · Fix login flow", "Use SQLite");
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Answer · Fix login flow");
    screen.capture("web-phone-sheet");
    screen.harness.get_by_label("Cancel").click();
    screen.harness.run_steps(3);
    assert_eq!(
        web(&mut screen).take_edit(),
        Some(("answer".to_owned(), Outcome::Cancelled))
    );
    assert!(screen.harness.query_by_label("Cancel").is_none());

    web(&mut screen).request_edit("answer", "Answer · Fix login flow", "Use SQLite");
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Done").click();
    screen.harness.run_steps(3);
    assert_eq!(
        web(&mut screen).take_edit(),
        Some(("answer".to_owned(), Outcome::Done("Use SQLite".to_owned())))
    );
}

// Given: a Web window and its layout saved to a store
// Then: the saved file holds the Inbox pane of the dock and the selection, and a new Web window
//       restores both
#[test]
fn the_web_layout_and_selection_are_saved_and_restored() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let (tx, actions) = tokio::sync::mpsc::channel(256);
    let shared = Arc::new(Mutex::new(populated()));
    let screen = CoreClientScreen::new(
        shared.clone(),
        tx,
        Some(ProjectId::new("proj-1").unwrap()),
        Some(ThreadId::new("thr-3").unwrap()),
    )
    .with_local_panes(local())
    .with_web_shell(WebShell::default())
    .with_state_store(store.clone());
    let mut first = build(DESKTOP, screen, shared, actions);
    first.settle();
    first.harness.state().save_state();
    let saved = store.load().expect("the layout was saved");
    let layout = saved.layout.expect("a layout");
    let json = serde_json::to_string(&layout).unwrap();
    assert!(json.contains("\"inbox\""), "{json}");
    assert!(
        !json.contains("terminal") && !json.contains("diff"),
        "{json}"
    );
    assert_eq!(
        saved
            .selection
            .map(|selection| selection.project.to_string()),
        Some("proj-1".to_owned())
    );

    let (tx, actions) = tokio::sync::mpsc::channel(256);
    let shared = Arc::new(Mutex::new(populated()));
    let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
        .with_local_panes(local())
        .with_web_shell(WebShell::default())
        .with_state_store(store);
    let mut second = build(DESKTOP, screen, shared, actions);
    second.settle();
    assert!(every_tab(&second).contains(&CoreTab::Inbox));
    assert_eq!(
        second
            .harness
            .state()
            .project
            .as_ref()
            .map(ProjectId::as_str),
        Some("proj-1")
    );
}

mod touch {
    use super::*;

    /// A phone with 60 short messages in thr-1, followed to the newest.
    fn long_conversation(web: WebShell) -> Screen {
        let mut screen = web_screen_from(PHONE, web, |shared| {
            shared.cache.questions.clear();
            shared.cache.approvals.clear();
            let history = (0..60)
                .map(|index| message(index, "user", &format!("Question {index}")))
                .collect();
            shared.cache.history.insert("thr-1".into(), history);
        });
        screen.settle();
        {
            let state = screen.harness.state_mut();
            state.project = Some(ProjectId::new("proj-1").unwrap());
            state.selected = Some(ThreadId::new("thr-1").unwrap());
            state
                .web_shell_mut()
                .unwrap()
                .go(Route::Conversation(ThreadId::new("thr-1").unwrap()));
        }
        screen.settle();
        screen.harness.run_steps(4);
        screen
    }

    /// A finger dragging from `from` to `to`: the touch events and the pointer events a browser
    /// sends together.
    fn drag(screen: &mut Screen, from: egui::Pos2, to: egui::Pos2) {
        let harness = &screen.harness;
        let touch = |phase, pos| {
            harness.event(egui::Event::Touch {
                device_id: egui::TouchDeviceId(1),
                id: egui::TouchId(1),
                phase,
                pos,
                force: None,
            });
        };
        harness.event(egui::Event::PointerMoved(from));
        touch(egui::TouchPhase::Start, from);
        harness.drag_at(from);
        for step in 1..=10 {
            let pos = from + (to - from) * (step as f32 / 10.0);
            harness.event(egui::Event::PointerMoved(pos));
            touch(egui::TouchPhase::Move, pos);
        }
        touch(egui::TouchPhase::End, to);
        harness.drop_at(to);
        screen.harness.run_steps(4);
    }

    fn top_of(screen: &Screen, label: &str) -> f32 {
        screen.harness.get_by_label(label).rect().min.y
    }

    // Given: a phone showing the end of a long conversation, a finger as the pointer
    // When: the finger drags down over the messages
    // Then: the conversation scrolls to the older messages instead of selecting text
    #[test]
    fn a_finger_dragging_over_the_messages_scrolls_them() {
        let mut screen = long_conversation(WebShell::default().with_coarse_pointer(true));
        let newest = top_of(&screen, "You: Question 59");
        drag(
            &mut screen,
            egui::pos2(200.0, 300.0),
            egui::pos2(200.0, 600.0),
        );
        let moved = top_of(&screen, "You: Question 59") - newest;
        assert!(moved > 150.0, "the messages moved by {moved} points");
    }

    // Given: a phone whose finger touched the screen once
    // Then: dragging labels does not select text (the setting a drag needs to scroll), a Copy
    //       button stands on each message, and pressing it puts the whole message on the clipboard
    #[test]
    fn a_touch_screen_has_no_text_selection_and_copies_a_message_by_a_button() {
        let mut screen = long_conversation(WebShell::default());
        assert_eq!(
            screen.harness.query_all_by_label_contains("Copy").count(),
            0
        );
        let harness = &screen.harness;
        harness.event(egui::Event::Touch {
            device_id: egui::TouchDeviceId(1),
            id: egui::TouchId(1),
            phase: egui::TouchPhase::Start,
            pos: egui::pos2(100.0, 400.0),
            force: None,
        });
        screen.harness.run_steps(3);
        assert!(
            !screen
                .harness
                .ctx
                .global_style()
                .interaction
                .selectable_labels
        );
        let copies: Vec<_> = screen.harness.get_all_by_label_contains("Copy").collect();
        assert!(!copies.is_empty(), "no Copy button");
        copies.last().unwrap().click();
        screen.harness.step();
        assert!(
            screen
                .harness
                .output()
                .platform_output
                .commands
                .iter()
                .any(|command| matches!(command, egui::OutputCommand::CopyText(text) if text == "Question 59")),
            "the message did not reach the clipboard"
        );
    }

    // Given: a phone on the oldest message of a long conversation, with an older page to read
    // When: the older page is put in front, and the bodies of its messages arrive in a later frame
    // Then: the first visible message stays within a point of where it was after each
    #[test]
    fn the_view_stays_in_place_when_an_older_page_and_its_bodies_arrive() {
        use workbench_protocol::views::{BodyRef, MessageContent};
        use workbench_protocol::{ids::BodyId, wire::ByteOffset};
        let mut screen = web_screen_from(PHONE, WebShell::default(), |shared| {
            shared.cache.questions.clear();
            shared.cache.approvals.clear();
            let history = (0..60)
                .map(|index| message(index, "user", &format!("Question {index}")))
                .collect();
            shared.cache.history.insert("thr-1".into(), history);
            let cursor = Some(PageCursor::new("c1").unwrap());
            shared.cache.older.insert("thr-1".into(), cursor);
        });
        screen.settle();
        {
            let state = screen.harness.state_mut();
            state.project = Some(ProjectId::new("proj-1").unwrap());
            state.selected = Some(ThreadId::new("thr-1").unwrap());
            state
                .web_shell_mut()
                .unwrap()
                .go(Route::Conversation(ThreadId::new("thr-1").unwrap()));
        }
        screen.settle();
        screen.harness.run_steps(4);
        screen
            .harness
            .get_by_label("You: Question 0")
            .scroll_to_me();
        screen.settle();
        screen.harness.run_steps(4);
        let before = top_of(&screen, "You: Question 0");

        let mut page = {
            let items: Vec<CommittedMessage> = (0..20u64)
                .map(|index| {
                    view(json!({
                        "thread": "thr-1", "run": "run-0", "index": index.to_string(), "role": "user",
                        "content": {"type": "inline", "payload": {"text": format!("Question run-0/{index}")}},
                    }))
                })
                .collect();
            Page {
                items,
                next_cursor: Some(PageCursor::new("c2").unwrap()),
                snapshot_revision: Revision(1),
            }
        };
        for (index, message) in page.items.iter_mut().enumerate() {
            message.content = MessageContent::Body(BodyRef {
                body_id: BodyId::new(format!("body-{index}")).unwrap(),
                total_bytes: ByteOffset(2048),
            });
        }
        screen
            .shared
            .lock()
            .unwrap()
            .cache
            .history_page("thr-1", page, true);
        screen.harness.run_steps(4);
        let after_page = top_of(&screen, "You: Question 0");
        assert!(
            (after_page - before).abs() < 1.0,
            "the message moved from {before} to {after_page} with the page"
        );
        {
            let mut shared = screen.shared.lock().unwrap();
            for index in 0..20 {
                let text = (0..12)
                    .map(|line| format!("line {line} of body {index}"))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                shared.cache.bodies.insert(format!("body-{index}"), text);
            }
        }
        screen.harness.run_steps(4);
        let after_bodies = top_of(&screen, "You: Question 0");
        assert!(
            (after_bodies - before).abs() < 1.0,
            "the message moved from {before} to {after_bodies} with the bodies"
        );
    }
}

// Given: a question waiting in the Inbox of a one-column screen, answered by free text
// When: its answer field is tapped, a text typed in the sheet, and Done pressed; then once more
//       with Cancel
// Then: the field stands on the page as a button (egui's text edit takes no focus in a browser
//       tab), the sheet opens over it, Done writes the text back, and Cancel leaves it
#[test]
fn a_free_text_answer_is_written_through_the_edit_sheet() {
    let mut screen = web_screen(PHONE, WebShell::default().with_route(Route::Inbox));
    screen.settle();
    screen.harness.run_steps(3);
    let hint = "Type an answer (free text or pick an option)";
    assert_eq!(
        screen
            .harness
            .query_all_by_role(egui::accesskit::Role::MultilineTextInput)
            .count(),
        0,
        "the card still holds a text edit"
    );
    screen.harness.get_by_label(hint).click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Answer");
    screen
        .harness
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .type_text("Use the home page");
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Done").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Use the home page").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Cancel").click();
    screen.harness.run_steps(4);
    assert_eq!(
        screen
            .harness
            .query_all_by_label("Use the home page")
            .count(),
        1
    );
}
