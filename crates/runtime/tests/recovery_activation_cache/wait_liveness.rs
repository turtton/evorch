//! Exact wait ToolSpec from main 4a4c7fb6f06719fb72b12b70cd860e3d071b7b60,
//! immediately before implicit-parent liveness and mode-only normalization.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-wait-liveness-tools.json");
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|t| old.iter().find(|o| o.name == t.name).unwrap_or(t).clone())
        .collect()
}
pub(super) fn legacy_call() -> ScriptedResponse {
    call("old-wait", "wait", json!({"run_id":"run-999"}))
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
    let old_wait = old.iter().find(|t| t.name == "wait").unwrap();
    let new_wait = new.iter().find(|t| t.name == "wait").unwrap();
    assert_ne!(old_wait.description, new_wait.description);
    let mut expected = old_wait.clone();
    expected.description = new_wait.description.clone();
    let schema = expected.input_schema.as_object_mut().unwrap();
    schema.remove("oneOf").expect("predecessor exclusivity");
    for property in ["run_id", "run_ids"] {
        expected.input_schema["properties"][property]["description"] =
            new_wait.input_schema["properties"][property]["description"].clone();
    }
    assert_eq!(expected, *new_wait);
    assert_eq!(
        old.iter().filter(|t| t.name != "wait").collect::<Vec<_>>(),
        new.iter().filter(|t| t.name != "wait").collect::<Vec<_>>()
    );
    assert_tools_only_boundary(wire, false, requests, boundary);
}

/// The tool definitions a request carries: top-level `tools`, or for Responses Lite the
/// `additional_tools` item that leads `input`.
pub(super) fn sent_tools(request: &Value, lite: bool) -> &Value {
    if lite {
        assert_eq!(request["input"][0]["type"], "additional_tools");
        assert!(request.get("tools").is_none());
        &request["input"][0]["tools"][0]["tools"]
    } else {
        &request["tools"]
    }
}

/// Everything but the tool definitions is the same across the boundary: sent history,
/// ToolResults, system/settings and cache affinity; and each side reuses its own prefix.
pub(super) fn assert_tools_only_boundary(
    wire: Wire,
    lite: bool,
    requests: &[Value],
    boundary: usize,
) {
    let before = &requests[boundary - 1];
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    // Lite leads `input` with the tool definitions; they are not conversation history.
    let skip = usize::from(lite);
    let prefix = &before[history].as_array().unwrap()[skip..];
    for request in &requests[boundary..] {
        assert_eq!(
            &request[history].as_array().unwrap()[skip..skip + prefix.len()],
            prefix
        );
        let stable = |v: &Value| {
            let mut v = v.as_object().unwrap().clone();
            v.remove("tools");
            v.remove(history);
            v
        };
        assert_eq!(stable(before), stable(request), "system/settings/affinity");
        if lite {
            // The item id is derived from the definitions, so it moves with them.
            let shell = |request: &Value| {
                let mut item = request["input"][0].as_object().unwrap().clone();
                item.remove("tools");
                assert!(
                    item.remove("id")
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .starts_with("at_")
                );
                item
            };
            assert_eq!(shell(before), shell(request), "additional_tools wrapper");
        }
    }
    for pair in requests[..boundary].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    for pair in requests[boundary..].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(
            sent_tools(&pair[0], lite),
            sent_tools(&pair[1], lite),
            "one tools-only boundary"
        );
    }
}

#[tokio::test]
async fn planned_wait_liveness_schema_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::WaitLiveness).await;
        recover_case(
            false,
            true,
            false,
            false,
            wire,
            SchemaCase::WaitLivenessUnchanged,
        )
        .await;
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::WaitLivenessUnchanged,
        )
        .await;
    }
}

/// The wait-related predecessor a restart test starts from.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Predecessor {
    WaitSchema,
    Liveness,
    ChildCompletion,
    /// The `wait` description before evaluation groups became one of its sources.
    EvaluationWait,
    /// The `wait` definition immediately before run_id / run_ids became a union.
    Union,
    /// The catalog before the Codex tool schemas became strict compatible.
    CodexNullable,
}

#[tokio::test]
async fn non_handoff_wait_schema_catalog_restart_keeps_history_and_reuses_prefix() {
    non_handoff_catalog(Predecessor::WaitSchema, false).await;
}

#[tokio::test]
async fn non_handoff_wait_liveness_catalog_restart_keeps_history_and_reuses_prefix() {
    non_handoff_catalog(Predecessor::Liveness, false).await;
}

/// `lite` runs the Codex wire as Responses Lite, whose tool definitions are the leading
/// `additional_tools` item of `input` rather than a top-level `tools`.
pub(super) async fn non_handoff_catalog(predecessor_kind: Predecessor, lite: bool) {
    non_handoff_catalog_with(predecessor_kind, lite, false).await;
}

/// `reasoning` runs the Chat Completions wire only: the first response carries a reasoning, both
/// processes replay it with `preserve`, and the successor must keep sending it.
pub(super) async fn non_handoff_catalog_with(
    predecessor_kind: Predecessor,
    lite: bool,
    reasoning: bool,
) {
    let wires: &[Wire] = if reasoning {
        &[Wire::ChatCompletions]
    } else if lite || predecessor_kind == Predecessor::CodexNullable {
        &[Wire::Codex]
    } else {
        &[Wire::ChatCompletions, Wire::Responses, Wire::Codex]
    };
    for &wire in wires {
        let mut first = if predecessor_kind == Predecessor::WaitSchema {
            call(
                "legacy-wait-reply",
                "wait_reply",
                json!({"message_id":"msg-old", "timeout_ms":0}),
            )
        } else {
            legacy_call()
        };
        if reasoning {
            first = first.with_chat_reasoning([reasoning_replay::THOUGHT]);
        }
        let mut h = harness_with_catalog(
            wire,
            MODEL,
            lite.then(lite_capabilities),
            vec![
                first,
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
        let mut current = settings(&h);
        if reasoning {
            reasoning_replay::record_decisions(&mut current, MODEL);
        }
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("attachment-restart.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        let predecessor = Arc::new(wait_schema::PredecessorCatalog {
            wait_liveness: predecessor_kind == Predecessor::Liveness,
            child_completion: predecessor_kind == Predecessor::ChildCompletion,
            evaluation_wait: predecessor_kind == Predecessor::EvaluationWait,
            wait_union: predecessor_kind == Predecessor::Union,
            codex_nullable: predecessor_kind == Predecessor::CodexNullable,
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
        if reasoning {
            reasoning_replay::assert_affinity(&old, run);
        }
        old.stop(run, runtime::StopScope::SelfOnly).unwrap();
        events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
        old.wait(run).await.unwrap();
        let old_tools = match predecessor_kind {
            Predecessor::WaitSchema => wait_schema::old_tools,
            Predecessor::Liveness => old_tools,
            Predecessor::ChildCompletion => super::child_completion::old_tools,
            Predecessor::EvaluationWait => super::evaluation_wait::old_tools,
            Predecessor::Union => super::wait_union::old_tools,
            Predecessor::CodexNullable => super::codex_nullable_optionals::old_tools,
        };
        let old_catalog = super::nullable_oracle::predecessor(old_tools(
            &predecessor.successor_tools.lock().unwrap(),
        ));
        if reasoning {
            // The conversation the successor loads.
            let saved = storage::Database::open(&config)
                .unwrap()
                .run_context(&run.to_string())
                .unwrap()
                .unwrap()
                .messages_json;
            let saved: Vec<providers::Message> = serde_json::from_str(&saved).unwrap();
            reasoning_replay::assert_block(&saved, MODEL);
        }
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
        if reasoning {
            reasoning_replay::assert_affinity(&new, run);
        }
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
        if reasoning {
            reasoning_replay::assert_sent_across_restart(&requests[2], &requests[3]);
        }
        let new_catalog = predecessor.successor_tools.lock().unwrap().clone();
        match predecessor_kind {
            Predecessor::WaitSchema => {
                wait_schema::assert_transition(wire, &requests, 3, &old_catalog, &new_catalog)
            }
            Predecessor::Liveness => {
                assert_transition(wire, &requests, 3, &old_catalog, &new_catalog);
            }
            Predecessor::ChildCompletion => super::child_completion::assert_transition(
                wire,
                &requests,
                3,
                &old_catalog,
                &new_catalog,
            ),
            Predecessor::EvaluationWait => super::evaluation_wait::assert_transition(
                wire,
                &requests,
                3,
                &old_catalog,
                &new_catalog,
            ),
            Predecessor::Union => super::wait_union::assert_transition(
                wire,
                lite,
                &requests,
                3,
                &old_catalog,
                &new_catalog,
            ),
            Predecessor::CodexNullable => super::codex_nullable_optionals::assert_transition(
                wire,
                lite,
                &requests,
                3,
                &old_catalog,
                &new_catalog,
            ),
        }
        let usage = completed_requests(&events, run);
        assert_eq!(usage.len(), requests.len());
        let diagnoses = support::agent_diagnoses(&events);
        assert_eq!(diagnoses.len(), requests.len());
        for (index, diagnosis) in diagnoses.iter().enumerate().skip(1) {
            let diagnosis = diagnosis.as_ref().expect("diagnosed");
            if index == 3 {
                assert_eq!(diagnosis.outcome, event_bus::CacheInputOutcome::Expected);
                assert_eq!(
                    diagnosis.boundaries,
                    [event_bus::CacheBoundary::RestartTools]
                );
                assert!(diagnosis.unexplained.is_empty());
                assert!(diagnosis.notice().is_none());
            } else {
                assert_eq!(
                    diagnosis.outcome,
                    event_bus::CacheInputOutcome::Stable,
                    "request {index}: {diagnosis:?}"
                );
            }
        }
        assert!(usage[3].1 < usage[2].0, "changed tools really are cold");
        for (a, b) in [(0, 1), (1, 2), (3, 4)] {
            if predecessor_kind == Predecessor::WaitSchema {
                assert_eq!(usage[b].1, usage[a].0);
            } else {
                assert!(usage[b].1 >= usage[a].0);
            }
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
