//! `schedule_reminder`, `list_reminders` and `cancel_reminder` learned recurring reminders:
//! the same three tools, in the same places, with new arguments and descriptions. A
//! conversation that already ran under the single-time catalog meets a build whose effective
//! catalog differs only by those three definitions: a tools-only, one-request cache boundary
//! on a non-handoff restart (the verified planned handoff is `planned_exec_cache`).
//! `predecessor-reminder-tools.json` holds the three ToolSpecs exactly as `origin/main`
//! 29e8ef9f offered them. Only catalog selection is emulated, as in the other catalog
//! scenarios; request encoding, HTTP, the input-derived cache and recovery are production
//! paths.
use super::lane_revision_description::{Case, non_handoff_restart};
use super::reminder_tools_schema::TOOLS;
use super::*;
use providers::ToolSpec;

const CALL_ID: &str = "single-time-reminder";
const LEGACY_ARGS: &str = r#"{"after":"1h","body":"check the build"}"#;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let old: Vec<ToolSpec> = serde_json::from_slice(
        &std::fs::read(
            std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
                .join("tests/recovery_activation_cache/predecessor-reminder-tools.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        old.iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        TOOLS,
        "the recorded predecessor is exactly the three tools"
    );
    successor
        .iter()
        .map(|tool| {
            old.iter()
                .find(|old| old.name == tool.name)
                .unwrap_or(tool)
                .clone()
        })
        .collect()
}

/// A registration in the only form the previous build knew. It stays valid, so the sent
/// history holds a real call and its result that the new catalog must leave as sent.
pub(super) fn legacy_call() -> ScriptedResponse {
    call(
        CALL_ID,
        "schedule_reminder",
        serde_json::from_str(LEGACY_ARGS).unwrap(),
    )
}

/// The independent wire view of the boundary: only the three definitions differ, every other
/// tool keeps its place and schema, and everything that was sent stays as sent.
pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    let before = &requests[boundary - 1];
    let after = &requests[boundary];
    assert_eq!(before["tools"], wait_schema::wire_tools(wire, old));
    assert_eq!(after["tools"], wait_schema::wire_tools(wire, new));
    assert_eq!(
        old,
        super::nullable_oracle::predecessor(old_tools(new)),
        "the old catalog is the successor's with the recorded single-time definitions"
    );
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);

    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "same tools in the same order");
    for tool in new {
        let before = old.iter().find(|t| t.name == tool.name).unwrap();
        if TOOLS.contains(&tool.name.as_str()) {
            assert_ne!(before.description, tool.description, "{}", tool.name);
            assert_eq!(tool.input_schema["additionalProperties"], false);
        } else {
            assert_eq!(before, tool, "{} changed", tool.name);
        }
    }
    let properties = |tools: &[ToolSpec]| {
        let tool = tools.iter().find(|t| t.name == TOOLS[0]).unwrap();
        tool.input_schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    let (before_arguments, after_arguments) = (properties(old), properties(new));
    for kept in ["after", "due_at", "body"] {
        assert!(
            before_arguments.iter().any(|p| p == kept) && after_arguments.iter().any(|p| p == kept)
        );
    }
    for added in ["repeat", "timezone", "count", "until"] {
        assert!(!before_arguments.iter().any(|p| p == added), "{added}");
        assert!(after_arguments.iter().any(|p| p == added), "{added}");
    }
    // The successor's definitions name no zone and no time of day.
    for tool in new.iter().filter(|t| TOOLS.contains(&t.name.as_str())) {
        let text = format!("{} {}", tool.description, tool.input_schema);
        assert!(!text.contains("Asia/Tokyo"), "{text}");
    }

    let chat = matches!(wire, Wire::ChatCompletions);
    let history = if chat { "messages" } else { "input" };
    let sent = before[history].as_array().unwrap();
    let (arguments, outputs) = if chat {
        let call = sent
            .iter()
            .filter_map(|m| m["tool_calls"].as_array())
            .flatten()
            .find(|c| c["id"] == CALL_ID)
            .unwrap();
        assert_eq!(call["function"]["name"], TOOLS[0]);
        let outputs = sent
            .iter()
            .filter(|m| m["role"] == "tool" && m["tool_call_id"] == CALL_ID)
            .count();
        (call["function"]["arguments"].clone(), outputs)
    } else {
        let call = sent
            .iter()
            .find(|m| m["type"] == "function_call" && m["call_id"] == CALL_ID)
            .unwrap();
        assert_eq!(call["name"], TOOLS[0]);
        let outputs = sent
            .iter()
            .filter(|m| m["type"] == "function_call_output" && m["call_id"] == CALL_ID)
            .count();
        (call["arguments"].clone(), outputs)
    };
    assert_eq!(
        arguments,
        json!(LEGACY_ARGS),
        "the exact sent argument string"
    );
    assert_eq!(outputs, 1, "one result for the call");

    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove(history);
        object
    };
    for request in &requests[boundary..] {
        assert_eq!(&request[history].as_array().unwrap()[..sent.len()], sent);
        assert_eq!(
            stable(request),
            stable(before),
            "system, settings and affinity are not a boundary"
        );
    }
    for pair in requests[..boundary].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    for pair in requests[boundary..].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"], "one boundary only");
    }
}

#[tokio::test]
async fn non_handoff_recurring_reminder_catalog_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff_restart(wire, Case::ReminderRecurrence).await;
    }
}
