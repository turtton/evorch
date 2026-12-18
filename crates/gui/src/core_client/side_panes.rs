//! Folding the outermost left or right column of the dock away, to a rail of icons.
//!
//! A folded column is taken out of the dock as it is (its tabs, splits and ratios) and kept
//! here in a dock of its own, the same one a peek draws. Unfolding gives it back, with the
//! share of the width it had. Nothing here changes the tabs of a column: it is only put aside
//! and returned. A peek is a temporary view of the kept column over the dock and is never
//! saved (see `view`).
use egui_dock::{DockState, NodeIndex};
use serde::{Deserialize, Serialize};

use super::persistence::SavedNode;
use super::persistence::{SplitDirection, node_of, tree_of};
use super::shell::{self, CoreTab};
use crate::dock::{MIN_SIDEBAR_FRACTION, enforce_min_fraction_left_of};

mod view;

pub(super) use view::{
    DOCK_ID, Event, FoldSlot, RailTab, SideToggles, ToggleState, note_tab, reserve_fold_row,
};

/// The narrowest and widest share of the width a folded column is given back.
const MIN_SHARE: f32 = 0.05;
const MAX_SHARE: f32 = 0.6;
/// What is left of the width for the centre when the dock's width is not known.
const MIN_CENTRE: f32 = 0.1;
/// The width `egui_dock` keeps either side of a separator, whatever the fractions say
/// (`Style::separator.extra`).
const SEPARATOR_MIN: f32 = 175.0;
/// What is added to it for the separators' own width, which the fractions do not count.
const SEPARATOR_SLACK: f32 = 8.0;

/// One of the two edges of the dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub const BOTH: [Self; 2] = [Self::Left, Self::Right];

    pub const fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Left => 0,
            Self::Right => 1,
        }
    }

    /// The word the labels use.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// Why a column cannot be folded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The dock has no column at this edge.
    NoColumn,
    /// The column at this edge holds the conversation, which stays.
    HoldsConversation,
}

impl Unavailable {
    pub fn reason(self, side: Side) -> String {
        match self {
            Self::NoColumn => format!("No column on the {}", side.name()),
            Self::HoldsConversation => {
                format!("The conversation is in the {} column", side.name())
            }
        }
    }
}

/// A column that is folded: its own dock, and the share of the dock's width it had.
#[derive(Debug)]
pub struct Stashed {
    pub side: Side,
    pub share: f32,
    pub dock: DockState<CoreTab>,
    /// `share` is what the column was fitted to when the other one opened: it is not fitted
    /// again, whatever the width has become.
    fitted: bool,
}

impl Stashed {
    /// `share` is the width the column has of the whole window with both columns open, as it
    /// was: [`SidePanes::settle`] fits the two together when they come back.
    pub fn new(side: Side, share: f32, column: &SavedNode<CoreTab>) -> Self {
        let mut dock = DockState::new(Vec::new());
        *dock.main_surface_mut() = tree_of(column);
        let share = if share.is_finite() && share > 0.0 {
            share
        } else {
            MIN_SHARE
        };
        Self {
            side,
            share,
            dock,
            fitted: false,
        }
    }

    pub fn column(&self) -> Option<SavedNode<CoreTab>> {
        node_of(self.dock.main_surface(), NodeIndex::root())
    }

    /// The tab in front of each leaf, top to bottom.
    pub fn fronts(&self) -> Vec<CoreTab> {
        self.dock
            .iter_leaves()
            .filter_map(|(_, leaf)| leaf.tabs.get(leaf.active.0).copied())
            .collect()
    }

    /// Brings `tab` to the front of its leaf, if the column holds it.
    pub fn bring_forward(&mut self, tab: CoreTab) {
        if let Some(path) = self.dock.find_tab(&tab) {
            let _ = self.dock.set_active_tab(path);
        }
    }
}

#[derive(Debug, Default)]
pub struct SidePanes {
    stashed: [Option<Stashed>; 2],
    ui: view::Interaction,
}

impl SidePanes {
    pub fn is_folded(&self, side: Side) -> bool {
        self.stashed[side.index()].is_some()
    }

    pub fn stashed(&self, side: Side) -> Option<&Stashed> {
        self.stashed[side.index()].as_ref()
    }

    /// Tells the width the dock has with both columns open, which the least a column may
    /// take depends on.
    pub fn set_dock_width(&mut self, width: f32) {
        self.ui.dock_width = width;
    }

    /// The shares of the whole width the folded columns come back with, fitted together once:
    /// each between [`MIN_SHARE`] and [`MAX_SHARE`], the sidebar at least what its tab needs,
    /// both at least what `egui_dock` keeps of a split, and the centre left what they leave.
    /// A pair is fitted the same whichever of the two is opened first.
    fn settle(&self) -> [Option<f32>; 2] {
        let width = self.ui.dock_width;
        let column = SEPARATOR_MIN + SEPARATOR_SLACK;
        let wide = 3.0 * column <= width;
        let keep = if wide { column / width } else { 0.0 };
        let cap = if wide { 1.0 - keep } else { 1.0 - MIN_CENTRE };
        let mut wanted = [None; 2];
        for side in Side::BOTH {
            let Some(stashed) = self.stashed(side) else {
                continue;
            };
            if stashed.fitted {
                wanted[side.index()] = Some((stashed.share, stashed.share));
                continue;
            }
            let sidebar = side == Side::Left && stashed.dock.find_tab(&CoreTab::Projects).is_some();
            let least = MIN_SHARE
                .max(keep)
                .max(if sidebar { MIN_SIDEBAR_FRACTION } else { 0.0 });
            wanted[side.index()] = Some((stashed.share.clamp(least, MAX_SHARE), least));
        }
        let total: f32 = wanted.iter().flatten().map(|(share, _)| share).sum();
        let least: f32 = wanted.iter().flatten().map(|(_, least)| least).sum();
        wanted.map(|column| {
            column.map(|(share, own)| {
                if total <= cap {
                    share
                } else if least >= cap {
                    cap * own / least
                } else {
                    own + (share - own) * (cap - least) / (total - least)
                }
            })
        })
    }

    /// The share of the dock now drawn that the folded column at `side` has: the dock is
    /// narrower by what the other folded column took.
    pub fn share_in_dock(&self, side: Side) -> f32 {
        let shares = self.settle();
        let own = shares[side.index()].unwrap_or(0.0);
        let other = shares[side.other().index()].unwrap_or(0.0);
        (own / (1.0 - other)).min(1.0)
    }

    /// The docks of the folded columns, for what looks for a tab in every dock.
    pub fn docks(&self) -> impl Iterator<Item = &DockState<CoreTab>> {
        self.stashed.iter().flatten().map(|stashed| &stashed.dock)
    }

    pub fn docks_mut(&mut self) -> Vec<&mut DockState<CoreTab>> {
        self.stashed
            .iter_mut()
            .flatten()
            .map(|stashed| &mut stashed.dock)
            .collect()
    }

    /// The tabs in front of the folded columns' leaves, which a peek draws.
    pub fn peeked_fronts(&self) -> Vec<CoreTab> {
        Side::BOTH
            .into_iter()
            .filter(|side| self.ui.is_peeking(*side))
            .filter_map(|side| self.stashed(side))
            .flat_map(Stashed::fronts)
            .collect()
    }

    /// The docks a peek is drawing now.
    pub fn peeked_docks(&self) -> impl Iterator<Item = &DockState<CoreTab>> {
        Side::BOTH
            .into_iter()
            .filter(|side| self.ui.is_peeking(*side))
            .filter_map(|side| self.stashed(side))
            .map(|stashed| &stashed.dock)
    }

    /// Does what the frame's rails, buttons and peeks asked.
    pub(super) fn apply(
        &mut self,
        dock: &mut DockState<CoreTab>,
        events: impl IntoIterator<Item = Event>,
    ) {
        for event in events {
            match event {
                Event::Unfold(side, front) => self.unfold(dock, side, front),
                Event::Fold(side) => {
                    let _ = self.fold(dock, side);
                }
            }
        }
    }

    /// Drops a folded column whose every tab was closed in a peek.
    pub fn prune(&mut self) {
        for slot in &mut self.stashed {
            if slot
                .as_ref()
                .is_some_and(|column| column.column().is_none())
            {
                *slot = None;
            }
        }
    }

    /// Puts a restored folded column in place of the one at its edge.
    pub fn insert(&mut self, stashed: Stashed) {
        let index = stashed.side.index();
        self.stashed[index] = Some(stashed);
    }

    /// Unfolds both columns' record: a reset layout starts over.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether the column at `side` can be folded now.
    pub fn can_fold(dock: &DockState<CoreTab>, side: Side) -> Result<(), Unavailable> {
        let root = node_of(dock.main_surface(), NodeIndex::root()).ok_or(Unavailable::NoColumn)?;
        outer_column(&root, side).map(|_| ())
    }

    /// Takes the outermost column at `side` out of the dock and keeps it.
    pub fn fold(&mut self, dock: &mut DockState<CoreTab>, side: Side) -> Result<(), Unavailable> {
        if self.is_folded(side) {
            return Ok(());
        }
        let root = node_of(dock.main_surface(), NodeIndex::root()).ok_or(Unavailable::NoColumn)?;
        let taken = take_outer(root, side).map_err(|(why, _)| why)?;
        let focused = dock.find_active_focused().map(|(_, tab)| *tab);
        *dock.main_surface_mut() = tree_of(&taken.rest);
        refocus(dock, focused);
        // Kept as a share of the width with both columns open, so that the order the two
        // fold and unfold in does not change what each returns with. The other column took
        // the share it had when it was folded, not the one it is fitted to later.
        let other = self
            .stashed(side.other())
            .map_or(0.0, |stashed| stashed.share.min(0.95));
        let share = taken.share * (1.0 - other);
        self.stashed[side.index()] = Some(Stashed::new(side, share, &taken.column));
        self.ui.forget(side);
        Ok(())
    }

    /// Gives the folded column at `side` back to the dock, where it was at the edge and
    /// with the share it had, and brings `front` forward in it.
    pub fn unfold(&mut self, dock: &mut DockState<CoreTab>, side: Side, front: Option<CoreTab>) {
        let settled = self.settle();
        let Some(stashed) = self.stashed[side.index()].take() else {
            return;
        };
        // What the other column was fitted to stays with it, so that it comes back to the
        // same place whenever it does.
        if let (Some(other), Some(fitted)) = (
            self.stashed[side.other().index()].as_mut(),
            settled[side.other().index()],
        ) {
            other.share = fitted;
            other.fitted = true;
        }
        self.ui.forget(side);
        let Some(column) = stashed.column() else {
            return;
        };
        let rest = node_of(dock.main_surface(), NodeIndex::root());
        let fitted = settled[side.index()].unwrap_or(stashed.share);
        let share = (fitted / (1.0 - settled[side.other().index()].unwrap_or(0.0))).min(0.99);
        let joined = match rest {
            None => column,
            Some(rest) => join(side, share, column, rest),
        };
        let focused = dock.find_active_focused().map(|(_, tab)| *tab);
        *dock.main_surface_mut() = tree_of(&joined);
        enforce_min_fraction_left_of(dock, |tab| *tab == CoreTab::Projects);
        refocus(dock, focused);
        if let Some(tab) = front
            && let Some(path) = dock.find_tab(&tab)
        {
            let _ = dock.set_active_tab(path);
            dock.set_focused_node_and_surface(path.node_path());
        }
    }

    /// Unfolds the column that holds `tab`, or that `tab` would return to in the default
    /// layout when it is in no dock: what brings a tab forward does so in the dock.
    /// Returns whether a column was unfolded.
    pub fn reveal(&mut self, dock: &mut DockState<CoreTab>, tab: CoreTab) -> bool {
        if let Some(side) = Side::BOTH.into_iter().find(|side| {
            self.stashed(*side)
                .is_some_and(|stashed| stashed.dock.find_tab(&tab).is_some())
        }) {
            self.unfold(dock, side, Some(tab));
            return true;
        }
        if dock.find_tab(&tab).is_some() {
            return false;
        }
        // A tab closed from a leaf of the default layout returns beside the tabs it had
        // there: in the dock when one of them is, else in the folded column that holds one.
        let Some(home) = shell::default_leaves()
            .into_iter()
            .find(|tabs| tabs.contains(&tab))
        else {
            return false;
        };
        if home
            .iter()
            .any(|other| *other != tab && dock.find_tab(other).is_some())
        {
            return false;
        }
        let Some(side) = Side::BOTH.into_iter().find(|side| {
            self.stashed(*side).is_some_and(|stashed| {
                home.iter()
                    .any(|other| stashed.dock.find_tab(other).is_some())
            })
        }) else {
            return false;
        };
        self.unfold(dock, side, None);
        true
    }
}

fn refocus(dock: &mut DockState<CoreTab>, tab: Option<CoreTab>) {
    if let Some(path) = tab.and_then(|tab| dock.find_tab(&tab)) {
        dock.set_focused_node_and_surface(path.node_path());
    }
}

/// What taking a column out of a dock leaves.
struct Taken {
    column: SavedNode<CoreTab>,
    rest: SavedNode<CoreTab>,
    /// The column's share of the width it was taken from.
    share: f32,
}

fn holds_conversation(node: &SavedNode<CoreTab>) -> bool {
    match node {
        SavedNode::Split { first, second, .. } => {
            holds_conversation(first) || holds_conversation(second)
        }
        SavedNode::Tabs { tabs, .. } => tabs.contains(&CoreTab::Conversation),
    }
}

fn is_row(node: &SavedNode<CoreTab>) -> bool {
    matches!(
        node,
        SavedNode::Split {
            direction: SplitDirection::Horizontal,
            ..
        }
    )
}

/// The column at `side`: following the horizontal splits from the root towards that edge,
/// what is not itself a horizontal split.
fn outer_column(root: &SavedNode<CoreTab>, side: Side) -> Result<&SavedNode<CoreTab>, Unavailable> {
    let mut node = root;
    if !is_row(node) {
        return Err(Unavailable::NoColumn);
    }
    while let SavedNode::Split {
        direction: SplitDirection::Horizontal,
        first,
        second,
        ..
    } = node
    {
        node = match side {
            Side::Left => first,
            Side::Right => second,
        };
    }
    if holds_conversation(node) {
        Err(Unavailable::HoldsConversation)
    } else {
        Ok(node)
    }
}

/// Splits the column at `side` from `node`. The other panes keep the widths they had.
fn take_outer(
    node: SavedNode<CoreTab>,
    side: Side,
) -> Result<Taken, (Unavailable, SavedNode<CoreTab>)> {
    let SavedNode::Split {
        direction: SplitDirection::Horizontal,
        fraction,
        first,
        second,
    } = node
    else {
        return Err((Unavailable::NoColumn, node));
    };
    // `towards` is the child on the way to the edge, and `own` its share of this split.
    let (towards, away, own) = match side {
        Side::Left => (first, second, fraction),
        Side::Right => (second, first, 1.0 - fraction),
    };
    let put_back = |towards: SavedNode<CoreTab>, own: f32, away: SavedNode<CoreTab>| {
        let (first, second, fraction) = match side {
            Side::Left => (towards, away, own),
            Side::Right => (away, towards, 1.0 - own),
        };
        SavedNode::Split {
            direction: SplitDirection::Horizontal,
            fraction,
            first: Box::new(first),
            second: Box::new(second),
        }
    };
    if is_row(&towards) {
        return match take_outer(*towards, side) {
            Ok(Taken {
                column,
                rest,
                share,
            }) => {
                // What is left of the child keeps the width it had in this split.
                let kept = own * (1.0 - share);
                let own_after = kept / (kept + (1.0 - own));
                Ok(Taken {
                    column,
                    rest: put_back(rest, own_after, *away),
                    share: own * share,
                })
            }
            Err((why, towards)) => Err((why, put_back(towards, own, *away))),
        };
    }
    if holds_conversation(&towards) {
        return Err((
            Unavailable::HoldsConversation,
            put_back(*towards, own, *away),
        ));
    }
    Ok(Taken {
        column: *towards,
        rest: *away,
        share: own,
    })
}

/// `column` beside `rest` at `side`, with `share` of the width.
fn join(
    side: Side,
    share: f32,
    column: SavedNode<CoreTab>,
    rest: SavedNode<CoreTab>,
) -> SavedNode<CoreTab> {
    let (first, second, fraction) = match side {
        Side::Left => (column, rest, share),
        Side::Right => (rest, column, 1.0 - share),
    };
    SavedNode::Split {
        direction: SplitDirection::Horizontal,
        fraction,
        first: Box::new(first),
        second: Box::new(second),
    }
}

#[cfg(test)]
mod tests;
