//! Which runs the Agents tab shows, decided once a frame from the projection and the lanes
//! directory, and handed to the list, the Finished band and the stacked panes alike.
//!
//! A lead thread shows its own subagents (this thread) and the subagents, at any depth, of the
//! current root run of each lane it manages that was not closed (lanes), as the filter at the
//! top of the tab chooses. The root itself is not shown, nor is anything under a root the lane
//! left behind. A lane thread opened directly shows its own subagents whatever the filter says
//! and whether or not its close stands: the close hides a lane's subagents from its lead's
//! view only.
use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::ids::{ProjectId, RunId, ThreadId};
use workbench_protocol::namespaces::lanes::LaneSummary;
use workbench_protocol::views::{RunPhase, RunRole, RunSummary, RunWaitingKind};

use crate::core_client::cache::Cache;
use crate::core_client::features::lanes::{LaneIntent, LaneState, LanesFeature};
use crate::panes::tab_attention::run_phase;
use crate::theme::tokens::ThreadRunPhase;

/// Which of a lead thread's runs the tab shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    /// This thread's subagents and those under the lanes' current roots.
    #[default]
    All,
    /// This thread's own subagents.
    ThisThread,
    /// The subagents under the current root of each open lane the thread manages.
    Lanes,
}

impl Scope {
    pub const CHOICES: [Self; 3] = [Self::All, Self::ThisThread, Self::Lanes];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::ThisThread => "This thread",
            Self::Lanes => "Lanes",
        }
    }
}

/// A run the tab shows, with the thread that owns it: its history, its shell jobs and its
/// name are read for that thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub run: RunId,
    pub thread: ThreadId,
    /// The lane thread that owns the run, when it is one seen from the lead that manages it.
    pub lane: Option<LaneRef>,
}

impl Entry {
    /// A run of a lane thread, seen from the lead that manages it.
    pub const fn external(&self) -> bool {
        self.lane.is_some()
    }
}

/// Where a lane thread is and what it is called: what the mark of a pane needs to open it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRef {
    pub project: ProjectId,
    /// The lane thread's title; its id while that is empty.
    pub title: String,
}

/// A subagent under the current root of an open lane, as a row of the list.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneRow {
    /// The lane thread that owns the run.
    pub thread: ThreadId,
    pub project: ProjectId,
    /// The lane thread's title; its id while that is empty.
    pub lane: String,
    pub run: RunId,
    pub role: RunRole,
    pub phase: RunPhase,
    pub waiting_kind: Option<RunWaitingKind>,
    /// The phase as the GUI tells it apart: a run that asks a question is told from one that
    /// waits.
    pub shown: ThreadRunPhase,
}

/// What was pressed on the lanes' part of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentsAction {
    /// Open the lane thread, to read its own subagents.
    OpenLane {
        project: ProjectId,
        thread: ThreadId,
    },
    /// Read the lanes the core refused again.
    RetryLanes,
}

/// What the list draws of the scope.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ListView {
    /// The filter is offered: the thread is a lead, not a lane.
    pub filter: bool,
    /// The thread's own subagents (and learning jobs) are listed.
    pub local: bool,
    /// The subagents under the lanes' roots are listed.
    pub lanes: bool,
    pub rows: Vec<LaneRow>,
    /// Lanes of the thread not read yet.
    pub reading: usize,
    /// Lanes the core refused to read: shown with a button that reads them again.
    pub failed: Vec<ThreadId>,
}

impl ListView {
    pub fn local_only() -> Self {
        Self {
            local: true,
            ..Self::default()
        }
    }
}

/// What the lanes directory says of a lane, and what has been asked of it.
pub trait LaneSource {
    fn state(&self, thread: &ThreadId, lead: &ThreadId) -> LaneState<'_>;
    fn asked(&self, thread: &ThreadId) -> bool;
}

impl LaneSource for LanesFeature {
    fn state(&self, thread: &ThreadId, lead: &ThreadId) -> LaneState<'_> {
        self.lane_state(thread, lead)
    }

    fn asked(&self, thread: &ThreadId) -> bool {
        self.is_asked(thread)
    }
}

/// A run's role in a word, as the list's cards and the panes' headings say it.
pub const fn role_name(role: RunRole) -> &'static str {
    match role {
        RunRole::Orchestrator => "orchestrator",
        RunRole::Worker => "worker",
        RunRole::Planner => "planner",
        RunRole::Reviewer => "reviewer",
        RunRole::Advisor => "advisor",
        RunRole::Explorer => "explorer",
        RunRole::WebResearcher => "web_researcher",
        RunRole::MultimodalLooker => "multimodal_looker",
        RunRole::Evaluator => "evaluator",
        RunRole::Other => "other",
    }
}

/// Whether `phase` is one of a run that works or waits: it is stacked as a pane. The
/// others ended, and are offered in the band.
pub const fn is_running(phase: RunPhase) -> bool {
    matches!(
        phase,
        RunPhase::Pending
            | RunPhase::Running
            | RunPhase::WaitingForUser
            | RunPhase::WaitingForApproval
    )
}

/// The frame's decision.
#[derive(Debug, Default)]
pub struct Resolved {
    pub running: Vec<Entry>,
    pub finished: Vec<Entry>,
    pub list: ListView,
    /// The lanes to look up again, as intents for the lanes feature.
    pub intents: Vec<LaneIntent>,
}

/// Decides what `selected` shows under `scope`.
///
/// `seen` holds the parentless runs of the lanes met so far: a lane whose projection shows one
/// the directory's entry does not name as its root may have restarted without an event, so
/// its lead's lanes are read again (once, not on every frame that old roots remain).
pub fn resolve(
    selected: Option<&ThreadId>,
    scope: Scope,
    cache: &Cache,
    lanes: Option<&dyn LaneSource>,
    seen: &mut BTreeSet<RunId>,
) -> Resolved {
    let mut out = Resolved::default();
    let Some(selected) = selected else {
        return out;
    };
    let on_lane = cache
        .threads
        .get(selected.as_str())
        .is_some_and(|thread| thread.lane);
    let (local, remote) = if on_lane {
        (true, false)
    } else {
        match scope {
            Scope::All => (true, true),
            Scope::ThisThread => (true, false),
            Scope::Lanes => (false, true),
        }
    };
    let remote = remote && lanes.is_some();
    out.list.local = local;
    out.list.lanes = remote;
    out.list.filter = !on_lane;

    let mut managed: BTreeMap<&ThreadId, (&str, &ProjectId, &LaneSummary)> = BTreeMap::new();
    if let (true, Some(lanes)) = (remote, lanes) {
        for thread in cache.threads.values() {
            if !thread.lane || thread.lead_thread.as_ref() != Some(selected) {
                continue;
            }
            match lanes.state(&thread.id, selected) {
                LaneState::Managed(summary) => {
                    managed.insert(&thread.id, (&thread.title, &thread.project, summary));
                }
                LaneState::Unknown => {
                    out.list.reading += 1;
                    if !lanes.asked(&thread.id) {
                        out.intents.push(LaneIntent::Lookup {
                            thread: thread.id.clone(),
                            lead: selected.clone(),
                        });
                    }
                }
                LaneState::Unreadable => out.list.failed.push(thread.id.clone()),
                LaneState::NotManaged => {}
            }
        }
    }

    // Only the runs of the open lanes the lead manages are indexed, so the cost of following
    // the roots grows with those lanes, not with every run the projection holds.
    let mut children: BTreeMap<(&ThreadId, &RunId), Vec<&RunSummary>> = BTreeMap::new();
    let mut parentless: BTreeMap<&ThreadId, Vec<&RunSummary>> = BTreeMap::new();
    for run in cache.runs.values() {
        match &run.parent_run {
            Some(_) if local && &run.thread == selected => {
                let entry = Entry {
                    run: run.id.clone(),
                    thread: selected.clone(),
                    lane: None,
                };
                if is_running(run.phase) {
                    out.running.push(entry);
                } else {
                    out.finished.push(entry);
                }
            }
            Some(parent)
                if remote
                    && managed
                        .get(&run.thread)
                        .is_some_and(|(_, _, lane)| lane.current_close.is_none()) =>
            {
                children.entry((&run.thread, parent)).or_default().push(run);
            }
            None if remote && managed.contains_key(&run.thread) => {
                parentless.entry(&run.thread).or_default().push(run);
            }
            _ => {}
        }
    }

    if remote {
        let mut now_seen = BTreeSet::new();
        let mut reread = Vec::new();
        for (thread, (_, _, summary)) in &managed {
            for run in parentless.get(thread).into_iter().flatten() {
                now_seen.insert(run.id.clone());
                if !seen.contains(&run.id) && summary.root_run.as_ref() != Some(&run.id) {
                    reread.push((*thread).clone());
                }
            }
        }
        *seen = now_seen;
        reread.dedup();
        out.intents
            .extend(reread.into_iter().map(|thread| LaneIntent::Reread {
                thread,
                lead: selected.clone(),
            }));
    }

    for (thread, (title, project, summary)) in &managed {
        let (None, Some(root)) = (&summary.current_close, &summary.root_run) else {
            continue;
        };
        // A root the projection does not confirm as this lane's parentless run is not guessed
        // at: nothing is shown under it until the directory and the projection agree.
        if !cache
            .runs
            .get(root.as_str())
            .is_some_and(|run| &run.thread == *thread && run.parent_run.is_none())
        {
            continue;
        }
        let lane = if title.is_empty() {
            thread.as_str().to_owned()
        } else {
            (*title).to_owned()
        };
        for run in descendants(&children, thread, root) {
            out.list.rows.push(LaneRow {
                thread: (*thread).clone(),
                project: (*project).clone(),
                lane: lane.clone(),
                run: run.id.clone(),
                role: run.role,
                phase: run.phase,
                waiting_kind: run.waiting_kind,
                shown: run_phase(run),
            });
            let entry = Entry {
                run: run.id.clone(),
                thread: (*thread).clone(),
                lane: Some(LaneRef {
                    project: (*project).clone(),
                    title: lane.clone(),
                }),
            };
            if is_running(run.phase) {
                out.running.push(entry);
            } else {
                out.finished.push(entry);
            }
        }
    }

    out.running.sort_by(|a, b| a.run.cmp(&b.run));
    // The list and the finished runs are newest first, across the lanes; the running panes keep
    // their run id order, so a new run does not move the pane being read.
    out.list.rows.sort_by(|a, b| a.run.cmp_newest_first(&b.run));
    out.finished.sort_by(|a, b| a.run.cmp_newest_first(&b.run));
    out
}

/// Every run under `root` in `thread`, at any depth and each once, in no set order. `root`
/// itself is not among them. Only the edges inside the thread are followed, and a run met again
/// (a cycle the projection should not hold) is not followed twice.
fn descendants<'a>(
    children: &BTreeMap<(&'a ThreadId, &'a RunId), Vec<&'a RunSummary>>,
    thread: &'a ThreadId,
    root: &'a RunId,
) -> Vec<&'a RunSummary> {
    let mut seen = BTreeSet::from([root]);
    let mut found = Vec::new();
    let mut pending = vec![root];
    while let Some(parent) = pending.pop() {
        for run in children.get(&(thread, parent)).into_iter().flatten() {
            if seen.insert(&run.id) {
                found.push(*run);
                pending.push(&run.id);
            }
        }
    }
    found
}
