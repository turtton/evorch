//! Actual pre-change delegate/run_output specs, not a reduced successor schema.
use super::*;
use providers::ToolSpec;

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let path = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("tests/recovery_activation_cache/predecessor-output-attachment-tools.json");
    let old: Vec<ToolSpec> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    successor
        .iter()
        .map(|t| old.iter().find(|o| o.name == t.name).unwrap_or(t).clone())
        .collect()
}
pub(super) fn legacy_call() -> ScriptedResponse {
    call("old-output-read", "run_output", json!({"run_id":"run-999"}))
}
pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    assert_eq!(old, super::nullable_oracle::predecessor(old_tools(new)));
    let recorded = old;
    // Only the expectation carries the mark the current build gives these tools.
    let old = &super::nullable_oracle::expected_all(old);
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new));
    for name in ["delegate", "run_output"] {
        let a = old.iter().find(|t| t.name == name).unwrap();
        let b = new.iter().find(|t| t.name == name).unwrap();
        assert_ne!(a.description, b.description);
        if name == "delegate" {
            assert!(
                a.input_schema["properties"]
                    .get("output_attachments")
                    .is_none()
            );
            assert_eq!(
                b.input_schema["properties"]["output_attachments"]["maxItems"],
                4
            );
        } else {
            assert_eq!(a.input_schema, b.input_schema);
        }
    }
    assert_tools_only(wire, requests, boundary, recorded, new);
}

pub(super) fn assert_tools_only(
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
async fn planned_output_attachment_schema_boundary_and_unchanged_build_reuse() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::OutputAttachments,
        )
        .await;
        recover_case(
            false,
            true,
            false,
            false,
            wire,
            SchemaCase::OutputAttachmentsUnchanged,
        )
        .await;
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::OutputAttachmentsUnchanged,
        )
        .await;
    }
}

#[tokio::test]
async fn non_handoff_output_attachment_catalog_restart_keeps_history_and_reuses_prefix() {
    non_handoff_schema_case(false).await;
}

pub(super) async fn non_handoff_schema_case(review_of: bool) {
    if review_of {
        non_handoff_schema_case_with(
            || wait_schema::PredecessorCatalog {
                review_of: true,
                ..Default::default()
            },
            super::review_of_schema::old_tools,
            super::review_of_schema::assert_transition,
        )
        .await;
    } else {
        non_handoff_schema_case_with(
            || wait_schema::PredecessorCatalog {
                output_attachments: true,
                ..Default::default()
            },
            old_tools,
            assert_transition,
        )
        .await;
    }
}

/// A non-handoff restart onto a build whose delegate schema changed: one tools-only boundary,
/// and the next request reuses the new prefix.
pub(super) async fn non_handoff_schema_case_with(
    predecessor_catalog: fn() -> wait_schema::PredecessorCatalog,
    before: fn(&[ToolSpec]) -> Vec<ToolSpec>,
    verify: fn(Wire, &[Value], usize, &[ToolSpec], &[ToolSpec]),
) {
    non_handoff_catalog_case(predecessor_catalog, before, verify, false).await;
}

/// The same for a predecessor that already carried the Codex mark: `before` is taken as the
/// catalog the old build sent, marks included, instead of being stripped of them.
pub(super) async fn non_handoff_marked_schema_case_with(
    predecessor_catalog: fn() -> wait_schema::PredecessorCatalog,
    before: fn(&[ToolSpec]) -> Vec<ToolSpec>,
    verify: fn(Wire, &[Value], usize, &[ToolSpec], &[ToolSpec]),
) {
    non_handoff_catalog_case(predecessor_catalog, before, verify, true).await;
}

async fn non_handoff_catalog_case(
    predecessor_catalog: fn() -> wait_schema::PredecessorCatalog,
    before: fn(&[ToolSpec]) -> Vec<ToolSpec>,
    verify: fn(Wire, &[Value], usize, &[ToolSpec], &[ToolSpec]),
    keep_mark: bool,
) {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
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
            db_path: h._directory.path().join("attachment-restart.db"),
            ..Default::default()
        };
        let db = storage::Storage::open(config.clone()).unwrap();
        let predecessor = Arc::new(predecessor_catalog());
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
        let old_catalog = before(&predecessor.successor_tools.lock().unwrap());
        let old_catalog = if keep_mark {
            old_catalog
        } else {
            super::nullable_oracle::predecessor(old_catalog)
        };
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
            .map(|r| super::flat_tools_body(r.body))
            .collect::<Vec<_>>();
        assert_eq!(requests.len(), 5);
        verify(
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
