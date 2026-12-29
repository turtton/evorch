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

/// The eight tools as the question-group change defines them, written down in
/// `successor-question-group-tools.json` and not read back from the build under test:
/// `assert_transition` pins the current catalog to this definition, and the tests of older
/// predecessors take it as the expectation for these tools, so a later edit to any of their
/// words or schemas fails them instead of being copied into the expectation.
pub(super) fn fixed_successor() -> Vec<ToolSpec> {
    let fixed: Vec<ToolSpec> =
        serde_json::from_str(include_str!("successor-question-group-tools.json")).unwrap();
    assert_eq!(
        fixed.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        CHANGED
    );
    fixed
}

/// [`fixed_successor`] as the current build has it: `ask_user` gained `refs` and `supersedes`
/// since, and its definition is the written one of that change.
pub(super) fn fixed_current() -> Vec<ToolSpec> {
    fixed_successor()
        .into_iter()
        .map(|tool| {
            if tool.name == "ask_user" {
                super::nullable_oracle::expected(super::ask_user_refs::fixture::successor_unmarked())
            } else {
                tool
            }
        })
        .collect()
}

/// For the tests of older predecessors: each tool the question-group change rewrote is
/// replaced in `expected` by the fixed definition, marked as the independent Codex oracle
/// says the current build marks it.
pub(super) fn take_rewritten(expected: &mut [ToolSpec]) {
    let fixed = fixed_current();
    for tool in expected
        .iter_mut()
        .filter(|t| CHANGED.contains(&t.name.as_str()))
    {
        let rewritten = fixed.iter().find(|f| f.name == tool.name).unwrap().clone();
        *tool = super::nullable_oracle::expected(rewritten);
    }
    super::evaluation_wait::take_rewritten(expected);
}

/// The same for the tools as sent on `wire`: each rewritten tool of `expected` becomes the
/// fixed definition in that wire's form (the Codex projection by the independent oracle).
pub(super) fn take_rewritten_wire(wire: Wire, expected: &mut Value) {
    let name = |tool: &Value| {
        tool["name"]
            .as_str()
            .or_else(|| tool["function"]["name"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let fixed = super::nullable_oracle::expected_all(&fixed_current());
    let in_wire = wait_schema::wire_tools(wire, &fixed);
    for tool in expected.as_array_mut().unwrap() {
        if CHANGED.contains(&name(tool).as_str()) {
            *tool = in_wire
                .as_array()
                .unwrap()
                .iter()
                .find(|f| name(f) == name(tool))
                .unwrap()
                .clone();
        }
    }
    super::evaluation_wait::take_rewritten_wire(wire, expected);
}

/// What a tool the change rewrote looks like by its fixed definition, as `(description,
/// parameters)` after the Codex projection: for the tests that compare words and schemas
/// one tool at a time.
pub(super) fn fixed_words(name: &str) -> Option<(String, Value)> {
    fixed_current()
        .into_iter()
        .find(|tool| tool.name == name)
        .map(|tool| {
            let parameters = super::nullable_oracle::project(&tool.input_schema);
            (tool.description, parameters)
        })
}

/// For a catalog digest taken before the question-group change: each rewritten tool of `tools`
/// (as sent on `wire`) is put back to the predecessor's fixed definition, so the digest of the
/// result is the old one exactly when nothing else changed. Returns the tools as the build
/// under test must have sent them by the fixed successor definition, to be compared with `tools`.
pub(super) fn put_back_predecessor_wire(wire: Wire, tools: &mut Value) -> Value {
    let mut pinned = tools.clone();
    take_rewritten_wire(wire, &mut pinned);
    let name = |tool: &Value| {
        tool["name"]
            .as_str()
            .or_else(|| tool["function"]["name"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let old: Vec<ToolSpec> =
        serde_json::from_str(include_str!("predecessor-question-group-tools.json")).unwrap();
    let in_wire = wait_schema::wire_tools(wire, &old);
    for tool in tools.as_array_mut().unwrap() {
        if CHANGED.contains(&name(tool).as_str()) {
            *tool = in_wire
                .as_array()
                .unwrap()
                .iter()
                .find(|f| name(f) == name(tool))
                .unwrap()
                .clone();
        }
    }
    super::evaluation_wait::put_back_wire(wire, tools);
    pinned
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
    // The build under test has exactly the fixed definition of every rewritten tool.
    for fixed in fixed_current() {
        if let Some(built) = new.iter().find(|tool| tool.name == fixed.name) {
            assert_eq!(built, &fixed, "{} is not its fixed definition", fixed.name);
        }
    }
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
            .map(|r| super::flat_tools_body(r.body))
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
