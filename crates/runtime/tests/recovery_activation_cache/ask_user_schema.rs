//! The predecessor fixture is the ask_user ToolSpec from b0742d8d.
use super::*;
use providers::ToolSpec;

const CALL_ID: &str = "legacy-single-question";
const LEGACY_ARGS: &str = r#"{"blocking":false,"options":["A","B"],"title":"Which scope?"}"#;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let old: ToolSpec = serde_json::from_str(include_str!(
        "../../fixtures/predecessor-ask-user-tool.json"
    ))
    .unwrap();
    successor
        .iter()
        .map(|tool| {
            if tool.name == old.name {
                old.clone()
            } else {
                tool.clone()
            }
        })
        .collect()
}

pub(super) fn legacy_call() -> ScriptedResponse {
    // The catalog wrapper advertises the old spec, but dispatch uses the new
    // handler. Its rejection is a real ToolResult that must survive the restart.
    call(
        CALL_ID,
        "ask_user",
        serde_json::from_str(LEGACY_ARGS).unwrap(),
    )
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
    assert_eq!(old.len(), new.len());
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    assert!(new.iter().any(|tool| tool.name == "ask_user"));
    for (old, new) in old.iter().zip(new) {
        assert_eq!(old.name, new.name, "tool order");
        if old.name == "ask_user" {
            assert_ne!(old.description, new.description);
            assert_ne!(old.input_schema, new.input_schema);
            assert_eq!(old.description_overridden, new.description_overridden);
        } else {
            assert_eq!(old, new);
        }
    }

    let chat = matches!(wire, Wire::ChatCompletions);
    let history = if chat { "messages" } else { "input" };
    let prefix = before[history].as_array().unwrap();
    if chat {
        let call = prefix
            .iter()
            .filter_map(|m| m["tool_calls"].as_array())
            .flatten()
            .find(|c| c["id"] == CALL_ID)
            .unwrap();
        assert_eq!(call["function"]["name"], "ask_user");
        assert_eq!(call["function"]["arguments"], LEGACY_ARGS);
        let result = prefix
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == CALL_ID)
            .unwrap();
        assert!(
            result["content"].to_string().contains("required property"),
            "{result}"
        );
    } else {
        let call = prefix
            .iter()
            .find(|m| m["type"] == "function_call" && m["call_id"] == CALL_ID)
            .unwrap();
        assert_eq!(call["name"], "ask_user");
        assert_eq!(call["arguments"], LEGACY_ARGS);
        let result = prefix
            .iter()
            .find(|m| m["type"] == "function_call_output" && m["call_id"] == CALL_ID)
            .unwrap();
        assert!(
            result["output"].to_string().contains("required property"),
            "{result}"
        );
    }
    for request in &requests[boundary..] {
        // Exact wire entries include the original argument and result strings.
        assert_eq!(
            &request[history].as_array().unwrap()[..prefix.len()],
            prefix
        );
        assert_eq!(request["tools"], after["tools"]);
        let stable = |v: &Value| {
            let mut v = v.as_object().unwrap().clone();
            v.remove("tools");
            v.remove(history);
            v
        };
        assert_eq!(stable(before), stable(request), "system/settings/affinity");
    }
    for pair in requests[..boundary]
        .windows(2)
        .chain(requests[boundary..].windows(2))
    {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
}

#[tokio::test]
async fn planned_ask_user_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::AskUser).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::AskUserUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn non_handoff_ask_user_catalog_restart_keeps_history_and_reuses_prefix() {
    for (wire, changed) in [Wire::ChatCompletions, Wire::Responses, Wire::Codex]
        .into_iter()
        .flat_map(|wire| [(wire, true), (wire, false)])
    {
        let mut h = harness_with_wire(
            wire,
            vec![
                legacy_call(),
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
            db_path: h._directory.path().join("ask-user-restart.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        let predecessor = Arc::new(wait_schema::PredecessorCatalog {
            ask_user: changed,
            ..Default::default()
        });
        let (old, _model, mut receiver) = process_with_catalog(
            &h,
            &current,
            &db,
            &config,
            Arc::new(BulkRead),
            changed.then(|| predecessor.clone()),
        );
        let run = old
            .delegate_chat(
                "wire-recovery-thread",
                Role::Orchestrator,
                "Original task".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
        old.stop(run, runtime::StopScope::SelfOnly).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
        old.wait(run).await.unwrap();
        let successor_tools = predecessor.successor_tools.lock().unwrap().clone();
        let (new, _model, mut receiver) =
            process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
        new.resume_chat(
            run,
            RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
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
            .map(|r| r.body)
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 5);
        if changed {
            assert_transition(
                wire,
                &requests,
                3,
                &super::nullable_oracle::predecessor(old_tools(&successor_tools)),
                &successor_tools,
            );
        } else {
            for pair in requests.windows(2) {
                assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
                assert_eq!(pair[0]["tools"], pair[1]["tools"]);
            }
        }
        let usage = completed_requests(&events, run);
        assert_eq!(usage.len(), requests.len());
        if changed {
            assert!(usage[3].1 < usage[2].0, "changed tools really are cold");
        } else {
            assert_eq!(
                usage[3].1, usage[2].0,
                "unchanged catalog reuses the prefix"
            );
        }
        for (a, b) in [(0, 1), (1, 2), (3, 4)] {
            assert_eq!(usage[b].1, usage[a].0);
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
}
