//! Decisions: what waits for the person. The selected thread's own questions, its lanes'
//! questions, their tool approvals and the lanes that need a person come first; every other
//! conversation and what was answered are folded below. The desktop and the Web draw the same
//! pane.

mod classify;
mod entries;
mod item;
mod view;

use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::{
    ids::{ApprovalId, ProjectId, QuestionGroupId, ThreadId},
    lane_attention::{LaneAttentionItemId, LaneId},
};

use classify::{is_open, pending_approvals};
/// The lanes board reads a lane's attention as Decisions does.
pub(in crate::core_client) use entries::{LaneEntries, lane_entries};

use crate::core_client::cache::Cache;
use crate::core_client::conversation::ConversationPane;
use crate::core_client::features::lanes::{CloseChoice, DetailHolder, LaneIntent};
use crate::core_client::features::{DockPass, FeatureId, Navigation, Selection};
use crate::core_client::questions;
use crate::core_client::shell::Effect;

/// The most lanes whose report is held open at once; one more closes the oldest.
const MAX_REPORT_LANES: usize = 4;

/// What to bring into view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The first thing a lane has for the person, or why there is none to show.
    Lane(LaneId),
    Group(QuestionGroupId),
}

/// A target not yet brought into view. A lane stays the target while only a line can be shown
/// for it, so that the line follows what is read.
struct Jump {
    target: Target,
    /// The line was scrolled to.
    shown: bool,
}

/// What this window keeps of its Decisions pane: never saved.
#[derive(Default)]
pub struct DecisionsState {
    by_lane: bool,
    open_groups: BTreeSet<QuestionGroupId>,
    open_approvals: BTreeSet<ApprovalId>,
    /// The expanded items, the longest open first.
    open_items: Vec<LaneAttentionItemId>,
    /// The lane of each expanded item whose report is shown.
    report_lanes: BTreeMap<LaneAttentionItemId, LaneId>,
    other_open: bool,
    answered_open: bool,
    /// The thread the lanes and the jump above are of.
    thread: Option<ThreadId>,
    jump: Option<Jump>,
}

impl DecisionsState {
    /// Bring `target` into view the next time the pane is drawn.
    pub fn jump(&mut self, target: Target) {
        self.jump = Some(Jump {
            target,
            shown: false,
        });
    }

    /// The lanes whose report is held open, the longest open first.
    fn held_lanes(&self) -> Vec<LaneId> {
        let mut lanes: Vec<LaneId> = Vec::new();
        for item in &self.open_items {
            if let Some(lane) = self.report_lanes.get(item)
                && !lanes.contains(lane)
            {
                lanes.push(lane.clone());
            }
        }
        lanes
    }

    fn open_item(&mut self, item: LaneAttentionItemId, report_of: Option<LaneId>) {
        if self.open_items.contains(&item) {
            return;
        }
        self.open_items.push(item.clone());
        let Some(lane) = report_of else {
            return;
        };
        self.report_lanes.insert(item, lane);
        let held = self.held_lanes();
        if held.len() > MAX_REPORT_LANES {
            let oldest = held[0].clone();
            let closed: Vec<_> = self
                .report_lanes
                .iter()
                .filter(|(_, lane)| **lane == oldest)
                .map(|(item, _)| item.clone())
                .collect();
            for item in closed {
                self.close_item(&item);
            }
        }
    }

    fn close_item(&mut self, item: &LaneAttentionItemId) {
        self.open_items.retain(|open| open != item);
        self.report_lanes.remove(item);
    }

    /// What was open for another thread is closed.
    pub(in crate::core_client) fn follow_thread(&mut self, thread: Option<&ThreadId>) {
        if self.thread.as_ref() == thread {
            return;
        }
        self.thread = thread.cloned();
        self.open_items.clear();
        self.report_lanes.clear();
        // A group a person asked for is looked for under any thread; a lane belongs to one.
        if matches!(
            self.jump,
            Some(Jump {
                target: Target::Lane(_),
                ..
            })
        ) {
            self.jump = None;
        }
    }
}

/// How many questions and approvals wait, for the buttons that open Decisions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub questions: usize,
    pub approvals: usize,
}

impl Counts {
    pub fn total(self) -> usize {
        self.questions + self.approvals
    }
}

/// The question groups the person may answer, and the tool approvals that wait for a decision.
pub fn counts(cache: &Cache) -> Counts {
    Counts {
        questions: questions::groups(cache)
            .iter()
            .filter(|g| is_open(g))
            .count(),
        approvals: pending_approvals(cache).count(),
    }
}

/// The questions and approvals that wait on each project, for the badges of the projects list.
pub fn by_project(cache: &Cache) -> BTreeMap<ProjectId, Counts> {
    let mut by_project: BTreeMap<ProjectId, Counts> = Default::default();
    let project_of = |thread: &ThreadId| {
        cache
            .threads
            .get(thread.as_str())
            .map(|summary| summary.project.clone())
    };
    for group in questions::groups(cache).iter().filter(|g| is_open(g)) {
        if let Some(project) = project_of(group.thread()) {
            by_project.entry(project).or_default().questions += 1;
        }
    }
    for approval in pending_approvals(cache) {
        if let Some(project) = project_of(&approval.thread) {
            by_project.entry(project).or_default().approvals += 1;
        }
    }
    by_project
}

/// What a press asks of the lanes, applied once the pane is drawn.
enum Act {
    Close { lane: LaneId, title: String },
    MoreAttention,
}

/// Draws the pane. A press that opens a conversation is returned as the selection to make.
pub(in crate::core_client) fn show(
    ui: &mut egui::Ui,
    pane: &mut ConversationPane,
    cache: &Cache,
    pass: &mut DockPass<'_>,
    selection: &Selection,
    connected: bool,
    effects: &mut Vec<Effect>,
) -> Option<Navigation> {
    pane.decisions.follow_thread(selection.thread.as_ref());
    if let Some(group) = pane.questions.take_selected()
        && let Ok(group) = QuestionGroupId::new(group)
    {
        pane.decisions.jump(Target::Group(group));
    }
    // A cut being replaced lacks groups that are still there.
    if !crate::core_client::reads_held(ui.ctx()) {
        pane.questions.forget_settled(cache);
    }
    if let Some(lanes) = pass.lanes_mut() {
        lanes.show_decisions(ui.ctx());
        lanes.hold_details(DetailHolder::Decisions, &pane.decisions.held_lanes());
    }
    let mut acts = Vec::new();
    let navigation = view::show(
        ui,
        view::Input {
            pane,
            cache,
            lanes: pass.lanes(),
            selection,
            connected,
            effects,
            acts: &mut acts,
        },
    );
    for act in acts {
        let Some(lanes) = pass.lanes_mut() else {
            break;
        };
        match act {
            Act::Close { lane, title } => {
                lanes.enqueue_sidebar(LaneIntent::Close {
                    lane,
                    title,
                    choice: CloseChoice::Complete,
                });
                // The confirmation is drawn by the Lanes tab.
                effects.push(Effect::Reveal(FeatureId::Lanes));
            }
            Act::MoreAttention => lanes.show_more_attention(),
        }
    }
    navigation
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: four lanes whose report is held open, one of them by two items
    // When: an item of a fifth lane is expanded, then one of a lane already held
    // Then: the longest held lane is closed with all its items, and no lane is closed for a
    //       lane that is held already
    #[test]
    fn a_fifth_report_lane_closes_the_longest_held_one() {
        let item = |id: &str| LaneAttentionItemId::new(id).unwrap();
        let lane = |id: &str| LaneId::new(id).unwrap();
        let mut state = DecisionsState::default();
        for (id, of) in [
            ("a1", "a"),
            ("b1", "b"),
            ("a2", "a"),
            ("c1", "c"),
            ("d1", "d"),
        ] {
            state.open_item(item(id), Some(lane(of)));
        }
        state.open_item(item("plain"), None);
        state.open_item(item("e1"), Some(lane("e")));
        assert_eq!(state.held_lanes(), ["b", "c", "d", "e"].map(lane));
        assert_eq!(
            state.open_items,
            ["b1", "c1", "d1", "plain", "e1"].map(item)
        );
        state.open_item(item("b2"), Some(lane("b")));
        assert_eq!(state.held_lanes(), ["b", "c", "d", "e"].map(lane));
    }
}
