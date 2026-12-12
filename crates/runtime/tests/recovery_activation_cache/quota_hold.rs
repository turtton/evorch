//! A new child run held back by a quota stop, across the two restarts that keep running work.
//!
//! The child's profile is stopped, so it waits before its first request. A clean stop (cold
//! boot) and a planned restart to a different build must both complete with it held, restore it
//! with its parent, and hold it again in the successor, which sends only when the successor's
//! own registry no longer stops the profile. Waits are event-driven: the registry announces a
//! held run through its watch channel, and phases come from the bus.
use super::*;
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use runtime::ProviderCapacity;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use storage::recovery::restart::{
    RestartMutation, RestartPurpose, RestartTransaction, clean_stop::SealCommit,
};

const THREAD: &str = "quota-hold";
const SNAPSHOT_VERSION: u32 = 5;
const CHILD_PROMPT: &str = "Summarise the stopped profile's child task";
const STOPPED: &str = "fallback";

/// The settings of the build under test: the Worker route is the `fallback` profile alone, which
/// has a stop rule, while the Orchestrator keeps `local`, which is open.
fn quota_settings(h: &Harness) -> Config {
    let mut current = settings(h);
    current
        .providers
        .get_mut(STOPPED)
        .unwrap()
        .stop_at_quota_used_percent = Some(90);
    let candidate = current.routing.routes["worker"]
        .iter()
        .find(|candidate| candidate.profile == STOPPED)
        .unwrap()
        .clone();
    current
        .routing
        .routes
        .insert("worker".into(), vec![candidate]);
    current
}

fn set_stop(capacity: &ProviderCapacity, stopped: bool) {
    let (version, applied) = capacity.applied_stop_profiles();
    assert!(applied.contains_key(STOPPED), "the rule is applied");
    let stops = stopped
        .then(|| (STOPPED.to_owned(), "quota 92% ≥ 90%".to_owned()))
        .into_iter()
        .collect();
    assert!(capacity.replace_quota_stops(version, stops));
}

/// Returns once `run` is held back in `capacity`.
async fn held(capacity: &ProviderCapacity, run: RunId) {
    let mut changes = capacity.subscribe_quota_waiting();
    let id = run.to_string();
    while !capacity.is_quota_waiting(&id) {
        changes.changed().await.unwrap();
    }
}

fn recipe() -> RecoveryRecipe {
    RecoveryRecipe {
        settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
        policy: ResumePolicy::CoreOwned,
        goal_id: None,
        lane: None,
        descriptor: None,
    }
}

fn chat_config() -> RunConfig {
    RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

/// The inference requests the mock saw, as text.
fn requests(h: &Harness) -> Vec<String> {
    h.mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == h.wire.path())
        .map(|request| request.body.to_string())
        .collect()
}

/// The requests that carry the child's task, and how many times the task appears in the first.
fn child_requests(h: &Harness) -> (usize, usize) {
    let carrying: Vec<_> = requests(h)
        .into_iter()
        .filter(|body| body.contains(CHILD_PROMPT))
        .collect();
    (
        carrying.len(),
        carrying
            .first()
            .map_or(0, |body| body.matches(CHILD_PROMPT).count()),
    )
}

struct Old {
    h: Harness,
    current: Config,
    config: storage::StorageConfig,
    storage: storage::Storage,
    capacity: ProviderCapacity,
    runtime: AgentRuntime,
    parent: RunId,
    child: RunId,
}

/// A parent that has sent and parked, and a child held back by the stopped `fallback` profile.
async fn old_build() -> Old {
    let h = harness_with_wire(
        Wire::ChatCompletions,
        vec![
            text_response("parked"),
            text_response("child done"),
            text_response("parent noticed"),
            text_response("spare"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let current = quota_settings(&h);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("quota-hold.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let capacity = ProviderCapacity::from_config(&current);
    CAPACITY.with(|slot| *slot.borrow_mut() = Some(capacity.clone()));
    let (runtime, _model, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let parent = runtime
        .delegate_chat(
            THREAD,
            Role::Orchestrator,
            "Plan the work".into(),
            chat_config(),
        )
        .unwrap();
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    set_stop(&capacity, true);
    let child = runtime
        .delegate_background_as_child(parent, Role::Worker, CHILD_PROMPT, RunConfig::default())
        .unwrap();
    held(&capacity, child).await;
    assert_eq!(requests(&h).len(), 1, "only the parent has sent");
    Old {
        h,
        current,
        config,
        storage,
        capacity,
        runtime,
        parent,
        child,
    }
}

async fn seal_graph(old: &Old, identity: &ConfigIdentity) -> RestartTransaction {
    let writer = old.storage.handle();
    let attempt = old.runtime.begin_clean_stop().unwrap();
    old.runtime.wait_quiesced().await.unwrap();
    // This scenario exercises completed checkpoints, not deadline expiry.
    let budget = Duration::from_secs(24 * 60 * 60);
    old.runtime
        .interrupt_clean_stop(&attempt, tokio::time::Instant::now() + budget)
        .unwrap();
    let capture = old.runtime.reserve_clean_stop_capture(&attempt).unwrap();
    old.runtime.retire_clean_stop(&attempt).unwrap();
    old.runtime.join_clean_stop_runs().await.unwrap();

    let id = "quota-hold-clean";
    let mut metadata = support::fixture_restart_metadata(id);
    metadata.purpose = RestartPurpose::CleanStop;
    metadata.config_identity = identity.identity().into();
    metadata.old_build = core_instance::handoff::running_elf_identity().unwrap();
    metadata.snapshot_version = SNAPSHOT_VERSION;
    metadata.storage_version = *storage::supported_schema_versions().unwrap().end();
    metadata.old_builtin_tool_names = old.runtime.restart_builtin_tool_names();
    let tx = writer
        .mutate_restart(id.into(), None, RestartMutation::Create(Box::new(metadata)))
        .unwrap();
    let recipes = BTreeMap::from([(old.parent, recipe()), (old.child, recipe())]);
    let captured = old
        .runtime
        .write_clean_stop_capture(&capture, &recipes, &BTreeSet::new(), tx)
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

// Given: a parent that has sent and a child held back by a stopped profile, and a clean stop
// Then: the clean stop seals both (neither is excluded), and a successor core that restores the
//       graph through the cold gate holds the child again in its own registry: nothing is sent for
//       it until that registry lets the profile go, and then its task is sent once
#[tokio::test]
async fn a_held_child_is_sealed_by_a_clean_stop_and_held_again_by_the_successor() {
    let old = old_build().await;
    let dirs = test_socket_dir::SplitDir::new();
    let identity = ConfigIdentity::new(&dirs.path().join("config")).unwrap();
    let sealed = seal_graph(&old, &identity).await;
    let [component] = sealed.components.as_slice() else {
        panic!("{sealed:?}")
    };
    let manifest = component.manifest_id.clone();
    let Old {
        h,
        current,
        config,
        storage,
        capacity: old_capacity,
        runtime: old_runtime,
        parent,
        child,
        ..
    } = old;
    drop(old_runtime);
    storage.close();

    // The successor already judges the profile stopped when it restores the graph.
    let storage = storage::Storage::open(config.clone()).unwrap();
    let new_capacity = ProviderCapacity::from_config(&current);
    assert!(!new_capacity.same_registry(&old_capacity));
    CAPACITY.with(|slot| *slot.borrow_mut() = Some(new_capacity.clone()));
    let (new, new_model, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    set_stop(&new_capacity, true);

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
    new.adopt_clean_restart(boot, seal).unwrap();
    let plan = new.recovery_plan().unwrap();
    let [component] = plan.components.as_slice() else {
        panic!("{plan:?}")
    };
    let authority = || CurrentRecoveryAuthority {
        members: BTreeMap::from([(parent, chat_config()), (child, RunConfig::default())]),
    };
    let mut paused = new
        .prepare_component(component, startup, &ownership)
        .unwrap();
    new.restore_relations_and_continuations(&mut paused)
        .unwrap();
    new.bind_thread_root(THREAD, parent).unwrap();
    let reservation = new.reserve_automatic_activation(&manifest).unwrap();
    let (runs, active) = new
        .activate_component(paused, authority(), reservation)
        .unwrap();
    assert_eq!(
        runs.iter().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([parent, child]),
        "neither member was excluded"
    );
    active.release();

    // The parent is restored as it was; the child is held in the successor's registry.
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    held(&new_capacity, child).await;
    assert_eq!(new_model.route_pins(&child.to_string())[0].profile, STOPPED);
    assert_eq!(child_requests(&h).0, 0, "nothing sent for the child yet");
    assert_eq!(requests(&h).len(), 1);

    set_stop(&new_capacity, false);
    assert_eq!(new.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(
        child_requests(&h),
        (1, 1),
        "the child's task is sent once, once"
    );
    assert!(!new_capacity.is_quota_waiting(&child.to_string()));
    new.cancel(parent).unwrap();
    new.wait(parent).await.ok();
}

// Given: the same graph, and a planned restart to a different build whose capture is the
//        production one (the child has no provider input, so it has no tool snapshot)
// Then: the capture commits with the child expected, the successor adopts the handoff and
//       activates parent and child from it, and the child is held again in the successor's own
//       registry and sends once the stop is gone; the parent's history stays append-only
#[tokio::test]
async fn a_held_child_is_restored_by_a_planned_restart_to_a_different_build() {
    let old = old_build().await;
    let recipes = BTreeMap::from([(old.parent, recipe()), (old.child, recipe())]);
    old.runtime.begin_planned_restart_quiesce(&recipes).unwrap();
    old.runtime.wait_quiesced().await.unwrap();
    assert!(
        old.capacity.is_quota_waiting(&old.child.to_string()),
        "the child acknowledged while still held"
    );
    let fence = old.runtime.fence_dispatch_restart().await.unwrap();
    let gate = runtime::quiesce::HostRestartGate::default();
    assert!(gate.transition(1, runtime::quiesce::HostRestartPhase::Sealing));
    let sealed = gate.sealed(&old.runtime, 1, fence).await.unwrap();
    assert!(
        old.runtime
            .resume_intents()
            .unwrap()
            .into_iter()
            .find(|intent| intent.run_id == old.parent)
            .unwrap()
            .provider_input
            .is_some(),
        "the parent has sent"
    );
    let mut metadata = support::fixture_restart_metadata("quota-hold-planned");
    metadata.old_builtin_tool_names = old.runtime.restart_builtin_tool_names();
    metadata.planned_target_mut().unwrap().successor_build = "different-fixture-build".into();
    let tx = old
        .storage
        .handle()
        .mutate_restart(
            "quota-hold-planned".into(),
            None,
            RestartMutation::Create(Box::new(metadata)),
        )
        .unwrap();
    let mut session = sealed.begin_capture(&old.runtime, &tx, recipes).unwrap();
    old.runtime
        .persist_restart_capture_expected(&mut session)
        .unwrap();
    old.runtime
        .persist_restart_tool_snapshots(&mut session)
        .unwrap();
    let committed = old.runtime.commit_restart_capture(&mut session).unwrap();

    let db = storage::Database::open(&old.config).unwrap();
    let expected: BTreeSet<_> = committed
        .expected
        .iter()
        .map(|member| member.run_id.clone())
        .collect();
    assert_eq!(
        expected,
        BTreeSet::from([old.parent.to_string(), old.child.to_string()]),
        "the held child is a member of the capture"
    );
    let child_member = committed
        .expected
        .iter()
        .find(|member| member.run_id == old.child.to_string())
        .unwrap();
    let parent_member = committed
        .expected
        .iter()
        .find(|member| member.run_id == old.parent.to_string())
        .unwrap();
    let child_intent = db.resume_intent(&old.child.to_string()).unwrap().unwrap();
    let child_payload: serde_json::Value = serde_json::from_str(&child_intent.payload).unwrap();
    assert!(
        child_payload["provider_input"].is_null(),
        "a held child has not sent"
    );
    assert!(
        db.restart_tool_snapshot(
            "quota-hold-planned",
            &child_member.run_id,
            &child_member.incarnation
        )
        .unwrap()
        .is_none()
    );
    assert!(
        db.restart_tool_snapshot(
            "quota-hold-planned",
            &parent_member.run_id,
            &parent_member.incarnation
        )
        .unwrap()
        .is_some()
    );
    old.storage
        .handle()
        .mutate_restart(
            "quota-hold-planned".into(),
            Some(committed.revision),
            RestartMutation::Arm {
                nonce_hash: "fixture-nonce".into(),
            },
        )
        .unwrap();
    let before = requests(&old.h);
    assert_eq!(before.len(), 1);

    let Old {
        h,
        current,
        config,
        storage,
        runtime: old_runtime,
        parent,
        child,
        ..
    } = old;
    drop(old_runtime);
    let new_capacity = ProviderCapacity::from_config(&current);
    CAPACITY.with(|slot| *slot.borrow_mut() = Some(new_capacity.clone()));
    set_stop(&new_capacity, true);
    let (restarted, _model, mut events) =
        successor_process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let fixture_db = storage::Database::open(&config).unwrap();
    let proof = support::inherited_fixture_proof(&fixture_db, &storage.handle())
        .unwrap()
        .unwrap();
    restarted.adopt_restart_handoff(proof).unwrap();
    assert!(
        restarted.list_agents().is_empty(),
        "adoption starts nothing"
    );

    let ownership = h._directory.path().join("ownership");
    let leases = storage::shared_with_wait(&config.db_path, &ownership, Duration::ZERO).unwrap();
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
        members: BTreeMap::from([(parent, chat_config()), (child, RunConfig::default())]),
    };
    restarted.bind_thread_root(THREAD, parent).unwrap();
    let reservation = restarted
        .reserve_automatic_activation(&paused.claim().manifest_id)
        .unwrap();
    let (activated, publication) = restarted
        .activate_component(paused, authority, reservation)
        .unwrap();
    assert_eq!(
        activated.iter().copied().collect::<BTreeSet<_>>(),
        BTreeSet::from([parent, child]),
        "parent and child both started"
    );
    publication.release();

    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    held(&new_capacity, child).await;
    assert!(new_capacity.is_quota_waiting(&child.to_string()));
    assert_eq!(requests(&h), before, "nothing sent while the child is held");

    set_stop(&new_capacity, false);
    assert_eq!(restarted.wait(child).await.unwrap(), AgentRunPhase::Done);
    assert_eq!(child_requests(&h), (1, 1));
    // The parent notices the child, then takes a follow-up: its own history stays append-only
    // and its tool schemas do not change, so the build change is no boundary for it.
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    restarted
        .send_message(parent, "Actual follow-up".into())
        .unwrap();
    through_phase(&mut events, parent, AgentRunPhase::Waiting).await;
    let parent_bodies: Vec<_> = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == h.wire.path())
        .filter(|request| !request.body.to_string().contains(CHILD_PROMPT))
        .map(|request| support::flat_tools_body(request.body))
        .collect();
    assert_eq!(parent_bodies.len(), 3);
    for pair in parent_bodies.windows(2) {
        assert_append_only(Wire::ChatCompletions.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
    }
    restarted.cancel(parent).unwrap();
    restarted.wait(parent).await.ok();
}
