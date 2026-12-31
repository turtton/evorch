use egui_dock::{DockState, NodeIndex};

use super::{Side, SidePanes, Stashed, Unavailable};
use crate::core_client::features::FeatureId;
use crate::core_client::persistence::{SavedNode, SplitDirection, node_of};
use crate::core_client::shell::{self, CoreTab};

fn layout(dock: &DockState<CoreTab>) -> SavedNode<CoreTab> {
    node_of(dock.main_surface(), NodeIndex::root()).expect("the dock holds tabs")
}

/// Each leaf's tabs with its share of the width and of the height: what the person sees of
/// the layout, which two trees of different shape can have in common.
fn shares(
    node: &SavedNode<CoreTab>,
    width: f32,
    height: f32,
    out: &mut Vec<(Vec<CoreTab>, f32, f32)>,
) {
    match node {
        SavedNode::Split {
            direction,
            fraction,
            first,
            second,
        } => {
            let (w1, h1, w2, h2) = match direction {
                SplitDirection::Horizontal => {
                    (width * fraction, height, width * (1.0 - fraction), height)
                }
                SplitDirection::Vertical => {
                    (width, height * fraction, width, height * (1.0 - fraction))
                }
            };
            shares(first, w1, h1, out);
            shares(second, w2, h2, out);
        }
        SavedNode::Tabs { tabs, .. } => out.push((tabs.clone(), width, height)),
    }
}

fn leaf_shares(dock: &DockState<CoreTab>) -> Vec<(Vec<CoreTab>, f32, f32)> {
    let mut out = Vec::new();
    shares(&layout(dock), 1.0, 1.0, &mut out);
    out.sort_by_key(|(tabs, ..)| format!("{:?}", tabs[0]));
    out
}

fn assert_same_shares(a: &DockState<CoreTab>, b: &DockState<CoreTab>) {
    let (a, b) = (leaf_shares(a), leaf_shares(b));
    assert_eq!(a.len(), b.len());
    for ((tabs_a, w_a, h_a), (tabs_b, w_b, h_b)) in a.iter().zip(&b) {
        assert_eq!(tabs_a, tabs_b);
        assert!((w_a - w_b).abs() < 1e-4, "{tabs_a:?} width {w_a} vs {w_b}");
        assert!((h_a - h_b).abs() < 1e-4, "{tabs_a:?} height {h_a} vs {h_b}");
    }
}

// Given: the default dock
// When: the left column is folded, then unfolded
// Then: the column's tabs leave the dock for the folded column and come back, and the dock
//       is as it was, tab for tab and split for split
#[test]
fn the_left_column_goes_to_the_rail_and_comes_back_as_it_was() {
    let mut dock = shell::default_dock();
    let before = layout(&dock);
    let mut side = SidePanes::default();

    side.fold(&mut dock, Side::Left).unwrap();

    assert!(side.is_folded(Side::Left) && !side.is_folded(Side::Right));
    for tab in [CoreTab::Projects, CoreTab::Notifications, CoreTab::Diff] {
        assert!(dock.find_tab(&tab).is_none(), "{tab:?} left the dock");
        assert!(
            side.stashed(Side::Left)
                .unwrap()
                .dock
                .find_tab(&tab)
                .is_some()
        );
    }
    assert!(dock.find_tab(&CoreTab::Conversation).is_some());

    side.unfold(&mut dock, Side::Left, None);

    assert!(!side.is_folded(Side::Left));
    assert_eq!(layout(&dock), before);
}

// Given: the default dock
// When: the right column is folded, then unfolded
// Then: every pane has the share of the window it had
#[test]
fn the_right_column_comes_back_with_its_share_of_the_width() {
    let mut dock = shell::default_dock();
    let before = shell::default_dock();
    let mut side = SidePanes::default();

    side.fold(&mut dock, Side::Right).unwrap();
    assert!(dock.find_tab(&CoreTab::ShellJobs).is_none());
    assert!(
        dock.find_tab(&CoreTab::Feature(FeatureId::Artifacts))
            .is_none()
    );
    assert!(dock.find_tab(&CoreTab::Projects).is_some());

    side.unfold(&mut dock, Side::Right, None);
    assert_same_shares(&dock, &before);
}

// Given: both columns folded, then unfolded in the order they were folded
// Then: the dock is the default one again
#[test]
fn both_columns_fold_and_unfold() {
    let mut dock = shell::default_dock();
    let mut side = SidePanes::default();
    side.fold(&mut dock, Side::Left).unwrap();
    side.fold(&mut dock, Side::Right).unwrap();
    let mut left: Vec<_> = dock.iter_all_tabs().map(|(_, tab)| *tab).collect();
    left.sort_by_key(|tab| format!("{tab:?}"));
    assert_eq!(
        left,
        [
            CoreTab::Conversation,
            CoreTab::Feature(FeatureId::Lanes),
            CoreTab::Terminal
        ]
    );

    side.unfold(&mut dock, Side::Right, None);
    side.unfold(&mut dock, Side::Left, None);

    assert_same_shares(&dock, &shell::default_dock());
}

// Given: both columns folded, left first
// When: they are unfolded in the order they were folded, and in the opposite order
// Then: either way the dock has the shares it had before
#[test]
fn the_order_of_unfolding_does_not_change_the_shares() {
    for left_first in [true, false] {
        let mut dock = shell::default_dock();
        let mut side = SidePanes::default();
        side.fold(&mut dock, Side::Left).unwrap();
        side.fold(&mut dock, Side::Right).unwrap();

        let order = if left_first {
            [Side::Left, Side::Right]
        } else {
            [Side::Right, Side::Left]
        };
        for folded in order {
            side.unfold(&mut dock, folded, None);
        }

        assert_same_shares(&dock, &shell::default_dock());
    }
}

// Given: a window narrower than the least a peek is
// Then: the peek is as wide as the dock and no wider, and a wide dock keeps the rule
#[test]
fn a_peek_is_never_wider_than_the_dock() {
    use super::view::peek_width;
    for dock in [0.0, 1.0, 100.0, 191.0, 250.0, 319.0, 320.0, 1000.0] {
        let width = peek_width(0.24, dock);
        assert!((0.0..=dock).contains(&width), "{dock}: {width}");
    }
    assert_eq!(peek_width(0.24, 100.0), 100.0);
    assert_eq!(peek_width(0.24, 1000.0), 240.0);
    assert_eq!(peek_width(0.01, 1000.0), 192.0);
    assert_eq!(peek_width(0.9, 1000.0), 600.0);
}

// Given: a dock whose right column holds the conversation
// Then: the right column cannot be folded, with the reason, and the left one can
#[test]
fn a_column_with_the_conversation_stays() {
    let mut dock = DockState::new(vec![CoreTab::Conversation]);
    assert_eq!(
        SidePanes::can_fold(&dock, Side::Left),
        Err(Unavailable::NoColumn)
    );
    dock.main_surface_mut()
        .split_left(NodeIndex::root(), 0.3, vec![CoreTab::Projects]);

    assert_eq!(
        SidePanes::can_fold(&dock, Side::Right),
        Err(Unavailable::HoldsConversation)
    );
    assert_eq!(SidePanes::can_fold(&dock, Side::Left), Ok(()));
    let before = layout(&dock);
    let mut side = SidePanes::default();
    assert_eq!(
        side.fold(&mut dock, Side::Right),
        Err(Unavailable::HoldsConversation)
    );
    assert_eq!(
        layout(&dock),
        before,
        "a refused fold leaves the dock alone"
    );
    assert_eq!(
        Unavailable::HoldsConversation.reason(Side::Right),
        "The conversation is in the right column"
    );
}

// Given: the left column folded with the Diff tab behind the Notifications tab
// When: something brings the Diff tab forward
// Then: the column is unfolded, with the Diff tab in front
#[test]
fn bringing_a_tab_of_a_folded_column_forward_unfolds_the_column() {
    let mut dock = shell::default_dock();
    let mut side = SidePanes::default();
    side.fold(&mut dock, Side::Left).unwrap();

    assert!(side.reveal(&mut dock, CoreTab::Diff));

    assert!(!side.is_folded(Side::Left));
    let path = dock.find_tab(&CoreTab::Diff).unwrap();
    let leaf = dock.leaf(path.node_path()).unwrap();
    assert_eq!(leaf.tabs[leaf.active.0], CoreTab::Diff);
    assert!(
        !side.reveal(&mut dock, CoreTab::Diff),
        "nothing to unfold now"
    );
}

// Given: the left column folded and the Memory tab closed from it earlier
// When: the Memory tab is brought forward
// Then: the column it returns to is unfolded, not the conversation's leaf used
#[test]
fn a_closed_tab_returns_to_its_folded_leaf() {
    let mut dock = shell::default_dock();
    let memory = CoreTab::Feature(FeatureId::Memory);
    let path = dock.find_tab(&memory).unwrap();
    dock.remove_tab(path);
    let mut side = SidePanes::default();
    side.fold(&mut dock, Side::Left).unwrap();

    assert!(side.reveal(&mut dock, memory));
    shell::focus(&mut dock, memory);

    let leaf_of = |tab| {
        let path = dock.find_tab(&tab).unwrap();
        dock.leaf(path.node_path()).unwrap().tabs.clone()
    };
    assert!(leaf_of(memory).contains(&CoreTab::Notifications));
    assert!(!leaf_of(CoreTab::Conversation).contains(&memory));
}

// Given: both columns folded
// When: the layout is reset
// Then: nothing is folded
#[test]
fn a_reset_unfolds_everything() {
    let mut dock = shell::default_dock();
    let mut side = SidePanes::default();
    side.fold(&mut dock, Side::Left).unwrap();
    side.fold(&mut dock, Side::Right).unwrap();
    side.reset();
    assert!(!side.is_folded(Side::Left) && !side.is_folded(Side::Right));
}

// Given: a folded column
// When: every tab of it is closed in a peek
// Then: it was kept until then, and goes once nothing is left in it
#[test]
fn a_column_with_nothing_left_is_dropped() {
    let mut dock = shell::default_dock();
    let mut side = SidePanes::default();
    side.fold(&mut dock, Side::Right).unwrap();
    side.prune();
    assert!(side.is_folded(Side::Right));
    for column in side.docks_mut() {
        loop {
            let first = column.iter_all_tabs().next().map(|(path, _)| path);
            let Some(path) = first else { break };
            column.remove_tab(path);
        }
    }
    side.prune();
    assert!(!side.is_folded(Side::Right));
}

/// A dock of the sidebar, the conversation and the shell jobs with the given shares of the
/// whole width for the sidebar and the shell jobs, split as the default layout is.
fn dock_of(left: f32, right: f32) -> DockState<CoreTab> {
    let column = |tab| SavedNode::Tabs {
        tabs: vec![tab],
        active: 0,
        collapsed: false,
    };
    let rows = SavedNode::Split {
        direction: SplitDirection::Horizontal,
        fraction: left,
        first: Box::new(column(CoreTab::Projects)),
        second: Box::new(SavedNode::Split {
            direction: SplitDirection::Horizontal,
            fraction: 1.0 - right / (1.0 - left),
            first: Box::new(column(CoreTab::Conversation)),
            second: Box::new(column(CoreTab::ShellJobs)),
        }),
    };
    let mut dock = DockState::new(Vec::new());
    *dock.main_surface_mut() = crate::core_client::persistence::tree_of(&rows);
    dock
}

/// The shares of the width the sidebar, the conversation and the shell jobs have.
fn widths(dock: &DockState<CoreTab>) -> [f32; 3] {
    let mut leaves = Vec::new();
    shares(&layout(dock), 1.0, 1.0, &mut leaves);
    let of = |tab: CoreTab| {
        leaves
            .iter()
            .find(|(tabs, ..)| tabs.contains(&tab))
            .map(|(_, width, _)| *width)
            .expect("the tab is in the dock")
    };
    [
        of(CoreTab::Projects),
        of(CoreTab::Conversation),
        of(CoreTab::ShellJobs),
    ]
}

/// Every fraction of every split of the dock.
fn fractions(dock: &DockState<CoreTab>) -> Vec<f32> {
    fn walk(node: &SavedNode<CoreTab>, out: &mut Vec<f32>) {
        if let SavedNode::Split {
            fraction,
            first,
            second,
            ..
        } = node
        {
            out.push(*fraction);
            walk(first, out);
            walk(second, out);
        }
    }
    let mut out = Vec::new();
    walk(&layout(dock), &mut out);
    out
}

const ORDERS: [[Side; 2]; 2] = [[Side::Left, Side::Right], [Side::Right, Side::Left]];

/// Folds both columns in `fold` order, then unfolds them in `unfold` order.
fn round_trip(
    dock: DockState<CoreTab>,
    width: f32,
    fold: [Side; 2],
    unfold: [Side; 2],
) -> DockState<CoreTab> {
    let mut dock = dock;
    let mut side = SidePanes::default();
    side.set_dock_width(width);
    for edge in fold {
        side.fold(&mut dock, edge).unwrap();
    }
    for edge in unfold {
        side.unfold(&mut dock, edge, None);
    }
    dock
}

fn assert_close(got: [f32; 3], want: [f32; 3], why: &str) {
    for (got, want) in got.iter().zip(want) {
        assert!((got - want).abs() < 1e-3, "{why}: {got:?} vs {want:?}");
    }
}

// Given: docks whose columns share the width 24/25, 24/55 and 55/24 (the share of the
//        sidebar and of the right column), and 30/30
// When: both columns are folded in either order and unfolded in either order
// Then: every one of the four ways gives the dock back with the same shares
#[test]
fn any_order_of_folding_and_unfolding_gives_the_same_shares() {
    for (left, right) in [(0.24, 0.25), (0.24, 0.55), (0.55, 0.24), (0.3, 0.3)] {
        for fold in ORDERS {
            for unfold in ORDERS {
                let dock = round_trip(dock_of(left, right), 0.0, fold, unfold);

                assert_close(
                    widths(&dock),
                    [left, 1.0 - left - right, right],
                    &format!("{left}/{right} folded {fold:?}, unfolded {unfold:?}"),
                );
            }
        }
    }
}

// Given: the right column 55% wide and the sidebar 24%, both folded
// When: the right column is opened first
// Then: it has the share of the dock that is left (55/76), not a share cut at 60%
#[test]
fn a_column_opened_alone_has_its_share_of_what_is_left() {
    let mut dock = dock_of(0.24, 0.55);
    let mut side = SidePanes::default();
    side.fold(&mut dock, Side::Left).unwrap();
    side.fold(&mut dock, Side::Right).unwrap();
    assert!((side.share_in_dock(Side::Right) - 0.55 / 0.76).abs() < 1e-4);

    side.unfold(&mut dock, Side::Right, None);

    assert!((fractions(&dock)[0] - (1.0 - 0.55 / 0.76)).abs() < 1e-4);
    assert!((side.share_in_dock(Side::Left) - 0.24).abs() < 1e-4);
}

// Given: one column folded, then opened again, on either side and for a wide share
// Then: the dock is the same as before
#[test]
fn one_column_goes_and_comes_back_whatever_its_share() {
    for (left, right) in [(0.24, 0.25), (0.24, 0.55), (0.55, 0.24)] {
        for edge in Side::BOTH {
            let before = widths(&dock_of(left, right));
            let mut dock = dock_of(left, right);
            let mut side = SidePanes::default();

            side.fold(&mut dock, edge).unwrap();
            side.unfold(&mut dock, edge, None);

            assert_close(widths(&dock), before, &format!("{left}/{right} {edge:?}"));
        }
    }
}

// Given: a sidebar dragged narrower than its tab needs (20%) with 50% on the right
// When: both columns are folded and unfolded in any order
// Then: the sidebar is given its 24% whichever order is used, the right column keeps its 50%
#[test]
fn the_sidebar_floor_is_the_same_in_every_order() {
    for fold in ORDERS {
        for unfold in ORDERS {
            let dock = round_trip(dock_of(0.20, 0.50), 0.0, fold, unfold);

            assert_close(
                widths(&dock),
                [0.24, 0.26, 0.50],
                &format!("folded {fold:?}, unfolded {unfold:?}"),
            );
        }
    }
}

// Given: the sidebar just under, at and just over its floor, and the right column just
//        under, at and just over its least (5%) and its most (60%)
// Then: each is fitted once, to the same result in every order
#[test]
fn the_edges_of_the_limits_are_fitted_the_same_in_every_order() {
    let cases = [
        (0.23, 0.30, 0.24, 0.30),
        (0.24, 0.30, 0.24, 0.30),
        (0.25, 0.30, 0.25, 0.30),
        (0.30, 0.04, 0.30, 0.05),
        (0.30, 0.05, 0.30, 0.05),
        (0.30, 0.06, 0.30, 0.06),
        (0.25, 0.59, 0.25, 0.59),
        (0.25, 0.60, 0.25, 0.60),
        (0.25, 0.61, 0.25, 0.60),
    ];
    for (left, right, want_left, want_right) in cases {
        for fold in ORDERS {
            for unfold in ORDERS {
                let dock = round_trip(dock_of(left, right), 0.0, fold, unfold);

                assert_close(
                    widths(&dock),
                    [want_left, 1.0 - want_left - want_right, want_right],
                    &format!("{left}/{right} folded {fold:?}, unfolded {unfold:?}"),
                );
            }
        }
    }
}

// Given: shares that leave the centre nothing (60% and 60%, as a saved file can hold)
// When: both columns are opened in either order
// Then: nothing panics, every fraction is inside (0, 1), the centre is left a tenth and both
//       orders agree
#[test]
fn shares_that_leave_no_centre_are_fitted_and_never_break_a_fraction() {
    let mut results = Vec::new();
    for unfold in ORDERS {
        let mut dock = DockState::new(vec![CoreTab::Conversation]);
        let mut side = SidePanes::default();
        for edge in Side::BOTH {
            let column = SavedNode::Tabs {
                tabs: vec![match edge {
                    Side::Left => CoreTab::Projects,
                    Side::Right => CoreTab::ShellJobs,
                }],
                active: 0,
                collapsed: false,
            };
            side.insert(Stashed::new(edge, 0.6, &column));
        }
        for edge in unfold {
            side.unfold(&mut dock, edge, None);
            for fraction in fractions(&dock) {
                assert!(fraction > 0.0 && fraction < 1.0, "{fraction}");
            }
        }
        let widths = widths(&dock);
        assert!(widths[1] > 0.0999, "{widths:?}");
        assert!(widths[0] >= 0.24 - 1e-4, "the sidebar keeps its floor");
        results.push(widths);
    }
    assert_close(results[0], results[1], "both orders");
}

// Given: a window as wide as the dock can be narrowest (850pt) and columns whose shares
//        leave the centre under the 175pt `egui_dock` keeps
// When: both are folded and unfolded in any order
// Then: the centre is left its 175pt, the sidebar its 24%, and every order agrees
#[test]
fn the_width_egui_dock_keeps_is_left_to_the_centre_in_every_order() {
    let mut results = Vec::new();
    for fold in ORDERS {
        for unfold in ORDERS {
            let dock = round_trip(dock_of(0.24, 0.58), 850.0, fold, unfold);
            results.push(widths(&dock));
        }
    }
    for result in &results {
        assert_close(*result, results[0], "every order");
        assert!(result[1] * 850.0 >= 175.0 - 0.5, "{result:?}");
        assert!(result[0] >= 0.24 - 1e-4, "{result:?}");
    }
}

// Given: the separator width `egui_dock` keeps beside a split, which the fitting counts
// Then: it is the one the library defaults to
#[test]
fn the_kept_width_is_the_libraries() {
    assert_eq!(egui_dock::Style::default().separator.extra, 175.0);
    assert_eq!(super::SEPARATOR_MIN, 175.0);
}

// Given: both columns folded (sidebar 24%, right 55%), saved and read back
// When: the restored columns are opened in either order
// Then: the shares are the ones that were saved, and the saved shares are of the whole width
#[test]
fn folded_shares_survive_a_save_and_come_back_in_either_order() {
    use crate::core_client::local::files::FileTabs;
    use crate::core_client::persistence::{
        ClientStateStore, Layout, SavedState, SavedTab, extract_collapsed, restore_side_panes,
    };
    let mut dock = dock_of(0.24, 0.55);
    let mut side = SidePanes::default();
    for edge in [Side::Left, Side::Right] {
        side.fold(&mut dock, edge).unwrap();
    }
    let files = FileTabs::default();
    let layout = Layout {
        main: SavedNode::Tabs {
            tabs: vec![SavedTab::Conversation],
            active: 0,
            collapsed: false,
        },
        windows: Vec::new(),
        collapsed: extract_collapsed(&side, &files),
    };
    let saved: Vec<_> = layout.collapsed.iter().map(|c| c.fraction).collect();
    assert!((saved[0] - 0.24).abs() < 1e-4 && (saved[1] - 0.55).abs() < 1e-4);
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStateStore::in_config_dir(dir.path());
    store
        .save(&SavedState {
            layout: Some(layout),
            ..SavedState::default()
        })
        .unwrap();

    for unfold in ORDERS {
        let read = store.load().unwrap().layout.unwrap();
        let mut dock = DockState::new(vec![CoreTab::Conversation]);
        let mut restored = restore_side_panes(Some(&read), &mut FileTabs::default());
        for edge in unfold {
            restored.unfold(&mut dock, edge, None);
        }
        assert_close(
            widths(&dock),
            [0.24, 0.21, 0.55],
            &format!("unfolded {unfold:?}"),
        );
    }
}

// Given: a window whose dock is as wide as the least the fitting needs for three columns
//        (525 to 549pt: under and over the point where the width egui_dock keeps is counted)
//        and a layout that leaves the centre too little
// When: both columns are folded and unfolded in any order
// Then: every order ends with the same widths, and the second column opened is not fitted
//       again
#[test]
fn the_fitting_does_not_change_at_the_least_width_it_counts() {
    for width in [
        500.0, 524.0, 525.0, 530.0, 540.0, 548.0, 549.0, 550.0, 600.0,
    ] {
        let mut results = Vec::new();
        for fold in ORDERS {
            for unfold in ORDERS {
                let dock = round_trip(dock_of(0.30, 0.55), width, fold, unfold);
                results.push(widths(&dock));
            }
        }
        for result in &results {
            assert_close(*result, results[0], &format!("{width}pt, every order"));
        }
    }
}

// Given: both columns folded in a dock 530pt wide
// When: one is opened and the dock grows or shrinks before the other is
// Then: the other opens with what it was fitted to
#[test]
fn a_column_fitted_by_the_first_opening_is_not_fitted_again() {
    let mut dock = dock_of(0.30, 0.55);
    let mut side = SidePanes::default();
    side.set_dock_width(530.0);
    side.fold(&mut dock, Side::Left).unwrap();
    side.fold(&mut dock, Side::Right).unwrap();
    side.unfold(&mut dock, Side::Left, None);
    let fitted = side.share_in_dock(Side::Right);

    for width in [400.0, 530.0, 900.0] {
        side.set_dock_width(width);
        assert_eq!(side.share_in_dock(Side::Right), fitted, "{width}pt");
    }
}
