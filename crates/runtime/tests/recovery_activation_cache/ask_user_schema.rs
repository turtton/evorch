//! The predecessor fixture holds the eight ToolSpecs the question-group change rewrote
//! (ask_user, the subagent and lane answer/forward/listing tools, lane_open), exactly as
//! `origin/main` 29e8ef9f returned them (see predecessor-question-group-tools.md).
use super::*;
use providers::ToolSpec;

const CALL_ID: &str = "legacy-batch-question";
/// The arguments the predecessor catalog taught the model: a title on every question.
const LEGACY_ARGS: &str =
    r#"{"questions":[{"blocking":false,"options":["A","B"],"title":"Which scope?"}]}"#;

/// The tools whose spec the change rewrote, in the catalog's order.
pub(super) const CHANGED: [&str; 8] = [
    "lane_open",
    "lane_questions",
    "lane_answer",
    "lane_forward_question",
    "ask_user",
    "user_answers",
    "subagent_questions",
    "answer_subagent_question",
];

/// For the tests of older predecessors: the tools the question-group change rewrote are
/// replaced in `expected` by the successor's, since only `assert_transition` here tells them
/// from the build that change followed.
pub(super) fn take_rewritten(expected: &mut [ToolSpec], successor: &[ToolSpec]) {
    for tool in expected
        .iter_mut()
        .filter(|t| CHANGED.contains(&t.name.as_str()))
    {
        *tool = successor
            .iter()
            .find(|s| s.name == tool.name)
            .unwrap()
            .clone();
    }
}

/// The same for the tools as sent: each rewritten tool of `expected` becomes the one `sent` has.
pub(super) fn take_rewritten_wire(expected: &mut Value, sent: &Value) {
    let name = |tool: &Value| {
        tool["name"]
            .as_str()
            .or_else(|| tool["function"]["name"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    for tool in expected.as_array_mut().unwrap() {
        if CHANGED.contains(&name(tool).as_str()) {
            *tool = sent
                .as_array()
                .unwrap()
                .iter()
                .find(|s| name(s) == name(tool))
                .unwrap()
                .clone();
        }
    }
}

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let old: Vec<ToolSpec> =
        serde_json::from_str(include_str!("predecessor-question-group-tools.json")).unwrap();
    assert_eq!(
        old.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        CHANGED
    );
    successor
        .iter()
        .map(|tool| {
            old.iter()
                .find(|o| o.name == tool.name)
                .unwrap_or(tool)
                .clone()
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
    // The catalog under test is the effective one of a lane lead or of a lane root: it
    // carries every rewritten tool of that role, so none escapes the check.
    let lane_root = new.iter().any(|tool| tool.name == "lane_forward_question");
    let own: &[&str] = if lane_root {
        &["lane_forward_question"]
    } else {
        &["lane_open", "lane_questions", "lane_answer"]
    };
    for name in own.iter().copied().chain([
        "ask_user",
        "user_answers",
        "subagent_questions",
        "answer_subagent_question",
    ]) {
        assert!(
            new.iter().any(|tool| tool.name == name),
            "{name} is not in the catalog"
        );
    }
    for (old, new) in old.iter().zip(new) {
        assert_eq!(old.name, new.name, "tool order");
        if CHANGED.contains(&old.name.as_str()) {
            assert_ne!(old.description, new.description, "{}", old.name);
            assert_eq!(old.description_overridden, new.description_overridden);
            // The input of these four changed shape; the others only got new words.
            let reshaped = [
                "ask_user",
                "answer_subagent_question",
                "lane_answer",
                "lane_forward_question",
            ];
            assert_eq!(
                old.input_schema != new.input_schema,
                reshaped.contains(&old.name.as_str()),
                "{}",
                old.name
            );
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
        recover_case(false, true, true, false, wire, SchemaCase::AskUserLaneRoot).await;
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::AskUserLaneRootUnchanged,
            )
            .await;
        }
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
    for (wire, changed, lane_root) in [Wire::ChatCompletions, Wire::Responses, Wire::Codex]
        .into_iter()
        .flat_map(|wire| {
            [(true, false), (false, false), (true, true), (false, true)]
                .map(|(changed, lane_root)| (wire, changed, lane_root))
        })
    {
        let lane_scope = lane_root.then_some(event_bus::LaneScope::Lane);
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
                    lane_scope,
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
                lane_scope,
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
