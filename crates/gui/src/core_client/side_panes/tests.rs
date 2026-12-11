use egui_dock::{DockState, NodeIndex};

use super::{Side, SidePanes, Unavailable};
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
            CoreTab::Feature(FeatureId::Browser),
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

// Given: the left column folded and the Lanes tab closed from it earlier
// When: the Lanes tab is brought forward
// Then: the column it returns to is unfolded, not the conversation's leaf used
#[test]
fn a_closed_tab_returns_to_its_folded_leaf() {
    let mut dock = shell::default_dock();
    let lanes = CoreTab::Feature(FeatureId::Lanes);
    let path = dock.find_tab(&lanes).unwrap();
    dock.remove_tab(path);
    let mut side = SidePanes::default();
    side.fold(&mut dock, Side::Left).unwrap();

    assert!(side.reveal(&mut dock, lanes));
    shell::focus(&mut dock, lanes);

    let leaf_of = |tab| {
        let path = dock.find_tab(&tab).unwrap();
        dock.leaf(path.node_path()).unwrap().tabs.clone()
    };
    assert!(leaf_of(lanes).contains(&CoreTab::Notifications));
    assert!(!leaf_of(CoreTab::Conversation).contains(&lanes));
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
