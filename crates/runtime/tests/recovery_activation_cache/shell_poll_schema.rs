//! The shell tool gained poll's `max_wait_ms`. The build that sent the exact
//! predecessor shell definition (predecessor-shell-poll-tools.json, dumped from
//! main 5eec5458 before this change) restarts into the current build: the next
//! request is a one-request tools-only boundary, history, settings and cache
//! affinity stay as sent, and the request after it reuses the new prefix.
//! Only catalog selection is emulated, as in the other schema scenarios.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    predecessor(successor, "predecessor-shell-poll-tools.json")
}

/// The shell definition main sent just before a start's wait could end for input.
pub(super) fn old_wake_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    predecessor(successor, "predecessor-shell-wake-tools.json")
}

fn predecessor(successor: &[ToolSpec], file: &str) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache")
        .join(file);
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|t| old.iter().find(|o| o.name == t.name).unwrap_or(t).clone())
        .collect()
}

pub(super) fn legacy_call() -> ScriptedResponse {
    call(
        "old-shell-poll",
        "shell",
        json!({"action":"poll", "job_id":"job-999"}),
    )
}

pub(super) fn shell() -> Arc<dyn Tool> {
    Arc::new(tools::Shell::new(Arc::new(
        sandbox::DirectSandbox::new_unchecked(),
    )))
}

/// The shell entry as the provider received it, whatever the wire shape.
fn shell_definition(request: &Value) -> &Value {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "shell" || tool["function"]["name"] == "shell")
        .expect("shell must be in the catalog")
}

fn parameters(definition: &Value) -> &Value {
    if definition["parameters"].is_null() {
        &definition["function"]["parameters"]
    } else {
        &definition["parameters"]
    }
}

/// The wire itself: the predecessor request carries no max_wait_ms, the
/// successor's carries it, and nothing else in the catalog changed.
pub(super) fn assert_transition(requests: &[Value], boundary: usize) {
    let (before, after) = (&requests[boundary - 1], &requests[boundary]);
    let before_definition = shell_definition(before);
    let after_definition = shell_definition(after);
    assert!(
        !before_definition.to_string().contains("max_wait_ms"),
        "the recorded predecessor request must carry the old shell definition"
    );
    assert_eq!(
        parameters(after_definition)["properties"]["max_wait_ms"]["minimum"],
        100
    );
    assert_ne!(before_definition, after_definition);
    // The catalog is as the predecessor sent it, except that the current build sends every
    // tool of it in the strict-compatible form on Codex.
    let mut expected_tools = super::nullable_oracle::sent_now_all(before["tools"].clone());
    let before_now = super::nullable_oracle::sent_now(before_definition.clone());
    *expected_tools
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|tool| **tool == before_now)
        .unwrap() = after_definition.clone();
    assert_eq!(
        after["tools"], expected_tools,
        "only shell's definition changes"
    );
}

/// The wire itself: the predecessor request describes input only as ending a
/// poll, the successor's says a start wait ends too, only the shell texts differ
/// and the rest of the catalog and every parameter's presence stay as sent.
pub(super) fn assert_wake_transition(requests: &[Value], boundary: usize) {
    let (before, after) = (&requests[boundary - 1], &requests[boundary]);
    let before_definition = shell_definition(before);
    let after_definition = shell_definition(after);
    let ends_start = "ends a start or poll wait early";
    assert!(!before_definition.to_string().contains(ends_start));
    assert!(after_definition.to_string().contains(ends_start));
    // Apart from the tool description and the `yield_ms` description, the whole
    // definition (every other parameter, bound and default) is as it was sent.
    let neutral = |definition: &Value| {
        let mut definition = definition.clone();
        let holder = if definition["description"].is_null() {
            &mut definition["function"]
        } else {
            &mut definition
        };
        holder["description"] = Value::Null;
        let parameters = if holder["parameters"].is_null() {
            &mut holder["function"]["parameters"]
        } else {
            &mut holder["parameters"]
        };
        parameters["properties"]["yield_ms"]["description"] = Value::Null;
        definition
    };
    let before_now = super::nullable_oracle::sent_now(before_definition.clone());
    assert_eq!(neutral(&before_now), neutral(after_definition));
    let (before_parameters, after_parameters) =
        (parameters(before_definition), parameters(after_definition));
    assert_ne!(
        before_parameters["properties"]["yield_ms"]["description"],
        after_parameters["properties"]["yield_ms"]["description"]
    );
    // The catalog is as the predecessor sent it, except that the current build sends every
    // tool of it in the strict-compatible form on Codex.
    let mut expected_tools = super::nullable_oracle::sent_now_all(before["tools"].clone());
    let before_now = super::nullable_oracle::sent_now(before_definition.clone());
    *expected_tools
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|tool| **tool == before_now)
        .unwrap() = after_definition.clone();
    assert_eq!(
        after["tools"], expected_tools,
        "only shell's definition changes"
    );
}

#[tokio::test]
async fn non_handoff_shell_poll_schema_change_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff(wire, false).await;
    }
}

async fn non_handoff(wire: Wire, wake: bool) {
    let h = harness_with_wire(
        wire,
        vec![
            legacy_call(),
            read_response(0),
            text_response("saved"),
            read_response(1),
            text_response("resumed"),
            text_response("reuse"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        vec![shell()],
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("shell-poll-schema.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        shell_poll: !wake,
        shell_wake: wake,
        ..Default::default()
    });
    let (old, _, mut old_receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        vec![shell()],
        Some(predecessor),
    );
    let run = old
        .delegate_chat(
            "shell-poll-schema",
            Role::Worker,
            "Keep the original tool result".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut old_receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut old_receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    super::super::plan_cache::age_record(&config, run);

    let (new, _, mut receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        vec![shell()],
        None,
    );
    new.resume_chat(
        run,
        RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    )
    .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    for message in ["Continue after the catalog update", "Verify prefix reuse"] {
        new.send_message(run, message.into()).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    }
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 6);
    let boundary = 3;
    let before = &requests[boundary - 1];

    if wake {
        assert_wake_transition(&requests, boundary);
    } else {
        assert_transition(&requests, boundary);
    }

    // Sent history, ToolResults, system, settings and affinity are untouched.
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let sent = before[history].as_array().unwrap();
    assert!(
        sent.iter()
            .any(|item| item.to_string().contains("result-0")),
        "the recorded prefix contains the original tool result"
    );
    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove(history);
        object
    };
    for request in &requests[boundary..] {
        assert_eq!(&request[history].as_array().unwrap()[..sent.len()], sent);
        assert_eq!(stable(before), stable(request), "system/settings/affinity");
    }
    for pair in requests[..boundary].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
    }
    // Exactly one boundary: every later request keeps the successor's tools.
    for pair in requests[boundary..].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(
            pair[0]["tools"], pair[1]["tools"],
            "one tools-only boundary"
        );
    }

    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert!(
        usage[boundary].1 < usage[boundary - 1].0,
        "the changed shell definition is a one-request cold boundary"
    );
    for index in [boundary + 1, boundary + 2] {
        assert!(
            usage[index].1 >= usage[index - 1].0,
            "the new prefix is reused after the boundary"
        );
    }
    assert_eq!(h.mock.remaining_scripts(), 0);
}

#[tokio::test]
async fn planned_shell_poll_schema_boundary_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::ShellPoll).await;
    }
}

#[tokio::test]
async fn non_handoff_shell_wake_description_change_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff(wire, true).await;
    }
}

#[tokio::test]
async fn planned_shell_wake_description_boundary_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::ShellWake).await;
    }
}
