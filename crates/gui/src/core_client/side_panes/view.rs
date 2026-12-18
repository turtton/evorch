//! What the person sees and does with the columns: the rail a folded column leaves, the
//! peek that shows it over the dock while the pointer is on the rail, and the buttons that
//! fold and unfold. A peek is only drawn: it is never in the dock and never saved.
use egui::{Align, Context, Id, Key, Layout, Order, Popup, Rect, Sense, Ui, UiBuilder, pos2, vec2};
use egui_dock::{AllowedSplits, DockArea, DockState, Node, NodeIndex, NodePath, SurfaceIndex};

use super::{SEPARATOR_MIN, Side, SidePanes, Stashed};
use crate::core_client::shell::CoreTab;
use crate::dock::child_path;
use crate::panes::tab_attention::PaneAttention;
use crate::theme::icons;
use crate::theme::text::muted;
use crate::theme::tokens::*;
use crate::theme::widgets::{accessible, ghost, icon_text};

/// How long the pointer rests on a rail icon before the peek opens, in seconds.
pub(super) const OPEN_DELAY: f64 = 0.3;
/// How long the pointer is off the rail and the peek before the peek closes, in seconds.
pub(super) const CLOSE_DELAY: f64 = 0.4;
pub const RAIL_WIDTH: f32 = ROW_DENSE + SP_2;
const PEEK_MIN_WIDTH: f32 = 192.0;
const PEEK_MAX_SHARE: f32 = 0.6;
const FOLD_BUTTON: f32 = 22.0;
/// The height of the row the left hide button has under the top tab bar when the tabs reach the
/// end of the bar: the button and a little room.
const FOLD_ROW: f32 = FOLD_BUTTON + SP_1;
/// How much narrower than the width it had (in points) the left column's separator must have
/// got in a frame for the pull to count.
const PULL_MIN: f32 = 0.01;
/// The height of the strip over a peek's tabs that holds its label and pin.
const PEEK_HEADER: f32 = TAB_HEIGHT + 2.0 * TAB_GAP;

/// Where the tabs drew themselves this frame, so that what is drawn over a tab bar can keep
/// off them. A tab bar reserves no room for it.
#[derive(Default, Clone)]
struct TabRects(Vec<Rect>);

fn tab_rects_id() -> Id {
    Id::unique("side-tab-rects")
}

/// Records the rectangle of a tab button the dock has just drawn: the part of it that shows,
/// as a tab scrolled out of its bar is not where it would be drawn.
pub(in crate::core_client) fn note_tab(ctx: &Context, rect: Rect) {
    if !rect.is_positive() {
        return;
    }
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<TabRects>(tab_rects_id())
            .0
            .push(rect);
    });
}

/// The row the left column's tab body gave the hide button this frame, when the tabs reach the
/// button's usual place.
#[derive(Clone, Copy)]
struct FoldRow(Rect);

impl Default for FoldRow {
    fn default() -> Self {
        Self(Rect::NOTHING)
    }
}

fn fold_row_id() -> Id {
    Id::unique("side-fold-row")
}

/// Where the left hide button goes, read before the dock is drawn: its usual place, at the end
/// of the left column's top tab bar, and the leaf whose body gives it a row of its own when the
/// tabs of that bar reach it (see [`reserve_fold_row`]).
#[derive(Debug, Clone, Copy)]
pub(in crate::core_client) struct FoldSlot {
    button: Rect,
    leaf: Rect,
}

/// The left column's own separator before the dock is drawn: the split whose first child is the
/// column and the share of it the column has.
#[derive(Debug, Clone, Copy)]
pub(in crate::core_client) struct EdgeSplit {
    path: NodePath,
    fraction: f32,
}

/// When the tabs of the left column's top bar reach the hide button's usual place, takes a row
/// of its own at the top of the body of the tab being drawn, if that body is the one `slot`
/// names. The tab bar reserves no room for the button and its tabs scroll and close under it,
/// so the button goes under the bar instead, where nothing it could be over is.
pub(in crate::core_client) fn reserve_fold_row(ui: &mut Ui, slot: Option<FoldSlot>) {
    let Some(slot) = slot else {
        return;
    };
    if !slot.leaf.contains(ui.max_rect().center()) {
        return;
    }
    let reached = ui
        .ctx()
        .data(|data| data.get_temp::<TabRects>(tab_rects_id()))
        .is_some_and(|tabs| crowded(&tabs, slot.button));
    if !reached {
        return;
    }
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), FOLD_ROW), Sense::hover());
    ui.ctx()
        .data_mut(|data| data.insert_temp(fold_row_id(), FoldRow(row)));
}

/// Whether a tab reaches `button`'s usual place, or the room kept round it.
fn crowded(tabs: &TabRects, button: Rect) -> bool {
    tabs.0.iter().any(|tab| tab.intersects(button.expand(SP_1)))
}

/// The hide button's usual place in the column `column`: at the end of its top tab bar, inside
/// it. A column too narrow to hold it and the tabs has none.
fn fold_button_rect(column: Rect) -> Option<Rect> {
    if column.width() < 4.0 * FOLD_BUTTON {
        return None;
    }
    let bar = TAB_HEIGHT + 2.0 * TAB_GAP;
    Some(Rect::from_center_size(
        pos2(
            column.max.x - SP_1 - FOLD_BUTTON / 2.0,
            column.min.y + bar / 2.0,
        ),
        vec2(FOLD_BUTTON, FOLD_BUTTON),
    ))
}

/// The id the main dock draws with, so a tab drag in it is told from other drags.
pub(in crate::core_client) const DOCK_ID: &str = "core-dock";

/// What a frame asks the screen to do with the columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::core_client) enum Event {
    /// Give the column back to the dock, with `tab` in front when there is one.
    Unfold(Side, Option<CoreTab>),
    Fold(Side),
}

/// A tab of a folded column as the rail shows it.
pub(in crate::core_client) struct RailTab {
    pub tab: CoreTab,
    pub icon: &'static str,
    pub name: String,
    pub attention: PaneAttention,
}

/// What the footer's button of one edge shows.
#[derive(Default)]
pub(in crate::core_client) struct ToggleState {
    /// Whether the column is in the dock.
    pub shown: bool,
    /// Why the button does nothing, when it does not.
    pub unavailable: Option<String>,
}

#[derive(Default)]
pub(in crate::core_client) struct SideToggles {
    pub right: ToggleState,
}

#[derive(Debug, Default)]
pub(super) struct Interaction {
    sides: [SideState; 2],
    dragging: bool,
    /// The width the dock would have with both columns open, from the last frame: 0 until
    /// one is drawn.
    pub(super) dock_width: f32,
}

#[derive(Debug, Default)]
struct SideState {
    /// The icon the pointer rests on, and since when (egui time).
    pending: Option<(CoreTab, f64)>,
    /// The icon the pointer is on in this frame.
    hovered: Option<CoreTab>,
    /// The peek was closed by Esc or a click while the pointer is still on an icon: it opens
    /// again only once the pointer has left the icons.
    suppressed: bool,
    peek: Option<Peek>,
    rail: Option<Rect>,
    peek_rect: Option<Rect>,
}

#[derive(Debug, Default)]
struct Peek {
    /// A click inside keeps the peek open until a click outside or Esc.
    held: bool,
    /// Since when (egui time) the pointer has been off the rail and the peek.
    left_at: Option<f64>,
    /// An attempt to drag a tab was made: the way to move tabs is shown.
    toast: bool,
}

impl Interaction {
    pub fn is_peeking(&self, side: Side) -> bool {
        self.sides[side.index()].peek.is_some()
    }

    pub fn forget(&mut self, side: Side) {
        self.sides[side.index()] = SideState::default();
    }
}

impl SidePanes {
    /// Whether a peek is open at `side`: `Some(held)`.
    #[cfg(test)]
    pub fn peek_state(&self, side: Side) -> Option<bool> {
        self.ui.sides[side.index()]
            .peek
            .as_ref()
            .map(|peek| peek.held)
    }

    pub(in crate::core_client) fn toggles(&self, dock: &DockState<CoreTab>) -> SideToggles {
        let state = |side| ToggleState {
            shown: !self.is_folded(side),
            unavailable: if self.is_folded(side) {
                None
            } else {
                Self::can_fold(dock, side).err().map(|why| why.reason(side))
            },
        };
        SideToggles {
            right: state(Side::Right),
        }
    }

    /// At the start of a frame: a tab being dragged in the dock closes the peeks and keeps
    /// the rails from opening one (the drop targets stay uncovered); Esc closes them, and a
    /// click settles whether one stays open (inside) or goes (outside, while held).
    pub(in crate::core_client) fn begin_frame(&mut self, ctx: &Context, dock: &DockState<CoreTab>) {
        ctx.data_mut(|data| {
            data.remove_temp::<TabRects>(tab_rects_id());
            data.remove_temp::<FoldRow>(fold_row_id());
        });
        let dragging = dock_tab_dragged(ctx, dock);
        self.ui.dragging = dragging;
        if dragging {
            for side in Side::BOTH {
                self.ui.forget(side);
            }
            return;
        }
        let escape = ctx.input(|input| input.key_pressed(Key::Escape)) && !Popup::is_any_open(ctx);
        let press = ctx.input(|input| {
            input
                .pointer
                .primary_pressed()
                .then(|| input.pointer.interact_pos())
                .flatten()
        });
        // A modal or a menu over the peek takes the click: it is not one outside.
        let covered = press.is_some_and(|pos| {
            ctx.layer_id_at(pos)
                .is_some_and(|layer| layer.order > Order::Middle)
        });
        for state in &mut self.ui.sides {
            let Some(peek) = &mut state.peek else {
                continue;
            };
            if escape {
                state.peek = None;
                state.suppressed = true;
                continue;
            }
            let Some(pos) = press else {
                continue;
            };
            let inside = [state.rail, state.peek_rect]
                .into_iter()
                .flatten()
                .any(|rect| rect.contains(pos));
            if inside {
                peek.held = true;
                peek.left_at = None;
            } else if peek.held && !covered {
                state.peek = None;
                state.suppressed = true;
            }
        }
    }

    /// The rail of the folded column at `side`: the button that unfolds it, then the tabs'
    /// icons by leaf. Resting on an icon opens the peek (see [`Self::show_peeks`]); a click
    /// unfolds the column with that tab in front.
    pub(in crate::core_client) fn show_rail(
        &mut self,
        ui: &mut Ui,
        side: Side,
        tabs: &[Vec<RailTab>],
        events: &mut Vec<Event>,
    ) {
        let Some(stashed) = self.stashed[side.index()].as_ref() else {
            return;
        };
        let peeking = self.ui.sides[side.index()].peek.is_some();
        let fronts = stashed.fronts();
        let id = Id::unique(("side-rail", side));
        let panel = match side {
            Side::Left => egui::Panel::left(id),
            Side::Right => egui::Panel::right(id),
        };
        let mut hovered = None;
        let response = panel
            .resizable(false)
            .exact_size(RAIL_WIDTH)
            .frame(
                egui::Frame::new()
                    .fill(palette().CANVAS)
                    .inner_margin(egui::Margin::symmetric(0, SP_1 as i8)),
            )
            .show(ui, |ui| {
                ui.with_layout(Layout::top_down(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.y = TAB_GAP;
                    let label = format!("Show {} panels", side.name());
                    let icon = match side {
                        Side::Left => icons::SIDEBAR,
                        Side::Right => icons::SQUARE_HALF,
                    };
                    if rail_button(ui, icon, &label, false, PaneAttention::None).clicked() {
                        events.push(Event::Unfold(side, None));
                    }
                    for leaf in tabs {
                        separator(ui);
                        for rail in leaf {
                            let selected = peeking && fronts.contains(&rail.tab);
                            let response =
                                rail_button(ui, rail.icon, &rail.name, selected, rail.attention);
                            if response.hovered() {
                                hovered = Some(rail.tab);
                            }
                            if response.clicked() {
                                events.push(Event::Unfold(side, Some(rail.tab)));
                            }
                        }
                    }
                });
            });
        let state = &mut self.ui.sides[side.index()];
        state.rail = Some(response.response.rect);
        state.hovered = hovered;
    }

    /// The button that hides an open outer column, at the end of its top tab bar. Only a
    /// column that can be folded has one. When the tabs reach the end of the bar the right
    /// column's is left out, as the footer's button hides that column in any case; the left
    /// column's has nothing else, so it moves to the row its tab body kept for it under the bar
    /// (see [`reserve_fold_row`]) and is never over a tab.
    pub(in crate::core_client) fn show_fold_buttons(
        &self,
        ui: &mut Ui,
        dock: &DockState<CoreTab>,
        events: &mut Vec<Event>,
    ) {
        for side in Side::BOTH {
            if self.is_folded(side) || Self::can_fold(dock, side).is_err() {
                continue;
            }
            let Some(rect) = column_rect(dock, side) else {
                continue;
            };
            let Some(usual) = fold_button_rect(rect) else {
                continue;
            };
            let row = ui
                .ctx()
                .data(|data| data.get_temp::<FoldRow>(fold_row_id()))
                .filter(|_| side == Side::Left);
            let reached = ui
                .ctx()
                .data(|data| data.get_temp::<TabRects>(tab_rects_id()))
                .is_some_and(|tabs| crowded(&tabs, usual));
            let button = match row {
                Some(FoldRow(row)) => Rect::from_center_size(
                    pos2(
                        usual.center().x.min(row.max.x - FOLD_BUTTON / 2.0),
                        row.center().y,
                    ),
                    usual.size(),
                ),
                None if reached => continue,
                None => usual,
            };
            let label = format!("Hide {} panels", side.name());
            let icon = match side {
                Side::Left => icons::ARROW_LINE_LEFT,
                Side::Right => icons::ARROW_LINE_RIGHT,
            };
            // The button's padding would make it wider than the room it is given and reach over
            // the column's edge: it is exactly `button`, which lies inside the column.
            let response = ui
                .scope_builder(UiBuilder::new().max_rect(button), |ui| {
                    ui.spacing_mut().button_padding = vec2(0.0, 0.0);
                    ui.add(ghost(icon_text(icon)).min_size(button.size()))
                })
                .inner;
            accessible(&response, &label);
            if response.on_hover_text(label).clicked() {
                events.push(Event::Fold(side));
            }
        }
    }

    /// Where the left hide button goes and which leaf's body gives it a row when the tabs reach
    /// it, from what the dock drew last. `None` when the column is folded or cannot be.
    pub(in crate::core_client) fn fold_slot(&self, dock: &DockState<CoreTab>) -> Option<FoldSlot> {
        let side = Side::Left;
        if self.is_folded(side) || Self::can_fold(dock, side).is_err() {
            return None;
        }
        let (column, _) = outer_column(dock, side);
        let button = fold_button_rect(subtree_rect(dock, column)?)?;
        let leaf = first_shown_leaf(dock, column)?;
        Some(FoldSlot { button, leaf })
    }

    /// The split at the left column's own separator, before the dock is drawn; `None` when the
    /// dock has no such split.
    pub(in crate::core_client) fn left_edge(dock: &DockState<CoreTab>) -> Option<EdgeSplit> {
        let (_, path) = outer_column(dock, Side::Left);
        let path = path?;
        match dock.node(path) {
            Ok(Node::Horizontal(split)) => Some(EdgeSplit {
                path,
                fraction: split.fraction,
            }),
            _ => None,
        }
    }

    /// Folds the left column once its separator, pulled left, makes it as narrow as it can be,
    /// as the hide button does. The separator and the junction where it crosses the column's
    /// own top/bottom separator move the same split, so the pull is read off that split:
    /// `before` is its share read before the dock was drawn, and a pull counts when the pointer
    /// is dragging left and the share is smaller than it was (the share, as far as the dock
    /// would have kept it anyway, so that its own clamping is no pull). A drag of anything else
    /// (the body, a tab, the window's edge) leaves the share as it was, and never folds.
    pub(in crate::core_client) fn fold_on_narrowest_drag(
        &self,
        ctx: &Context,
        dock: &DockState<CoreTab>,
        before: Option<EdgeSplit>,
        events: &mut Vec<Event>,
    ) {
        let side = Side::Left;
        let Some(before) = before else {
            return;
        };
        let pulling_left = ctx.input(|input| {
            input.pointer.primary_down()
                && input.pointer.is_decidedly_dragging()
                && input.pointer.delta().x < 0.0
        });
        if !pulling_left
            || self.ui.dragging
            || self.is_folded(side)
            || Self::can_fold(dock, side).is_err()
        {
            return;
        }
        let Ok(Node::Horizontal(split)) = dock.node(before.path) else {
            return;
        };
        let width = split.rect.width();
        if width <= 0.0 {
            return;
        }
        // What the dock keeps of the split either side, whatever the share says.
        let least = (SEPARATOR_MIN / width).min(1.0);
        let most = 1.0 - least;
        let (least, most) = (least.min(most), most.max(least));
        let was = before.fraction.clamp(least, most);
        let pulled = (was - split.fraction) * width > PULL_MIN;
        if pulled && split.fraction * width <= SEPARATOR_MIN + 1.0 {
            events.push(Event::Fold(side));
        }
    }

    /// Opens, switches and closes the peeks by the pointer, then draws the open ones over
    /// `dock_rect`. A peek is the folded column in its own dock, with no tab dragged or split.
    pub(in crate::core_client) fn show_peeks(
        &mut self,
        ctx: &Context,
        dock_rect: Rect,
        viewer: &mut impl egui_dock::TabViewer<Tab = CoreTab>,
        events: &mut Vec<Event>,
    ) {
        let now = ctx.input(|input| input.time);
        let pointer = ctx.input(|input| input.pointer.hover_pos());
        let busy = Popup::is_any_open(ctx);
        let shares = Side::BOTH.map(|side| (side, self.share_in_dock(side)));
        let Self { stashed, ui } = self;
        let rails: f32 = ui
            .sides
            .iter()
            .zip(stashed.iter())
            .filter(|(_, column)| column.is_some())
            .map(|(state, _)| state.rail.map_or(RAIL_WIDTH, |rail| rail.width()))
            .sum();
        ui.dock_width = dock_rect.width() + rails;
        let dragging = ui.dragging;
        for side in Side::BOTH {
            let Some(column) = stashed[side.index()].as_mut() else {
                continue;
            };
            let state = &mut ui.sides[side.index()];
            let hovered = state.hovered.take();
            let timing = Timing {
                now,
                pointer,
                busy,
                dragging,
            };
            tick(ctx, &timing, hovered, column, state);
            if state.peek.is_none() {
                state.peek_rect = None;
                continue;
            }
            let share = shares[side.index()].1;
            let width = peek_width(share, dock_rect.width());
            let rect = match side {
                Side::Left => Rect::from_min_size(dock_rect.min, vec2(width, dock_rect.height())),
                Side::Right => Rect::from_min_size(
                    pos2(dock_rect.max.x - width, dock_rect.min.y),
                    vec2(width, dock_rect.height()),
                ),
            };
            state.peek_rect = Some(rect);
            if draw_peek(ctx, side, rect, column, state, viewer) {
                events.push(Event::Unfold(side, None));
            }
        }
    }
}

/// The width of a peek over a dock `dock_width` wide: the column's share, at least
/// [`PEEK_MIN_WIDTH`] and at most [`PEEK_MAX_SHARE`] of the dock, and never wider than the
/// dock itself, however narrow it is.
pub(super) fn peek_width(share: f32, dock_width: f32) -> f32 {
    let dock_width = dock_width.max(0.0);
    let least = PEEK_MIN_WIDTH.min(dock_width);
    let most = (dock_width * PEEK_MAX_SHARE).max(least);
    (share * dock_width).clamp(least, most)
}

/// What the timing of a frame reads, in egui time so that a test steps it.
struct Timing {
    now: f64,
    pointer: Option<egui::Pos2>,
    /// A menu or popup is open: nothing closes under it.
    busy: bool,
    dragging: bool,
}

fn tick(
    ctx: &Context,
    timing: &Timing,
    hovered: Option<CoreTab>,
    column: &mut Stashed,
    state: &mut SideState,
) {
    let Timing {
        now,
        pointer,
        busy,
        dragging,
    } = *timing;
    let in_zone = pointer.is_some_and(|pos| {
        [state.rail, state.peek_rect]
            .into_iter()
            .flatten()
            .any(|rect| rect.contains(pos))
    });
    if hovered.is_none() {
        state.suppressed = false;
    }
    match &mut state.peek {
        None => match hovered.filter(|_| !dragging && !state.suppressed) {
            Some(tab) => {
                let since = match state.pending {
                    Some((pending, since)) if pending == tab => since,
                    _ => {
                        state.pending = Some((tab, now));
                        now
                    }
                };
                let waited = now - since;
                if waited >= OPEN_DELAY {
                    column.bring_forward(tab);
                    state.peek = Some(Peek::default());
                    state.pending = None;
                } else {
                    ctx.request_repaint_after_secs((OPEN_DELAY - waited) as f32);
                }
            }
            None => state.pending = None,
        },
        Some(peek) => {
            if let Some(tab) = hovered {
                column.bring_forward(tab);
            }
            if peek.held {
                return;
            }
            if in_zone || busy {
                peek.left_at = None;
                return;
            }
            let left = *peek.left_at.get_or_insert(now);
            if now - left >= CLOSE_DELAY {
                state.peek = None;
            } else {
                ctx.request_repaint_after_secs((CLOSE_DELAY - (now - left)) as f32);
            }
        }
    }
}

/// Draws the peek of `column` in `rect`; returns whether "Keep open" was pressed.
fn draw_peek(
    ctx: &Context,
    side: Side,
    rect: Rect,
    column: &mut Stashed,
    state: &mut SideState,
    viewer: &mut impl egui_dock::TabViewer<Tab = CoreTab>,
) -> bool {
    let mut keep = false;
    let tab_bars: Vec<Rect> = column
        .dock
        .iter_leaves()
        .map(|(_, leaf)| {
            Rect::from_min_size(
                leaf.rect.min,
                vec2(leaf.rect.width(), TAB_HEIGHT + 2.0 * TAB_GAP),
            )
        })
        .collect();
    if let Some(peek) = &mut state.peek
        && ctx.input(|input| input.pointer.is_decidedly_dragging())
        && let Some(origin) = ctx.input(|input| input.pointer.press_origin())
        && tab_bars.iter().any(|bar| bar.contains(origin))
    {
        peek.toast = true;
        peek.held = true;
    }
    let toast = state.peek.as_ref().is_some_and(|peek| peek.toast);
    egui::Area::new(Id::unique(("side-peek", side)))
        .order(Order::Middle)
        .fixed_pos(rect.min)
        .constrain(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(palette().CANVAS)
                .stroke(egui::Stroke::new(1.0, palette().BORDER))
                .shadow(ui.style().visuals.popup_shadow)
                .show(ui, |ui| {
                    // The dock paints into the rectangle without taking its space.
                    let (body, _) = ui.allocate_exact_size(rect.size(), Sense::hover());
                    let (header, tabs) = body.split_top_bottom_at_y(body.min.y + PEEK_HEADER);
                    keep |= peek_header(ui, side, header);
                    ui.scope_builder(UiBuilder::new().max_rect(tabs), |ui| {
                        DockArea::new(&mut column.dock)
                            .id(Id::unique(("side-peek-dock", side)))
                            .style(crate::theme::dock::dock_style(ui.style()))
                            .show_leaf_close_all_buttons(false)
                            .draggable_tabs(false)
                            .allowed_splits(AllowedSplits::None)
                            .show_inside(ui, viewer);
                    });
                });
        });
    if toast {
        keep |= peek_toast(ctx, side, rect);
    }
    keep
}

/// "Peek" and the pin, in a strip of their own over the tabs.
fn peek_header(ui: &mut Ui, side: Side, area: Rect) -> bool {
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(area.shrink2(vec2(SP_1, 0.0)))
            .layout(Layout::right_to_left(Align::Center)),
        |ui| {
            let label = format!("Keep {} panels open", side.name());
            let pin = ui.add(
                ghost(icon_text(icons::PUSH_PIN).color(palette().ACCENT))
                    .min_size(vec2(FOLD_BUTTON, FOLD_BUTTON)),
            );
            accessible(&pin, &label);
            let pressed = pin.on_hover_text(label).clicked();
            ui.label(muted("Peek"));
            pressed
        },
    )
    .inner
}

/// Why a tab did not move, with the button that does what is needed first.
fn peek_toast(ctx: &Context, side: Side, rect: Rect) -> bool {
    egui::Area::new(Id::unique(("side-peek-toast", side)))
        .order(Order::Middle)
        .pivot(egui::Align2::LEFT_BOTTOM)
        .fixed_pos(pos2(rect.min.x + SP_2, rect.max.y - SP_2))
        .constrain(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(palette().OVERLAY)
                .stroke(egui::Stroke::new(1.0, palette().BORDER))
                .corner_radius(egui::CornerRadius::same(R_MD))
                .inner_margin(egui::Margin::same(SP_2 as i8))
                .show(ui, |ui| {
                    ui.set_max_width(rect.width() - 4.0 * SP_2);
                    ui.label(
                        "Tabs can't be moved or split in a peek. Keep the column open to rearrange it.",
                    );
                    ui.button("Keep open").clicked()
                })
                .inner
        })
        .inner
}

fn separator(ui: &mut Ui) {
    ui.add_space(SP_1);
    let (rect, _) = ui.allocate_exact_size(vec2(20.0, 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, palette().BORDER);
    ui.add_space(SP_1);
}

/// An icon button of the rail, with the dot of what needs attention in the tab.
fn rail_button(
    ui: &mut Ui,
    icon: &str,
    label: &str,
    selected: bool,
    attention: PaneAttention,
) -> egui::Response {
    let response = ui.add(
        ghost(icon_text(icon))
            .selected(selected)
            .min_size(vec2(ROW_DENSE, ROW_DENSE)),
    );
    accessible(&response, label);
    if let Some(color) = attention.color() {
        let center = response.rect.right_top() + vec2(-6.0, 6.0);
        ui.painter()
            .circle(center, 3.5, color, egui::Stroke::new(2.0, palette().CANVAS));
    }
    response.on_hover_text(label)
}

/// The node of the outermost column at `side` and the split that has it as its outer child
/// (none when the dock is not split sideways).
fn outer_column(dock: &DockState<CoreTab>, side: Side) -> (NodePath, Option<NodePath>) {
    let mut path = NodePath::new(SurfaceIndex::main(), NodeIndex::root());
    let mut parent = None;
    while let Ok(Node::Horizontal(_)) = dock.node(path) {
        parent = Some(path);
        path = child_path(path, side == Side::Left);
    }
    (path, parent)
}

/// The rectangle of the outermost column at `side`, from what the dock drew last frame.
fn column_rect(dock: &DockState<CoreTab>, side: Side) -> Option<Rect> {
    subtree_rect(dock, outer_column(dock, side).0)
}

/// The rectangle of the first leaf, from the top, of the column at `path` that is shown with a
/// body: one the dock has not collapsed to its tab bar, with a tab to draw.
fn first_shown_leaf(dock: &DockState<CoreTab>, path: NodePath) -> Option<Rect> {
    match dock.node(path).ok()? {
        Node::Leaf(leaf) => (!leaf.collapsed && !leaf.tabs.is_empty() && leaf.rect.is_positive())
            .then_some(leaf.rect),
        Node::Horizontal(_) | Node::Vertical(_) => first_shown_leaf(dock, child_path(path, true))
            .or_else(|| first_shown_leaf(dock, child_path(path, false))),
        Node::Empty => None,
    }
}

fn subtree_rect(dock: &DockState<CoreTab>, path: NodePath) -> Option<Rect> {
    match dock.node(path).ok()? {
        Node::Leaf(leaf) => leaf.rect.is_positive().then_some(leaf.rect),
        Node::Horizontal(_) | Node::Vertical(_) => {
            let first = subtree_rect(dock, child_path(path, true));
            let second = subtree_rect(dock, child_path(path, false));
            match (first, second) {
                (Some(first), Some(second)) => Some(first.union(second)),
                (one, None) | (None, one) => one,
            }
        }
        Node::Empty => None,
    }
}

/// Whether a tab of the dock is being dragged: the dock gives the button of each tab an id
/// from its own, and egui knows which widget is dragged.
fn dock_tab_dragged(ctx: &Context, dock: &DockState<CoreTab>) -> bool {
    let Some(dragged) = ctx.dragged_id() else {
        return false;
    };
    if !ctx.input(|input| input.pointer.is_decidedly_dragging()) {
        return false;
    }
    let dock_id = Id::unique(DOCK_ID);
    dock.iter_surfaces_indexed().any(|(surface, content)| {
        let Some(tree) = content.node_tree() else {
            return false;
        };
        tree.iter().enumerate().any(|(node, content)| {
            let Node::Leaf(leaf) = content else {
                return false;
            };
            (0..leaf.tabs.len()).any(|tab| {
                dock_id
                    .with((surface, "surface"))
                    .with((NodeIndex(node), "node"))
                    .with((tab, "tab"))
                    == dragged
            })
        })
    })
}
