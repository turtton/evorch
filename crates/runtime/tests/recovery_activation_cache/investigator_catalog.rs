//! Dropping the common tools from Explorer and WebResearcher is a tools-only, one-request
//! cache boundary for a conversation that was sent with them, and a fresh run starts without.
//!
//! The predecessor catalog is the successor's real catalog plus the eight withheld common
//! definitions, copied unchanged from a real Orchestrator request of the same build.
//! Only catalog selection is emulated: request encoding, HTTP, the input-derived cache,
//! checkpoints and recovery stay production paths.
use super::*;
use providers::ToolSpec;
use std::sync::Mutex;

/// The common tools Explorer and WebResearcher no longer receive (`ask_user` stays).
pub(super) const COMMON: [&str; 8] = [
    "working_note_write",
    "working_note_read",
    "history_read",
    "thread_search",
    "thread_grep",
    "thread_read",
    "user_answers",
    "wait",
];

/// Only an Orchestrator request carries `wait`: it is the donor of the full catalog, in the
/// compiled order. Any other request is an investigator's, which the predecessor sent with the
/// common tools added at their catalog places, plus `finish` when `unnamed` asks for one
/// removal no role grant explains.
pub(super) fn old_tools(
    successor: &[ToolSpec],
    donor: &Mutex<Vec<ToolSpec>>,
    unnamed: bool,
) -> Vec<ToolSpec> {
    let mut donor = donor.lock().unwrap();
    if successor.iter().any(|tool| tool.name == "wait") {
        *donor = successor.to_vec();
        return successor.to_vec();
    }
    assert!(!donor.is_empty(), "the donor request comes first");
    let old: Vec<ToolSpec> = donor
        .iter()
        .filter(|tool| {
            COMMON.contains(&tool.name.as_str())
                || (unnamed && tool.name == "finish")
                || successor.iter().any(|kept| kept.name == tool.name)
        })
        .map(|tool| {
            successor
                .iter()
                .find(|kept| kept.name == tool.name)
                .unwrap_or(tool)
                .clone()
        })
        .collect();
    assert_eq!(
        old.len(),
        successor.len() + COMMON.len() + usize::from(unnamed),
        "every investigator tool and the added ones are in the donor catalog"
    );
    old
}

pub(super) fn donor_common(donor: &Mutex<Vec<ToolSpec>>) -> Vec<ToolSpec> {
    donor
        .lock()
        .unwrap()
        .iter()
        .filter(|tool| COMMON.contains(&tool.name.as_str()))
        .cloned()
        .collect()
}

pub(super) fn names(tools: &Value, lite: bool) -> Vec<String> {
    tools_of(tools, lite)
        .iter()
        .map(|tool| definition_name(tool).to_owned())
        .collect()
}

pub(super) fn definition_name(tool: &Value) -> &str {
    tool["name"]
        .as_str()
        .or_else(|| tool["function"]["name"].as_str())
        .unwrap()
}

pub(super) fn tools_of(request: &Value, lite: bool) -> &Vec<Value> {
    wait_liveness::sent_tools(request, lite).as_array().unwrap()
}

#[tokio::test]
async fn non_handoff_restart_drops_the_common_tools_of_explorer_and_web_researcher_once() {
    for role in [Role::Explorer, Role::WebResearcher] {
        for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
            non_handoff(role, wire, false).await;
        }
    }
}

// Given: a Responses Lite profile whose tool definitions lead `input` as additional_tools
// When: the process restarts onto the build whose Explorer lacks the common tools
// Then: only those entries leave additional_tools, once; sent history, ToolResults and
// affinity are unchanged, and the next requests reuse the new prefix
#[tokio::test]
async fn non_handoff_restart_drops_the_common_tools_on_responses_lite() {
    non_handoff(Role::Explorer, Wire::Codex, true).await;
}

async fn non_handoff(role: Role, wire: Wire, lite: bool) {
    let mut h = harness_with_catalog(
        wire,
        MODEL,
        lite.then(lite_capabilities),
        vec![
            text_response("donor"),
            read_response(0),
            text_response("saved"),
            text_response("resumed"),
            text_response("reuse"),
            text_response("fresh"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    for key in ["explorer", "web_researcher"] {
        let route = current.routing.routes["worker"].clone();
        current.routing.routes.insert(key.into(), route);
    }
    let current = current;
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("investigator-restart.db"),
        ..Default::default()
    };
    let db = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        investigator_common_tools: true,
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
    let chat = || RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let donor = old
        .delegate_chat(
            "investigator-donor",
            Role::Orchestrator,
            "Donor".into(),
            chat(),
        )
        .unwrap();
    through_phase(&mut receiver, donor, AgentRunPhase::Waiting).await;
    old.cancel(donor).unwrap();
    old.wait(donor).await.unwrap();

    let run = old
        .delegate_chat("investigator-restart", role, "Original task".into(), chat())
        .unwrap();
    let mut events = through_phase(&mut receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    let new_catalog = predecessor.successor_tools.lock().unwrap().clone();

    let (new, _model, mut receiver) =
        process_with_read(&h, &current, &db, &config, Arc::new(BulkRead));
    new.resume_chat(run, chat()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Resume with current build".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Verify prefix reuse".into()).unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let fresh = new
        .delegate_chat("investigator-fresh", role, "Fresh task".into(), chat())
        .unwrap();
    through_phase(&mut receiver, fresh, AgentRunPhase::Waiting).await;
    new.cancel(fresh).unwrap();
    new.wait(fresh).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 6);
    // The donor Orchestrator really carried the common tools; they are what the old build sent.
    let donor_names = names(&requests[0], lite);
    assert!(
        COMMON
            .iter()
            .all(|name| donor_names.contains(&(*name).into()))
    );

    // The restored conversation: [read call, saved] sent with the common tools, then the
    // resumed turn without them.
    let conversation = &requests[1..5];
    let boundary = 2;
    let old_names = names(&conversation[boundary - 1], lite);
    let new_names = names(&conversation[boundary], lite);
    assert!(
        COMMON
            .iter()
            .all(|name| old_names.contains(&(*name).into()))
    );
    assert!(
        COMMON
            .iter()
            .all(|name| !new_names.contains(&(*name).into()))
    );
    let expected: Vec<_> = old_names
        .iter()
        .filter(|name| !COMMON.contains(&name.as_str()))
        .cloned()
        .collect();
    assert_eq!(new_names, expected, "nothing else changes, order included");
    let without_removed: Vec<Value> = tools_of(&conversation[boundary - 1], lite)
        .iter()
        .filter(|tool| !COMMON.contains(&definition_name(tool)))
        .cloned()
        .collect();
    assert_eq!(
        *tools_of(&conversation[boundary], lite),
        without_removed,
        "the sent definitions lose the removed entries and nothing else, on Lite too"
    );
    let old_catalog: Vec<ToolSpec> = new_catalog
        .iter()
        .cloned()
        .chain(donor_common(&predecessor.donor))
        .collect();
    assert_eq!(old_catalog.len(), new_catalog.len() + COMMON.len());
    if !lite {
        assert_eq!(
            conversation[boundary - 1]["tools"],
            wait_schema::wire_tools(wire, &old_catalog)
        );
        assert_eq!(
            conversation[boundary]["tools"],
            wait_schema::wire_tools(wire, &new_catalog)
        );
    }
    wait_liveness::assert_tools_only_boundary(wire, lite, conversation, boundary);
    assert!(
        conversation[boundary][if matches!(wire, Wire::ChatCompletions) {
            "messages"
        } else {
            "input"
        }]
        .to_string()
        .contains("result-0: 日本語とASCII")
    );

    // A run created by this build never sees them and keeps one catalog afterwards.
    let fresh_names = names(&requests[5], lite);
    assert_eq!(fresh_names, new_names);
    assert_eq!(
        wait_liveness::sent_tools(&requests[5], lite),
        wait_liveness::sent_tools(&conversation[boundary], lite)
    );

    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), conversation.len());
    assert!(
        usage[boundary].1 < usage[boundary - 1].0,
        "the removed tools are a one-request cold boundary"
    );
    assert_eq!(usage[1].1, usage[0].0);
    assert_eq!(usage[3].1, usage[2].0);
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

#[tokio::test]
async fn planned_handoff_removes_the_withheld_common_tools_once_for_investigators() {
    for role in [Role::Explorer, Role::WebResearcher] {
        for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
            planned(role, wire, Planned::DifferentBuild).await;
        }
    }
}

#[tokio::test]
async fn planned_handoff_rejects_the_role_grant_change_from_the_same_build() {
    for role in [Role::Explorer, Role::WebResearcher] {
        planned(role, Wire::ChatCompletions, Planned::SameBuild).await;
    }
}

#[tokio::test]
async fn planned_handoff_rejects_a_removal_the_role_grant_does_not_explain() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        planned(Role::Explorer, wire, Planned::UnnamedRemoval).await;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Planned {
    /// The successor is another build whose role grant withholds the common tools.
    DifferentBuild,
    /// The same build cannot have changed a role grant, so the change is unexplained.
    SameBuild,
    /// The predecessor also sent `finish`, which no role grant explains.
    UnnamedRemoval,
}

// Given: an Explorer or WebResearcher conversation sent with the common tools, sealed by a
//        planned handoff whose successor is another build with an identical compiled catalog
// When: the successor compares the saved and its own tools through the production
//       prepare_restart_tool_evidence / consume_restart_tool_boundary entry points
// Then: exactly the withheld tools leave the first request after the handoff, once; sent history,
//       the ToolResult and the affinity key are unchanged and the next turn reuses the new prefix
async fn planned(role: Role, wire: Wire, case: Planned) {
    use storage::recovery::restart::RestartMutation;
    let h = harness_with_wire(
        wire,
        vec![
            text_response("donor"),
            read_response(0),
            text_response("parked"),
            text_response("resumed"),
            text_response("next turn"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let request_bodies = || {
        h.mock
            .recorded_requests()
            .into_iter()
            .filter(|request| request.path == wire.path())
            .map(|request| super::flat_tools_body(request.body))
            .collect::<Vec<_>>()
    };
    let mut current = settings(&h);
    for key in ["explorer", "web_researcher"] {
        let route = current.routing.routes["worker"].clone();
        current.routing.routes.insert(key.into(), route);
    }
    current.agents.explorer.generation.max_tokens = Some(321);
    current.agents.roles.web_researcher.generation.max_tokens = Some(321);
    current.model_tool_descriptions.clear();
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("planned-investigator.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        investigator_common_tools: true,
        investigator_unnamed_removal: case == Planned::UnnamedRemoval,
        ..Default::default()
    });
    let (old, old_model, mut events) = process_with_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        Some(predecessor.clone()),
    );
    let run_config = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let donor = old
        .delegate_chat(
            "planned-investigator-donor",
            Role::Orchestrator,
            "Donor".into(),
            run_config.clone(),
        )
        .unwrap();
    through_phase(&mut events, donor, AgentRunPhase::Waiting).await;
    old.cancel(donor).unwrap();
    old.wait(donor).await.unwrap();
    let run = old
        .delegate_chat(
            "planned-investigator",
            role,
            "Investigate".into(),
            run_config.clone(),
        )
        .unwrap();
    let pin = runtime::RoutePinRecord {
        chain: role.config_key().into(),
        position: 1,
        profile: "fallback".into(),
        model: MODEL.into(),
        attributes: Default::default(),
    };
    old_model.restore_route_pins(&run.to_string(), std::slice::from_ref(&pin));
    let mut trace = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let before = request_bodies();
    assert_eq!(before.len(), 3, "donor, read call, parked");
    let before = before[1..].to_vec();
    let old_names = names(&before[1], false);
    assert!(
        COMMON
            .iter()
            .all(|name| old_names.contains(&(*name).into())),
        "the predecessor sent the withheld tools"
    );

    let recipes = BTreeMap::from([(
        run,
        RecoveryRecipe {
            settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        },
    )]);
    old.begin_planned_restart_quiesce(&recipes).unwrap();
    old.wait_quiesced().await.unwrap();
    let fence = old.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(&old, 1, fence).await.unwrap();
    let old_input = old
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == run)
        .unwrap()
        .provider_input
        .unwrap();
    // The compiled catalog is the same on both sides; only the role's grant differs.
    let mut metadata = support::fixture_restart_metadata("planned-investigator");
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    metadata.planned_target_mut().unwrap().successor_build = if case == Planned::SameBuild {
        metadata.old_build.clone()
    } else {
        "different-fixture-build".into()
    };
    let tx = storage
        .handle()
        .mutate_restart(
            "planned-investigator".into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut session = sealed.begin_capture(&old, &tx, recipes).unwrap();
    old.persist_restart_capture_expected(&mut session).unwrap();
    old.persist_restart_tool_snapshot(
        &mut session,
        run,
        &old.restart_builtin_tool_catalog(&old_input.request.tools),
        "fixture-permissions",
    )
    .unwrap();
    let committed = old.commit_restart_capture(&mut session).unwrap();
    storage
        .handle()
        .mutate_restart(
            "planned-investigator".into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();

    let (restarted, model, mut events) = process_with_prompts(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        successor_prompts(),
    );
    let fixture_db = storage::Database::open(&config).unwrap();
    let proof = support::inherited_fixture_proof(&fixture_db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    let tx = fixture_db
        .restart_transaction("planned-investigator")
        .unwrap()
        .unwrap();
    let incarnation = tx
        .expected
        .iter()
        .find(|member| member.run_id == run.to_string())
        .unwrap()
        .incarnation
        .clone();
    let mut candidate = old_input.clone();
    candidate.request.tools = predecessor.successor_tools.lock().unwrap().clone();
    let new_catalog = restarted.restart_builtin_tool_catalog(&candidate.request.tools);
    let comparison = restarted.prepare_restart_tool_evidence(
        run,
        &incarnation,
        &candidate,
        &new_catalog,
        "fixture-permissions",
    );
    if case != Planned::DifferentBuild {
        let error = comparison.unwrap_err().to_string();
        assert!(error.contains("unexplained tool change"), "{error}");
        assert!(restarted.list_agents().is_empty());
        assert_eq!(
            request_bodies().len(),
            3,
            "a rejected handoff sends nothing"
        );
        return;
    }
    let evidence = comparison.unwrap();
    assert!(evidence.boundary);
    assert_eq!(
        evidence.old_catalog_fingerprint, evidence.new_catalog_fingerprint,
        "the compiled catalog did not change; only the role grant did"
    );
    assert_ne!(
        evidence.old_effective_fingerprint,
        evidence.new_effective_fingerprint
    );
    assert_eq!(evidence.withheld, role.withheld_common_tools());

    // The boundary cannot be consumed before the transaction is ready, and storing the
    // evidence for that attempt does not consume it.
    assert!(
        restarted
            .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
            .is_err()
    );
    let (saved, consumed) = fixture_db
        .restart_tools_evidence("planned-investigator", &run.to_string(), &incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(saved.withheld, role.withheld_common_tools());
    assert!(!consumed);
    let tx = fixture_db
        .restart_transaction("planned-investigator")
        .unwrap()
        .unwrap();
    storage
        .handle()
        .mutate_restart(
            "planned-investigator".into(),
            Some(tx.revision),
            RestartMutation::Ready { at_ms: 123 },
        )
        .unwrap();
    let boundary = restarted
        .consume_restart_tool_boundary(evidence.clone(), candidate.clone())
        .unwrap()
        .expect("the first consumption yields the boundary");
    assert_eq!(boundary.apply(&old_input).unwrap(), candidate);
    assert!(
        restarted
            .consume_restart_tool_boundary(evidence, candidate.clone())
            .unwrap()
            .is_none(),
        "the boundary is consumed once"
    );
    let (saved, consumed) = fixture_db
        .restart_tools_evidence("planned-investigator", &run.to_string(), &incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(saved.withheld, role.withheld_common_tools());
    assert!(consumed);
    assert_eq!(
        request_bodies().len(),
        3,
        "preparing the boundary sends nothing"
    );

    let ownership = h._directory.path().join("ownership");
    let leases =
        storage::shared_with_wait(&config.db_path, &ownership, std::time::Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let plan = restarted.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let mut paused = restarted
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    restarted
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let authority = CurrentRecoveryAuthority {
        members: BTreeMap::from([(run, run_config.clone())]),
    };
    let reservation = restarted
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = restarted
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(activated, [run]);
    publication.release();
    assert_eq!(model.route_pins(&run.to_string()), [pin]);
    trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    for text in ["After the handoff", "Reuse the new prefix"] {
        restarted.send_message(run, text.into()).unwrap();
        trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }
    restarted.cancel(run).unwrap();
    restarted.wait(run).await.unwrap();

    // requests: [donor | read call, parked | resumed, next turn]
    let requests = request_bodies()[1..].to_vec();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[..2], before);
    let boundary = 2;
    let new_names = names(&requests[boundary], false);
    assert!(
        COMMON
            .iter()
            .all(|name| !new_names.contains(&(*name).into()))
    );
    assert!(new_names.contains(&"ask_user".to_owned()));
    let kept: Vec<Value> = tools_of(&requests[boundary - 1], false)
        .iter()
        .filter(|tool| !COMMON.contains(&definition_name(tool)))
        .cloned()
        .collect();
    assert_eq!(
        *tools_of(&requests[boundary], false),
        kept,
        "the handed-off conversation loses the withheld definitions and nothing else"
    );
    assert_eq!(
        requests[boundary]["tools"],
        wait_schema::wire_tools(wire, &candidate.request.tools),
        "the wire carries exactly the successor's catalog, order included"
    );
    // History, system, settings and affinity are unchanged across the boundary, the next turn
    // appends to the new prefix, and the tool list changes exactly once.
    wait_liveness::assert_tools_only_boundary(wire, false, &requests[1..], 1);
    assert!(
        tool_result_sent(wire, &requests[boundary]),
        "the sent ToolResult survives the boundary"
    );
    assert_eq!(
        requests[boundary + 1]["tools"],
        requests[boundary]["tools"],
        "the next turn keeps the new catalog"
    );
    assert_eq!(
        requests[boundary + 1]["prompt_cache_key"],
        requests[boundary - 1]["prompt_cache_key"]
    );
    let usage = completed_requests(&trace, run);
    assert_eq!(usage.len(), 4);
    assert_eq!(usage[1].1, usage[0].0);
    assert!(
        usage[2].1 < usage[1].0,
        "the removed definitions are a one-request cold boundary"
    );
    assert_eq!(usage[3].1, usage[2].0);
    assert_eq!(h.mock.remaining_scripts(), 0);
}

pub(super) fn tool_result_sent(wire: Wire, request: &Value) -> bool {
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    request[history].as_array().unwrap().iter().any(|item| {
        (item["role"] == "tool" && item["tool_call_id"] == "call-0")
            || (item["type"] == "function_call_output" && item["call_id"] == "call-0")
    })
}
