//! Calls the runtime handles itself bypass ToolExecutor, so it reports their
//! lifecycle to the GUI. Every meta operation is visible except `finish`,
//! whose result is already published as the run's final answer.

use event_bus::{Event, ToolEvent};
use serde_json::Value;
use tools::ToolResult;

use super::LoopState;
use crate::policy::is_meta_op;

/// What the human-facing transcript shows of a question tool's arguments. A group asked by
/// `ask_user` stays with its current responder until it is routed to the user, and the
/// transcript is a human surface, so it carries only how many questions were asked. The
/// provider history keeps the full call.
fn transcript_input(name: &str, input: &Value) -> Value {
    if name != "ask_user" {
        return input.clone();
    }
    let count = input
        .get("questions")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    serde_json::json!({ "questions": count, "shown_in": "Questions once the user is asked" })
}

/// What the human-facing transcript shows of a question listing. The questions a lead or a
/// parent reads here are not the user's until the lead routes them, so the transcript keeps
/// only the fact that the listing was read.
fn transcript_output(name: &str, content: &str) -> String {
    match name {
        "lane_questions" | "subagent_questions" => {
            "Question listing read by the agent. Its questions appear in Questions once they are routed to the user.".to_owned()
        }
        _ => content.to_owned(),
    }
}

/// Whether the runtime reports `name` as an ordinary tool call in the transcript.
pub(super) fn is_visible_op(name: &str) -> bool {
    is_meta_op(name) && name != "finish"
}

impl LoopState {
    pub(super) fn ledger_tool_started(&self, name: &str, id: &str, input: &Value) {
        if is_visible_op(name) {
            self.shared.bus.emit(Event::new(ToolEvent::ToolStarted {
                tool_name: name.into(),
                call_id: id.into(),
                input: Some(transcript_input(name, input)),
                run_id: Some(self.caller_run_id().to_string()),
                parent_call_id: None,
            }));
        }
    }

    pub(in crate::agent_loop) fn ledger_tool_completed(
        &self,
        name: &str,
        id: &str,
        result: &ToolResult,
    ) {
        self.ledger_completed(name, id, result, None);
    }

    pub(in crate::agent_loop) fn ledger_meta_completed(
        &self,
        name: &str,
        id: &str,
        dispatch: &crate::meta::DispatchResult,
    ) {
        self.ledger_completed(name, id, &dispatch.result, dispatch.live_content.as_deref());
    }

    fn ledger_completed(
        &self,
        name: &str,
        id: &str,
        result: &ToolResult,
        live_content: Option<&str>,
    ) {
        if is_visible_op(name) {
            let completion = |result: &ToolResult, content: &str| ToolEvent::ToolCompleted {
                tool_name: name.into(),
                call_id: id.into(),
                is_error: result.is_error,
                output: Some(transcript_output(name, content)),
                detail: result.detail.clone(),
                run_id: Some(self.caller_run_id().to_string()),
                parent_call_id: None,
            };
            let live = Event::new(completion(result, live_content.unwrap_or(&result.content)));
            let mut safe = result.clone();
            safe.redact_for_agent();
            let persisted = completion(&safe, &safe.content).into();
            if live.kind == persisted {
                self.shared.bus.emit(live);
            } else {
                self.shared.bus.emit_with_persistence_copy(live, persisted);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_visible_op, transcript_input, transcript_output};
    use crate::policy::META_OPS;

    #[test]
    fn every_meta_operation_but_finish_is_reported_to_the_transcript() {
        // Given: the full registry of runtime-owned operations.
        // When/Then: only `finish` stays hidden, so new operations default to visible.
        for name in META_OPS {
            assert_eq!(is_visible_op(name), *name != "finish", "{name}");
        }
        for name in [
            "delegate",
            "send_message",
            "handoff_to_lane",
            "plan_update",
            "get_goal",
        ] {
            assert!(is_visible_op(name), "{name}");
        }
        assert!(!is_visible_op("task_claim"));
        assert!(!is_visible_op("read"), "executor tools report themselves");
    }

    #[test]
    fn the_transcript_never_carries_question_bodies_before_they_are_routed() {
        let ask = serde_json::json!({"title":"secret title","questions":[{"heading":"h","body":"secret body","options":["secret option"]}]});
        let shown = transcript_input("ask_user", &ask).to_string();
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("\"questions\":1"));
        for tool in ["lane_questions", "subagent_questions"] {
            assert!(!transcript_output(tool, "secret body").contains("secret"));
        }
        assert_eq!(transcript_output("delegate", "kept"), "kept");
        assert_eq!(transcript_input("delegate", &ask), ask);
    }
}
