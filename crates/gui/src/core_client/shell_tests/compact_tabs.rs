//! The compact tabs of the two right-hand columns: how large they are to press, how they
//! close (their menu's Close or Shift+click, never a ×) and what their tooltip says.
use super::*;
use crate::theme::tokens::{INTERACT_MIN_WIDTH, SP_2};

const EXECUTION: CoreTab = CoreTab::Feature(FeatureId::Execution);
const ARTIFACTS: CoreTab = CoreTab::Feature(FeatureId::Artifacts);
const PULL_REQUESTS: CoreTab = CoreTab::Feature(FeatureId::PullRequests);
const BROWSER: CoreTab = CoreTab::Feature(FeatureId::Browser);

fn default_screen() -> Screen {
    let [width, height] = crate::window::DEFAULT_INNER_SIZE;
    let mut screen = screen(egui::vec2(width, height));
    screen.settle();
    screen.harness.run_steps(3);
    screen
}

fn is_open(screen: &Screen, tab: CoreTab) -> bool {
    screen.harness.state().dock.find_tab(&tab).is_some()
}

// Given: the default layout
// When: the right-hand bottom leaf is read, and the View tab is focused
// Then: Artifacts, Pull requests and Browser are there in that order with Artifacts in front,
//       the conversation's leaf holds the Conversation and Lanes, and Browser comes to the front
//       of the right-hand leaf, not the conversation's
#[test]
fn the_browser_is_a_tab_of_the_right_hand_bottom_leaf() {
    let mut screen = default_screen();
    let dock = &screen.harness.state().dock;
    let leaf_of = |tab: CoreTab| {
        let path = dock.find_tab(&tab).expect("the tab is in the dock");
        dock.leaf(path.node_path()).unwrap().tabs.clone()
    };
    assert_eq!(leaf_of(BROWSER), [ARTIFACTS, PULL_REQUESTS, BROWSER]);
    assert_eq!(
        leaf_of(CoreTab::Conversation),
        [CoreTab::Conversation, CoreTab::Feature(FeatureId::Lanes)]
    );
    assert_eq!(screen.front_of_leaf(BROWSER), ARTIFACTS);

    shell::focus(&mut screen.harness.state_mut().dock, BROWSER);
    screen.harness.run_steps(2);
    assert_eq!(screen.front_of_leaf(BROWSER), BROWSER);
    assert_eq!(
        screen.front_of_leaf(CoreTab::Conversation),
        CoreTab::Conversation
    );
}

// Given: the default layout, in front of each right-hand leaf its first tab
// When: the tabs behind are measured
// Then: each is 40 wide and 24 tall to press, whatever it shows, and the tabs of a leaf are 8
//       apart; no tab of either leaf draws a ×
#[test]
fn background_tabs_are_forty_wide_eight_apart_and_have_no_close_button() {
    let mut screen = default_screen();
    screen.capture("tabs-default");
    let rect = |name: &str| screen.harness.get_by_label(name).rect();
    for (leaf, names) in [
        ("top", ["Shell jobs tab", "Working note tab"]),
        ("bottom", ["Pull requests tab", "View tab"]),
    ] {
        let [first, second] = names.map(rect);
        for (name, rect) in names.iter().zip([first, second]) {
            assert_eq!(
                rect.size(),
                egui::vec2(INTERACT_MIN_WIDTH, 24.0),
                "{leaf}: {name}"
            );
        }
        assert_eq!(second.left() - first.right(), SP_2, "{leaf}");
    }
    // The other tabs keep theirs: the × is the dock's own, so it is not on the right.
    let closes: Vec<_> = screen
        .harness
        .get_all_by_label("Close tab")
        .map(|node| node.rect())
        .collect();
    assert!(!closes.is_empty(), "the other tabs still have a ×");
    let dock = &screen.harness.state().dock;
    for tab in [EXECUTION, ARTIFACTS] {
        let path = dock.find_tab(&tab).unwrap();
        let leaf = dock.leaf(path.node_path()).unwrap().rect;
        assert!(
            closes.iter().all(|close| !leaf.intersects(*close)),
            "a × in the leaf of {tab:?}"
        );
    }
}

// Given: the default layout
// When: the menu of a tab behind the front one, and of the front one, is opened and Close chosen
// Then: that tab is gone, in both columns, and the tab that was in front stays in front
#[test]
fn the_menu_of_a_compact_tab_closes_it_without_changing_the_front() {
    let mut screen = default_screen();
    for (name, tab, leaf_front) in [
        ("View tab", BROWSER, ARTIFACTS),
        ("Working note tab", CoreTab::WorkingNote, EXECUTION),
    ] {
        screen.harness.get_by_label(name).click_secondary();
        screen.harness.run_steps(2);
        screen.harness.get_by_label("Close").click();
        screen.harness.run_steps(3);
        assert!(!is_open(&screen, tab), "{name} stayed open");
        assert_eq!(screen.front_of_leaf(leaf_front), leaf_front, "{name}");
    }

    screen
        .harness
        .get_by_label("Artifacts tab")
        .click_secondary();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Close").click();
    screen.harness.run_steps(3);
    assert!(!is_open(&screen, ARTIFACTS), "the front tab closes too");
    assert!(is_open(&screen, PULL_REQUESTS));
}

// Given: the default layout, the focused leaf noted
// When: a tab behind the front one of each leaf is pressed with Shift held
// Then: it closes at once, the front tab and the focused leaf are as they were, and no tab is
//       being dragged
#[test]
fn shift_click_closes_a_tab_without_bringing_it_forward_or_dragging_it() {
    let mut screen = default_screen();
    let focused = screen.harness.state().dock.focused_leaf();
    for (name, tab, front) in [
        ("View tab", BROWSER, ARTIFACTS),
        ("Working note tab", CoreTab::WorkingNote, EXECUTION),
        // Not compact: its × is the dock's own and Shift+click closes it as well.
        ("Diff tab", CoreTab::Diff, CoreTab::Notifications),
    ] {
        screen
            .harness
            .get_by_label(name)
            .click_modifiers(egui::Modifiers::SHIFT);
        screen.harness.run_steps(3);
        assert!(!is_open(&screen, tab), "{name} stayed open");
        assert_eq!(screen.front_of_leaf(front), front, "{name}");
        assert!(screen.harness.ctx.dragged_id().is_none(), "{name}");
        if focused.is_some() {
            assert_eq!(
                screen.harness.state().dock.focused_leaf(),
                focused,
                "{name}"
            );
        }
    }
}

// Given: the default layout
// When: a background tab is pressed without Shift, and the front tab with Shift
// Then: the first comes to the front and stays; the second closes
#[test]
fn a_plain_click_still_brings_a_tab_forward_and_shift_click_closes_the_front_one() {
    let mut screen = default_screen();
    screen.harness.get_by_label("View tab").click();
    screen.harness.run_steps(3);
    assert_eq!(screen.front_of_leaf(BROWSER), BROWSER);
    assert!(is_open(&screen, PULL_REQUESTS));

    screen
        .harness
        .get_by_label("View tab")
        .click_modifiers(egui::Modifiers::SHIFT);
    screen.harness.run_steps(3);
    assert!(!is_open(&screen, BROWSER));
    assert!(is_open(&screen, ARTIFACTS));
}

// Given: the default layout
// When: a compact tab, a tab with a ×, and the Conversation tab are hovered
// Then: the compact tab says its name and that Shift+click closes it, the second the latter
//       only, and the Conversation, which cannot be closed, neither
#[test]
fn the_tooltip_of_a_closable_tab_says_shift_click_closes_it() {
    let mut screen = default_screen();
    screen.harness.ctx.all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    let hint = "Shift+Click to close";

    screen.harness.get_by_label("Pull requests tab").hover();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Pull requests");
    screen.harness.get_by_label(hint);
    screen.capture("tabs-tooltip");

    screen.harness.get_by_label("Diff tab").hover();
    screen.harness.run_steps(5);
    screen.harness.get_by_label(hint);

    screen.harness.get_by_label("Conversation tab").hover();
    screen.harness.run_steps(5);
    assert!(screen.harness.query_by_label(hint).is_none());
}
