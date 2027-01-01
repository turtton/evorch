//! The thread tree of a project as the sidebar shows it, built from the core's
//! projection. Pure: nothing here draws.
//!
//! What the core does not say is approximated, never invented:
//! - a thread hangs under its lead when it is a lane (`ThreadSummary::lead_thread`),
//!   otherwise under its projected parent;
//! - a rewind replaces its source, so a version group shows one member: the one no
//!   other rewind points to (the newest of several);
//! - a thread with no projected tree is a root.
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap, HashSet};

use workbench_protocol::{
    ids::{RunId, ThreadId},
    namespaces::{execution::LearningStage, workspace::LineageType},
    views::{ApprovalState, QuestionTarget, RunPhase, RunSummary, ThreadState, ThreadSummary},
};

use super::learning::Learning;
use crate::core_client::cache::Cache;
use crate::panes::sidebar_widgets::{Attention, BranchKind, Hidden, RowStatus, nest};
use crate::panes::tab_attention::run_phase;
use crate::theme::tokens::ThreadRunPhase;

/// One displayed thread of a project and what its row shows.
#[derive(Clone, Copy, Debug)]
pub struct ThreadRow<'a> {
    pub summary: &'a ThreadSummary,
    /// Always use the summary in the list: a cached detail can outlive a rename.
    pub title: &'a str,
    /// Hangs under no displayed parent.
    pub display_root: bool,
    /// Pins, archives and restores itself: a displayed root, or a lane without a lead,
    /// which is its own family even where it hangs under the thread it was handed off from.
    pub own_controls: bool,
    /// Why it hangs under its parent; `None` for a root.
    pub kind: Option<BranchKind>,
    pub status: RowStatus,
    /// The stage of the learning from the root run while it is in progress, on an Idle or
    /// Done row only.
    pub learning: Option<LearningStage>,
    /// The run whose phase the row shows (see [`root_run`]), when it is known.
    pub root: Option<&'a RunId>,
    /// The thread runs: its root run works, or another run of it does (see [`RunState`]).
    pub running: bool,
    pub own: Attention,
    pub pinned: bool,
    pub archived: bool,
    /// A member of its family has a working run, so it cannot be archived.
    pub family_running: bool,
    /// The projection knows its sidebar record; unknown rows cannot be archived.
    pub has_sidebar_record: bool,
    /// The working directory the thread runs in, when the core reported one.
    pub active_root: Option<&'a str>,
}

impl<'a> ThreadRow<'a> {
    pub fn id(&self) -> &'a str {
        self.summary.id.as_str()
    }

    /// The `(thread, root)` whose learning this row needs read: an Idle or Done row of a known
    /// root.
    pub fn learning_source(&self) -> Option<(&'a ThreadId, &'a RunId)> {
        Some((&self.summary.id, learning_root(self.status, self.root)?))
    }
}

/// The root whose learning a row of `status` needs read.
fn learning_root(status: RowStatus, root: Option<&RunId>) -> Option<&RunId> {
    root.filter(|_| {
        matches!(
            status,
            RowStatus::Idle | RowStatus::Done | RowStatus::DoneLearningFailed
        )
    })
}

/// How a thread stands, as its row in the sidebar and in the narrow Web's list says it.
#[derive(Clone, Copy, Debug)]
pub(in crate::core_client) struct RowState<'a> {
    /// The run whose phase decides (see [`RunIndex::root_run`]), when it is known.
    pub(super) root: Option<&'a RunSummary>,
    pub status: RowStatus,
    /// The stage of the learning from the root run while it is in progress, when the row is
    /// Idle or Done.
    pub learning: Option<LearningStage>,
    running: bool,
}

impl<'a> RowState<'a> {
    /// The root whose learning the row needs read.
    pub fn learning_root(&self) -> Option<&'a RunId> {
        learning_root(self.status, self.root.map(|run| &run.id))
    }
}

/// The root run a lane dropped on `row` expects its lead to have, so the core can refuse the move
/// when that root was replaced. It is what the row shows, or else the root the sidebar record
/// names even though the run's summary is not cached, or else the only run without a parent that
/// the cache holds for a thread whose record names none yet (a thread whose first run started
/// after the record was read). `None` when none of these tells it.
pub(super) fn lead_root<'a>(cache: &'a Cache, row: &ThreadRow<'a>) -> Option<&'a RunId> {
    if row.root.is_some() {
        return row.root;
    }
    let record = row.summary.tree.as_deref()?;
    if let Some(named) = record.root_run.as_ref() {
        return Some(named);
    }
    let mut roots = cache
        .runs
        .values()
        .filter(|run| run.thread == row.summary.id && run.parent_run.is_none());
    let root = roots.next()?;
    roots.next().is_none().then_some(&root.id)
}

/// A project's displayed threads as `(row, depth)`, in tree order.
#[derive(Debug, Default)]
pub struct ProjectTree<'a> {
    /// Pinned roots first, then running families, then the newest.
    pub main: Vec<(ThreadRow<'a>, usize)>,
    /// Newest first.
    pub archived: Vec<(ThreadRow<'a>, usize)>,
}

/// `wait` and human waits share the wire phase `WaitingForUser`. A running shell owned
/// by a run with an unclassified wait is still work, but an explicit human wait keeps
/// its own status.
fn run_is_working(cache: &Cache, run: &RunSummary) -> bool {
    matches!(
        run.phase,
        RunPhase::Pending | RunPhase::Running | RunPhase::WaitingForApproval
    ) || (run.phase == RunPhase::WaitingForUser
        && run.waiting_kind.is_none()
        && cache.shell_jobs.has_running_job(&run.thread, &run.id))
}

/// What a thread's runs make of it, derived as the embedded workbench derives its
/// thread state. The core's `ThreadSummary::state` is not used for this: it says
/// Running while a run only waits for the user between turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunState {
    /// Its root run works, or another run of it does while the root has not stopped.
    Running,
    /// Its root run was cancelled.
    Stopped,
    /// Its root run failed.
    Failed,
    /// Nothing of it works: the root finished, waits for the user, or never ran.
    Settled,
}

/// The root the sidebar record of `thread` names: `None` without a record, `Some(None)` when
/// the record names no root or one that is not cached.
fn recorded_root<'a>(cache: &'a Cache, thread: &str) -> Option<Option<&'a RunSummary>> {
    let tree = cache
        .threads
        .get(thread)
        .and_then(|thread| thread.tree.as_deref())?;
    Some(
        tree.root_run
            .as_ref()
            .and_then(|root| cache.runs.get(root.as_str())),
    )
}

/// What a row shows of a thread nothing of which works, from its root run: how it ended or
/// why it waits. A wait the core gave no reason for, and a thread that never ran, show nothing.
fn settled_status(root: Option<&RunSummary>) -> RowStatus {
    let Some(root) = root else {
        return RowStatus::Other;
    };
    match run_phase(root) {
        ThreadRunPhase::Idle => RowStatus::Idle,
        ThreadRunPhase::Question => RowStatus::Asking,
        ThreadRunPhase::Done => RowStatus::Done,
        ThreadRunPhase::Stopped => RowStatus::Stopped,
        _ => RowStatus::Other,
    }
}

/// How `thread`'s runs leave it, from the `root` run the caller already resolved, which the
/// conversation view does from the root it follows (see [`RunState`]). One call scans every
/// run; a caller that derives the state of many threads uses [`RunIndex`], which scans once.
pub(crate) fn run_state_of(cache: &Cache, thread: &str, root: Option<&RunSummary>) -> RunState {
    settle(cache, root, || {
        // Subagents keep working while the root waits on them or between turns.
        cache.runs.values().any(|run| {
            run.thread.as_str() == thread
                && root.is_none_or(|root| root.id != run.id)
                && run_is_working(cache, run)
        })
    })
}

/// The state of a thread from its `root` run. `other_works` says whether another run of the
/// thread works; it is asked only when the root alone does not decide.
fn settle(
    cache: &Cache,
    root: Option<&RunSummary>,
    other_works: impl FnOnce() -> bool,
) -> RunState {
    if root.is_some_and(|run| run_is_working(cache, run)) {
        return RunState::Running;
    }
    let state = match root.map(|run| run.phase) {
        Some(RunPhase::Cancelled) => return RunState::Stopped,
        Some(RunPhase::Failed) => return RunState::Failed,
        _ => RunState::Settled,
    };
    if other_works() {
        RunState::Running
    } else {
        state
    }
}

/// What one pass needs of the runs to derive the state of every thread: the runs are scanned
/// once, not once per thread. It answers as [`run_state_of`] does with the root of
/// [`RunIndex::root_run`].
pub(in crate::core_client) struct RunIndex<'a> {
    cache: &'a Cache,
    /// Threads with a run of their own that works: every run counts, a child's or a
    /// superseded root's too.
    working: HashSet<&'a str>,
    /// Per thread, its only run without a parent (`None` when it has several). Built for the
    /// first thread without a sidebar record; threads with one never need it.
    sole_roots: OnceCell<HashMap<&'a str, Option<&'a RunSummary>>>,
}

impl<'a> RunIndex<'a> {
    pub(in crate::core_client) fn new(cache: &'a Cache) -> Self {
        let working = cache
            .runs
            .values()
            .filter(|run| run_is_working(cache, run))
            .map(|run| run.thread.as_str())
            .collect();
        Self {
            cache,
            working,
            sole_roots: OnceCell::new(),
        }
    }

    /// The threads with a run of their own that works.
    pub(super) fn working_threads(&self) -> &HashSet<&'a str> {
        &self.working
    }

    /// Use the observed sidebar root or, without a sidebar record, an unambiguous root.
    pub(super) fn root_run(&self, thread: &str) -> Option<&'a RunSummary> {
        if let Some(root) = recorded_root(self.cache, thread) {
            return root;
        }
        let roots = self.sole_roots.get_or_init(|| {
            let mut roots: HashMap<&str, Option<&RunSummary>> = HashMap::new();
            for run in self
                .cache
                .runs
                .values()
                .filter(|run| run.parent_run.is_none())
            {
                roots
                    .entry(run.thread.as_str())
                    .and_modify(|root| *root = None)
                    .or_insert(Some(run));
            }
            roots
        });
        roots.get(thread).copied().flatten()
    }

    /// How `thread`'s runs leave it (see [`RunState`]).
    pub(super) fn run_state(&self, thread: &str) -> RunState {
        self.run_state_of(thread, self.root_run(thread))
    }

    /// [`run_state_of`] for the `root` that [`RunIndex::root_run`] found for `thread`. Unless the
    /// root works, which decides, it does not work, so a working run of the thread is another
    /// one.
    pub(super) fn run_state_of(&self, thread: &str, root: Option<&RunSummary>) -> RunState {
        settle(self.cache, root, || self.working.contains(thread))
    }

    /// What the row of the thread `summary` says of it.
    pub(super) fn row_state(&self, summary: &ThreadSummary, learning: &Learning) -> RowState<'a> {
        let id = summary.id.as_str();
        let root = self.root_run(id);
        let state = self.run_state_of(id, root);
        let running = state == RunState::Running;
        let status = if state == RunState::Failed || summary.state == ThreadState::Failed {
            if root
                .and_then(crate::core_client::conversation::auto_restart_failure)
                .is_some()
            {
                RowStatus::FailedAutoRestart
            } else {
                RowStatus::Failed
            }
        } else if running {
            RowStatus::Running
        } else {
            match settled_status(root) {
                // Only a row that shows Done changes, and only for the learning from its own root.
                RowStatus::Done
                    if root.is_some_and(|run| learning.failed(&summary.id, &run.id)) =>
                {
                    RowStatus::DoneLearningFailed
                }
                settled => settled,
            }
        };
        let learning = root
            .filter(|_| matches!(status, RowStatus::Idle | RowStatus::Done))
            .and_then(|run| learning.in_progress(&summary.id, &run.id));
        RowState {
            root,
            status,
            learning,
            running,
        }
    }
}

/// How the threads of a project are listed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Listing {
    /// The sidebar's tree.
    Sidebar,
    /// The narrow Web's list: newest first and flat, with only the lanes under their lead.
    /// Its superseded versions stay listed, except those of lanes.
    Narrow,
}

/// The tree of `project`'s threads. `unread` holds the threads whose finished work
/// was not opened yet.
pub fn project_tree<'a>(
    cache: &'a Cache,
    project: &str,
    unread: &BTreeSet<String>,
    learning: &Learning,
) -> ProjectTree<'a> {
    listed_tree(cache, project, unread, learning, Listing::Sidebar)
}

/// [`project_tree`], listed as `listing` says.
pub(super) fn listed_tree<'a>(
    cache: &'a Cache,
    project: &str,
    unread: &BTreeSet<String>,
    learning: &Learning,
    listing: Listing,
) -> ProjectTree<'a> {
    let threads: HashMap<&'a str, &'a ThreadSummary> = cache
        .threads
        .values()
        .filter(|thread| thread.project.as_str() == project)
        .map(|thread| (thread.id.as_str(), thread))
        .collect();
    let tree = |id: &str| cache.threads.get(id)?.tree.as_deref();

    // Version groups: a rewind's root is found by walking its sources.
    let version_root = |id: &'a str| -> &'a str {
        let mut current = id;
        let mut seen = HashSet::from([id]);
        while let Some(detail) = tree(current)
            && detail.lineage == Some(LineageType::Rewind)
            && let Some(parent) = detail.parent_thread.as_ref()
            && let Some((&parent, _)) = threads.get_key_value(parent.as_str())
            && seen.insert(parent)
        {
            current = parent;
        }
        current
    };
    let roots: HashMap<&'a str, &'a str> =
        threads.keys().map(|&id| (id, version_root(id))).collect();
    // A rewind source is replaced by the rewind: it is not the group's visible version.
    let sources: HashSet<&str> = threads
        .keys()
        .filter_map(|&id| {
            let detail = tree(id)?;
            (detail.lineage == Some(LineageType::Rewind))
                .then(|| detail.parent_thread.as_ref().map(|p| p.as_str()))
                .flatten()
        })
        .collect();
    let mut visible: HashMap<&'a str, &'a str> = HashMap::new();
    let newest = |id: &str| (threads[id].updated_at, id.to_owned());
    for (&id, &root) in &roots {
        let candidate = !sources.contains(id);
        let entry = visible.entry(root).or_insert(id);
        let current = *entry;
        let current_candidate = !sources.contains(current);
        // A member no rewind points to wins; among those, the newest. A group whose
        // every member is a source (cyclic links) still shows its newest member.
        if (candidate, newest(id)) > (current_candidate, newest(current)) {
            *entry = id;
        }
    }
    let shown_version = |id: &'a str| visible[roots[id]];

    let without_lead = |id: &str| threads[id].lane && threads[id].lead_thread.is_none();
    // A thread hangs under its version root's parent, shown as that group's version.
    let display_parent = |id: &'a str| -> Option<&'a str> {
        let root = roots[id];
        let parent = threads[root]
            .lead_thread
            .as_ref()
            .or_else(|| tree(root).and_then(|d| d.parent_thread.as_ref()))?
            .as_str();
        let listed = threads
            .get_key_value(parent)
            .map(|(&parent, _)| shown_version(parent));
        // A lane without a lead does not follow its parent's archive: it hangs under one
        // listed in its own section and is a root otherwise.
        if without_lead(id) {
            return listed.filter(|parent| threads[parent].archived == threads[id].archived);
        }
        Some(listed.unwrap_or(parent))
    };
    let kind = |id: &'a str| -> Option<BranchKind> {
        let root = roots[id];
        if threads[root].lead_thread.is_some() {
            return Some(BranchKind::Lane);
        }
        match tree(root)?.lineage? {
            LineageType::Escalation => Some(BranchKind::Escalation),
            LineageType::Fork => Some(BranchKind::Fork),
            LineageType::Rewind => None,
        }
    };

    let questions: HashSet<&str> = cache
        .questions
        .values()
        .filter(|q| q.is_pending() && q.target == QuestionTarget::User)
        .map(|q| q.requester.thread.as_str())
        .collect();
    let approvals: HashSet<&str> = cache
        .approvals
        .values()
        .filter(|a| a.state == ApprovalState::Pending)
        .map(|a| a.thread.as_str())
        .collect();
    // Families with a working run, across every cached thread.
    let index = RunIndex::new(cache);
    let running_threads = index.working_threads();
    let running_families: HashSet<&str> = running_threads
        .iter()
        .filter_map(|id| Some(tree(id)?.family.as_ref()?.as_str()))
        .collect();

    let row = |id: &'a str| -> ThreadRow<'a> {
        let summary = threads[id];
        let tree = tree(id);
        let parent = display_parent(id);
        let RowState {
            root,
            status,
            learning,
            running,
        } = index.row_state(summary, learning);
        let family_running = match tree.and_then(|d| d.family.as_ref()) {
            Some(family) => running_families.contains(family.as_str()),
            None => running_threads.contains(id),
        };
        ThreadRow {
            summary,
            title: summary.title.as_str(),
            display_root: parent.is_none(),
            own_controls: parent.is_none() || without_lead(id),
            kind: kind(id).filter(|_| parent.is_some()),
            status,
            learning,
            root: root.map(|run| &run.id),
            running,
            own: Attention {
                question: questions.contains(id),
                approval: approvals.contains(id),
                unread: unread.contains(id),
                external: false,
            },
            pinned: summary.pinned,
            archived: summary.archived,
            family_running,
            has_sidebar_record: tree.is_some(),
            active_root: tree.and_then(|d| d.active_root.as_deref()),
        }
    };

    let (archived, main): (Vec<_>, Vec<_>) = threads
        .keys()
        .filter(|&&id| {
            shown_version(id) == id
                || (listing == Listing::Narrow && kind(id) != Some(BranchKind::Lane))
        })
        .map(|&id| row(id))
        .partition(|row| row.archived);
    match listing {
        Listing::Sidebar => ProjectTree {
            main: arrange(main, &display_parent, true),
            archived: arrange(archived, &display_parent, false),
        },
        Listing::Narrow => {
            let lead =
                |id: &'a str| display_parent(id).filter(|_| kind(id) == Some(BranchKind::Lane));
            ProjectTree {
                main: arrange(main, &lead, false),
                archived: arrange(archived, &lead, false),
            }
        }
    }
}

/// Sorts a section and nests it. Both sections run newest first by the latest
/// activity in each thread's displayed subtree; the main one keeps pinned roots
/// first, then families running anywhere in the subtree (a lane does not move).
fn arrange<'a>(
    mut rows: Vec<ThreadRow<'a>>,
    display_parent: &impl Fn(&'a str) -> Option<&'a str>,
    main: bool,
) -> Vec<(ThreadRow<'a>, usize)> {
    let shown: HashSet<&str> = rows.iter().map(ThreadRow::id).collect();
    let mut activity: HashMap<&str, u64> = rows
        .iter()
        .map(|row| (row.id(), row.summary.updated_at.get()))
        .collect();
    let mut running: HashSet<&str> = HashSet::new();
    for row in &rows {
        let at = row.summary.updated_at.get();
        if row.running {
            running.insert(row.id());
        }
        // Cyclic parent links stop at the first repeated ancestor.
        let mut seen = HashSet::from([row.id()]);
        let mut current = display_parent(row.id());
        while let Some(parent) = current.filter(|p| shown.contains(p) && seen.insert(p)) {
            let latest = activity.entry(parent).or_default();
            *latest = (*latest).max(at);
            if row.running {
                running.insert(parent);
            }
            current = display_parent(parent);
        }
    }
    rows.sort_by(|left, right| {
        let pinned = |row: &ThreadRow<'_>| main && row.pinned && row.display_root;
        let lifts = |row: &ThreadRow<'_>| {
            main && row.summary.lead_thread.is_none() && running.contains(row.id())
        };
        pinned(right)
            .cmp(&pinned(left))
            .then_with(|| lifts(right).cmp(&lifts(left)))
            .then_with(|| activity[right.id()].cmp(&activity[left.id()]))
            .then_with(|| left.title.cmp(right.title))
            .then_with(|| left.id().cmp(right.id()))
    });
    nest(&rows, |row| row.id(), |row| display_parent(row.id()))
        .into_iter()
        .map(|(index, depth)| (rows[index], depth))
        .collect()
}

/// Lanes a thread shows at first, and that each "See more" adds.
pub const LANE_PAGE: usize = 5;

/// How much of a thread's lane list is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneView {
    /// The person hid the list: no lane row, only a control to show them again.
    Collapsed,
    /// The first this many lanes in display order (at first [`LANE_PAGE`]); "See more" asks
    /// for [`LANE_PAGE`] more.
    Shown(usize),
}

/// The lane list of one thread that has lanes, as the limit left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaneGroup {
    /// The lanes the limit left out, with everything below them.
    pub omitted: Hidden,
    /// How many lanes the thread has.
    pub total: usize,
    /// How many of them the limit left out.
    pub omitted_lanes: usize,
    /// The lane list is open (not [`LaneView::Collapsed`]).
    pub open: bool,
    /// The row depth of its lanes.
    pub depth: usize,
}

/// Rows with the lane lists limited.
#[derive(Debug, Default)]
pub struct LaneLimit<'a> {
    pub rows: Vec<(ThreadRow<'a>, usize)>,
    /// The groups by the thread they belong to.
    pub groups: HashMap<&'a str, LaneGroup>,
    /// What the limit left out anywhere below a kept row, by the row's thread: a folded
    /// row adds it to what its shown descendants roll up.
    pub omitted_below: HashMap<&'a str, Hidden>,
    /// By the index in `rows` of the last row of a thread's shown lanes (the thread's own
    /// row when none is shown), the threads whose lane controls follow it, innermost first.
    /// So the controls come before the thread's forks.
    pub controls: HashMap<usize, Vec<&'a str>>,
}

/// The end (exclusive) of the subtree that starts at `rows[index]`.
fn subtree_end(rows: &[(ThreadRow<'_>, usize)], index: usize) -> usize {
    let depth = rows[index].1;
    index
        + 1
        + rows[index + 1..]
            .iter()
            .take_while(|(_, next)| *next > depth)
            .count()
}

/// Puts the lanes of every thread in the order the sidebar lists them: the lanes first, the
/// ones whose close stands (`closed`) after the others, each group newest first; then the
/// other children in their order. The lane controls follow the lanes, so they come before
/// every fork.
///
/// "Newest" is the thread's `updated_at`, the core's latest activity of the thread. The
/// core does not report when the user or the lead last wrote to a lane.
pub fn order_lanes<'a>(
    rows: &[(ThreadRow<'a>, usize)],
    closed: impl Fn(&ThreadRow<'a>) -> bool,
) -> Vec<(ThreadRow<'a>, usize)> {
    fn level<'a>(
        rows: &[(ThreadRow<'a>, usize)],
        closed: &impl Fn(&ThreadRow<'a>) -> bool,
        out: &mut Vec<(ThreadRow<'a>, usize)>,
    ) {
        let mut subtrees = Vec::new();
        let mut start = 0;
        while start < rows.len() {
            let end = subtree_end(rows, start);
            subtrees.push(&rows[start..end]);
            start = end;
        }
        let is_lane =
            |subtree: &[(ThreadRow<'a>, usize)]| subtree[0].0.kind == Some(BranchKind::Lane);
        let mut lanes: Vec<_> = subtrees.iter().copied().filter(|s| is_lane(s)).collect();
        lanes.sort_by_key(|subtree| {
            let row = &subtree[0].0;
            (closed(row), std::cmp::Reverse(row.summary.updated_at.get()))
        });
        let others = subtrees.iter().copied().filter(|s| !is_lane(s));
        for subtree in lanes.into_iter().chain(others) {
            out.push(subtree[0]);
            level(&subtree[1..], closed, out);
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    level(rows, &closed, &mut out);
    out
}

/// Limits every thread's lane list to what `view` says; `rows` have their lanes in
/// display order (see [`order_lanes`]), so the ones left out are the oldest, and the
/// closed ones first. Forks and escalations are not counted and stay.
pub fn limit_lanes<'a>(
    rows: &[(ThreadRow<'a>, usize)],
    view: impl Fn(&str) -> LaneView,
) -> LaneLimit<'a> {
    let mut dropped = vec![false; rows.len()];
    let mut groups = HashMap::new();
    let mut ends = Vec::new();
    for (lead, &(row, depth)) in rows.iter().enumerate() {
        let end = subtree_end(rows, lead);
        let mut group = LaneGroup {
            omitted: Hidden::default(),
            total: 0,
            omitted_lanes: 0,
            open: view(row.id()) != LaneView::Collapsed,
            depth: depth + 1,
        };
        // Where the lanes shown end: the controls follow.
        let mut lanes_end = lead + 1;
        let mut child = lead + 1;
        while child < end {
            let next = subtree_end(rows, child);
            if rows[child].1 == depth + 1 && rows[child].0.kind == Some(BranchKind::Lane) {
                group.total += 1;
                let shown = match view(row.id()) {
                    LaneView::Collapsed => false,
                    LaneView::Shown(limit) => group.total <= limit,
                };
                if shown {
                    lanes_end = next;
                } else {
                    group.omitted_lanes += 1;
                    for index in child..next {
                        dropped[index] = true;
                        let (gone, _) = rows[index];
                        group.omitted = Hidden {
                            count: group.omitted.count + 1,
                            running: group.omitted.running || gone.running,
                            attention: group.omitted.attention.merge(gone.own),
                        };
                    }
                }
            }
            child = next;
        }
        if group.total > 0 {
            groups.insert(row.id(), group);
            // An open list of one page has nothing to press, so it takes no row.
            if !group.open || group.omitted_lanes > 0 || group.total > LANE_PAGE {
                ends.push((lead, lanes_end));
            }
        }
    }
    let mut position = vec![None; rows.len()];
    let mut kept = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if !dropped[index] {
            position[index] = Some(kept.len());
            kept.push(*row);
        }
    }
    let mut omitted_below: HashMap<&'a str, Hidden> = HashMap::new();
    let mut ancestors: Vec<(usize, usize)> = Vec::new();
    for (index, &(row, depth)) in rows.iter().enumerate() {
        while ancestors.last().is_some_and(|&(_, above)| above >= depth) {
            ancestors.pop();
        }
        if dropped[index] {
            for &(ancestor, _) in ancestors.iter().filter(|&&(at, _)| !dropped[at]) {
                let below = omitted_below.entry(rows[ancestor].0.id()).or_default();
                *below = Hidden {
                    count: below.count + 1,
                    running: below.running || row.running,
                    attention: below.attention.merge(row.own),
                };
            }
        }
        ancestors.push((index, depth));
    }
    let mut controls: HashMap<usize, Vec<&'a str>> = HashMap::new();
    // A deeper thread starts later in tree order, so reading backwards gives innermost first.
    for &(lead, lanes_end) in ends.iter().rev() {
        if let Some(last) = (lead..lanes_end).rev().find_map(|index| position[index]) {
            controls.entry(last).or_default().push(rows[lead].0.id());
        }
    }
    LaneLimit {
        rows: kept,
        groups,
        omitted_below,
        controls,
    }
}

/// Count live threads, including hidden rewound versions.
pub fn live_count(cache: &Cache, project: &str) -> usize {
    cache
        .threads
        .values()
        .filter(|thread| thread.project.as_str() == project && !thread.archived)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_protocol::{
        events::{EventCursor, EventEnvelope, SnapshotItem, UiEvent},
        ids::{ProjectId, RunId, SubscriptionId, ThreadId},
        namespaces::{
            ExecutionEvent,
            execution::shell::{ShellJobState, ShellJobView},
            workspace::ThreadDetail,
        },
        views::{RunRole, RunSummary, RunWaitingKind},
        wire::{InstanceEpoch, Revision, Sequence, UnixMillis},
    };

    fn summary(id: &str, project: &str, updated: u64) -> ThreadSummary {
        ThreadSummary {
            archived: false,
            pinned: false,
            tree: None,
            id: ThreadId::new(id).unwrap(),
            project: ProjectId::new(project).unwrap(),
            title: format!("summary {id}"),
            state: ThreadState::Idle,
            lead_thread: None,
            branch_origin: None,
            lane: false,
            lane_delivery_scan_stalled: false,
            plan_progress: None,
            reminders: None,
            revision: Revision(1),
            updated_at: UnixMillis(updated),
        }
    }

    fn detail(id: &str) -> ThreadDetail {
        ThreadDetail {
            thread: ThreadId::new(id).unwrap(),
            project: ProjectId::new("p").unwrap(),
            title: id.into(),
            family: Some(ThreadId::new(id).unwrap()),
            parent_thread: None,
            lineage: None,
            root_run: None,
            active_root: None,
            model_choice: workbench_protocol::commands::ModelChoice::RoleDefault,
            chat_role: None,
            extra_read_dirs: Vec::new(),
            archived: false,
            pinned: false,
            revision: Revision(1),
            sandbox_review: None,
        }
    }

    fn child(id: &str, parent: &str, lineage: LineageType) -> ThreadDetail {
        ThreadDetail {
            parent_thread: Some(ThreadId::new(parent).unwrap()),
            lineage: Some(lineage),
            family: Some(ThreadId::new(parent).unwrap()),
            ..detail(id)
        }
    }

    fn run(id: &str, thread: &str, phase: RunPhase) -> RunSummary {
        RunSummary {
            id: RunId::new(id).unwrap(),
            thread: ThreadId::new(thread).unwrap(),
            parent_run: None,
            role: RunRole::Orchestrator,
            context: None,
            phase,
            waiting_kind: None,
            idle_compact_due_at: None,
            automatic_wake_failure: None,
            revision: Revision(1),
        }
    }

    fn shell_job(run: &RunSummary) -> ShellJobView {
        ShellJobView {
            thread: run.thread.clone(),
            run: run.id.clone(),
            job_uid: "shell-1".into(),
            handle: "job-1".into(),
            source_call_id: Some("shell-call".into()),
            command: None,
            state: ShellJobState::Running,
            exit_code: None,
            observed_seq: 1,
        }
    }

    struct World {
        cache: Cache,
        learning: Learning,
        next_tag: u64,
    }

    impl World {
        fn new(threads: &[(&str, u64)]) -> Self {
            let mut cache = Cache::default();
            for &(id, updated) in threads {
                cache.threads.insert(id.into(), summary(id, "p", updated));
            }
            Self {
                cache,
                learning: Learning::default(),
                next_tag: 0,
            }
        }

        fn detail(&mut self, detail: ThreadDetail) -> &mut Self {
            let summary = self.cache.threads.get_mut(detail.thread.as_str()).unwrap();
            summary.title = detail.title;
            summary.archived = detail.archived;
            summary.pinned = detail.pinned;
            summary.tree = Some(Box::new(workbench_protocol::views::ThreadTreeSummary {
                family: detail.family,
                parent_thread: detail.parent_thread,
                lineage: detail.lineage,
                root_run: detail.root_run,
                active_root: detail.active_root,
            }));
            self
        }

        fn tree(&self) -> ProjectTree<'_> {
            project_tree(&self.cache, "p", &BTreeSet::new(), &self.learning)
        }
    }

    fn shape<'a>(rows: &[(ThreadRow<'a>, usize)]) -> Vec<(&'a str, usize)> {
        rows.iter().map(|(row, depth)| (row.id(), *depth)).collect()
    }

    fn find<'a, 'r>(rows: &'r [(ThreadRow<'a>, usize)], id: &str) -> &'r ThreadRow<'a> {
        &rows.iter().find(|(row, _)| row.id() == id).unwrap().0
    }

    // Given: a lead with a lane, a fork and an escalation under it
    // When: the tree is built
    // Then: each hangs under the lead with its kind; the lead is a root without one
    #[test]
    fn lanes_nest_under_their_lead_and_forks_and_escalations_under_their_parent() {
        let mut world = World::new(&[("lead", 10), ("lane", 9), ("fork", 8), ("esc", 7)]);
        world.cache.threads.get_mut("lane").unwrap().lead_thread =
            Some(ThreadId::new("lead").unwrap());
        world
            .detail(detail("lead"))
            .detail(detail("lane"))
            .detail(child("fork", "lead", LineageType::Fork))
            .detail(child("esc", "lead", LineageType::Escalation));
        let tree = world.tree();
        assert_eq!(
            shape(&tree.main),
            [("lead", 0), ("lane", 1), ("fork", 1), ("esc", 1)]
        );
        let kinds: Vec<_> = tree.main.iter().map(|(row, _)| row.kind).collect();
        assert_eq!(
            kinds,
            [
                None,
                Some(BranchKind::Lane),
                Some(BranchKind::Fork),
                Some(BranchKind::Escalation)
            ]
        );
        assert!(tree.main[0].0.display_root && !tree.main[1].0.display_root);
    }

    /// A lane without a lead that a handoff made, as the core projects it: its own family,
    /// with the thread it came from as its display parent.
    fn handed_off(world: &mut World, lane: &str, source: &str, archived: bool) {
        world.cache.threads.get_mut(lane).unwrap().lane = true;
        world.detail(ThreadDetail {
            family: Some(ThreadId::new(lane).unwrap()),
            archived,
            ..child(lane, source, LineageType::Escalation)
        });
    }

    // Given: a source thread with a lane it handed off to, a lane without a lead that no handoff
    //        made, and a handoff lane whose source is not listed
    // When: the tree is built
    // Then: only the first hangs under the source, as an escalation that keeps its own controls;
    //       the others are roots
    #[test]
    fn a_handoff_lane_hangs_under_its_source_and_keeps_its_own_controls() {
        let mut world = World::new(&[("source", 10), ("handoff", 9), ("opened", 8), ("orphan", 7)]);
        world.detail(detail("source")).detail(detail("opened"));
        world.cache.threads.get_mut("opened").unwrap().lane = true;
        handed_off(&mut world, "handoff", "source", false);
        handed_off(&mut world, "orphan", "handoff-source-run-1", false);
        let tree = world.tree();
        assert_eq!(
            shape(&tree.main),
            [("source", 0), ("handoff", 1), ("opened", 0), ("orphan", 0)]
        );
        let handoff = find(&tree.main, "handoff");
        assert_eq!(handoff.kind, Some(BranchKind::Escalation));
        assert!(!handoff.display_root && handoff.own_controls);
        for id in ["opened", "orphan"] {
            let row = find(&tree.main, id);
            assert!(
                row.display_root && row.own_controls && row.kind.is_none(),
                "{id}"
            );
        }
    }

    // Given: a handoff lane whose source, or which itself, is archived, or both are
    // When: the tree is built
    // Then: it hangs under its source only in the section that lists both; apart from it, it is
    //       a root that pins like one
    #[test]
    fn a_handoff_lane_hangs_under_its_source_only_in_the_same_section() {
        for (source_archived, lane_archived) in [(true, false), (false, true), (true, true)] {
            let mut world = World::new(&[("newer", 30), ("source", 10), ("handoff", 9)]);
            world.detail(detail("newer")).detail(ThreadDetail {
                archived: source_archived,
                ..detail("source")
            });
            handed_off(&mut world, "handoff", "source", lane_archived);
            world.cache.threads.get_mut("handoff").unwrap().pinned = true;
            let tree = world.tree();
            let section = if lane_archived {
                &tree.archived
            } else {
                &tree.main
            };
            let handoff = find(section, "handoff");
            let nested = source_archived && lane_archived;
            assert_eq!(
                handoff.display_root, !nested,
                "{source_archived} {lane_archived}"
            );
            assert_eq!(handoff.kind, nested.then_some(BranchKind::Escalation));
            assert!(handoff.own_controls);
            if !lane_archived {
                assert_eq!(shape(&tree.main), [("handoff", 0), ("newer", 0)]);
            }
        }
    }

    // Given: a handoff lane that a lead then manages
    // When: the tree is built
    // Then: it hangs under the lead as any lane, without controls of its own
    #[test]
    fn a_handoff_lane_with_a_lead_hangs_under_the_lead() {
        let mut world = World::new(&[("lead", 10), ("source", 9), ("handoff", 8)]);
        world.detail(detail("lead")).detail(detail("source"));
        handed_off(&mut world, "handoff", "source", false);
        world.cache.threads.get_mut("handoff").unwrap().lead_thread =
            Some(ThreadId::new("lead").unwrap());
        let tree = world.tree();
        assert_eq!(
            shape(&tree.main),
            [("lead", 0), ("handoff", 1), ("source", 0)]
        );
        let handoff = find(&tree.main, "handoff");
        assert_eq!(handoff.kind, Some(BranchKind::Lane));
        assert!(!handoff.own_controls);
    }

    // Given: a root rewound once, whose rewound-away version has a fork
    // When: the tree is built
    // Then: only the rewind is listed, at the root's place, and the fork hangs under it
    #[test]
    fn rewound_versions_are_hidden_and_children_follow_the_visible_version() {
        let mut world = World::new(&[("root", 5), ("rewind", 6), ("fork", 4)]);
        world
            .detail(detail("root"))
            .detail(child("rewind", "root", LineageType::Rewind))
            .detail(child("fork", "root", LineageType::Fork));
        let tree = world.tree();
        assert_eq!(shape(&tree.main), [("rewind", 0), ("fork", 1)]);
        let rewind = find(&tree.main, "rewind");
        assert!(rewind.display_root && rewind.kind.is_none());
        assert_eq!(find(&tree.main, "fork").kind, Some(BranchKind::Fork));
    }

    #[test]
    fn an_unknown_detail_renders_as_a_root_with_the_summary_title() {
        let world = World::new(&[("t", 1)]);
        let tree = world.tree();
        assert_eq!(shape(&tree.main), [("t", 0)]);
        let row = tree.main[0].0;
        assert_eq!(row.title, "summary t");
        assert!(row.display_root && !row.pinned && !row.archived && !row.has_sidebar_record);
    }

    // Given: an old pinned root, a running root, two idle roots and two archived ones
    // When: the tree is built
    // Then: the pinned root leads, the running one follows, then the newest; the archived
    //       ones form their own list, newest first
    #[test]
    fn main_sorts_pinned_roots_then_running_then_newest_and_archived_is_newest_first() {
        let mut world = World::new(&[
            ("pinned", 1),
            ("running", 2),
            ("new", 30),
            ("old", 20),
            ("gone-old", 40),
            ("gone-new", 50),
        ]);
        world.cache.threads.get_mut("running").unwrap().state = ThreadState::Running;
        world
            .cache
            .runs
            .insert("r".into(), run("r", "running", RunPhase::Running));
        let pinned = ThreadDetail {
            pinned: true,
            ..detail("pinned")
        };
        let archived = |id| ThreadDetail {
            archived: true,
            ..detail(id)
        };
        world
            .detail(pinned)
            .detail(archived("gone-old"))
            .detail(archived("gone-new"));
        let tree = world.tree();
        assert_eq!(
            shape(&tree.main),
            [("pinned", 0), ("running", 0), ("new", 0), ("old", 0)]
        );
        assert_eq!(shape(&tree.archived), [("gone-new", 0), ("gone-old", 0)]);
        assert_eq!(find(&tree.main, "running").status, RowStatus::Running);
    }

    #[test]
    fn failed_comes_from_the_root_run_phase() {
        let mut world = World::new(&[("t", 1), ("u", 1)]);
        world
            .cache
            .runs
            .insert("r".into(), run("r", "t", RunPhase::Failed));
        // A failed child run does not fail the thread; a finished root settles as Done.
        let mut child_run = run("c", "u", RunPhase::Failed);
        child_run.parent_run = Some(RunId::new("ru").unwrap());
        world.cache.runs.insert("c".into(), child_run);
        world
            .cache
            .runs
            .insert("ru".into(), run("ru", "u", RunPhase::Done));
        world
            .detail(ThreadDetail {
                root_run: Some(RunId::new("r").unwrap()),
                ..detail("t")
            })
            .detail(ThreadDetail {
                root_run: Some(RunId::new("ru").unwrap()),
                ..detail("u")
            });
        let tree = world.tree();
        assert_eq!(find(&tree.main, "t").status, RowStatus::Failed);
        assert_eq!(find(&tree.main, "u").status, RowStatus::Done);
    }

    #[test]
    fn a_running_family_member_disables_archive() {
        let mut world = World::new(&[("root", 2), ("fork", 1), ("other", 3)]);
        world
            .detail(detail("root"))
            .detail(child("fork", "root", LineageType::Fork))
            .detail(detail("other"));
        world
            .cache
            .runs
            .insert("r".into(), run("r", "fork", RunPhase::WaitingForApproval));
        let tree = world.tree();
        assert!(find(&tree.main, "root").family_running);
        assert!(!find(&tree.main, "other").family_running);
    }

    // Given: an old thread whose root run finished a turn and waits for the user (the
    //       core's summary still says Running) and a newer idle thread
    // When: the tree is built
    // Then: the waiting thread is idle as in the embedded workbench: no spinner, its
    //       family can be archived, and it is not lifted above the newer thread
    #[test]
    fn a_root_waiting_for_the_user_is_idle_and_archivable() {
        let mut world = World::new(&[("waiting", 1), ("newer", 2)]);
        world.cache.threads.get_mut("waiting").unwrap().state = ThreadState::Running;
        world
            .cache
            .runs
            .insert("r".into(), run("r", "waiting", RunPhase::WaitingForUser));
        world
            .detail(ThreadDetail {
                root_run: Some(RunId::new("r").unwrap()),
                ..detail("waiting")
            })
            .detail(detail("newer"));
        let tree = world.tree();
        assert_eq!(shape(&tree.main), [("newer", 0), ("waiting", 0)]);
        let waiting = find(&tree.main, "waiting");
        assert!(!waiting.running && !waiting.family_running);
        assert_eq!(waiting.status, RowStatus::Other);
    }

    #[test]
    fn a_subagent_waiting_for_its_background_shell_keeps_the_thread_running() {
        let mut world = World::new(&[("chat", 1)]);
        let root = run("orchestrator", "chat", RunPhase::Running);
        let worker = RunSummary {
            parent_run: Some(root.id.clone()),
            role: RunRole::Worker,
            ..run("subagent", "chat", RunPhase::Running)
        };
        let job = shell_job(&worker);
        world.cache.snapshot(SnapshotItem::Run(root.clone()));
        world.cache.snapshot(SnapshotItem::Run(worker.clone()));
        world.cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });

        let deliver = |cache: &mut Cache, sequence, event| {
            assert!(cache.event(EventEnvelope {
                subscription_id: SubscriptionId::new("sub").unwrap(),
                caused_by_request_id: None,
                cursor: EventCursor {
                    core_epoch: InstanceEpoch(1),
                    sequence: Sequence(sequence),
                },
                event: UiEvent::Execution(event),
            }));
        };
        deliver(
            &mut world.cache,
            1,
            ExecutionEvent::ShellJobChanged { job: job.clone() },
        );
        // The parent's wait for the child and the child's wait for its own shell have
        // the same wire phase and no waiting kind. Only the child has an active shell.
        for (sequence, run) in [(2, root), (3, worker)] {
            deliver(
                &mut world.cache,
                sequence,
                ExecutionEvent::RunChanged {
                    run: RunSummary {
                        phase: RunPhase::WaitingForUser,
                        revision: Revision(2),
                        ..run
                    },
                },
            );
        }
        let tree = world.tree();
        let row = find(&tree.main, "chat");
        assert_eq!(row.status, RowStatus::Running);
        assert!(row.running && row.family_running);

        deliver(
            &mut world.cache,
            4,
            ExecutionEvent::ShellJobChanged {
                job: ShellJobView {
                    state: ShellJobState::Completed,
                    exit_code: Some(0),
                    ..job
                },
            },
        );
        // A retained terminal job is not evidence of work, even before RunChanged arrives.
        let tree = world.tree();
        let row = find(&tree.main, "chat");
        assert_eq!(row.status, RowStatus::Other);
        assert!(!row.running && !row.family_running);
    }

    #[test]
    fn human_waits_keep_their_sidebar_status_even_with_a_background_shell() {
        for (kind, expected) in [
            (RunWaitingKind::TurnCompleted, RowStatus::Idle),
            (RunWaitingKind::BlockingQuestions, RowStatus::Asking),
        ] {
            let mut world = World::new(&[("chat", 1)]);
            let root = RunSummary {
                waiting_kind: Some(kind),
                ..run("orchestrator", "chat", RunPhase::WaitingForUser)
            };
            world
                .cache
                .snapshot(SnapshotItem::ShellJob(shell_job(&root)));
            world.cache.snapshot(SnapshotItem::Run(root));
            let tree = world.tree();
            let row = find(&tree.main, "chat");
            assert_eq!(row.status, expected);
            assert!(!row.running && !row.family_running);
        }
    }

    // Given: threads whose roots finished a turn, wait for an answer, wait for another
    //        reason, finished and were stopped, and one whose idle root has a subagent working
    // When: the tree is built
    // Then: a settled row says how its root ended or why it waits, a wait with no reason
    //       says nothing, and work that goes on keeps the row Running and what it was
    #[test]
    fn a_settled_row_shows_how_its_root_ended_or_why_it_waits() {
        let ids = ["idle", "asking", "other", "done", "stopped", "busy"];
        let mut world = World::new(&ids.map(|id| (id, 1)));
        let waits = RunPhase::WaitingForUser;
        let setups = [
            ("idle", waits, Some(RunWaitingKind::TurnCompleted)),
            ("asking", waits, Some(RunWaitingKind::BlockingQuestions)),
            ("other", waits, None),
            ("done", RunPhase::Done, None),
            ("stopped", RunPhase::Cancelled, None),
            ("busy", waits, Some(RunWaitingKind::TurnCompleted)),
        ];
        for (id, phase, kind) in setups {
            let root = format!("r-{id}");
            let mut run = run(&root, id, phase);
            run.waiting_kind = kind;
            world.cache.runs.insert(root.clone(), run);
            world.detail(ThreadDetail {
                root_run: Some(RunId::new(&root).unwrap()),
                ..detail(id)
            });
        }
        let mut worker = run("w", "busy", RunPhase::Running);
        worker.parent_run = Some(RunId::new("r-busy").unwrap());
        world.cache.runs.insert("w".into(), worker);
        let tree = world.tree();
        let status = |id: &str| find(&tree.main, id).status;
        assert_eq!(status("idle"), RowStatus::Idle);
        assert_eq!(status("asking"), RowStatus::Asking);
        assert_eq!(status("other"), RowStatus::Other);
        assert_eq!(status("done"), RowStatus::Done);
        assert_eq!(status("stopped"), RowStatus::Stopped);
        assert_eq!(status("busy"), RowStatus::Running);
        for id in ["idle", "asking", "other", "done", "stopped"] {
            let row = find(&tree.main, id);
            assert!(!row.running && !row.family_running, "{id} stays archivable");
        }
        assert!(find(&tree.main, "busy").running);
    }

    // Given: a thread no run of which is known
    // When: the tree is built
    // Then: it shows nothing, not an Idle moon
    #[test]
    fn a_thread_that_never_ran_has_no_status() {
        let world = World::new(&[("new", 1)]);
        assert_eq!(find(&world.tree().main, "new").status, RowStatus::Other);
    }

    // Given: a root waiting on an approval, and another whose root waits for the user
    //        while a subagent of it runs
    // When: the tree is built
    // Then: both run, as in the embedded workbench
    #[test]
    fn an_approval_or_a_working_subagent_keeps_a_thread_running() {
        let mut world = World::new(&[("approval", 1), ("lead", 1)]);
        world.cache.runs.insert(
            "a".into(),
            run("a", "approval", RunPhase::WaitingForApproval),
        );
        world
            .cache
            .runs
            .insert("l".into(), run("l", "lead", RunPhase::WaitingForUser));
        let mut subagent = run("s", "lead", RunPhase::Running);
        subagent.parent_run = Some(RunId::new("l").unwrap());
        world.cache.runs.insert("s".into(), subagent);
        world
            .detail(ThreadDetail {
                root_run: Some(RunId::new("a").unwrap()),
                ..detail("approval")
            })
            .detail(ThreadDetail {
                root_run: Some(RunId::new("l").unwrap()),
                ..detail("lead")
            });
        let tree = world.tree();
        for id in ["approval", "lead"] {
            let row = find(&tree.main, id);
            assert!(row.running && row.family_running, "{id}");
            assert_eq!(row.status, RowStatus::Running, "{id}");
        }
    }

    #[test]
    fn the_project_count_excludes_archived_threads() {
        let mut world = World::new(&[("live", 1), ("unknown", 1), ("gone", 1)]);
        world
            .cache
            .threads
            .insert("elsewhere".into(), summary("elsewhere", "q", 1));
        world.detail(detail("live")).detail(ThreadDetail {
            archived: true,
            ..detail("gone")
        });
        assert_eq!(live_count(&world.cache, "p"), 2);
    }

    /// "lead" with a fork and lanes `l1..` (a higher number is newer); the lanes in
    /// `closed` are marked in the returned set.
    fn lead_with_lanes(count: u64) -> World {
        let mut threads = vec![("lead".to_owned(), 1_000), ("fork".to_owned(), 5)];
        threads.extend((1..=count).map(|n| (format!("l{n}"), 100 + n)));
        let refs: Vec<(&str, u64)> = threads.iter().map(|(id, at)| (id.as_str(), *at)).collect();
        let mut world = World::new(&refs);
        world.detail(detail("lead"));
        world.detail(child("fork", "lead", LineageType::Fork));
        for n in 1..=count {
            world
                .cache
                .threads
                .get_mut(&format!("l{n}"))
                .unwrap()
                .lead_thread = Some(ThreadId::new("lead").unwrap());
            world.detail(detail(&format!("l{n}")));
        }
        world
    }

    fn ids(rows: &[(ThreadRow<'_>, usize)]) -> Vec<String> {
        rows.iter().map(|(row, _)| row.id().to_owned()).collect()
    }

    // Given: a lead with a lane that was rewound and a fork newer than the lead's own activity,
    //        a pinned thread, a thread that was rewound, and an archived lead with a lane
    // When: the threads are listed for the narrow Web
    // Then: only the lanes are set in, a family sits by its newest activity, a fork and a
    //       pinned thread keep their flat places, both versions of the plain thread stay and
    //       only the shown version of the lane does
    #[test]
    fn the_narrow_listing_nests_only_the_lanes_of_the_flat_list() {
        let mut world = World::new(&[
            ("lead", 10),
            ("lane", 20),
            ("lane2", 30),
            ("fork", 25),
            ("pinned", 5),
            ("old", 3),
            ("new", 4),
            ("gone", 2),
            ("gone-lane", 1),
        ]);
        for (lane, lead) in [("lane", "lead"), ("gone-lane", "gone")] {
            world.cache.threads.get_mut(lane).unwrap().lead_thread =
                Some(ThreadId::new(lead).unwrap());
        }
        world
            .detail(detail("lead"))
            .detail(detail("lane"))
            .detail(child("lane2", "lane", LineageType::Rewind))
            .detail(child("fork", "lead", LineageType::Fork))
            .detail(ThreadDetail {
                pinned: true,
                ..detail("pinned")
            })
            .detail(detail("old"))
            .detail(child("new", "old", LineageType::Rewind))
            .detail(ThreadDetail {
                archived: true,
                ..detail("gone")
            })
            .detail(ThreadDetail {
                archived: true,
                ..detail("gone-lane")
            });
        let tree = listed_tree(
            &world.cache,
            "p",
            &BTreeSet::new(),
            &world.learning,
            Listing::Narrow,
        );
        let depths = |rows: &[(ThreadRow<'_>, usize)]| {
            rows.iter()
                .map(|(row, depth)| (row.id().to_owned(), *depth))
                .collect::<Vec<_>>()
        };
        let expected = |rows: &[(&str, usize)]| {
            rows.iter()
                .map(|&(id, depth)| (id.to_owned(), depth))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            depths(&tree.main),
            expected(&[
                ("lead", 0),
                ("lane2", 1),
                ("fork", 0),
                ("pinned", 0),
                ("new", 0),
                ("old", 0),
            ])
        );
        assert_eq!(
            depths(&tree.archived),
            expected(&[("gone", 0), ("gone-lane", 1)])
        );
    }

    // Given: a lead with six lanes, l2 and l5 closed, and a fork that is older than all
    // When: the lanes are ordered
    // Then: the open lanes come newest first, then the closed ones newest first; the fork,
    //       not a lane, keeps its place at the end
    #[test]
    fn closed_lanes_follow_the_open_ones_each_newest_first() {
        let world = lead_with_lanes(6);
        let tree = world.tree();
        let ordered = order_lanes(&tree.main, |row| ["l2", "l5"].contains(&row.id()));
        assert_eq!(
            ids(&ordered),
            ["lead", "l6", "l4", "l3", "l1", "l5", "l2", "fork"]
        );
    }

    // Given: a lead with seven lanes, the three newest closed, its list open at the page limit
    // When: its lanes are limited
    // Then: the five shown are the open lanes then the newest closed one, the older closed
    //       lanes are the ones left out, and the fork stays
    #[test]
    fn the_limit_leaves_out_the_closed_lanes_before_the_open_ones() {
        let world = lead_with_lanes(7);
        let tree = world.tree();
        let ordered = order_lanes(&tree.main, |row| ["l5", "l6", "l7"].contains(&row.id()));
        let limited = limit_lanes(&ordered, |_| LaneView::Shown(LANE_PAGE));
        assert_eq!(
            ids(&limited.rows),
            ["lead", "l4", "l3", "l2", "l1", "l7", "fork"]
        );
        let group = limited.groups["lead"];
        assert_eq!((group.total, group.omitted_lanes, group.open), (7, 2, true));
        assert_eq!(group.omitted.count, 2);
        // The controls follow the last lane shown, before the fork.
        assert_eq!(limited.controls[&5], ["lead"]);
    }

    // Given: a lead whose fork is newer than its lanes
    // When: the lanes are ordered and limited
    // Then: the lanes come first and the fork after them, so the controls, which follow the
    //       last lane shown, come before the fork; with the list collapsed they follow the lead
    #[test]
    fn the_lane_controls_come_before_a_fork_newer_than_the_lanes() {
        let mut world = lead_with_lanes(3);
        world.cache.threads.get_mut("fork").unwrap().updated_at = UnixMillis(9_999);
        let tree = world.tree();
        let ordered = order_lanes(&tree.main, |_| false);
        assert_eq!(ids(&ordered), ["lead", "l3", "l2", "l1", "fork"]);
        let page = limit_lanes(&ordered, |_| LaneView::Shown(2));
        assert_eq!(ids(&page.rows), ["lead", "l3", "l2", "fork"]);
        assert_eq!(page.controls[&2], ["lead"]);
        let collapsed = limit_lanes(&ordered, |_| LaneView::Collapsed);
        assert_eq!(ids(&collapsed.rows), ["lead", "fork"]);
        assert_eq!(collapsed.controls[&0], ["lead"]);
    }

    // Given: a lead with seven lanes in each view
    // When: its lanes are limited
    // Then: collapsed leaves out all of them and keeps the fork, a page shows five and a limit
    //       of ten shows every one; a lead with no more than five lanes omits none in a page
    #[test]
    fn a_collapsed_list_hides_every_lane_and_a_short_list_needs_no_see_more() {
        let world = lead_with_lanes(7);
        let tree = world.tree();
        let ordered = order_lanes(&tree.main, |_| false);
        let collapsed = limit_lanes(&ordered, |_| LaneView::Collapsed);
        assert_eq!(ids(&collapsed.rows), ["lead", "fork"]);
        let group = collapsed.groups["lead"];
        assert_eq!(
            (group.total, group.omitted_lanes, group.open),
            (7, 7, false)
        );
        let all = limit_lanes(&ordered, |_| LaneView::Shown(2 * LANE_PAGE));
        assert_eq!(all.rows.len(), ordered.len());
        assert_eq!(all.groups["lead"].omitted_lanes, 0);

        let world = lead_with_lanes(5);
        let tree = world.tree();
        let page = limit_lanes(&tree.main, |_| LaneView::Shown(LANE_PAGE));
        assert_eq!(page.rows.len(), tree.main.len());
        assert_eq!(page.groups["lead"].omitted_lanes, 0);
        assert!(page.controls.is_empty(), "a list of one page has no button");
    }

    // Given: root → lane "mid" → lanes "a" and "b" of mid, b asking for an answer, and mid's
    //        own lane list collapsed
    // When: the lanes are limited
    // Then: mid and root both count the two omitted lanes and what b asks, once each; mid's
    //       own group says the same, and an open view omits nothing below either
    #[test]
    fn omitted_lanes_are_counted_for_every_ancestor_once() {
        let mut world = World::new(&[("root", 10), ("mid", 9), ("a", 8), ("b", 7)]);
        for (lane, lead) in [("mid", "root"), ("a", "mid"), ("b", "mid")] {
            world.cache.threads.get_mut(lane).unwrap().lead_thread =
                Some(ThreadId::new(lead).unwrap());
        }
        for id in ["root", "mid", "a", "b"] {
            world.detail(detail(id));
        }
        let tree = world.tree();
        let mut rows = tree.main.clone();
        for (row, _) in &mut rows {
            row.own.question = row.id() == "b";
        }
        let collapsed_mid = |lead: &str| {
            if lead == "mid" {
                LaneView::Collapsed
            } else {
                LaneView::Shown(usize::MAX)
            }
        };
        let limited = limit_lanes(&rows, collapsed_mid);
        assert_eq!(ids(&limited.rows), ["root", "mid"]);
        for owner in ["root", "mid"] {
            let below = limited.omitted_below[owner];
            assert_eq!(below.count, 2, "{owner}");
            assert!(below.attention.question, "{owner}");
        }
        assert_eq!(limited.groups["mid"].omitted, limited.omitted_below["mid"]);
        assert_eq!(limited.groups["root"].omitted, Hidden::default());

        let open = limit_lanes(&rows, |_| LaneView::Shown(usize::MAX));
        assert!(open.omitted_below.is_empty());
    }

    /// What the sidebar's learning model holds after the core answered with `jobs` (source run
    /// and stage, newest first) for the row of `thread` whose root is `root`.
    fn learned(
        world: &mut World,
        thread: &str,
        root: &str,
        jobs: &[(
            &str,
            workbench_protocol::namespaces::execution::LearningStage,
        )],
    ) {
        use crate::core_client::features::FeatureReply;
        use workbench_protocol::{
            namespaces::{
                ExecutionReply,
                execution::{LearningStageView, ThreadExecution},
            },
            queries::QueryReply,
        };
        let (thread_id, root_id) = (ThreadId::new(thread).unwrap(), RunId::new(root).unwrap());
        world.learning.want(&thread_id, &root_id);
        let mut outbox = Vec::new();
        world.learning.send(&mut world.next_tag, &mut outbox);
        let tag = world.next_tag;
        assert_eq!(outbox.len(), 1, "one read for {thread}");
        let execution = ThreadExecution {
            thread: thread_id,
            root_run: Some(root_id),
            goal: None,
            ledger: None,
            learning: jobs
                .iter()
                .map(|(source, stage)| LearningStageView {
                    source_run: RunId::new(*source).unwrap(),
                    stage: *stage,
                })
                .collect(),
        };
        world.learning.reply(
            tag,
            FeatureReply::Query(Ok(QueryReply::Execution(ExecutionReply::ThreadExecution(
                Box::new(execution),
            )))),
        );
    }

    fn rooted(world: &mut World, id: &str, phase: RunPhase) -> String {
        let root = format!("r-{id}");
        world.cache.runs.insert(root.clone(), run(&root, id, phase));
        world.detail(ThreadDetail {
            root_run: Some(RunId::new(&root).unwrap()),
            ..detail(id)
        });
        root
    }

    // Given: Done rows whose root's learning failed, finished and failed long ago (an older
    //        job of the same root finished after it), and failed for another root of the
    //        thread, beside rows that wait for the user, failed, run or were stopped, each of
    //        whose learning also failed
    // When: the tree is built
    // Then: only the Done row whose newest job of its own root failed shows the learning
    //       failure; every other status is what it was without the learning
    #[test]
    fn only_a_done_row_whose_own_roots_newest_job_failed_shows_the_learning_failure() {
        use workbench_protocol::namespaces::execution::LearningStage::{Done, Failed};
        let ids = [
            "failed", "finished", "old", "newer", "other", "idle", "crashed", "running", "stopped",
        ];
        let mut world = World::new(&ids.map(|id| (id, 1)));
        let phases = [
            ("failed", RunPhase::Done),
            ("finished", RunPhase::Done),
            ("old", RunPhase::Done),
            ("newer", RunPhase::Done),
            ("other", RunPhase::Done),
            ("idle", RunPhase::WaitingForUser),
            ("crashed", RunPhase::Failed),
            ("running", RunPhase::Running),
            ("stopped", RunPhase::Cancelled),
        ];
        let mut roots = std::collections::BTreeMap::new();
        for (id, phase) in phases {
            roots.insert(id, rooted(&mut world, id, phase));
        }
        learned(&mut world, "failed", "r-failed", &[("r-failed", Failed)]);
        learned(
            &mut world,
            "finished",
            "r-finished",
            &[("r-finished", Done)],
        );
        learned(
            &mut world,
            "old",
            "r-old",
            &[("r-old", Done), ("r-old", Failed)],
        );
        learned(
            &mut world,
            "newer",
            "r-newer",
            &[("r-newer", Failed), ("r-newer", Done)],
        );
        learned(&mut world, "other", "r-other", &[("r-before", Failed)]);
        for id in ["idle", "crashed", "running", "stopped"] {
            // A model that holds a failure for a row that is not Done must not change it.
            learned(&mut world, id, &roots[id], &[(&roots[id], Failed)]);
        }
        let tree = world.tree();
        let without = project_tree(&world.cache, "p", &BTreeSet::new(), &Learning::default());
        let status = |id: &str| find(&tree.main, id).status;
        assert_eq!(status("failed"), RowStatus::DoneLearningFailed);
        assert_eq!(status("newer"), RowStatus::DoneLearningFailed);
        assert_eq!(status("finished"), RowStatus::Done);
        assert_eq!(status("old"), RowStatus::Done);
        assert_eq!(status("other"), RowStatus::Done);
        for id in ["idle", "crashed", "running", "stopped"] {
            assert_eq!(status(id), find(&without.main, id).status, "{id}");
        }
        assert_eq!(status("crashed"), RowStatus::Failed);
        assert_eq!(status("running"), RowStatus::Running);
        assert_eq!(status("stopped"), RowStatus::Stopped);
    }

    // Given: rows whose root finished a turn or is done, and rows in every other state, each
    //        with its root's learning in progress
    // When: the tree is built
    // Then: only the Idle and Done rows carry the stage, and only they ask for their learning
    #[test]
    fn only_idle_and_done_rows_carry_a_learning_in_progress() {
        use workbench_protocol::namespaces::execution::LearningStage::{
            Extracting, Reviewing, Waiting,
        };
        let ids = ["idle", "done", "asking", "running", "crashed", "stopped"];
        let mut world = World::new(&ids.map(|id| (id, 1)));
        let waits = RunPhase::WaitingForUser;
        for (id, phase, kind, stage) in [
            ("idle", waits, Some(RunWaitingKind::TurnCompleted), Waiting),
            ("done", RunPhase::Done, None, Extracting),
            (
                "asking",
                waits,
                Some(RunWaitingKind::BlockingQuestions),
                Reviewing,
            ),
            ("running", RunPhase::Running, None, Extracting),
            ("crashed", RunPhase::Failed, None, Extracting),
            ("stopped", RunPhase::Cancelled, None, Extracting),
        ] {
            let root = rooted(&mut world, id, phase);
            world.cache.runs.get_mut(&root).unwrap().waiting_kind = kind;
            learned(&mut world, id, &root, &[(&root, stage)]);
        }
        let tree = world.tree();
        let learning = |id: &str| find(&tree.main, id).learning;
        assert_eq!(learning("idle"), Some(Waiting));
        assert_eq!(learning("done"), Some(Extracting));
        for id in ["asking", "running", "crashed", "stopped"] {
            assert_eq!(learning(id), None, "{id}");
        }
        for id in ids {
            assert_eq!(
                find(&tree.main, id).learning_source().is_some(),
                matches!(id, "idle" | "done"),
                "{id}"
            );
        }
    }

    // Given: a Done row whose root's learning failed
    // When: the thread gets a new root run (the answer was made for the old one), and later
    //       the model is told the new root's learning failed too
    // Then: the new root is not marked by the old one's failure, and is by its own
    #[test]
    fn a_new_root_does_not_inherit_the_failure_of_the_old_one() {
        use workbench_protocol::namespaces::execution::LearningStage::Failed;
        let mut world = World::new(&[("t", 1)]);
        rooted(&mut world, "t", RunPhase::Done);
        learned(&mut world, "t", "r-t", &[("r-t", Failed)]);
        assert_eq!(
            find(&world.tree().main, "t").status,
            RowStatus::DoneLearningFailed
        );

        world.cache.runs.remove("r-t");
        world
            .cache
            .runs
            .insert("r-new".into(), run("r-new", "t", RunPhase::Done));
        world.detail(ThreadDetail {
            root_run: Some(RunId::new("r-new").unwrap()),
            ..detail("t")
        });
        assert_eq!(find(&world.tree().main, "t").status, RowStatus::Done);

        learned(&mut world, "t", "r-new", &[("r-new", Failed)]);
        assert_eq!(
            find(&world.tree().main, "t").status,
            RowStatus::DoneLearningFailed
        );
    }

    // The derivation a pass used before the runs were indexed: every thread scans every run.
    // `run_state_of` is that scan, kept for the conversation view, so it is the reference.
    fn scanned_root_run<'a>(cache: &'a Cache, thread: &str) -> Option<&'a RunSummary> {
        if let Some(tree) = cache
            .threads
            .get(thread)
            .and_then(|thread| thread.tree.as_deref())
        {
            return cache.runs.get(tree.root_run.as_ref()?.as_str());
        }
        let mut roots = cache
            .runs
            .values()
            .filter(|run| run.thread.as_str() == thread && run.parent_run.is_none());
        let root = roots.next()?;
        roots.next().is_none().then_some(root)
    }

    fn scanned_state(cache: &Cache, thread: &str) -> RunState {
        run_state_of(cache, thread, scanned_root_run(cache, thread))
    }

    fn assert_index_matches_scan(world: &World, case: &str) {
        let cache = &world.cache;
        let index = RunIndex::new(cache);
        let scanned_working: HashSet<&str> = cache
            .runs
            .values()
            .filter(|run| run_is_working(cache, run))
            .map(|run| run.thread.as_str())
            .collect();
        assert_eq!(index.working_threads(), &scanned_working, "{case}: working");
        for id in cache.threads.keys() {
            let root = scanned_root_run(cache, id);
            assert_eq!(
                index.root_run(id).map(|run| &run.id),
                root.map(|run| &run.id),
                "{case}: root of {id}"
            );
            assert_eq!(
                index.run_state(id),
                scanned_state(cache, id),
                "{case}: state of {id}"
            );
        }
        let tree = world.tree();
        for (row, _) in tree.main.iter().chain(&tree.archived) {
            let state = scanned_state(cache, row.id());
            assert_eq!(
                row.running,
                state == RunState::Running,
                "{case}: {}",
                row.id()
            );
            assert_eq!(
                row.status == RowStatus::Failed,
                state == RunState::Failed,
                "{case}: {}",
                row.id()
            );
            assert_eq!(
                row.root,
                scanned_root_run(cache, row.id()).map(|run| &run.id),
                "{case}: {}",
                row.id()
            );
        }
    }

    impl World {
        fn add_run(
            &mut self,
            thread: &str,
            id: &str,
            phase: RunPhase,
            parent: Option<&str>,
            kind: Option<RunWaitingKind>,
        ) -> &mut Self {
            let mut run = run(id, thread, phase);
            run.parent_run = parent.map(|parent| RunId::new(parent).unwrap());
            run.waiting_kind = kind;
            self.cache.runs.insert(id.into(), run);
            self
        }

        fn add_shell(&mut self, run: &str, state: ShellJobState) -> &mut Self {
            let job = shell_job(&self.cache.runs[run]);
            self.cache.shell_jobs.insert(ShellJobView {
                job_uid: format!("job-{run}"),
                state,
                ..job
            });
            self
        }

        fn root_is(&mut self, thread: &str, root: Option<&str>) -> &mut Self {
            self.detail(ThreadDetail {
                root_run: root.map(|root| RunId::new(root).unwrap()),
                ..detail(thread)
            })
        }
    }

    // Given: threads whose runs are working, waiting for a shell, a human or an approval, with
    //        a subagent, failed, cancelled, archived, with no sidebar record or with a
    //        superseded root
    // When: the run state is derived from the index and by scanning every run
    // Then: both give the same state, and the state is what the thread's runs make of it
    #[test]
    fn the_indexed_run_state_matches_the_scan_for_every_kind_of_thread() {
        use RunPhase::*;
        use ShellJobState::{Completed, Running as ShellRunning};
        let turn = Some(RunWaitingKind::TurnCompleted);
        let ids = [
            "running",
            "shell-wait",
            "human-wait",
            "approval",
            "subagent",
            "sub-cancelled",
            "sub-failed",
            "sub-shell",
            "archived",
            "lone",
            "two-roots",
            "idle-roots",
            "empty",
            "superseded",
            "ended-shell",
        ];
        let mut world = World::new(&ids.map(|id| (id, 1)));
        world.add_run("running", "r-running", Running, None, None);
        world.add_run("shell-wait", "r-shell-wait", WaitingForUser, None, None);
        world.add_shell("r-shell-wait", ShellRunning);
        world.add_run("human-wait", "r-human-wait", WaitingForUser, None, turn);
        world.add_shell("r-human-wait", ShellRunning);
        world.add_run("approval", "r-approval", WaitingForApproval, None, None);
        world.add_run("subagent", "r-subagent", Done, None, None);
        world.add_run("subagent", "w-subagent", Running, Some("r-subagent"), None);
        world.add_run("sub-cancelled", "r-sub-cancelled", Cancelled, None, None);
        world.add_run(
            "sub-cancelled",
            "w-sub-cancelled",
            Running,
            Some("r-sub-cancelled"),
            None,
        );
        world.add_run("sub-failed", "r-sub-failed", Failed, None, None);
        world.add_run(
            "sub-failed",
            "w-sub-failed",
            Running,
            Some("r-sub-failed"),
            None,
        );
        world.add_run("sub-shell", "r-sub-shell", WaitingForUser, None, turn);
        world.add_run(
            "sub-shell",
            "w-sub-shell",
            WaitingForUser,
            Some("r-sub-shell"),
            None,
        );
        world.add_shell("w-sub-shell", ShellRunning);
        world.add_run("archived", "r-archived", Done, None, None);
        world.add_run("lone", "r-lone", Running, None, None);
        world.add_run("two-roots", "r-two-roots-a", Done, None, None);
        world.add_run("two-roots", "r-two-roots-b", Running, None, None);
        world.add_run("idle-roots", "r-idle-roots-a", Done, None, None);
        world.add_run("idle-roots", "r-idle-roots-b", Done, None, None);
        world.add_run("superseded", "r-old", Running, None, None);
        world.add_run("superseded", "r-new", Done, None, None);
        world.add_run("ended-shell", "r-ended-shell", WaitingForUser, None, None);
        world.add_shell("r-ended-shell", Completed);
        // Only these have a sidebar record; the others find their root among their runs.
        for id in [
            "running",
            "shell-wait",
            "human-wait",
            "approval",
            "subagent",
            "sub-cancelled",
            "sub-failed",
            "sub-shell",
            "archived",
            "ended-shell",
        ] {
            world.root_is(id, Some(&format!("r-{id}")));
        }
        world.root_is("superseded", Some("r-new"));
        world.root_is("empty", None);
        world.cache.threads.get_mut("archived").unwrap().archived = true;

        assert_index_matches_scan(&world, "table");
        let index = RunIndex::new(&world.cache);
        let expected = [
            ("running", RunState::Running),
            ("shell-wait", RunState::Running),
            ("human-wait", RunState::Settled),
            ("approval", RunState::Running),
            ("subagent", RunState::Running),
            ("sub-cancelled", RunState::Stopped),
            ("sub-failed", RunState::Failed),
            ("sub-shell", RunState::Running),
            ("archived", RunState::Settled),
            ("lone", RunState::Running),
            ("two-roots", RunState::Running),
            ("idle-roots", RunState::Settled),
            ("empty", RunState::Settled),
            ("superseded", RunState::Running),
            ("ended-shell", RunState::Settled),
        ];
        for (id, state) in expected {
            assert_eq!(index.run_state(id), state, "{id}");
        }
    }

    // Given: many random worlds of threads with random runs, shell jobs and sidebar records
    //        (none, no root, a root of the thread, of another thread, or one that is not cached)
    // When: the run state is derived from the index and by scanning every run
    // Then: every thread has the same root and state, and so does every sidebar row
    #[test]
    fn the_indexed_run_state_matches_the_scan_in_random_worlds() {
        struct Lcg(u64);
        impl Lcg {
            fn below(&mut self, bound: usize) -> usize {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 33) as usize % bound
            }
        }
        use RunPhase::*;
        let phases = [
            Pending,
            Running,
            WaitingForUser,
            WaitingForApproval,
            Done,
            Failed,
            Cancelled,
        ];
        let kinds = [
            None,
            Some(RunWaitingKind::TurnCompleted),
            Some(RunWaitingKind::BlockingQuestions),
            Some(RunWaitingKind::ProviderCapacity),
            Some(RunWaitingKind::ResidentSession),
        ];
        for seed in 0..300 {
            let mut rng = Lcg(seed);
            let ids: Vec<String> = (0..1 + rng.below(10)).map(|n| format!("t{n}")).collect();
            let mut world = World::new(&ids.iter().map(|id| (id.as_str(), 1)).collect::<Vec<_>>());
            let mut runs: Vec<(String, String)> = Vec::new();
            for id in &ids {
                for n in 0..rng.below(5) {
                    let run_id = format!("{id}-r{n}");
                    let parent = (n > 0 && rng.below(2) == 0).then(|| format!("{id}-r0"));
                    world.add_run(
                        id,
                        &run_id,
                        phases[rng.below(phases.len())],
                        parent.as_deref(),
                        kinds[rng.below(kinds.len())],
                    );
                    if rng.below(3) == 0 {
                        let state =
                            [ShellJobState::Running, ShellJobState::Completed][rng.below(2)];
                        world.add_shell(&run_id, state);
                        if rng.below(4) == 0 {
                            // A job another thread claims for the run does not count as its work.
                            let key = (RunId::new(&run_id).unwrap(), format!("job-{run_id}"));
                            let other = ThreadId::new(&ids[rng.below(ids.len())]).unwrap();
                            world.cache.shell_jobs.jobs.get_mut(&key).unwrap().thread = other;
                        }
                    }
                    runs.push((run_id, id.clone()));
                }
            }
            for id in &ids {
                let mut own: Vec<&str> = runs
                    .iter()
                    .filter(|(_, thread)| thread == id)
                    .map(|(run, _)| run.as_str())
                    .collect();
                own.push("not-cached");
                let any: Vec<&str> = runs.iter().map(|(run, _)| run.as_str()).collect();
                match rng.below(6) {
                    0..=2 => {}
                    3 => {
                        world.root_is(id, None);
                    }
                    4 => {
                        world.root_is(id, Some(own[rng.below(own.len())]));
                    }
                    _ if !any.is_empty() => {
                        world.root_is(id, Some(any[rng.below(any.len())]));
                    }
                    _ => {}
                }
                world.cache.threads.get_mut(id.as_str()).unwrap().archived = rng.below(3) == 0;
            }
            assert_index_matches_scan(&world, &format!("seed {seed}"));
        }
    }
}
