//! Actual pre-change lane_list/lane_close specs (descriptions only changed).
//!
//! `lane_list` has three recorded states: A (`predecessor-lane-revision-tools.json`: the
//! description before `request_revision` was mentioned), B (`predecessor-lane-list-closed.json`:
//! right before `include_closed`) and the current C. A -> B is a description-only change, which
//! this file asserts between the two recorded fixtures; B -> C is asserted by
//! `lane_list_closed_schema`. `lane_close` is compared A -> current, schema unchanged.
use super::*;
use providers::ToolSpec;

const CHANGED: [&str; 2] = ["lane_list", "lane_close"];

/// The recorded `lane_list` of A and of B.
fn lane_list_a_and_b() -> (ToolSpec, ToolSpec) {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-revision-tools.json");
    let a: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let a = a.into_iter().find(|t| t.name == "lane_list").unwrap();
    (a, super::lane_list_closed_schema::recorded())
}

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-lane-revision-tools.json");
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|t| old.iter().find(|o| o.name == t.name).unwrap_or(t).clone())
        .collect()
}
pub(super) fn legacy_call() -> ScriptedResponse {
    call("old-lane-list", "lane_list", json!({}))
}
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
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    // A -> B: the two recorded `lane_list` fixtures differ in the description only.
    let (a, b) = lane_list_a_and_b();
    assert_ne!(a.description, b.description);
    assert_eq!(a.input_schema, b.input_schema);
    for name in CHANGED {
        let a = old.iter().find(|t| t.name == name).unwrap();
        let b = new.iter().find(|t| t.name == name).unwrap();
        assert_ne!(a.description, b.description);
        if name == "lane_close" {
            assert_eq!(a.input_schema, b.input_schema);
        } else {
            // The current `lane_list` schema is B's plus `include_closed` (see
            // `lane_list_closed_schema`); here only B's part must be unchanged.
            let mut without = b.input_schema.clone();
            without["properties"]
                .as_object_mut()
                .unwrap()
                .remove("include_closed");
            assert_eq!(a.input_schema, without);
        }
        assert!(b.description.contains("request_revision"));
    }
    // Nothing but those descriptions (and `lane_list`'s one new property) differs: same
    // tools, same order, same schemas.
    let strip = |tools: &[ToolSpec]| {
        tools
            .iter()
            .map(|t| {
                let mut t = t.clone();
                if CHANGED.contains(&t.name.as_str()) {
                    t.description.clear();
                }
                if t.name == "lane_list" {
                    t.input_schema["properties"]
                        .as_object_mut()
                        .unwrap()
                        .remove("include_closed");
                }
                t
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(old), strip(new));
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let prefix = before[history].as_array().unwrap();
    for request in &requests[boundary..] {
        assert_eq!(
            &request[history].as_array().unwrap()[..prefix.len()],
            prefix
        );
        let stable = |v: &Value| {
            let mut v = v.as_object().unwrap().clone();
            v.remove("tools");
            v.remove(history);
            v
        };
        assert_eq!(stable(before), stable(request), "system/settings/affinity");
    }
    // The pre-change call and its result stay in the prefix exactly as they were sent.
    let (arguments, outputs) = if matches!(wire, Wire::ChatCompletions) {
        let call = prefix
            .iter()
            .find_map(|m| {
                m["tool_calls"]
                    .as_array()?
                    .iter()
                    .find(|c| c["id"] == "old-lane-list")
            })
            .unwrap();
        assert_eq!(call["function"]["name"], "lane_list");
        let outputs = prefix
            .iter()
            .filter(|m| m["role"] == "tool" && m["tool_call_id"] == "old-lane-list")
            .map(|m| m["content"].clone())
            .collect::<Vec<_>>();
        (call["function"]["arguments"].clone(), outputs)
    } else {
        let call = prefix
            .iter()
            .find(|m| m["type"] == "function_call" && m["call_id"] == "old-lane-list")
            .unwrap();
        assert_eq!(call["name"], "lane_list");
        let outputs = prefix
            .iter()
            .filter(|m| m["type"] == "function_call_output" && m["call_id"] == "old-lane-list")
            .map(|m| m["output"].clone())
            .collect::<Vec<_>>();
        (call["arguments"].clone(), outputs)
    };
    assert_eq!(
        arguments,
        json!("{}"),
        "arguments are the exact sent string"
    );
    assert_eq!(outputs.len(), 1, "one result for the call");
    for pair in requests[..boundary].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    for pair in requests[boundary..].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(
            pair[0]["tools"], pair[1]["tools"],
            "one tools-only boundary"
        );
    }
}

#[tokio::test]
async fn planned_lane_revisions_description_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::LaneRevisions).await;
        recover_case(
            false,
            true,
            false,
            false,
            wire,
            SchemaCase::LaneRevisionsUnchanged,
        )
        .await;
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::LaneRevisionsUnchanged,
        )
        .await;
    }
}

#[tokio::test]
async fn non_handoff_lane_revisions_description_restart_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff_restart(wire, Case::Revisions).await;
    }
}

/// Which recorded predecessor catalog a non-handoff restart resumes from.
#[derive(Clone, Copy)]
pub(super) enum Case {
    Revisions,
    ListClosed,
    ReminderTools,
    /// The same three tools, joining a root conversation Worker's catalog.
    ReminderToolsWorker,
    ReminderRecurrence,
}

/// Send under the predecessor catalog, stop, resume the same database under the current
/// build and send again: the changed catalog is a one-request tools-only boundary.
pub(super) async fn non_handoff_restart(wire: Wire, case: Case) {
    let worker = matches!(case, Case::ReminderToolsWorker);
    let (role, authority) = if worker {
        (
            Role::Worker,
            RunConfig {
                interactive: true,
                keep_alive: true,
                conversation: true,
                category: Some(config::agent_categories::CategoryId::Conversation.to_string()),
                ..Default::default()
            },
        )
    } else {
        (
            Role::Orchestrator,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
    };
    let legacy = match case {
        Case::Revisions => legacy_call(),
        Case::ListClosed => super::lane_list_closed_schema::legacy_call(),
        Case::ReminderTools => super::reminder_tools_schema::legacy_call(),
        Case::ReminderToolsWorker => super::reminder_tools_schema::worker_legacy_call(),
        Case::ReminderRecurrence => super::reminder_recurrence_schema::legacy_call(),
    };
    let mut h = harness_with_wire(
        wire,
        vec![
            legacy,
            read_response(0),
            text_response("saved"),
            read_response(2),
            text_response("resumed"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("lane-revisions-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        lane_revisions: matches!(case, Case::Revisions),
        lane_list_closed: matches!(case, Case::ListClosed),
        reminder_tools: matches!(case, Case::ReminderTools | Case::ReminderToolsWorker),
        reminder_recurrence: matches!(case, Case::ReminderRecurrence),
        ..Default::default()
    });
    let (old, _model, mut receiver) = process_with_catalog(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Some(predecessor.clone()),
    );
    let run = old
        .delegate_chat(
            "wire-recovery-thread",
            role,
            "Original task".into(),
            authority.clone(),
        )
        .unwrap();
    let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    let successor = predecessor.successor_tools.lock().unwrap().clone();
    let old_catalog = super::nullable_oracle::predecessor(match case {
        Case::Revisions => old_tools(&successor),
        Case::ListClosed => super::lane_list_closed_schema::old_tools(&successor),
        Case::ReminderTools | Case::ReminderToolsWorker => {
            super::reminder_tools_schema::old_tools(&successor)
        }
        Case::ReminderRecurrence => super::reminder_recurrence_schema::old_tools(&successor),
    });
    let (new, _model, mut receiver) =
        process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
    new.resume_chat(run, authority).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Resume with current build".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();
    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == wire.path())
        .map(|r| super::flat_tools_body(r.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 5);
    match case {
        Case::Revisions => assert_transition(wire, &requests, 3, &old_catalog, &successor),
        Case::ListClosed => super::lane_list_closed_schema::assert_transition(
            wire,
            &requests,
            3,
            &old_catalog,
            &successor,
        ),
        Case::ReminderTools | Case::ReminderToolsWorker => {
            super::reminder_tools_schema::assert_transition(
                wire,
                &requests,
                3,
                &old_catalog,
                &successor,
            )
        }
        Case::ReminderRecurrence => super::reminder_recurrence_schema::assert_transition(
            wire,
            &requests,
            3,
            &old_catalog,
            &successor,
        ),
    }
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert!(usage[3].1 < usage[2].0, "changed tools really are cold");
    for (a, b) in [(0, 1), (1, 2), (3, 4)] {
        assert!(usage[b].1 >= usage[a].0);
    }
    assert_eq!(h.mock.remaining_scripts(), 0);
    assert!(
        storage::Database::open(&config)
            .unwrap()
            .restart_transaction("routed-wire")
            .unwrap()
            .is_none()
    );
    h.runtime = new;
}
