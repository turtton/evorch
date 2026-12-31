//! What one lane has for the person, as the entries Decisions lists. Every count, order, badge
//! and jump of a lane follows this one reading, so that none of them says "nothing waits" for a
//! lane whose attention is not fully known.

use workbench_protocol::{
    ids::QuestionGroupId,
    lane_attention::{LaneAttentionItemId, LaneAttentionKind, LaneQuestionResponder},
    wire::Revision,
};

use crate::core_client::cache::Cache;
use crate::core_client::features::lanes::{AttentionGroupView, LaneAttention};
use crate::core_client::questions::{self, GroupState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A question group the person may answer.
    Group(QuestionGroupId),
    /// Anything else the lane needs a person for.
    Item(LaneAttentionItemId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneEntries {
    /// Not read, read before a change, or not readable: nothing may be said about the lane.
    Unknown,
    /// Exactly what waits on the person; empty says that nothing does.
    Exact(Vec<Entry>),
    /// What could be read, with more behind it.
    Partial {
        entries: Vec<Entry>,
        /// Some of the attention could not be read.
        unread: bool,
        /// The lane has more items than its group lists.
        more: bool,
    },
}

impl LaneEntries {
    pub fn entries(&self) -> &[Entry] {
        match self {
            Self::Unknown => &[],
            Self::Exact(entries) | Self::Partial { entries, .. } => entries,
        }
    }
}

/// The entries of one lane's attention. A lead's question is the lead's to answer and is left
/// out; a person's question is one entry for its whole group, once the group is answerable.
pub fn lane_entries(attention: &LaneAttention<'_>, cache: &Cache) -> LaneEntries {
    let (items, more, unreadable) = match attention {
        LaneAttention::Unknown => return LaneEntries::Unknown,
        LaneAttention::None => return LaneEntries::Exact(Vec::new()),
        LaneAttention::Items {
            items,
            more,
            unreadable,
        } => (*items, *more, *unreadable),
    };
    let groups = questions::groups(cache);
    let mut entries = Vec::new();
    let mut unread = !unreadable.is_empty();
    for item in items {
        let entry = match &item.kind {
            LaneAttentionKind::QuestionPending {
                responder: LaneQuestionResponder::Lead { .. },
                ..
            } => continue,
            LaneAttentionKind::QuestionPending {
                question,
                responder: LaneQuestionResponder::User,
                ..
            } => {
                let group = cache.questions.get(question.as_str()).and_then(|q| {
                    groups
                        .iter()
                        .find(|group| *group.id == q.group.id && group.state() == GroupState::Open)
                });
                match group {
                    Some(group) => Entry::Group(group.id.clone()),
                    None => {
                        unread = true;
                        continue;
                    }
                }
            }
            _ => Entry::Item(item.id.clone()),
        };
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    if unread || more {
        LaneEntries::Partial {
            entries,
            unread,
            more,
        }
    } else {
        LaneEntries::Exact(entries)
    }
}

/// The attention of a group as Decisions, which reads no lane list, may take it: unknown after a
/// failed read, when the group is stale or when the lane list knows another relation.
pub fn group_attention<'a>(
    failed: bool,
    view: AttentionGroupView<'a>,
    relation: Option<Revision>,
) -> LaneAttention<'a> {
    let group = view.group;
    if failed || view.stale {
        return LaneAttention::Unknown;
    }
    let Some(revision) = group.management_revision else {
        return LaneAttention::Items {
            items: &[],
            more: false,
            unreadable: &group.unreadable,
        };
    };
    if relation.is_some_and(|held| held != revision) {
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

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use workbench_protocol::lane_attention::LaneAttentionGroup;

    use super::*;

    fn group(value: Value) -> LaneAttentionGroup {
        serde_json::from_value(value).unwrap()
    }

    fn item(id: &str, kind: Value) -> Value {
        json!({"id": id, "lane": "lane-1", "lead_thread": "lead", "management_revision": "2",
            "revision": "1", "kind": kind, "since": "1", "summary": "s", "evidence_refs": [],
            "available_actions": []})
    }

    fn pending(id: &str, question: &str, responder: Value) -> Value {
        item(
            id,
            json!({"type": "question_pending", "payload": {"question": question,
                "responder": responder, "routing_revision": "1"}}),
        )
    }

    fn user(id: &str, question: &str) -> Value {
        pending(id, question, json!({"type": "user"}))
    }

    fn lead(id: &str, question: &str) -> Value {
        pending(
            id,
            question,
            json!({"type": "lead", "payload": {"lead_thread": "lead"}}),
        )
    }

    fn lane(items: Vec<Value>) -> Value {
        json!({"lane": "lane-1", "management_revision": "2", "items": items})
    }

    /// A cache holding `held` of the three questions of one group asked to the person.
    fn asked(held: usize) -> Cache {
        let mut cache = Cache::default();
        for index in 0..held {
            let question = serde_json::from_value(json!({
                "id": format!("q{index}"),
                "requester": {"run": "run-q", "thread": "lane-thread", "root_run": "run-q"},
                "target": {"type": "user"}, "management_revision": "2",
                "routing_revision": "1", "blocking": true,
                "group": {"id": "qgroup-1", "title": "t", "index": index, "size": 3},
                "heading": "h", "body": "b", "options": [], "revision": "1", "sequence": "1",
                "raised_by": {"actor": "agent", "agent_run_id": "run-q", "surface": "none"}}))
            .unwrap();
            cache.questions.insert(format!("q{index}"), question);
        }
        cache
    }

    fn read(cache: &Cache, value: Value, stale: bool, relation: Option<u64>) -> LaneEntries {
        let group = group(value);
        let view = AttentionGroupView {
            group: &group,
            stale,
        };
        lane_entries(&group_attention(false, view, relation.map(Revision)), cache)
    }

    fn group_entry() -> Entry {
        Entry::Group(QuestionGroupId::new("qgroup-1").unwrap())
    }

    // Given: a lane whose only item is a question for its lead
    // Then: nothing of it waits on the person
    #[test]
    fn a_lead_question_is_not_the_persons_entry() {
        let value = lane(vec![lead("i1", "q0")]);
        assert_eq!(
            read(&asked(0), value, false, None),
            LaneEntries::Exact(vec![])
        );
    }

    // Given: a group of three questions for the person, each an item of the lane
    // Then: the group is one entry
    #[test]
    fn the_questions_of_a_group_are_one_entry() {
        let value = lane(vec![user("i1", "q0"), user("i2", "q1"), user("i3", "q2")]);
        assert_eq!(
            read(&asked(3), value, false, Some(2)),
            LaneEntries::Exact(vec![group_entry()])
        );
    }

    // Given: a group of which not every question has arrived, and a question the window lacks
    // Then: the lane is only partly known, with no entry for what cannot be answered
    #[test]
    fn a_question_that_cannot_be_answered_yet_leaves_the_lane_partial() {
        for held in [0, 1] {
            assert_eq!(
                read(&asked(held), lane(vec![user("i1", "q0")]), false, None),
                LaneEntries::Partial {
                    entries: vec![],
                    unread: true,
                    more: false
                },
                "{held} held"
            );
        }
    }

    // Given: a group cut off, one with an unreadable source, and one whose lane record is
    //        unreadable
    // Then: each is partial, saying which of the two it is, even with no entry
    #[test]
    fn a_cut_or_unreadable_group_is_partial() {
        let cache = asked(0);
        let mut cut = lane(vec![]);
        cut["more"] = json!(true);
        assert_eq!(
            read(&cache, cut, false, None),
            LaneEntries::Partial {
                entries: vec![],
                unread: false,
                more: true
            }
        );
        let unreadable = LaneEntries::Partial {
            entries: vec![],
            unread: true,
            more: false,
        };
        let mut source = lane(vec![]);
        source["unreadable"] = json!(["lane"]);
        assert_eq!(read(&cache, source, false, None), unreadable);
        let record = json!({"lane": "lane-1", "items": [], "unreadable": ["lane"]});
        assert_eq!(read(&cache, record, false, Some(2)), unreadable);
    }

    // Given: a stale group, a group of another relation and a failed read
    // Then: nothing may be said of the lane
    #[test]
    fn a_stale_or_failed_reading_is_unknown() {
        let cache = asked(0);
        assert_eq!(read(&cache, lane(vec![]), true, None), LaneEntries::Unknown);
        assert_eq!(
            read(&cache, lane(vec![]), false, Some(3)),
            LaneEntries::Unknown
        );
        let held = group(lane(vec![]));
        let view = AttentionGroupView {
            group: &held,
            stale: false,
        };
        assert_eq!(
            lane_entries(&group_attention(true, view, None), &cache),
            LaneEntries::Unknown
        );
    }
}
