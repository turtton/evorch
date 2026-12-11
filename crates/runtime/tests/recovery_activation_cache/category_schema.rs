//! Actual pre-change `delegate` ToolSpec (Worker categories `deep` / `high-reasoning`, no Advisor
//! categories; now `wide` / `focused` and `requirements` / `optimization`). The stored legacy call names
//! a retired category: the current handler refuses it with the valid choices, which proves the
//! sent arguments and the error result survive byte-for-byte in the prefix, not any alias.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-category-tools.json");
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|t| old.iter().find(|o| o.name == t.name).unwrap_or(t).clone())
        .collect()
}
pub(super) fn legacy_args() -> Value {
    json!({"target":{"role":"worker","category":"deep"},
        "prompt":"delegated before the category change"})
}
pub(super) fn legacy_call() -> ScriptedResponse {
    call("old-delegate", "delegate", legacy_args())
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
    let before_delegate = old.iter().find(|t| t.name == "delegate").unwrap();
    let after_delegate = new.iter().find(|t| t.name == "delegate").unwrap();
    assert_ne!(before_delegate.input_schema, after_delegate.input_schema);
    // Each role's branch of the target schema, read independently of the registry.
    let categories = |tool: &ToolSpec, role: &str| {
        let branch = tool.input_schema["properties"]["target"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|branch| branch["properties"]["role"]["const"] == role)
            .unwrap()
            .clone();
        branch["properties"]
            .get("category")
            .map(|c| c["enum"].clone())
    };
    assert_eq!(
        categories(before_delegate, "worker"),
        Some(json!([
            "quick",
            "deep",
            "high-reasoning",
            "visual",
            "writing",
            "research"
        ]))
    );
    assert_eq!(
        categories(after_delegate, "worker"),
        Some(json!([
            "quick",
            "wide",
            "focused",
            "module-fix",
            "visual",
            "writing",
            "research"
        ]))
    );
    for role in ["advisor", "oracle"] {
        assert_eq!(categories(before_delegate, role), None);
        assert_eq!(
            categories(after_delegate, role),
            Some(json!(["requirements", "optimization"]))
        );
    }
    assert_eq!(
        categories(before_delegate, "reviewer"),
        categories(after_delegate, "reviewer")
    );
    // Nothing but delegate differs: same tools, same order, same definitions.
    let without_delegate = |tools: &[ToolSpec]| {
        tools
            .iter()
            .filter(|t| t.name != "delegate")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(without_delegate(old), without_delegate(new));
    assert_eq!(
        old.iter().position(|t| t.name == "delegate"),
        new.iter().position(|t| t.name == "delegate")
    );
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
    let sent = legacy_args().to_string();
    let (arguments, outputs) = if matches!(wire, Wire::ChatCompletions) {
        let call = prefix
            .iter()
            .find_map(|m| {
                m["tool_calls"]
                    .as_array()?
                    .iter()
                    .find(|c| c["id"] == "old-delegate")
            })
            .unwrap();
        assert_eq!(call["function"]["name"], "delegate");
        let outputs = prefix
            .iter()
            .filter(|m| m["role"] == "tool" && m["tool_call_id"] == "old-delegate")
            .map(|m| m["content"].clone())
            .collect::<Vec<_>>();
        (call["function"]["arguments"].clone(), outputs)
    } else {
        let call = prefix
            .iter()
            .find(|m| m["type"] == "function_call" && m["call_id"] == "old-delegate")
            .unwrap();
        assert_eq!(call["name"], "delegate");
        let outputs = prefix
            .iter()
            .filter(|m| m["type"] == "function_call_output" && m["call_id"] == "old-delegate")
            .map(|m| m["output"].clone())
            .collect::<Vec<_>>();
        (call["arguments"].clone(), outputs)
    };
    assert_eq!(
        arguments,
        json!(sent),
        "arguments are the exact sent string"
    );
    assert_eq!(outputs.len(), 1, "one result for the call");
    // The refusal names the current choices; the retired name is not read as another category.
    let refusal = outputs[0].to_string();
    assert!(
        refusal.contains("Valid target.category for target.role=worker: quick, wide, focused"),
        "{refusal}"
    );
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
async fn planned_category_schema_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        // The same build cannot claim a schema change: refused before any HTTP request.
        recover_case(false, true, false, false, wire, SchemaCase::Categories).await;
        recover_case(false, true, true, false, wire, SchemaCase::Categories).await;
        recover_case(
            false,
            true,
            false,
            false,
            wire,
            SchemaCase::CategoriesUnchanged,
        )
        .await;
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::CategoriesUnchanged,
        )
        .await;
    }
}

#[tokio::test]
async fn non_handoff_category_catalog_restart_keeps_history_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        let mut h = harness_with_wire(
            wire,
            vec![
                legacy_call(),
                read_response(0),
                text_response("saved"),
                read_response(2),
                text_response("resumed"),
                text_response("control"),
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
            db_path: h._directory.path().join("category-restart.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        let predecessor = Arc::new(wait_schema::PredecessorCatalog {
            categories: true,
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
        let old_catalog = super::nullable_oracle::predecessor(old_tools(
            &predecessor.successor_tools.lock().unwrap(),
        ));
        let (new, _model, mut receiver) =
            successor_process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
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
            .map(|r| super::flat_tools_body(r.body))
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 5);
        assert_system_kept(&requests);
        assert_transition(
            wire,
            &requests,
            3,
            &old_catalog,
            &predecessor.successor_tools.lock().unwrap(),
        );
        let usage = completed_requests(&events, run);
        assert_eq!(usage.len(), requests.len());
        assert!(usage[3].1 < usage[2].0, "changed tools really are cold");
        for (a, b) in [(0, 1), (1, 2), (3, 4)] {
            assert!(usage[b].1 >= usage[a].0);
        }
        // Control: a run the successor build starts itself does carry the successor's system
        // text, so the absence above is the restored run keeping what was sent, not a catalog
        // that never took effect.
        let control = new
            .delegate_chat(
                "control-thread",
                Role::Orchestrator,
                "Control task".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        through_phase(&mut receiver, control, AgentRunPhase::Waiting).await;
        let sent = h
            .mock
            .recorded_requests()
            .into_iter()
            .filter(|r| r.path == wire.path())
            .map(|r| r.body.to_string())
            .collect::<Vec<_>>();
        let control_request = sent.last().unwrap();
        assert!(control_request.contains(SUCCESSOR_BASELINE));
        assert!(!control_request.contains(CONTRACT_BASELINE));
        new.cancel(control).unwrap();
        new.wait(control).await.unwrap();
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
