//! Which runs the Agents tab shows, decided once a frame from the projection and the lanes
//! directory, and handed to the list, the Finished band and the stacked panes alike.
//!
//! A lead thread shows its own subagents (this thread) and the current root run of each lane
//! it manages that was not closed (lanes), as the filter at the top of the tab chooses. A lane
//! thread opened directly shows its own subagents whatever the filter says and whether or not
//! its close stands: the close hides a lane's root from its lead's view only.
use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::ids::{ProjectId, RunId, ThreadId};
use workbench_protocol::namespaces::lanes::LaneSummary;
use workbench_protocol::views::{
    RunPhase, RunRole, RunSummary, RunWaitingKind, ThreadPlanProgress,
};

use crate::core_client::cache::Cache;
use crate::core_client::features::lanes::{LaneIntent, LaneState, LanesFeature};
use crate::panes::tab_attention::run_phase;
use crate::theme::tokens::ThreadRunPhase;

/// Which of a lead thread's runs the tab shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    /// This thread's subagents and the lanes' current roots.
    #[default]
    All,
    /// This thread's own subagents.
    ThisThread,
    /// The current root of each open lane the thread manages.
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
    /// The current root of a lane, seen from the lead that manages it.
    pub external: bool,
}

/// The current root run of a lane, as a row of the list.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneRow {
    pub thread: ThreadId,
    pub project: ProjectId,
    /// The lane thread's title; the run's id while that is empty.
    pub title: String,
    pub run: RunId,
    pub role: RunRole,
    pub phase: RunPhase,
    pub waiting_kind: Option<RunWaitingKind>,
    /// The phase as the GUI tells it apart: a run that asks a question is told from one that
    /// waits.
    pub shown: ThreadRunPhase,
    /// The direct subagents of the root that the projection holds.
    pub children: usize,
    pub plan: Option<ThreadPlanProgress>,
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
    /// The lanes' roots are listed.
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
        RunRole::Other => "other",
    }
}

/// Where a run is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// A stacked pane.
    Pane,
    /// The list only: it waits for its next input, or for an answer.
    ListOnly,
    /// The Finished band.
    Finished,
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

/// Where the current root of a lane is shown, from its phase and the reason the core gave for
/// a wait. A wait with no reason (a root that waits for its subagents) keeps its pane; the
/// reasons that mean the root only waits for the person leave it in the list.
pub const fn lane_root_placement(run: &RunSummary) -> Placement {
    match run.phase {
        RunPhase::Pending | RunPhase::Running | RunPhase::WaitingForApproval => Placement::Pane,
        RunPhase::WaitingForUser => match run.waiting_kind {
            None | Some(RunWaitingKind::ProviderCapacity) => Placement::Pane,
            Some(RunWaitingKind::TurnCompleted | RunWaitingKind::BlockingQuestions) => {
                Placement::ListOnly
            }
        },
        RunPhase::Done | RunPhase::Failed | RunPhase::Cancelled => Placement::Finished,
    }
}

/// The frame's decision.
#[derive(Debug, Default)]
pub struct Resolved {
    pub running: Vec<Entry>,
    pub finished: Vec<Entry>,
    pub list: ListView,
    /// The lanes to look up again, as intents for the lanes feature.
    pub intents: Vec<LaneIntent>,
    /// The title of each lane root shown, in the place of a run's own name.
    pub titles: BTreeMap<RunId, String>,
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

    let mut open_roots: BTreeMap<&RunId, &ThreadId> = BTreeMap::new();
    for (thread, (_, _, summary)) in &managed {
        if let (None, Some(root)) = (&summary.current_close, &summary.root_run) {
            open_roots.insert(root, thread);
        }
    }
    let mut children: BTreeMap<&RunId, usize> = BTreeMap::new();
    let mut parentless: BTreeMap<&ThreadId, Vec<&RunSummary>> = BTreeMap::new();
    for run in cache.runs.values() {
        match &run.parent_run {
            Some(_) if local && &run.thread == selected => {
                let entry = Entry {
                    run: run.id.clone(),
                    thread: selected.clone(),
                    external: false,
                };
                if is_running(run.phase) {
                    out.running.push(entry);
                } else {
                    out.finished.push(entry);
                }
            }
            Some(parent) if remote => {
                if open_roots.get(parent) == Some(&&run.thread) {
                    *children.entry(parent).or_default() += 1;
                }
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
        let Some(run) = cache
            .runs
            .get(root.as_str())
            .filter(|run| &run.thread == *thread && run.parent_run.is_none())
        else {
            continue;
        };
        let title = if title.is_empty() {
            run.id.as_str().to_owned()
        } else {
            (*title).to_owned()
        };
        out.titles.insert(run.id.clone(), title.clone());
        out.list.rows.push(LaneRow {
            thread: (*thread).clone(),
            project: (*project).clone(),
            title,
            run: run.id.clone(),
            role: run.role,
            phase: run.phase,
            waiting_kind: run.waiting_kind,
            shown: run_phase(run),
            children: children.get(&run.id).copied().unwrap_or(0),
            plan: cache
                .threads
                .get(thread.as_str())
                .and_then(|thread| thread.plan_progress),
        });
        let entry = Entry {
            run: run.id.clone(),
            thread: (*thread).clone(),
            external: true,
        };
        match lane_root_placement(run) {
            Placement::Pane => out.running.push(entry),
            Placement::Finished => out.finished.push(entry),
            Placement::ListOnly => {}
        }
    }

    out.running.sort_by(|a, b| a.run.cmp(&b.run));
    out.finished.sort_by(|a, b| b.run.cmp(&a.run));
    out
}
