//! What Decisions lists for the selected thread and what it folds away, as data.

use std::collections::BTreeMap;

use workbench_protocol::{
    ids::ThreadId,
    lane_attention::{LaneAttentionItem, LaneId},
    views::{ApprovalState, ApprovalView},
    wire::Revision,
};

use super::entries::{Entry, LaneEntries, group_attention, lane_entries};
use crate::core_client::cache::Cache;
use crate::core_client::features::lanes::AttentionSummary;
use crate::core_client::questions::{self, GroupState, QuestionGroup};

/// An item of a lane that is not a question.
pub struct Waiting<'a> {
    pub item: &'a LaneAttentionItem,
    /// Read before a change: shown as it was, with nothing to do about it.
    pub stale: bool,
}

/// A lane whose attention is only partly known.
pub struct Notice {
    pub lane: LaneId,
    pub unread: bool,
    pub more: bool,
}

#[derive(Default)]
pub struct Listing<'a> {
    /// Open groups the selected thread asked.
    pub from_lead: Vec<QuestionGroup<'a>>,
    /// Open groups its lanes asked.
    pub from_lanes: Vec<QuestionGroup<'a>>,
    /// Approvals of the selected thread and its lanes.
    pub approvals: Vec<&'a ApprovalView>,
    pub waiting: Vec<Waiting<'a>>,
    pub notices: Vec<Notice>,
    /// The reading of every lane that has a group.
    pub lanes: BTreeMap<LaneId, LaneEntries>,
    /// Open groups of every other conversation.
    pub other_groups: Vec<QuestionGroup<'a>>,
    pub other_approvals: Vec<&'a ApprovalView>,
    pub answered: Vec<QuestionGroup<'a>>,
    /// Why the number of waiting lane items is only what is shown; `None` when it is exact.
    pub incomplete: Option<String>,
}

impl Listing<'_> {
    /// Whether nothing of the selected thread waits, as far as this lists it.
    pub fn nothing_current(&self) -> bool {
        self.from_lead.is_empty()
            && self.from_lanes.is_empty()
            && self.approvals.is_empty()
            && self.waiting.is_empty()
            && self.notices.is_empty()
    }
}

/// Whether a group still has something for the person.
pub fn is_open(group: &QuestionGroup<'_>) -> bool {
    group.state() != GroupState::Answered && group.members.iter().any(|q| q.is_pending())
}

pub fn pending_approvals(cache: &Cache) -> impl Iterator<Item = &ApprovalView> {
    cache
        .approvals
        .values()
        .filter(|approval| approval.state == ApprovalState::Pending)
}

/// `attention` is the selected lead's, `relation` what the lane list knows of a lane.
pub fn classify<'a>(
    cache: &'a Cache,
    selected: Option<&ThreadId>,
    attention: Option<&AttentionSummary<'a>>,
    relation: impl Fn(&LaneId) -> Option<Revision>,
) -> Listing<'a> {
    let mut listing = Listing::default();
    let lane_of_selected = |thread: &ThreadId| {
        selected.is_some()
            && cache
                .threads
                .get(thread.as_str())
                .is_some_and(|summary| summary.lead_thread.as_ref() == selected)
    };
    for group in questions::groups(cache) {
        if group.state() == GroupState::Answered {
            listing.answered.push(group);
        } else if !is_open(&group) {
            continue;
        } else if selected == Some(group.thread()) {
            listing.from_lead.push(group);
        } else if lane_of_selected(group.thread()) {
            listing.from_lanes.push(group);
        } else {
            listing.other_groups.push(group);
        }
    }
    for approval in pending_approvals(cache) {
        if selected == Some(&approval.thread) || lane_of_selected(&approval.thread) {
            listing.approvals.push(approval);
        } else {
            listing.other_approvals.push(approval);
        }
    }
    if selected.is_some() {
        lanes(&mut listing, cache, attention, relation);
    }
    listing
}

fn lanes<'a>(
    listing: &mut Listing<'a>,
    cache: &'a Cache,
    attention: Option<&AttentionSummary<'a>>,
    relation: impl Fn(&LaneId) -> Option<Revision>,
) {
    let Some(summary) = attention else {
        listing.incomplete = Some("lane attention is not available".to_owned());
        return;
    };
    let failed = summary.failure.is_some();
    let mut unclear = false;
    for view in summary.groups() {
        let lane = &view.group.lane;
        let read = lane_entries(&group_attention(failed, view, relation(lane)), cache);
        match &read {
            LaneEntries::Unknown => {
                unclear = true;
                // What was last read stays in sight, marked as being updated.
                listing.waiting.extend(
                    view.group
                        .items
                        .iter()
                        .filter(|item| {
                            !matches!(
                                item.kind,
                                workbench_protocol::lane_attention::LaneAttentionKind::QuestionPending { .. }
                            )
                        })
                        .map(|item| Waiting { item, stale: true }),
                );
            }
            LaneEntries::Exact(_) | LaneEntries::Partial { .. } => {}
        }
        if let LaneEntries::Partial { unread, more, .. } = read {
            unclear = true;
            listing.notices.push(Notice {
                lane: lane.clone(),
                unread,
                more,
            });
        }
        for entry in read.entries() {
            if let Entry::Item(id) = entry
                && let Some(item) = view.group.items.iter().find(|item| &item.id == id)
            {
                listing.waiting.push(Waiting { item, stale: false });
            }
        }
        listing.lanes.insert(lane.clone(), read);
    }
    listing.incomplete = if failed {
        Some("reading failed".to_owned())
    } else if !summary.listed || summary.loading {
        Some("reading…".to_owned())
    } else if summary.more {
        Some("more lanes follow".to_owned())
    } else if summary.unlisted > 0 {
        Some("some lanes are not listed".to_owned())
    } else if unclear {
        Some("some attention is unclear".to_owned())
    } else {
        None
    };
}
