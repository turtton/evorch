//! Apply-patch's Responses definition is a custom grammar tool, not its JSON
//! ToolSpec. Restart boundaries must compare what was actually sent.
use super::*;
use apply_patch::tool_contract::{JSON_DESCRIPTION, LARK_GRAMMAR, NAME};
use config::EditToolConfig;
use providers::ToolSpec;

const OLD_WIRE_DESCRIPTION: &str = "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.";
pub(super) const OVERRIDE_DESCRIPTION: &str = "Updated freeform patch instructions.";

pub(super) fn configure(config: &mut Config) {
    for provider in config.providers.values_mut() {
        provider.edit_tool = Some(EditToolConfig::ApplyPatch);
        provider.models[0].edit_tool = Some(EditToolConfig::ApplyPatch);
    }
    for profile in config.providers.keys().cloned().collect::<Vec<_>>() {
        config
            .model_tool_descriptions
            .entry(profile)
            .or_default()
            .entry(MODEL.into())
            .or_default()
            .insert(NAME.into(), OVERRIDE_DESCRIPTION.into());
    }
}

pub(super) fn predecessor_tool_description(overridden: bool) -> &'static str {
    if overridden {
        OVERRIDE_DESCRIPTION
    } else {
        JSON_DESCRIPTION
    }
}

pub(super) fn configure_default(config: &mut Config) {
    for provider in config.providers.values_mut() {
        provider.edit_tool = Some(EditToolConfig::ApplyPatch);
        provider.models[0].edit_tool = Some(EditToolConfig::ApplyPatch);
    }
}

pub(super) fn legacy_call() -> ScriptedResponse {
    ScriptedResponse::custom_tool_call(
        "response-legacy-patch",
        MODEL,
        0,
        "legacy-patch-call",
        NAME,
        ["not a patch"],
    )
}

fn custom_definition(request: &Value) -> Value {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == NAME)
        .cloned()
        .expect("apply_patch must be included in the Responses catalog")
}

fn expected_definition(description: &str) -> Value {
    json!({
        "type": "custom",
        "name": NAME,
        "description": description,
        "format": {
            "type": "grammar",
            "syntax": "lark",
            "definition": LARK_GRAMMAR
        }
    })
}

pub(super) fn wire_tools(wire: Wire, tools: &[ToolSpec]) -> Value {
    let mut projected = wait_schema::wire_tools(wire, tools);
    if !matches!(wire, Wire::Responses | Wire::Codex) {
        return projected;
    }
    for (tool, wire_tool) in tools.iter().zip(projected.as_array_mut().unwrap()) {
        if tool.name == NAME && tool.input_schema == apply_patch::tool_contract::json_schema() {
            let description = if tool.description_overridden {
                tool.description.as_str()
            } else {
                OLD_WIRE_DESCRIPTION
            };
            *wire_tool = expected_definition(description);
        }
    }
    projected
}

pub(super) fn assert_transition(requests: &[Value], boundary: usize) {
    let before = &requests[boundary - 1];
    let after = &requests[boundary];
    assert_eq!(
        custom_definition(before),
        expected_definition(OLD_WIRE_DESCRIPTION),
        "the recorded predecessor request must contain the original custom tool"
    );
    assert_eq!(
        custom_definition(after),
        expected_definition(OVERRIDE_DESCRIPTION),
        "the new custom tool text must reach the wire"
    );
    let mut expected_tools = super::nullable_oracle::sent_now_all(before["tools"].clone());
    let patch = expected_tools
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|tool| tool["name"] == NAME)
        .unwrap();
    *patch = expected_definition(OVERRIDE_DESCRIPTION);
    assert_eq!(
        after["tools"], expected_tools,
        "only the apply_patch wire definition changes"
    );
}

pub(super) fn assert_unchanged(wire: Wire, requests: &[Value], boundary: usize) {
    let before = &requests[boundary - 1];
    let after = &requests[boundary];
    let expected = expected_definition(OLD_WIRE_DESCRIPTION);
    assert_eq!(
        custom_definition(before),
        expected,
        "the predecessor must contain the legacy freeform definition"
    );
    assert_eq!(
        custom_definition(after),
        expected,
        "the unchanged successor must retain the legacy freeform definition"
    );
    if matches!(wire, Wire::Codex) {
        // The apply_patch definition is the one it was; the rest is sent in the form of this
        // build, which is what makes the handoff a boundary on Codex.
        assert_eq!(
            after["tools"],
            super::nullable_oracle::sent_now_all(before["tools"].clone()),
            "only the strict-compatible Codex schemas change"
        );
    } else {
        assert_eq!(
            after["tools"], before["tools"],
            "the unchanged handoff must not create a tool-schema boundary"
        );
    }
}

#[tokio::test]
async fn default_apply_patch_keeps_the_wire_definition_and_cached_prefix() {
    for wire in [Wire::Responses, Wire::Codex] {
        let h = harness_with_wire(
            wire,
            vec![text_response("first"), text_response("second")],
            1_000_000,
            Arc::new(BulkRead),
            vec![Arc::new(tools::ApplyPatch::new())],
            None,
            0.9,
            configure_default,
        );
        let mut current = settings(&h);
        configure_default(&mut current);
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("default-apply-patch.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let tools = vec![Arc::new(tools::ApplyPatch::new()) as Arc<dyn Tool>];
        let (runtime, _, mut receiver) = process_with_tools_and_catalog(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(BulkRead),
            tools,
            None,
        );
        let run = runtime
            .delegate_chat(
                "default-apply-patch",
                Role::Worker,
                "Keep the default apply_patch definition".into(),
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
        runtime
            .send_message(run, "Continue with the default tool".into())
            .unwrap();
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
        assert_eq!(
            custom_definition(&requests[0]),
            expected_definition(OLD_WIRE_DESCRIPTION),
            "default settings retain the historical freeform description"
        );
        assert_eq!(requests[1]["tools"], requests[0]["tools"]);
        assert_append_only(wire.protocol(), &requests[0], &requests[1]).unwrap();
        assert_eq!(
            requests[1]["prompt_cache_key"], requests[0]["prompt_cache_key"],
            "ordinary default-description turns keep cache affinity"
        );
        assert_eq!(h.mock.remaining_scripts(), 0);
    }
}

#[tokio::test]
async fn planned_apply_patch_description_boundary_keeps_history_and_reuses_prefix() {
    for wire in [Wire::Responses, Wire::Codex] {
        super::recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::ApplyPatchDescription,
        )
        .await;
    }
}

#[tokio::test]
async fn planned_default_apply_patch_description_keeps_history_and_reuses_prefix_without_boundary()
{
    for wire in [Wire::Responses, Wire::Codex] {
        super::recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::ApplyPatchDescriptionUnchanged,
        )
        .await;
    }
}

#[tokio::test]
async fn non_handoff_apply_patch_description_change_keeps_history_and_reuses_prefix() {
    for wire in [Wire::Responses, Wire::Codex] {
        non_handoff(wire, true).await;
    }
}

#[tokio::test]
async fn non_handoff_default_apply_patch_keeps_the_legacy_definition_and_reuses_prefix() {
    for wire in [Wire::Responses, Wire::Codex] {
        non_handoff(wire, false).await;
    }
}

/// `overridden`: whether the model has its own `apply_patch` description. Without it the legacy
/// freeform definition must reach the wire unchanged after the restart.
async fn non_handoff(wire: Wire, overridden: bool) {
    let configure: fn(&mut Config) = if overridden {
        configure
    } else {
        configure_default
    };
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
        vec![Arc::new(tools::ApplyPatch::new())],
        None,
        0.9,
        configure,
    );
    let mut current = settings(&h);
    configure(&mut current);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("apply-patch-description.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        apply_patch_description: true,
        apply_patch_description_override: overridden,
        ..Default::default()
    });
    let tools = vec![Arc::new(tools::ApplyPatch::new()) as Arc<dyn Tool>];
    let (old, _, mut old_receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        Some(predecessor.clone()),
    );
    let run = old
        .delegate_chat(
            "apply-patch-description",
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
    let mut old_events = through_phase(&mut old_receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    old_events.extend(through_phase(&mut old_receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    super::super::plan_cache::age_record(&config, run);

    let (new, _, mut receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools,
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
    let mut new_events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
    new.send_message(run, "Continue after the catalog update".into())
        .unwrap();
    new_events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Continue to verify prefix reuse".into())
        .unwrap();
    new_events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();
    let mut events = old_events;
    events.extend(new_events);

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 6);
    if overridden {
        assert_transition(&requests, 3);
    } else {
        assert_unchanged(wire, &requests, 3);
    }

    let old_input = &requests[2]["input"];
    let new_input = &requests[3]["input"];
    assert!(
        old_input.to_string().contains("result-0: 日本語とASCII"),
        "the recorded prefix contains the original tool result"
    );
    assert_eq!(
        &new_input.as_array().unwrap()[..old_input.as_array().unwrap().len()],
        old_input.as_array().unwrap(),
        "the catalog change must not rewrite sent history"
    );
    assert_eq!(
        requests[3]["prompt_cache_key"], requests[2]["prompt_cache_key"],
        "the tools-only boundary preserves cache affinity"
    );
    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove("input");
        object
    };
    assert_eq!(stable(&requests[2]), stable(&requests[3]));

    for index in [4, 5] {
        assert_eq!(requests[index]["tools"], requests[3]["tools"]);
        assert_append_only(wire.protocol(), &requests[index - 1], &requests[index]).unwrap();
        assert_eq!(
            requests[index]["prompt_cache_key"],
            requests[3]["prompt_cache_key"]
        );
    }
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    if !overridden && matches!(wire, Wire::Responses) {
        assert_eq!(
            usage[3].1, usage[2].0,
            "unchanged tools reuse the request sent before the restart"
        );
    } else {
        // On Codex the other tool schemas changed, even with the default description.
        assert!(
            usage[3].1 < usage[2].0,
            "the changed tools are a one-request cold boundary"
        );
    }
    assert_eq!(usage[4].1, usage[3].0);
    assert_eq!(usage[5].1, usage[4].0);
    assert_eq!(h.mock.remaining_scripts(), 0);
}
