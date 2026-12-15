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
    child_config: RunConfig,
}

/// A parent that has sent and parked, and a child held back by the stopped `fallback` profile.
async fn old_build() -> Old {
    old_build_with(RunConfig::default()).await
}

/// [`old_build`] with the child run configured as `child_config` (a conversation child keeps
/// running and takes more input once it has answered).
async fn old_build_with(child_config: RunConfig) -> Old {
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
        .delegate_background_as_child(parent, Role::Worker, CHILD_PROMPT, child_config.clone())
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
        child_config,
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

/// A core that came up from a planned restart, with the graph of [`old_build`] activated in it.
struct Restarted {
    h: Harness,
    current: Config,
    _config: storage::StorageConfig,
    _storage: storage::Storage,
    runtime: AgentRuntime,
    events: EventReceiver,
    capacity: ProviderCapacity,
    parent: RunId,
    child: RunId,
    before: Vec<String>,
    live: Option<(runtime::compose::SwitchableModel, Arc<EventBus>)>,
}

/// A planned restart of [`old_build`] to a core that already judges the `fallback` profile
/// stopped: the production capture and commit on the old side, the adoption of its proof, and the
/// activation of the plan's component with the publication released, on the new side.
/// `successor_build` is the build the restart goes to (`None`: the same one). With `want_live` the
/// successor's model is one a reload can replace.
async fn planned_restart(old: Old, successor_build: Option<&str>, want_live: bool) -> Restarted {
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
    if let Some(build) = successor_build {
        metadata.planned_target_mut().unwrap().successor_build = build.into();
    }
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
        child_config,
        ..
    } = old;
    drop(old_runtime);
    let capacity = ProviderCapacity::from_config(&current);
    CAPACITY.with(|slot| *slot.borrow_mut() = Some(capacity.clone()));
    set_stop(&capacity, true);
    LIVE_WANTED.with(|wanted| wanted.set(want_live));
    let (restarted, _model, events) =
        successor_process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    LIVE_WANTED.with(|wanted| wanted.set(false));
    let live = LIVE_MODEL.with(|slot| slot.borrow_mut().take());
    assert_eq!(live.is_some(), want_live);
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
        members: BTreeMap::from([(parent, chat_config()), (child, child_config)]),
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
    let mut restarted = Restarted {
        h,
        current,
        _config: config,
        _storage: storage,
        runtime: restarted,
        events,
        capacity,
        parent,
        child,
        before,
        live,
    };
    let mut seen = through_phase(&mut restarted.events, parent, AgentRunPhase::Waiting).await;
    held(&restarted.capacity, child).await;
    let progress = |event: &Event| {
        matches!(&event.kind, EventKind::Lifecycle(LifecycleEvent::RunProgress { run_id, .. })
            if run_id == &child.to_string())
    };
    while !seen.iter().any(progress) {
        seen.push(restarted.events.recv().await.unwrap());
    }
    assert!(restarted.capacity.is_quota_waiting(&child.to_string()));
    assert_eq!(
        requests(&restarted.h),
        restarted.before,
        "nothing sent while the child is held"
    );
    restarted
}

/// The stop lifts: the child sends its task once and finishes, and the parent's history stays
/// append-only with unchanged tool schemas, so the restart is no cache boundary for it.
async fn lift_and_finish(mut restarted: Restarted) {
    set_stop(&restarted.capacity, false);
    assert_eq!(
        restarted.runtime.wait(restarted.child).await.unwrap(),
        AgentRunPhase::Done
    );
    assert_eq!(child_requests(&restarted.h), (1, 1));
    assert!(
        !restarted
            .capacity
            .is_quota_waiting(&restarted.child.to_string())
    );
    through_phase(
        &mut restarted.events,
        restarted.parent,
        AgentRunPhase::Waiting,
    )
    .await;
    restarted
        .runtime
        .send_message(restarted.parent, "Actual follow-up".into())
        .unwrap();
    through_phase(
        &mut restarted.events,
        restarted.parent,
        AgentRunPhase::Waiting,
    )
    .await;
    let parent_bodies: Vec<_> = restarted
        .h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == restarted.h.wire.path())
        .filter(|request| !request.body.to_string().contains(CHILD_PROMPT))
        .map(|request| support::flat_tools_body(request.body))
        .collect();
    assert_eq!(parent_bodies.len(), 3);
    for pair in parent_bodies.windows(2) {
        assert_append_only(Wire::ChatCompletions.protocol(), &pair[0], &pair[1]).unwrap();
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
    }
    restarted.runtime.cancel(restarted.parent).unwrap();
    restarted.runtime.wait(restarted.parent).await.ok();
}

// Given: the same graph, and a planned restart to a different build whose capture is the
//        production one (the child has no provider input, so it has no tool snapshot)
// Then: the capture commits with the child expected, the successor adopts the handoff and
//       activates parent and child from it, and the child is held again in the successor's own
//       registry and sends once the stop is gone; the parent's history stays append-only
#[tokio::test]
async fn a_held_child_is_restored_by_a_planned_restart_to_a_different_build() {
    let restarted =
        planned_restart(old_build().await, Some("different-fixture-build"), false).await;
    lift_and_finish(restarted).await;
}

// Given: the same graph, and a planned restart to the same build
// Then: the same: parent and child activate from the handoff, the child registers in the
//       successor's registry and sends nothing until its stop is gone, and then sends once
#[tokio::test]
async fn a_held_child_is_restored_by_a_planned_restart_to_the_same_build() {
    let restarted = planned_restart(old_build().await, None, false).await;
    lift_and_finish(restarted).await;
}

/// The core reloads its models the way the host does: every replacement is in place, and only
/// then do the limits and stop rules change.
fn with_endpoint(config: &Config, wire: &Harness) -> Config {
    let mut reloaded = config.clone();
    reloaded.providers.get_mut(STOPPED).unwrap().base_url = wire.mock.base_url();
    reloaded
}

fn apply_reload(restarted: &Restarted, config: &Config) {
    let (live, bus) = restarted.live.as_ref().expect("a core with a live model");
    let credentials = Arc::new(
        FileCredentialStore::open(restarted.h._directory.path().join("credentials")).unwrap(),
    );
    let model = runtime::compose::compose_routed_model_shared(
        config,
        routing::ComposeDeps {
            credential_store: credentials,
            event_bus: Some(Arc::clone(bus)),
            env: Arc::new(MapEnv::from_iter([(KEY_ENV, "offline-test-key")])),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions::default(),
        },
        Some(test_support::model_catalog_dir()),
        restarted.capacity.clone(),
    )
    .unwrap();
    live.replace(model);
    restarted.capacity.apply_config(config);
}

// Given: a child held in a restored core whose stopped profile is then served at another
//        endpoint by a reload
// Then: the reload ends the stop (its source changed) and the child sends its task once, to the
//       endpoint in force when it wakes: nothing more goes to the endpoint it was held for
#[tokio::test]
async fn a_restored_held_child_sends_to_the_endpoint_a_reload_set_while_it_waited() {
    let restarted = planned_restart(old_build().await, None, true).await;
    let other = harness_with_wire(
        Wire::ChatCompletions,
        vec![text_response("child done at the new endpoint")],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let reloaded = with_endpoint(&restarted.current, &other);
    apply_reload(&restarted, &reloaded);
    assert_eq!(
        restarted.runtime.wait(restarted.child).await.unwrap(),
        AgentRunPhase::Done
    );
    assert_eq!(
        child_requests(&restarted.h).0,
        0,
        "nothing went to the endpoint the run was held for"
    );
    assert_eq!(
        child_requests(&other),
        (1, 1),
        "the task was sent once, to the new endpoint"
    );
    assert!(
        !restarted
            .capacity
            .is_quota_waiting(&restarted.child.to_string())
    );
    restarted.runtime.cancel(restarted.parent).unwrap();
    restarted.runtime.wait(restarted.parent).await.ok();
}

// Given: a child held in a restored core on the `fallback` profile, whose stop stays
// When: a reload takes `fallback` out of the Worker route (the profile and its rule remain)
// Then: the child does not go on waiting for it: it ends with the reason and sends nothing
#[tokio::test]
async fn a_restored_held_child_whose_member_a_reload_removed_ends_instead_of_waiting() {
    let mut restarted = planned_restart(old_build().await, None, true).await;
    let mut reloaded = restarted.current.clone();
    let mut open = reloaded.routing.routes["orchestrator"][0].clone();
    open.profile = "local".into();
    reloaded.routing.routes.insert("worker".into(), vec![open]);
    assert!(
        reloaded.providers[STOPPED]
            .stop_at_quota_used_percent
            .is_some()
    );
    apply_reload(&restarted, &reloaded);
    let events = through_phase(&mut restarted.events, restarted.child, AgentRunPhase::Error).await;
    let reason = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to: AgentRunPhase::Error,
                reason,
                ..
            }) if run_id == &restarted.child.to_string() => reason.clone(),
            _ => None,
        })
        .expect("the run ends with a reason");
    assert!(reason.contains("no longer in its route"), "{reason}");
    assert_eq!(child_requests(&restarted.h).0, 0, "nothing was sent");
    assert!(
        !restarted
            .capacity
            .is_quota_waiting(&restarted.child.to_string())
    );
    restarted.runtime.cancel(restarted.parent).unwrap();
    restarted.runtime.wait(restarted.parent).await.ok();
}

/// `(input_tokens, cache_read_tokens)` of each request of `run` that completed in `events`.
fn completed(events: &[Event], run: RunId) -> Vec<(u64, u64)> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Provider(ProviderEvent::RequestCompleted {
                run_id: Some(id),
                input_tokens,
                cache_read_tokens,
                ..
            }) if id == &run.to_string() => Some((*input_tokens, *cache_read_tokens)),
            _ => None,
        })
        .collect()
}

/// Reads events until `run` has `count` completed requests.
async fn until_completed(
    events: &mut EventReceiver,
    seen: &mut Vec<Event>,
    run: RunId,
    count: usize,
) {
    while completed(seen, run).len() < count {
        seen.push(events.recv().await.unwrap());
    }
}

/// A held conversation restored by a planned restart sends its first request, takes a reload of
/// its temperature, and answers a follow-up. `endpoint_reload`: the reload that ends the wait
/// serves its profile at another endpoint; otherwise the stop just lifts. Either way both
/// requests go to the one endpoint with the temperature the first was prepared with.
async fn restored_conversation_keeps_its_generation(endpoint_reload: bool) {
    let child_config = RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let mut restarted = planned_restart(old_build_with(child_config).await, None, true).await;
    let child = restarted.child;
    let other = harness_with_wire(
        Wire::ChatCompletions,
        vec![
            text_response("first answer"),
            text_response("second answer"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let serving = if endpoint_reload {
        &other
    } else {
        &restarted.h
    };
    let base = if endpoint_reload {
        with_endpoint(&restarted.current, &other)
    } else {
        restarted.current.clone()
    };
    let mut seen = Vec::new();
    if endpoint_reload {
        apply_reload(&restarted, &base);
    } else {
        set_stop(&restarted.capacity, false);
    }
    until_completed(&mut restarted.events, &mut seen, child, 1).await;

    // A reload of the generation settings after the first answer: the conversation has sent, so
    // its next turn keeps the settings that were sent.
    let mut changed = base.clone();
    changed.agents.worker.base.generation.temperature = Some(0.75);
    apply_reload(&restarted, &changed);
    restarted
        .runtime
        .send_message(child, "Actual follow-up".into())
        .unwrap();
    until_completed(&mut restarted.events, &mut seen, child, 2).await;

    let bodies: Vec<_> = serving
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == serving.wire.path())
        .filter(|request| request.body.to_string().contains(CHILD_PROMPT))
        .map(|request| support::flat_tools_body(request.body))
        .collect();
    assert_eq!(bodies.len(), 2, "two turns of the one run");
    if endpoint_reload {
        assert_eq!(
            child_requests(&restarted.h).0,
            0,
            "none to the old endpoint"
        );
    }
    for body in &bodies {
        assert_eq!(body["temperature"], serde_json::json!(0.25), "{body}");
    }
    assert_append_only(Wire::ChatCompletions.protocol(), &bodies[0], &bodies[1]).unwrap();
    for field in ["model", "tools", "temperature"] {
        assert_eq!(bodies[0][field], bodies[1][field], "{field}");
    }
    let follow_up = |body: &serde_json::Value| body.to_string().matches("Actual follow-up").count();
    assert_eq!((follow_up(&bodies[0]), follow_up(&bodies[1])), (0, 1));
    let usage = completed(&seen, child);
    assert_eq!(usage.len(), 2, "{usage:?}");
    assert!(
        usage[1].1 >= usage[0].0,
        "the second turn reads the whole first input from the cache: {usage:?}"
    );
    restarted.runtime.cancel(restarted.parent).unwrap();
    restarted.runtime.wait(restarted.parent).await.ok();
}

// Given: a held conversation restored by a planned restart, woken by a reload that serves its
//        profile at another endpoint
// Then: its first request goes to the new endpoint and none to the old, and a later reload of
//       its temperature changes nothing it sends: same run, same prefix, same settings, and the
//       cache of the new endpoint is reused
#[tokio::test]
async fn a_restored_conversation_woken_by_an_endpoint_reload_keeps_that_generation() {
    restored_conversation_keeps_its_generation(true).await;
}

// Given: the same, woken by the quota recovering alone
// Then: the same
#[tokio::test]
async fn a_restored_conversation_woken_by_a_recovery_keeps_its_generation() {
    restored_conversation_keeps_its_generation(false).await;
}
