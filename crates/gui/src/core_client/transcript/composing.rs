use super::{Cache, Scope};
use crate::core_client::find::FindFrame;
use crate::panes::transcript_widgets::marked_label;
use crate::theme::{text::muted, tokens::SP_2};
use egui::{Label, Ui};
use egui_commonmark::TextPiece;
use workbench_protocol::ids::RunId;

pub(super) fn shown<'a>(cache: &'a Cache, scope: Scope<'_>) -> Vec<(&'a RunId, &'a str)> {
    cache
        .composing
        .iter()
        .filter_map(|(thread, run, text)| {
            let in_scope = match scope {
                Scope::Thread(selected) => {
                    thread == selected
                        && cache
                            .runs
                            .get(run.as_str())
                            .is_some_and(|summary| summary.parent_run.is_none())
                }
                Scope::Run {
                    thread: selected,
                    run: selected_run,
                } => thread == selected && run == selected_run,
            };
            in_scope.then_some((run, text))
        })
        .collect()
}

/// What the search names the preview of `run` by: the preview is the text of its run's
/// reply until the reply is committed, when the committed message takes its place.
fn key(run: &RunId) -> String {
    format!("composing/{run}")
}

/// The previews, each as the text the search sees: a preview shown is searched like the
/// message it becomes, and is not counted again once that is committed (the preview is gone).
pub(super) fn rows(ui: &mut Ui, previews: &[(&RunId, &str)], find: Option<&FindFrame>) {
    for (run, text) in previews {
        ui.label(muted("Composing…"));
        match find {
            Some(find) => {
                let marker = find.marker(key(run));
                let marks = marker.marks(TextPiece::Text(text));
                if marks.is_empty() {
                    ui.add(Label::new(*text).wrap());
                } else {
                    marked_label(ui, text, &marks);
                }
            }
            None => {
                ui.add(Label::new(*text).wrap());
            }
        }
        ui.add_space(SP_2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::transcript::{TranscriptView, transcript};
    use egui_kittest::{Harness, kittest::Queryable};
    use workbench_protocol::{
        events::{EventCursor, EventEnvelope, UiEvent},
        ids::{RunId, SubscriptionId, ThreadId},
        namespaces::ConversationEvent,
        views::RunSummary,
        wire::{InstanceEpoch, Sequence},
    };

    fn apply(cache: &mut Cache, sequence: u64, event: ConversationEvent) {
        assert!(cache.event(EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            cursor: EventCursor {
                core_epoch: InstanceEpoch(1),
                sequence: Sequence(sequence),
            },
            event: UiEvent::Conversation(event),
            caused_by_request_id: None,
        }));
    }

    #[test]
    fn transcript_replaces_the_preview_in_place_and_keeps_subagents_in_their_own_tabs() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let child = RunId::new("child").unwrap();
        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        for (id, parent) in [(&root, None), (&child, Some(&root))] {
            let summary: RunSummary = serde_json::from_value(serde_json::json!({
                "id": id, "thread": thread, "role": "worker", "phase": "running",
                "revision": "1", "parent_run": parent,
            }))
            .unwrap();
            cache.runs.insert(id.to_string(), summary);
        }
        let update = |run: &RunId, text: &str| ConversationEvent::ComposingChanged {
            thread: thread.clone(),
            run: run.clone(),
            text: Some(text.into()),
        };
        apply(&mut cache, 1, update(&child, "child preview"));
        apply(
            &mut cache,
            2,
            update(&RunId::new("unknown").unwrap(), "unclassified preview"),
        );
        let selected = thread.clone();
        let mut harness = Harness::new_ui_state(
            move |ui, (cache, run): &mut (Cache, Option<RunId>)| {
                transcript(
                    ui,
                    &mut Default::default(),
                    TranscriptView {
                        cache,
                        scope: run
                            .as_ref()
                            .map_or(Scope::Thread(&selected), |run| Scope::Run {
                                thread: &selected,
                                run,
                            }),
                        base: None,
                        chips: None,
                        branch: None,
                        find: None,
                    },
                    |ui| {
                        ui.label("Empty transcript");
                    },
                    |_, _| {},
                    &mut Vec::new(),
                );
            },
            (cache, None),
        );
        harness.run_steps(3);
        harness.get_by_label("Empty transcript");
        assert_eq!(harness.query_all_by_label("Composing…").count(), 0);
        apply(&mut harness.state_mut().0, 3, update(&root, "starting"));
        harness.run_steps(3);
        harness.get_by_label("starting");
        assert_eq!(harness.query_all_by_label("Empty transcript").count(), 0);
        apply(
            &mut harness.state_mut().0,
            4,
            update(&root, "starting a longer answer"),
        );
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label("Composing…").count(), 1);
        assert_eq!(harness.query_all_by_label("starting").count(), 0);
        harness.get_by_label("starting a longer answer");
        assert_eq!(harness.query_all_by_label("child preview").count(), 0);

        let message = serde_json::from_value(serde_json::json!({
            "thread": thread, "run": root, "index": "1", "role": "assistant",
            "content": {"type": "inline", "payload": {"text": "Final answer"}}
        }))
        .unwrap();
        apply(
            &mut harness.state_mut().0,
            5,
            ConversationEvent::MessageCommitted { message },
        );
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label("Composing…").count(), 0);
        assert_eq!(harness.query_all_by_label("Final answer").count(), 1);

        harness.state_mut().1 = Some(child);
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label("Composing…").count(), 1);
        harness.get_by_label("child preview");
    }
}
