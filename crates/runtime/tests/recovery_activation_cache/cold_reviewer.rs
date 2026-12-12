//! A final Reviewer that has sent is restored through the real cold-boot gate while the profile it
//! works on is stopped by its quota rule. Restoring is a re-admission: the Reviewer keeps its
//! member and its sent input, so the wire prefix and the cache hit continue. Only a new Reviewer
//! avoids the stopped profile.
use super::cold_chat::seal_chat;
use super::*;
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use runtime::AgentInvocationContext;
use std::time::Duration;

const THREAD: &str = "cold-reviewer";
const SNAPSHOT_VERSION: u32 = 5;
const RULE_PROFILE: &str = "local";

fn reviewer_config(run_config: &mut RunConfig) {
    run_config.review_basis = Some(runtime::ReviewBasis {
        worker: RunId::new(1),
        models: vec![config::ChainEntryConfig {
            route: "reviewer".into(),
            when_unavailable: config::ChainWhenUnavailable::NextPool,
            ..Default::default()
        }],
    });
}

fn stop(capacity: &runtime::ProviderCapacity, profile: &str) {
    let (version, applied) = capacity.applied_stop_profiles();
    assert!(applied.contains_key(profile), "the rule is applied");
    assert!(capacity.replace_quota_stops(
        version,
        [(profile.to_owned(), "quota 92% ≥ 90%".to_owned())].into()
    ));
}

#[tokio::test]
async fn a_sent_reviewer_restored_by_the_cold_gate_keeps_a_stopped_member_and_its_wire_prefix() {
    let h = harness_with_wire(
        Wire::ChatCompletions,
        vec![
            text_response("first review"),
            text_response("resumed review"),
            text_response("next review"),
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
            .filter(|request| request.path == Wire::ChatCompletions.path())
            .map(|request| super::flat_tools_body(request.body))
            .collect::<Vec<_>>()
    };
    let mut current = settings(&h);
    current.agents.reviewer.base.generation.max_tokens = Some(321);
    current
        .providers
        .get_mut(RULE_PROFILE)
        .unwrap()
        .stop_at_quota_used_percent = Some(90);
    current
        .routing
        .routes
        .get_mut("reviewer")
        .unwrap()
        .push(config::RouteCandidateConfig {
            profile: "fallback".into(),
            model: None,
            auto: false,
            daybreak: Default::default(),
            speed: Default::default(),
        });
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("cold-reviewer.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();

    // The Reviewer chooses its member while nothing is stopped, and sends.
    let old_capacity = runtime::ProviderCapacity::from_config(&current);
    CAPACITY.with(|slot| *slot.borrow_mut() = Some(old_capacity));
    let (old, old_model, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    let mut run_config = RunConfig {
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    reviewer_config(&mut run_config);
    let run = old
        .delegate_chat(
            THREAD,
            Role::Reviewer,
            "Review the work".into(),
            run_config.clone(),
        )
        .unwrap();
    let mut trace = through_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let before = request_bodies();
    assert_eq!(before.len(), 1);
    let pins = old_model.route_pins(&run.to_string());
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].position, 0, "an open head is chosen first");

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
    let manifest = &sealed.components[0].manifest_id;
    drop(old);
    storage.close();

    // The successor already judges the Reviewer's profile stopped when it restores the run.
    let storage = storage::Storage::open(config.clone()).unwrap();
    let new_capacity = runtime::ProviderCapacity::from_config(&current);
    CAPACITY.with(|slot| *slot.borrow_mut() = Some(new_capacity.clone()));
    let (new, new_model, mut events) =
        process_with_read(&h, &current, &storage, &config, Arc::new(BulkRead));
    stop(&new_capacity, RULE_PROFILE);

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
        members: BTreeMap::from([(run, run_config.clone())]),
    };
    let prepared = new
        .prepare_component(component, startup.try_clone().unwrap(), &ownership)
        .unwrap();
    let claim = prepared.claim().clone();
    drop(prepared);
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

    // The restored Reviewer is admitted again on the member it had: a stopped profile does not move it.
    assert_eq!(new_model.route_pins(&run.to_string()), pins);
    assert!(new_capacity.quota_stop(RULE_PROFILE).is_some());
    for text in ["Continue the review", "One more point"] {
        new.send_message(run, text.into()).unwrap();
        trace.extend(through_phase(&mut events, run, AgentRunPhase::Waiting).await);
    }
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = request_bodies();
    assert_eq!(requests.len(), 3);
    assert_eq!(&requests[..1], before);
    let usage = completed_requests(&trace, run);
    assert_eq!(usage.len(), requests.len());
    for index in [1, 2] {
        assert_append_only(
            Wire::ChatCompletions.protocol(),
            &requests[index - 1],
            &requests[index],
        )
        .unwrap();
        assert_eq!(requests[index]["tools"], before[0]["tools"]);
        let prefix = before[0]["messages"].as_array().unwrap();
        assert!(
            requests[index]["messages"]
                .as_array()
                .unwrap()
                .starts_with(prefix)
        );
        assert!(usage[index - 1].0 > 0);
        assert_eq!(
            usage[index].1,
            usage[index - 1].0,
            "the cache prefix is reused"
        );
    }
    assert_eq!(h.mock.remaining_scripts(), 0);

    // A Reviewer that has not sent avoids the same stopped profile.
    let fresh = AgentInvocationContext {
        run_id: "fresh-reviewer".into(),
        review_basis: run_config.review_basis.clone(),
        ..Default::default()
    };
    new_model.admit(&fresh, Role::Reviewer).await.unwrap();
    assert_eq!(new_model.route_pins("fresh-reviewer")[0].position, 1);
}
