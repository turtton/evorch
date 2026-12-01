//! `egui_dock` のレイアウトと永続化用 Workspace の相互変換。

pub mod subagent_layout;

use egui_dock::{DockState, Node, NodeIndex, NodePath, SurfaceIndex};

/// サイドバーを左側に持つ水平 split の fraction 下限で、既定レイアウトのサイドバー幅でもある。
/// 従来のスレッド行（pin/タイトル/状態/Pause）が狭いウィンドウでクリップされ、
/// ボタンが操作不能になるのを防ぐ（800px で約 190px、1280px で約 300px）。
pub const MIN_SIDEBAR_FRACTION: f32 = 0.24;

/// Raises to [`MIN_SIDEBAR_FRACTION`] the fraction of each horizontal split of the main
/// surface whose left subtree holds a tab `is_sidebar` accepts.
pub fn enforce_min_fraction_left_of<T>(dock: &mut DockState<T>, is_sidebar: impl Fn(&T) -> bool) {
    let root = NodePath::new(SurfaceIndex::main(), NodeIndex::root());
    let mut targets = Vec::new();
    collect_sidebar_split_paths(dock, root, &is_sidebar, &mut targets);
    for path in targets {
        if let Ok(Node::Horizontal(split)) = dock.node_mut(path) {
            split.fraction = split.fraction.max(MIN_SIDEBAR_FRACTION);
        }
    }
}

fn collect_sidebar_split_paths<T>(
    dock: &DockState<T>,
    path: NodePath,
    is_sidebar: &impl Fn(&T) -> bool,
    targets: &mut Vec<NodePath>,
) {
    let Ok(node) = dock.node(path) else {
        return;
    };
    if matches!(node, Node::Horizontal(_))
        && subtree_contains_sidebar(dock, child_path(path, true), is_sidebar)
    {
        targets.push(path);
    }
    if matches!(node, Node::Horizontal(_) | Node::Vertical(_)) {
        collect_sidebar_split_paths(dock, child_path(path, true), is_sidebar, targets);
        collect_sidebar_split_paths(dock, child_path(path, false), is_sidebar, targets);
    }
}

fn subtree_contains_sidebar<T>(
    dock: &DockState<T>,
    path: NodePath,
    is_sidebar: &impl Fn(&T) -> bool,
) -> bool {
    match dock.node(path) {
        Ok(Node::Leaf(leaf)) => leaf.tabs.iter().any(is_sidebar),
        Ok(Node::Horizontal(_)) | Ok(Node::Vertical(_)) => {
            subtree_contains_sidebar(dock, child_path(path, true), is_sidebar)
                || subtree_contains_sidebar(dock, child_path(path, false), is_sidebar)
        }
        _ => false,
    }
}

/// The path of a split's first (left or upper) or second child.
pub fn child_path(path: NodePath, first: bool) -> NodePath {
    let offset = if first { 1 } else { 2 };
    NodePath::new(path.surface, NodeIndex(path.node.0 * 2 + offset))
}

#[cfg(test)]
mod tests {
    use super::{MIN_SIDEBAR_FRACTION, enforce_min_fraction_left_of};
    use egui_dock::{DockState, Node, NodeIndex, NodePath, SurfaceIndex};

    fn root_fraction(dock: &DockState<&'static str>) -> f32 {
        let root = NodePath::new(SurfaceIndex::main(), NodeIndex::root());
        match dock.node(root) {
            Ok(Node::Horizontal(split)) | Ok(Node::Vertical(split)) => split.fraction,
            other => panic!("expected a split root, got {other:?}"),
        }
    }

    fn sidebar_left_at(fraction: f32) -> DockState<&'static str> {
        let mut dock = DockState::new(vec!["conversation"]);
        dock.main_surface_mut()
            .split_left(NodeIndex::root(), fraction, vec!["sidebar"]);
        dock
    }

    // Given: a horizontal split with the sidebar on its left, narrower than the minimum
    // When: the minimum is enforced
    // Then: the split is raised to the minimum, and nothing else changes
    #[test]
    fn a_narrow_sidebar_split_is_raised_to_the_minimum() {
        let mut dock = sidebar_left_at(0.1);
        enforce_min_fraction_left_of(&mut dock, |tab| *tab == "sidebar");
        assert_eq!(root_fraction(&dock), MIN_SIDEBAR_FRACTION);
    }

    // Given: a sidebar already wider than the minimum
    // Then: its fraction is kept
    #[test]
    fn a_sidebar_wider_than_the_minimum_keeps_its_fraction() {
        let mut dock = sidebar_left_at(0.45);
        enforce_min_fraction_left_of(&mut dock, |tab| *tab == "sidebar");
        assert_eq!(root_fraction(&dock), 0.45);
    }

    // Given: a narrow sidebar split whose right side is split vertically at 0.6
    // When: the minimum is enforced
    // Then: the sidebar split is raised, and the vertical split keeps its 0.6
    #[test]
    fn raising_the_sidebar_leaves_a_vertical_split_on_its_right_alone() {
        let mut dock = sidebar_left_at(0.1);
        let right = NodePath::new(SurfaceIndex::main(), NodeIndex(2));
        dock.main_surface_mut()
            .split_below(NodeIndex(2), 0.6, vec!["goal"]);
        enforce_min_fraction_left_of(&mut dock, |tab| *tab == "sidebar");
        assert_eq!(root_fraction(&dock), MIN_SIDEBAR_FRACTION);
        match dock.node(right) {
            Ok(Node::Vertical(split)) => assert_eq!(split.fraction, 0.6),
            other => panic!("expected the vertical right split, got {other:?}"),
        }
    }

    // Given: a narrow split whose left side holds no sidebar tab
    // Then: it is left alone
    #[test]
    fn a_split_without_a_sidebar_is_left_alone() {
        let mut dock = sidebar_left_at(0.1);
        enforce_min_fraction_left_of(&mut dock, |tab| *tab == "no-such-tab");
        assert_eq!(root_fraction(&dock), 0.1);
    }
}
