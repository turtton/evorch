//! A build that offers the reminder tools to a root conversation Worker changes that role's
//! effective catalog and not the compiled one. A conversation the previous build sent without
//! them must still be restored by a planned handoff and by a clean stop plus cold boot, with
//! exactly one tools-only boundary, and a change nothing explains must still be refused.
//!
//! The predecessor catalog is the successor's with the three tools removed from the Worker's
//! effective list only; the compiled catalog is the same on both sides, so the tools are a
//! role grant. Request encoding, HTTP, the input-derived cache, checkpoints and recovery stay
//! production paths.
use super::*;
use reminder_tools_schema::TOOLS;

fn worker_config() -> RunConfig {
    RunConfig {
        interactive: true,
        keep_alive: true,
        conversation: true,
        category: Some(config::agent_categories::CategoryId::Conversation.to_string()),
        ..Default::default()
    }
}

fn names(request: &Value) -> Vec<String> {
    investigator_catalog::names(request, false)
}

#[derive(Clone, Copy, PartialEq)]
enum Case {
    /// The successor is another build; the predecessor lacked exactly the three tools.
    DifferentBuild,
    /// The same build cannot have changed a role grant, so the change is unexplained.
    SameBuild,
    /// The predecessor also lacked `history_read`, which the grant does not name.
    UnnamedAddition,
}

#[tokio::test]
async fn planned_handoff_adds_the_reminder_tools_once_to_a_conversation_worker() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        planned(wire, Case::DifferentBuild).await;
    }
}

#[tokio::test]
async fn planned_handoff_rejects_the_grant_from_the_same_build() {
    planned(Wire::ChatCompletions, Case::SameBuild).await;
}

#[tokio::test]
async fn planned_handoff_rejects_an_addition_the_grant_does_not_name() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        planned(wire, Case::UnnamedAddition).await;
    }
}

// Given: a root conversation Worker sent without the reminder tools, sealed by a planned handoff
//        whose successor is another build with an identical compiled catalog
// When: the successor compares the saved and its own tools through the production
//       prepare_restart_tool_evidence / consume_restart_tool_boundary entry points
// Then: exactly the three tools join the first request after the handoff, once; sent history,
//       the ToolResult and the affinity key are unchanged and the next turn reuses the new prefix
async fn planned(wire: Wire, case: Case) {
    use storage::recovery::restart::RestartMutation;
    let h = harness_with_wire(
        wire,
        vec![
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
    current.model_tool_descriptions.clear();
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("planned-worker.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        reminder_tools: true,
        isolate_role_grants: true,
        reminder_tools_unnamed: case == Case::UnnamedAddition,
        ..Default::default()
    });
    let (old, _, mut events) = process_with_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        Some(predecessor.clone()),
    );
    let run = old
        .delegate_chat(
            "planned-worker",
            Role::Worker,
            "Original task".into(),
            worker_config(),
        )
        .unwrap();
    let mut trace = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let before = request_bodies();
    assert_eq!(before.len(), 2, "read call, parked");
    let old_names = names(&before[1]);
    assert!(
        TOOLS
            .iter()
            .all(|name| !old_names.contains(&(*name).into())),
        "the predecessor sent none of the reminder tools"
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
    let mut metadata = support::fixture_restart_metadata("planned-worker");
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    metadata.planned_target_mut().unwrap().successor_build = if case == Case::SameBuild {
        metadata.old_build.clone()
    } else {
        "different-fixture-build".into()
    };
    let tx = storage
        .handle()
        .mutate_restart(
            "planned-worker".into(),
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
            "planned-worker".into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();

    let (restarted, _, mut events) = process_with_prompts(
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
        .restart_transaction("planned-worker")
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
    if case != Case::DifferentBuild {
        let error = comparison.unwrap_err().to_string();
        assert!(error.contains("unexplained tool change"), "{error}");
        assert!(restarted.list_agents().is_empty());
        assert_eq!(
            request_bodies().len(),
            2,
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
    let granted: std::collections::BTreeSet<String> = TOOLS.map(String::from).into();
    assert_eq!(evidence.granted, granted);

    let tx = fixture_db
        .restart_transaction("planned-worker")
        .unwrap()
        .unwrap();
    storage
        .handle()
        .mutate_restart(
            "planned-worker".into(),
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
        .restart_tools_evidence("planned-worker", &run.to_string(), &incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(saved.granted, granted);
    assert!(consumed);
    assert_eq!(
        request_bodies().len(),
        2,
        "preparing the boundary sends nothing"
    );

    restarted.bind_thread_root("planned-worker", run).unwrap();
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
        members: BTreeMap::from([(run, worker_config())]),
    };
    let reservation = restarted
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = restarted
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(activated, [run]);
    publication.release();
    trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    for text in ["After the handoff", "Reuse the new prefix"] {
        restarted.send_message(run, text.into()).unwrap();
        trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }
    restarted.cancel(run).unwrap();
    restarted.wait(run).await.unwrap();

    // requests: [read call, parked | resumed, next turn]
    let requests = request_bodies();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[..2], before);
    let boundary = 2;
    assert_added_once(wire, &requests, boundary, &candidate.request.tools);
    let usage = completed_requests(&trace, run);
    assert_eq!(usage.len(), 4);
    assert_eq!(usage[1].1, usage[0].0);
    assert!(
        usage[2].1 < usage[1].0,
        "the added definitions are a one-request cold boundary"
    );
    assert_eq!(usage[3].1, usage[2].0);
    assert_eq!(h.mock.remaining_scripts(), 0);
}

/// The wire view of the one boundary: the three tools join in one run and nothing else in the
/// list changes, history, system, settings and affinity are as sent, the sent ToolResult
/// survives, and the next turn keeps the new catalog.
fn assert_added_once(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    successor: &[providers::ToolSpec],
) {
    let old_names = names(&requests[boundary - 1]);
    let new_names = names(&requests[boundary]);
    for tool in TOOLS {
        assert_eq!(
            new_names.iter().filter(|name| *name == tool).count(),
            1,
            "{tool}"
        );
    }
    let without: Vec<_> = new_names
        .iter()
        .filter(|name| !TOOLS.contains(&name.as_str()))
        .cloned()
        .collect();
    assert_eq!(old_names, without, "nothing else changes, order included");
    let kept: Vec<Value> = investigator_catalog::tools_of(&requests[boundary], false)
        .iter()
        .filter(|tool| !TOOLS.contains(&investigator_catalog::definition_name(tool)))
        .cloned()
        .collect();
    assert_eq!(
        *investigator_catalog::tools_of(&requests[boundary - 1], false),
        kept,
        "the sent definitions only gain the added entries"
    );
    assert_eq!(
        requests[boundary]["tools"],
        wait_schema::wire_tools(wire, successor),
        "the wire carries exactly the successor's catalog, order included"
    );
    wait_liveness::assert_tools_only_boundary(wire, false, &requests[boundary - 1..], 1);
    assert!(
        investigator_catalog::tool_result_sent(wire, &requests[boundary]),
        "the sent ToolResult survives the boundary"
    );
    assert_eq!(
        requests[boundary + 1]["tools"],
        requests[boundary]["tools"],
        "the next turn keeps the new catalog"
    );
}

#[cfg(target_os = "linux")]
mod cold {
    use super::*;
    use core_instance::{ConfigIdentity, Instance, LaunchGuard};
    use runtime::ColdComponentRejection;
    use std::time::Duration;

    const THREAD: &str = "cold-chat-plan";
    const SNAPSHOT_VERSION: u32 = 5;

    #[tokio::test]
    async fn clean_stop_cold_boot_adds_the_reminder_tools_once_to_a_conversation_worker() {
        for wire in [Wire::ChatCompletions, Wire::Responses] {
            check(wire, Case::DifferentBuild).await;
        }
    }

    #[tokio::test]
    async fn clean_stop_cold_boot_rejects_an_addition_the_grant_does_not_name() {
        for wire in [Wire::ChatCompletions, Wire::Responses] {
            check(wire, Case::UnnamedAddition).await;
        }
    }

    // Given: a root conversation Worker sent without the reminder tools and sealed by a clean stop
    //        of another build
    // When: this build cold-boots from the seal and restores the run automatically
    // Then: exactly the three tools join the first request after the restore, once; history,
    //       the ToolResult and the affinity key are unchanged and the next turn reuses the prefix
    async fn check(wire: Wire, case: Case) {
        let h = harness_with_wire(
            wire,
            vec![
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
                .map(|request| super::super::flat_tools_body(request.body))
                .collect::<Vec<_>>()
        };
        let mut current = settings(&h);
        current.model_tool_descriptions.clear();
        let config = storage::StorageConfig {
            db_path: h._directory.path().join("cold-worker.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let old_catalog = Arc::new(wait_schema::PredecessorCatalog {
            reminder_tools: true,
            isolate_role_grants: true,
            reminder_tools_unnamed: case == Case::UnnamedAddition,
            ..Default::default()
        });
        let (old, _, mut events) = process_with_catalog(
            &h,
            &current,
            &storage,
            &config,
            Arc::new(BulkRead),
            Some(old_catalog.clone()),
        );
        let run = old
            .delegate_chat(
                THREAD,
                Role::Worker,
                "Original task".into(),
                worker_config(),
            )
            .unwrap();
        let mut trace = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
        let before = request_bodies();
        assert_eq!(before.len(), 2);
        assert!(
            TOOLS
                .iter()
                .all(|name| !names(&before[1]).contains(&(*name).into()))
        );

        let dirs = test_socket_dir::SplitDir::new();
        let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
        // The predecessor is another build, which is what lets a role grant explain a change.
        let sealed = cold_chat::seal_chat(
            &old,
            run,
            &identity,
            &storage.handle(),
            "predecessor-without-the-reminder-tools".into(),
        )
        .await;
        let manifest = &sealed.components[0].manifest_id;
        drop(old);
        storage.close();

        let storage = storage::Storage::open(config.clone()).unwrap();
        let (new, _, mut events) =
            process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
        let db = storage::Database::open_read_only(&config.db_path).unwrap();
        let launch = LaunchGuard::acquire(&identity).unwrap();
        let instance = Arc::new(Instance::acquire(&launch, dirs.sockets()).unwrap());
        let ownership = dirs.path().join("ownership");
        let leases =
            storage::shared_with_wait(&config.db_path, &ownership, Duration::ZERO).unwrap();
        let startup = leases
            .recovery_startup_complete(&config.db_path, &ownership)
            .unwrap();
        let boot = new
            .prepare_clean_cold_boot(
                instance
                    .cold_boot_proof(sealed.metadata.old_epoch + 1)
                    .unwrap(),
                startup.try_clone().unwrap(),
                &ownership,
                SNAPSHOT_VERSION,
            )
            .unwrap();
        let [seal] = new
            .inspect_clean_stop_seals(boot.storage_evidence())
            .unwrap()
            .try_into()
            .unwrap();
        let authority = || CurrentRecoveryAuthority {
            members: BTreeMap::from([(run, worker_config())]),
        };
        let models = new.pin_recovery_models(&authority());
        let preview = new.validate_clean_stop_component(
            boot.storage_evidence(),
            &seal,
            manifest,
            &authority(),
            &models,
            &BTreeMap::from([(run, THREAD.into())]),
        );
        if case == Case::UnnamedAddition {
            assert!(
                matches!(&preview, Err(ColdComponentRejection::ComponentNeedsAttention(error))
                    if error.to_string().contains("unexplained tool change")),
                "{preview:?}"
            );
            assert_eq!(
                request_bodies(),
                before,
                "a rejected cold boot sends nothing"
            );
            return;
        }
        let [projected] = preview.unwrap().try_into().unwrap();
        assert!(projected.boundary);
        assert_eq!(
            projected.old_catalog_fingerprint, projected.new_catalog_fingerprint,
            "the compiled catalog did not change; only the role grant did"
        );
        assert_ne!(
            projected.old_effective_fingerprint,
            projected.new_effective_fingerprint
        );
        assert_eq!(projected.granted, TOOLS.map(String::from).into());
        assert_eq!(request_bodies(), before);

        new.adopt_clean_restart(boot, seal).unwrap();
        new.bind_thread_root(THREAD, run).unwrap();
        let plan = new.recovery_plan().unwrap();
        let [component] = plan.components.as_slice() else {
            panic!("{plan:?}")
        };
        let mut paused = new
            .prepare_component(component, startup, &ownership)
            .unwrap();
        new.restore_relations_and_continuations(&mut paused)
            .unwrap();
        let reservation = new.reserve_automatic_activation(manifest).unwrap();
        let (runs, active) = new
            .activate_component(paused, authority(), reservation)
            .unwrap();
        assert_eq!(runs, [run]);
        active.release();
        trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        for text in ["Continue the work", "Consider the next step"] {
            new.send_message(run, text.into()).unwrap();
            trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
        }
        new.cancel(run).unwrap();
        new.wait(run).await.unwrap();

        // requests: [read call, parked | resumed, next turn]
        let requests = request_bodies();
        assert_eq!(requests.len(), 4);
        assert_eq!(&requests[..2], before);
        let successor = old_catalog.successor_tools.lock().unwrap().clone();
        assert_added_once(wire, &requests, 2, &successor);
        let usage = completed_requests(&trace, run);
        assert_eq!(usage.len(), 4);
        assert_eq!(usage[1].1, usage[0].0);
        assert!(
            usage[2].1 < usage[1].0,
            "the added definitions are a one-request cold boundary"
        );
        assert_eq!(usage[3].1, usage[2].0);
        assert_eq!(h.mock.remaining_scripts(), 0);
        assert_eq!(db.recovery_claims().unwrap().len(), 1);
    }
}
