//! The last two lines of a run's transcript, for the foot of a pane whose body is something
//! else than its transcript (a Browser's page or a Shell's output): what the run said last
//! stays in view while the body shows what it did.
//!
//! The lines are the last two of the run's text in order of lines, not the last two
//! messages: one long reply gives its own last two. A message the transcript draws as a
//! card gives one summary line, a turn boundary none, and the preview of the reply being
//! composed comes last. A body that is not read yet is asked for the way the transcript asks.
use std::collections::BTreeSet;

use egui::Ui;
use workbench_protocol::ids::{BodyId, RunId, ThreadId};
use workbench_protocol::views::{CommittedMessage, MessageContent, MessageRole};

use super::layout::BOTTOM_LINES;
use crate::core_client::cache::Cache;
use crate::core_client::connection::Action;
use crate::core_client::shell::Effect;
use crate::theme::text::muted;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// All that there is of the lines is in `lines`.
    Ready,
    /// A message's body is on its way: older lines than `lines` wait for it.
    Loading(BodyId),
    /// The run's history could not be read.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tail {
    /// At most [`BOTTOM_LINES`] lines, the oldest first.
    pub lines: Vec<String>,
    pub state: State,
}

fn card_line(message: &CommittedMessage) -> Option<String> {
    let tool = message.tool.as_ref()?;
    Some(match &tool.input_summary {
        Some(summary) if !summary.is_empty() => format!("{}: {summary}", tool.tool_name),
        _ => tool.tool_name.clone(),
    })
}

/// The last lines of `run`, from what the cache keeps of its history.
pub fn tail(cache: &Cache, thread: &ThreadId, run: &RunId) -> Tail {
    let mut newest_first: Vec<String> = Vec::new();
    let mut state = State::Ready;
    let push_text = |newest_first: &mut Vec<String>, text: &str| {
        for line in text.lines().rev().map(str::trim_end) {
            if newest_first.len() == BOTTOM_LINES {
                return;
            }
            if !line.trim().is_empty() {
                newest_first.push(line.to_owned());
            }
        }
    };
    if let Some(text) = cache.composing_text(thread, run) {
        push_text(&mut newest_first, text);
    }
    if cache.run_read_failed(run.as_str()) {
        state = State::Failed;
    } else if let Some(history) = cache.run_history.get(run.as_str()) {
        for message in history.iter().rev().filter(|message| &message.run == run) {
            if newest_first.len() == BOTTOM_LINES {
                break;
            }
            match message.role {
                MessageRole::TurnBoundary | MessageRole::Compaction | MessageRole::Reminder => {}
                MessageRole::Tool => newest_first.extend(card_line(message)),
                MessageRole::AgentInput => {
                    newest_first.extend(message.agent_input.as_deref().map(|input| {
                        crate::core_client::transcript::agent_inputs::line(cache, input)
                    }))
                }
                MessageRole::Artifacts => {
                    if message.presentation.is_some() {
                        newest_first.push("Artifacts".to_owned());
                    }
                }
                MessageRole::User
                | MessageRole::Assistant
                | MessageRole::Reasoning
                | MessageRole::Notice
                | MessageRole::Error => match &message.content {
                    MessageContent::Inline { text } => push_text(&mut newest_first, text),
                    MessageContent::Body(body) => match cache.bodies.get(body.body_id.as_str()) {
                        Some(text) => push_text(&mut newest_first, text),
                        None if cache.body_in_flight(body.body_id.as_str()) => {
                            state = State::Loading(body.body_id.clone());
                            break;
                        }
                        None => newest_first.push("(this message could not be read)".to_owned()),
                    },
                },
            }
        }
    }
    newest_first.truncate(BOTTOM_LINES);
    newest_first.reverse();
    Tail {
        lines: newest_first,
        state,
    }
}

/// The rows the foot of a pane shows, at most [`BOTTOM_LINES`]: the lines, then what is
/// missing said in their place (nothing yet, still being read, not readable), which takes
/// the room of the oldest line when there is none left.
fn rows(tail: &Tail) -> Vec<String> {
    let status = match &tail.state {
        State::Ready if tail.lines.is_empty() => Some("No messages yet"),
        State::Loading(_) if tail.lines.len() < BOTTOM_LINES => Some("Loading…"),
        State::Failed => Some("Could not read this run's history"),
        State::Ready | State::Loading(_) => None,
    };
    let room = BOTTOM_LINES - usize::from(status.is_some());
    let skip = tail.lines.len().saturating_sub(room);
    let mut rows = tail.lines[skip..].to_vec();
    rows.extend(status.map(str::to_owned));
    rows
}

/// Draws the last lines of `run`, one row each and cut at the pane's width.
pub fn bottom_lines(
    ui: &mut Ui,
    requested_bodies: &mut BTreeSet<String>,
    cache: &Cache,
    thread: &ThreadId,
    run: &RunId,
    effects: &mut Vec<Effect>,
) {
    let tail = tail(cache, thread, run);
    for row in rows(&tail) {
        ui.add(egui::Label::new(muted(row)).truncate());
    }
    if let State::Loading(body) = &tail.state
        && !crate::core_client::reads_held(ui.ctx())
    {
        if crate::core_client::web_shell::is_web(ui.ctx()) {
            if !ui.ctx().will_discard() && cache.wants_web_body(body.as_str()) {
                effects.push(Effect::ReadWebBodies(vec![body.clone()]));
            }
        } else if requested_bodies.insert(body.to_string()) {
            effects.push(Effect::send(Action::Body(body.clone())));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use workbench_protocol::namespaces::conversation::ComposingPreview;

    use super::*;

    fn message(index: u32, role: &str, content: serde_json::Value) -> CommittedMessage {
        serde_json::from_value(json!({
            "thread": "t1", "run": "run-1a", "index": index.to_string(), "role": role,
            "content": content,
        }))
        .unwrap()
    }

    fn inline(index: u32, text: &str) -> CommittedMessage {
        message(
            index,
            "assistant",
            json!({"type": "inline", "payload": {"text": text}}),
        )
    }

    fn body(index: u32, id: &str) -> CommittedMessage {
        message(
            index,
            "assistant",
            json!({"type": "body", "payload": {"body_id": id, "total_bytes": "2048"}}),
        )
    }

    fn ids() -> (ThreadId, RunId) {
        (ThreadId::new("t1").unwrap(), RunId::new("run-1a").unwrap())
    }

    fn lines(cache: &Cache) -> Vec<String> {
        let (thread, run) = ids();
        tail(cache, &thread, &run).lines
    }

    fn preview(text: &str) -> ComposingPreview {
        ComposingPreview {
            text: Some(text.to_owned()),
            ..ComposingPreview::default()
        }
    }

    fn cache_with(history: Vec<CommittedMessage>) -> Cache {
        let mut cache = Cache::default();
        cache.run_history.insert("run-1a".to_owned(), history);
        cache
    }

    // Given: a run whose last reply has four lines after an earlier message
    // When: the tail is taken
    // Then: it is that reply's last two lines, oldest first, by lines and not by messages
    #[test]
    fn the_tail_is_the_last_two_lines_not_the_last_two_messages() {
        let cache = cache_with(vec![
            inline(0, "earlier"),
            inline(1, "one\ntwo\n\nthree\nfour\n"),
        ]);
        assert_eq!(lines(&cache), ["three", "four"]);
    }

    // Given: a one-line run and an empty one
    // When: the tails are taken
    // Then: one line, and none, in a state that says nothing is missing
    #[test]
    fn a_short_history_gives_fewer_lines() {
        let cache = cache_with(vec![inline(0, "only")]);
        assert_eq!(lines(&cache), ["only"]);
        let (thread, run) = ids();
        let empty = tail(&Cache::default(), &thread, &run);
        assert!(empty.lines.is_empty());
        assert_eq!(empty.state, State::Ready);
    }

    // Given: a reply held back as a body that is not read yet
    // When: the body arrives
    // Then: first the tail is loading that body (and names it, to be asked for), then it
    //       has the body's last lines
    #[test]
    fn a_body_that_has_not_arrived_is_loading_until_it_arrives() {
        let mut cache = cache_with(vec![inline(0, "before"), body(1, "body-1")]);
        let (thread, run) = ids();
        let waiting = tail(&cache, &thread, &run);
        assert!(waiting.lines.is_empty());
        assert_eq!(
            waiting.state,
            State::Loading(BodyId::new("body-1").unwrap())
        );

        cache.body_read("body-1", "a\nb\nc".to_owned());
        assert_eq!(lines(&cache), ["b", "c"]);
        assert_eq!(tail(&cache, &thread, &run).state, State::Ready);
    }

    #[test]
    fn the_web_tail_uses_bounded_body_admission() {
        use crate::core_client::web_shell::{Layout, WebShell};

        let mut cache = cache_with(vec![body(0, "body-1")]);
        let (thread, run) = ids();
        let mut requested = BTreeSet::new();
        let mut web = WebShell::default();
        let ctx = egui::Context::default();
        let mut draw = |cache: &Cache| {
            let mut effects = Vec::new();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                web.begin_frame(ui.ctx(), Layout::Dock);
                bottom_lines(ui, &mut requested, cache, &thread, &run, &mut effects);
            });
            output.textures_delta.clear();
            effects
        };
        let effects = draw(&cache);
        assert!(matches!(effects.as_slice(), [Effect::ReadWebBodies(ids)]
            if ids.len() == 1 && ids[0].as_str() == "body-1"));
        cache.web_body_queued("body-1".into());
        assert!(draw(&cache).is_empty());
        assert!(requested.is_empty(), "a Web offer isn't an admitted read");
    }

    // Given: a reply being composed after a committed one
    // When: the composed text is committed (the preview is cleared)
    // Then: the preview comes last while it lasts, and the committed text shows once, not
    //       twice
    #[test]
    fn a_composing_preview_comes_last_and_is_not_doubled_by_its_commit() {
        let (thread, run) = ids();
        let mut cache = cache_with(vec![inline(0, "committed")]);
        cache.replace_composing(thread.clone(), run.clone(), Some(preview("typing")));
        assert_eq!(lines(&cache), ["committed", "typing"]);

        cache
            .run_history
            .get_mut("run-1a")
            .unwrap()
            .push(inline(1, "typing"));
        cache.replace_composing(thread, run, None);
        assert_eq!(lines(&cache), ["committed", "typing"]);
    }

    // Given: a run whose history could not be read
    // When: the tail is taken
    // Then: it says so rather than showing nothing
    #[test]
    fn a_history_that_failed_is_said_to_have_failed() {
        let mut cache = cache_with(vec![]);
        cache.run_failed("run-1a");
        let (thread, run) = ids();
        assert_eq!(tail(&cache, &thread, &run).state, State::Failed);
    }

    // Given: a reply being composed in two lines, and a history that could not be read
    // When: the rows of the foot are made
    // Then: they are two at most: the failure takes the room of the older line
    #[test]
    fn a_failure_never_makes_the_foot_three_rows() {
        let (thread, run) = ids();
        let mut cache = cache_with(vec![]);
        cache.replace_composing(thread, run, Some(preview("one\ntwo")));
        cache.run_failed("run-1a");
        let (thread, run) = ids();
        let rows = rows(&tail(&cache, &thread, &run));
        assert_eq!(rows, ["two", "Could not read this run's history"]);
    }

    // Given: a turn boundary after the last reply
    // When: the tail is taken
    // Then: the boundary is not a line
    #[test]
    fn a_turn_boundary_is_not_a_line() {
        let boundary = message(
            1,
            "turn_boundary",
            json!({"type": "inline", "payload": {"text": ""}}),
        );
        let cache = cache_with(vec![inline(0, "reply"), boundary]);
        assert_eq!(lines(&cache), ["reply"]);
    }

    // G8. Given: a message from an agent whose text is not read, after a reply
    // When: the tail is taken
    // Then: the input is one line as its transcript row says it, and its text is not asked for
    #[test]
    fn an_agent_input_is_one_line_and_its_text_is_not_read() {
        let mut input = body(1, "body-1");
        input.role = MessageRole::AgentInput;
        input.agent_input = Some(
            serde_json::from_value(json!({
                "kind": "steering", "sender_run": "run-2", "summary": "Do not edit",
            }))
            .unwrap(),
        );
        let mut cache = cache_with(vec![inline(0, "reply"), input]);
        let lead = json!({
            "id": "run-2", "thread": "t1", "role": "orchestrator", "phase": "running",
            "revision": "1",
        });
        cache
            .runs
            .insert("run-2".into(), serde_json::from_value(lead).unwrap());
        assert_eq!(
            lines(&cache),
            ["reply", "Steering from orchestrator run-2: Do not edit"]
        );
        let (thread, run) = ids();
        assert_eq!(tail(&cache, &thread, &run).state, State::Ready);
    }
}
