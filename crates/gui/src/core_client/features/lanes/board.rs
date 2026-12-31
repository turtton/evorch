//! The read model of the selected lead's Lanes board and Decisions list. Nothing here draws:
//! a consumer declares what it shows ([`LanesFeature::show_board`],
//! [`LanesFeature::show_decisions`], once per pass) and reads [`LanesFeature::board`].
//!
//! The sources are the lead's conversation plan (header), its managed lanes (rows), one plan
//! tree per expanded lane and the attention of its lanes; run strips come from the client's
//! run cache. Events only mark reads as due (coarse invalidation), and the reads of a shown
//! level are repeated every [`BOARD_TICK`].
//!
//! Each read has at most one request outstanding. A request sent before the management
//! relation it asked about changed is void: its answer is discarded and the read repeated.
//! A count is the number of items fetched now, never a total, and "nothing needs attention"
//! comes only from a current, valid, empty group; anything else is unknown.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use web_time::Instant;
use workbench_protocol::{
    commands::ThreadTarget,
    errors::ErrorCode,
    ids::{RunId, ThreadId},
    lane_attention::{
        LaneAttentionCursor, LaneAttentionGroup, LaneAttentionItem, LaneAttentionSource, LaneId,
    },
    lane_management::LaneManagementPolicy,
    namespaces::{
        ExecutionQuery, ExecutionReply, LanesQuery, LanesReply,
        execution::plan::{PlanNodeLink, PlanNodeView, PlanSummary, PlanTreeQuery},
        lanes::{LaneSummary, ListLeadAttention, UnreadableLanes},
    },
    queries::{Query, QueryReply},
    views::{QuestionTarget, QuestionView, RunPhase, RunSummary, ThreadPlanProgress},
    wire::Revision,
};

use super::{LanesFeature, Pending};
use crate::core_client::cache::Cache;
use crate::core_client::features::{FeatureContext, FeatureReply, Visibility};

/// How often the reads of a shown level are repeated.
pub const BOARD_TICK: Duration = Duration::from_secs(10);
/// The most lanes expanded at once; one more collapses the one expanded longest ago.
pub const MAX_EXPANDED: usize = 16;
/// Nodes asked for in one page of a lane's plan tree (the host may cut a page shorter).
const TREE_PAGE: u32 = 100;

/// One read: at most one request is outstanding.
#[derive(Default)]
pub(super) struct Slot {
    /// A read from the top is wanted.
    pub(super) dirty: bool,
    pub(super) in_flight: Option<u64>,
    /// The answer of the request in flight is to be discarded.
    void: bool,
}

impl Slot {
    pub(super) fn wanted() -> Self {
        Self {
            dirty: true,
            ..Self::default()
        }
    }

    /// What is in flight was asked before a change: it is discarded and read again.
    pub(super) fn invalidate(&mut self) {
        self.void |= self.in_flight.is_some();
        self.dirty = true;
    }

    pub(super) fn sent(&mut self, tag: u64) {
        self.in_flight = Some(tag);
        self.void = false;
    }

    /// Whether the answer of `tag` is to be applied.
    pub(super) fn accept(&mut self, tag: u64) -> bool {
        if self.in_flight != Some(tag) {
            return false;
        }
        self.in_flight = None;
        !std::mem::take(&mut self.void)
    }

    fn idle(&self) -> bool {
        self.in_flight.is_none() && !self.dirty
    }
}

/// The pages of a tree read so far, from the top.
#[derive(Default)]
struct Walk {
    revision: Option<Revision>,
    next_cursor: Option<String>,
    nodes: Vec<PlanNodeView>,
}

struct Tree {
    thread: ThreadId,
    slot: Slot,
    walk: Option<Walk>,
    /// The last complete read.
    nodes: Option<Vec<PlanNodeView>>,
    stale: bool,
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct LeadBoard {
    // What is shown: kept when the lead changes or the projection is replaced.
    shown_board: bool,
    shown_decisions: bool,
    was_board: bool,
    was_decisions: bool,
    egui: Option<egui::Context>,
    next_tick: Option<Instant>,
    // Everything below is of the current lead.
    /// The lane thread and management revision last applied for each lane.
    relations: BTreeMap<LaneId, (ThreadId, Revision)>,
    /// A read of the lane list failed and no first page has answered since.
    list_unknown: bool,
    /// The list request in flight was sent before a relation changed.
    pub(super) list_void: bool,
    /// This refresh of the list already started again after a conflict.
    pub(super) list_conflict_retried: bool,
    /// Read the first page again, as the one restart of this refresh.
    pub(super) list_restart: bool,
    header: Slot,
    summary: Option<PlanSummary>,
    header_stale: bool,
    header_error: Option<String>,
    attention: Slot,
    attention_more: bool,
    /// Counts the first pages of attention applied; a later page belongs to one of them.
    generation: u64,
    attention_failed: bool,
    attention_error: Option<String>,
    /// The groups of this generation, and whether each is stale.
    groups: BTreeMap<LaneId, (LaneAttentionGroup, bool)>,
    unlisted: u32,
    next_after: Option<LaneAttentionCursor>,
    /// In expansion order.
    expanded: Vec<LaneId>,
    trees: BTreeMap<LaneId, Tree>,
    /// The event count of the latest event of each lane, kept while a read sent before it is
    /// unanswered.
    pub(super) lane_changed_at: BTreeMap<LaneId, u64>,
}

impl LeadBoard {
    /// Forget what belongs to the lead, keep what is shown, and read everything again.
    pub(super) fn clear_data(&mut self) {
        let old = std::mem::take(self);
        *self = Self {
            shown_board: old.shown_board,
            shown_decisions: old.shown_decisions,
            was_board: old.was_board,
            was_decisions: old.was_decisions,
            egui: old.egui,
            next_tick: old.next_tick,
            header: Slot::wanted(),
            attention: Slot::wanted(),
            ..Self::default()
        };
    }

    pub(super) fn wake_in(&self, now: Instant) -> Option<Duration> {
        self.next_tick.map(|due| due.saturating_duration_since(now))
    }

    pub(super) fn repaint(&self) {
        if let Some(egui) = &self.egui {
            egui.request_repaint();
        }
    }

    fn lane_of_thread(&self, thread: &ThreadId) -> Option<&LaneId> {
        self.relations
            .iter()
            .find(|(_, (held, _))| held == thread)
            .map(|(lane, _)| lane)
    }

    fn summary_of_attention(&self) -> AttentionSummary<'_> {
        AttentionSummary {
            fetched: self
                .groups
                .values()
                .map(|(group, _)| group.items.len())
                .sum(),
            listed: self.generation > 0,
            more: self.next_after.is_some(),
            unlisted: self.unlisted,
            failure: self.attention_error.as_deref(),
            loading: !self.attention.idle() || self.attention_more,
            groups: &self.groups,
        }
    }

    fn attention_of(&self, lane: &LaneId) -> LaneAttention<'_> {
        if self.list_unknown || self.attention_failed {
            return LaneAttention::Unknown;
        }
        let Some((group, false)) = self.groups.get(lane).map(|(group, stale)| (group, *stale))
        else {
            return LaneAttention::Unknown;
        };
        let current = self.relations.get(lane).map(|(_, revision)| *revision);
        if current.is_none() || group.management_revision != current {
            return LaneAttention::Unknown;
        }
        if group.items.is_empty() && group.unreadable.is_empty() && !group.more {
            return LaneAttention::None;
        }
        LaneAttention::Items {
            items: &group.items,
            more: group.more,
            unreadable: &group.unreadable,
        }
    }

    fn mark_attention_stale(&mut self) {
        for (_, stale) in self.groups.values_mut() {
            *stale = true;
        }
    }

    fn header_view(&self) -> HeaderView<'_> {
        match (&self.summary, &self.header_error) {
            (Some(summary), error) => HeaderView::Plan {
                summary,
                stale: self.header_stale,
                error: error.as_deref(),
            },
            (None, Some(error)) => HeaderView::Failed(error),
            (None, None) => HeaderView::Unknown,
        }
    }

    fn tree_view(&self, lane: &LaneId) -> Option<TreeView<'_>> {
        let tree = self.trees.get(lane)?;
        Some(match (&tree.nodes, &tree.error) {
            (Some(nodes), error) => TreeView::Loaded {
                nodes,
                stale: tree.stale,
                error: error.as_deref(),
            },
            (None, Some(error)) => TreeView::Failed(error),
            (None, None) => TreeView::Loading,
        })
    }

    fn settled(&self) -> bool {
        self.header.idle()
            && self.attention.idle()
            && !self.attention_more
            && self
                .trees
                .values()
                .all(|tree| tree.slot.idle() && tree.walk.is_none())
    }
}

/// The header: the lead's own plan. Completed is `progress.leaf_counts.completed`, total is
/// `progress.leaf_count`, and the leaves that follow a lane are `lane_leaves`.
#[derive(Debug, Clone, Copy)]
pub enum HeaderView<'a> {
    Unknown,
    Failed(&'a str),
    Plan {
        summary: &'a PlanSummary,
        /// Read before a failure or a relation change: not the current value.
        stale: bool,
        /// Why the latest read failed.
        error: Option<&'a str>,
    },
}

impl HeaderView<'_> {
    /// The lead's plan was read and there is none.
    pub fn is_no_plan(&self) -> bool {
        matches!(self, Self::Plan { summary, .. }
            if summary.plan_id.is_none() || summary.progress.node_count == 0)
    }
}

/// What a lane needs from its lead.
#[derive(Debug, Clone, Copy)]
pub enum LaneAttention<'a> {
    Unknown,
    None,
    /// Something is listed, could not be read, or did not fit.
    Items {
        items: &'a [LaneAttentionItem],
        more: bool,
        unreadable: &'a [LaneAttentionSource],
    },
}

/// The plan tree of an expanded lane.
#[derive(Debug, Clone, Copy)]
pub enum TreeView<'a> {
    Loading,
    Failed(&'a str),
    /// The last complete read, every page of it.
    Loaded {
        nodes: &'a [PlanNodeView],
        stale: bool,
        /// Why the latest read failed.
        error: Option<&'a str>,
    },
}

#[derive(Debug, Clone)]
pub struct RowView<'a> {
    pub lane: &'a LaneSummary,
    pub progress: Option<ThreadPlanProgress>,
    /// The run strip: the cached runs of the lane's thread.
    pub runs: Vec<&'a RunSummary>,
    pub attention: LaneAttention<'a>,
    /// Present while the lane is expanded.
    pub tree: Option<TreeView<'a>>,
}

#[derive(Debug, Clone, Copy)]
pub struct AttentionGroupView<'a> {
    pub group: &'a LaneAttentionGroup,
    /// Kept for reference only: it may no longer hold.
    pub stale: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct AttentionSummary<'a> {
    /// Items in the groups held now. Not a total.
    pub fetched: usize,
    /// A first page was applied for this lead since the last reset: without it, no group
    /// is known to be absent.
    pub listed: bool,
    /// Lanes follow that were not examined.
    pub more: bool,
    /// Examined lanes that have no group.
    pub unlisted: u32,
    pub failure: Option<&'a str>,
    pub loading: bool,
    groups: &'a BTreeMap<LaneId, (LaneAttentionGroup, bool)>,
}

impl<'a> AttentionSummary<'a> {
    /// The groups held, in lane order.
    pub fn groups(&self) -> impl Iterator<Item = AttentionGroupView<'a>> + use<'a> {
        self.groups
            .values()
            .map(|(group, stale)| AttentionGroupView {
                group,
                stale: *stale,
            })
    }
}

#[derive(Debug, Clone)]
pub struct BoardView<'a> {
    pub lead: &'a ThreadId,
    pub header: HeaderView<'a>,
    /// In the order of the lane list.
    pub rows: Vec<RowView<'a>>,
    pub more_lanes: bool,
    pub lanes_failure: Option<&'a str>,
    /// Lanes the latest page left out because they could not be read.
    pub unreadable_lanes: Option<&'a UnreadableLanes>,
    pub attention: AttentionSummary<'a>,
    /// No read of the board is in flight or due.
    pub settled: bool,
}

/// The cached runs of `thread`.
pub fn run_strip<'a>(cache: &'a Cache, thread: &ThreadId) -> Vec<&'a RunSummary> {
    cache
        .runs
        .values()
        .filter(|run| run.thread == *thread)
        .collect()
}

/// The phase of a run a plan of `plan_thread` links to, when the run is cached.
pub fn link_phase(cache: &Cache, plan_thread: &ThreadId, run: &RunId) -> Option<RunPhase> {
    cache
        .runs
        .get(run.as_str())
        .filter(|run| run.thread == *plan_thread)
        .map(|run| run.phase)
}

/// The run links on the task `task_id` and its subtasks. Lane links are not runs.
pub fn subtree_runs(nodes: &[PlanNodeView], task_id: &str) -> u32 {
    let mut children: BTreeMap<&str, Vec<&PlanNodeView>> = BTreeMap::new();
    for node in nodes {
        if let Some(parent) = &node.parent_id {
            children.entry(parent).or_default().push(node);
        }
    }
    let mut pending: Vec<&PlanNodeView> = nodes
        .iter()
        .filter(|node| node.task_id == task_id)
        .collect();
    let mut runs = 0;
    while let Some(node) = pending.pop() {
        runs += u32::from(matches!(node.link, Some(PlanNodeLink::Run { .. })));
        pending.extend(children.remove(node.task_id.as_str()).into_iter().flatten());
    }
    runs
}

impl LanesFeature {
    /// The board is shown in this pass. Call every pass for as long as it is.
    pub fn show_board(&mut self, egui: &egui::Context) {
        self.board.shown_board = true;
        self.board.egui = Some(egui.clone());
    }

    /// The Decisions list is shown in this pass: only the attention is read for it.
    pub fn show_decisions(&mut self, egui: &egui::Context) {
        self.board.shown_decisions = true;
        self.board.egui = Some(egui.clone());
    }

    /// The board of the selected lead, if a thread is selected.
    pub fn board<'a>(&'a self, cache: &'a Cache) -> Option<BoardView<'a>> {
        let lead = self.thread.as_ref()?;
        let mut strips: BTreeMap<&ThreadId, Vec<&RunSummary>> = self
            .lanes
            .iter()
            .map(|lane| (&lane.thread_id, Vec::new()))
            .collect();
        for run in cache.runs.values() {
            if let Some(strip) = strips.get_mut(&run.thread) {
                strip.push(run);
            }
        }
        let board = &self.board;
        let rows = self
            .lanes
            .iter()
            .map(|lane| RowView {
                lane,
                progress: cache
                    .threads
                    .get(lane.thread_id.as_str())
                    .and_then(|thread| thread.plan_progress),
                runs: strips.get(&lane.thread_id).cloned().unwrap_or_default(),
                attention: board.attention_of(&lane.lane_id),
                tree: board.tree_view(&lane.lane_id),
            })
            .collect();
        Some(BoardView {
            lead,
            header: board.header_view(),
            rows,
            more_lanes: self.next_cursor.is_some() && !board.list_unknown,
            lanes_failure: self.list_failure.as_deref(),
            unreadable_lanes: self.list_unreadable.as_ref(),
            attention: board.summary_of_attention(),
            settled: board.settled()
                && !self.list_stale
                && !self.more_requested
                && !board.list_restart
                && !self.list_in_flight(),
        })
    }

    /// What the attention of `lead`'s lanes holds now; `None` unless it is the selected lead.
    pub fn attention(&self, lead: &ThreadId) -> Option<AttentionSummary<'_>> {
        (self.thread.as_ref() == Some(lead)).then(|| self.board.summary_of_attention())
    }

    /// The management revision the lane list last applied for `lane`.
    pub fn relation(&self, lane: &LaneId) -> Option<Revision> {
        self.board
            .relations
            .get(lane)
            .map(|(_, revision)| *revision)
    }

    pub(super) fn board_repaint(&self) {
        self.board.repaint();
    }

    /// The expanded lanes, the longest expanded first.
    pub(super) fn expanded_lanes(&self) -> &[LaneId] {
        &self.board.expanded
    }

    /// The threads of the expanded lanes whose relation the board holds.
    pub(super) fn expanded_threads(&self) -> BTreeSet<ThreadId> {
        self.board
            .expanded
            .iter()
            .filter_map(|lane| self.board.relations.get(lane))
            .map(|(thread, _)| thread.clone())
            .collect()
    }

    /// Whether the board may ask about `lane`: its row shows the relation held.
    pub(super) fn row_member(&self, lane: &LaneId) -> bool {
        let relation = self.board.relations.get(lane);
        self.lanes.iter().any(|row| {
            row.lane_id == *lane
                && relation.is_some_and(|(thread, revision)| {
                    *thread == row.thread_id && *revision == row.management_revision
                })
        })
    }

    /// Whether the detail of `lane` may be read for Decisions: a current, fresh group of the
    /// lane that the lane list does not contradict.
    pub(super) fn attention_member(&self, lane: &LaneId) -> bool {
        let Some((group, false)) = self.board.groups.get(lane).map(|(g, stale)| (g, *stale)) else {
            return false;
        };
        let Some(revision) = group.management_revision else {
            return false;
        };
        self.relation(lane).is_none_or(|held| held == revision)
    }

    /// Show the plan tree of a listed lane, and read it again.
    pub fn expand_lane(&mut self, lane: &LaneId) {
        let Some(row) = self.lanes.iter().find(|row| row.lane_id == *lane) else {
            return;
        };
        let board = &mut self.board;
        if let Some(tree) = board.trees.get_mut(lane) {
            tree.slot.dirty = true;
        } else {
            let thread = board
                .relations
                .get(lane)
                .map_or_else(|| row.thread_id.clone(), |(thread, _)| thread.clone());
            board.expanded.push(lane.clone());
            board.trees.insert(
                lane.clone(),
                Tree {
                    thread,
                    slot: Slot::wanted(),
                    walk: None,
                    nodes: None,
                    stale: false,
                    error: None,
                },
            );
            if board.expanded.len() > MAX_EXPANDED {
                let oldest = board.expanded.remove(0);
                board.trees.remove(&oldest);
            }
        }
        board.repaint();
        self.publish_grants();
    }

    pub fn collapse_lane(&mut self, lane: &LaneId) {
        self.board.expanded.retain(|held| held != lane);
        self.board.trees.remove(lane);
        self.publish_grants();
    }

    /// Read the next page of lanes.
    pub fn show_more_lanes(&mut self) {
        if self.next_cursor.is_some() {
            self.more_requested = true;
            self.board.repaint();
        }
    }

    /// Read the next page of attention.
    pub fn show_more_attention(&mut self) {
        if self.board.next_after.is_some() {
            self.board.attention_more = true;
            self.board.repaint();
        }
    }

    /// Takes what was declared shown since the last pass, repeats the reads on the tick and
    /// sends what is due.
    pub(super) fn board_pass(&mut self, ctx: &mut FeatureContext<'_>, visibility: Visibility) {
        let usable = visibility.available && !visibility.minimized;
        let board = std::mem::take(&mut self.board.shown_board) && usable;
        let decisions = std::mem::take(&mut self.board.shown_decisions) && usable;
        let board_shown = board && !self.board.was_board;
        let decisions_shown = decisions && !self.board.was_decisions;
        let was_hidden = !self.board.was_board && !self.board.was_decisions;
        self.board.was_board = board;
        self.board.was_decisions = decisions;
        if !board && !decisions {
            self.board.next_tick = None;
            self.detail_pass(ctx, usable, false);
            return;
        }
        // Showing one more level never postpones the deadline of the one already shown.
        let now = self.clock.now();
        let mut due = false;
        match self.board.next_tick {
            Some(tick) if !was_hidden => {
                if now >= tick {
                    due = true;
                    self.board.next_tick = Some(now + BOARD_TICK);
                }
            }
            _ => self.board.next_tick = Some(now + BOARD_TICK),
        }
        if board_shown || (due && board) {
            // The first list of a lead, asked for before the board was drawn and not yet
            // answered, is as fresh as one asked for on showing it.
            let first_read = self.managed_pages == 0 && self.list_in_flight();
            if due || !first_read {
                self.list_stale = self.thread.is_some();
            }
            self.board.header.dirty = true;
            for tree in self.board.trees.values_mut() {
                tree.slot.dirty = true;
            }
        }
        if board_shown || decisions_shown || due {
            self.board.attention.dirty = true;
        }
        if let (Some(egui), Some(wait)) = (&self.board.egui, self.board.wake_in(now)) {
            if board_shown || decisions_shown {
                egui.request_repaint();
            } else {
                egui.request_repaint_after(wait);
            }
        }
        self.detail_pass(ctx, usable, due);
        if ctx.reads_held() {
            return;
        }
        let Some(lead) = self.thread.clone() else {
            return;
        };
        if board {
            self.read_managed(ctx);
            self.read_header(ctx, lead.clone());
            self.read_trees(ctx);
        }
        self.read_attention(ctx, lead);
    }

    fn read_header(&mut self, ctx: &mut FeatureContext<'_>, lead: ThreadId) {
        if !self.board.header.dirty || self.board.header.in_flight.is_some() {
            return;
        }
        let tag = self.tag(Pending::BoardHeader);
        self.board.header.dirty = false;
        self.board.header.sent(tag);
        ctx.query(
            tag,
            Query::Execution(ExecutionQuery::GetConversationPlan(ThreadTarget {
                thread: lead,
            })),
        );
    }

    fn read_trees(&mut self, ctx: &mut FeatureContext<'_>) {
        for lane in self.board.expanded.clone() {
            // Only a lane whose row shows the relation held is asked about.
            let member = self.row_member(&lane);
            let Some(tree) = self.board.trees.get(&lane) else {
                continue;
            };
            let walking = tree
                .walk
                .as_ref()
                .is_some_and(|walk| walk.next_cursor.is_some());
            if !member || tree.slot.in_flight.is_some() || !(walking || tree.slot.dirty) {
                continue;
            }
            let tag = self.tag(Pending::BoardTree { lane: lane.clone() });
            let Some(tree) = self.board.trees.get_mut(&lane) else {
                continue;
            };
            // A walk goes on from its own cursor whatever else is wanted meanwhile.
            let cursor = if walking {
                tree.walk.as_mut().and_then(|walk| walk.next_cursor.take())
            } else {
                tree.slot.dirty = false;
                tree.walk = Some(Walk::default());
                None
            };
            tree.slot.sent(tag);
            ctx.query(
                tag,
                Query::Execution(ExecutionQuery::ReadConversationPlanTree(PlanTreeQuery {
                    thread: tree.thread.clone(),
                    cursor,
                    limit: Some(TREE_PAGE),
                })),
            );
        }
    }

    fn read_attention(&mut self, ctx: &mut FeatureContext<'_>, lead: ThreadId) {
        let board = &mut self.board;
        if board.attention.in_flight.is_some() {
            return;
        }
        let after = std::mem::take(&mut board.attention_more)
            .then(|| board.next_after.clone())
            .flatten();
        if after.is_none() && !board.attention.dirty {
            return;
        }
        let first = after.is_none();
        if first {
            board.attention.dirty = false;
        }
        let generation = board.generation;
        let tag = self.tag(Pending::BoardAttention { first, generation });
        self.board.attention.sent(tag);
        ctx.query(
            tag,
            Query::Lanes(LanesQuery::ListLeadAttention(ListLeadAttention {
                lead_thread: lead,
                after,
            })),
        );
    }

    pub(super) fn header_answered(&mut self, tag: u64, reply: FeatureReply) {
        let board = &mut self.board;
        if !board.header.accept(tag) {
            return;
        }
        match reply {
            FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::ConversationPlan(
                summary,
            )))) => {
                board.summary = Some(*summary);
                board.header_stale = false;
                board.header_error = None;
            }
            FeatureReply::Query(Err(error)) => {
                board.header_stale = true;
                board.header_error = Some(error.message);
            }
            _ => {}
        }
    }

    pub(super) fn tree_answered(&mut self, tag: u64, lane: &LaneId, reply: FeatureReply) {
        let Some(tree) = self.board.trees.get_mut(lane) else {
            return;
        };
        if !tree.slot.accept(tag) {
            return;
        }
        let Some(mut walk) = tree.walk.take() else {
            return;
        };
        match reply {
            FeatureReply::Query(Ok(QueryReply::Execution(
                ExecutionReply::ConversationPlanTree(page),
            ))) => {
                // Pages of two revisions are not one tree.
                if walk.revision.is_some_and(|held| held != page.revision) {
                    tree.slot.dirty = true;
                    return;
                }
                walk.revision = Some(page.revision);
                walk.nodes.extend(page.nodes);
                walk.next_cursor = page.next_cursor;
                if walk.next_cursor.is_some() {
                    tree.walk = Some(walk);
                } else {
                    tree.nodes = Some(walk.nodes);
                    tree.stale = false;
                    tree.error = None;
                }
            }
            FeatureReply::Query(Err(error)) if error.code == Some(ErrorCode::Conflict) => {
                tree.slot.dirty = true;
            }
            FeatureReply::Query(Err(error)) => {
                tree.stale = true;
                tree.error = Some(error.message);
            }
            _ => {}
        }
    }

    pub(super) fn attention_answered(
        &mut self,
        tag: u64,
        first: bool,
        generation: u64,
        reply: FeatureReply,
    ) {
        let answering = self.answering;
        let board = &mut self.board;
        if !board.attention.accept(tag) {
            return;
        }
        match reply {
            FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::LeadAttention(page)))) => {
                if first {
                    board.generation += 1;
                    board.groups.clear();
                    board.unlisted = 0;
                    board.attention_failed = false;
                    board.attention_error = None;
                } else if generation != board.generation {
                    return;
                }
                for group in page.groups {
                    let stale = answering.is_some_and(|sent| {
                        board
                            .lane_changed_at
                            .get(&group.lane)
                            .is_some_and(|changed| *changed > sent)
                    });
                    board.groups.insert(group.lane.clone(), (group, stale));
                }
                board.unlisted = board.unlisted.saturating_add(page.unlisted);
                board.next_after = page.next_after;
            }
            FeatureReply::Query(Err(error)) => {
                board.attention_failed = true;
                board.attention_more = false;
                board.mark_attention_stale();
                if error.code == Some(ErrorCode::Conflict) {
                    board.attention.dirty = true;
                } else {
                    board.attention_error = Some(error.message);
                }
            }
            _ => {}
        }
    }

    /// A read of the lane list failed; `true` when the one restart of this refresh is due.
    pub(super) fn board_list_failed(&mut self, code: Option<ErrorCode>) -> bool {
        self.board.list_unknown = true;
        if code != Some(ErrorCode::Conflict) || self.board.list_conflict_retried {
            return false;
        }
        self.board.list_conflict_retried = true;
        self.board.list_restart = true;
        true
    }

    /// The rows a page of the lane list applied, after `self.lanes` and `next_cursor` took
    /// them in. A lane that a complete list lacks has left the lead.
    pub(super) fn board_list_applied(
        &mut self,
        first: bool,
        rows: Vec<(LaneId, ThreadId, Revision)>,
    ) {
        if first {
            self.board.list_unknown = false;
        }
        for (lane, thread, revision) in rows {
            match self.board.relations.get(&lane) {
                Some((held, at)) if *held == thread && *at == revision => {}
                Some(_) => self.relation_changed(&lane, Some((thread, revision))),
                None => {
                    self.board.relations.insert(lane, (thread, revision));
                }
            }
        }
        if self.next_cursor.is_some() {
            return;
        }
        let listed: BTreeSet<&LaneId> = self.lanes.iter().map(|lane| &lane.lane_id).collect();
        let departed: Vec<LaneId> = self
            .board
            .relations
            .keys()
            .filter(|lane| !listed.contains(lane))
            .cloned()
            .collect();
        for lane in departed {
            self.relation_changed(&lane, None);
        }
    }

    /// The lane belongs to the lead in another way than before (`None`: no longer).
    fn relation_changed(&mut self, lane: &LaneId, relation: Option<(ThreadId, Revision)>) {
        self.details.lane_changed(lane);
        let board = &mut self.board;
        board.header.invalidate();
        board.header_stale = true;
        board.attention.invalidate();
        board.groups.remove(lane);
        let Some((thread, revision)) = relation else {
            board.relations.remove(lane);
            board.expanded.retain(|held| held != lane);
            board.trees.remove(lane);
            return;
        };
        if let Some(tree) = board.trees.get_mut(lane) {
            tree.slot.invalidate();
            tree.walk = None;
            tree.stale = true;
            if tree.thread != thread {
                tree.thread = thread.clone();
                tree.nodes = None;
                tree.error = None;
                tree.stale = false;
            }
        }
        board.relations.insert(lane.clone(), (thread, revision));
    }

    /// What a list request in flight answers was read before a relation changed: discard it
    /// and read from the first page again.
    fn void_list(&mut self) {
        if self.list_in_flight() {
            self.board.list_void = true;
        } else if self.managed_pages < self.managed_target_pages {
            self.more_requested = false;
        }
        self.list_stale = self.thread.is_some();
    }

    /// Mark the attention of one lane stale, also for a read in flight.
    fn lane_attention_stale(&mut self, lane: &LaneId) {
        if let Some((_, stale)) = self.board.groups.get_mut(lane) {
            *stale = true;
        }
        if !self.sent_at.is_empty() {
            self.board
                .lane_changed_at
                .insert(lane.clone(), self.event_seq);
        }
    }

    /// Something changed for a lane that cannot be told: every group is stale.
    fn all_attention_stale(&mut self) {
        self.board.mark_attention_stale();
        self.board.attention.invalidate();
    }

    /// `ours`: the event concerns a list of the selected lead, as it stood before the event.
    pub(super) fn board_lane_changed(&mut self, lane: &LaneSummary, ours: bool) {
        if self.thread.is_none() {
            return;
        }
        let held = self.board.relations.get(&lane.lane_id);
        if !ours && held.is_none() {
            return;
        }
        let known = held.is_some();
        let unchanged = held.is_some_and(|(thread, revision)| {
            *thread == lane.thread_id && *revision == lane.management_revision
        });
        let member =
            lane.lead_thread_id == self.thread && lane.policy != LaneManagementPolicy::Detached;
        self.list_stale = true;
        self.board.header.dirty = true;
        self.board.attention.dirty = true;
        if member && unchanged {
            self.lane_attention_stale(&lane.lane_id);
        } else if member {
            let relation = (lane.thread_id.clone(), lane.management_revision);
            self.relation_changed(&lane.lane_id, Some(relation));
            self.void_list();
        } else if known {
            self.lanes.retain(|row| row.lane_id != lane.lane_id);
            self.relation_changed(&lane.lane_id, None);
            self.void_list();
        } else {
            self.all_attention_stale();
        }
    }

    pub(super) fn board_question(&mut self, question: &QuestionView) {
        let Some(lead) = &self.thread else {
            return;
        };
        let requester = &question.requester.thread;
        let lane = self.board.lane_of_thread(requester).cloned();
        let requester_known = lane.is_some() || requester == lead;
        let relevant = requester_known
            || match &question.target {
                // Addressed to a lead: ours, or a lane's of ours, or not our concern.
                QuestionTarget::Lead { lead_thread, .. } => {
                    lead_thread == lead || self.board.lane_of_thread(lead_thread).is_some()
                }
                // It may come from a lane not listed yet.
                QuestionTarget::User => true,
            };
        if !relevant {
            return;
        }
        self.board.attention.dirty = true;
        match lane {
            Some(lane) => {
                self.event_seq += 1;
                self.lane_attention_stale(&lane);
            }
            None => self.all_attention_stale(),
        }
    }

    pub(super) fn board_plan_changed(&mut self, thread: &ThreadId) {
        if self.thread.as_ref() == Some(thread) {
            self.board.header.dirty = true;
        } else if self.board.lane_of_thread(thread).is_none() {
            return;
        }
        self.board.attention.dirty = true;
        self.board_tree_changed(thread);
    }

    pub(super) fn board_tree_changed(&mut self, thread: &ThreadId) {
        for tree in self.board.trees.values_mut() {
            if tree.thread == *thread {
                tree.slot.dirty = true;
            }
        }
    }
}
