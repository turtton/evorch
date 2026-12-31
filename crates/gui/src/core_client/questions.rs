//! The questions an agent asks the person, shown one `ask_user` call (a group) at a time.
//!
//! The conversation's card and the Questions tab draw the same group with the same card
//! ([`card::group_card`]) from one [`QuestionsState`], so the drafts typed in one are the
//! ones the other shows, and a group is always answered by one command carrying every
//! answer. What the core has not committed (a group whose members have not all arrived,
//! a question that waits on a lead) is never offered.

use std::collections::{BTreeMap, BTreeSet};

use workbench_protocol::ids::{QuestionGroupId, ThreadId};
use workbench_protocol::views::QuestionView;

use super::cache::Cache;
use super::tool_activity::Clock;

pub(super) mod card;
mod context;
mod old_draft;

pub(in crate::core_client) use context::Drawn;

/// The longest answer the core stores (the protocol's own bound).
pub(super) const MAX_ANSWER_BYTES: usize = workbench_protocol::limits::MAX_QUESTION_ANSWER_BYTES;

/// One `ask_user` call as this window knows it: its questions in slot order.
#[derive(Debug, Clone)]
pub(super) struct QuestionGroup<'a> {
    pub id: &'a QuestionGroupId,
    pub members: Vec<&'a QuestionView>,
}

/// Where a group stands for the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GroupState {
    /// Every question arrived and waits for an answer.
    Open,
    /// Every question has its answer.
    Answered,
    /// Some questions have not arrived or were closed: nothing can be sent for it.
    Partial,
}

impl QuestionGroup<'_> {
    pub(super) fn title(&self) -> &str {
        &self.members[0].group.title
    }

    pub(super) fn thread(&self) -> &ThreadId {
        &self.members[0].requester.thread
    }

    pub(super) fn state(&self) -> GroupState {
        let size = self.members[0].group.size as usize;
        let whole = self.members.len() == size
            && self
                .members
                .iter()
                .enumerate()
                .all(|(slot, q)| q.group.index as usize == slot);
        if !whole {
            GroupState::Partial
        } else if self.members.iter().all(|q| q.is_pending()) {
            GroupState::Open
        } else if self.members.iter().all(|q| q.answer.is_some()) {
            GroupState::Answered
        } else {
            GroupState::Partial
        }
    }

    pub(super) fn blocking(&self) -> bool {
        self.members.iter().any(|q| q.blocking)
    }

    /// The group's order: when its first question was created in the core.
    fn order(&self) -> (workbench_protocol::wire::QuestionOrder, &str) {
        let first = self.members.iter().min_by_key(|q| q.sequence).unwrap();
        (first.sequence, self.id.as_str())
    }
}

/// Every group of questions the person answers, oldest first: by the core's creation order
/// and then by group ID, so the order is the same after a reconnect. A question that waits
/// on a lead is not in the cache at all (the core does not send it), so a group listed here
/// is one the person may answer.
pub(super) fn groups(cache: &Cache) -> Vec<QuestionGroup<'_>> {
    let mut by_id: BTreeMap<&QuestionGroupId, Vec<&QuestionView>> = BTreeMap::new();
    for question in cache.questions.values() {
        if question.target == workbench_protocol::views::QuestionTarget::User {
            by_id.entry(&question.group.id).or_default().push(question);
        }
    }
    let mut groups: Vec<_> = by_id
        .into_iter()
        .map(|(id, mut members)| {
            members.sort_by_key(|q| q.group.index);
            QuestionGroup { id, members }
        })
        .collect();
    groups.sort_by(|a, b| a.order().cmp(&b.order()));
    groups
}

/// The groups of `thread` that wait for the person's answer here.
pub(super) fn open_groups<'a>(cache: &'a Cache, thread: &ThreadId) -> Vec<QuestionGroup<'a>> {
    groups(cache)
        .into_iter()
        .filter(|g| g.thread() == thread && g.members.iter().any(|q| q.is_pending()))
        .collect()
}

/// What a window holds about the questions it shows, for the card and the tab alike.
#[derive(Default)]
pub struct QuestionsState {
    /// The text typed for each question: `(group, question)`. A resync of the same
    /// revision, a move to the other tab or another thread leaves it where it is.
    drafts: BTreeMap<(String, String), String>,
    /// The option each draft was set from by pressing it, until it is edited.
    picked: BTreeMap<(String, String), usize>,
    /// Groups a draft of an earlier group was copied into.
    copied: BTreeSet<String>,
    /// The question (slot) in front of each group's heading tabs.
    active: BTreeMap<String, usize>,
    /// A group a notification named, for Decisions to bring into view once.
    selected: Option<String>,
    /// Groups whose answers were sent, with the projection they were sent in. A group is
    /// sent once per projection: a reconnect lets the person look and send again.
    sent: BTreeMap<String, u64>,
    /// Focus moves to this question's input in the next frame (Enter went to the next one).
    focus: Option<(String, usize)>,
    /// Where each group's context read stands in this projection.
    contexts: BTreeMap<String, context::ContextSlot>,
    /// Numbers the context reads; never reused, so a late answer is told apart.
    next_request: u64,
    /// Replaced groups whose questions were asked for in this projection.
    old_asked: BTreeSet<String>,
    clock: Clock,
    projection: u64,
    /// A Japanese IME conversion is in progress in an answer input: Enter confirms it.
    composing: bool,
    /// The questions above the oldest are listed above the composer too.
    pub(super) expanded: bool,
    /// The group picked from that list for the card above the composer; the oldest when none.
    dock_selected: Option<String>,
    /// The height an answer input was pulled to: `(group, question)`, kept like the drafts.
    answer_heights: BTreeMap<(String, String), f32>,
    /// The height the person gave the card above the composer, for the group it was given to;
    /// another group shown there starts at the usual height.
    dock_height: Option<(String, f32)>,
}

impl QuestionsState {
    /// A new projection holds no contexts and sent groups of the one before it.
    pub(super) fn follow_projection(&mut self, projection: u64) {
        if self.projection != projection {
            self.projection = projection;
            self.sent.clear();
            self.contexts.clear();
            self.old_asked.clear();
        }
    }

    #[cfg(test)]
    pub(super) fn set_clock(&mut self, clock: Clock) {
        self.clock = clock;
    }

    pub(super) fn take_selected(&mut self) -> Option<String> {
        self.selected.take()
    }

    pub(super) fn select(&mut self, group: &QuestionGroupId) {
        self.selected = Some(group.to_string());
    }

    /// Drafts of groups that were answered or are gone are not kept, but those of a replaced
    /// group stay, with where they came from, until its successor is done with
    /// ([`old_draft::retained`]). Call only while the projection is complete: a cut being
    /// replaced lacks groups that are still there.
    pub(super) fn forget_settled(&mut self, cache: &Cache) {
        let all = groups(cache);
        let open: BTreeSet<String> = all
            .iter()
            .filter(|g| g.state() != GroupState::Answered)
            .map(|g| g.id.to_string())
            .collect();
        // The heading tab of a sent group is looked at too, so it is kept while it is listed.
        let listed: BTreeSet<String> = all.iter().map(|g| g.id.to_string()).collect();
        let drafted: BTreeSet<&str> = self
            .drafts
            .keys()
            .map(|(group, _)| group.as_str())
            .collect();
        let kept: BTreeSet<String> = old_draft::retained(cache, drafted.into_iter())
            .into_iter()
            .collect();
        self.drafts.retain(|(group, _), _| kept.contains(group));
        self.picked.retain(|key, _| self.drafts.contains_key(key));
        self.copied.retain(|group| open.contains(group));
        self.answer_heights
            .retain(|(group, _), _| kept.contains(group));
        self.active.retain(|group, _| listed.contains(group));
        self.sent.retain(|group, _| open.contains(group));
    }

    fn draft(&self, group: &str, question: &str) -> &str {
        self.drafts
            .get(&(group.to_owned(), question.to_owned()))
            .map_or("", String::as_str)
    }

    fn draft_mut(&mut self, group: &str, question: &str) -> &mut String {
        self.drafts
            .entry((group.to_owned(), question.to_owned()))
            .or_default()
    }

    /// How many questions of `group` hold an answer that could be sent.
    pub(super) fn filled(&self, group: &QuestionGroup<'_>) -> usize {
        group
            .members
            .iter()
            .filter(|q| valid_answer(self.draft(group.id.as_str(), q.id.as_str())))
            .count()
    }
}

/// An answer the core accepts: something besides blanks, within its size bound.
pub(super) fn valid_answer(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_ANSWER_BYTES
}
