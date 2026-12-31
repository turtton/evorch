//! When the context of a question group (what it refers to and the reports around it) is read
//! again. A group is read while it is drawn in view: the first time in a projection, when it
//! comes back into view or is opened in full, when an event names something it watches and,
//! while it is shown in full, every [`BOARD_TICK`]. At most one read a group is outstanding,
//! and what becomes due meanwhile is read once after its answer.

use std::collections::BTreeSet;

use egui::Ui;
use web_time::Instant;
use workbench_protocol::ids::{QuestionGroupId, ThreadId};
use workbench_protocol::lane_attention::LaneId;
use workbench_protocol::{QuestionRefClaim, RefResolution};

use super::{QuestionGroup, QuestionsState};
use crate::core_client::cache::Cache;
use crate::core_client::connection::Action;
use crate::core_client::features::lanes::BOARD_TICK;
use crate::core_client::shell::Effect;

/// How a group is drawn: a folded row of Decisions, the card of the conversation, or an open
/// row of Decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::core_client) enum Drawn {
    Folded,
    Card,
    OpenRow,
}

/// Where a group's context stands. Absent: never read in this projection.
pub(super) struct ContextSlot {
    /// The number of the change log when the latest read was sent.
    sent_seq: u64,
    /// The request whose answer is awaited.
    in_flight: Option<u64>,
    /// A read is wanted.
    dirty: bool,
    read_at: Instant,
    /// The pass the group was last drawn in view.
    drawn_pass: u64,
    /// The pass it was last drawn in full; 0 before that.
    expanded_pass: u64,
    /// The pass an open row of Decisions last drew it; 0 before that. Kept apart from the
    /// above: a card of the conversation draws every pass, which would hide that the row was
    /// opened.
    open_row_pass: u64,
    /// The pass the latest read was sent.
    sent_pass: u64,
}

/// What a change to which makes the group's context due: the asking thread, the lanes and
/// threads its reports and references name.
fn watch(cache: &Cache, group: &QuestionGroup<'_>) -> (BTreeSet<ThreadId>, BTreeSet<LaneId>) {
    let mut threads = BTreeSet::from([group.thread().clone()]);
    let mut lanes = BTreeSet::new();
    if let Some(context) = cache
        .question_contexts
        .get(group.id.as_str())
        .and_then(|context| context.loaded())
    {
        threads.extend(context.reports.iter().map(|r| r.lane_thread.clone()));
        for reference in &context.refs {
            if let QuestionRefClaim::LaneReport { lane_id, .. } = &reference.claim
                && let Ok(lane) = LaneId::new(lane_id.clone())
            {
                lanes.insert(lane);
            }
            match &reference.resolution {
                RefResolution::Artifact { metadata } => {
                    threads.insert(metadata.reference.thread.clone());
                }
                RefResolution::LaneReport { lane_thread, .. } => {
                    threads.insert(lane_thread.clone());
                }
                RefResolution::Run { thread } => {
                    threads.insert(thread.clone());
                }
                _ => {}
            }
        }
    }
    (threads, lanes)
}

impl QuestionsState {
    /// `group` is drawn in `rect`: read its context when one is due. Only a group shown in
    /// full repeats the read on the tick.
    #[allow(clippy::too_many_arguments)] // what one drawn group and its frame say
    pub(in crate::core_client) fn want_context(
        &mut self,
        ui: &Ui,
        rect: egui::Rect,
        cache: &Cache,
        group: &QuestionGroup<'_>,
        drawn: Drawn,
        connected: bool,
        effects: &mut Vec<Effect>,
    ) {
        if !ui.is_rect_visible(rect) {
            return;
        }
        let ctx = ui.ctx();
        let pass = ctx.cumulative_pass_nr();
        let now = self.clock.now();
        let gid = group.id.as_str();
        let expanded = drawn != Drawn::Folded;
        if let Some(slot) = self.contexts.get_mut(gid) {
            // Not drawn in the pass before this one: it has come back into view.
            slot.dirty |= pass > slot.drawn_pass + 1;
            slot.drawn_pass = pass;
            // Kept apart from the above: the same pass may draw the group folded in one pane
            // and in full in another.
            if expanded {
                slot.dirty |= pass > slot.expanded_pass + 1;
                slot.expanded_pass = pass;
            }
            if drawn == Drawn::OpenRow {
                // A read sent in this very pass is as new as the row.
                slot.dirty |= pass > slot.open_row_pass + 1 && slot.sent_pass < pass;
                slot.open_row_pass = pass;
            }
            if let Some(request) = slot.in_flight
                && cache
                    .question_contexts
                    .get(gid)
                    .is_some_and(|context| context.request() >= request)
            {
                slot.in_flight = None;
            }
            let (threads, lanes) = watch(cache, group);
            slot.dirty |= cache.changes.changed_since(slot.sent_seq, &threads, &lanes);
            slot.dirty |= expanded && now.duration_since(slot.read_at) >= BOARD_TICK;
        }
        let due = self
            .contexts
            .get(gid)
            .is_none_or(|slot| slot.dirty && slot.in_flight.is_none());
        if due && connected && !crate::core_client::reads_held(ctx) {
            self.next_request += 1;
            let request = self.next_request;
            let held = self.contexts.get(gid);
            let expanded_pass = if expanded {
                pass
            } else {
                held.map_or(0, |slot| slot.expanded_pass)
            };
            let open_row_pass = if drawn == Drawn::OpenRow {
                pass
            } else {
                held.map_or(0, |slot| slot.open_row_pass)
            };
            self.contexts.insert(
                gid.to_owned(),
                ContextSlot {
                    sent_seq: cache.changes.seq(),
                    in_flight: Some(request),
                    dirty: false,
                    read_at: now,
                    drawn_pass: pass,
                    expanded_pass,
                    open_row_pass,
                    sent_pass: pass,
                },
            );
            effects.push(Effect::send(Action::QuestionContext {
                thread: group.thread().clone(),
                group: group.id.clone(),
                request,
                projection: self.projection,
            }));
        }
        // A read still out is followed by the frame its answer causes, and none is sent while
        // reads are held: a tick already past would ask for frame after frame meanwhile.
        if expanded
            && connected
            && !crate::core_client::reads_held(ctx)
            && let Some(slot) = self.contexts.get(gid)
            && slot.in_flight.is_none()
        {
            ctx.request_repaint_after(BOARD_TICK.saturating_sub(now.duration_since(slot.read_at)));
        }
    }

    /// The read for `group` could not be queued: the next frame asks again.
    pub(in crate::core_client) fn context_not_sent(&mut self, group: &QuestionGroupId) {
        if let Some(slot) = self.contexts.get_mut(group.as_str()) {
            slot.in_flight = None;
            slot.dirty = true;
        }
    }

    pub(in crate::core_client) fn context_requested(&self, group: &QuestionGroupId) -> bool {
        self.contexts.contains_key(group.as_str())
    }
}
