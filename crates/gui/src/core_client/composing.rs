use std::collections::BTreeMap;
use workbench_protocol::ids::{RunId, ThreadId};
use workbench_protocol::namespaces::conversation::ComposingPreview;

/// Disposable previews of what each run is generating, separate from both committed rows
/// and human drafts.
#[derive(Clone, Default)]
pub(super) struct Composing(BTreeMap<(ThreadId, RunId), ComposingPreview>);

impl Composing {
    pub(super) fn replace(
        &mut self,
        thread: ThreadId,
        run: RunId,
        preview: Option<ComposingPreview>,
    ) {
        let key = (thread, run);
        match preview {
            Some(preview) => {
                self.0.insert(key, preview);
            }
            None => {
                self.0.remove(&key);
            }
        }
    }

    /// A committed reply or reasoning, or a call that started or was committed, takes
    /// its own part over (the rule on `ConversationEvent::ComposingChanged`). A preview
    /// left with no part is gone.
    fn retire(
        &mut self,
        thread: &ThreadId,
        run: &RunId,
        retire: impl FnOnce(&mut Option<ComposingPreview>),
    ) {
        let key = (thread.clone(), run.clone());
        let mut slot = self.0.remove(&key);
        retire(&mut slot);
        if let Some(preview) = slot {
            self.0.insert(key, preview);
        }
    }

    pub(super) fn retire_text(&mut self, thread: &ThreadId, run: &RunId) {
        self.retire(thread, run, ComposingPreview::retire_text);
    }

    pub(super) fn retire_reasoning(&mut self, thread: &ThreadId, run: &RunId) {
        self.retire(thread, run, ComposingPreview::retire_reasoning);
    }

    pub(super) fn retire_tool(&mut self, thread: &ThreadId, run: &RunId, call_id: &str) {
        self.retire(thread, run, |slot| {
            ComposingPreview::retire_tool(slot, call_id)
        });
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn preview(&self, thread: &ThreadId, run: &RunId) -> Option<&ComposingPreview> {
        self.0.get(&(thread.clone(), run.clone()))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&ThreadId, &RunId, &ComposingPreview)> {
        self.0
            .iter()
            .map(|((thread, run), preview)| (thread, run, preview))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::{Shared, cache::Cache};
    use workbench_protocol::namespaces::conversation::{PreparingTool, ReasoningPreview};
    use workbench_protocol::{
        events::{EventCursor, EventEnvelope, ResyncReason, UiEvent},
        ids::SubscriptionId,
        namespaces::{ConversationEvent, ProjectionEvent},
        views::{CommittedMessage, MessageContent, MessageRole, Page},
        wire::{InstanceEpoch, ReceivedBytes, Revision, Sequence},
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

    fn parts(epoch: u64, sequence: u64, preview: Option<ComposingPreview>) -> EventEnvelope {
        let (thread, run) = ids("primary");
        event(
            epoch,
            sequence,
            UiEvent::Conversation(ConversationEvent::ComposingChanged {
                thread,
                run,
                preview,
            }),
        )
    }

    fn preview(epoch: u64, sequence: u64, text: Option<&str>) -> EventEnvelope {
        parts(
            epoch,
            sequence,
            text.map(|text| ComposingPreview {
                text: Some(text.to_owned()),
                ..Default::default()
            }),
        )
    }

    fn message(run: &str, role: MessageRole) -> CommittedMessage {
        let (thread, run) = ids(run);
        CommittedMessage {
            agent_input: None,
            thread,
            run,
            role,
            index: Sequence(5),
            content: MessageContent::Inline {
                text: "durable".into(),
            },
            submission_id: None,
            context_len: None,
            tool: None,
            presentation: None,
            compaction: None,
            reminder: None,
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

    fn tool(index: u32, call_id: &str) -> PreparingTool {
        PreparingTool {
            index,
            call_id: Some(call_id.into()),
            name: "shell".into(),
            received_bytes: ReceivedBytes(3),
            arguments_tail: "{\"c".into(),
        }
    }

    fn full() -> ComposingPreview {
        ComposingPreview {
            text: Some("answer".into()),
            reasoning: Some(ReasoningPreview {
                text: "thinking".into(),
                truncated: false,
            }),
            tools: vec![tool(0, "a"), tool(1, "b")],
        }
    }

    // Given: a preview of text, reasoning and two prepared calls
    // When: each successor arrives
    // Then: only its own part goes, the preview is a complete replacement each time, and
    //       the last part to go leaves no entry at all
    #[test]
    fn each_successor_removes_its_own_part_and_the_last_one_removes_the_entry() {
        let (thread, run) = ids("primary");
        let mut cache = Cache::default();
        cache.at(preview(1, 0, None).cursor);
        let mut seq = 0;
        let mut apply = |cache: &mut Cache, ui_event: UiEvent| {
            seq += 1;
            assert!(cache.event(event(1, seq, ui_event)));
        };
        let commit = |role, tool: Option<&str>| {
            let mut message = message("primary", role);
            message.tool = tool.map(|call_id| {
                serde_json::from_value(serde_json::json!({
                    "tool_name": "shell", "call_id": call_id, "status": "succeeded"
                }))
                .unwrap()
            });
            UiEvent::Conversation(ConversationEvent::MessageCommitted { message })
        };
        let shown = |cache: &Cache| cache.composing_preview(&thread, &run).cloned();
        let replace = |cache: &mut Cache, apply: &mut dyn FnMut(&mut Cache, UiEvent)| {
            apply(
                cache,
                UiEvent::Conversation(ConversationEvent::ComposingChanged {
                    thread: thread.clone(),
                    run: run.clone(),
                    preview: Some(full()),
                }),
            )
        };

        replace(&mut cache, &mut apply);
        apply(&mut cache, commit(MessageRole::Reasoning, None));
        let preview = shown(&cache).unwrap();
        assert!(preview.reasoning.is_none() && preview.text.is_some() && preview.tools.len() == 2);

        replace(&mut cache, &mut apply);
        apply(&mut cache, commit(MessageRole::Tool, Some("b")));
        apply(&mut cache, commit(MessageRole::Tool, Some("unknown")));
        let preview = shown(&cache).unwrap();
        assert_eq!(preview.tools, vec![tool(0, "a")]);
        assert!(preview.text.is_some() && preview.reasoning.is_some());

        let (_, run_id) = ids("primary");
        let started = |call_id: &str| {
            UiEvent::Execution(
                workbench_protocol::namespaces::ExecutionEvent::ToolStarted {
                    tool: serde_json::from_value(serde_json::json!({
                        "thread": thread, "run": run_id, "call_id": call_id,
                        "tool_name": "shell", "elapsed_ms": 0
                    }))
                    .unwrap(),
                },
            )
        };
        apply(&mut cache, started("a"));
        assert!(shown(&cache).unwrap().tools.is_empty());
        apply(&mut cache, commit(MessageRole::Reasoning, None));
        assert_eq!(shown(&cache).unwrap().text.as_deref(), Some("answer"));
        apply(&mut cache, commit(MessageRole::Assistant, None));
        assert!(cache.composing_preview(&thread, &run).is_none());
        assert_eq!(cache.composing_text(&thread, &run), None);
    }
}
