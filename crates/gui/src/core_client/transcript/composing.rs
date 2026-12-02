//! What a run shows while it generates, below the committed rows: the reply being written,
//! the reasoning so far and the calls whose arguments are still arriving. Each is replaced
//! in place by its committed row or executing card, and none of it is history.
use super::{Cache, Scope};
use crate::core_client::find::FindFrame;
use crate::panes::transcript_widgets::marked_label;
use crate::theme::icons;
use crate::theme::{
    text::muted,
    tokens::{FONT_SMALL, SP_2},
};
use egui::{Label, RichText, Sense, Ui, UiBuilder};
use egui_commonmark::TextPiece;
use std::borrow::Cow;
use workbench_protocol::ids::RunId;
use workbench_protocol::namespaces::conversation::{
    ComposingPreview, PreparingTool, ReasoningPreview,
};

/// Lines of the reasoning shown while it is closed, counted from the end.
const CLOSED_LINES: usize = 3;
/// Bytes of those lines shown at most, so that one very long line cannot fill the screen.
const CLOSED_BYTES: usize = 1024;

/// The previews to draw in `scope`. A call whose committed row is already known is not drawn: the
/// row came first (a history page can be read before the commit event), and it is the row
/// that stands for the call.
pub(super) fn shown<'a>(
    cache: &'a Cache,
    scope: Scope<'_>,
) -> Vec<(&'a RunId, Cow<'a, ComposingPreview>)> {
    cache
        .composing
        .iter()
        .filter_map(|(thread, run, preview)| {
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
            if !in_scope {
                return None;
            }
            let committed = |tool: &PreparingTool| {
                tool.call_id
                    .as_deref()
                    .is_some_and(|id| cache.has_committed_call(thread.as_str(), run.as_str(), id))
            };
            if !preview.tools.iter().any(committed) {
                return Some((run, Cow::Borrowed(preview)));
            }
            let mut left = Some(preview.clone());
            for id in preview
                .tools
                .iter()
                .filter(|tool| committed(tool))
                .filter_map(|tool| tool.call_id.as_deref())
            {
                ComposingPreview::retire_tool(&mut left, id);
            }
            left.map(|preview| (run, Cow::Owned(preview)))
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
/// Only the reply is searched; the reasoning and the calls are not messages yet.
pub(super) fn rows(
    ui: &mut Ui,
    previews: &[(&RunId, Cow<'_, ComposingPreview>)],
    find: Option<&FindFrame>,
) {
    for (run, preview) in previews {
        if let Some(reasoning) = &preview.reasoning {
            thinking(ui, run, reasoning);
        }
        if let Some(text) = &preview.text {
            reply(ui, run, text, find);
        }
        for tool in &preview.tools {
            preparing(ui, run, tool);
        }
        ui.add_space(SP_2);
    }
}

fn reply(ui: &mut Ui, run: &RunId, text: &str, find: Option<&FindFrame>) {
    ui.label(muted("Composing…"));
    match find {
        Some(find) => {
            let marker = find.marker(key(run));
            let marks = marker.marks(TextPiece::Text(text));
            if marks.is_empty() {
                ui.add(Label::new(text).wrap());
            } else {
                marked_label(ui, text, &marks);
            }
        }
        None => {
            ui.add(Label::new(text).wrap());
        }
    }
}

/// The last lines of `text` that fit [`CLOSED_BYTES`], and whether the line they start in
/// was cut (so they begin in the middle of it).
fn latest_lines(text: &str) -> (&str, bool) {
    let text = text.trim_end_matches(['\n', '\r']);
    let start = text
        .rmatch_indices('\n')
        .nth(CLOSED_LINES - 1)
        .map_or(0, |(newline, _)| newline + 1);
    let lines = &text[start..];
    let from = lines.ceil_char_boundary(lines.len().saturating_sub(CLOSED_BYTES));
    (&lines[from..], from > 0)
}

/// Pressing anywhere on the row opens or closes it, as on a committed reasoning row. The
/// state belongs to the run, so what arrives while it is open or closed does not change it.
fn toggle(ui: &mut Ui, id: egui::Id, draw: impl FnOnce(&mut Ui, bool)) {
    let open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
    let scope = ui.scope_builder(UiBuilder::new().sense(Sense::click()), |ui| draw(ui, open));
    if scope.response.clicked() {
        ui.data_mut(|data| data.insert_temp(id, !open));
    }
}

fn caret(open: bool) -> &'static str {
    if open {
        icons::CARET_DOWN
    } else {
        icons::CARET_RIGHT
    }
}

/// Closed it shows the latest lines, open all that is kept (the latest 16 KiB at most).
fn thinking(ui: &mut Ui, run: &RunId, reasoning: &ReasoningPreview) {
    let id = egui::Id::new(("composing-thinking-open", run.as_str()));
    toggle(ui, id, |ui, open| {
        let title = icons::with_icon(icons::LIGHTBULB, "Thinking…");
        ui.add(Label::new(muted(format!("{} {title}", caret(open)))).selectable(false));
        if open {
            if reasoning.truncated {
                ui.add(Label::new(muted("先頭を省略しています（直近 16 KiB を表示）")).wrap());
            }
            ui.add(Label::new(muted(reasoning.text.as_str())).wrap());
        } else {
            let (lines, cut) = latest_lines(&reasoning.text);
            let shown = if cut {
                format!("…{lines}")
            } else {
                lines.to_owned()
            };
            ui.add(Label::new(muted(shown)).wrap());
        }
    });
}

/// The call's name and how much of its arguments has arrived; opened, the end of them.
fn preparing(ui: &mut Ui, run: &RunId, tool: &PreparingTool) {
    // Keyed by the call's place in the response, which is known from the first fragment; its
    // id may arrive later, and an open row must not close when it does.
    let id = egui::Id::new(("composing-tool-open", run.as_str(), tool.index));
    toggle(ui, id, |ui, open| {
        let title = icons::with_icon(icons::WRENCH, format!("{} を準備中", tool.name));
        ui.add(Label::new(muted(format!("{} {title}", caret(open)))).selectable(false));
        ui.add(Label::new(muted(format!("引数 {} B 受信", tool.received_bytes))).selectable(false));
        if open && !tool.arguments_tail.is_empty() {
            let omitted = tool.received_bytes.get() > tool.arguments_tail.len() as u64;
            let tail = format!("{}{}", if omitted { "…" } else { "" }, tool.arguments_tail);
            ui.add(Label::new(RichText::new(tail).monospace().size(FONT_SMALL)).wrap());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_client::transcript::{TranscriptView, transcript};
    use egui_kittest::{Harness, kittest::Queryable};
    use workbench_protocol::{
        events::{EventCursor, EventEnvelope, UiEvent},
        ids::{RunId, SubscriptionId, ThreadId},
        namespaces::{ConversationEvent, ExecutionEvent},
        views::RunSummary,
        wire::{InstanceEpoch, ReceivedBytes, Sequence},
    };

    trait Wire {
        fn wire(self) -> UiEvent;
    }
    impl Wire for ConversationEvent {
        fn wire(self) -> UiEvent {
            UiEvent::Conversation(self)
        }
    }
    impl Wire for ExecutionEvent {
        fn wire(self) -> UiEvent {
            UiEvent::Execution(self)
        }
    }

    fn apply(cache: &mut Cache, sequence: u64, event: impl Wire) {
        assert!(cache.event(EventEnvelope {
            subscription_id: SubscriptionId::new("sub").unwrap(),
            cursor: EventCursor {
                core_epoch: InstanceEpoch(1),
                sequence: Sequence(sequence),
            },
            event: event.wire(),
            caused_by_request_id: None,
        }));
    }

    fn change(
        thread: &ThreadId,
        run: &RunId,
        preview: Option<ComposingPreview>,
    ) -> ConversationEvent {
        ConversationEvent::ComposingChanged {
            thread: thread.clone(),
            run: run.clone(),
            preview,
        }
    }

    fn text(text: &str) -> ComposingPreview {
        ComposingPreview {
            text: Some(text.into()),
            ..Default::default()
        }
    }

    fn tool(received: u64, tail: &str) -> PreparingTool {
        PreparingTool {
            index: 0,
            call_id: Some("call-1".into()),
            name: "edit_file".into(),
            received_bytes: ReceivedBytes(received),
            arguments_tail: tail.into(),
        }
    }

    fn cache_with_runs(thread: &ThreadId, runs: &[(&RunId, Option<&RunId>)]) -> Cache {
        let mut cache = Cache::default();
        cache.at(EventCursor {
            core_epoch: InstanceEpoch(1),
            sequence: Sequence(0),
        });
        for (id, parent) in runs {
            let summary: RunSummary = serde_json::from_value(serde_json::json!({
                "id": id, "thread": thread, "role": "worker", "phase": "running",
                "revision": "1", "parent_run": parent,
            }))
            .unwrap();
            cache.runs.insert(id.to_string(), summary);
        }
        cache
    }

    /// The transcript of `thread` (or of the run in the state), drawn from the state's cache.
    fn screen(thread: &ThreadId, cache: Cache) -> Harness<'static, (Cache, Option<RunId>)> {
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
        harness
    }

    #[test]
    fn transcript_replaces_the_preview_in_place_and_keeps_subagents_in_their_own_tabs() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let child = RunId::new("child").unwrap();
        let mut cache = cache_with_runs(&thread, &[(&root, None), (&child, Some(&root))]);
        apply(
            &mut cache,
            1,
            change(&thread, &child, Some(text("child preview"))),
        );
        apply(
            &mut cache,
            2,
            change(
                &thread,
                &RunId::new("unknown").unwrap(),
                Some(text("unclassified preview")),
            ),
        );
        let mut harness = screen(&thread, cache);
        harness.get_by_label("Empty transcript");
        assert_eq!(harness.query_all_by_label("Composing…").count(), 0);
        apply(
            &mut harness.state_mut().0,
            3,
            change(&thread, &root, Some(text("starting"))),
        );
        harness.run_steps(3);
        harness.get_by_label("starting");
        assert_eq!(harness.query_all_by_label("Empty transcript").count(), 0);
        apply(
            &mut harness.state_mut().0,
            4,
            change(&thread, &root, Some(text("starting a longer answer"))),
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

    // Given: a run that has written no reply yet, only reasoning
    // When: the reasoning grows, is opened, grows past its kept range and is closed again
    // Then: it shows as Thinking… with its latest three lines, opens to everything kept and
    //       says when the beginning is gone, and an update does not close it
    #[test]
    fn reasoning_shows_its_latest_lines_opens_to_all_and_stays_open_while_it_grows() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let cache = cache_with_runs(&thread, &[(&root, None)]);
        let mut harness = screen(&thread, cache);
        let lines = |count: usize| {
            (1..=count)
                .map(|n| format!("step {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let think = |count: usize, truncated: bool| {
            Some(ComposingPreview {
                reasoning: Some(ReasoningPreview {
                    text: lines(count),
                    truncated,
                }),
                ..Default::default()
            })
        };
        let omitted = "先頭を省略しています（直近 16 KiB を表示）";

        apply(
            &mut harness.state_mut().0,
            1,
            change(&thread, &root, think(6, false)),
        );
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label_contains("Thinking…").count(), 1);
        assert_eq!(
            harness.query_all_by_label("Composing…").count(),
            0,
            "no reply yet"
        );
        harness.get_by_label("step 4\nstep 5\nstep 6");
        assert_eq!(harness.query_all_by_label_contains("step 1").count(), 0);

        // A moving tail does not close or open anything by itself.
        apply(
            &mut harness.state_mut().0,
            2,
            change(&thread, &root, think(7, false)),
        );
        harness.run_steps(3);
        harness.get_by_label("step 5\nstep 6\nstep 7");

        harness.get_by_label_contains("Thinking…").click();
        harness.run_steps(3);
        harness.get_by_label(&lines(7));
        assert_eq!(harness.query_all_by_label(omitted).count(), 0);
        apply(
            &mut harness.state_mut().0,
            3,
            change(&thread, &root, think(8, true)),
        );
        harness.run_steps(3);
        harness.get_by_label(&lines(8));
        harness.get_by_label(omitted);

        harness.get_by_label_contains("Thinking…").click();
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label(omitted).count(), 0);
        harness.get_by_label("step 6\nstep 7\nstep 8");
    }

    #[test]
    fn a_long_single_line_of_reasoning_does_not_fill_the_screen_until_opened() {
        let long = "é".repeat(CLOSED_BYTES);
        let (latest, cut) = latest_lines(&long);
        assert!(cut && latest.len() <= CLOSED_BYTES && latest.chars().all(|c| c == 'é'));
        let (latest, cut) = latest_lines("a\nb\nc\nd\n\n");
        assert_eq!((latest, cut), ("b\nc\nd", false));
        assert_eq!(latest_lines("only"), ("only", false));
    }

    // Given: a call being prepared
    // When: its arguments arrive in more bytes, then it is opened
    // Then: the name and growing byte count show at once, the end of the arguments only once
    //       opened, and the executing card or committed row replaces it
    #[test]
    fn a_prepared_call_shows_its_name_and_bytes_and_its_arguments_only_when_opened() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let cache = cache_with_runs(&thread, &[(&root, None)]);
        let mut harness = screen(&thread, cache);
        let prepare = |received, tail: &str| {
            Some(ComposingPreview {
                text: Some("Editing the file".into()),
                tools: vec![tool(received, tail)],
                ..Default::default()
            })
        };
        apply(
            &mut harness.state_mut().0,
            1,
            change(&thread, &root, prepare(0, "")),
        );
        harness.run_steps(3);
        harness.get_by_label_contains("edit_file を準備中");
        harness.get_by_label("引数 0 B 受信");
        harness.get_by_label("Editing the file");

        apply(
            &mut harness.state_mut().0,
            2,
            change(&thread, &root, prepare(1500, "{\"path\":\"é.rs\"")),
        );
        harness.run_steps(3);
        harness.get_by_label("引数 1500 B 受信");
        assert_eq!(harness.query_all_by_label("引数 0 B 受信").count(), 0);
        assert_eq!(harness.query_all_by_label_contains("é.rs").count(), 0);

        harness.get_by_label_contains("edit_file を準備中").click();
        harness.run_steps(3);
        harness.get_by_label("…{\"path\":\"é.rs\"");
        apply(
            &mut harness.state_mut().0,
            3,
            change(&thread, &root, prepare(1520, "{\"path\":\"é.rs\", 1")),
        );
        harness.run_steps(3);
        harness.get_by_label("引数 1520 B 受信");
        harness.get_by_label("…{\"path\":\"é.rs\", 1");

        // Its card starts: only the preview of that call goes, not the reply beside it.
        let started: ExecutionEvent = ExecutionEvent::ToolStarted {
            tool: serde_json::from_value(serde_json::json!({
                "thread": thread, "run": root, "call_id": "call-1",
                "tool_name": "edit_file", "elapsed_ms": 0
            }))
            .unwrap(),
        };
        apply(&mut harness.state_mut().0, 4, started);
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label_contains("を準備中").count(), 0);
        harness.get_by_label("Editing the file");
    }

    // Given: reasoning, a reply and a call being shown together
    // When: the committed reasoning, then the committed reply arrive
    // Then: each replaces only its own part, and the committed rows are what remains
    #[test]
    fn a_committed_row_takes_over_only_its_own_part_of_what_is_shown() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let cache = cache_with_runs(&thread, &[(&root, None)]);
        let mut harness = screen(&thread, cache);
        let all = ComposingPreview {
            text: Some("Working".into()),
            reasoning: Some(ReasoningPreview {
                text: "Weighing the options".into(),
                truncated: false,
            }),
            tools: vec![tool(10, "{\"a\"")],
        };
        apply(
            &mut harness.state_mut().0,
            1,
            change(&thread, &root, Some(all)),
        );
        harness.run_steps(3);
        harness.get_by_label_contains("Thinking…");
        harness.get_by_label("Working");
        harness.get_by_label_contains("edit_file を準備中");
        // Reasoning first, then the call, so the rows' order shows in the drawing too.
        let order = |harness: &Harness<'_, (Cache, Option<RunId>)>| -> Vec<f32> {
            [
                harness.get_by_label_contains("Thinking…").rect().min.y,
                harness.get_by_label("Working").rect().min.y,
                harness
                    .get_by_label_contains("edit_file を準備中")
                    .rect()
                    .min
                    .y,
            ]
            .into()
        };
        let ys = order(&harness);
        assert!(ys[0] < ys[1] && ys[1] < ys[2], "{ys:?}");

        let row = |index: u64, role: &str, text: &str| -> ConversationEvent {
            ConversationEvent::MessageCommitted {
                message: serde_json::from_value(serde_json::json!({
                    "thread": thread, "run": root, "index": index.to_string(), "role": role,
                    "content": {"type": "inline", "payload": {"text": text}}
                }))
                .unwrap(),
            }
        };
        apply(
            &mut harness.state_mut().0,
            2,
            row(1, "reasoning", "Weighing the options"),
        );
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label_contains("Thinking…").count(), 0);
        assert_eq!(harness.query_all_by_label_contains("Reasoning").count(), 1);
        harness.get_by_label("Working");
        harness.get_by_label_contains("edit_file を準備中");

        apply(
            &mut harness.state_mut().0,
            3,
            row(2, "assistant", "Working"),
        );
        harness.run_steps(3);
        assert_eq!(harness.query_all_by_label("Composing…").count(), 0);
        harness.get_by_label_contains("edit_file を準備中");
        assert_eq!(
            harness.query_all_by_label("Working").count(),
            1,
            "the committed reply"
        );
    }

    #[test]
    fn a_secret_shaped_string_is_shown_as_the_model_wrote_it() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let cache = cache_with_runs(&thread, &[(&root, None)]);
        let mut harness = screen(&thread, cache);
        let secret = format!("sk-{}", "a".repeat(32));
        let preview = ComposingPreview {
            reasoning: Some(ReasoningPreview {
                text: format!("the key is {secret}"),
                truncated: false,
            }),
            tools: vec![tool(1000, &format!("{{\"token\":\"{secret}\""))],
            ..Default::default()
        };
        apply(
            &mut harness.state_mut().0,
            1,
            change(&thread, &root, Some(preview)),
        );
        harness.run_steps(3);
        harness.get_by_label(&format!("the key is {secret}"));
        harness.get_by_label_contains("edit_file を準備中").click();
        harness.run_steps(3);
        harness.get_by_label(&format!("…{{\"token\":\"{secret}\""));
    }

    // Given: a call being prepared whose id is not known yet, and opened
    // When: the id arrives with a later fragment
    // Then: the row stays open
    #[test]
    fn an_opened_call_stays_open_when_its_id_arrives() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let cache = cache_with_runs(&thread, &[(&root, None)]);
        let mut harness = screen(&thread, cache);
        let prepare = |call_id: Option<&str>, tail: &str| {
            Some(ComposingPreview {
                tools: vec![PreparingTool {
                    call_id: call_id.map(str::to_owned),
                    ..tool(12, tail)
                }],
                ..Default::default()
            })
        };
        apply(
            &mut harness.state_mut().0,
            1,
            change(&thread, &root, prepare(None, "{\"a\"")),
        );
        harness.run_steps(3);
        harness.get_by_label_contains("edit_file を準備中").click();
        harness.run_steps(3);
        harness.get_by_label("…{\"a\"");
        apply(
            &mut harness.state_mut().0,
            2,
            change(&thread, &root, prepare(Some("call-1"), "{\"a\":1")),
        );
        harness.run_steps(3);
        harness.get_by_label("…{\"a\":1");
    }

    // Given: a call being prepared
    // When: the page of committed history holding its row is read before the commit event
    // Then: only the committed row stands for the call, and the reply beside it stays
    #[test]
    fn a_call_whose_committed_row_is_already_known_is_not_drawn_twice() {
        let thread = ThreadId::new("thread").unwrap();
        let root = RunId::new("root").unwrap();
        let cache = cache_with_runs(&thread, &[(&root, None)]);
        let mut harness = screen(&thread, cache);
        let both = ComposingPreview {
            text: Some("Editing the file".into()),
            tools: vec![
                tool(5, "{"),
                PreparingTool {
                    index: 1,
                    call_id: Some("call-2".into()),
                    ..tool(5, "{")
                },
            ],
            ..Default::default()
        };
        apply(
            &mut harness.state_mut().0,
            1,
            change(&thread, &root, Some(both)),
        );
        harness.run_steps(3);
        assert_eq!(
            harness
                .query_all_by_label_contains("edit_file を準備中")
                .count(),
            2
        );

        let row = serde_json::json!({
            "thread": thread, "run": root, "index": "1", "role": "tool",
            "content": {"type": "inline", "payload": {"text": "done"}},
            "tool": {"tool_name": "edit_file", "call_id": "call-1", "status": "succeeded"}
        });
        let page = workbench_protocol::views::Page {
            items: vec![serde_json::from_value(row).unwrap()],
            next_cursor: None,
            snapshot_revision: workbench_protocol::wire::Revision(1),
        };
        harness.state_mut().0.history_page("thread", page, false);
        harness.run_steps(3);
        assert_eq!(
            harness
                .query_all_by_label_contains("edit_file を準備中")
                .count(),
            1
        );
        harness.get_by_label("Editing the file");
    }
}
