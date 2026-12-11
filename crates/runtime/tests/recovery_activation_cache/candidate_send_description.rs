//! The `send` of a conversation root outside a lane before it told the root how a Discord
//! candidate is answered (ADR 0049, P5/P6): the spec as the previous build declared it is the
//! current one without the note at the end of its description. Only that description changed;
//! the schema, the order of the tools and every other tool (`send_message` included) are as they
//! were. That build already marked its tools for the Codex projection, so the Codex wire differs
//! by the description alone.
use super::*;
use providers::ToolSpec;

/// Where the note begins in the description of the current build.
const NOTE_START: &str = " A message you were handed as a Discord candidate";

pub(super) fn old_tools(current: &[ToolSpec]) -> Vec<ToolSpec> {
    current
        .iter()
        .map(|tool| {
            let mut tool = tool.clone();
            if tool.name == "send" {
                let (before, _) = tool
                    .description
                    .split_once(NOTE_START)
                    .expect("the current send carries the candidate note");
                tool.description = before.to_owned();
            }
            tool
        })
        .collect()
}

pub(super) fn legacy_call() -> ScriptedResponse {
    call("old-inbox", "inbox", json!({}))
}

/// `tools` as sent on the wire with the description of `send` removed and that tool's description
/// returned: everything else, schema projection included, is left as sent.
fn without_send_description(tools: &Value) -> (Value, String) {
    let mut tools = tools.clone();
    let mut found = None;
    for tool in tools.as_array_mut().unwrap() {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        if function["name"] == "send" {
            found = function
                .as_object_mut()
                .unwrap()
                .remove("description")
                .and_then(|text| text.as_str().map(str::to_owned));
        }
    }
    (tools, found.expect("send is in the sent tools"))
}

pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    assert_eq!(old, old_tools(new));
    let recorded = old;
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    assert!(
        new.iter().any(|tool| tool.name == "send_message"),
        "send_message stays in the catalog beside send"
    );
    for (before, after) in old.iter().zip(new) {
        if before.name != "send" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    let old_send = old.iter().find(|tool| tool.name == "send").unwrap();
    let new_send = new.iter().find(|tool| tool.name == "send").unwrap();
    assert_ne!(old_send.description, new_send.description);
    assert!(new_send.description.starts_with(&old_send.description));
    // Everything but that one description is the previous build's `send`.
    let mut unchanged = new_send.clone();
    unchanged.description = old_send.description.clone();
    assert_eq!(old_send, &unchanged);
    // The tools actually sent before and after the boundary differ in that description only.
    let (sent_before, old_text) = without_send_description(&requests[boundary - 1]["tools"]);
    let (sent_after, new_text) = without_send_description(&requests[boundary]["tools"]);
    assert_eq!(sent_before, sent_after);
    assert_eq!(old_text, old_send.description);
    assert_eq!(new_text, new_send.description);
    super::output_attachment_schema::assert_tools_only(wire, requests, boundary, recorded, new);
}

#[tokio::test]
async fn planned_candidate_send_description_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::CandidateSend).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::CandidateSendUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_candidate_send_description_restart_keeps_history_and_reuses_prefix() {
    super::output_attachment_schema::non_handoff_marked_schema_case_with(
        || wait_schema::PredecessorCatalog {
            candidate_send: true,
            ..Default::default()
        },
        old_tools,
        assert_transition,
    )
    .await;
}

/// The note as the current build ends the description of a root's `send` with; pinned here
/// independently of the production constant.
const NOTE: &str = " A message you were handed as a Discord candidate is answered with kind=\"reply\", reply_to=the candidate ID, run_id=the intake run named in the notice and message=accepted, declined or completed; nothing else is taken. This records the state for the intake: it is not delivered to any agent, so the result is \"recorded\", not a message_id.";

/// A catalog recorded by an earlier build, taken as the current build gives a conversation root
/// its `send` (the note is proven against its own predecessor by this file's transition test).
pub(super) fn take_rewritten(expected: &mut [ToolSpec]) {
    for tool in expected {
        if tool.name == "send" && !tool.description.contains(NOTE_START) {
            tool.description.push_str(NOTE);
        }
    }
}

/// The same on the wire, in the chat (`function.description`) and the flat form alike.
pub(super) fn take_rewritten_wire(expected: &mut Value) {
    let Some(tools) = expected.as_array_mut() else {
        return;
    };
    for tool in tools {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        if function["name"] == "send"
            && let Some(text) = function["description"].as_str()
            && !text.contains(NOTE_START)
        {
            function["description"] = Value::String(format!("{text}{NOTE}"));
        }
    }
}

/// What a root's `send` description becomes after the note, for a wire description held as sent.
pub(super) fn expected_description(name: &str, description: &Value) -> Option<Value> {
    let text = description.as_str()?;
    (name == "send" && !text.contains(NOTE_START)).then(|| Value::String(format!("{text}{NOTE}")))
}
