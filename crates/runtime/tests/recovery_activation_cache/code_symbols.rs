//! Adding `code_symbols` to the catalog is a tools-only, one-request cache boundary.
//!
//! Planned handoff: the predecessor catalog is the successor's real catalog without the
//! tool, captured as the effective and the build-owned catalog of the old build.
//! Non-handoff restart: the old process never registered the tool and the new one
//! registers the real `CodeSymbols`, so the call it makes after the restart runs.
//! Request encoding, HTTP, the input-derived cache, checkpoints, handoff evidence and
//! recovery activation stay production paths.
use super::*;
use providers::ToolSpec;

const NAME: &str = "code_symbols";
const SOURCE: &str = "pub struct Finder;\nimpl Finder {\n    pub fn find_me(&self) {}\n}\npub fn find_me_free() {}\n";

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    successor
        .iter()
        .filter(|tool| tool.name != NAME)
        .cloned()
        .collect()
}

/// A call to a tool both builds have, whose result the successor must keep as sent.
pub(super) fn sent_call() -> ScriptedResponse {
    call("old-read", "read", json!({"index": 3}))
}

fn definition_name(definition: &Value) -> &str {
    definition["name"]
        .as_str()
        .or_else(|| definition["function"]["name"].as_str())
        .unwrap()
}

/// The definition the provider must receive, projected independently of the encoder.
fn expected_definition(wire: Wire) -> Value {
    let tool = tools::CodeSymbols::default();
    let (description, schema) = (tool.description(), tool.schema());
    assert!(description.starts_with("Rust only: "), "{description}");
    assert_eq!(schema["required"], json!(["path"]));
    match wire {
        Wire::ChatCompletions => json!({"type":"function", "function":{
            "name":NAME, "description":description, "parameters":schema}}),
        Wire::Responses => json!({"type":"function", "name":NAME,
            "description":description, "parameters":schema, "strict":false}),
        Wire::Codex => json!({"type":"function", "name":NAME,
            "description":description, "parameters":super::nullable_oracle::project(&schema)}),
    }
}

/// The sent tool list gains exactly one entry, `code_symbols`, at its place in name order,
/// and every other entry keeps its definition and relative order.
fn assert_added_once(wire: Wire, lite: bool, before: &Value, after: &Value, kept: Option<&Value>) {
    let (before, after) = (
        wait_liveness::sent_tools(before, lite).as_array().unwrap(),
        wait_liveness::sent_tools(after, lite).as_array().unwrap(),
    );
    assert!(before.iter().all(|tool| definition_name(tool) != NAME));
    let position = after
        .iter()
        .position(|tool| definition_name(tool) == NAME)
        .expect("code_symbols must reach the wire");
    assert_eq!(
        after
            .iter()
            .filter(|tool| definition_name(tool) == NAME)
            .count(),
        1
    );
    let mut without = after.clone();
    let added = without.remove(position);
    // Across a build change the other definitions are those of the old catalog as the current
    // build sends them; within one build they are exactly what was sent before.
    let kept = kept.map_or(before, |kept| kept.as_array().unwrap());
    assert_eq!(&without, kept, "no other definition or order changes");
    assert!(
        position == 0 || definition_name(&after[position - 1]) < NAME,
        "wire order is by name"
    );
    assert!(position + 1 == after.len() || NAME < definition_name(&after[position + 1]));
    if lite {
        let expected = expected_definition(Wire::Codex);
        assert_eq!(added["description"], expected["description"]);
        assert_eq!(added["parameters"], expected["parameters"]);
    } else {
        assert_eq!(added, expected_definition(wire));
    }
}

/// The output the provider was sent for `call_id`.
fn tool_output(wire: Wire, request: &Value, call_id: &str) -> String {
    let history = if matches!(wire, Wire::ChatCompletions) {
        request["messages"].as_array().unwrap()
    } else {
        request["input"].as_array().unwrap()
    };
    history
        .iter()
        .find_map(|item| match wire {
            Wire::ChatCompletions if item["role"] == "tool" && item["tool_call_id"] == call_id => {
                item["content"].as_str()
            }
            Wire::Responses | Wire::Codex
                if item["type"] == "function_call_output" && item["call_id"] == call_id =>
            {
                item["output"].as_str()
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {call_id} in {history:?}"))
        .to_owned()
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
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    assert_eq!(new.iter().filter(|tool| tool.name == NAME).count(), 1);
    assert_eq!(before["tools"], wait_schema::wire_tools(wire, old));
    assert_eq!(after["tools"], wait_schema::wire_tools(wire, new));
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    assert_added_once(
        wire,
        false,
        before,
        after,
        Some(&wait_schema::wire_tools(wire, old)),
    );
    assert!(tool_output(wire, after, "old-read").contains("result-3: 日本語とASCII"));
    wait_liveness::assert_tools_only_boundary(wire, false, requests, boundary);
}

#[tokio::test]
async fn planned_code_symbols_boundary_keeps_history_and_reuses_the_new_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        // The same build cannot change its catalog; only a different build carries the boundary.
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::CodeSymbols,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn planned_unchanged_code_symbols_catalog_is_not_a_boundary() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        for different_build in [false, true] {
            recover_case(
                false,
                true,
                different_build,
                false,
                wire,
                SchemaCase::CodeSymbolsUnchanged,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn ordinary_turns_with_code_symbols_keep_the_definition_and_cached_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let h = harness_with_wire(
            wire,
            vec![text_response("first"), text_response("second")],
            1_000_000,
            Arc::new(BulkRead),
            vec![Arc::new(tools::CodeSymbols::default())],
            None,
            0.9,
            |_| {},
        );
        let current = settings(&h);
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("ordinary.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        let (runtime, _, mut receiver) = process_with_tools_and_catalog(
            &h,
            &current,
            &db,
            &config,
            Arc::new(BulkRead),
            vec![Arc::new(tools::CodeSymbols::default())],
            None,
        );
        let run = runtime
            .delegate_chat(
                "ordinary-code-symbols",
                Role::Orchestrator,
                "Keep the catalog".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
        runtime.send_message(run, "Next turn".into()).unwrap();
        through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
        runtime.cancel(run).unwrap();
        runtime.wait(run).await.unwrap();

        let requests = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == wire.path())
            .map(|request| super::flat_tools_body(request.body))
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 2);
        let sent = requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| definition_name(tool) == NAME)
            .expect("the registered tool reaches the wire");
        assert_eq!(sent, &expected_definition(wire));
        assert_eq!(requests[1]["tools"], requests[0]["tools"]);
        assert_append_only(wire.protocol(), &requests[0], &requests[1]).unwrap();
        assert_eq!(
            requests[1]["prompt_cache_key"], requests[0]["prompt_cache_key"],
            "ordinary turns keep cache affinity"
        );
        assert_eq!(h.mock.remaining_scripts(), 0);
    }
}

#[tokio::test]
async fn non_handoff_restart_onto_a_build_with_code_symbols_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff(wire, false).await;
    }
}

// Given: a Responses Lite profile whose tool definitions lead `input` as additional_tools
// When: the process restarts onto the build that has code_symbols
// Then: only that entry is added inside additional_tools, once; sent history, ToolResults
// and affinity are unchanged, and the next requests reuse the new prefix
#[tokio::test]
async fn non_handoff_restart_with_code_symbols_on_responses_lite_changes_additional_tools_once() {
    non_handoff(Wire::Codex, true).await;
}

async fn non_handoff(wire: Wire, lite: bool) {
    let sources = tempfile::tempdir().unwrap();
    std::fs::write(sources.path().join("lib.rs"), SOURCE).unwrap();
    let mut h = harness_with_catalog(
        wire,
        MODEL,
        lite.then(lite_capabilities),
        vec![
            read_response(0),
            text_response("saved"),
            call(
                "code-symbols-1",
                NAME,
                json!({"path": sources.path(), "name": "find_me"}),
            ),
            text_response("found"),
            text_response("reuse"),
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
        db_path: h._directory.path().join("code-symbols-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let (old, _model, mut receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        Vec::new(),
        None,
    );
    let run = old
        .delegate_chat(
            "code-symbols-restart",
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

    let (new, _model, mut receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &db,
        &config,
        Arc::new(BulkRead),
        vec![Arc::new(tools::CodeSymbols::default())],
        None,
    );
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
    new.send_message(run, "Find the declaration".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Verify prefix reuse".into()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 5);
    let boundary = 2;
    assert_added_once(
        wire,
        lite,
        &requests[boundary - 1],
        &requests[boundary],
        None,
    );
    wait_liveness::assert_tools_only_boundary(wire, lite, &requests, boundary);
    assert!(tool_output(wire, &requests[boundary], "call-0").contains("result-0: 日本語とASCII"));

    // The real tool ran on the new build and its result is what the provider was sent.
    let output: Value =
        serde_json::from_str(&tool_output(wire, &requests[3], "code-symbols-1")).unwrap();
    assert_eq!(
        output["items"],
        json!([{"end":3, "kind":"method", "name":"find_me", "parent_line":2,
            "path":"lib.rs", "start":3}])
    );
    assert_eq!(output["complete"], true);
    assert_eq!(output["scanned_files"], 1);

    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert!(
        usage[boundary].1 < usage[boundary - 1].0,
        "the added tool is a one-request cold boundary"
    );
    assert_eq!(usage[1].1, usage[0].0);
    assert_eq!(usage[3].1, usage[2].0);
    assert_eq!(usage[4].1, usage[3].0);
    assert_eq!(h.mock.remaining_scripts(), 0);
    assert!(
        storage::Database::open(&config)
            .unwrap()
            .restart_transaction("routed-wire")
            .unwrap()
            .is_none(),
        "a non-handoff restart records no planned restart"
    );
    h.runtime = new;
}
