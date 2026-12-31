//! The lane details a screen holds open: what the latest report of an expanded lane says and
//! refers to. A screen declares the lanes it holds every pass it draws them; a lane is read
//! while a holder is drawn and the lane is still one of the selected lead's, again after a
//! change to the lane and on the board's tick. At most one read a lane is outstanding.

use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::{
    ids::ThreadId,
    lane_attention::LaneId,
    namespaces::{LanesQuery, LanesReply, lanes::LaneDetail},
    queries::{Query, QueryReply},
};

use super::board::Slot;
use super::{LanesFeature, Pending};
use crate::core_client::features::{FeatureContext, FeatureReply};

/// Who keeps a lane's detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DetailHolder {
    Board,
    Decisions,
}

#[derive(Default)]
pub(super) struct DetailSlot {
    pub(super) slot: Slot,
    detail: Option<Box<LaneDetail>>,
    /// The lane changed after `detail` was asked for, or the latest read failed.
    stale: bool,
    error: Option<String>,
    holders: BTreeSet<DetailHolder>,
}

/// What a holder sees of one lane's detail.
#[derive(Debug, Clone, Copy)]
pub struct DetailView<'a> {
    /// The latest answer, which `stale` may have overtaken.
    pub detail: Option<&'a LaneDetail>,
    pub stale: bool,
    pub error: Option<&'a str>,
}

#[derive(Default)]
pub(super) struct Details {
    pub(super) slots: BTreeMap<LaneId, DetailSlot>,
    /// The holders that declared themselves since the last pass of the feature.
    declared: BTreeSet<DetailHolder>,
    /// The holders that were drawn in the pass before that.
    visible: BTreeSet<DetailHolder>,
}

impl Details {
    /// The lane changed: what is held is out of date and a read in flight was asked too early.
    pub(super) fn lane_changed(&mut self, lane: &LaneId) {
        if let Some(held) = self.slots.get_mut(lane) {
            held.slot.invalidate();
            held.stale = true;
        }
    }

    /// Read the lane again, without doubting what is held.
    pub(super) fn refresh(&mut self, lane: &LaneId) {
        if let Some(held) = self.slots.get_mut(lane) {
            held.slot.dirty = true;
        }
    }

    /// Read every held lane again: a command of this window may have changed it.
    pub(super) fn refresh_all(&mut self) {
        for held in self.slots.values_mut() {
            held.slot.dirty = true;
        }
    }
}

impl LanesFeature {
    /// `holder` is drawn and holds `lanes` open; lanes it held before and names no more are
    /// released. Call every pass for as long as it is drawn.
    pub fn hold_details(&mut self, holder: DetailHolder, lanes: &[LaneId]) {
        let details = &mut self.details;
        details.declared.insert(holder);
        details.slots.retain(|lane, held| {
            if !lanes.contains(lane) {
                held.holders.remove(&holder);
            }
            !held.holders.is_empty()
        });
        let mut added = false;
        for lane in lanes {
            let held = details.slots.entry(lane.clone()).or_insert_with(|| {
                added = true;
                DetailSlot {
                    slot: Slot::wanted(),
                    ..DetailSlot::default()
                }
            });
            held.holders.insert(holder);
        }
        if added {
            self.board_repaint();
        }
    }

    /// A pull request of `thread` changed: the reports of its lane name it.
    pub(super) fn details_pull_request_changed(&mut self, thread: &ThreadId) {
        let of_thread: Vec<LaneId> = self
            .details
            .slots
            .iter()
            .filter(|(lane, held)| {
                held.detail
                    .as_ref()
                    .is_some_and(|detail| detail.summary.thread_id == *thread)
                    || self.thread_of_lane(lane) == Some(thread)
            })
            .map(|(lane, _)| lane.clone())
            .collect();
        for lane in &of_thread {
            self.details.refresh(lane);
        }
        if !of_thread.is_empty() {
            self.board_repaint();
        }
    }

    /// The held detail of `lane`.
    pub fn detail(&self, lane: &LaneId) -> Option<DetailView<'_>> {
        self.details.slots.get(lane).map(|held| DetailView {
            detail: held.detail.as_deref(),
            stale: held.stale,
            error: held.error.as_deref(),
        })
    }

    /// Takes the holders declared since the last pass, and sends the reads that are due: one
    /// for a lane a drawn holder keeps that is still one of the lead's.
    pub(super) fn detail_pass(&mut self, ctx: &mut FeatureContext<'_>, usable: bool, tick: bool) {
        let visible = std::mem::take(&mut self.details.declared);
        let visible = if usable { visible } else { BTreeSet::new() };
        let appeared: BTreeSet<DetailHolder> =
            visible.difference(&self.details.visible).copied().collect();
        self.details.visible = visible;
        let visible = &self.details.visible;
        let mut wanted = Vec::new();
        for (lane, held) in &mut self.details.slots {
            let shown = held.holders.iter().any(|h| visible.contains(h));
            if shown && (tick || held.holders.iter().any(|h| appeared.contains(h))) {
                held.slot.dirty = true;
            }
            if shown && held.slot.dirty && held.slot.in_flight.is_none() {
                let drawn_by = |holder| held.holders.contains(&holder) && visible.contains(&holder);
                wanted.push((
                    lane.clone(),
                    drawn_by(DetailHolder::Board),
                    drawn_by(DetailHolder::Decisions),
                ));
            }
        }
        if ctx.reads_held() {
            return;
        }
        for (lane, board, decisions) in wanted {
            // Each screen reads by its own knowledge of the lane: its row, or its group.
            if !(board && self.row_member(&lane) || decisions && self.attention_member(&lane)) {
                continue;
            }
            let tag = self.tag(Pending::HeldDetail { lane: lane.clone() });
            if let Some(held) = self.details.slots.get_mut(&lane) {
                held.slot.dirty = false;
                held.slot.sent(tag);
                ctx.query(
                    tag,
                    Query::Lanes(LanesQuery::GetLane {
                        lane_id: lane.clone(),
                    }),
                );
            }
        }
    }

    pub(super) fn detail_answered(&mut self, tag: u64, lane: &LaneId, reply: FeatureReply) {
        let Some(held) = self.details.slots.get_mut(lane) else {
            return;
        };
        if !held.slot.accept(tag) {
            return;
        }
        match reply {
            FeatureReply::Query(Ok(QueryReply::Lanes(LanesReply::Lane(detail))))
                if detail.summary.lane_id == *lane =>
            {
                held.detail = Some(detail);
                held.stale = false;
                held.error = None;
            }
            FeatureReply::Query(Err(error)) => {
                held.stale = true;
                held.error = Some(error.message);
            }
            _ => {}
        }
    }
}
