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
    ClientStateStore, Layout, SavedCollapsed, SavedNode, SavedState, SavedTab, SplitDirection,
};
use crate::core_client::web_shell::{Route, WebShell, allow, sheet::Outcome};

const PHONE: egui::Vec2 = egui::vec2(390.0, 844.0);
const DESKTOP: egui::Vec2 = egui::vec2(1280.0, 800.0);

fn local() -> super::super::local::LocalPanes {
    super::super::local::LocalPanes::new(Arc::new(crate::diff::FixtureDiffSource::empty()), None)
}

pub(super) fn web_screen(size: egui::Vec2, web: WebShell) -> Screen {
    web_screen_from(size, web, |_| ())
}

#[test]
fn opening_the_lead_from_a_lane_is_navigation_not_continuation() {
    let mut screen = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Conversation(ThreadId::new("thr-4").unwrap())),
        |shared| {
            let lane = shared.cache.threads.get_mut("thr-4").unwrap();
            lane.lane = true;
            lane.lead_thread = Some(ThreadId::new("thr-1").unwrap());
        },
    );
    screen.settle();
    assert!(
        screen
            .harness
            .query_by_label("Open lead conversation")
            .is_none()
    );
    screen.harness.get_by_label("Show lane details").click();
    screen.harness.run();
    screen
        .harness
        .get_by_label("Open lead conversation")
        .click();
    let actions = screen.settle();
    assert_eq!(
        screen
            .harness
            .state()
            .selected
            .as_ref()
            .map(ThreadId::as_str),
        Some("thr-1")
    );
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Command { .. })),
        "opening the lead must not send a command"
    );
}

pub(super) fn web_screen_from(
    size: egui::Vec2,
    web: WebShell,
    patch: impl FnOnce(&mut Shared),
) -> Screen {
    web_screen_with_queue(size, web, 256, patch)
}

fn web_screen_with_queue(
    size: egui::Vec2,
    web: WebShell,
    capacity: usize,
    patch: impl FnOnce(&mut Shared),
) -> Screen {
    let (tx, actions) = tokio::sync::mpsc::channel(capacity);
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
//       report, with Decisions first on the right, and the conversation keeps the height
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
            CoreTab::Notifications,
            CoreTab::Feature(FeatureId::Lanes),
            CoreTab::Feature(FeatureId::Memory),
        ]
    );
    assert_eq!(centre, [CoreTab::Conversation]);
    assert_eq!(
        right_top,
        [
            CoreTab::Decisions,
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
    harness.get_by_label("Decisions tab");
    for gone in ["Terminal tab", "Diff tab", "View tab", "Problems tab"] {
        assert!(harness.query_by_label(gone).is_none(), "{gone}");
    }
    // The desktop keeps its own dock.
    let native = screen_from(DESKTOP, local(), |_| ());
    assert!(
        native
            .harness
            .state()
            .dock
            .find_tab(&CoreTab::Decisions)
            .is_some()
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
                    SavedTab::Decisions,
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

// Given: a saved layout without Decisions whose right column is folded
// When: the Web opens it on the Inbox's old address and on Decisions' own, then resets the layout
// Then: there is one Decisions tab each time, and it is in front and drawn
#[test]
fn a_folded_layout_opens_decisions_once_from_both_addresses() {
    use crate::core_client::side_panes::Side;
    for hash in ["#/inbox", "#/decisions"] {
        let dir = tempfile::tempdir().unwrap();
        let store = ClientStateStore::in_config_dir(dir.path());
        let leaf = |tabs: Vec<SavedTab>| SavedNode::Tabs {
            tabs,
            active: 0,
            collapsed: false,
        };
        store
            .save(&SavedState {
                layout: Some(Layout {
                    main: leaf(vec![SavedTab::Conversation]),
                    windows: vec![],
                    collapsed: vec![SavedCollapsed {
                        side: Side::Right,
                        fraction: 0.3,
                        root: leaf(vec![SavedTab::Feature {
                            feature: FeatureId::Execution,
                        }]),
                    }],
                }),
                ..SavedState::default()
            })
            .unwrap();
        let (tx, actions) = tokio::sync::mpsc::channel(256);
        let shared = Arc::new(Mutex::new(populated()));
        let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
            .with_local_panes(local())
            .with_web_shell(WebShell::default())
            .with_state_store(store);
        let mut web = build(DESKTOP, screen, shared, actions);
        web.settle();
        web.harness
            .state_mut()
            .web_shell_mut()
            .unwrap()
            .apply_hash(hash);
        web.settle();
        web.harness.run_steps(4);
        let decisions = |screen: &Screen| {
            every_tab(screen)
                .iter()
                .filter(|tab| **tab == CoreTab::Decisions)
                .count()
        };
        assert_eq!(decisions(&web), 1, "{hash}");
        web.harness.get_by_label("Needs your decision");

        web.harness.get_by_label("⚙").click();
        web.harness.run_steps(3);
        web.harness.get_by_label("Reset layout").click();
        web.settle();
        web.harness.run_steps(4);
        assert_eq!(decisions(&web), 1, "{hash} after a reset");
        web.harness.get_by_label("Needs your decision");
    }
}

/// Unfolds the other conversations in Decisions and opens the row titled `title` there.
pub(super) fn open_other_decision(screen: &mut Screen, title: &str) {
    screen
        .harness
        .get_by_label_contains("Other conversations · ")
        .click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label(title).click();
    screen.harness.run_steps(3);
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
//       Decisions pane and the offered areas, never the Diff or the Terminal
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
        "Update…",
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
            "Decisions",
            "Notifications",
            "Plan",
            "Shell jobs",
            "Working note",
            "Diff",
            "Terminal",
            "Problems",
            "Evaluations",
            "MCP servers",
            "View",
            "Maintenance",
        ],
    );
    assert!(panels.contains(&"Decisions".to_owned()), "{panels:?}");
    for gone in [
        "Diff",
        "Terminal",
        "Problems",
        "Evaluations",
        "MCP servers",
        "View",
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

#[test]
fn the_web_offers_reload_on_a_changed_core_even_after_it_connects() {
    for size in [PHONE, DESKTOP] {
        let mut screen = web_screen_from(size, WebShell::default(), |shared| {
            shared.connected = true;
            shared.reload_notice = Some(crate::core_client::ReloadNotice::CoreChanged);
        });
        screen.settle();
        screen.harness.get_by_label("The core changed.");
        screen.harness.get_by_label("Reload");

        {
            let mut shared = screen.shared.lock().unwrap();
            shared.connected = false;
            shared.reload_notice =
                Some(crate::core_client::ReloadNotice::Incompatible { core: 1, page: 2 });
        }
        screen.settle();
        screen
            .harness
            .get_by_label("This page does not match the core.");
        screen.harness.get_by_label("Reload");
        assert!(screen.harness.query_by_label("Reconnect").is_none());
    }
}

// Given: Decisions with two tool approvals and a question waiting in different threads
// When: their rows are opened, then Reject is pressed once, and Approve once after the whole input
//       was read
// Then: each sends its decision at that one press, as the desktop does, with no second step
#[test]
fn decisions_decides_an_approval_with_one_press() {
    let mut screen = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Decisions),
        |shared| {
            shared
                .cache
                .approval_inputs
                .insert("ap-1".into(), "cargo test -p auth".into());
        },
    );
    screen.settle();
    screen.harness.run_steps(3);
    screen
        .harness
        .get_by_label("Other conversations · 3")
        .click();
    screen.harness.run_steps(3);
    // From the lower row, so that opening it does not move the other.
    for index in [1, 0] {
        screen
            .harness
            .get_all_by_role_and_label(egui::accesskit::Role::Button, "shell")
            .nth(index)
            .expect("an approval row")
            .click();
        screen.harness.run_steps(3);
    }
    screen.capture("web-phone-decisions");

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
// Then: its Decisions button counts what waits, and opens the Decisions pane in front
#[test]
fn the_footer_decisions_button_opens_the_decisions_pane() {
    let mut screen = web_screen(DESKTOP, WebShell::default());
    screen.settle();
    screen.harness.run_steps(3);
    screen.harness.get_by_label_contains("Decisions 3").click();
    screen.settle();
    let dock = &screen.harness.state().dock;
    let path = dock
        .find_tab(&CoreTab::Decisions)
        .expect("the Decisions pane");
    let leaf = dock.leaf(path.node_path()).unwrap();
    assert_eq!(leaf.tabs[leaf.active.0], CoreTab::Decisions);
    screen.harness.get_by_label("Other conversations · 3");
    screen.capture("web-dock-decisions");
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
// Then: the saved file holds the Decisions pane of the dock and the selection, and a new Web window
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
    assert!(json.contains("\"decisions\""), "{json}");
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
    assert!(every_tab(&second).contains(&CoreTab::Decisions));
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
    pub(super) fn long_conversation(web: WebShell) -> Screen {
        long_conversation_with(web, |_| ())
    }

    /// [`long_conversation`], with `patch` applied to what the core holds first.
    pub(super) fn long_conversation_with(web: WebShell, patch: impl FnOnce(&mut Shared)) -> Screen {
        let mut screen = web_screen_from(PHONE, web, |shared| {
            shared.cache.questions.clear();
            shared.cache.approvals.clear();
            let history = (0..60)
                .map(|index| message(index, "user", &format!("Question {index}")))
                .collect();
            shared.cache.history.insert("thr-1".into(), history);
            patch(shared);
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
    pub(super) fn drag(screen: &mut Screen, from: egui::Pos2, to: egui::Pos2) {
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

    pub(super) fn top_of(screen: &Screen, label: &str) -> f32 {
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

    #[test]
    fn compact_new_messages_keep_the_reading_position_until_pressed() {
        let mut screen = long_conversation(WebShell::default().with_coarse_pointer(true));
        let append = |screen: &Screen, index| {
            screen
                .shared
                .lock()
                .unwrap()
                .cache
                .history
                .get_mut("thr-1")
                .unwrap()
                .push(message(index, "user", &format!("Question {index}")));
        };
        let end = top_of(&screen, "You: Question 59");
        drag(
            &mut screen,
            egui::pos2(200.0, 280.0),
            egui::pos2(200.0, 660.0),
        );
        let (reading, before) = (0..59)
            .find_map(|index| {
                let label = format!("You: Question {index}");
                let top = screen.harness.query_by_label(&label)?.rect().min.y;
                (240.0..600.0).contains(&top).then_some((label, top))
            })
            .expect("reading an older row");
        assert!(
            screen
                .harness
                .query_by_label_contains("New messages")
                .is_none()
        );
        append(&screen, 60);
        screen.settle();
        assert!((top_of(&screen, &reading) - before).abs() <= 1.0);
        screen.harness.get_by_label_contains("New messages").click();
        screen.harness.run();
        let latest = top_of(&screen, "You: Question 60");
        let still_offered = screen
            .harness
            .query_by_label_contains("New messages")
            .is_some();
        assert!(
            !still_offered && (latest - end).abs() <= 1.0,
            "{latest} vs {end}; notice still offered: {still_offered}"
        );

        append(&screen, 61);
        screen.settle();
        assert!((top_of(&screen, "You: Question 61") - end).abs() <= 1.0);
        assert!(
            screen
                .harness
                .query_by_label_contains("New messages")
                .is_none()
        );
    }

    #[test]
    fn a_wide_code_block_scrolls_with_its_bar_without_claiming_a_vertical_swipe() {
        let mut screen =
            long_conversation_with(WebShell::default().with_coarse_pointer(true), |shared| {
                let history = shared.cache.history.get_mut("thr-1").unwrap();
                history.push(message(
                    60,
                    "assistant",
                    &format!("```\n{}\n```\n\nEnd of code", "wide_code ".repeat(40)),
                ));
            });
        let code_pos = |screen: &Screen| {
            screen
                .harness
                .output()
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.text().starts_with("wide_code") => {
                        Some(text.pos)
                    }
                    _ => None,
                })
                .expect("visible code block")
        };
        let horizontal = screen
            .harness
            .get_all_by_role(egui::accesskit::Role::ScrollBar)
            .map(|node| node.rect())
            .find(|rect| rect.width() > rect.height())
            .expect("horizontal scrollbar for the wide block");
        let code = code_pos(&screen);
        let after = top_of(&screen, "End of code");
        let on_bar = egui::pos2(horizontal.left() + 12.0, horizontal.center().y);
        drag(&mut screen, on_bar, on_bar + egui::vec2(80.0, 0.0));
        assert!(code_pos(&screen).x < code.x - 50.0);
        assert_eq!(top_of(&screen, "End of code"), after);

        let on_code = egui::pos2(horizontal.center().x, code.y + 5.0);
        drag(&mut screen, on_code, on_code + egui::vec2(0.0, 45.0));
        assert!(top_of(&screen, "End of code") > after + 15.0);
    }

    #[test]
    fn a_wide_code_block_below_the_view_does_not_steal_a_swipe_near_the_bottom() {
        let mut screen =
            long_conversation_with(WebShell::default().with_coarse_pointer(true), |shared| {
                let history = shared.cache.history.get_mut("thr-1").unwrap();
                for index in [52, 59] {
                    history[index] = message(
                        index as u64,
                        "assistant",
                        &format!("Block {index}\n\n```\n{}\n```", "wide_code ".repeat(40)),
                    );
                }
            });
        let viewport = screen
            .harness
            .get_all_by_role(egui::accesskit::Role::ScrollBar)
            .map(|node| node.rect())
            .find(|rect| rect.height() > rect.width())
            .expect("vertical transcript scrollbar");
        let x = viewport.center().x - 180.0;
        drag(
            &mut screen,
            egui::pos2(x, viewport.center().y - 150.0),
            egui::pos2(x, viewport.center().y + 250.0),
        );
        let before = top_of(&screen, "Block 52");
        let later = top_of(&screen, "Block 59");
        assert!(
            viewport.y_range().contains(before) && later > viewport.bottom() + 100.0,
            "first block at {before}, second at {later}, scroll bar {viewport:?}"
        );
        let bottom = egui::pos2(viewport.left() - 300.0, viewport.bottom() - 20.0);
        drag(&mut screen, bottom, bottom - egui::vec2(0.0, 110.0));
        let moved = before - top_of(&screen, "Block 52");
        assert!(moved > 65.0, "the messages moved by {moved} points");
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

// Given: a question waiting in Decisions on a one-column screen, answered by free text
// When: its answer field is tapped, a text typed in the sheet, and Done pressed; then once more
//       with Cancel
// Then: the field stands on the page as a button (egui's text edit takes no focus in a browser
//       tab), the sheet opens over it, Done writes the text back, and Cancel leaves it
#[test]
fn a_free_text_answer_is_written_through_the_edit_sheet() {
    let mut screen = web_screen(PHONE, WebShell::default().with_route(Route::Decisions));
    screen.settle();
    screen.harness.run_steps(3);
    open_other_decision(&mut screen, "Login redirect");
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

// Given: a group of two questions from a lane, with long headings and the lead's note, on a
//        touch screen about 260 points wide
// When: the person opens it above the composer
// Then: nothing of the card sticks out of the screen: the line of where it comes from wraps,
//       the details button takes its short name, the heading tabs are cut short and the row
//       of Send wraps
#[test]
fn the_question_card_fits_a_narrow_touch_screen() {
    let width = 260.0;
    let heading = "A heading far longer than the card is wide on a phone";
    let mut screen = touch::long_conversation_with(WebShell::default(), |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
        for slot in 0..2 {
            let question: QuestionView = view(serde_json::json!({
                "id": format!("q-narrow-{slot}"),
                "requester": {"run": "run-1", "thread": "thr-1", "root_run": "run-1"},
                "target": {"type": "user"},
                "management_revision": "1", "routing_revision": "7", "blocking": true,
                "group": {"id": "qgroup-narrow", "title": "Choose the card's body color", "index": slot, "size": 2},
                "heading": heading,
                "body": "Which color should the question body use?",
                "options": ["The primary text color"],
                "revision": "7",
                "sequence": (slot + 1).to_string(),
                "raised_by": {"actor": "agent", "agent_run_id": "run-1", "surface": "none"},
                "lead_note": "The person finds the card hard to read.",
                "routed_by_lead": true,
            }));
            shared
                .cache
                .questions
                .insert(question.id.to_string(), question);
        }
    });
    screen.harness.set_size(egui::vec2(width, 760.0));
    screen.harness.run_steps(6);
    screen.harness.get_by_label("Open questions").click();
    screen.harness.run_steps(6);
    screen.capture("question-card-web-narrow");
    // Without the keyboard, the card has its share of the conversation, as on the desktop.
    let card_top = screen.harness.get_by_label("Question for you").rect().min.y;
    let composer = screen.harness.get_by_label("Message").rect();
    assert!(
        composer.min.y - card_top >= 0.3 * (760.0 - crate::theme::tokens::TOPBAR),
        "the card has less than its share: from {card_top} to {composer:?}"
    );
    screen.harness.get_by_label("Send answers").scroll_to_me();
    screen.harness.run_steps(4);
    screen.capture("question-card-web-narrow-scrolled");

    assert!(screen.harness.query_by_label("Question details").is_none());
    let mut checked = vec![screen.harness.get_by_label("Details").rect()];
    checked.extend(
        screen
            .harness
            .query_all_by_label_contains(heading)
            .map(|node| node.rect()),
    );
    checked.push(screen.harness.get_by_label_contains("Lane: ").rect());
    checked.push(screen.harness.get_by_label_contains("answers ready").rect());
    for rect in checked {
        assert!(
            rect.min.x >= -1.0 && rect.max.x <= width + 1.0,
            "{rect:?} sticks out of a screen {width} wide"
        );
    }

    screen.harness.set_size(egui::vec2(1280.0, 800.0));
    screen.harness.run_steps(6);
    screen.capture("question-card-web-wide");
    screen.harness.get_by_label("Question details");
}

// Given: the lane's composer on a phone
// Then: its controls are circles 40 across that take presses 44 across, and two neighbours'
//       areas meet in the middle of the 4 between their circles
#[test]
fn the_lane_composer_controls_are_40_circles_with_44_hit_areas() {
    let mut screen = touch::long_conversation_with(WebShell::default(), |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
    });
    screen.harness.set_size(egui::vec2(390.0, 844.0));
    screen.harness.run_steps(6);
    let rect = |label: &str| screen.harness.get_by_label(label).rect();
    let (settings, expand) = (rect("Message settings"), rect("Edit message full screen"));
    for hit in [settings, expand] {
        assert_eq!(hit.size(), egui::vec2(44.0, 44.0), "{hit:?}");
    }
    assert!(
        (expand.min.x - settings.max.x).abs() < 0.01,
        "the areas meet without overlapping: {settings:?} {expand:?}"
    );
    screen.capture("lane-composer");
}

#[test]
fn compact_lane_disclosures_keep_their_state_through_resize() {
    let mut screen = touch::long_conversation_with(WebShell::default(), |shared| {
        let thread = shared.cache.threads.get_mut("thr-1").unwrap();
        thread.lane = true;
        thread.lane_delivery_scan_stalled = true;
        let mut question = populated().cache.questions.into_values().next().unwrap();
        question.blocking = true;
        shared
            .cache
            .questions
            .insert(question.id.to_string(), question);
    });
    screen.harness.set_size(egui::vec2(390.0, 844.0));
    screen.harness.run_steps(6);

    for label in [
        "Show lane details",
        "Open questions",
        "Show status details",
        "Message settings",
        "Edit message full screen",
    ] {
        let rect = screen.harness.get_by_label(label).rect();
        assert!(
            rect.width() >= 44.0 && rect.height() >= 44.0,
            "{label}: {rect:?}"
        );
    }
    for warning in ["Stalled", "Blocking"] {
        let (bounds, clip) = painted_text_bounds(&screen, warning).unwrap();
        assert!(clip.contains_rect(bounds), "hidden warning: {warning}");
    }
    assert!(screen.harness.query_by_label("Question for you").is_none());

    for label in ["Show lane details", "Open questions", "Show status details"] {
        screen.harness.get_by_label(label).click();
        screen.harness.run_steps(4);
    }
    for height in [420.0, 844.0] {
        screen.harness.set_size(egui::vec2(390.0, height));
        screen.harness.run_steps(6);
        for label in ["Hide lane details", "Hide questions", "Hide status details"] {
            screen.harness.get_by_label(label);
        }
    }
    screen.harness.get_by_label("Hide questions").click();
    screen.harness.run_steps(4);
    assert!(screen.harness.query_by_label("Question for you").is_none());
}

#[test]
fn compact_lane_keeps_send_warnings_outside_the_disclosures() {
    use workbench_protocol::namespaces::settings::SandboxEscalationMode;

    let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    let mut screen = web_screen_from(egui::vec2(390.0, 844.0), web, |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
        shared.cache.approvals.clear();
        let draft = shared.drafts.entry("thr-1".into()).or_default();
        draft.text = "/run summarize the changes".into();
        draft.reattach = crate::core_client::conversation::Reattach::from_counts(1, 2);
    });
    screen.settle_with(&|_, reply| {
        if let WorkspaceReply::NewThreadDefaults(defaults) = reply {
            defaults.sandbox_review = Some(composer::review_value(SandboxEscalationMode::Yolo));
        }
    });
    screen.harness.set_size(egui::vec2(390.0, 420.0));
    screen.harness.run_steps(6);

    for step in [None, Some("Show lane details"), Some("Open questions")] {
        if let Some(label) = step {
            screen.harness.get_by_label(label).click();
            screen.harness.run_steps(6);
        }
        let input = dom.field("composer").expect("composer");
        let send = dom.button("composer-send").expect("Send");
        assert_eq!(input.shown, input.rect);
        assert_eq!(send.shown, send.rect);
        assert!(painted_text_bounds(&screen, "Starts in Yolo.").is_none());
        for notice in ["Re-attach 1 image", "Re-attach 1 file"] {
            let (rect, clip) = painted_text_bounds(&screen, notice).unwrap();
            assert!(
                clip.contains_rect(rect) && rect.bottom() <= input.rect.top(),
                "{notice}: {rect:?}, clip={clip:?}, input={:?}",
                input.rect
            );
        }
    }
}

#[test]
fn compact_lane_settings_keeps_the_model_options_open() {
    use crate::panes::model_picker::{APPLY_LABEL, OPTIONS_HEADING, SEARCH_LABEL};

    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    let mut screen = web_screen_from(egui::vec2(390.0, 844.0), web, |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
    });
    composer::offer_models("fixture/default");
    MODEL_FIXTURE.with_borrow_mut(|(_, profiles)| {
        profiles[0]
            .effort_levels
            .insert("m1".into(), ["low", "high"].map(str::to_owned).into());
    });
    screen.settle();
    screen.harness.get_by_label("Message settings").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label("fixture/default").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(SEARCH_LABEL);

    screen.harness.get_by_label("p / m1").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label(OPTIONS_HEADING);
    screen.harness.get_by_label(APPLY_LABEL).click();
    screen.harness.run_steps(4);
    assert_eq!(composer::model_choices_sent(&mut screen).len(), 1);
}

// Given: a question from a lane with a long name, on a touch screen 260 points wide
// When: the screen is tall, and then short
// Then: on the tall one the line of where it comes from wraps; on the short one it is cut to
//       one row so that the question keeps its room, and Send is reached inside the card
#[test]
fn a_short_card_cuts_the_line_of_where_its_question_comes_from() {
    let width = 260.0;
    let mut screen = touch::long_conversation_with(WebShell::default(), |shared| {
        let thread = shared.cache.threads.get_mut("thr-1").unwrap();
        thread.lane = true;
        thread.title = "A lane with a long name that takes several rows on a phone".into();
        let mut sample = populated().cache.questions.into_values().next().unwrap();
        sample.body = "Which branch should I use?".into();
        shared.cache.questions.insert(sample.id.to_string(), sample);
    });
    let origin = |screen: &Screen| screen.harness.get_by_label_contains("Lane: A lane").rect();
    screen.harness.set_size(egui::vec2(width, 760.0));
    screen.harness.run_steps(6);
    screen.harness.get_by_label("Open questions").click();
    screen.harness.run_steps(6);
    let row = screen.harness.get_by_label("Details").rect().height();
    assert!(origin(&screen).height() > row, "{:?}", origin(&screen));

    screen.harness.set_size(egui::vec2(width, 540.0));
    screen.harness.run_steps(6);
    screen.capture("question-card-web-short");
    assert!(origin(&screen).height() <= row, "{:?}", origin(&screen));

    let whole = |screen: &Screen| {
        screen
            .harness
            .output()
            .shapes
            .iter()
            .any(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => {
                    let rect = text.visual_bounding_rect();
                    text.galley.text().contains("takes several rows on a phone")
                        && !text.galley.elided
                        && clipped.clip_rect.contains_rect(rect)
                        && rect.min.x >= 0.0
                        && rect.max.x <= width
                }
                _ => false,
            })
    };
    assert!(!whole(&screen), "the whole line is shown before Details");
    screen.harness.get_by_label("Details").click();
    screen.harness.run_steps(6);
    // Details opens Decisions at the question, whose card does not cut the line.
    assert_eq!(
        screen.harness.state_mut().web_shell_mut().unwrap().route(),
        &Route::Decisions
    );
    screen.capture("question-card-web-short-details");
    assert!(whole(&screen), "Decisions did not show the whole line");
    screen
        .harness
        .state_mut()
        .web_shell_mut()
        .unwrap()
        .go(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    screen.settle();
    screen.harness.run_steps(6);

    // The question is still answered from the same card.
    screen.harness.get_by_label("/home").scroll_to_me();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("/home").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Send answer").scroll_to_me();
    screen.harness.run_steps(4);
    let (send, clip) = painted_text_bounds(&screen, "Send answer").expect("Send is painted");
    let composer = screen.harness.get_by_label("Message").rect();
    assert!(
        clip.contains_rect(send)
            && send.min.y >= origin(&screen).max.y
            && send.max.y <= composer.min.y,
        "Send is not in the card: {send:?} in {clip:?}"
    );
    screen.harness.get_by_label("Send answer").click();
    screen.harness.run_steps(2);
    let sent = screen.settle();
    assert!(
        commands(&sent).iter().any(|command| matches!(command,
            Command::Questions(workbench_protocol::namespaces::QuestionsCommand::AnswerUserQuestionGroup(group))
                if group.answers.len() == 1 && group.answers[0].answer == "/home")),
        "the answer was not sent"
    );
}

// Given: a question waiting in a single-column Web conversation whose draft of several lines
//        leaves little room above the composer
// When: the screen is so short that the questions' share would cut the conversation's header
// Then: the header keeps its first row, and its More still delivers the queued messages
//       sooner for this conversation, once
#[test]
fn the_conversation_header_keeps_its_more_row_above_a_question() {
    let mut screen = touch::long_conversation_with(WebShell::default(), |shared| {
        let mut sample = populated().cache.questions.into_values().next().unwrap();
        sample.body = "Which branch should I use?".into();
        shared.cache.questions.insert(sample.id.to_string(), sample);
    });
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen
        .harness
        .get_by_label("Message")
        .type_text(&"a line of the draft\n".repeat(9));
    screen.harness.run_steps(4);
    // At 468 points the conversation is 400 points high with about 116 left above the
    // composer: the questions' 30% (120) leaves nothing for the header; without its first row
    // kept, the header (and its More) would be gone.
    screen.harness.set_size(egui::vec2(390.0, 468.0));
    screen.harness.run_steps(6);
    screen.capture("question-card-web-more-row");
    assert!(
        painted_text_bounds(&screen, "Total cost")
            .is_none_or(|(rect, clip)| !clip.contains_rect(rect)),
        "the header is not cut to its first row here"
    );
    screen.harness.get_by_label("Question for you");
    // The top bar has a More too: the conversation's is the lower one.
    let more = screen
        .harness
        .query_all_by_label("More")
        .map(|node| node.rect())
        .max_by(|a, b| a.min.y.total_cmp(&b.min.y))
        .unwrap();
    let top_bar = screen
        .harness
        .query_all_by_label("More")
        .map(|node| node.rect())
        .min_by(|a, b| a.min.y.total_cmp(&b.min.y))
        .unwrap();
    assert!(
        more.min.y > top_bar.max.y,
        "the conversation's More is gone"
    );
    screen.settle();
    // A pointer press and release on the button, as a finger or a mouse gives it.
    screen.harness.hover_at(more.center());
    screen.harness.run_steps(2);
    screen.harness.drag_at(more.center());
    screen.harness.run_steps(1);
    screen.harness.drop_at(more.center());
    screen.harness.run_steps(4);
    screen.capture("question-card-web-more-open");
    screen.harness.get_by_label("Send queued sooner").click();
    screen.harness.run_steps(2);
    let sent = screen.settle();
    let sooner = commands(&sent)
        .into_iter()
        .filter(|command| {
            matches!(command,
                Command::Conversation(workbench_protocol::namespaces::ConversationCommand::DeliverFollowUpsNextTurn(target))
                    if target.thread.as_str() == "thr-1")
        })
        .count();
    assert_eq!(sooner, 1);
}

#[test]
fn a_conversation_answer_survives_when_resize_clips_its_card() {
    for restore_before_done in [false, true] {
        let size = egui::vec2(740.0, 640.0);
        let thread = ThreadId::new("thr-1").unwrap();
        let web = WebShell::default()
            .with_route(Route::Conversation(thread))
            .with_coarse_pointer(true);
        let mut screen = web_screen_from(size, web, |shared| {
            shared.cache.approvals.clear();
            shared
                .cache
                .questions
                .get_mut("q-1")
                .unwrap()
                .options
                .clear();
        });
        screen.settle();
        screen
            .harness
            .get_by_label("Type an answer (free text or pick an option)")
            .click();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("Done");

        screen.harness.set_size(egui::vec2(size.x, 110.0));
        screen.harness.run_steps(4);
        let answer = "Please use the home page";
        screen
            .harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text(answer);
        screen.harness.run_steps(2);
        if restore_before_done {
            screen.harness.set_size(size);
            screen.harness.run_steps(4);
        }
        screen.harness.get_by_label("Done").click();
        screen.harness.run_steps(4);
        screen.harness.set_size(size);
        screen.harness.run_steps(4);
        assert!(
            screen.harness.query_by_label(answer).is_some(),
            "Done lost the conversation's answer (restore before Done: {restore_before_done})"
        );
        screen.harness.get_by_label("1/1 answers ready");
        screen.harness.get_by_label(answer).click();
        screen.harness.run_steps(4);
        assert_eq!(
            screen
                .harness
                .get_by_role(egui::accesskit::Role::MultilineTextInput)
                .value()
                .as_deref(),
            Some(answer)
        );
    }
}

#[test]
fn a_wrapped_status_strip_does_not_spend_the_questions_room() {
    let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    let thread = ThreadId::new("thr-1").unwrap();
    let web = WebShell::default()
        .with_route(Route::Conversation(thread))
        .with_coarse_pointer(true);
    let mut screen = web_screen(PHONE, web);
    screen.settle();
    dom.set_value("composer", "1\n2\n3\n4\n5\n6\n7");
    screen.harness.run_steps(4);
    screen.harness.set_size(egui::vec2(390.0, 340.0));
    screen.harness.run_steps(6);
    let (title, clip) = painted_text_bounds(&screen, "Question for you")
        .expect("the question still has a viewport after resize");
    assert!(
        clip.contains_rect(title) && clip.height() >= 40.0,
        "the status strip used the question's viewport: {title:?}, {clip:?}"
    );
    crate::core_client::web_shell::dom::uninstall();
}

#[test]
fn a_short_touch_view_can_reach_the_end_of_a_long_question_above_the_composer() {
    let hint = "Type an answer (free text or pick an option)";
    let mut screen =
        touch::long_conversation_with(WebShell::default().with_coarse_pointer(true), |shared| {
            let mut sample = populated().cache.questions.into_values().next().unwrap();
            sample.body = "A long request to review the proposed changes.\n".repeat(28);
            sample.options.clear();
            shared.cache.questions.insert(sample.id.to_string(), sample);
        });
    screen.harness.set_size(egui::vec2(PHONE.x, 220.0));
    screen.harness.run_steps(4);
    let dock = screen.harness.get_by_label("Question for you").rect();
    let from = dock.center() + egui::vec2(30.0, 0.0);
    let to = from - egui::vec2(0.0, 40.0);
    assert!(
        screen.harness.get_by_label(hint).rect().top() > from.y,
        "the long question should require scrolling to reach the input"
    );
    for _ in 0..30 {
        if screen
            .harness
            .query_by_label(hint)
            .is_some_and(|input| input.rect().contains(from))
        {
            // A pointer click, not an accessibility action, must reach the visible part.
            screen.harness.hover_at(from);
            screen.harness.drag_at(from);
            screen.harness.run();
            screen.harness.drop_at(from);
            screen.harness.run_steps(4);
            if screen.harness.query_by_label("Done").is_some() {
                return;
            }
        }
        touch::drag(&mut screen, from, to);
    }
    panic!("touch scrolling did not reach the answer field");
}

#[test]
fn the_composer_and_its_one_button_stay_usable_in_a_short_touch_view() {
    check_composer_in_a_short_touch_view(false);
}

#[test]
fn the_lane_composer_and_send_fit_above_a_landscape_keyboard() {
    check_composer_in_a_short_touch_view(true);
}

#[test]
fn the_first_stop_tap_works_after_the_lane_status_row_loses_room() {
    use workbench_protocol::namespaces::ExecutionCommand;

    let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    let mut screen = web_screen_from(egui::vec2(844.0, 390.0), web, |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        shared.cache.runs.get_mut("run-1").unwrap().phase = RunPhase::Running;
    });
    screen.settle();
    for (before, after) in [(275.0, 235.0), (260.0, 220.0)] {
        screen.harness.set_size(egui::vec2(844.0, before));
        screen.harness.run();
        if before == 275.0 {
            screen.harness.get_by_label("Show status details");
        }
        screen.harness.set_size(egui::vec2(844.0, after));
        screen.harness.run();
        if before == 275.0 {
            assert!(
                screen
                    .harness
                    .query_by_label("Show status details")
                    .is_none()
            );
        }
        // The one button of an empty draft is Stop, in the page, whatever the room left.
        let button = dom.button("composer-send").unwrap();
        assert_eq!(button.label, "Stop");
        assert!(button.enabled && button.danger && button.rect == button.shown);
        assert!(
            button.rect.height() >= 44.0
                && button.rect.width() >= 44.0
                && button.rect.bottom() <= after
        );
        dom.press_button("composer-send");
        let sent = screen.settle();
        assert_eq!(
            commands(&sent)
                .iter()
                .filter(|command| matches!(
                    command,
                    Command::Execution(ExecutionCommand::StopChat(_))
                ))
                .count(),
            1,
        );
    }
}

#[test]
fn the_lane_inline_composer_keeps_its_editor_and_essential_actions() {
    check_lane_inline_composer(false);
}

#[test]
fn the_lane_inline_composer_keeps_stop_agents_in_its_one_button() {
    check_lane_inline_composer(true);
}

fn check_lane_inline_composer(subagents: bool) {
    use workbench_protocol::namespaces::{
        settings::SandboxEscalationMode,
        workspace::{ThreadReviewOrigin, ThreadSandboxReview},
    };
    let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    let mut screen = web_screen_from(PHONE, web, |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        shared.cache.runs.get_mut("run-1").unwrap().phase = if subagents {
            RunPhase::Cancelled
        } else {
            RunPhase::Running
        };
        if subagents {
            shared.cache.runs.insert(
                "run-child".into(),
                view(json!({
                    "id": "run-child", "thread": "thr-1", "parent_run": "run-1",
                    "role": "worker", "phase": "running", "revision": "1",
                })),
            );
            // The thread still has an active root while its current root is cancelled.
            // The older root makes this Queue, but Stop targets the current root's child.
            shared.cache.runs.insert(
                "run-other".into(),
                view(json!({
                    "id": "run-other", "thread": "thr-1",
                    "role": "worker", "phase": "running", "revision": "1",
                })),
            );
        }
    });
    screen.settle_with(&|_, reply| {
        if let WorkspaceReply::ThreadDetail(detail) = reply {
            detail.sandbox_review = Some(ThreadSandboxReview {
                value: composer::review_value(SandboxEscalationMode::Yolo),
                origin: ThreadReviewOrigin::Inherited,
            });
            detail.root_run = Some(RunId::new("run-1").unwrap());
        }
    });
    dom.type_text("composer", "続けてください");
    let label = if subagents { "Stop agents" } else { "Stop" };
    for (width, height) in [(320.0, 158.0), (360.0, 148.0), (320.0, 158.0)] {
        screen.harness.set_size(egui::vec2(width, height));
        screen.harness.run();
        let message = dom.field("composer").unwrap();
        let send = dom.button("composer-send").unwrap();
        assert_eq!(message.rect, message.shown);
        assert!(
            message.shown.width() >= 96.0,
            "Message at {width}×{height}: {message:?}"
        );
        assert_eq!(send.rect, send.shown);
        assert!(send.enabled && send.label == "Queue" && !send.danger);
        assert!(send.rect.width() >= 44.0 && send.rect.height() >= 44.0);
        assert_eq!(
            send.rect.shrink(send.inset).size(),
            egui::vec2(40.0, 40.0),
            "the circle is 40 across inside its 44 of hit area"
        );
        assert!(message.rect.height() >= 40.0, "{message:?}");
        assert!(
            send.rect.top() < message.rect.bottom() && send.rect.bottom() <= height,
            "{width}x{height}: send {send:?} message {message:?}"
        );
        assert!(painted_text_bounds(&screen, "Starts in Yolo.").is_none());
        screen.harness.run_steps(2);
        assert_eq!(dom.field("composer").unwrap().shown, message.shown);
        assert_eq!(dom.button("composer-send").unwrap().shown, send.shown);
        // With nothing typed the same place is the Stop of the run (or of its agents, with
        // their count), as large and as far inside the window.
        dom.set_value("composer", "");
        screen.harness.run_steps(2);
        let stop = dom.button("composer-send").unwrap();
        assert_eq!(stop.label, label);
        assert!(stop.enabled && stop.danger && stop.rect == stop.shown);
        assert_eq!(stop.badge, subagents.then_some(1));
        assert!(stop.rect.width() >= 44.0 && stop.rect.height() >= 44.0);
        assert!(stop.rect.bottom() <= height, "{width}×{height}: {stop:?}");
        dom.set_value("composer", "続けてください");
        screen.harness.run_steps(2);
    }
    // Settings open in a window with room are closed once the window is too narrow for them
    // beside the input and the one button, instead of being left over the input.
    screen.harness.set_size(egui::vec2(320.0, 420.0));
    screen.harness.run_steps(4);
    screen.harness.get_by_label("Message settings").click();
    screen.harness.run_steps(4);
    screen.harness.get_by_label_contains("Role:");
    screen.harness.set_size(egui::vec2(220.0, 158.0));
    screen.harness.run_steps(4);
    assert!(screen.harness.query_by_label_contains("Role:").is_none());
    let message = dom.field("composer").unwrap();
    assert_eq!(message.rect, message.shown);
    assert!(message.shown.width() >= 96.0, "{message:?}");
    if subagents {
        screen.harness.set_size(egui::vec2(180.0, 168.0));
        screen.harness.run();
        assert!(dom.field("composer").unwrap().shown.width() < 96.0);
        let queue = dom.button("composer-send").unwrap();
        assert_eq!(queue.rect, queue.shown);
        assert_eq!(queue.label, "Queue");
        assert!(!queue.enabled);
        dom.press_button("composer-send");
        dom.press_submit("composer");
        assert!(commands(&screen.settle()).is_empty());
    }
    screen.harness.set_size(egui::vec2(320.0, 105.0));
    screen.harness.run();
    assert!(!dom.button("composer-send").unwrap().enabled);
    dom.press_button("composer-send");
    dom.press_submit("composer");
    screen.press(egui::Key::Enter);
    assert!(commands(&screen.settle()).is_empty());
    assert_eq!(dom.value("composer"), "続けてください");
}

#[test]
fn the_compact_lane_settles_after_keyboard_height_changes_without_another_input() {
    use workbench_protocol::namespaces::{
        ExecutionCommand,
        settings::SandboxEscalationMode,
        workspace::{ThreadReviewOrigin, ThreadSandboxReview},
    };
    let portrait = [
        844.0, 420.0, 360.0, 275.0, 235.0, 220.0, 200.0, 235.0, 275.0, 844.0,
    ];
    let landscape = [390.0, 205.0, 155.0, 105.0, 155.0, 205.0, 390.0];
    for (width, draft, question, open, yolo, restored) in [
        (320.0, "hello", false, false, false, false),
        (360.0, "", false, false, false, false),
        (
            390.0,
            "/run test\none\ntwo\nthree\nfour",
            true,
            false,
            true,
            false,
        ),
        (
            390.0,
            "one\ntwo\nthree\nfour\nfive",
            true,
            true,
            true,
            false,
        ),
        (844.0, "/run test", false, false, true, false),
        (844.0, "/run test", false, false, true, true),
    ] {
        let heights: &[f32] = if width == 844.0 {
            &landscape
        } else {
            &portrait
        };
        let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
        let web = WebShell::default()
            .with_coarse_pointer(true)
            .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
        let mut screen = web_screen_from(egui::vec2(width, heights[0]), web, |shared| {
            shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
            shared.cache.approvals.clear();
            shared.cache.runs.get_mut("run-1").unwrap().phase = if restored {
                RunPhase::Cancelled
            } else {
                RunPhase::Running
            };
            if question {
                shared
                    .cache
                    .questions
                    .values_mut()
                    .for_each(|q| q.blocking = true);
            } else {
                shared.cache.questions.clear();
            }
            if restored {
                let draft = shared.drafts.entry("thr-1".into()).or_default();
                draft.text = "Restored message".into();
                draft.reattach = crate::core_client::conversation::Reattach::from_counts(1, 1);
                shared
                    .attachment_drafts
                    .insert("thr-1".into(), vec![composer::file("ready", true, false)]);
            }
        });
        screen.settle_with(&|_, reply| {
            if !yolo {
                return;
            }
            let value = composer::review_value(SandboxEscalationMode::Yolo);
            match reply {
                WorkspaceReply::NewThreadDefaults(reply) => reply.sandbox_review = Some(value),
                WorkspaceReply::ThreadDetail(detail) => {
                    detail.sandbox_review = Some(ThreadSandboxReview {
                        value,
                        origin: ThreadReviewOrigin::Inherited,
                    });
                }
                _ => {}
            }
        });
        dom.set_value("composer", draft);
        screen.harness.run();
        if open {
            for label in ["Show lane details", "Open questions", "Show status details"] {
                screen.harness.get_by_label(label).click();
                screen.harness.run();
            }
            dom.press_key(egui::Key::F, egui::Modifiers::CTRL);
            screen.harness.run();
            assert!(dom.is_visible("find-query"));
        }
        let snapshot = |screen: &Screen| {
            (
                dom.field("composer").unwrap().shown,
                dom.button("composer-send").map(|b| (b.shown, b.enabled)),
                dom.button("composer-send").map(|button| button.label),
                painted_text_bounds(screen, "Blocking"),
            )
        };
        for &h in heights {
            screen.harness.set_size(egui::vec2(width, h));
            let frames = screen.harness.run();
            assert!(frames <= 6, "{width}×{h} needed {frames} frames to settle");
            let state = snapshot(&screen);
            screen.harness.run_steps(2);
            assert_eq!(
                state,
                snapshot(&screen),
                "unstable {width}×{h}, open={open}, restored={restored}"
            );
            if question && h >= 360.0 {
                let (blocking, clip) = state
                    .3
                    .unwrap_or_else(|| panic!("missing Blocking at {width}×{h}, open={open}"));
                assert!(
                    clip.contains_rect(blocking),
                    "clipped Blocking at {width}×{h}, open={open}"
                );
            }
            if let Some((send, true)) = state.1 {
                assert!(state.0.width() >= 96.0 && state.0.height() >= 31.75);
                assert!(
                    send.height() >= 44.0 && send.bottom() <= h,
                    "{width}×{h}: {send:?}"
                );
                assert!(painted_text_bounds(&screen, "Starts in Yolo.").is_none());
            }
            if h >= 155.0 {
                let label = state.2.as_deref();
                if restored {
                    assert_eq!(label, Some("Send"), "a stopped lane has no Stop");
                } else if !draft.trim().is_empty() {
                    assert_ne!(label, Some("Stop"), "a draft with words is never Stop");
                } else {
                    let stop = dom
                        .button("composer-send")
                        .unwrap_or_else(|| panic!("missing Stop at {width}×{h}, open={open}"));
                    assert_eq!(stop.label, "Stop");
                    assert!(stop.enabled && stop.danger && stop.rect == stop.shown);
                    assert!(
                        stop.rect.width() >= 44.0
                            && stop.rect.height() >= 44.0
                            && stop.rect.bottom() <= h,
                        "{width}×{h}: {stop:?}"
                    );
                    dom.press_button("composer-send");
                    let sent = screen.settle();
                    assert_eq!(
                        commands(&sent)
                            .iter()
                            .filter(|command| {
                                matches!(command, Command::Execution(ExecutionCommand::StopChat(_)))
                            })
                            .count(),
                        1,
                        "first Stop tap at {width}×{h}, open={open}",
                    );
                    // The press switched the button off for a moment (see `primary_action::lock`); the
                    // layout is compared again once it is back, so frames pass until it is.
                    for _ in 0..30 {
                        screen.harness.step();
                        if dom
                            .button("composer-send")
                            .is_some_and(|button| button.enabled)
                        {
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn check_composer_in_a_short_touch_view(lane: bool) {
    use crate::theme::tokens::TOUCH_TARGET;
    use workbench_protocol::namespaces::{
        ConversationCommand, settings::SandboxEscalationMode, workspace::NewThreadReview,
    };

    let thread = ThreadId::new("thr-1").unwrap();
    let mode = composer::review_value(SandboxEscalationMode::Yolo);
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(thread.clone()));
    let mut screen = web_screen_from(egui::vec2(844.0, 390.0), web, |shared| {
        shared.cache.approvals.clear();
        shared.cache.threads.get_mut("thr-1").unwrap().lane = lane;
        if lane {
            shared
                .cache
                .questions
                .values_mut()
                .for_each(|q| q.blocking = true);
        }
    });
    screen.settle_with(&|_, reply| {
        if let WorkspaceReply::NewThreadDefaults(defaults) = reply {
            defaults.sandbox_review = Some(mode);
        }
    });
    let draft = "/run summarize the changes";
    screen.harness.get_by_label("Message").focus();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Message").type_text(draft);
    screen.harness.run_steps(4);

    // Accessibility bounds alone include labels under a ScrollArea's clip. Inspect the
    // renderer's real clip together with the painted glyphs before sending anything.
    let sizes: &[(f32, f32)] = if lane {
        &[(844.0, 205.0), (844.0, 155.0)]
    } else {
        &[
            (844.0, 230.0),
            (844.0, 220.0),
            (844.0, 150.0),
            (740.0, 120.0),
            (740.0, 110.0),
        ]
    };
    for &(width, height) in sizes {
        screen.harness.set_size(egui::vec2(width, height));
        screen.harness.run_steps(6);
        assert!(
            painted_text_bounds(&screen, "Starts in Yolo.").is_none(),
            "the Yolo warning is the shield's, not a line above the input"
        );
        let input = screen.harness.get_by_label("Message").rect();
        assert!(
            input.top() >= 0.0 && input.bottom() <= height + 1.0,
            "input at {height}: {input:?}"
        );
        let question = painted_text_bounds(&screen, "Question for you");
        if height >= 220.0 {
            assert!(
                question.is_some(),
                "questions should still have space at {height}"
            );
        }
        if let Some((_, question_clip)) = question {
            assert!(
                !question_clip.is_positive() || question_clip.bottom() <= input.top(),
                "question viewport {question_clip:?} overlaps the input at {height}: {input:?}"
            );
        }
        if lane {
            let send = screen.harness.get_by_label("Send").rect();
            assert!(
                send.height() >= TOUCH_TARGET && send.bottom() <= height,
                "Send at {height}: {send:?}"
            );
            if let Some(summary) = screen.harness.query_by_label("Show lane details") {
                assert!(
                    summary.rect().bottom() <= input.top(),
                    "lane summary overlaps the input at {height}"
                );
            }
            if let Some((blocking, clip)) = painted_text_bounds(&screen, "Blocking") {
                assert!(
                    clip.contains_rect(blocking) && blocking.bottom() <= input.top(),
                    "blocking question overlaps the input at {height}: {blocking:?}"
                );
            }
        }
    }

    if lane {
        // If even the one-row fallback cannot fit the editor,
        // a focused editor must not bypass the disabled Send via Enter.
        screen.harness.set_size(egui::vec2(844.0, 105.0));
        screen.harness.run_steps(6);
        screen.press(egui::Key::Enter);
        assert!(commands(&screen.settle()).is_empty());
        assert_eq!(screen.shared.lock().unwrap().drafts["thr-1"].text, draft);
    }
    screen
        .harness
        .set_size(egui::vec2(844.0, if lane { 155.0 } else { 220.0 }));
    screen.harness.run_steps(6);
    let send = screen.harness.get_by_label("Send").rect().center();
    screen.harness.hover_at(send);
    screen.harness.drag_at(send);
    // A tooltip's fade keeps frames coming; the press must not outlast a click.
    screen.harness.run_steps(1);
    screen.harness.drop_at(send);
    let sent = screen.settle();
    assert!(commands(&sent).iter().any(|command| matches!(command,
        Command::Conversation(ConversationCommand::CreateExecution(create))
            if create.text == "summarize the changes"
                && create.thread_review == Some(NewThreadReview::Inherit { expected_default: Some(mode) })
    )), "the visible Send button should send the command with the shown default");
}

fn painted_text_bounds(screen: &Screen, needle: &str) -> Option<(egui::Rect, egui::Rect)> {
    screen
        .harness
        .output()
        .shapes
        .iter()
        .find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) if text.galley.text().contains(needle) => {
                Some((text.visual_bounding_rect(), clipped.clip_rect))
            }
            _ => None,
        })
}

#[test]
fn a_restored_inputs_missing_attachments_are_visible_in_a_short_touch_view() {
    let thread = ThreadId::new("thr-1").unwrap();
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(thread));
    let mut screen = web_screen_from(egui::vec2(844.0, 390.0), web, |shared| {
        // Restore copies the text and the counts of attachments, not the files themselves.
        let draft = shared.drafts.entry("thr-1".into()).or_default();
        draft.text = "Please reply to this thread".into();
        draft.reattach = crate::core_client::conversation::Reattach::from_counts(1, 2);
        shared.cache.approvals.clear();
    });
    screen.settle();
    screen.harness.set_size(egui::vec2(844.0, 230.0));
    screen.harness.run_steps(6);
    let input = screen.harness.get_by_label("Message").rect();
    for hint in ["Re-attach 1 image", "Re-attach 1 file"] {
        let (rect, clip) =
            painted_text_bounds(&screen, hint).unwrap_or_else(|| panic!("no {hint} hint painted"));
        assert!(
            clip.contains_rect(rect) && rect.bottom() <= input.top(),
            "{hint}: {rect:?}, clip={clip:?}, input={input:?}"
        );
    }
}

#[test]
fn question_and_queue_leave_room_for_the_composer_notice_and_send() {
    use workbench_protocol::namespaces::{
        ConversationCommand, settings::SandboxEscalationMode, workspace::NewThreadReview,
    };

    let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    let thread = ThreadId::new("thr-1").unwrap();
    let mode = composer::review_value(SandboxEscalationMode::Yolo);
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(thread));
    let text = "summarize the changes";
    // The UI-state harness adds an 8pt gutter; the real Web canvas has none.
    let gutter = egui::vec2(8.0, 8.0);
    let size = |height| egui::vec2(844.0, height) + 2.0 * gutter;
    let preview = "Undelivered follow-up";
    let mut screen = web_screen_from(size(390.0), web, |shared| {
        shared.cache.approvals.clear();
        // State just after restoring a dropped follow-up containing one image.
        shared.cache.merge_receipt(view(json!({
            "submission_id": "sub-dropped", "thread": "thr-1", "run": "run-1",
            "state": "dropped", "revision": "1",
            "sent_by": {"actor": "human", "surface": "desktop", "client_id": "c-1"},
            "preview": {
                "text": preview, "truncated": true, "image_count": 1, "attachment_count": 1
            }
        })));
        let draft = shared.drafts.entry("thr-1".into()).or_default();
        draft.text = text.into();
        draft.reattach = crate::core_client::conversation::Reattach::from_counts(1, 1);
    });
    screen.settle_with(&|_, reply| {
        if let WorkspaceReply::NewThreadDefaults(defaults) = reply {
            defaults.sandbox_review = Some(mode);
        }
    });
    assert!(screen.harness.query_by_label("Restore").is_some());
    assert!(painted_text_bounds(&screen, "Question for you").is_some());

    screen.harness.set_size(size(155.0));
    screen.harness.run_steps(2);
    dom.set_value("composer", &format!("/run {text}"));
    screen.harness.run_steps(6);

    for height in [180.0, 155.0] {
        screen.harness.set_size(size(height));
        screen.harness.run_steps(6);
        let viewport = egui::Rect::from_min_size(gutter.to_pos2(), size(height) - 2.0 * gutter);
        let input = dom.field("composer").expect("composer");
        let send = dom.button("composer-send").expect("Send");
        assert_eq!(input.shown, input.rect, "textarea clipped at {height}");
        assert_eq!(send.shown, send.rect, "Send clipped at {height}");
        assert!(viewport.contains_rect(input.rect) && viewport.contains_rect(send.rect));
        assert!(painted_text_bounds(&screen, "Starts in Yolo.").is_none());
        for notice in ["Re-attach 1 image"] {
            let (rect, clip) = painted_text_bounds(&screen, notice)
                .unwrap_or_else(|| panic!("no {notice} painted at {height}"));
            for label in ["Question for you", "Restore", preview] {
                if let Some((_, preceding_clip)) = painted_text_bounds(&screen, label) {
                    assert!(
                        !preceding_clip.is_positive() || preceding_clip.bottom() <= rect.top(),
                        "{label} viewport {preceding_clip:?} overlaps {notice} at {height}: {rect:?}"
                    );
                }
            }
            assert!(
                clip.contains_rect(rect)
                    && viewport.contains_rect(rect)
                    && rect.bottom() <= input.rect.top().min(send.rect.top()),
                "{notice} at {height}: {rect:?}, clip={clip:?}, input={:?}, Send={:?}",
                input.rect,
                send.rect
            );
        }
    }

    dom.press_button("composer-send");
    let sent = screen.settle();
    assert!(commands(&sent).iter().any(|command| matches!(command,
        Command::Conversation(ConversationCommand::CreateExecution(create))
            if create.text == text
                && create.thread_review == Some(NewThreadReview::Inherit { expected_default: Some(mode) })
    )), "the visible Send button should send the restored text with the shown default");
    crate::core_client::web_shell::dom::uninstall();
}

mod review_round_one {
    use super::*;
    use egui_kittest::kittest::NodeT;

    /// What the screen has sent so far, without answering anything.
    pub(super) fn drain(screen: &mut Screen) -> Vec<Action> {
        let mut sent = Vec::new();
        while let Ok(action) = screen.actions.try_recv() {
            sent.push(action);
        }
        sent
    }

    fn answer_thread_detail(screen: &mut Screen, actions: Vec<Action>, thread: &str) {
        let mut answered = false;
        for action in actions {
            if let Action::Feature(FeatureAction {
                tag,
                request:
                    FeatureRequest::Query(Query::Workspace(query @ WorkspaceQuery::GetThreadDetail(_))),
                ..
            }) = action
                && matches!(&query, WorkspaceQuery::GetThreadDetail(target) if target.thread.as_str() == thread)
            {
                assert!(!answered, "asked twice for {thread}");
                screen.shared.lock().unwrap().features.reply(
                    FeatureId::Workspace,
                    tag,
                    FeatureReply::Query(Ok(QueryReply::Workspace(answer(&query)))),
                );
                answered = true;
            }
        }
        assert!(answered, "did not ask for {thread}");
    }

    fn web(screen: &mut Screen) -> &mut WebShell {
        screen.harness.state_mut().web_shell_mut().unwrap()
    }
    use workbench_protocol::{commands::Command, namespaces::workspace::WorkspaceCommand};

    fn workspace_commands(sent: &[Action]) -> Vec<&WorkspaceCommand> {
        sent.iter()
            .filter_map(|action| match action {
                Action::Feature(FeatureAction {
                    request: FeatureRequest::Command(Command::Workspace(command)),
                    ..
                }) => Some(command),
                _ => None,
            })
            .collect()
    }

    // Given: the Projects pane of the Web's dock and of the desktop's
    // Then: the Web has no Add project and no Project settings, and no dialog of either shows
    //       even when something opens one; the desktop has both, and Add project opens its dialog
    #[test]
    fn the_web_adds_and_edits_no_project() {
        let mut web = web_screen(DESKTOP, WebShell::default());
        web.settle();
        web.harness.run_steps(3);
        assert_eq!(web.harness.query_all_by_label("Add project").count(), 0);
        assert_eq!(
            web.harness.query_all_by_label("Project settings").count(),
            0
        );
        web.shared
            .lock()
            .unwrap()
            .features
            .workspace_mut()
            .unwrap()
            .open_add_project_for_test();
        web.harness.run_steps(3);
        assert_eq!(web.harness.query_all_by_label("New project").count(), 0);

        let mut native = screen_from(DESKTOP, local(), |_| ());
        native.settle();
        native.harness.run_steps(3);
        assert!(
            native
                .harness
                .query_all_by_label("Project settings")
                .count()
                > 0
        );
        native.harness.get_by_label("Add project").click();
        native.harness.run_steps(3);
        assert!(native.harness.query_all_by_label("New project").count() > 0);
    }

    // Given: the dock on a conversation, the address then moved by the browser's back button to
    //        the project's own address, then to the Inbox's
    // Then: the conversation is let go and nothing is written to the history; the Inbox stays the
    //       address; and a thread the person then picks is written once
    #[test]
    fn the_back_button_in_the_dock_is_followed_and_not_written_over() {
        let mut screen = selected(DESKTOP, WebShell::default());
        screen.harness.run_steps(3);
        let _ = screen.harness.state_mut().take_web_hash();

        web(&mut screen).apply_hash("#/p/proj-1");
        screen.settle();
        screen.harness.run_steps(4);
        assert_eq!(screen.harness.state().selected, None);
        assert_eq!(
            screen
                .harness
                .state()
                .project
                .as_ref()
                .map(ProjectId::as_str),
            Some("proj-1")
        );
        assert_eq!(screen.harness.state_mut().take_web_hash(), None);
        assert_eq!(
            web(&mut screen).route(),
            &Route::Threads(ProjectId::new("proj-1").unwrap())
        );

        web(&mut screen).apply_hash("#/inbox");
        screen.settle();
        screen.harness.run_steps(4);
        assert_eq!(screen.harness.state_mut().take_web_hash(), None);
        assert_eq!(web(&mut screen).route(), &Route::Decisions);

        screen.harness.state_mut().selected = Some(ThreadId::new("thr-2").unwrap());
        screen.harness.run_steps(4);
        assert_eq!(
            screen.harness.state_mut().take_web_hash().as_deref(),
            Some("#/t/thr-2")
        );
        assert_eq!(screen.harness.state_mut().take_web_hash(), None);
    }

    // Given: one column on a conversation
    // When: the selection moves to another conversation by a link or a branch, not by the address
    // Then: the address, the title in the top bar and the body name that conversation
    #[test]
    fn one_column_follows_a_conversation_opened_from_inside() {
        let mut screen = selected(PHONE, WebShell::default());
        screen
            .harness
            .state_mut()
            .web_shell_mut()
            .unwrap()
            .go(Route::Conversation(ThreadId::new("thr-1").unwrap()));
        screen.settle();
        screen.harness.run_steps(4);
        let _ = screen.harness.state_mut().take_web_hash();
        assert!(
            screen
                .harness
                .query_all_by_label_contains("Fix login redirect")
                .count()
                > 0
        );

        crate::panes::markdown_render::press_conversation_link(
            &screen.harness.ctx,
            crate::panes::markdown_render::ConversationTarget::Thread("thr-2".into()),
        );
        screen.harness.run_steps(4);
        assert_eq!(
            screen.harness.state_mut().take_web_hash().as_deref(),
            Some("#/t/thr-2")
        );
        assert!(
            screen
                .harness
                .query_all_by_label_contains("Refactor storage writer")
                .count()
                > 0
        );
        assert_eq!(
            screen
                .harness
                .query_all_by_label_contains("Fix login redirect")
                .count(),
            0
        );
        screen.harness.get_by_label("Message");
    }

    // Given: the threads of a project on a phone, one of them archived
    // When: a row is pressed long (a secondary click here), and Archive, Rename… and Copy are used
    // Then: Archive sends the family's archive, Rename… opens the sheet whose Done sends the
    //       new title, and an archived row has Restore, in the row and in the menu
    #[test]
    fn a_thread_row_has_the_desktop_row_menu_and_an_archived_row_can_be_restored() {
        let mut screen = web_screen(
            PHONE,
            WebShell::default().with_route(Route::Threads(ProjectId::new("proj-1").unwrap())),
        );
        screen.settle();
        screen.harness.run_steps(4);
        let row = |screen: &Screen, title: &str| {
            screen
                .harness
                .query_all_by_label_contains(title)
                .next()
                .unwrap_or_else(|| panic!("no row {title}"))
                .rect()
        };
        let _ = row(&screen, "Migrate the lane table");
        {
            use workbench_protocol::namespaces::workspace::FamilyView;
            let family = |key: &str, archived: bool| FamilyView {
                key: ThreadId::new(key).unwrap(),
                membership_epoch: 0,
                members: 1,
                archived,
                archived_at: None,
                archive_revision: workbench_protocol::wire::Revision(1),
                pinned: false,
                pin_revision: workbench_protocol::wire::Revision(1),
            };
            screen
                .shared
                .lock()
                .unwrap()
                .features
                .workspace_mut()
                .unwrap()
                .set_families_for_test(vec![family("thr-7", false), family("thr-5", true)]);
        }
        screen
            .harness
            .query_all_by_label_contains("Migrate the lane table")
            .next()
            .unwrap()
            .click_secondary();
        screen.harness.run_steps(3);
        for item in ["Rename…", "Archive", "Copy thread title", "Copy thread ID"] {
            assert!(
                screen.harness.query_all_by_label_contains(item).count() > 0,
                "{item}"
            );
        }
        let requests = drain(&mut screen);
        answer_thread_detail(&mut screen, requests, "thr-7");
        screen.harness.run_steps(2);
        screen.capture("web-phone-row-menu");
        screen
            .harness
            .query_all_by_label_contains("Archive")
            .find(|node| {
                !node
                    .accesskit_node()
                    .label()
                    .is_some_and(|label| label.contains("Archived"))
            })
            .expect("the Archive item")
            .click();
        screen.harness.run_steps(4);
        let sent = drain(&mut screen);
        let archives: Vec<_> = workspace_commands(&sent)
            .into_iter()
            .filter_map(|command| match command {
                WorkspaceCommand::SetFamilyArchived(archive) => {
                    Some((archive.thread.as_str().to_owned(), archive.archived))
                }
                _ => None,
            })
            .collect();
        assert_eq!(archives, [("thr-7".to_owned(), true)]);

        screen
            .harness
            .query_all_by_label_contains("Migrate the lane table")
            .next()
            .unwrap()
            .click_secondary();
        screen.harness.run_steps(3);
        screen.harness.get_by_label_contains("Rename…").click();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("Rename conversation");
        screen
            .harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text("!");
        screen.harness.run_steps(2);
        screen.harness.get_by_label("Done").click();
        screen.harness.run_steps(4);
        let sent = drain(&mut screen);
        let renames: Vec<_> = workspace_commands(&sent)
            .into_iter()
            .filter_map(|command| match command {
                WorkspaceCommand::RenameThread(rename) => {
                    Some((rename.thread.as_str().to_owned(), rename.title.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            renames,
            [("thr-7".to_owned(), "Migrate the lane table!".to_owned())]
        );

        screen.harness.get_by_label_contains("Archived (1)").click();
        screen.harness.run_steps(4);
        screen.capture("web-phone-archived");
        screen.harness.get_by_label_contains("Restore").click();
        screen.harness.run_steps(4);
        let requests = drain(&mut screen);
        answer_thread_detail(&mut screen, requests, "thr-5");
        screen.harness.run_steps(2);
        let sent = drain(&mut screen);
        let restores: Vec<_> = workspace_commands(&sent)
            .into_iter()
            .filter_map(|command| match command {
                WorkspaceCommand::SetFamilyArchived(archive) => {
                    Some((archive.thread.as_str().to_owned(), archive.archived))
                }
                _ => None,
            })
            .collect();
        assert_eq!(restores, [("thr-5".to_owned(), false)]);
    }
}

mod review_round_one_inputs {
    use super::*;

    // Given: the Memory pane on a phone
    // When: Filter by words is opened and the words are tapped
    // Then: the field is a button that opens the edit sheet (no text edit in the page), and
    //       Done keeps the text in the field
    #[test]
    fn the_memory_filter_is_edited_through_the_sheet() {
        let route = Route::parse("#/pane/memory");
        let mut screen = selected(PHONE, WebShell::default());
        screen
            .harness
            .state_mut()
            .web_shell_mut()
            .unwrap()
            .go(route);
        screen.settle();
        screen.harness.run_steps(4);
        screen.capture("web-phone-memory");
        screen
            .harness
            .get_by_label_contains("Filter by words")
            .click();
        screen.harness.run_steps(3);
        assert_eq!(
            screen
                .harness
                .query_all_by_role(egui::accesskit::Role::TextInput)
                .count(),
            0,
            "a text edit is drawn"
        );
        screen.harness.get_by_label("Words").click();
        screen.harness.run_steps(4);
        assert!(screen.harness.query_all_by_label("Filter by words").count() >= 2);
        screen
            .harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text("login");
        screen.harness.run_steps(2);
        screen.harness.get_by_label("Done").click();
        screen.harness.run_steps(4);
        screen.harness.get_by_label("login");
    }
}

mod touch_cards {
    use super::touch::{drag, long_conversation_with, top_of};
    use super::*;

    // Given: a phone showing the end of a long conversation, with a tool approval waiting whose
    //        input is shown in the card
    // When: a finger drags down starting on the input text
    // Then: the conversation scrolls, instead of the drag selecting the text
    #[test]
    fn a_finger_dragging_from_the_input_of_an_approval_scrolls() {
        let mut screen =
            long_conversation_with(WebShell::default().with_coarse_pointer(true), |shared| {
                shared.cache.approvals.insert(
                    "ap-1".into(),
                    populated()
                        .cache
                        .approvals
                        .remove("ap-1")
                        .expect("the fixture approval"),
                );
                shared
                    .cache
                    .approval_inputs
                    .insert("ap-1".into(), "cargo test -p auth".into());
            });
        let newest = top_of(&screen, "You: Question 59");
        let input = screen.harness.get_by_label("cargo test -p auth").rect();
        drag(
            &mut screen,
            input.center(),
            input.center() + egui::vec2(0.0, 200.0),
        );
        let moved = top_of(&screen, "You: Question 59") - newest;
        let selected = screen
            .harness
            .ctx
            .plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .has_selection();
        assert!(!selected, "the drag selected text");
        assert!(moved > 100.0, "the messages moved by {moved} points");
    }

    // Given: a phone showing the end of a conversation that ends with a code block
    // When: the code is tapped, then a finger drags down starting on it
    // Then: the conversation scrolls, and the block still has its copy button
    #[test]
    fn a_finger_dragging_from_a_code_block_scrolls_after_a_tap() {
        let mut screen =
            long_conversation_with(WebShell::default().with_coarse_pointer(true), |shared| {
                let history = shared.cache.history.get_mut("thr-1").unwrap();
                history.push(message(
                    60,
                    "assistant",
                    "Run it:\n\n```sh\ncargo test -p auth\ncargo clippy\n```\n",
                ));
            });
        let newest = top_of(&screen, "You: Question 59");
        // The code block's text edit has no node of its own: it is found below the sentence before it.
        let intro = screen.harness.get_by_label_contains("Run it:").rect();
        let code = egui::Rect::from_center_size(
            egui::pos2(100.0, intro.max.y + 50.0),
            egui::vec2(60.0, 20.0),
        );
        screen.harness.hover_at(code.center());
        screen.harness.drag_at(code.center());
        screen.harness.drop_at(code.center());
        screen.harness.run_steps(3);
        drag(
            &mut screen,
            code.center(),
            code.center() + egui::vec2(0.0, 200.0),
        );
        let moved = top_of(&screen, "You: Question 59") - newest;
        assert!(moved > 100.0, "the messages moved by {moved} points");
        assert!(screen.harness.query_all_by_label_contains("🗐").count() > 0);
    }

    // Given: a desktop browser (a mouse) showing a conversation that ends with a code block
    // When: the code is clicked
    // Then: no text edit of egui's takes the focus (none takes a keyboard on the Web), and the
    //       block still has its copy button
    #[test]
    fn a_click_on_a_code_block_does_not_focus_a_text_edit() {
        let mut screen = long_conversation_with(WebShell::default(), |shared| {
            let history = shared.cache.history.get_mut("thr-1").unwrap();
            history.push(message(
                60,
                "assistant",
                "Run it:\n\n```sh\ncargo test -p auth\ncargo clippy\n```\n",
            ));
        });
        let intro = screen.harness.get_by_label_contains("Run it:").rect();
        let code = egui::pos2(100.0, intro.max.y + 50.0);
        screen.harness.hover_at(code);
        screen.harness.drag_at(code);
        screen.harness.drop_at(code);
        screen.harness.run_steps(3);
        assert_eq!(screen.harness.ctx.memory(|memory| memory.focused()), None);
        assert!(screen.harness.query_all_by_label_contains("🗐").count() > 0);
    }
}

mod input_text {
    use egui_kittest::Harness;

    fn drag_over_the_input(selectable_labels: bool) -> bool {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(390.0, 200.0))
            .build_ui(move |ui| {
                ui.style_mut().interaction.selectable_labels = selectable_labels;
                crate::panes::transcript_widgets::full_input(ui, "cargo test -p auth");
            });
        harness.run();
        let from = egui::pos2(20.0, 20.0);
        let to = egui::pos2(120.0, 20.0);
        harness.hover_at(from);
        harness.drag_at(from);
        harness.run();
        harness.hover_at(to);
        harness.run();
        harness.drop_at(to);
        harness.run();
        harness
            .ctx
            .plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .has_selection()
    }

    // Given: the text of a tool approval's input, in a style that lets labels be selected and in
    //        the one the Web sets for a finger
    // When: a drag starts on the text
    // Then: it selects the text only where labels may be selected; the card sets no choice of its
    //       own, so the Web's style (no selection, the drag scrolls) holds
    #[test]
    fn the_input_of_an_approval_follows_the_style_on_selecting_text() {
        assert!(
            drag_over_the_input(true),
            "the drag selects nothing where it may"
        );
        assert!(!drag_over_the_input(false), "the drag selected text");
    }
}

mod switching_layout {
    use super::*;

    /// Use the actual text clip; fixed screen margins break when the status strip wraps.
    fn in_view(screen: &Screen) -> Vec<(u32, f32)> {
        let mut seen: Vec<(u32, f32)> = (0..60u32)
            .filter_map(|index| {
                let text = format!("Question {index}");
                let (rect, clip) = painted_text_bounds(screen, &text)?;
                clip.contains_rect(rect).then_some((index, rect.min.y))
            })
            .collect();
        seen.sort_by(|a, b| a.1.total_cmp(&b.1));
        seen
    }

    fn long_in_the_dock() -> Screen {
        let mut screen = web_screen_from(DESKTOP, WebShell::default(), |shared| {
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
        }
        screen.settle();
        screen.harness.run_steps(4);
        screen
    }

    // Given: a conversation read up to an older message in the dock
    // When: the window narrows to one column, and widens to the dock again
    // Then: the message read stays in view after each, where it was in the view
    #[test]
    fn the_message_being_read_stays_in_view_across_the_widths() {
        let mut screen = long_in_the_dock();
        screen
            .harness
            .get_by_label("You: Question 30")
            .scroll_to_me();
        screen.harness.run_steps(4);
        let read = in_view(&screen);
        assert!(!read.is_empty(), "nothing in view in the dock");
        let anchor = read[0].0;

        screen.harness.set_size(PHONE);
        screen.settle();
        screen.harness.run_steps(6);
        let narrow = in_view(&screen);
        assert!(
            narrow.iter().any(|(index, _)| *index == anchor),
            "message {anchor} is not in view in one column: {narrow:?}"
        );

        screen.harness.set_size(DESKTOP);
        screen.settle();
        screen.harness.run_steps(6);
        let wide = in_view(&screen);
        assert!(
            wide.iter().any(|(index, _)| *index == anchor),
            "message {anchor} is not in view in the dock again: {wide:?}"
        );
    }

    // Given: a conversation followed to its newest message in the dock
    // When: the window narrows to one column
    // Then: the newest message is in view
    #[test]
    fn a_conversation_at_its_end_stays_at_its_end() {
        let mut screen = long_in_the_dock();
        screen.harness.set_size(PHONE);
        screen.settle();
        screen.harness.run_steps(6);
        assert!(
            in_view(&screen).iter().any(|(index, _)| *index == 59),
            "{:?}",
            in_view(&screen)
        );
    }
}

mod appearance {
    use super::*;
    use crate::core_client::web_shell::theme_store;
    use crate::theme::style::{ThemePreset, visuals_for};

    fn with_theme(preset: ThemePreset, save: theme_store::SavePreset) -> Screen {
        let (tx, actions) = tokio::sync::mpsc::channel(256);
        let shared = Arc::new(Mutex::new(populated()));
        let screen = CoreClientScreen::new(shared.clone(), tx, None, None)
            .with_local_panes(local())
            .with_web_shell(WebShell::default())
            .with_web_theme(preset, save);
        // Not through `build`, which installs Graphite after the first frame: the preset the
        // browser kept is what that frame installs.
        let harness = Harness::builder()
            .with_accessibility_check(false)
            .allow_missing_glyphs()
            .with_size(DESKTOP)
            .build_ui_state(|ui, screen: &mut CoreClientScreen| screen.ui(ui), screen);
        Screen {
            harness,
            shared,
            actions,
        }
    }

    // Given: the Web with a preset other than the default kept by the browser
    // Then: the first frame is drawn in it
    #[test]
    fn the_preset_the_browser_kept_is_installed() {
        for preset in [ThemePreset::TokyoNight, ThemePreset::CatppuccinMocha] {
            let (save, _) = theme_store::in_memory();
            let mut screen = with_theme(preset, save);
            screen.settle();
            assert_eq!(
                screen.harness.ctx.global_style().visuals.panel_fill,
                visuals_for(preset).panel_fill
            );
        }
    }

    // Given: the Web's Appearance dialog
    // When: another preset is chosen
    // Then: it is kept in the browser's store under its name, from which the next visit restores
    //       it, the dialog does not say it is not saved, and the
    //       desktop's picker (which has no store here) still says so
    #[test]
    fn a_chosen_preset_is_kept_in_the_browser() {
        let (save, kept) = theme_store::in_memory();
        let mut screen = with_theme(ThemePreset::Graphite, save);
        screen.settle();
        screen.harness.get_by_label("⚙").click();
        screen.harness.run_steps(3);
        screen.harness.get_by_label_contains("Appearance").click();
        screen.harness.run_steps(3);
        for (label, name, preset) in [
            ("Tokyo Night", "tokyo_night", ThemePreset::TokyoNight),
            (
                "Catppuccin Mocha",
                "catppuccin_mocha",
                ThemePreset::CatppuccinMocha,
            ),
        ] {
            screen.harness.get_by_label_contains(label).click();
            screen.harness.run_steps(3);
            let held = kept.lock().unwrap().clone().expect("kept");
            assert_eq!(held, name);
            assert_eq!(theme_store::parse(&held), Some(preset));
            assert_eq!(
                screen.harness.ctx.global_style().visuals.panel_fill,
                visuals_for(preset).panel_fill
            );
        }
        assert_eq!(
            screen
                .harness
                .query_all_by_label_contains("theme is not saved")
                .count(),
            0
        );

        let mut native = screen_from(DESKTOP, local(), |_| ());
        native.settle();
        native.harness.get_by_label("⚙").click();
        native.harness.run_steps(3);
        native.harness.get_by_label_contains("Appearance").click();
        native.harness.run_steps(3);
        native.harness.get_by_label_contains("Tokyo Night").click();
        native.harness.run_steps(3);
        assert!(
            native
                .harness
                .query_all_by_label_contains("theme is not saved")
                .count()
                > 0
        );
    }
}

mod rows_by_identity {
    use super::review_round_one::drain;
    use super::*;
    use workbench_protocol::{
        events::{EventEnvelope, UiEvent},
        ids::SubscriptionId,
        namespaces::workspace::{WorkspaceCommand, WorkspaceEvent},
        wire::UnixMillis,
    };

    fn long_list() -> Screen {
        let mut screen = web_screen(
            PHONE,
            WebShell::default().with_route(Route::Threads(ProjectId::new("proj-1").unwrap())),
        );
        screen.settle();
        {
            let mut shared = screen.shared.lock().unwrap();
            shared.cache.at(EventCursor {
                core_epoch: InstanceEpoch(1),
                sequence: Sequence(0),
            });
            let target = shared.cache.threads["thr-1"].clone();
            for index in 0..60 {
                let mut thread = target.clone();
                thread.id = ThreadId::new(format!("extra-{index:02}")).unwrap();
                thread.title = format!("Extra {index:02}");
                thread.updated_at = UnixMillis(target.updated_at.0 - 1);
                thread_changed(&mut shared, thread);
            }
        }
        screen.harness.run();
        screen
    }

    fn thread_changed(shared: &mut Shared, thread: ThreadSummary) {
        let cursor = shared.cache.cursor().unwrap();
        assert!(shared.cache.event(EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            cursor: EventCursor {
                sequence: Sequence(cursor.sequence.0 + 1),
                ..cursor
            },
            caused_by_request_id: None,
            event: UiEvent::Workspace(WorkspaceEvent::ThreadChanged { thread }),
        }));
    }

    fn open_menu(screen: &mut Screen) {
        screen
            .harness
            .get_by_label_contains("Fix login redirect, ")
            .click_secondary();
        screen.harness.run();
        screen.harness.get_by_label_contains("Rename…");
        screen.settle();
    }

    fn assert_virtualized(screen: &Screen) {
        assert!(
            screen
                .harness
                .query_by_label_contains("Fix login redirect, ")
                .is_none(),
            "the source row should no longer be drawn"
        );
    }

    fn rename_from_menu(screen: &mut Screen) {
        screen.harness.get_by_label_contains("Rename…").click();
        screen.harness.run();
        screen
            .harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text("!");
        screen.harness.run();
        screen.harness.get_by_label("Done").click();
        screen.harness.run();
        assert_eq!(
            renames(screen),
            [("thr-1".to_owned(), "Fix login redirect!".to_owned())]
        );
    }

    fn renames(screen: &mut Screen) -> Vec<(String, String)> {
        drain(screen)
            .iter()
            .filter_map(|action| match action {
                Action::Feature(FeatureAction {
                    request:
                        FeatureRequest::Command(Command::Workspace(WorkspaceCommand::RenameThread(
                            rename,
                        ))),
                    ..
                }) => Some((rename.thread.as_str().to_owned(), rename.title.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_row_menu_stays_with_its_thread_when_the_rows_are_reordered() {
        let mut screen = long_list();
        open_menu(&mut screen);
        {
            let mut shared = screen.shared.lock().unwrap();
            let mut thread = shared.cache.threads["thr-1"].clone();
            thread.updated_at = UnixMillis(thread.updated_at.0 - 2);
            thread_changed(&mut shared, thread);
        }
        screen.harness.run();
        assert_virtualized(&screen);
        rename_from_menu(&mut screen);
    }

    #[test]
    fn a_row_menu_stays_with_its_thread_when_scrolled_out_of_view() {
        let mut screen = long_list();
        open_menu(&mut screen);
        screen.harness.hover_at(egui::pos2(32.0, 675.0));
        screen.harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -1_500.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        screen.harness.run();
        assert_virtualized(&screen);
        rename_from_menu(&mut screen);
    }

    #[test]
    fn a_row_menu_closes_if_its_thread_becomes_archived_before_release() {
        let mut screen = web_screen(
            PHONE,
            WebShell::default().with_route(Route::Threads(ProjectId::new("proj-1").unwrap())),
        );
        screen.settle();
        open_menu(&mut screen);
        let pin = screen.harness.get_by_label_contains("Pin").rect().center();
        screen.harness.hover_at(pin);
        screen.harness.run();
        screen.harness.drag_at(pin);
        screen.harness.run();

        {
            let mut shared = screen.shared.lock().unwrap();
            if shared.cache.cursor().is_none() {
                shared.cache.at(EventCursor {
                    core_epoch: InstanceEpoch(1),
                    sequence: Sequence(0),
                });
            }
            let mut thread = shared.cache.threads["thr-1"].clone();
            thread.archived = true;
            thread.revision.0 += 1;
            thread_changed(&mut shared, thread);
        }
        let mut sent = screen.settle();
        assert!(screen.shared.lock().unwrap().cache.threads["thr-1"].archived);
        assert!(screen.harness.query_by_label_contains("Rename…").is_none());
        screen.harness.drop_at(pin);
        screen.harness.run();
        sent.extend(drain(&mut screen));
        assert!(!sent.iter().any(|action| matches!(
            action,
            Action::Feature(FeatureAction {
                request: FeatureRequest::Command(Command::Workspace(
                    WorkspaceCommand::SetFamilyArchived(_)
                )),
                ..
            })
        )));
    }

    #[test]
    fn resizing_the_web_dock_keeps_a_rename_without_sending_it() {
        let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
        let wide = egui::vec2(1200.0, 800.0);
        let narrow = egui::vec2(700.0, 800.0);
        let mut screen = web_screen(wide, WebShell::default());
        screen.settle();
        screen
            .harness
            .get_by_label("Fix login redirect")
            .click_secondary();
        screen.harness.run();
        screen.settle();
        screen.harness.get_by_label_contains("Rename…").click();
        screen.harness.run();
        assert_eq!(dom.focused().as_deref(), Some("thread-rename"));
        dom.type_text("thread-rename", "!");
        screen.harness.run();
        // A DOM edit can also arrive just before the resize, without a dock pass to read it.
        dom.type_text("thread-rename", "!");
        screen.harness.set_size(narrow);
        screen.harness.run();
        assert!(renames(&mut screen).is_empty());
        assert!(!dom.is_visible("thread-rename"));
        screen.harness.set_size(wide);
        screen.harness.run();
        assert!(renames(&mut screen).is_empty());
        assert_eq!(dom.focused().as_deref(), Some("thread-rename"));
        assert_eq!(dom.value("thread-rename"), "Fix login redirect!!");

        dom.press_submit("thread-rename");
        screen.harness.run();
        assert_eq!(
            renames(&mut screen),
            [("thr-1".to_owned(), "Fix login redirect!!".to_owned())]
        );
    }

    #[test]
    fn a_suspended_dock_rename_does_not_take_focus_back_from_the_composer() {
        let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
        let wide = egui::vec2(1200.0, 800.0);
        let narrow = egui::vec2(700.0, 800.0);
        let mut screen = selected(wide, WebShell::default());
        // The sidebar's row is the first; Decisions names the thread again under its approval.
        screen
            .harness
            .get_all_by_label("Fix login redirect")
            .next()
            .expect("the sidebar's row")
            .click_secondary();
        screen.harness.run();
        screen.settle();
        screen.harness.get_by_label_contains("Rename…").click();
        screen.harness.run();
        assert_eq!(dom.focused().as_deref(), Some("thread-rename"));
        dom.set_value("thread-rename", "My rename draft");
        let requested = || {
            dom.focus_requests()
                .iter()
                .filter(|key| key.as_str() == "thread-rename")
                .count()
        };
        let before = requested();

        screen.harness.set_size(narrow);
        screen.harness.run();
        assert!(!dom.is_visible("thread-rename"));
        dom.type_text("composer", "hello");
        screen.harness.run();
        screen.harness.set_size(wide);
        screen.harness.run();

        assert_eq!(requested(), before);
        assert_eq!(dom.focused().as_deref(), Some("composer"));
        assert_eq!(dom.value("thread-rename"), "My rename draft");
        assert_eq!(dom.value("composer"), "hello");
        assert!(renames(&mut screen).is_empty());
        dom.type_text("thread-rename", " finished");
        dom.press_submit("thread-rename");
        screen.harness.run();
        assert_eq!(
            renames(&mut screen),
            [("thr-1".to_owned(), "My rename draft finished".to_owned())]
        );
    }

    #[test]
    fn dock_rename_and_copy_use_the_summary_and_an_unedited_draft_cannot_overwrite_it() {
        let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
        let mut screen = web_screen(DESKTOP, WebShell::default());
        screen.settle();
        screen.harness.get_by_label("Fix login redirect").click();
        screen.settle();
        screen
            .harness
            .get_by_label("Refactor storage writer")
            .click();
        screen.settle();
        let rename_elsewhere = |screen: &Screen, title: &str| {
            let mut shared = screen.shared.lock().unwrap();
            if shared.cache.cursor().is_none() {
                shared.cache.at(EventCursor {
                    core_epoch: InstanceEpoch(1),
                    sequence: Sequence(0),
                });
            }
            let mut summary = shared.cache.threads["thr-1"].clone();
            summary.title = title.into();
            thread_changed(&mut shared, summary);
        };
        assert_eq!(
            screen
                .shared
                .lock()
                .unwrap()
                .features
                .workspace()
                .unwrap()
                .model()
                .details["thr-1"]
                .title,
            "Fix login redirect"
        );
        rename_elsewhere(&screen, "Name from another window");
        screen.harness.run();
        screen
            .harness
            .get_by_label("Name from another window")
            .click_secondary();
        screen.harness.run();
        screen
            .harness
            .get_by_label_contains("Copy thread title")
            .click();
        screen.harness.step();
        assert!(screen.harness.output().platform_output.commands.iter().any(|command| {
            matches!(command, egui::OutputCommand::CopyText(title) if title == "Name from another window")
        }));

        screen
            .harness
            .get_by_label("Name from another window")
            .click_secondary();
        screen.harness.run();
        screen.harness.get_by_label_contains("Rename…").click();
        screen.harness.run();
        assert_eq!(dom.value("thread-rename"), "Name from another window");

        rename_elsewhere(&screen, "Renamed again while editing");
        screen.harness.run();
        dom.press_submit("thread-rename");
        // The DOM input is hidden in the pass after it reports submit.
        screen.harness.step();
        screen.harness.run();
        assert!(renames(&mut screen).is_empty());
        assert!(!dom.is_visible("thread-rename"));
        screen.harness.get_by_label("Renamed again while editing");
    }
}

mod link_pr {
    use super::review_round_one::drain;
    use super::*;

    fn threads_of_evorch() -> Screen {
        let mut screen = web_screen(
            PHONE,
            WebShell::default().with_route(Route::Threads(ProjectId::new("proj-1").unwrap())),
        );
        screen.settle();
        screen.harness.run_steps(4);
        screen
    }

    fn menu_of(screen: &mut Screen, title: &str) {
        screen
            .harness
            .query_all_by_label_contains(title)
            .next()
            .unwrap_or_else(|| panic!("no row {title}"))
            .click_secondary();
        screen.harness.run_steps(3);
    }

    fn offered(screen: &Screen) -> bool {
        screen
            .harness
            .query_all_by_label_contains("Link PR…")
            .count()
            > 0
    }

    // Given: the threads of a project on a phone
    // Then: a thread's menu offers Link PR… while the pull request feature can link, and the menu
    //       of an archived thread, or one without that feature (not connected), does not
    #[test]
    fn link_pr_is_offered_where_the_desktop_offers_it() {
        let mut screen = threads_of_evorch();
        menu_of(&mut screen, "Migrate the lane table");
        assert!(offered(&screen), "no Link PR… in the menu of a thread");

        let mut archived = threads_of_evorch();
        archived
            .harness
            .get_by_label_contains("Archived (1)")
            .click();
        archived.harness.run_steps(4);
        menu_of(&mut archived, "Old storage spike");
        assert!(
            archived
                .harness
                .query_all_by_label_contains("Restore")
                .count()
                > 0
        );
        assert!(
            !offered(&archived),
            "Link PR… in the menu of an archived thread"
        );

        let mut off = threads_of_evorch();
        off.shared.lock().unwrap().connected = false;
        off.harness.run_steps(4);
        menu_of(&mut off, "Migrate the lane table");
        assert!(
            off.harness
                .query_all_by_label_contains("Copy thread ID")
                .count()
                > 0,
            "the menu did not open"
        );
        assert!(!offered(&off), "Link PR… without the pull request feature");
    }

    // Given: the menu of a thread that is not the one selected
    // When: Link PR… is pressed
    // Then: the screen is that thread's pull request screen (address, title, selection), its
    //       dialog shows, the thread is read for the link, and the address is typed in the sheet
    #[test]
    fn link_pr_opens_the_dialog_on_the_pull_request_screen_of_that_thread() {
        let mut screen = threads_of_evorch();
        menu_of(&mut screen, "Migrate the lane table");
        screen.harness.get_by_label_contains("Link PR…").click();
        screen.harness.run_steps(6);
        assert_eq!(
            screen.harness.state_mut().take_web_hash().as_deref(),
            Some("#/t/thr-7/pull-requests")
        );
        assert_eq!(
            screen
                .harness
                .state()
                .selected
                .as_ref()
                .map(ThreadId::as_str),
            Some("thr-7")
        );
        assert!(
            screen
                .harness
                .query_all_by_label_contains("Migrate the lane table")
                .count()
                > 0
        );
        assert!(
            screen
                .harness
                .query_all_by_label("Link pull request")
                .count()
                > 0
        );
        let reads: Vec<String> = drain(&mut screen)
            .iter()
            .filter_map(|action| match action {
                Action::Feature(FeatureAction {
                    feature: FeatureId::PullRequests,
                    request,
                    ..
                }) => Some(format!("{request:?}")),
                _ => None,
            })
            .collect();
        assert!(
            reads.iter().any(|read| read.contains("thr-7")),
            "no read of the thread: {reads:?}"
        );
        assert!(
            !reads.iter().any(|read| read.contains("thr-1")),
            "a read of another thread: {reads:?}"
        );
        screen.capture("web-phone-link-pr");

        assert_eq!(
            screen
                .harness
                .query_all_by_role(egui::accesskit::Role::TextInput)
                .count(),
            0,
            "the dialog holds a text edit"
        );
        screen
            .harness
            .get_by_label_contains("https://github.com/owner/repo/pull/123")
            .click();
        screen.harness.run_steps(4);
        screen
            .harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text("https://github.com/acme/app/pull/7");
        screen.harness.run_steps(2);
        screen.capture("web-phone-link-pr-sheet");
        screen.harness.get_by_label("Done").click();
        screen.harness.run_steps(4);
        screen
            .harness
            .get_by_label("https://github.com/acme/app/pull/7");
        screen.capture("web-phone-link-pr-filled");
    }
}
mod decisions_points;
mod input;
mod live;

// Given: a lane on a phone, its details folded so that the conversation's own More row is out of
//        sight, a run that works and words typed in the composer
// When: Stop run is chosen in the top bar's More list
// Then: one StopChat reaches the core and the draft is as it was
#[test]
fn the_top_bars_more_list_stops_the_run_and_keeps_the_draft() {
    use workbench_protocol::namespaces::ExecutionCommand;

    let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    let mut screen = web_screen_from(PHONE, web, |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        shared.cache.runs.get_mut("run-1").unwrap().phase = RunPhase::Running;
    });
    screen.settle();
    dom.type_text("composer", "keep these words");
    screen.harness.run_steps(2);
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Stop run").click();
    let sent = screen.settle();
    assert_eq!(
        commands(&sent)
            .iter()
            .filter(|command| matches!(command, Command::Execution(ExecutionCommand::StopChat(_))))
            .count(),
        1
    );
    assert_eq!(dom.value("composer"), "keep these words");
}

// Given: Stop run in the top bar's More list, drawn for the execution exec-1 of a root that failed
//        after an automatic restart, and the pointer went down on it
// When: another execution failed (the same words on the item), then the pointer is released
// Then: nothing is sent; a fresh press sends the StopChat of exec-2
#[test]
fn the_top_bars_stop_run_is_bound_to_the_execution_it_was_drawn_for() {
    use workbench_protocol::{commands::ObservedStop, namespaces::ExecutionCommand};

    let set_execution = |screen: &mut Screen, execution: &str| {
        let mut shared = screen.shared.lock().unwrap();
        shared
            .cache
            .runs
            .get_mut("run-1")
            .unwrap()
            .automatic_wake_failure = Some(RunId::new(execution).unwrap());
    };
    let web = WebShell::default()
        .with_coarse_pointer(true)
        .with_route(Route::Conversation(ThreadId::new("thr-1").unwrap()));
    let mut screen = web_screen_from(PHONE, web, |shared| {
        shared.cache.threads.get_mut("thr-1").unwrap().lane = true;
        shared.cache.questions.clear();
        shared.cache.approvals.clear();
        let run = shared.cache.runs.get_mut("run-1").unwrap();
        run.phase = RunPhase::Failed;
        run.automatic_wake_failure = Some(RunId::new("exec-1").unwrap());
    });
    screen.settle();
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);
    let at = screen.harness.get_by_label("Stop run").rect().center();
    screen.harness.event(egui::Event::PointerMoved(at));
    screen.harness.run_steps(2);
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    screen.harness.event(button(true));
    screen.harness.run_steps(1);
    set_execution(&mut screen, "exec-2");
    screen.harness.run_steps(2);
    screen.harness.event(button(false));
    let sent = screen.settle();
    assert!(commands(&sent).is_empty(), "{:?}", commands(&sent));

    // The release closes the list as any click inside it does; a fresh press needs it open again.
    screen.harness.run_steps(3);
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Stop run").click();
    let sent = screen.settle();
    let commands = commands(&sent);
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

// Given: the threads of a project on a phone; one root failed after an automatic restart, another
//        failed plainly
// Then: only the first row says "Failed · restarted automatically"; the plain failure is drawn as before.
//       So does the row of a thread whose subagents still work (its summary says Running), as the
//       sidebar does.
#[test]
fn the_narrow_list_marks_only_a_failure_after_an_automatic_restart() {
    use egui_kittest::kittest::NodeT;
    use workbench_protocol::views::ThreadState;
    for state in [ThreadState::Idle, ThreadState::Running] {
        let mut screen = web_screen_from(
            PHONE,
            WebShell::default().with_route(Route::Threads(ProjectId::new("proj-1").unwrap())),
            |shared| {
                shared.cache.approvals.clear();
                shared.cache.questions.clear();
                shared.cache.threads.get_mut("thr-1").unwrap().state = state;
                let run = shared.cache.runs.get_mut("run-1").unwrap();
                run.phase = RunPhase::Failed;
                run.automatic_wake_failure =
                    Some(workbench_protocol::ids::RunId::new("exec-1").unwrap());
            },
        );
        screen.settle();
        screen.harness.run_steps(4);
        screen
            .harness
            .get_by_label("Fix login redirect, Failed · restarted automatically");
        assert!(
            screen
                .harness
                .query_all_by_label_contains("restarted automatically")
                .count()
                > 0,
            "{state:?}"
        );
        let plain = screen
            .harness
            .query_all_by_label_contains("Migrate the lane table")
            .next()
            .expect("the row of the plain failure");
        assert!(
            !plain
                .accesskit_node()
                .label()
                .unwrap_or_default()
                .contains("restarted"),
            "{state:?}: {:?}",
            plain.accesskit_node().label()
        );
    }
}

// Given: a phone and a desktop width, with the reason the core refused a Stop kept for the banner
// When: the banner's Dismiss is pressed on the phone
// Then: the phone shows the reason and Dismiss, which clears it; the desktop has no banner (its
//       footer says the reason)
#[test]
fn the_phone_says_why_a_stop_was_refused_until_it_is_dismissed() {
    const REASON: &str = "The conversation changed before Stop was pressed";
    let mut screen = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Conversation(ThreadId::new("thr-1").unwrap())),
        |shared| shared.stop_notice = Some(REASON.into()),
    );
    screen.settle();
    screen.harness.get_by_label_contains(REASON);
    screen.harness.get_by_label("Dismiss").click();
    screen.harness.run_steps(3);
    assert!(screen.shared.lock().unwrap().stop_notice.is_none());
    assert!(screen.harness.query_by_label_contains(REASON).is_none());

    let mut screen = web_screen_from(DESKTOP, WebShell::default(), |shared| {
        shared.stop_notice = Some(REASON.into());
    });
    screen.settle();
    assert!(screen.harness.query_by_label("Dismiss").is_none());
}

// Given: a phone on Decisions, which keeps the thread selected on an earlier screen, whose run works
// When: the top bar's More list is opened
// Then: it has no Stop run: the thread is not on the screen
#[test]
fn the_decisions_more_list_does_not_stop_the_thread_kept_from_before() {
    let dom = crate::core_client::web_shell::dom::fake::FakeDom::installed();
    let mut screen = web_screen_from(
        PHONE,
        WebShell::default().with_route(Route::Decisions),
        |shared| {
            shared.cache.runs.get_mut("run-1").unwrap().phase = RunPhase::Running;
        },
    );
    screen.settle();
    screen.harness.state_mut().selected = Some(ThreadId::new("thr-1").unwrap());
    screen.settle();
    assert!(
        dom.visible_buttons()
            .iter()
            .all(|key| key != "composer-send")
    );
    screen.harness.get_by_label("More").click();
    screen.harness.run_steps(3);
    // The kept thread's panes are still offered, which is why a Stop run could have been.
    screen.harness.get_by_label_contains("Agent context");
    assert!(screen.harness.query_by_label("Stop run").is_none());
    assert!(commands(&screen.settle()).is_empty());
}
