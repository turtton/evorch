//! Sidebar pieces drawn from plain values, shared by the embedded workbench and the
//! core client: neither the event bus nor the core's protocol reaches them.
//!
//! The project tree's toolbar, project rows and thread-row parts live here; each GUI
//! turns its own records into these views and maps the returned clicks to its actions.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use egui::collapsing_header::CollapsingState;
use egui::{
    Align, Color32, Layout, Rect, Response, RichText, Role, Sense, Stroke, Ui, UiBuilder,
    WidgetInfo,
};

use super::phase_glyph::{GLYPH_SIZE, Glyph, glyph};
use crate::theme::icons;
use crate::theme::text::medium;
use crate::theme::text::muted;
use crate::theme::tokens::{
    FONT_ICON, FONT_SMALL, Palette, ROW_DENSE, SP_1, SP_2, ThreadRunPhase, palette, phase_color,
    phase_hint, phase_label,
};
use crate::theme::widgets::{
    RowTone, accessible, compact_row, ghost, icon_button, icon_text, pending_button, row_title,
};

/// Side of the square pin/archive action buttons.
pub const ACTION_SIZE: f32 = ROW_DENSE - SP_1;

/// Top-level families a project shows before, and per, "See more".
pub const FAMILY_PAGE: usize = 5;

/// Horizontal step per tree level; also the width of the caret and kind slots.
pub const INDENT: f32 = 16.0;

/// Extra space separating a family with children from its neighbours.
pub const FAMILY_GAP: f32 = SP_1;

/// What a thread asks of the user, by kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attention {
    pub question: bool,
    pub approval: bool,
    pub unread: bool,
    /// Another process works on the thread.
    pub external: bool,
}

/// What a row asks of the user, strongest first: an unanswered question, then
/// an approval, then an unread report, then work another process does. The
/// derived order is the priority, so resolving takes the maximum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowAttention {
    #[default]
    Normal,
    ExternalWorking,
    Unread,
    Approval,
    Question,
}

impl Attention {
    pub fn merge(self, other: Self) -> Self {
        Self {
            question: self.question || other.question,
            approval: self.approval || other.approval,
            unread: self.unread || other.unread,
            external: self.external || other.external,
        }
    }

    /// The person has to answer or approve something.
    pub const fn asks(self) -> bool {
        self.question || self.approval
    }

    pub fn resolve(self) -> RowAttention {
        [
            (self.question, RowAttention::Question),
            (self.approval, RowAttention::Approval),
            (self.unread, RowAttention::Unread),
            (self.external, RowAttention::ExternalWorking),
        ]
        .into_iter()
        .find_map(|(set, level)| set.then_some(level))
        .unwrap_or_default()
    }
}

impl RowAttention {
    /// The title color, surface and stripe of a row in this state; none for a
    /// normal row, which keeps the shared row style.
    pub fn colors(self, p: &Palette) -> Option<(Color32, RowTone)> {
        let (fg, surface) = match self {
            Self::Normal => return None,
            Self::ExternalWorking => (p.EXTERNAL_WORKING_FG, p.EXTERNAL_WORKING_SURFACE),
            Self::Unread => (p.UNREAD_FG, p.UNREAD_SURFACE),
            Self::Approval => (p.WARNING_FG, p.WARNING_SURFACE),
            Self::Question => (p.QUESTION_FG, p.QUESTION_SURFACE),
        };
        Some((
            fg,
            RowTone {
                surface,
                stripe: fg,
            },
        ))
    }
}

pub const QUESTION_NOTE: &str = "Answer needed: this thread has an unanswered question";
pub const QUESTION_HIDDEN_NOTE: &str =
    "Answer needed: a collapsed child thread has an unanswered question";
pub const APPROVAL_NOTE: &str = "Approval needed: a tool call is waiting";
pub const APPROVAL_HIDDEN_NOTE: &str =
    "Approval needed: a tool call is waiting in a collapsed child thread";

/// What a Done row says, in place of its check, when the learning from its root run failed or
/// was interrupted.
pub const LEARNING_FAILED_NOTE: &str = "Learning failed or interrupted";
/// What the bulb of a row says, between the state it stands for and the stage, while the
/// learning from its root run is in progress.
pub const LEARNING_PROGRESS_NOTE: &str = "Learning in progress";
pub const UNREAD_NOTE: &str = "Unread report";
pub const UNREAD_HIDDEN_NOTE: &str = "Unread report in a collapsed child thread";
pub const EXTERNAL_NOTE: &str = "Working in another window or process";
pub const EXTERNAL_HIDDEN_NOTE: &str =
    "A collapsed child thread is working in another window or process";

/// The words for a row's state, for its tooltip and accessible name: the
/// strongest state, saying whether it is the row's own or a collapsed child's.
pub fn attention_note(own: Attention, hidden: Attention) -> Option<&'static str> {
    [
        (
            own.question,
            hidden.question,
            QUESTION_NOTE,
            QUESTION_HIDDEN_NOTE,
        ),
        (
            own.approval,
            hidden.approval,
            APPROVAL_NOTE,
            APPROVAL_HIDDEN_NOTE,
        ),
        (own.unread, hidden.unread, UNREAD_NOTE, UNREAD_HIDDEN_NOTE),
        (
            own.external,
            hidden.external,
            EXTERNAL_NOTE,
            EXTERNAL_HIDDEN_NOTE,
        ),
    ]
    .into_iter()
    .find_map(|(own, hidden, note, hidden_note)| {
        if own {
            Some(note)
        } else {
            hidden.then_some(hidden_note)
        }
    })
}

/// What a collapsed row hides, so collapsing a family never hides work that
/// needs the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hidden {
    pub count: usize,
    pub running: bool,
    pub attention: Attention,
}

/// Rolls up the descendants of `rows[index]`: the following rows deeper than it.
/// `state` says whether a row runs and what it asks of the user.
pub fn roll_up<T>(
    rows: &[(T, usize)],
    index: usize,
    state: impl Fn(&T) -> (bool, Attention),
) -> Hidden {
    let depth = rows[index].1;
    rows[index + 1..]
        .iter()
        .take_while(|(_, next)| *next > depth)
        .fold(Hidden::default(), |hidden, (row, _)| {
            let (running, attention) = state(row);
            Hidden {
                count: hidden.count + 1,
                running: hidden.running || running,
                attention: hidden.attention.merge(attention),
            }
        })
}

/// Orders `items` as a tree, depth first in item order: each root (an item
/// without a parent, or whose parent is not among `items`) is followed by its
/// descendants. Returns `(item index, depth)` per row. Every item appears once,
/// even when parent links are corrupt or cyclic.
pub fn nest<'k, T, K>(
    items: &'k [T],
    id: impl Fn(&'k T) -> &'k K,
    parent: impl Fn(&'k T) -> Option<&'k K>,
) -> Vec<(usize, usize)>
where
    T: 'k,
    K: Hash + Eq + ?Sized + 'k,
{
    let parents: Vec<Option<&K>> = items.iter().map(&parent).collect();
    let shown: HashSet<&K> = items.iter().map(&id).collect();
    let mut children: HashMap<&K, Vec<usize>> = HashMap::new();
    for (row, parent) in parents.iter().enumerate() {
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(row);
        }
    }

    let mut seen = HashSet::new();
    let mut output = Vec::with_capacity(items.len());
    let mut pending = Vec::new();
    // Depth-first in row order; an item already placed is skipped, which also
    // keeps cyclic parent links from looping.
    let mut place = |start: usize| {
        if seen.contains(id(&items[start])) {
            return;
        }
        pending.push((start, 0));
        while let Some((row, depth)) = pending.pop() {
            let key = id(&items[row]);
            if !seen.insert(key) {
                continue;
            }
            output.push((row, depth));
            if let Some(rows) = children.get(key) {
                pending.extend(rows.iter().rev().map(|&child| (child, depth + 1)));
            }
        }
    };
    for (row, parent) in parents.iter().enumerate() {
        if parent.is_none_or(|parent| !shown.contains(parent)) {
            place(row);
        }
    }
    // Corrupt or cyclic parent links still leave every item reachable.
    for row in 0..items.len() {
        place(row);
    }
    output
}

/// Keeps the first `limit` top-level families plus any later family with a
/// member matching `keep`; returns the kept rows and the hidden family count.
pub fn limit_families<T: Copy>(
    rows: &[(T, usize)],
    limit: usize,
    keep: impl Fn(&T) -> bool,
) -> (Vec<(T, usize)>, usize) {
    let mut kept = Vec::with_capacity(rows.len());
    let mut hidden = 0;
    let families = rows.chunk_by(|_, (_, depth)| *depth > 0);
    for (index, family) in families.enumerate() {
        if index < limit || family.iter().any(|(row, _)| keep(row)) {
            kept.extend_from_slice(family);
        } else {
            hidden += 1;
        }
    }
    (kept, hidden)
}

/// Where a project's "See more" limit is kept in egui's temporary data.
pub fn family_limit_id(project: impl Hash + std::fmt::Debug) -> egui::Id {
    egui::Id::unique(("sidebar-project-family-limit", project))
}

/// A family with children is set apart from the rows around it; childless
/// roots stay packed together.
pub fn family_gap_before<T>(rows: &[(T, usize)], index: usize) -> bool {
    let starts_family = rows.get(index).is_some_and(|(_, depth)| *depth == 0);
    let has_children = rows.get(index + 1).is_some_and(|(_, depth)| *depth > 0);
    let follows_children = index
        .checked_sub(1)
        .and_then(|previous| rows.get(previous))
        .is_some_and(|(_, depth)| *depth > 0);
    starts_family && index > 0 && (has_children || follows_children)
}

/// Tree guides per row. At `level` (1..=depth) the branch continues below a row
/// when a later row at that level follows before the tree climbs above it.
///
/// Built in O(rows). A row's guides are read sparsely: whether its own branch
/// continues in O(1), and the ancestor levels that continue by walking only
/// those levels, so the work follows the lines drawn rather than the depth,
/// and rows that are not drawn cost nothing.
pub struct TreeRails {
    depths: Vec<usize>,
    /// Next later row at the same depth or shallower.
    next_at_most: Vec<Option<usize>>,
    /// Next later row strictly shallower.
    next_shallower: Vec<Option<usize>>,
}

impl TreeRails {
    pub fn new<T>(rows: &[(T, usize)]) -> Self {
        let depths: Vec<usize> = rows.iter().map(|(_, depth)| *depth).collect();
        // Monotonic stacks from the end: the top is the nearest candidate.
        let next = |pops: fn(usize, usize) -> bool| {
            let mut stack: Vec<usize> = Vec::new();
            let mut next = vec![None; depths.len()];
            for index in (0..depths.len()).rev() {
                while stack
                    .last()
                    .is_some_and(|&top| pops(depths[top], depths[index]))
                {
                    stack.pop();
                }
                next[index] = stack.last().copied();
                stack.push(index);
            }
            next
        };
        Self {
            next_at_most: next(|top, row| top > row),
            next_shallower: next(|top, row| top >= row),
            depths,
        }
    }

    /// Whether the row's own branch (its deepest level) continues below it.
    pub fn own_continues(&self, index: usize) -> bool {
        let depth = self.depths[index];
        depth > 0 && self.next_at_most[index].is_some_and(|next| self.depths[next] == depth)
    }

    /// The ancestor levels (shallower than the row, at least 1) whose branch
    /// continues below the row, deepest first. For a level, the first later row
    /// at or above it lies on the chain of strictly shallower rows, and the
    /// level continues exactly when that row sits on it, so the levels are the
    /// depths on the chain.
    pub fn continuing_ancestors(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.next_shallower[index], |&row| self.next_shallower[row])
            .map(|row| self.depths[row])
            .take_while(|&level| level >= 1)
    }
}

pub fn rail_stroke() -> Stroke {
    // BORDER nearly vanishes on the black sidebar; a dimmed muted text tone
    // stays visible in both palettes without competing with titles.
    Stroke::new(1.0, palette().TEXT_MUTED.gamma_multiply(0.45))
}

/// Paints the rails left of `slot` (the row's caret slot): pass-through lines
/// for ancestor branches that continue, and an elbow joining this row to its
/// parent's rail.
pub fn paint_rails(
    ui: &Ui,
    slot: Rect,
    depth: usize,
    rails: &TreeRails,
    index: usize,
    row_gap: f32,
) {
    if depth == 0 {
        return;
    }
    let painter = ui.painter();
    let stroke = rail_stroke();
    let top = slot.top() - row_gap / 2.0;
    let bottom = slot.bottom() + row_gap / 2.0;
    let middle = painter.round_to_pixel_center(slot.center().y);
    let rail_x = |level: usize| {
        painter.round_to_pixel_center(slot.left() - (depth - level) as f32 * INDENT - INDENT / 2.0)
    };
    for level in rails.continuing_ancestors(index) {
        painter.vline(rail_x(level), top..=bottom, stroke);
    }
    let x = rail_x(depth);
    painter.vline(
        x,
        top..=if rails.own_continues(index) {
            bottom
        } else {
            middle
        },
        stroke,
    );
    painter.hline(x..=slot.left(), middle, stroke);
}

/// Why a thread hangs under its parent in the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchKind {
    /// A worker run escalated its task to this orchestrator conversation.
    Escalation,
    /// The user forked the parent conversation.
    Fork,
    /// An independent Orchestrator thread its lead manages (ADR 0044).
    Lane,
}

pub fn branch_kind_icon(ui: &Ui, slot: Rect, response: Response, kind: BranchKind) {
    let (icon, label, hint) = match kind {
        BranchKind::Escalation => (
            icons::ARROW_FAT_LINE_UP,
            "Escalated thread",
            "Escalated: a worker run handed its task to this orchestrator thread",
        ),
        BranchKind::Fork => (
            icons::GIT_FORK,
            "Forked thread",
            "Forked from its parent thread",
        ),
        BranchKind::Lane => (
            icons::STACK,
            "Lane thread",
            "Lane: an independent Orchestrator thread managed by its lead. It follows the lead's pin and archive.",
        ),
    };
    ui.painter().text(
        slot.center(),
        egui::Align2::CENTER_CENTER,
        icon,
        egui::FontId::proportional(FONT_SMALL),
        palette().TEXT_MUTED,
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, label));
    response.on_hover_text(hint);
}

/// What the leading part of a tree row draws: its indent, caret, rails and kind.
pub struct TreeRowLead<'a> {
    pub rails: &'a TreeRails,
    /// The row's index in the rows `rails` was built from.
    pub index: usize,
    pub depth: usize,
    pub has_children: bool,
    /// Shown when the row hangs under a parent.
    pub kind: Option<BranchKind>,
    /// The visible area; rows outside it paint no rails.
    pub clip: Rect,
    /// The vertical gap between rows, which the rails bridge.
    pub row_gap: f32,
}

/// Draws the indent and the caret slot of a tree row with its rails, inside the row's
/// horizontal layout, and returns the slot.
fn branch_slot(ui: &mut Ui, lead: &TreeRowLead<'_>, sense: Sense) -> (Rect, Response) {
    let TreeRowLead {
        rails,
        index,
        depth,
        clip,
        row_gap,
        ..
    } = *lead;
    ui.spacing_mut().item_spacing.x = SP_1;
    ui.spacing_mut().button_padding.x = SP_1;
    ui.add_space(depth as f32 * INDENT);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(INDENT, ROW_DENSE), sense);
    // Rows scrolled out of view need no guides.
    if rect.bottom() + row_gap >= clip.top() && rect.top() - row_gap <= clip.bottom() {
        paint_rails(ui, rect, depth, rails, index, row_gap);
    }
    (rect, response)
}

/// Draws the leading part of a row that is no thread but hangs in the tree (the lane
/// controls): the indent and an empty slot where the elbow of its rails ends. Its
/// `has_children` and `kind` are not read.
pub fn tree_leaf_lead(ui: &mut Ui, lead: &TreeRowLead<'_>) {
    branch_slot(ui, lead, Sense::hover());
}

/// Draws the leading part of a thread row, inside the row's horizontal layout: the
/// indent, the caret slot with its rails, and the branch-kind glyph. The caret toggles
/// `expansion`; its accessible name is "Collapse|Expand children of {name}".
pub fn tree_row_lead(
    ui: &mut Ui,
    lead: &TreeRowLead<'_>,
    expansion: &mut CollapsingState,
    name: impl std::fmt::Display,
) {
    let TreeRowLead {
        has_children,
        kind,
        row_gap,
        ..
    } = *lead;
    let (rect, toggle) = branch_slot(
        ui,
        lead,
        if has_children {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if has_children {
        if toggle.clicked() {
            expansion.toggle(ui);
        }
        let label = if expansion.is_open() {
            "Collapse"
        } else {
            "Expand"
        };
        toggle.widget_info(|| {
            WidgetInfo::labeled(Role::Button, true, format!("{label} children of {name}"))
        });
        let caret = if expansion.is_open() {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let color = if toggle.hovered() {
            palette().TEXT
        } else {
            palette().TEXT_MUTED
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            caret,
            egui::FontId::proportional(FONT_SMALL),
            color,
        );
        if expansion.is_open() {
            // Starts the children's rail just below the caret.
            ui.painter().vline(
                ui.painter().round_to_pixel_center(rect.center().x),
                rect.center().y + FONT_SMALL / 2.0..=rect.bottom() + row_gap / 2.0,
                rail_stroke(),
            );
        }
    }
    if let Some(kind) = kind {
        // A leaf reuses its empty caret slot; a parent needs its own.
        let (slot, response) = if has_children {
            ui.allocate_exact_size(egui::vec2(INDENT, ROW_DENSE), Sense::hover())
        } else {
            (rect, toggle)
        };
        branch_kind_icon(ui, slot, response, kind);
    }
}

/// The run state a row shows: a spinner while running, a warning once failed, and for a row
/// that settled, the glyph of how its root run ended or waits. The settled ones are shown
/// only where nothing else is: a failure, an unread report or a question draws instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowStatus {
    Running,
    Failed,
    /// [`Self::Failed`], for a root that an automatic wake restarted and that failed again: a
    /// restart mark stands before the warning.
    FailedAutoRestart,
    /// The root run finished its turn and waits for the next message.
    Idle,
    /// The root run waits for the answer to a blocking question.
    Asking,
    Done,
    /// [`Self::Done`], but the learning from the root run failed or was interrupted: a muted
    /// warning stands in the check's place.
    DoneLearningFailed,
    Stopped,
    #[default]
    Other,
}

impl RowStatus {
    /// The phase whose glyph and words a settled row shows.
    pub const fn settled_phase(self) -> Option<ThreadRunPhase> {
        match self {
            Self::Idle => Some(ThreadRunPhase::Idle),
            Self::Asking => Some(ThreadRunPhase::Question),
            Self::Done => Some(ThreadRunPhase::Done),
            Self::Stopped => Some(ThreadRunPhase::Stopped),
            Self::Running
            | Self::Failed
            | Self::FailedAutoRestart
            | Self::DoneLearningFailed
            | Self::Other => None,
        }
    }
}

/// The status icon and the question/approval marks at a row's trailing edge.
pub fn thread_status_icon(ui: &mut Ui, status: RowStatus, attention: Attention, hidden: Attention) {
    // Runtime status retains the display aggregation; questions and approvals
    // are independent and must remain visible alongside either the spinner or
    // the error icon. The running spinner lives in the Archive slot instead
    // (see `running_spinner`); an unread report appears here once the work
    // has finished. `hidden` is what collapsed descendants need; the row's own
    // state takes precedence, and the labels say where the rest comes from.
    let unread = if attention.unread {
        Some("Thread status: Unread report")
    } else if hidden.unread {
        Some("Unread report in a collapsed child thread")
    } else {
        None
    };
    let mark = if matches!(status, RowStatus::Running) {
        None
    } else if matches!(status, RowStatus::Failed | RowStatus::FailedAutoRestart) {
        let response = ui.add(
            egui::Label::new(
                RichText::new(icons::WARNING)
                    .size(FONT_SMALL + 2.0)
                    .color(palette().ERROR_FG),
            )
            .sense(Sense::hover()),
        );
        // The row lays out from its trailing edge: what is added after the triangle stands before it.
        if status == RowStatus::FailedAutoRestart {
            let restarted = ui.add(
                egui::Label::new(
                    RichText::new(icons::ARROW_CLOCKWISE)
                        .size(FONT_SMALL + 2.0)
                        .color(palette().ERROR_FG),
                )
                .sense(Sense::hover()),
            );
            let label = "Thread status: Failed, restarted automatically";
            restarted.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), label));
            restarted.on_hover_text(label);
        }
        Some((response, "Thread status: Failed"))
    } else if let Some(label) = unread {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(FONT_SMALL, FONT_SMALL), Sense::hover());
        ui.painter()
            .circle_filled(rect.center(), SP_1 + 1.0, palette().ACCENT);
        Some((response, label))
    } else {
        None
    };
    if let Some((response, label)) = mark {
        response.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), label));
        response.on_hover_text(label);
    }
    let question = if attention.question {
        Some(QUESTION_NOTE)
    } else if hidden.question {
        Some(QUESTION_HIDDEN_NOTE)
    } else {
        None
    };
    // How the root run ended or waits shows only where nothing else does: a failure, an unread
    // report, a question or an approval (the row's own or a collapsed child's) takes the place.
    let asks = attention.question
        || attention.approval
        || hidden.question
        || hidden.approval
        || attention.unread
        || hidden.unread;
    let settled = status.settled_phase().filter(|_| !asks);
    if let Some(phase) = settled {
        let label = format!("Thread status: {}", phase_hint(phase));
        if let Some(shape) = Glyph::of(phase) {
            attention_glyph(ui, shape, phase_color(phase), &label);
        }
    }
    // The Done check's place, in the same frame, for a root whose learning failed.
    if matches!(status, RowStatus::DoneLearningFailed) && !asks {
        attention_glyph(
            ui,
            Glyph::Triangle,
            palette().TEXT_MUTED,
            LEARNING_FAILED_NOTE,
        );
    }
    if let Some(label) = question {
        attention_glyph(ui, Glyph::Bubble, palette().WARNING_FG, label);
    }
    let approval = if attention.approval {
        Some(APPROVAL_NOTE)
    } else if hidden.approval {
        Some(APPROVAL_HIDDEN_NOTE)
    } else {
        None
    };
    if let Some(label) = approval {
        attention_glyph(ui, Glyph::Shield, palette().WARNING_FG, label);
    }
}

/// The bulb of learning in progress, in the frame of the state's glyph that it replaces.
pub fn learning_glyph(ui: &mut Ui) -> Response {
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(GLYPH_SIZE), Sense::hover());
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        icons::LIGHTBULB,
        egui::FontId::proportional(GLYPH_SIZE),
        palette().TEXT_MUTED,
    );
    response
}

/// The words for the bulb of a row: the state it stands for, which it hides, and the `stage`.
pub fn learning_note(status: RowStatus, stage: &str) -> String {
    match status.settled_phase() {
        Some(phase) => format!("{} · {LEARNING_PROGRESS_NOTE}: {stage}", phase_label(phase)),
        None => format!("{LEARNING_PROGRESS_NOTE}: {stage}"),
    }
}

pub fn running_spinner(ui: &mut Ui, label: &str, color: Color32) {
    // add_sized reserves the whole Archive slot and centers the spinner in it.
    let response = ui.add_sized(egui::vec2(ACTION_SIZE, ACTION_SIZE), |ui: &mut Ui| {
        crate::theme::widgets::spinner_with(ui, FONT_SMALL, Some(color))
    });
    response.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), label));
    response.on_hover_text(label);
}

/// A mark of a row's trailing edge that tells what it is by its shape, named by `label`.
fn attention_glyph(ui: &mut Ui, shape: Glyph, color: Color32, label: &str) {
    let response = glyph(ui, shape, color);
    response.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), label));
    response.on_hover_text(label);
}

/// A pill counting a collapsed row's descendants; nothing when none are hidden.
pub fn hidden_count_badge(ui: &mut Ui, count: usize) {
    if count == 0 {
        return;
    }
    let galley = ui.painter().layout_no_wrap(
        count.to_string(),
        egui::FontId::proportional(FONT_SMALL),
        palette().TEXT_MUTED,
    );
    let size = egui::vec2(
        (galley.size().x + SP_2).max(galley.size().y + SP_1),
        galley.size().y + SP_1,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    ui.add_space(SP_1);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same((size.y / 2.0) as u8),
        rail_stroke(),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        rect.center() - galley.size() / 2.0,
        galley,
        palette().TEXT_MUTED,
    );
    let label = if count == 1 {
        "1 hidden child thread".to_owned()
    } else {
        format!("{count} hidden child threads")
    };
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, &label));
    response.on_hover_text(label);
}

/// A row action whose press the core has not settled: off, the same size, with a spinner
/// named `progress` for its icon.
fn pending_action(ui: &mut Ui, icon: RichText, name: &str, progress: &str) -> Response {
    let button =
        ghost(icon.color(Color32::TRANSPARENT)).min_size(egui::vec2(ACTION_SIZE, ACTION_SIZE));
    let response = pending_button(ui, button, progress);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, false, name));
    response
}

/// Brings an archived display root back to the main list. `progress` while it waits.
pub fn restore_button(ui: &mut Ui, progress: Option<&str>) -> Response {
    if let Some(progress) = progress {
        return pending_action(ui, icon_text(icons::ARROW_U_UP_LEFT), "Restore", progress);
    }
    let response = ui.add(
        ghost(icon_text(icons::ARROW_U_UP_LEFT)).min_size(egui::vec2(ACTION_SIZE, ACTION_SIZE)),
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Restore"));
    response.on_hover_text("Restore from archive")
}

/// Archives a display root; a pinned one must be unpinned first. `progress` while it waits.
pub fn archive_button(ui: &mut Ui, can_archive: bool, progress: Option<&str>) -> Response {
    if let Some(progress) = progress {
        return pending_action(ui, icon_text(icons::ARCHIVE), "Archive", progress);
    }
    let archive = ui
        .add_enabled(
            can_archive,
            ghost(icon_text(icons::ARCHIVE)).min_size(egui::vec2(ACTION_SIZE, ACTION_SIZE)),
        )
        .on_hover_text("Archive")
        .on_disabled_hover_text("Unpin this thread before archiving");
    archive.widget_info(|| WidgetInfo::labeled(Role::Button, can_archive, "Archive"));
    archive
}

/// Pins or unpins a display root: "★" when pinned, "☆" otherwise. `progress` while it waits.
pub fn pin_button(ui: &mut Ui, pinned: bool, progress: Option<&str>) -> Response {
    let (pin_icon, pin_label, pin_hint) = if pinned {
        (
            icons::filled(ui, icons::PUSH_PIN)
                .size(FONT_ICON)
                .color(palette().TEXT),
            "★",
            "Unpin",
        )
    } else {
        (
            icon_text(icons::PUSH_PIN).color(palette().TEXT_MUTED),
            "☆",
            "Pin",
        )
    };
    if let Some(progress) = progress {
        return pending_action(ui, pin_icon, pin_label, progress);
    }
    let pin = ui.add(ghost(pin_icon).min_size(egui::vec2(ACTION_SIZE, ACTION_SIZE)));
    pin.widget_info(|| WidgetInfo::labeled(Role::Button, true, pin_label));
    pin.on_hover_text(pin_hint)
}

/// What the trailing controls of a live (not archived) thread row show.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrailingView {
    pub status: RowStatus,
    /// The stage of the learning from the root run while it is in progress: a bulb stands in
    /// the place of the settled state's glyph, unless the row asks for the person.
    pub learning: Option<&'static str>,
    /// The row's own attention; `external` picks the spinner's color.
    pub own: Attention,
    /// What its collapsed descendants hide.
    pub hidden: Hidden,
    /// The row pins and archives itself: a root of the displayed tree, or a lane without a
    /// lead.
    pub own_controls: bool,
    /// A member of the row's family runs, so it cannot be archived.
    pub family_running: bool,
    pub pinned: bool,
    /// A press of Archive or Pin that waits for the core: the name of its spinner.
    pub archive_progress: Option<&'static str>,
    pub pin_progress: Option<&'static str>,
}

/// Which trailing control was clicked this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrailingClicks {
    pub archive: bool,
    pub pin: bool,
}

/// Draws a live row's trailing edge, right to left: the status icon, the Archive slot
/// (or the running spinner in its place), the Pin slot and the hidden-count pill.
/// Call it inside a right-to-left layout; it leaves the item spacing at 0 for the
/// title that follows.
pub fn trailing_controls(ui: &mut Ui, view: TrailingView) -> TrailingClicks {
    let TrailingView {
        status,
        learning,
        own,
        hidden,
        own_controls,
        family_running,
        pinned,
        archive_progress,
        pin_progress,
    } = view;
    let mut clicks = TrailingClicks::default();
    // Runtime/question indicators stay at the trailing edge.
    ui.spacing_mut().item_spacing.x = SP_1;
    match learning.filter(|_| !own.merge(hidden.attention).asks()) {
        Some(stage) => {
            // Nothing of the settled state; an unread report keeps its dot, right of the bulb.
            thread_status_icon(ui, RowStatus::Other, own, hidden.attention);
            let label = learning_note(status, stage);
            let response = learning_glyph(ui);
            response.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), &label));
            response.on_hover_text(label);
        }
        None => thread_status_icon(ui, status, own, hidden.attention),
    }
    ui.add_space(SP_1);
    ui.spacing_mut().item_spacing.x = 0.0;
    // The slot before Pin holds Archive, or the running spinner in its
    // place, so Pin stays put when a run starts or ends. A running family
    // cannot be archived, so the two never compete for the slot.
    if archive_progress.is_some() || (own_controls && !family_running) {
        clicks.archive = archive_button(ui, !pinned, archive_progress).clicked();
    } else if matches!(status, RowStatus::Running) {
        if own.external {
            running_spinner(
                ui,
                "Thread status: Running in another window or process",
                palette().EXTERNAL_WORKING_FG,
            );
        } else {
            running_spinner(ui, "Thread status: Running", palette().RUNNING);
        }
    } else if hidden.running {
        if hidden.attention.external {
            running_spinner(
                ui,
                "Running in another window or process in a collapsed child thread",
                palette().EXTERNAL_WORKING_FG,
            );
        } else {
            running_spinner(ui, "Running in a collapsed child thread", palette().RUNNING);
        }
    } else {
        ui.add_space(ACTION_SIZE);
    }
    // A child follows its parent, so pinning it would do nothing: only a row with
    // its own controls has a Pin button. The others keep the slot empty so the
    // trailing columns stay aligned.
    if own_controls {
        clicks.pin = pin_button(ui, pinned, pin_progress).clicked();
    } else {
        ui.add_space(ACTION_SIZE);
    }
    ui.add_space(SP_1);
    hidden_count_badge(ui, hidden.count);
    clicks
}

/// A thread row's title: tinted with `color`, named "↳ {title}" for a child row,
/// hovering `hover`. `draggable` lets the caller start a drag from it. The caller
/// adds its context menu and reads the click from the returned response.
pub fn title_label(
    ui: &mut Ui,
    title: &str,
    color: Option<Color32>,
    child: bool,
    draggable: bool,
    hover: &str,
) -> Response {
    // Indentation and the caret already show nesting; "↳" stays in the
    // accessible name only.
    let response = match color {
        Some(color) => row_title(ui, RichText::new(title).color(color)),
        None => row_title(ui, title),
    };
    // Use the title's existing widget ID so selection and right-click menus
    // keep their pointer ownership. A separate full-row drag overlay steals it.
    let response = if draggable {
        response.interact(Sense::click_and_drag())
    } else {
        response
    };
    if child {
        let label = format!("↳ {title}");
        response.widget_info(|| WidgetInfo::labeled(Role::Label, true, &label));
    }
    response.on_hover_text(hover)
}

/// What a project row shows. The caller scopes the row's ID (one per project).
#[derive(Clone, Copy, Debug)]
pub struct ProjectRowView<'a> {
    pub name: &'a str,
    /// The repository root in the title's hover; "…" while it is unknown.
    pub hover_root: Option<&'a str>,
    pub selected: bool,
    /// The project's threads are listed below it.
    pub open: bool,
    /// Live threads; shown only when greater than 0.
    pub count: usize,
    /// Offer "Search threads in {name}".
    pub search: bool,
    /// Offer "Project settings".
    pub settings: bool,
    /// The project's Discord binding, when it has one the core could read.
    pub discord: Option<DiscordMark<'a>>,
    /// The title can be dragged (see [`project_row_response`]).
    pub draggable: bool,
}

/// The Discord icon of a project row: a tooltip that is also its accessible name, and a dot
/// when something asks for attention.
#[derive(Clone, Copy, Debug)]
pub struct DiscordMark<'a> {
    pub tooltip: &'a str,
    pub dot: Option<Color32>,
}

/// Which part of a project row was clicked this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProjectRowClicks {
    /// The caret or the title: fold or unfold the project's threads. Neither changes the pane.
    pub toggle: bool,
    pub search: bool,
    pub new_thread: bool,
    pub settings: bool,
    /// The Discord icon: open the project's settings, where its card is.
    pub discord: bool,
}

/// A pill on a thread row in `color`, named `text`.
pub fn row_chip(ui: &mut Ui, text: &str, color: Color32, hover: &str) {
    chip(ui, text, color, hover, Sense::hover());
}

/// A pill on a thread row that opens something when pressed: `hover` says what.
pub fn row_chip_button(ui: &mut Ui, text: &str, color: Color32, hover: &str) -> bool {
    chip(ui, text, color, hover, Sense::click()).clicked()
}

fn chip(ui: &mut Ui, text: &str, color: Color32, hover: &str, sense: Sense) -> Response {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(FONT_SMALL),
        color,
    );
    let size = egui::vec2(galley.size().x + SP_2 * 2.0, galley.size().y + SP_1);
    let (rect, response) = ui.allocate_exact_size(size, sense);
    ui.add_space(SP_1);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same((size.y / 2.0) as u8),
        Stroke::new(1.0, color),
        egui::StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    let (kind, label) = if sense == Sense::click() {
        (Role::Button, hover)
    } else {
        (Role::Label, text)
    };
    response.widget_info(|| WidgetInfo::labeled(kind, true, label));
    response.on_hover_text(hover)
}

/// The Discord icon button of a project row, with the state dot at its corner.
fn discord_icon(ui: &mut Ui, mark: DiscordMark<'_>) -> Response {
    let response = icon_button(ui, icons::CHAT_CIRCLE_DOTS, mark.tooltip);
    if let Some(color) = mark.dot {
        ui.painter().circle_filled(
            response.rect.right_top() + egui::vec2(-SP_1, SP_1 + 1.0),
            3.0,
            color,
        );
    }
    response
}

/// A project's row: caret, folder, title, live-thread count and its buttons.
pub fn project_row(ui: &mut Ui, view: ProjectRowView<'_>) -> ProjectRowClicks {
    project_row_response(ui, view).0
}

/// [`project_row`], and the response of the title, for the caller to add a menu and a drag to.
pub fn project_row_response(ui: &mut Ui, view: ProjectRowView<'_>) -> (ProjectRowClicks, Response) {
    let ProjectRowView {
        name,
        hover_root,
        selected,
        open,
        count,
        search,
        settings,
        discord,
        draggable,
    } = view;
    let mut clicks = ProjectRowClicks::default();
    let mut title_response = None;
    compact_row(ui, selected, |ui| {
        ui.spacing_mut().item_spacing.x = SP_2;
        let (rect, toggle) = ui.allocate_exact_size(egui::vec2(16.0, ROW_DENSE), Sense::click());
        clicks.toggle = toggle.clicked();
        toggle.widget_info(|| {
            WidgetInfo::labeled(
                Role::Button,
                true,
                format!(
                    "{} threads of {}",
                    if open { "Collapse" } else { "Expand" },
                    name
                ),
            )
        });
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            if open {
                icons::CARET_DOWN
            } else {
                icons::CARET_RIGHT
            },
            egui::FontId::proportional(FONT_SMALL),
            if toggle.hovered() {
                palette().TEXT
            } else {
                palette().TEXT_MUTED
            },
        );
        let (icon, color) = if selected {
            (icons::FOLDER_OPEN, palette().ACCENT)
        } else {
            (icons::FOLDER_SIMPLE, palette().TEXT_MUTED)
        };
        ui.label(icon_text(icon).color(color));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = SP_1;
            if settings {
                clicks.settings = icon_button(ui, icons::GEAR_SIX, "Project settings").clicked();
            }
            let new_thread = format!("New thread in {name}");
            clicks.new_thread = icon_button(ui, icons::PLUS, &new_thread).clicked();
            if let Some(mark) = discord {
                clicks.discord = discord_icon(ui, mark).clicked();
            }
            if count > 0 {
                ui.label(muted(count.to_string()));
            }
            // Drawn after the count in this right-to-left layout, so it sits to
            // its left on screen. It stays for a project without threads.
            if search {
                let search = format!("Search threads in {name}");
                clicks.search = icon_button(ui, icons::MAGNIFYING_GLASS, &search).clicked();
            }
            let title = if selected {
                medium(name).color(palette().TEXT)
            } else {
                RichText::new(name).color(palette().TEXT)
            };
            let response = row_title(ui, title);
            let response = if draggable {
                response.interact(Sense::click_and_drag())
            } else {
                response
            };
            let response = response.on_hover_text(hover_root.unwrap_or("…"));
            clicks.toggle |= response.clicked();
            title_response = Some(response);
        });
    });
    let title = title_response.unwrap_or_else(|| ui.response());
    (clicks, title)
}

/// Height of the toolbar strip, separator included: one dense row.
pub const TOOLBAR_HEIGHT: f32 = ROW_DENSE;
/// Side of the toolbar's icon-only buttons.
const ICON_BUTTON: f32 = ROW_DENSE - SP_1;

const ADD_LABEL: &str = "Add project";
const NEW_CATEGORY_LABEL: &str = "New category";

/// What the toolbar shows.
#[derive(Clone, Copy, Debug)]
pub struct ToolbarView {
    /// Folding is offered only when there is a project.
    pub has_projects: bool,
    /// Some project is unfolded: the fold button folds them all.
    pub any_open: bool,
    /// A category can be made now: the layout was read and is not being saved.
    pub can_categorize: bool,
    /// How many projects are hidden: the toolbar offers them in a menu, and nothing when none.
    pub hidden_count: usize,
    /// The strip offers adding a project: the Web does not.
    pub can_add: bool,
}

/// What the operator chose on the toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarAction {
    AddProject,
    /// Name a new project category.
    NewCategory,
    /// Fold (`true`) or unfold (`false`) every project.
    SetAllCollapsed(bool),
}

/// Draws the fixed strip above the project list across the full width: add a project,
/// the hidden projects (when there are any, their menu is drawn by `hidden_menu`), sort and
/// fold everything.
pub fn sidebar_toolbar(
    ui: &mut Ui,
    view: ToolbarView,
    hidden_menu: impl FnOnce(&mut Ui),
) -> Option<ToolbarAction> {
    let mut action = None;
    let (band, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), TOOLBAR_HEIGHT),
        Sense::hover(),
    );
    ui.painter().hline(
        band.x_range(),
        band.bottom() - 0.5,
        Stroke::new(1.0, palette().BORDER),
    );
    let inner = band
        .shrink2(egui::vec2(SP_2, 0.0))
        .with_max_y(band.bottom() - 1.0);
    let mut strip = ui.new_child(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
    );
    strip.spacing_mut().item_spacing.x = SP_1;

    let add_text = icons::with_icon(icons::PLUS, ADD_LABEL);
    let full_width = text_width(ui, &add_text, egui::TextStyle::Button.resolve(ui.style()))
        + 2.0 * ui.spacing().button_padding.x;
    // The text label only stays while it fits beside the right-hand buttons, at
    // the widths they actually take (a glyph plus padding can exceed `ICON_BUTTON`).
    let hidden_label = hidden_label(view.hidden_count);
    let hidden_text = icons::with_icon(icons::EYE_SLASH, view.hidden_count.to_string());
    // The widths of the `+` button and of the buttons on the right with `padding` either side
    // of each glyph.
    let widths = |padding: f32| {
        let icon = |glyph: &str| {
            (text_width(ui, glyph, egui::FontId::proportional(FONT_ICON)) + 2.0 * padding)
                .max(ICON_BUTTON)
        };
        let hidden = if view.hidden_count == 0 {
            0.0
        } else {
            let font = egui::TextStyle::Button.resolve(ui.style());
            SP_1 + (text_width(ui, &hidden_text, font) + 2.0 * padding).max(ICON_BUTTON)
        };
        let right = hidden
            + icon(icons::FOLDER_PLUS)
            + icon(icons::ARROWS_IN_LINE_VERTICAL).max(icon(icons::ARROWS_OUT_LINE_VERTICAL));
        (icon(icons::PLUS), right)
    };
    let padding = ui.spacing().button_padding.x;
    let (plus_width, right_width) = widths(padding);
    let wide = inner.width() >= full_width + right_width + 2.0 * SP_1;
    // Even with only `+` the buttons may not fit side by side (a narrow dock and a long count):
    // the room inside each button is cut, never the button below its minimum size, so they
    // neither overlap nor lose their click area.
    if inner.width() < plus_width + right_width + 2.0 * SP_1 {
        strip.spacing_mut().button_padding.x = SP_1;
    }
    if view.can_add && wide {
        let response = strip.add(ghost(add_text).min_size(egui::vec2(0.0, ICON_BUTTON)));
        accessible(&response, ADD_LABEL);
        if response.clicked() {
            action = Some(ToolbarAction::AddProject);
        }
    } else if view.can_add && icon_button(&mut strip, icons::PLUS, ADD_LABEL).clicked() {
        action = Some(ToolbarAction::AddProject);
    }

    strip.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = SP_1;
        fold_button(ui, view, &mut action);
        category_button(ui, view, &mut action);
        if view.hidden_count > 0 {
            hidden_button(ui, &hidden_text, &hidden_label, hidden_menu);
        }
    });
    action
}

fn hidden_label(count: usize) -> String {
    format!("Hidden projects ({count})")
}

/// The menu of the hidden projects: the eye and how many, named and hovered as `label`.
fn hidden_button(ui: &mut Ui, text: &str, label: &str, menu: impl FnOnce(&mut Ui)) {
    let button = ghost(text.to_owned()).min_size(egui::vec2(ICON_BUTTON, ICON_BUTTON));
    let (response, _) = egui::containers::menu::MenuButton::from_button(button).ui(ui, menu);
    accessible(&response, label);
    response.on_hover_text(label);
}

fn text_width(ui: &Ui, text: &str, font: egui::FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, palette().TEXT)
        .size()
        .x
}

/// Folds every project when any is open, otherwise unfolds them all.
fn fold_button(ui: &mut Ui, view: ToolbarView, action: &mut Option<ToolbarAction>) {
    let collapse = view.any_open;
    let (icon, label) = if collapse {
        (icons::ARROWS_IN_LINE_VERTICAL, "Collapse all projects")
    } else {
        (icons::ARROWS_OUT_LINE_VERTICAL, "Expand all projects")
    };
    let button = ui
        .add_enabled_ui(view.has_projects, |ui| icon_button(ui, icon, label))
        .inner;
    if button.on_disabled_hover_text(label).clicked() {
        *action = Some(ToolbarAction::SetAllCollapsed(collapse));
    }
}

/// Names a new project category; off until the layout can be edited.
fn category_button(ui: &mut Ui, view: ToolbarView, action: &mut Option<ToolbarAction>) {
    let button = ui
        .add_enabled_ui(view.can_categorize, |ui| {
            icon_button(ui, icons::FOLDER_PLUS, NEW_CATEGORY_LABEL)
        })
        .inner;
    if button.on_disabled_hover_text(NEW_CATEGORY_LABEL).clicked() {
        *action = Some(ToolbarAction::NewCategory);
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    use super::{
        Attention, Hidden, RowAttention, RowStatus, ToolbarAction, ToolbarView, TrailingView,
        TreeRails, attention_note, family_gap_before, fold_button, limit_families, nest, roll_up,
        sidebar_toolbar, trailing_controls,
    };

    fn rows_at(depths: &[usize]) -> Vec<(usize, usize)> {
        depths.iter().copied().enumerate().collect()
    }

    /// The definition: a level continues when the first later row at or above
    /// it sits exactly at it.
    fn brute_force_rails(depths: &[usize], index: usize) -> Vec<bool> {
        (1..=depths[index])
            .map(|level| {
                depths[index + 1..]
                    .iter()
                    .find(|&&next| next <= level)
                    .is_some_and(|&next| next == level)
            })
            .collect()
    }

    /// The sparse reads as one flag per level, shallowest first.
    fn dense_rails(rails: &TreeRails, depth: usize, index: usize) -> Vec<bool> {
        let ancestors: Vec<usize> = rails.continuing_ancestors(index).collect();
        (1..=depth)
            .map(|level| {
                if level == depth {
                    rails.own_continues(index)
                } else {
                    ancestors.contains(&level)
                }
            })
            .collect()
    }

    #[test]
    fn rail_work_follows_the_lines_drawn_not_the_depth() {
        let depths: Vec<usize> = (0..20_000).collect();
        let rows = rows_at(&depths);
        let rails = TreeRails::new(&rows);
        let drawn: usize = (0..rows.len())
            .map(|index| {
                usize::from(rails.own_continues(index)) + rails.continuing_ancestors(index).count()
            })
            .sum();
        assert_eq!(drawn, 0);
        let mut depths: Vec<usize> = (0..2_000).collect();
        depths.extend((0..2_000).rev());
        let rows = rows_at(&depths);
        let rails = TreeRails::new(&rows);
        let levels: Vec<usize> = rails.continuing_ancestors(1_999).collect();
        assert_eq!(levels, (1..1_999).rev().collect::<Vec<_>>());
    }

    #[test]
    fn a_deep_chain_nests_to_one_row_per_depth_and_draws_no_rails() {
        let items: Vec<(String, Option<String>)> = (0..3000)
            .rev()
            .map(|index| {
                (
                    format!("t{index}"),
                    (index > 0).then(|| format!("t{}", index - 1)),
                )
            })
            .collect();
        let rows = nest(&items, |item| item.0.as_str(), |item| item.1.as_deref());
        assert_eq!(rows.len(), 3000);
        assert!(
            rows.iter()
                .enumerate()
                .all(|(position, &(index, depth))| depth == position
                    && items[index].0 == format!("t{position}"))
        );
        let rails = TreeRails::new(&rows);
        assert!(!rails.own_continues(0));
        assert!(!rails.own_continues(2999));
        assert_eq!(rails.continuing_ancestors(2999).count(), 0);
    }

    #[test]
    fn rails_match_the_definition_on_deep_wide_and_irregular_trees() {
        let mut shapes: Vec<Vec<usize>> = vec![
            // A single chain, and a chain followed by siblings at every level.
            (0..300).collect(),
            (0..150).chain((0..150).rev()).collect(),
            // Wide families with children.
            (0..40).flat_map(|_| [0, 1, 2, 2, 1]).collect(),
        ];
        // Depth jumps no tree walk produces still follow the definition.
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        for _ in 0..40 {
            let shape = (0..30)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    usize::try_from(state % 6).unwrap()
                })
                .collect();
            shapes.push(shape);
        }
        for depths in shapes {
            let rows = rows_at(&depths);
            let rails = TreeRails::new(&rows);
            for index in 0..rows.len() {
                assert_eq!(
                    dense_rails(&rails, depths[index], index),
                    brute_force_rails(&depths, index),
                    "row {index} of {depths:?}"
                );
            }
        }
    }

    #[test]
    fn rails_continue_only_while_a_later_sibling_follows() {
        // root / a / a1 / a2 / b / b1 / other
        let rows = rows_at(&[0, 1, 2, 2, 1, 2, 0]);
        let rails = TreeRails::new(&rows);
        assert_eq!(
            (0..rows.len())
                .map(|index| dense_rails(&rails, rows[index].1, index))
                .collect::<Vec<_>>(),
            [
                vec![],
                // a continues to its sibling b.
                vec![true],
                // a1: level 1 passes through toward b; a2 follows at level 2.
                vec![true, true],
                // a2 is a's last child, while level 1 still runs to b.
                vec![true, false],
                // b is the root's last child.
                vec![false],
                // b1 is b's last child, and nothing continues past it.
                vec![false, false],
                vec![],
            ]
        );
    }

    #[test]
    fn family_gap_sets_apart_only_families_with_children() {
        // solo / solo / family(root, child) / solo / solo
        let rows = rows_at(&[0, 0, 0, 1, 0, 0]);
        let gaps: Vec<_> = (0..rows.len())
            .map(|index| family_gap_before(&rows, index))
            .collect();
        assert_eq!(gaps, [false, false, true, false, true, false]);
        // A leading family needs no gap above the first row.
        let rows = rows_at(&[0, 1, 0]);
        assert!(!family_gap_before(&rows, 0));
        assert!(family_gap_before(&rows, 2));
    }

    fn flags(question: bool, approval: bool, unread: bool, external: bool) -> Attention {
        Attention {
            question,
            approval,
            unread,
            external,
        }
    }

    #[test]
    fn a_row_takes_the_strongest_of_its_states() {
        // Given: every combination of the four states
        for bits in 0..16u8 {
            let has = |bit: u8| bits & (1 << bit) != 0;
            let attention = flags(has(0), has(1), has(2), has(3));

            // When: the row's state is resolved
            let expected = if has(0) {
                RowAttention::Question
            } else if has(1) {
                RowAttention::Approval
            } else if has(2) {
                RowAttention::Unread
            } else if has(3) {
                RowAttention::ExternalWorking
            } else {
                RowAttention::Normal
            };

            // Then: question > approval > unread > external work > normal
            assert_eq!(attention.resolve(), expected, "{attention:?}");
        }
    }

    #[test]
    fn the_disabled_fold_button_explains_itself_on_hover() {
        let view = ToolbarView {
            has_projects: false,
            any_open: false,
            can_categorize: false,
            hidden_count: 0,
            can_add: true,
        };
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(160.0, 80.0))
            .build_ui(|ui| {
                ui.style_mut().interaction.tooltip_delay = 0.0;
                fold_button(ui, view, &mut None);
            });
        harness.run();
        assert!(
            harness
                .get_by_label("Expand all projects")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_label("Expand all projects").hover();
        harness.run_steps(6);
        assert!(
            harness
                .query_all_by_role_and_label(egui::accesskit::Role::Label, "Expand all projects",)
                .next()
                .is_some()
        );

        if let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") {
            let mut path = std::path::PathBuf::from(path);
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            path.set_file_name(format!("{stem}-issue-1563-fold-disabled-tooltip.png"));
            harness.render().unwrap().save(path).unwrap();
        }
    }

    #[test]
    fn the_note_names_the_strongest_state_and_where_it_comes_from() {
        let none = Attention::default();
        assert_eq!(attention_note(none, none), None);
        assert_eq!(
            attention_note(flags(false, false, false, true), none),
            Some("Working in another window or process")
        );
        assert_eq!(
            attention_note(none, flags(false, false, false, true)),
            Some("A collapsed child thread is working in another window or process")
        );
        // A stronger child state beats a weaker one of the row itself only when
        // it is stronger; the row's own state wins at the same level.
        assert_eq!(
            attention_note(
                flags(false, false, false, true),
                flags(false, false, true, false)
            ),
            Some("Unread report in a collapsed child thread")
        );
        assert_eq!(
            attention_note(
                flags(true, false, false, true),
                flags(true, false, false, false)
            ),
            Some("Answer needed: this thread has an unanswered question")
        );
    }

    #[test]
    fn nest_keeps_orphans_and_cycles_reachable_with_string_ids() {
        // (id, parent): "b" hangs under "a"; "orphan" names a parent that is not listed;
        // "x" and "y" point at each other; "c" sits under "b".
        let items: Vec<(String, Option<String>)> = [
            ("x", Some("y")),
            ("a", None),
            ("c", Some("b")),
            ("orphan", Some("missing")),
            ("b", Some("a")),
            ("y", Some("x")),
        ]
        .into_iter()
        .map(|(id, parent)| (id.to_owned(), parent.map(str::to_owned)))
        .collect();
        let rows = nest(&items, |item| item.0.as_str(), |item| item.1.as_deref());
        let named: Vec<(&str, usize)> = rows
            .iter()
            .map(|&(index, depth)| (items[index].0.as_str(), depth))
            .collect();
        assert_eq!(
            named,
            vec![
                // Roots first, depth first in item order: "a" with its subtree, then
                // the orphan as a root of its own.
                ("a", 0),
                ("b", 1),
                ("c", 2),
                ("orphan", 0),
                // The cycle has no root; it is placed from its first member.
                ("x", 0),
                ("y", 1),
            ]
        );
    }

    #[test]
    fn toolbar_offers_new_category_instead_of_a_sort_menu() {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(320.0, 240.0))
            .build_ui_state(
                |ui, action: &mut Option<ToolbarAction>| {
                    crate::theme::install(ui.ctx());
                    let view = ToolbarView {
                        has_projects: true,
                        any_open: true,
                        can_categorize: true,
                        hidden_count: 0,
                        can_add: true,
                    };
                    if let Some(chosen) = sidebar_toolbar(ui, view, |_| {}) {
                        *action = Some(chosen);
                    }
                },
                None,
            );
        harness.run();
        assert!(harness.query_by_label("Add project").is_some());
        assert!(harness.query_by_label("Collapse all projects").is_some());

        assert!(harness.query_by_label("Sort projects").is_none());
        harness.get_by_label("New category").click();
        harness.run();
        assert_eq!(harness.state(), &Some(ToolbarAction::NewCategory));
    }

    fn toolbar_with_hidden(
        width: f32,
        hidden_count: usize,
    ) -> Harness<'static, Option<ToolbarAction>> {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(width, 120.0))
            .build_ui_state(
                move |ui, action: &mut Option<ToolbarAction>| {
                    crate::theme::install(ui.ctx());
                    let view = ToolbarView {
                        has_projects: true,
                        any_open: true,
                        can_categorize: true,
                        hidden_count,
                        can_add: true,
                    };
                    let hidden_menu = |ui: &mut egui::Ui| {
                        if ui.button("Old project").clicked() {
                            ui.close();
                        }
                    };
                    if let Some(chosen) = sidebar_toolbar(ui, view, hidden_menu) {
                        *action = Some(chosen);
                    }
                },
                None,
            );
        harness.run();
        harness
    }

    // Given: no hidden project
    // Then: the toolbar has no Hidden projects button
    #[test]
    fn toolbar_without_hidden_projects_has_no_hidden_button() {
        let harness = toolbar_with_hidden(320.0, 0);
        assert!(harness.query_by_label_contains("Hidden projects").is_none());
        harness.get_by_label("Add project");
    }

    // Given: a two-digit count of hidden projects, in a wide and in a narrow sidebar
    // Then: the buttons share the one strip without overlapping, the hidden one is named and
    //       hovered by the count, and its menu is offered
    #[test]
    fn toolbar_hidden_projects_button_shares_the_strip_without_overlap() {
        for width in [380.0, 260.0, 190.0] {
            let mut harness = toolbar_with_hidden(width, 12);
            let rects: Vec<egui::Rect> = [
                "Add project",
                "Hidden projects (12)",
                "New category",
                "Collapse all projects",
            ]
            .into_iter()
            .map(|name| harness.get_by_label(name).rect())
            .collect();
            for (i, a) in rects.iter().enumerate() {
                assert!(a.min.x >= 0.0 && a.max.x <= width, "{width}: {a:?}");
                for b in &rects[i + 1..] {
                    assert!(!a.intersects(*b), "{width}: {a:?} overlaps {b:?}");
                }
            }
            harness.get_by_label("Hidden projects (12)").hover();
            harness.run_steps(6);
            assert!(
                harness.query_all_by_label("Hidden projects (12)").count() >= 2,
                "{width}: the hover shows the same words"
            );
            harness
                .get_by_role_and_label(egui::accesskit::Role::Button, "Hidden projects (12)")
                .click();
            harness.run();
            harness.get_by_label("Old project");
        }
    }

    // Given: the narrowest dock the sidebar gets (about 175 pt) and a two- and a three-digit
    //        count of hidden projects
    // Then: the four buttons keep their minimum size and do not overlap, and Add project and
    //       Hidden projects can each be pressed
    #[test]
    fn toolbar_in_the_narrowest_dock_keeps_four_pressable_buttons() {
        for count in [12, 123] {
            let label = format!("Hidden projects ({count})");
            let mut harness = toolbar_with_hidden(175.0, count);
            let names = [
                "Add project",
                label.as_str(),
                "New category",
                "Collapse all projects",
            ];
            let rects: Vec<egui::Rect> = names
                .iter()
                .map(|name| harness.get_by_label(name).rect())
                .collect();
            for (i, a) in rects.iter().enumerate() {
                assert!(a.width() >= 24.0 && a.height() >= 24.0, "{count}: {a:?}");
                assert!(a.min.x >= 0.0 && a.max.x <= 175.0, "{count}: {a:?}");
                for b in &rects[i + 1..] {
                    assert!(!a.intersects(*b), "{count}: {a:?} overlaps {b:?}");
                }
            }
            // Each is pressed at its own centre, where nothing else lies.
            harness.get_by_label("Add project").click();
            harness.run();
            assert_eq!(harness.state(), &Some(ToolbarAction::AddProject), "{count}");
            assert!(harness.query_by_label("Old project").is_none());
            harness
                .get_by_role_and_label(egui::accesskit::Role::Button, &label)
                .click();
            harness.run();
            harness.get_by_label("Old project");
        }
    }

    fn trailing(status: RowStatus, own: Attention, hidden: Attention) -> Harness<'static> {
        trailing_learning(status, None, own, hidden)
    }

    fn trailing_learning(
        status: RowStatus,
        learning: Option<&'static str>,
        own: Attention,
        hidden: Attention,
    ) -> Harness<'static> {
        let mut harness = Harness::builder()
            .allow_missing_glyphs()
            .with_size(egui::vec2(320.0, 60.0))
            .build_ui(move |ui| {
                crate::theme::install(ui.ctx());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    trailing_controls(
                        ui,
                        TrailingView {
                            status,
                            learning,
                            own,
                            hidden: Hidden {
                                attention: hidden,
                                ..Hidden::default()
                            },
                            own_controls: true,
                            family_running: false,
                            pinned: false,
                            ..Default::default()
                        },
                    );
                });
            });
        harness.run_steps(2);
        harness
    }

    fn marks(harness: &Harness<'_>) -> Vec<String> {
        [
            "Thread status: Idle — the turn is done; send a message to continue",
            "Thread status: Needs you — a question is waiting for an answer",
            "Thread status: Done",
            "Thread status: Stopped — send a message or use the Continue button with an empty composer to resume",
            "Thread status: Failed",
            "Thread status: Failed, restarted automatically",
            "Thread status: Unread report",
            super::LEARNING_FAILED_NOTE,
            super::QUESTION_NOTE,
            super::QUESTION_HIDDEN_NOTE,
            super::APPROVAL_NOTE,
            super::APPROVAL_HIDDEN_NOTE,
        ]
        .into_iter()
        .flat_map(|label| {
            harness
                .query_all_by_label(label)
                .map(move |_| label.to_owned())
        })
        .collect()
    }

    // Given: Idle and Done rows with their learning in progress, plain and with an unread report
    // When: their trailing edge is drawn, and the pointer rests on the bulb
    // Then: the bulb stands exactly where the state's glyph does without the learning; an unread
    //       report keeps its dot, with the bulb to its left; hovering tells the state and stage
    #[test]
    fn a_learning_in_progress_puts_a_bulb_in_the_place_of_the_state_mark() {
        let unread = Attention {
            unread: true,
            ..Attention::default()
        };
        for (status, name) in [(RowStatus::Idle, "Idle"), (RowStatus::Done, "Done")] {
            let label = format!("{name} · Learning in progress: extracting");
            for own in [Attention::default(), unread] {
                let plain = trailing(status, own, Attention::default());
                assert!(plain.query_by_label(&label).is_none());
                let mut learning =
                    trailing_learning(status, Some("extracting"), own, Attention::default());
                let bulb = learning.get_by_label(&label).rect();
                if own.unread {
                    assert_eq!(marks(&learning), ["Thread status: Unread report"]);
                    let dot = learning.get_by_label("Thread status: Unread report");
                    assert!(bulb.right() <= dot.rect().left());
                } else {
                    assert!(marks(&learning).is_empty(), "{:?}", marks(&learning));
                    assert_eq!(bulb, plain.get_by_label(&marks(&plain)[0]).rect());
                    for button in ["Archive", "☆"] {
                        assert_eq!(
                            learning.get_by_label(button).rect(),
                            plain.get_by_label(button).rect(),
                            "{button} does not move"
                        );
                    }
                }
                learning.event(egui::Event::PointerMoved(bulb.center()));
                learning.run_steps(10);
                assert_eq!(
                    learning.query_all_by_label(&label).count(),
                    2,
                    "the bulb and its hover text"
                );
            }
        }
    }

    // Given: Idle and Done rows with their learning in progress, which ask for an answer or an
    //        approval themselves or through a collapsed child
    // When: their trailing edge is drawn
    // Then: they show what the row without the learning shows, and no bulb
    #[test]
    fn a_row_that_asks_for_the_person_shows_no_bulb() {
        let question = Attention {
            question: true,
            ..Attention::default()
        };
        let approval = Attention {
            approval: true,
            ..Attention::default()
        };
        let none = Attention::default();
        for status in [RowStatus::Idle, RowStatus::Done] {
            for (own, hidden) in [
                (question, none),
                (approval, none),
                (none, question),
                (none, approval),
            ] {
                let learning = trailing_learning(status, Some("extracting"), own, hidden);
                assert_eq!(marks(&learning), marks(&trailing(status, own, hidden)));
                assert!(
                    learning
                        .query_by_label_contains(super::LEARNING_PROGRESS_NOTE)
                        .is_none()
                );
            }
        }
    }

    // Given: rows settled in each way, with nothing else asking for attention
    // When: their trailing edge is drawn
    // Then: each shows the glyph of how its root ended or waits, named by its hover
    #[test]
    fn a_settled_row_draws_the_glyph_of_its_root() {
        for (status, label) in [
            (
                RowStatus::Idle,
                "Thread status: Idle — the turn is done; send a message to continue",
            ),
            (
                RowStatus::Asking,
                "Thread status: Needs you — a question is waiting for an answer",
            ),
            (RowStatus::Done, "Thread status: Done"),
            (
                RowStatus::Stopped,
                "Thread status: Stopped — send a message or use the Continue button with an empty composer to resume",
            ),
            (RowStatus::Failed, "Thread status: Failed"),
        ] {
            let harness = trailing(status, Attention::default(), Attention::default());
            assert_eq!(marks(&harness), [label], "{status:?}");
        }
        assert!(
            marks(&trailing(
                RowStatus::Other,
                Attention::default(),
                Attention::default()
            ))
            .is_empty()
        );
    }

    // Given: a row whose root failed again after an automatic restart, and one that failed plainly
    // When: drawn
    // Then: the restart mark stands with its own hover words, and the red triangle of a failure
    //       is there as it was; the plain failure has no restart mark
    #[test]
    fn a_failure_after_an_automatic_restart_adds_the_restart_mark() {
        let marked = trailing(
            RowStatus::FailedAutoRestart,
            Attention::default(),
            Attention::default(),
        );
        assert_eq!(
            marks(&marked),
            [
                "Thread status: Failed",
                "Thread status: Failed, restarted automatically",
            ]
            .map(str::to_owned)
        );
        let plain = trailing(
            RowStatus::Failed,
            Attention::default(),
            Attention::default(),
        );
        assert_eq!(marks(&plain), ["Thread status: Failed"]);
    }

    // Given: a settled row with an unread report, and a failed one
    // When: drawn
    // Then: the unread dot and the failure keep their place over the settled glyph
    #[test]
    fn an_unread_report_or_a_failure_outranks_the_settled_glyph() {
        let unread = Attention {
            unread: true,
            ..Attention::default()
        };
        assert_eq!(
            marks(&trailing(RowStatus::Done, unread, Attention::default())),
            ["Thread status: Unread report"]
        );
        assert_eq!(
            marks(&trailing(RowStatus::Failed, unread, Attention::default())),
            ["Thread status: Failed"]
        );
    }

    // Given: a question, an approval, or both of the user's, own or in a collapsed child
    // When: the trailing edge is drawn
    // Then: a question is a bubble and an approval a shield, both when both, and the root's
    //       own wait for an answer adds no second bubble beside the question's
    #[test]
    fn a_question_and_an_approval_each_draw_their_own_mark_once() {
        let question = Attention {
            question: true,
            ..Attention::default()
        };
        let approval = Attention {
            approval: true,
            ..Attention::default()
        };
        let both = question.merge(approval);
        assert_eq!(
            marks(&trailing(RowStatus::Other, question, Attention::default())),
            [super::QUESTION_NOTE]
        );
        assert_eq!(
            marks(&trailing(RowStatus::Other, approval, Attention::default())),
            [super::APPROVAL_NOTE]
        );
        assert_eq!(
            marks(&trailing(RowStatus::Other, both, Attention::default())),
            [super::QUESTION_NOTE, super::APPROVAL_NOTE]
        );
        assert_eq!(
            marks(&trailing(RowStatus::Asking, question, Attention::default())),
            [super::QUESTION_NOTE],
            "the root's blocking question is the question the row already shows"
        );
        assert_eq!(
            marks(&trailing(RowStatus::Asking, Attention::default(), question)),
            [super::QUESTION_HIDDEN_NOTE]
        );
        assert_eq!(
            marks(&trailing(RowStatus::Failed, Attention::default(), approval)),
            ["Thread status: Failed", super::APPROVAL_HIDDEN_NOTE]
        );
    }

    // Given: settled rows (moon, check, square) that also have a question or an approval, their
    //        own or a collapsed child's
    // When: the trailing edge is drawn
    // Then: only the attention marks draw (both when both); the settled glyph adds nothing
    #[test]
    fn a_settled_glyph_never_joins_a_question_or_an_approval_mark() {
        let question = Attention {
            question: true,
            ..Attention::default()
        };
        let approval = Attention {
            approval: true,
            ..Attention::default()
        };
        for status in [RowStatus::Idle, RowStatus::Done, RowStatus::Stopped] {
            for (own, hidden, expected) in [
                (question, Attention::default(), vec![super::QUESTION_NOTE]),
                (approval, Attention::default(), vec![super::APPROVAL_NOTE]),
                (
                    question.merge(approval),
                    Attention::default(),
                    vec![super::QUESTION_NOTE, super::APPROVAL_NOTE],
                ),
                (
                    Attention::default(),
                    question,
                    vec![super::QUESTION_HIDDEN_NOTE],
                ),
                (
                    Attention::default(),
                    approval,
                    vec![super::APPROVAL_HIDDEN_NOTE],
                ),
            ] {
                assert_eq!(
                    marks(&trailing(status, own, hidden)),
                    expected,
                    "{status:?} {own:?} {hidden:?}"
                );
            }
        }
    }

    /// Whether the frame strokes or fills a shape inside `rect` with `color`. Read from the
    /// painted shapes, not from pixels: CI has no GPU adapter to render with.
    fn paints(harness: &mut Harness<'_>, rect: egui::Rect, color: egui::Color32) -> bool {
        fn colors(shape: &egui::Shape, rect: egui::Rect, out: &mut Vec<egui::Color32>) {
            use egui::epaint::ColorMode;
            let solid = |mode: &ColorMode| match mode {
                ColorMode::Solid(color) => Some(*color),
                ColorMode::UV(_) => None,
            };
            if let egui::Shape::Vec(shapes) = shape {
                shapes.iter().for_each(|shape| colors(shape, rect, out));
                return;
            }
            if !shape.visual_bounding_rect().intersects(rect) {
                return;
            }
            match shape {
                egui::Shape::Path(path) => {
                    out.extend(solid(&path.stroke.color));
                    out.push(path.fill);
                }
                egui::Shape::LineSegment { stroke, .. } => out.push(stroke.color),
                egui::Shape::Circle(circle) => {
                    out.push(circle.fill);
                    out.push(circle.stroke.color);
                }
                egui::Shape::Rect(shape) => {
                    out.push(shape.fill);
                    out.push(shape.stroke.color);
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        for clipped in &harness.output().shapes {
            colors(&clipped.shape, rect, &mut found);
        }
        found.contains(&color)
    }

    // Given: a Done row whose root's learning failed or was interrupted, and an ordinary Done row
    // When: their trailing edges are drawn
    // Then: the failed one draws a muted triangle named "Learning failed or interrupted" in
    //       place of the check, in the same slot and with no "Done" mark; the other keeps its
    //       green check
    #[test]
    fn a_done_row_whose_learning_failed_swaps_its_check_for_a_muted_warning() {
        let mut done = trailing(RowStatus::Done, Attention::default(), Attention::default());
        let mut failed = trailing(
            RowStatus::DoneLearningFailed,
            Attention::default(),
            Attention::default(),
        );
        assert_eq!(marks(&done), ["Thread status: Done"]);
        assert_eq!(marks(&failed), [super::LEARNING_FAILED_NOTE]);

        let check = done.get_by_label("Thread status: Done").rect();
        let warn = failed.get_by_label(super::LEARNING_FAILED_NOTE).rect();
        assert_eq!(check, warn, "the same slot");
        let palette = crate::theme::tokens::palette();
        assert!(paints(&mut done, check, palette.SUCCESS));
        assert!(paints(&mut failed, warn, palette.TEXT_MUTED));
        assert!(
            !paints(&mut failed, warn, palette.SUCCESS),
            "no green left in the warning's slot"
        );
        assert!(
            !paints(&mut failed, warn, palette.ERROR_FG),
            "the failure is not drawn as a failed run"
        );
    }

    // Given: a Done row whose learning failed that also has an unread report, a question or an
    //        approval, its own or a collapsed child's
    // When: the trailing edge is drawn
    // Then: the same marks draw as for a Done row, and the learning mark joins none of them
    #[test]
    fn the_learning_failure_gives_way_to_what_a_done_row_gives_way_to() {
        let question = Attention {
            question: true,
            ..Attention::default()
        };
        let approval = Attention {
            approval: true,
            ..Attention::default()
        };
        let unread = Attention {
            unread: true,
            ..Attention::default()
        };
        for (own, hidden) in [
            (question, Attention::default()),
            (approval, Attention::default()),
            (unread, Attention::default()),
            (question.merge(approval), Attention::default()),
            (Attention::default(), question),
            (Attention::default(), approval),
            (Attention::default(), unread),
        ] {
            assert_eq!(
                marks(&trailing(RowStatus::DoneLearningFailed, own, hidden)),
                marks(&trailing(RowStatus::Done, own, hidden)),
                "{own:?} {hidden:?}"
            );
        }
    }

    #[test]
    fn trailing_controls_put_the_spinner_in_the_archive_slot() {
        // A running display root whose family runs cannot be archived: the spinner takes
        // the Archive slot, right of Pin. A running child row shows it the same way.
        for own_controls in [true, false] {
            let mut harness = Harness::builder()
                .allow_missing_glyphs()
                .with_size(egui::vec2(320.0, 60.0))
                .build_ui(move |ui| {
                    crate::theme::install(ui.ctx());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        trailing_controls(
                            ui,
                            TrailingView {
                                status: RowStatus::Running,
                                own: Attention::default(),
                                hidden: Hidden::default(),
                                own_controls,
                                family_running: true,
                                pinned: false,
                                ..Default::default()
                            },
                        );
                    });
                });
            // A spinner continuously requests repaint; advance bounded frames.
            harness.run_steps(2);

            let spinner = harness.get_by_label("Thread status: Running").rect();
            assert!(harness.query_by_label("Archive").is_none());
            if own_controls {
                let pin = harness.get_by_label("☆").rect();
                assert!(
                    pin.right() <= spinner.left(),
                    "spinner {spinner:?} sits right of pin {pin:?}"
                );
            } else {
                assert!(harness.query_by_label("☆").is_none());
            }
        }
    }

    fn ask(question: bool, approval: bool) -> Attention {
        Attention {
            question,
            approval,
            ..Attention::default()
        }
    }

    // Given: a / a1 / a1x / a2 and b / b1, where a1x asks a question and b1 runs
    // When: the rows are rolled up under a and under b
    // Then: a hides a1, a1x and a2 (never itself or b's subtree) and carries the question but
    // not b's work; b carries only b1; a row without descendants hides nothing
    #[test]
    fn a_collapsed_row_rolls_up_its_whole_subtree_and_stops_at_the_next_sibling() {
        let rows = [
            ((false, Attention::default()), 0),
            ((false, Attention::default()), 1),
            ((false, ask(true, false)), 2),
            ((false, Attention::default()), 1),
            ((false, Attention::default()), 0),
            ((true, ask(false, true)), 1),
        ];
        let state = |row: &(bool, Attention)| *row;
        assert_eq!(
            roll_up(&rows, 0, state),
            Hidden {
                count: 3,
                running: false,
                attention: ask(true, false),
            }
        );
        assert_eq!(
            roll_up(&rows, 4, state),
            Hidden {
                count: 1,
                running: true,
                attention: ask(false, true),
            }
        );
        assert_eq!(roll_up(&rows, 3, state), Hidden::default());
    }

    // Given: the families a(a-child), b and c(c-child)
    // When: the list is limited to one family, with and without a flagged member beyond it
    // Then: whole families are kept, a later family with a flagged member is kept as well, and
    // the hidden families are counted
    #[test]
    fn the_family_limit_keeps_whole_families_and_flagged_ones_beyond_the_page() {
        let rows = [("a", 0), ("a-child", 1), ("b", 0), ("c", 0), ("c-child", 1)];
        fn names<'a>(rows: &[(&'a str, usize)]) -> Vec<&'a str> {
            rows.iter().map(|(name, _)| *name).collect()
        }

        let (kept, hidden) = limit_families(&rows, 1, |_| false);
        assert_eq!((names(&kept), hidden), (vec!["a", "a-child"], 2));

        let (kept, hidden) = limit_families(&rows, 1, |name| *name == "c-child");
        assert_eq!(
            (names(&kept), hidden),
            (vec!["a", "a-child", "c", "c-child"], 1)
        );

        let (kept, hidden) = limit_families(&rows, 5, |_| false);
        assert_eq!((kept.len(), hidden), (rows.len(), 0));
    }
}
