//! Folding the outer columns of the dock to a rail, and the peek over the dock.
use super::*;
use crate::core_client::persistence::{self, ClientStateStore};
use crate::core_client::side_panes::Side;
use egui::Key;
use egui_kittest::kittest::NodeT;

/// Hides the column of an edge: the left one with the button at the end of its top tab bar, the
/// right one with the footer's.
fn fold(screen: &mut Screen, side: &str) {
    let label = match side {
        "left" => "Hide left panels".to_owned(),
        side => format!("Toggle {side} panels"),
    };
    screen.harness.get_by_label(&label).click();
    screen.harness.run_steps(3);
}

fn drawn(screen: &Screen, label: &str) -> bool {
    screen.harness.query_by_label(label).is_some()
}

fn folded(screen: &Screen, side: Side) -> bool {
    screen.harness.state().side.is_folded(side)
}

fn open_peek(screen: &mut Screen, icon: &str, tab_label: &str) {
    screen.harness.get_by_label(icon).hover();
    for _ in 0..6 {
        screen.harness.step();
        if drawn(screen, tab_label) {
            return;
        }
    }
    panic!("the peek did not open on {icon}");
}

fn away(screen: &mut Screen) {
    screen.harness.hover_at(egui::pos2(700.0, 450.0));
}

fn started() -> Screen {
    let mut screen = screen(egui::vec2(1440.0, 900.0));
    screen.settle();
    screen.harness.run_steps(4);
    screen
}

// Given: the default window
// When: the footer button of the left edge is pressed
// Then: the column's tabs are gone from the dock and a rail with an icon for each stands
//       at the edge; pressing the rail's button brings the column back where it was
#[test]
fn the_left_column_is_folded_to_a_rail_and_shown_again() {
    let mut screen = started();
    assert!(drawn(&screen, "Projects tab") && !drawn(&screen, "Show left panels"));
    screen.capture("1-before-fold");

    fold(&mut screen, "left");

    assert!(folded(&screen, Side::Left));
    assert!(drawn(&screen, "Show left panels"));
    assert!(!drawn(&screen, "Projects tab") && !drawn(&screen, "Notifications tab"));
    for icon in ["Projects", "Notifications", "Diff", "Lanes"] {
        assert!(drawn(&screen, icon), "{icon} has an icon on the rail");
    }
    assert!(drawn(&screen, "Conversation tab"));
    assert!(drawn(&screen, "Hide right panels"));
    screen.capture("2-folded");

    screen.harness.get_by_label("Show left panels").click();
    screen.harness.run_steps(3);

    assert!(!folded(&screen, Side::Left));
    assert!(drawn(&screen, "Projects tab") && !drawn(&screen, "Show left panels"));
}

// Given: the left column folded
// When: the pointer rests on a rail icon, then goes away
// Then: the peek opens once 300 ms have passed (not after 250), and closes once 400 ms
//       have passed off the rail and the peek (not after 250)
#[test]
fn a_peek_opens_after_300_ms_on_an_icon_and_closes_400_ms_after_leaving() {
    let mut screen = started();
    fold(&mut screen, "left");

    screen.harness.get_by_label("Projects").hover();
    // egui 0.38 takes the pointer in one frame later; that frame is not time on the icon.
    screen.harness.step();
    screen.harness.step();
    screen.harness.step();
    assert!(
        !drawn(&screen, "Projects tab"),
        "250 ms on the icon is not enough"
    );
    screen.harness.step();
    assert!(
        drawn(&screen, "Projects tab"),
        "500 ms on the icon opens the peek"
    );
    assert!(
        folded(&screen, Side::Left),
        "a peek does not unfold the column"
    );
    screen.harness.step();
    screen.capture("3-peek");

    away(&mut screen);
    screen.harness.step();
    screen.harness.step();
    assert!(drawn(&screen, "Projects tab"), "250 ms away is not enough");
    screen.harness.step();
    assert!(
        !drawn(&screen, "Projects tab"),
        "500 ms away closes the peek"
    );
}

// Given: a peek open
// When: Esc is pressed
// Then: it closes at once
#[test]
fn escape_closes_a_peek() {
    let mut screen = started();
    fold(&mut screen, "left");
    open_peek(&mut screen, "Projects", "Projects tab");

    screen.harness.key_press(Key::Escape);
    screen.harness.run_steps(2);

    assert!(!drawn(&screen, "Projects tab"));
}

// Given: a peek open
// When: a tab in it is clicked and the pointer goes away
// Then: it stays open however long; a click outside closes it
#[test]
fn a_click_inside_a_peek_keeps_it_open_until_a_click_outside() {
    let mut screen = started();
    fold(&mut screen, "left");
    open_peek(&mut screen, "Projects", "Projects tab");

    screen.harness.get_by_label("Projects tab").click();
    away(&mut screen);
    screen.harness.run_steps(6);
    assert!(drawn(&screen, "Projects tab"), "held open");
    assert_eq!(
        screen.harness.state().side.peek_state(Side::Left),
        Some(true)
    );

    screen.harness.get_by_label("Agents tab").click();
    screen.harness.run_steps(2);
    assert!(!drawn(&screen, "Projects tab"), "a click outside closes it");
}

// Given: a peek open
// When: its pin is pressed
// Then: the column is unfolded, and the dock draws it
#[test]
fn the_pin_of_a_peek_unfolds_the_column() {
    let mut screen = started();
    fold(&mut screen, "left");
    open_peek(&mut screen, "Diff", "Diff tab");

    screen.harness.get_by_label("Keep left panels open").click();
    screen.harness.run_steps(3);

    assert!(!folded(&screen, Side::Left));
    assert!(drawn(&screen, "Projects tab") && drawn(&screen, "Diff tab"));
}

// Given: the left column folded
// When: the Diff icon is clicked
// Then: the column is unfolded with the Diff tab in front
#[test]
fn clicking_an_icon_unfolds_the_column_with_that_tab_in_front() {
    let mut screen = started();
    fold(&mut screen, "left");

    screen.harness.get_by_label("Diff").click();
    screen.harness.run_steps(3);

    assert!(!folded(&screen, Side::Left));
    let dock = &screen.harness.state().dock;
    let path = dock.find_tab(&CoreTab::Diff).unwrap();
    let leaf = dock.leaf(path.node_path()).unwrap();
    assert_eq!(leaf.tabs[leaf.active.0], CoreTab::Diff);
}

// Given: both edges folded
// Then: each has its rail, and the buttons of both edges show the columns again
#[test]
fn both_edges_fold_and_unfold_from_the_footer() {
    let mut screen = started();
    fold(&mut screen, "left");
    fold(&mut screen, "right");
    assert!(drawn(&screen, "Show left panels") && drawn(&screen, "Show right panels"));
    assert!(!drawn(&screen, "Execution tab") && !drawn(&screen, "Agents tab"));
    screen.capture("4-both-folded");

    screen.harness.get_by_label("Toggle right panels").click();
    screen.harness.run_steps(3);
    screen.harness.get_by_label("Show left panels").click();
    screen.harness.run_steps(3);

    assert!(!folded(&screen, Side::Left) && !folded(&screen, Side::Right));
    assert!(drawn(&screen, "Projects tab") && drawn(&screen, "Agents tab"));
}

// Given: a dock whose left edge has no column of its own to fold (the conversation only)
// Then: the edge has no hide button, and the footer's button of the right edge is disabled
#[test]
fn an_edge_without_a_column_to_fold_cannot_be_pressed() {
    let mut screen = started();
    screen.harness.state_mut().dock = egui_dock::DockState::new(vec![CoreTab::Conversation]);
    screen.harness.run_steps(3);

    assert!(!drawn(&screen, "Hide left panels"));
    assert!(
        screen
            .harness
            .get_by_label("Toggle right panels")
            .accesskit_node()
            .is_disabled()
    );
}

// Given: the default window
// Then: the footer has a button for the right panels only; the left column is hidden by the
//       button at the end of its own top tab bar
#[test]
fn the_footer_has_no_button_for_the_left_column() {
    let mut screen = started();
    screen.capture("9-footer-without-left-toggle");

    assert!(!drawn(&screen, "Toggle left panels"));
    assert!(drawn(&screen, "Toggle right panels"));
    assert!(drawn(&screen, "Hide left panels"));
}

// Given: windows wide and narrow, with the hide button drawn at the end of the top tab bar of
//        the left column and of the right one
// Then: each button lies wholly inside its column, not over the separator or past the window
#[test]
fn the_hide_buttons_stay_inside_their_columns() {
    for width in [1440.0, 700.0] {
        let screen = screen_of_width(width);
        let dock = &screen.harness.state().dock;
        for (label, tab) in [
            ("Hide left panels", CoreTab::Projects),
            ("Hide right panels", CoreTab::ShellJobs),
        ] {
            let Some(button) = screen.harness.query_by_label(label) else {
                assert!(label.contains("right"), "{width}: {label} is drawn");
                continue;
            };
            let path = dock.find_tab(&tab).expect("the tab is in the dock");
            let column = dock.leaf(path.node_path()).expect("a leaf").rect;
            let button = button.rect();
            assert!(
                column.contains_rect(button),
                "{width}: {label} {button:?} is not inside {column:?}"
            );
        }
    }
}

// Given: the left column folded and the window closed and opened again on the same file
// Then: the rail is still there and the column is not in the dock
#[test]
fn a_folded_column_stays_folded_in_the_next_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    let mut screen = started();
    screen.harness.state_mut().store = Some(store.clone());
    screen.harness.state_mut().restore = None;
    fold(&mut screen, "left");
    screen.harness.state().save_state();

    let mut next = session::restored(ClientStateStore::in_config_dir(dir.path()), true);
    next.settle();
    next.harness.run_steps(4);

    assert!(folded(&next, Side::Left) && !folded(&next, Side::Right));
    assert!(drawn(&next, "Show left panels") && !drawn(&next, "Projects tab"));
    assert!(drawn(&next, "Agents tab"));
}

// Given: the left column folded and a tab of it asked for (as a notification's link does)
// Then: the column is shown with that tab
#[test]
fn opening_a_tab_of_a_folded_column_shows_the_column() {
    let mut screen = started();
    fold(&mut screen, "left");

    {
        let state = screen.harness.state_mut();
        state.side.reveal(&mut state.dock, CoreTab::Projects);
    }
    screen.harness.run_steps(3);

    assert!(!folded(&screen, Side::Left));
    assert!(drawn(&screen, "Projects tab"));
}

// Given: a window with the left column folded, restored with a layout in which the
//        folded-column section is broken
// Then: the window opens; the rest of the file (the selection) is still restored
#[test]
fn a_broken_folded_section_does_not_stop_the_rest_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(persistence::FILE_NAME);
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "version": persistence::VERSION,
            "layout": {
                "main": {"type": "tabs", "tabs": [
                    {"kind": "projects"}, {"kind": "conversation"}, {"kind": "notifications"}]},
                "collapsed": [{"side": "left"}, "nope", {"side": "right", "fraction": 7.0,
                    "root": {"type": "tabs", "tabs": [{"kind": "terminal"}]}}],
            },
            "selection": {"project": "proj-1", "thread": "thr-2"},
        }))
        .unwrap(),
    )
    .unwrap();

    let mut screen = session::restored(ClientStateStore::at(path), true);
    screen.settle();
    screen.harness.run_steps(4);

    assert!(!folded(&screen, Side::Left) && !folded(&screen, Side::Right));
    assert_eq!(
        screen.harness.state().selected,
        Some(ThreadId::new("thr-2").unwrap())
    );
    assert!(drawn(&screen, "Projects tab"));
}

// Given: a window so narrow that the dock is less than a peek is wide, and the left column
//        folded
// When: the pointer rests on a rail icon
// Then: the peek opens, as wide as the dock allows
#[test]
fn a_peek_opens_in_a_dock_narrower_than_a_peek() {
    let mut screen = screen(egui::vec2(260.0, 600.0));
    screen.settle();
    screen.harness.run_steps(4);
    {
        // The window is too narrow for the top hide button to have room beside the tabs.
        let state = screen.harness.state_mut();
        state.side.fold(&mut state.dock, Side::Left).unwrap();
    }
    screen.harness.run_steps(3);

    open_peek(&mut screen, "Projects", "Projects tab");
    screen.harness.run_steps(2);
    screen.capture("6-narrow-peek");

    assert!(folded(&screen, Side::Left));
}

// Given: the left column folded, and the Terminal already open in the centre
// When: the Terminal is opened from ⚙ → Panels
// Then: the Terminal is brought forward and the left column stays folded
#[test]
fn opening_a_tab_that_is_in_the_dock_leaves_the_folded_columns_alone() {
    let mut screen = started();
    fold(&mut screen, "left");

    screen.open_panel("Terminal");

    assert!(folded(&screen, Side::Left));
    assert!(drawn(&screen, "Terminal tab"));
}

// Given: the right column with so many tabs in its top bar that they reach its end
// When: the window is drawn
// Then: the bar has no hide button over its tabs; the footer's button still hides the column
#[test]
fn the_hide_button_keeps_off_the_tabs() {
    let mut screen = started();
    assert!(drawn(&screen, "Hide right panels"));
    {
        let dock = &mut screen.harness.state_mut().dock;
        for tab in [CoreTab::Plan, CoreTab::Questions, CoreTab::Context] {
            shell::place_beside(dock, tab, CoreTab::Feature(FeatureId::Execution));
        }
    }
    screen.harness.run_steps(3);

    assert!(!drawn(&screen, "Hide right panels"));
    screen.capture("5-full-tab-bar");
    assert!(drawn(&screen, "Toggle right panels"));
    fold(&mut screen, "right");
    assert!(folded(&screen, Side::Right));
}

// Given: the left column folded and its peek open
// Then: the peek's pin and label sit in a strip above the tabs, over none of them
#[test]
fn the_pin_of_a_peek_does_not_cover_a_tab() {
    let mut screen = started();
    fold(&mut screen, "left");
    open_peek(&mut screen, "Projects", "Projects tab");
    screen.harness.run_steps(2);

    let pin = screen.harness.get_by_label("Keep left panels open").rect();
    let tab = screen.harness.get_by_label("Projects tab").rect();
    assert!(!pin.intersects(tab), "{pin:?} over {tab:?}");
    assert!(pin.bottom() <= tab.top() + 1.0, "{pin:?} above {tab:?}");
}

fn screen_of_width(width: f32) -> Screen {
    let mut screen = screen(egui::vec2(width, 800.0));
    screen.settle();
    screen.harness.run_steps(4);
    screen
}

/// Gives the sidebar and the right column these shares of the whole width, as dragging the
/// separators would.
fn set_widths(screen: &mut Screen, left: f32, right: f32) {
    use egui_dock::{Node, NodeIndex, NodePath, SurfaceIndex};
    let dock = &mut screen.harness.state_mut().dock;
    let root = NodePath::new(SurfaceIndex::main(), NodeIndex::root());
    let Ok(Node::Horizontal(split)) = dock.node_mut(root) else {
        panic!("the default layout is a row");
    };
    split.fraction = left;
    let inner = crate::dock::child_path(root, false);
    let Ok(Node::Horizontal(split)) = dock.node_mut(inner) else {
        panic!("the right column is in a row of its own");
    };
    split.fraction = 1.0 - right / (1.0 - left);
    screen.harness.run_steps(3);
}

/// The width in points of the leaves of the sidebar, the conversation and the shell jobs.
fn leaf_widths(screen: &Screen) -> [f32; 3] {
    let dock = &screen.harness.state().dock;
    [CoreTab::Projects, CoreTab::Conversation, CoreTab::ShellJobs].map(|tab| {
        let path = dock.find_tab(&tab).expect("the tab is in the dock");
        dock.leaf(path.node_path()).expect("a leaf").rect.width()
    })
}

fn open_rail(screen: &mut Screen, side: &str) {
    screen
        .harness
        .get_by_label(&format!("Show {side} panels"))
        .click();
    screen.harness.run_steps(3);
}

// Given: windows 1440 and 850 points wide, and a layout dragged to the sidebar and the
//        right column having 24/25, 24/55, 24/50 and (when it leaves the centre under the
//        175pt egui_dock keeps) 24/58 of the width
// When: both columns are hidden and shown again through the rails, one at a time, in all
//       four orders
// Then: every order ends with the same widths, and those that need no clamping end with the
//       widths the layout had
#[test]
fn the_rails_give_back_the_same_widths_in_any_order() {
    let sides = [["left", "right"], ["right", "left"]];
    for (width, left, right, kept) in [
        (1440.0, 0.24, 0.25, true),
        (1440.0, 0.24, 0.55, true),
        (850.0, 0.24, 0.50, true),
        (850.0, 0.24, 0.58, false),
    ] {
        let mut ends: Vec<[f32; 3]> = Vec::new();
        for fold in sides {
            for unfold in sides {
                let mut screen = screen_of_width(width);
                set_widths(&mut screen, left, right);
                let before = leaf_widths(&screen);
                for side in fold {
                    super::side_panes::fold(&mut screen, side);
                }
                for side in unfold {
                    open_rail(&mut screen, side);
                }
                let after = leaf_widths(&screen);
                if fold == sides[1] && unfold == sides[0] {
                    screen.capture(&format!("7-rails-{width}-{right}"));
                }
                if kept {
                    for (after, before) in after.iter().zip(before) {
                        assert!(
                            (after - before).abs() < 3.0,
                            "{width} {left}/{right} {fold:?} {unfold:?}: {after:?} vs {before:?}"
                        );
                    }
                }
                ends.push(after);
            }
        }
        for end in &ends {
            for (end, first) in end.iter().zip(ends[0]) {
                assert!(
                    (end - first).abs() < 3.0,
                    "{width} {left}/{right}: {ends:?}"
                );
            }
        }
    }
}

/// The sidebar's leaf and its right edge, where the separator of the left column is.
fn sidebar_edge(screen: &Screen) -> (egui::Rect, f32) {
    let dock = &screen.harness.state().dock;
    let path = dock
        .find_tab(&CoreTab::Projects)
        .expect("the sidebar is in the dock");
    let rect = dock.leaf(path.node_path()).expect("a leaf").rect;
    (rect, rect.right() + 0.5)
}

/// Presses at (`from`, 300) and moves the pointer to each of `to` in turn, still pressed.
fn pull(screen: &mut Screen, from: f32, to: &[f32]) {
    let y = 300.0;
    screen.harness.hover_at(egui::pos2(from, y));
    screen.harness.run_steps(2);
    screen.harness.drag_at(egui::pos2(from, y));
    screen.harness.run_steps(2);
    pull_on(screen, to);
}

/// Moves the pointer on to each of `to` in turn, with the press held.
fn pull_on(screen: &mut Screen, to: &[f32]) {
    for x in to {
        screen.harness.hover_at(egui::pos2(*x, 300.0));
        screen.harness.run_steps(2);
    }
}

// Given: the left column at its widest default and the window wide
// When: its separator is pulled left to the narrowest the column can be, and on past it
// Then: the column is folded to the rail, as the hide button does it
#[test]
fn pulling_the_left_separator_past_the_narrowest_width_folds_the_column() {
    let mut screen = started();
    let (_, edge) = sidebar_edge(&screen);

    pull(&mut screen, edge, &[300.0, 200.0, 160.0, 120.0]);

    assert!(folded(&screen, Side::Left));
    assert!(drawn(&screen, "Show left panels") && !drawn(&screen, "Projects tab"));
    screen.capture("8-pulled-to-fold");
    screen.harness.drop_at(egui::pos2(120.0, 300.0));
    screen.harness.run_steps(3);
    assert!(folded(&screen, Side::Left), "letting go changes nothing");
    assert!(!folded(&screen, Side::Right));
}

// Given: the same window
// When: the separator is pulled left only until the column is as narrow as it can be
// Then: the column is folded as soon as it reaches that width, not after a further pull
#[test]
fn pulling_the_left_separator_to_the_narrowest_width_folds_the_column() {
    let mut screen = started();
    let (rect, edge) = sidebar_edge(&screen);

    pull(&mut screen, edge, &[300.0, 200.0]);
    assert!(!folded(&screen, Side::Left), "wider than the narrowest");
    pull_on(&mut screen, &[rect.left() + 175.0]);

    assert!(folded(&screen, Side::Left));
    assert!(!folded(&screen, Side::Right));
}

// Given: the same window
// When: the separator is pulled left but stops a little wider than the narrowest width
// Then: the column stays open at the width it was pulled to
#[test]
fn pulling_the_left_separator_short_of_the_narrowest_width_keeps_the_column() {
    let mut screen = started();
    let (rect, edge) = sidebar_edge(&screen);

    pull(&mut screen, edge, &[300.0, 200.0, rect.left() + 200.0]);

    assert!(!folded(&screen, Side::Left));
    let (rect, _) = sidebar_edge(&screen);
    assert!((rect.width() - 200.0).abs() <= 1.0, "{rect:?}");
    screen.harness.drop_at(egui::pos2(rect.right(), 300.0));
    screen.harness.run_steps(2);
    assert!(!folded(&screen, Side::Left));
}

// Given: the same window
// When: the pointer takes hold of the separator at the inner end of its drawn area, at the outer
//       end of it, and a little past it where egui still gives the pointer the separator, then
//       pulls left to the narrowest width
// Then: the separator moves with it and the column is folded, wherever it was taken hold of
#[test]
fn the_left_separator_folds_the_column_wherever_it_is_taken_hold_of() {
    for offset in [-2.5, 3.5, 6.0] {
        let mut screen = started();
        let (rect, _) = sidebar_edge(&screen);
        let from = rect.right() + offset;

        pull(&mut screen, from, &[from - 60.0]);
        let (pulled, _) = sidebar_edge(&screen);
        assert!(
            pulled.width() < rect.width() - 30.0,
            "{offset}: the separator moved: {rect:?} then {pulled:?}"
        );
        pull_on(&mut screen, &[200.0, 120.0]);

        assert!(folded(&screen, Side::Left), "{offset}: folded");
    }
}

// Given: the same window
// When: the pointer is pressed on the conversation, well off the separator, and pulled left past
//       the column's narrowest width
// Then: neither the column's width nor its fold changes
#[test]
fn a_press_away_from_the_separator_does_not_fold_the_column() {
    let mut screen = started();
    let (rect, _) = sidebar_edge(&screen);

    pull(&mut screen, rect.right() + 40.0, &[300.0, 200.0, 120.0]);

    assert!(!folded(&screen, Side::Left));
    let (after, _) = sidebar_edge(&screen);
    assert_eq!(after.width(), rect.width());
}

// Given: the left column's top tab bar with more tabs than fit in it, so that they reach the end
//        of the bar
// Then: the hide button is still drawn at the end of the bar, inside the column, and pressing
//       it folds the column (nothing else of the left column does)
#[test]
fn the_left_hide_button_stays_when_the_tabs_overflow_the_bar() {
    let mut screen = screen_of_width(900.0);
    {
        let state = screen.harness.state_mut();
        let projects = state
            .dock
            .find_tab(&CoreTab::Projects)
            .expect("the sidebar is in the dock");
        state
            .dock
            .set_focused_node_and_surface(projects.node_path());
        for tab in [
            CoreTab::Questions,
            CoreTab::Plan,
            CoreTab::Context,
            CoreTab::Discord,
            CoreTab::Inbox,
        ] {
            state.dock.push_to_focused_leaf(tab);
        }
    }
    screen.harness.run_steps(4);

    let (column, _) = sidebar_edge(&screen);
    let button = screen.harness.get_by_label("Hide left panels").rect();
    let last_tab = screen.harness.get_by_label_contains("Inbox").rect();
    assert!(
        last_tab.right() > button.left(),
        "the tabs reach the button: {last_tab:?} {button:?}"
    );
    assert!(column.contains_rect(button), "{button:?} in {column:?}");
    screen.capture("10-tabs-overflow-the-left-bar");

    screen.harness.get_by_label("Hide left panels").click();
    screen.harness.run_steps(3);

    assert!(folded(&screen, Side::Left));
}

// Given: the same window
// When: a drag begins inside the left column (not on its separator) and ends at its edge
// Then: the column is not folded
#[test]
fn a_drag_that_begins_inside_the_left_column_does_not_fold_it() {
    let mut screen = started();

    pull(&mut screen, 120.0, &[100.0, 60.0, 20.0]);
    screen.harness.drop_at(egui::pos2(20.0, 300.0));
    screen.harness.run_steps(2);

    assert!(!folded(&screen, Side::Left));
}
