use std::collections::BTreeMap;
use workbench_protocol::ids::{RunId, ThreadId};

/// Disposable preview text, separate from both committed rows and human drafts.
#[derive(Clone, Default)]
pub(super) struct Composing(BTreeMap<(ThreadId, RunId), String>);

impl Composing {
    pub(super) fn replace(&mut self, thread: ThreadId, run: RunId, text: Option<String>) {
        let key = (thread, run);
        match text {
            Some(text) => {
                self.0.insert(key, text);
            }
            None => {
                self.0.remove(&key);
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn text(&self, thread: &ThreadId, run: &RunId) -> Option<&str> {
        self.0
            .get(&(thread.clone(), run.clone()))
            .map(String::as_str)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&ThreadId, &RunId, &str)> {
        self.0
            .iter()
            .map(|((thread, run), text)| (thread, run, text.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::{Shared, cache::Cache};
    use workbench_protocol::{
        events::{EventCursor, EventEnvelope, ResyncReason, UiEvent},
        ids::SubscriptionId,
        namespaces::{ConversationEvent, ProjectionEvent},
        views::{CommittedMessage, MessageContent, MessageRole, Page},
        wire::{InstanceEpoch, Revision, Sequence},
    };

    fn ids(run: &str) -> (ThreadId, RunId) {
        (ThreadId::new("thread").unwrap(), RunId::new(run).unwrap())
    }

    fn event(epoch: u64, sequence: u64, event: UiEvent) -> EventEnvelope {
        EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            cursor: EventCursor {
                core_epoch: InstanceEpoch(epoch),
                sequence: Sequence(sequence),
            },
            event,
            caused_by_request_id: None,
        }
    }

    fn preview(epoch: u64, sequence: u64, text: Option<&str>) -> EventEnvelope {
        let (thread, run) = ids("primary");
        event(
            epoch,
            sequence,
            UiEvent::Conversation(ConversationEvent::ComposingChanged {
                thread,
                run,
                text: text.map(str::to_owned),
            }),
        )
    }

    fn message(run: &str, role: MessageRole) -> CommittedMessage {
        let (thread, run) = ids(run);
        CommittedMessage {
            thread,
            run,
            role,
            index: Sequence(5),
            content: MessageContent::Inline {
                text: "durable".into(),
            },
            context_len: None,
            tool: None,
            presentation: None,
        }
    }

    #[test]
    fn previews_obey_cursor_order_and_only_the_event_commit_clears_the_same_run() {
        let (thread, run) = ids("primary");
        let mut cache = Cache::default();
        cache.at(preview(1, 0, None).cursor);
        cache.want_run(run.as_str());
        assert!(cache.event(preview(1, 1, Some("start"))));
        assert!(cache.event(preview(1, 3, Some("start plus more"))));
        assert!(cache.event(preview(1, 2, None)));
        assert!(cache.event(preview(1, 3, Some("duplicate"))));
        assert_eq!(cache.composing_text(&thread, &run), Some("start plus more"));
        assert!(cache.history.is_empty());
        assert!(cache.run_history[run.as_str()].is_empty());

        let main = message(run.as_str(), MessageRole::Assistant);
        let page = Page {
            items: vec![main.clone()],
            next_cursor: None,
            snapshot_revision: Revision(1),
        };
        cache.history_page(thread.as_str(), page.clone(), false);
        cache.run_history_page(run.as_str(), page, false);
        for (seq, message) in [
            (4, message("other", MessageRole::Assistant)),
            (5, message(run.as_str(), MessageRole::Reasoning)),
        ] {
            assert!(cache.event(event(
                1,
                seq,
                UiEvent::Conversation(ConversationEvent::MessageCommitted {
                    message: CommittedMessage {
                        index: Sequence(seq),
                        ..message
                    },
                })
            )));
            assert_eq!(cache.composing_text(&thread, &run), Some("start plus more"));
        }
        assert!(cache.event(event(
            1,
            6,
            UiEvent::Conversation(ConversationEvent::MessageCommitted {
                message: main.clone(),
            })
        )));
        assert_eq!(cache.composing_text(&thread, &run), None);
        assert_eq!(
            cache.history[thread.as_str()]
                .iter()
                .filter(|m| **m == main)
                .count(),
            1
        );
        assert_eq!(
            cache.run_history[run.as_str()]
                .iter()
                .filter(|m| **m == main)
                .count(),
            1
        );
    }

    #[test]
    fn empty_replacement_then_clear_and_session_loss_leave_human_input_intact() {
        let (thread, run) = ids("primary");
        let mut shared = Shared::default();
        shared.cache.at(preview(1, 0, None).cursor);
        shared.drafts.entry(thread.to_string()).or_default().text = "unsent human message".into();
        assert!(shared.cache.event(preview(1, 1, Some(""))));
        assert_eq!(shared.cache.composing_text(&thread, &run), Some(""));
        assert!(shared.cache.event(preview(1, 2, None)));
        assert_eq!(shared.cache.composing_text(&thread, &run), None);

        assert!(shared.cache.event(preview(1, 3, Some("before resync"))));
        assert!(!shared.cache.event(event(
            1,
            4,
            UiEvent::Projection(ProjectionEvent::ResyncRequired {
                reason: ResyncReason::EpochChanged,
            })
        )));
        assert_eq!(shared.cache.composing_text(&thread, &run), None);
        assert!(
            shared
                .cache
                .event(preview(1, 5, Some("before epoch mismatch")))
        );
        assert!(!shared.cache.event(preview(2, 1, Some("wrong epoch"))));
        assert_eq!(shared.cache.composing_text(&thread, &run), None);

        assert!(shared.cache.event(preview(1, 6, Some("before disconnect"))));
        shared.connected = true;
        shared.disconnect();
        assert_eq!(shared.cache.composing_text(&thread, &run), None);
        let mut fresh = Cache::default();
        fresh.at(preview(2, 4, None).cursor);
        shared.begin_session(fresh, vec![], &[], vec![]);
        assert_eq!(shared.cache.composing_text(&thread, &run), None);
        assert!(shared.cache.event(preview(2, 5, Some("fresh preview"))));
        assert_eq!(
            shared.cache.composing_text(&thread, &run),
            Some("fresh preview")
        );
        assert_eq!(shared.drafts[thread.as_str()].text, "unsent human message");
    }
}
