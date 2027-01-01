use super::*;
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use runtime::ColdComponentRejection;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use storage::recovery::restart::{
    RestartMutation, RestartPurpose, RestartTransaction, clean_stop::SealCommit,
};

const THREAD: &str = "cold-chat-plan";
const SNAPSHOT_VERSION: u32 = 5;

#[tokio::test]
async fn cold_plan_schema_boundary_keeps_history_defers_notice_and_reuses_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        cold_plan(wire, false).await;
    }
}

#[tokio::test]
async fn interrupted_cold_plan_schema_boundary_retries_exactly_then_delivers_the_durable_notice() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        cold_plan(wire, true).await;
    }
}

async fn cold_plan(wire: Wire, interrupt: bool) {
    use super::super::plan_cache;
    let (gate, arrived) = mock_openai::ResponseGate::new();
    let mut script = vec![
        plan_schema::legacy_call(),
        read_response(0),
        text_response("saved"),
        plan_cache::read("current-plan"),
        read_response(2),
        text_response("resumed"),
    ];
    if interrupt {
        script.insert(3, plan_cache::read("current-plan").with_gate(gate.clone()));
    }
    let h = harness_with_catalog(
        wire,
        MODEL,
        None,
        script,
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("cold-plan.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        plan: true,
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
    // The model wrapper only changes the visible tools. The seal must independently
    // identify todo_write as a retired builtin, not a disappearing external tool.
    let catalog = plan_schema::old_tools(&old.restart_builtin_tool_catalog(&[]));
    old.set_restart_builtin_catalog_for_fixture(catalog)
        .unwrap();
    let chat = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = old
        .delegate_chat(
            THREAD,
            Role::Orchestrator,
            "Original task".into(),
            chat.clone(),
        )
        .unwrap();
    let mut trace = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    trace.extend(through_phase(&mut events, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    plan_cache::age_record(&config, run);
    old.resume_chat(run, chat.clone()).unwrap();
    trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);

    let dirs = test_socket_dir::SplitDir::new();
    let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
    let sealed = seal_chat(
        &old,
        run,
        &identity,
        &storage.handle(),
        "predecessor-plan-schema".into(),
    )
    .await;
    let names = &sealed.metadata.old_builtin_tool_names;
    assert!(names.contains("todo_write"));
    assert!(!names.contains("plan_read") && !names.contains("plan_update"));
    drop(old);
    storage.close();

    let storage = storage::Storage::open(config.clone()).unwrap();
    let db = storage::Database::open(&config).unwrap();
    let saved_notice = || {
        let saved = db.run_context(&run.to_string()).unwrap().unwrap();
        let descriptor: Value = serde_json::from_str(&saved.config_json).unwrap();
        descriptor["plan_notice"].clone()
    };
    assert_eq!(saved_notice(), "pending");
    let successor =
        || successor_process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let (mut new, _, mut events) = successor();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    let instance = Arc::new(Instance::acquire(&launch, dirs.sockets()).unwrap());
    let ownership = dirs.path().join("ownership");
    let leases = storage::shared_with_wait(&config.db_path, &ownership, Duration::ZERO).unwrap();
    let startup = leases
        .recovery_startup_complete(&config.db_path, &ownership)
        .unwrap();
    let epoch = sealed.metadata.old_epoch + 1;
    let boot = new
        .prepare_clean_cold_boot(
            instance.cold_boot_proof(epoch).unwrap(),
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
    let manifest = &sealed.components[0].manifest_id;
    let authority = CurrentRecoveryAuthority {
        members: BTreeMap::from([(run, chat.clone())]),
    };
    let models = new.pin_recovery_models(&authority);
    let preview = new
        .validate_clean_stop_component(
            boot.storage_evidence(),
            &seal,
            manifest,
            &authority,
            &models,
            &BTreeMap::from([(run, THREAD.into())]),
        )
        .unwrap();
    new.adopt_clean_restart(boot, seal).unwrap();
    new.bind_thread_root(THREAD, run).unwrap();
    let plan = new.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1);
    let mut paused = new
        .prepare_component(&plan.components[0], startup, &ownership)
        .unwrap();
    new.restore_relations_and_continuations(&mut paused)
        .unwrap();
    new.prepare_planned_component_tool_evidence(&paused, &authority, &models)
        .unwrap();
    let id = &sealed.metadata.restart_id;
    assert_eq!(
        db.restart_transaction(id).unwrap().unwrap().adopted_epoch,
        Some(epoch)
    );
    let (evidence, consumed) = db
        .restart_tools_evidence(id, &run.to_string(), &sealed.expected[0].incarnation)
        .unwrap()
        .unwrap();
    assert!(consumed);
    plan_schema::assert_evidence(&evidence);
    assert_eq!(preview, [evidence]);
    let reservation = new.reserve_automatic_activation(manifest).unwrap();
    let (runs, active) = new
        .activate_component_with_models(paused, authority, models, reservation)
        .unwrap();
    assert_eq!(runs, [run]);
    active.release();
    trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Actual followup".into()).unwrap();
    if interrupt {
        tokio::task::spawn_blocking(move || arrived.recv().unwrap())
            .await
            .unwrap();
        new.stop(run, runtime::StopScope::SelfOnly).unwrap();
        trace.extend(through_phase(&mut events, run, AgentRunPhase::Stopped).await);
        new.wait(run).await.unwrap();
        gate.release();
        assert_eq!(saved_notice(), "deferred");
        (new, _, events) = successor();
        new.resume_chat(run, chat).unwrap();
    }
    trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();
    let mut requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|r| r.path == wire.path())
        .map(|r| flat_tools_body(r.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 6 + usize::from(interrupt));
    if interrupt {
        assert_eq!(requests[3], requests[4]);
        requests.remove(3);
    }
    let current_tools = predecessor.successor_tools.lock().unwrap();
    let old_tools = nullable_oracle::predecessor(plan_schema::old_tools(&current_tools));
    plan_schema::assert_transition(wire, &requests, 3, &old_tools, &current_tools, true);
    assert_eq!(
        requests[5].to_string().matches(plan_cache::NOTICE).count(),
        1
    );
    assert_system_kept(&requests);
    support::assert_no_unexpected_input(&trace);
    let diagnoses = support::agent_diagnoses(&trace);
    assert_eq!(diagnoses.len(), 6 + usize::from(interrupt));
    let boundary = diagnoses[3].as_ref().unwrap();
    assert_eq!(boundary.outcome, event_bus::CacheInputOutcome::Expected);
    assert_eq!(
        boundary.boundaries,
        [event_bus::CacheBoundary::HandoffTools]
    );
    assert_eq!(boundary.changed, [event_bus::CacheInputComponent::Tools]);
    for following in &diagnoses[4..] {
        assert_eq!(
            following.as_ref().unwrap().outcome,
            event_bus::CacheInputOutcome::Stable
        );
    }
    let usage = completed_requests(&trace, run);
    assert_eq!(usage.len(), requests.len());
    if interrupt {
        assert_eq!(usage[3].1, usage[3].0);
    } else {
        assert!(usage[3].1 < usage[2].0);
    }
    for (a, b) in [(0, 1), (1, 2), (3, 4), (4, 5)] {
        assert_append_only(wire.protocol(), &requests[a], &requests[b]).unwrap();
        assert_eq!(usage[b].1, usage[a].0);
    }
    assert_eq!(h.mock.remaining_scripts(), 0);
}

pub(super) async fn seal_chat(
    old: &AgentRuntime,
    run: RunId,
    identity: &ConfigIdentity,
    writer: &storage::StorageHandle,
    old_build: String,
) -> RestartTransaction {
    seal_runs(old, &[run], identity, writer, old_build).await
}

/// [`seal_chat`] for every run the stopping process holds.
pub(super) async fn seal_runs(
    old: &AgentRuntime,
    runs: &[RunId],
    identity: &ConfigIdentity,
    writer: &storage::StorageHandle,
    old_build: String,
) -> RestartTransaction {
    let attempt = old.begin_clean_stop().unwrap();
    old.wait_quiesced().await.unwrap();
    // This scenario exercises completed checkpoints, not deadline expiry.
    let budget = Duration::from_secs(24 * 60 * 60);
    old.interrupt_clean_stop(&attempt, tokio::time::Instant::now() + budget)
        .unwrap();
    let capture = old.reserve_clean_stop_capture(&attempt).unwrap();
    old.retire_clean_stop(&attempt).unwrap();
    old.join_clean_stop_runs().await.unwrap();

    let id = "cold-chat-wire";
    let mut metadata = support::fixture_restart_metadata(id);
    metadata.purpose = RestartPurpose::CleanStop;
    metadata.config_identity = identity.identity().into();
    metadata.old_build = old_build;
    metadata.snapshot_version = SNAPSHOT_VERSION;
    metadata.storage_version = *storage::supported_schema_versions().unwrap().end();
    metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
    let tx = writer
        .mutate_restart(id.into(), None, RestartMutation::Create(Box::new(metadata)))
        .unwrap();
    let recipes = runs
        .iter()
        .map(|run| {
            let recipe = RecoveryRecipe {
                settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                policy: ResumePolicy::CoreOwned,
                goal_id: None,
                lane: None,
                descriptor: None,
            };
            (*run, recipe)
        })
        .collect::<BTreeMap<_, _>>();
    let captured = old
        .write_clean_stop_capture(&capture, &recipes, &BTreeSet::new(), &BTreeSet::new(), tx)
        .unwrap();
    let commit = SealCommit::new(Instant::now() + budget);
    writer.barrier_for_clean_stop(&commit).unwrap();
    writer
        .mutate_restart(
            id.into(),
            Some(captured.revision),
            RestartMutation::SealCleanStop {
                capture_digest: captured.manifest_digest.unwrap(),
                commit,
            },
        )
        .unwrap()
}

#[tokio::test]
async fn same_build_cold_chat_previews_plan_tools_without_binding_and_reuses_the_wire_prefix() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        check_cold_chat(wire).await;
    }
}

async fn check_cold_chat(wire: Wire) {
    let h = harness_with_wire(
        wire,
        vec![
            super::super::plan_cache::read("plan-before-cold"),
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
    let chat_completions = matches!(wire, Wire::ChatCompletions);
    let history = if chat_completions {
        "messages"
    } else {
        "input"
    };
    let current = settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("cold-chat.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let (old, _, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let run_config = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = old
        .delegate_chat(
            THREAD,
            Role::Orchestrator,
            "Plan the work".into(),
            run_config.clone(),
        )
        .unwrap();
    let mut trace = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let before = request_bodies();
    assert_eq!(before.len(), 2);
    for tool in ["plan_read", "plan_update"] {
        assert!(
            before[1]["tools"].as_array().unwrap().iter().any(|spec| {
                if chat_completions {
                    spec["function"]["name"] == tool
                } else {
                    spec["name"] == tool
                }
            }),
            "ordinary Orchestrator chat did not send {tool}"
        );
    }
    assert!(
        before[1][history]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                if chat_completions {
                    message["role"] == "tool" && message["tool_call_id"] == "plan-before-cold"
                } else {
                    message["type"] == "function_call_output"
                        && message["call_id"] == "plan-before-cold"
                }
            })
    );

    let dirs = test_socket_dir::SplitDir::new();
    let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
    let sealed = seal_chat(
        &old,
        run,
        &identity,
        &storage.handle(),
        core_instance::handoff::running_elf_identity().unwrap(),
    )
    .await;
    assert_eq!(sealed.components.len(), 1, "{sealed:?}");
    let manifest = &sealed.components[0].manifest_id;
    drop(old);
    storage.close();

    let storage = storage::Storage::open(config.clone()).unwrap();
    let (new, _, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let db = storage::Database::open_read_only(&config.db_path).unwrap();
    let intent_before = db.resume_intent(&run.to_string()).unwrap();
    let launch = LaunchGuard::acquire(&identity).unwrap();
    let instance = Arc::new(Instance::acquire(&launch, dirs.sockets()).unwrap());
    let ownership = dirs.path().join("ownership");
    let leases = storage::shared_with_wait(&config.db_path, &ownership, Duration::ZERO).unwrap();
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
        members: BTreeMap::from([(run, run_config.clone())]),
    };
    let preview = |runtime: &AgentRuntime, roots: BTreeMap<_, _>| {
        let authority = authority();
        let models = runtime.pin_recovery_models(&authority);
        runtime.validate_clean_stop_component(
            boot.storage_evidence(),
            &seal,
            manifest,
            &authority,
            &models,
            &roots,
        )
    };
    for roots in [
        BTreeMap::new(),
        BTreeMap::from([(run, "other-thread".into())]),
    ] {
        assert!(
            matches!(preview(&new, roots), Err(ColdComponentRejection::ComponentNeedsAttention(error))
            if error.to_string().contains("preview root bindings differ from the seal"))
        );
    }
    let projected = preview(&new, BTreeMap::from([(run, THREAD.into())])).unwrap();
    assert!(matches!(projected.as_slice(), [tool]
        if !tool.boundary && tool.old_effective_fingerprint == tool.new_effective_fingerprint));
    let (conflicting, _, _) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    conflicting
        .bind_thread_root(THREAD, RunId::new(42))
        .unwrap();
    assert!(
        matches!(preview(&conflicting, BTreeMap::from([(run, THREAD.into())])),
            Err(ColdComponentRejection::ComponentNeedsAttention(error))
            if error.to_string().contains("preview conflicts with a live root binding"))
    );
    drop(conflicting);
    assert_eq!(
        db.restart_transaction(seal.id()).unwrap(),
        Some(sealed.clone())
    );
    assert_eq!(db.resume_intent(&run.to_string()).unwrap(), intent_before);
    assert!(db.recovery_claims().unwrap().is_empty());
    assert!(new.list_agents().is_empty());
    assert!(new.recovery_plan().unwrap().components.is_empty());
    assert_eq!(request_bodies(), before);

    new.adopt_clean_restart(boot, seal).unwrap();
    let plan = new.recovery_plan().unwrap();
    let [component] = plan.components.as_slice() else {
        panic!("{plan:?}")
    };
    let mut paused = new
        .prepare_component(component, startup.try_clone().unwrap(), &ownership)
        .unwrap();
    let claim = paused.claim().clone();
    new.restore_relations_and_continuations(&mut paused)
        .unwrap();
    let reservation = new.reserve_automatic_activation(manifest).unwrap();
    let Err(rejected) = new.activate_component(paused, authority(), reservation) else {
        panic!("read-only preview supplied live authority");
    };
    assert!(
        rejected
            .to_string()
            .contains("cold live root binding differs from the seal")
    );
    drop(rejected);
    assert_eq!(db.recovery_claims().unwrap(), std::slice::from_ref(&claim));
    assert!(new.list_agents().is_empty());
    assert_eq!(request_bodies(), before);

    new.bind_thread_root(THREAD, run).unwrap();
    let proof = storage
        .handle()
        .validate_prepared_claim(claim.claim_id, &startup, &ownership)
        .unwrap();
    let mut paused = new
        .adopt_prepared_claim(proof, startup, &ownership, &authority())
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
    for text in ["Continue the plan", "Consider the next step"] {
        new.send_message(run, text.into()).unwrap();
        trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();
    let requests = request_bodies();
    assert_eq!(requests.len(), 4);
    assert_eq!(&requests[..2], before);
    let usage = completed_requests(&trace, run);
    assert_eq!(usage.len(), requests.len());
    if !chat_completions {
        assert_eq!(before[1]["prompt_cache_key"], run.to_string());
    }
    for index in [2, 3] {
        assert_append_only(wire.protocol(), &requests[index - 1], &requests[index]).unwrap();
        assert_eq!(requests[index]["tools"], before[1]["tools"]);
        assert_eq!(
            requests[index]["prompt_cache_key"],
            before[1]["prompt_cache_key"]
        );
        let prefix = before[1][history].as_array().unwrap();
        assert!(
            requests[index][history]
                .as_array()
                .unwrap()
                .starts_with(prefix)
        );
        assert!(usage[index - 1].0 > 0);
        assert_eq!(usage[index].1, usage[index - 1].0);
    }
    assert_eq!(h.mock.remaining_scripts(), 0);
}

#[derive(Clone, Copy, PartialEq)]
enum Predecessor {
    /// The old build differs from this one only by the common tools its role is granted.
    CommonTools,
    /// Besides those, the old build also sent `finish`, which no role grant here explains.
    CommonToolsAndFinish,
}

#[tokio::test]
async fn clean_stop_cold_boot_removes_the_withheld_common_tools_once_for_investigators() {
    for role in [Role::Explorer, Role::WebResearcher] {
        for wire in [Wire::ChatCompletions, Wire::Responses] {
            check_cold_investigator(role, wire, Predecessor::CommonTools).await;
        }
    }
}

#[tokio::test]
async fn clean_stop_cold_boot_rejects_a_removal_the_role_grant_does_not_explain() {
    for wire in [Wire::ChatCompletions, Wire::Responses] {
        check_cold_investigator(Role::Explorer, wire, Predecessor::CommonToolsAndFinish).await;
    }
}

async fn check_cold_investigator(role: Role, wire: Wire, predecessor: Predecessor) {
    use investigator_catalog::{COMMON, definition_name, names, tool_result_sent, tools_of};
    let h = harness_with_wire(
        wire,
        vec![
            text_response("donor"),
            read_response(0),
            text_response("parked"),
            text_response("resumed"),
            text_response("next turn"),
            text_response("fresh"),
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
        db_path: h._directory.path().join("cold-investigator.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let old_catalog = Arc::new(wait_schema::PredecessorCatalog {
        investigator_common_tools: true,
        investigator_unnamed_removal: predecessor == Predecessor::CommonToolsAndFinish,
        ..Default::default()
    });
    let (old, _, mut events) = process_with_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        Some(old_catalog),
    );
    let run_config = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let donor = old
        .delegate_chat(
            "investigator-donor",
            Role::Orchestrator,
            "Donor".into(),
            run_config.clone(),
        )
        .unwrap();
    through_phase(&mut events, donor, AgentRunPhase::Waiting).await;
    old.cancel(donor).unwrap();
    old.wait(donor).await.unwrap();
    let run = old
        .delegate_chat(THREAD, role, "Investigate".into(), run_config.clone())
        .unwrap();
    let mut trace = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let before = request_bodies();
    assert_eq!(before.len(), 3);
    let old_names = names(&before[2], false);
    assert!(
        COMMON
            .iter()
            .all(|name| old_names.contains(&(*name).into()))
    );

    let dirs = test_socket_dir::SplitDir::new();
    let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
    // The predecessor is another build, which is what lets a role grant explain a change.
    let sealed = seal_chat(
        &old,
        run,
        &identity,
        &storage.handle(),
        "predecessor-with-the-common-tools".into(),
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
    let leases = storage::shared_with_wait(&config.db_path, &ownership, Duration::ZERO).unwrap();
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
        members: BTreeMap::from([(run, run_config.clone())]),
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
    if predecessor == Predecessor::CommonToolsAndFinish {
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
    assert_eq!(projected.withheld, role.withheld_common_tools());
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
    let fresh = new
        .delegate_chat(
            "investigator-fresh",
            role,
            "Fresh".into(),
            run_config.clone(),
        )
        .unwrap();
    through_phase(&mut events, fresh, AgentRunPhase::Waiting).await;
    new.cancel(fresh).unwrap();
    new.wait(fresh).await.unwrap();
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    // requests: [donor, read call, parked | resumed, next turn | fresh run]
    let requests = request_bodies();
    assert_eq!(requests.len(), 6);
    assert_eq!(&requests[..3], before);
    let boundary = 3;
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
        "the restored conversation loses the withheld definitions and nothing else"
    );
    // History, settings and affinity are unchanged across the boundary, the next turn
    // appends to the new prefix, and the tool list changes exactly once.
    wait_liveness::assert_tools_only_boundary(wire, false, &requests[2..5], 1);
    assert!(
        tool_result_sent(wire, &requests[boundary]),
        "the sent ToolResult survives the boundary"
    );
    // A run this build starts begins with the short list and keeps it.
    assert_eq!(
        tools_of(&requests[5], false),
        tools_of(&requests[boundary], false)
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
    assert_eq!(db.recovery_claims().unwrap().len(), 1);
}
