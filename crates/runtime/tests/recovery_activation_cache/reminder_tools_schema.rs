//! `schedule_reminder`, `list_reminders` and `cancel_reminder` joined the root Orchestrator's
//! catalog as three new tools, always together and in this order. A conversation that
//! already ran under the previous build meets a build whose effective catalog differs only
//! by those three: a tools-only, one-request cache boundary on a non-handoff restart (the
//! verified planned handoff is `planned_exec_cache`). The predecessor catalog is the
//! successor's with exactly these tools removed; only catalog selection is emulated, as in
//! the other catalog scenarios. Request encoding, HTTP, the input-derived cache and recovery
//! are production paths.
use super::lane_revision_description::{Case, non_handoff_restart};
use super::*;
use providers::ToolSpec;

pub(super) const TOOLS: [&str; 3] = ["schedule_reminder", "list_reminders", "cancel_reminder"];
const CALL_ID: &str = "before-the-reminder-tools";

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    successor
        .iter()
        .filter(|tool| !TOOLS.contains(&tool.name.as_str()))
        .cloned()
        .collect()
}

/// A call every build before this one could make, so the sent history holds a call and
/// its result that the new catalog must leave exactly as sent.
pub(super) fn legacy_call() -> ScriptedResponse {
    call(CALL_ID, "lane_list", json!({}))
}

/// The same, for a root Worker, which has no lane tools: a call and result that every build
/// before this one could make with an empty argument string.
pub(super) fn worker_legacy_call() -> ScriptedResponse {
    call(CALL_ID, "get_goal", json!({}))
}

/// The independent wire view of the boundary: each side carries its own build's
/// definitions, the new side has the three tools added in one fixed run, and everything that
/// was sent stays as sent.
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
        "the old catalog is the successor's without the three tools"
    );
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);

    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    let (old_names, new_names) = (names(old), names(new));
    assert!(
        old_names.iter().all(|name| !TOOLS.contains(&name.as_str())),
        "the previous build never offered them"
    );
    let at = new_names
        .iter()
        .position(|name| name == TOOLS[0])
        .expect("the new build offers schedule_reminder");
    assert_eq!(new_names[at..at + 3], TOOLS, "one run, fixed order");
    let mut without = new_names.clone();
    without.drain(at..at + 3);
    assert_eq!(old_names, without, "every other tool keeps its place");
    for tool in new {
        if !TOOLS.contains(&tool.name.as_str()) {
            assert!(old.contains(tool), "{} changed", tool.name);
        }
    }
    for tool in new.iter().filter(|t| TOOLS.contains(&t.name.as_str())) {
        assert_eq!(tool.input_schema["additionalProperties"], false);
    }

    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let sent = before[history].as_array().unwrap();
    // The call made before the change and its result are in the prefix as they were sent.
    let (arguments, outputs) = if matches!(wire, Wire::ChatCompletions) {
        let call = sent
            .iter()
            .find_map(|m| {
                m["tool_calls"]
                    .as_array()?
                    .iter()
                    .find(|c| c["id"] == CALL_ID)
            })
            .unwrap();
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
        let outputs = sent
            .iter()
            .filter(|m| m["type"] == "function_call_output" && m["call_id"] == CALL_ID)
            .count();
        (call["arguments"].clone(), outputs)
    };
    assert_eq!(arguments, json!("{}"), "the exact sent argument string");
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
async fn non_handoff_reminder_tools_addition_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff_restart(wire, Case::ReminderTools).await;
    }
}

/// A root conversation Worker gains the same three tools in the same one boundary.
#[tokio::test]
async fn non_handoff_reminder_tools_addition_for_a_root_worker_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff_restart(wire, Case::ReminderToolsWorker).await;
    }
}

/// A recorded predecessor request has none of the three tools. Insert the successor's own
/// definitions (taken from `actual`; the wire lists tools by name) at the same
/// places so that the rest of the recorded catalog is compared as recorded.
pub(super) fn add_to_recorded(wire: Wire, recorded_tools: &mut Value, actual_tools: &Value) {
    let name = |tool: &Value| {
        if matches!(wire, Wire::ChatCompletions) {
            tool["function"]["name"].clone()
        } else {
            tool["name"].clone()
        }
    };
    let actual = actual_tools.as_array().unwrap();
    let at: Vec<usize> = actual
        .iter()
        .enumerate()
        .filter(|(_, tool)| TOOLS.iter().any(|t| name(tool) == *t))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        at.len(),
        TOOLS.len(),
        "the successor offers the three tools"
    );
    let recorded = recorded_tools.as_array_mut().unwrap();
    for i in at {
        recorded.insert(i, actual[i].clone());
    }
}
