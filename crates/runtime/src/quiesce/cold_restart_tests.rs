//! Logical cold activation uses real instance/lease proof and writer seals.
//! Signal handling and process exit remain product tests in the next PR.
use super::fixture::Fixture;
use super::*;
use crate::{AgentRuntime, ColdRestartBoot, RestartAdoptionFailure};
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};
use storage::recovery::restart::{
    RestartMetadata, RestartMutation, RestartPhase, RestartPurpose,
    clean_stop::{GenuineSeal, Inventory, SealCommit},
};

struct ColdFixture {
    old: Fixture,
    runtime: AgentRuntime,
    instance: Arc<Instance>,
}

/// The tool-wave fixture normally returns ToolUse, even for an empty wave.
/// An archived idle chat needs an actual completed assistant response instead.
struct ArchiveModel(Arc<super::fixture::GateModel>);

#[async_trait::async_trait]
impl crate::AgentModel for ArchiveModel {
    fn selected_model(&self, role: crate::Role, preference: Option<&str>) -> String {
        self.0.selected_model(role, preference)
    }

    fn checkpoint_provider_input(&self, run: &str) -> Option<ProviderInput> {
        self.0.checkpoint_provider_input(run)
    }

    async fn complete(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: crate::Role,
        messages: &[providers::Message],
        tools: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        let mut response = self.0.complete(invocation, role, messages, tools).await?;
        response.finish_reason = providers::FinishReason::Stop;
        response.message.content = vec![providers::ContentBlock::Text {
            text: "Waiting for input".into(),
        }];
        Ok(response)
    }
}

impl ColdFixture {
    fn new() -> Self {
        let old = Fixture::new(0);
        let instance = Self::instance(&old);
        let runtime = Self::runtime(&old);
        Self {
            old,
            runtime,
            instance,
        }
    }

    fn instance(f: &Fixture) -> Arc<Instance> {
        let config = ConfigIdentity::new(&f._dir.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        Arc::new(Instance::acquire(&launch, f._dir.sockets()).unwrap())
    }

    fn runtime(f: &Fixture) -> AgentRuntime {
        let bus = Arc::new(event_bus::EventBus::new(256));
        AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            f.model.clone(),
        )
        .with_run_store(RunStore::open(&f.config, f._storage.handle()).unwrap())
    }

    fn boot(&self, runtime: &AgentRuntime, epoch: u64) -> ColdRestartBoot {
        let root = self.old._dir.path().join("ownership");
        let leases =
            storage::shared_with_wait(&self.old.config.db_path, &root, Duration::ZERO).unwrap();
        runtime
            .prepare_clean_cold_boot(
                self.instance.cold_boot_proof(epoch).unwrap(),
                leases
                    .recovery_startup_complete(&self.old.config.db_path, &root)
                    .unwrap(),
                &root,
                5,
            )
            .unwrap()
    }

    fn db(&self) -> storage::Database {
        storage::Database::open_read_only(&self.old.config.db_path).unwrap()
    }

    fn metadata(&self, id: &str) -> RestartMetadata {
        RestartMetadata {
            restart_id: id.into(),
            capture_id: format!("{id}-capture"),
            config_identity: self.instance.identity.clone(),
            old_epoch: 1,
            old_build: core_instance::handoff::running_elf_identity().unwrap(),
            purpose: RestartPurpose::CleanStop,
            handoff_version: core_instance::handoff::HANDOFF_FORMAT_VERSION,
            snapshot_version: 5,
            storage_version: *storage::supported_schema_versions().unwrap().end(),
            old_builtin_tool_names: self.old.runtime.restart_builtin_tool_names(),
            old_compiled_catalog_fingerprint: None,
            new_compiled_catalog_fingerprint: None,
            old_effective_tools_fingerprint: None,
            new_effective_tools_fingerprint: None,
        }
    }

    fn seal(&mut self, id: &str) -> GenuineSeal {
        let writer = self.old._storage.handle();
        let mut tx = writer
            .mutate_restart(
                id.into(),
                None,
                RestartMutation::Create(Box::new(self.metadata(id))),
            )
            .unwrap();
        for mutation in [
            RestartMutation::BeginCleanCapture {
                expected: vec![],
                inventory: Inventory {
                    members: vec![],
                    edges: vec![],
                    excluded: vec![],
                },
            },
            RestartMutation::Commit,
        ] {
            tx = writer
                .mutate_restart(id.into(), Some(tx.revision), mutation)
                .unwrap();
        }
        let commit = SealCommit::new(Instant::now() + Duration::from_secs(75));
        writer.barrier_for_clean_stop(&commit).unwrap();
        writer
            .mutate_restart(
                id.into(),
                Some(tx.revision),
                RestartMutation::SealCleanStop {
                    capture_digest: tx.manifest_digest.unwrap(),
                    commit,
                },
            )
            .unwrap();
        let seal = self
            .db()
            .read_clean_stop_seal(id, *storage::supported_schema_versions().unwrap().end())
            .unwrap();
        // Seal is the predecessor writer's last write. A cold successor needs
        // a fresh writer even in this logical, single-process fixture.
        self.old._storage = storage::Storage::open(self.old.config.clone()).unwrap();
        self.runtime = Self::runtime(&self.old);
        seal
    }

    async fn seal_initial_run(&mut self) -> (RunId, GenuineSeal) {
        let run = self.old.start();
        let seal = self.seal_run(run, ResumePolicy::CoreOwned).await;
        (run, seal)
    }

    async fn capture_run(
        &mut self,
        run: RunId,
        policy: ResumePolicy,
        id: &str,
    ) -> storage::recovery::restart::RestartTransaction {
        let attempt = self.old.runtime.begin_clean_stop().unwrap();
        self.old.runtime.wait_quiesced().await.unwrap();
        self.old
            .runtime
            .interrupt_clean_stop(
                &attempt,
                tokio::time::Instant::now() + Duration::from_secs(75),
            )
            .unwrap();
        let capture = self
            .old
            .runtime
            .reserve_clean_stop_capture(&attempt)
            .unwrap();
        self.old.runtime.retire_clean_stop(&attempt).unwrap();
        self.old.runtime.join_clean_stop_runs().await.unwrap();
        let writer = self.old._storage.handle();
        let tx = writer
            .mutate_restart(
                id.into(),
                None,
                RestartMutation::Create(Box::new(self.metadata(id))),
            )
            .unwrap();
        let tx = self
            .old
            .runtime
            .write_clean_stop_capture(
                &capture,
                &BTreeMap::from([(
                    run,
                    RecoveryRecipe {
                        settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                        policy,
                        goal_id: None,
                        team: None,
                        lane: None,
                        descriptor: None,
                    },
                )]),
                &BTreeSet::new(),
                tx,
            )
            .unwrap();
        assert_eq!(tx.expected.len(), 1, "{tx:?}");
        tx
    }

    async fn seal_run(&mut self, run: RunId, policy: ResumePolicy) -> GenuineSeal {
        let tx = self.capture_run(run, policy, "initial").await;
        let writer = self.old._storage.handle();
        let commit = SealCommit::new(Instant::now() + Duration::from_secs(75));
        writer.barrier_for_clean_stop(&commit).unwrap();
        writer
            .mutate_restart(
                "initial".into(),
                Some(tx.revision),
                RestartMutation::SealCleanStop {
                    capture_digest: tx.manifest_digest.unwrap(),
                    commit,
                },
            )
            .unwrap();
        let seal = self
            .db()
            .read_clean_stop_seal(
                "initial",
                *storage::supported_schema_versions().unwrap().end(),
            )
            .unwrap();
        self.old._storage = storage::Storage::open(self.old.config.clone()).unwrap();
        self.runtime = Self::runtime(&self.old);
        seal
    }

    fn startup(&self) -> (storage::RecoveryStartupComplete, std::path::PathBuf) {
        let root = self.old._dir.path().join("ownership");
        let leases =
            storage::shared_with_wait(&self.old.config.db_path, &root, Duration::ZERO).unwrap();
        (
            leases
                .recovery_startup_complete(&self.old.config.db_path, &root)
                .unwrap(),
            root,
        )
    }

    fn authority(run: RunId) -> crate::CurrentRecoveryAuthority {
        crate::CurrentRecoveryAuthority {
            members: BTreeMap::from([(
                run,
                crate::RunConfig {
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )]),
        }
    }
}

#[tokio::test]
async fn cold_seal_claim_and_activation_resume_an_initial_run_only_after_full_ack() {
    let mut f = ColdFixture::new();
    let (run, seal) = f.seal_initial_run().await;
    let boot = f.boot(&f.runtime, 2);
    let storage_boot = boot.storage_evidence().clone();
    let readback_seal = f
        .db()
        .read_clean_stop_seal(
            "initial",
            *storage::supported_schema_versions().unwrap().end(),
        )
        .unwrap();
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let (startup, root) = f.startup();
    let paused = f
        .runtime
        .prepare_component(&plan.components[0], startup, &root)
        .unwrap();
    let claim = paused.claim().clone();
    drop(paused);
    let (startup, root) = f.startup();
    let proof = f
        .old
        ._storage
        .handle()
        .validate_prepared_claim(claim.claim_id.clone(), &startup, &root)
        .unwrap();
    let authority = ColdFixture::authority(run);
    let mut paused = f
        .runtime
        .adopt_prepared_claim(proof, startup, &root, &authority)
        .unwrap();
    assert_eq!(paused.claim(), &claim);
    assert!(f.runtime.list_agents().is_empty());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
    f.runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let reservation = f
        .runtime
        .reserve_automatic_activation(&plan.components[0].manifest_id)
        .unwrap();
    let (runs, active) = f
        .runtime
        .activate_component(paused, authority, reservation)
        .unwrap();
    active.release();
    assert_eq!(runs, vec![run]);
    f.old.model.entered.notified().await;
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 1);
    let current = f.db().resume_intent(&run.to_string()).unwrap().unwrap();
    assert_eq!(current.incarnation, claim.members[0].new_incarnation);
    assert!(
        f.db()
            .adopted_clean_stop(&storage_boot, &readback_seal, false)
            .is_ok()
    );
    assert!(!f.runtime.has_planned_restart_handoff());
    f.runtime.cancel(run).unwrap();
    f.runtime.wait(run).await.unwrap();
}

#[tokio::test]
async fn cold_activation_rechecks_current_authority_without_publishing_a_task() {
    let mut f = ColdFixture::new();
    let (run, seal) = f.seal_initial_run().await;
    let boot = f.boot(&f.runtime, 2);
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    let (startup, root) = f.startup();
    let mut paused = f
        .runtime
        .prepare_component(&plan.components[0], startup, &root)
        .unwrap();
    let claim = paused.claim().clone();
    f.runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let mut authority = ColdFixture::authority(run);
    authority.members.get_mut(&run).unwrap().project_root = Some(f.old._dir.path().join("changed"));
    let reservation = f
        .runtime
        .reserve_automatic_activation(&plan.components[0].manifest_id)
        .unwrap();
    assert!(
        f.runtime
            .activate_component(paused, authority, reservation)
            .is_err()
    );
    assert!(f.runtime.list_agents().is_empty());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.db()
            .recovery_claims()
            .unwrap()
            .iter()
            .find(|c| c.claim_id == claim.claim_id)
            .unwrap()
            .state,
        RecoveryClaimState::Prepared,
    );
}

#[tokio::test]
async fn cold_archive_retention_publishes_only_a_passive_endpoint() {
    let mut f = ColdFixture::new();
    let executor = f.old.runtime.shared.executor.lock().unwrap().clone();
    f.old.runtime = AgentRuntime::new(
        f.old.runtime.shared.bus.clone(),
        executor,
        Arc::new(ArchiveModel(f.old.model.clone())),
    )
    .with_run_store(RunStore::open(&f.old.config, f.old._storage.handle()).unwrap());
    let project = f.old._dir.path().canonicalize().unwrap();
    let mut events = f.old.runtime.shared.bus.subscribe();
    let run = f
        .old
        .runtime
        .delegate_chat(
            "cold-archive",
            crate::Role::Orchestrator,
            "work".into(),
            crate::RunConfig {
                project_root: Some(project.clone()),
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    f.old.model.entered.notified().await;
    f.old.model.release.add_permits(1);
    loop {
        let event = events.recv().await.unwrap();
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            ..
        }) = event.kind
        {
            if run_id == run.to_string() {
                assert!(!matches!(
                    to,
                    event_bus::AgentRunPhase::Done
                        | event_bus::AgentRunPhase::Error
                        | event_bus::AgentRunPhase::Stopped
                ));
                if to == event_bus::AgentRunPhase::Waiting {
                    break;
                }
            }
        }
    }
    f.old
        ._storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: "cold-archive".into(),
            root_run_id: Some(run.to_string()),
            project_id: Some("cold-project".into()),
            project_root: Some(project.to_str().unwrap().into()),
            archived: Some(true),
            archive_revision: 1,
            ..Default::default()
        }])
        .unwrap();
    let thread = f
        .db()
        .archived_waiting_thread("cold-archive", &run.to_string())
        .unwrap()
        .unwrap();
    let seal = f
        .seal_run(
            run,
            ResumePolicy::CoreOwnedArchivedWaiting {
                thread: thread.clone(),
            },
        )
        .await;
    let boot = f.boot(&f.runtime, 2);
    let storage_boot = boot.storage_evidence().clone();
    let readback_seal = f
        .db()
        .read_clean_stop_seal(
            "initial",
            *storage::supported_schema_versions().unwrap().end(),
        )
        .unwrap();
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let manifest = &plan.components[0].manifest_id;
    let reservation = f.runtime.reserve_automatic_activation(manifest).unwrap();
    let mut wrong_scope = thread.clone();
    wrong_scope.project_id = "different-project".into();
    assert!(
        f.runtime
            .retain_planned_archived_waiting(manifest, &reservation, wrong_scope)
            .is_err()
    );
    assert!(f.runtime.retained_waiting_family("cold-archive").is_empty());
    assert!(f.runtime.inspect_agent(run).is_err());
    assert!(f.db().recovery_claims().unwrap().is_empty());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 1);
    assert!(
        f.runtime
            .retain_planned_archived_waiting(manifest, &reservation, thread.clone())
            .unwrap()
    );
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 1);
    assert!(f.db().recovery_claims().unwrap().is_empty());
    assert_eq!(f.runtime.retained_waiting_family("cold-archive")[0].0, run);
    assert_eq!(
        f.runtime.inspect_agent(run).unwrap().phase,
        event_bus::AgentRunPhase::Waiting
    );
    assert!(!f.runtime.has_planned_restart_handoff());
    assert!(
        f.db()
            .adopted_clean_stop(&storage_boot, &readback_seal, true)
            .is_ok()
    );
    let (startup, root) = f.startup();
    assert!(
        f.runtime
            .prepare_component(&plan.components[0], startup, &root)
            .is_err()
    );
    assert!(
        f.runtime
            .retain_planned_archived_waiting(manifest, &reservation, thread)
            .is_err()
    );
    drop(reservation);
    f.runtime.cancel(run).unwrap();
    assert!(f.runtime.retained_waiting_family("cold-archive").is_empty());
}

#[tokio::test]
async fn cold_authority_does_not_admit_another_transactions_capture_or_lane() {
    let mut f = ColdFixture::new();
    let seal = f.seal("clean");
    f.old.runtime = ColdFixture::runtime(&f.old);
    let run = f.old.start();
    let partial = f.capture_run(run, ResumePolicy::CoreOwned, "partial").await;
    let manifest = partial.components[0].manifest_id.clone();
    let independent = f.runtime.shared.run_ids.next();
    let writer = f.old._storage.handle();
    for (id, seed) in [("graph-owned-lane", run), ("independent-lane", independent)] {
        writer
            .create_lane(storage::lanes::NewLane {
                lane_id: id.into(),
                thread_id: format!("{id}-thread"),
                origin_thread_id: "origin".into(),
                origin_run_id: f.runtime.shared.run_ids.next().to_string(),
                creation_key: id.into(),
                brief: event_bus::lane::LaneBrief {
                    objective: "Independent first launch".into(),
                    acceptance_criteria: vec!["Observe the provider request".into()],
                    verification_requirements: Default::default(),
                    inputs: vec![],
                    deliverables: vec![],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: event_bus::lane::LanePolicy::Attached,
                },
                start_seed: serde_json::json!({"run_id": seed, "project_root": null}).to_string(),
                project_id: None,
                project_root: None,
                title: None,
                at_ns: 1,
            })
            .unwrap();
    }
    let boot = f.boot(&f.runtime, 2);
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    assert!(plan.components.is_empty(), "{plan:?}");
    assert!(
        plan.report.blocked.iter().any(|outcome| {
            outcome.manifest_id.as_deref() == Some(&manifest)
                && outcome.reason == RecoveryReason::PlannedAdoptionRequired
        }),
        "{plan:?}"
    );
    let component = RecoveryComponent {
        manifest_id: manifest,
        runs: vec![run],
        required_authority: vec![],
    };
    let (startup, root) = f.startup();
    assert!(
        f.runtime
            .prepare_component(&component, startup, &root)
            .is_err()
    );
    assert!(f.db().recovery_claims().unwrap().is_empty());
    assert_eq!(
        f.db().restart_transaction("partial").unwrap().unwrap(),
        partial
    );
    assert!(f.runtime.list_agents().is_empty());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
    f.runtime.fence_graph_lane_recovery().unwrap();
    assert!(f.runtime.fence_graph_lane_recovery().is_err());
    assert_eq!(f.runtime.recover_unstarted_lanes().unwrap(), [independent]);
    f.old.model.entered.notified().await;
    f.runtime.cancel(independent).unwrap();
    f.runtime.wait(independent).await.unwrap();
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 1);
    assert!(f.runtime.inspect_agent(run).is_err());
    assert_eq!(
        writer.lane("graph-owned-lane").unwrap().unwrap().generation,
        0
    );
}

#[tokio::test]
async fn cold_boot_rejects_leases_from_another_database_or_root() {
    for wrong_db in [false, true] {
        let f = ColdFixture::new();
        let root = f.old._dir.path().join("ownership");
        let other_root = f.old._dir.path().join("other-ownership");
        let other_db = f.old._dir.path().join("other.db");
        let (lease_db, lease_root) = if wrong_db {
            (&other_db, &root)
        } else {
            (&f.old.config.db_path, &other_root)
        };
        let leases = storage::shared_with_wait(lease_db, lease_root, Duration::ZERO).unwrap();
        let startup = leases
            .recovery_startup_complete(lease_db, lease_root)
            .unwrap();
        assert!(
            f.runtime
                .prepare_clean_cold_boot(f.instance.cold_boot_proof(2).unwrap(), startup, &root, 5)
                .is_err()
        );
        assert!(!f.runtime.has_planned_restart_handoff());
        assert!(f.runtime.recovery_plan().unwrap().components.is_empty());
        assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn cold_seal_adoption_is_not_planned_handoff_or_provider_admission() {
    let mut f = ColdFixture::new();
    let seal = f.seal("clean");
    let boot = f.boot(&f.runtime, 2);
    let expected_build = boot.storage_evidence().identity().build.clone();
    assert_eq!(
        f.runtime
            .inspect_clean_stop_seals(boot.storage_evidence())
            .unwrap(),
        vec![seal]
    );
    let seal = f
        .db()
        .read_clean_stop_seal(
            "clean",
            *storage::supported_schema_versions().unwrap().end(),
        )
        .unwrap();
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let tx = f.db().restart_transaction("clean").unwrap().unwrap();
    assert_eq!(tx.phase, RestartPhase::Adopted);
    assert_eq!(tx.adopted_epoch, Some(2));
    assert_eq!(tx.adopted_build.as_deref(), Some(expected_build.as_str()));
    assert!(!f.runtime.has_planned_restart_handoff());
    assert!(f.runtime.adopted_restart_transaction().is_err());
    assert!(f.runtime.require_planned_manifest("any").is_err());
    assert!(f.runtime.quarantine_cold_restarts().is_err());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cold_seal_adoption_reads_back_lost_ack_and_retries_only_the_same_seal() {
    for after_commit in [false, true] {
        let mut f = ColdFixture::new();
        let seal = f.seal("clean");
        let revision = seal.revision();
        let boot = f.boot(&f.runtime, 2);
        f.old
            ._storage
            .handle()
            .inject_restart_write_fault(after_commit)
            .unwrap();
        let result = f.runtime.adopt_clean_restart(boot, seal);
        if after_commit {
            result.unwrap();
        } else {
            let failed = result.unwrap_err();
            assert!(matches!(
                failed.failure,
                RestartAdoptionFailure::Unconfirmed
            ));
            assert_eq!(
                f.db()
                    .restart_transaction("clean")
                    .unwrap()
                    .unwrap()
                    .revision,
                revision
            );
            assert!(f.runtime.recovery_plan().unwrap().components.is_empty());
            f.runtime
                .adopt_clean_restart(failed.boot, failed.seal)
                .unwrap();
        }
        let tx = f.db().restart_transaction("clean").unwrap().unwrap();
        assert_eq!(tx.phase, RestartPhase::Adopted);
        assert_eq!(tx.revision, revision + 1);
        assert!(!f.runtime.has_planned_restart_handoff());
        assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn cold_seal_authority_is_bound_to_the_runtime_and_cannot_be_consumed_twice() {
    let mut f = ColdFixture::new();
    let seal = f.seal("clean");
    let stale_seals = [2, 3].map(|epoch| {
        let seal = f
            .db()
            .read_clean_stop_seal(
                "clean",
                *storage::supported_schema_versions().unwrap().end(),
            )
            .unwrap();
        (epoch, seal)
    });
    let boot = f.boot(&f.runtime, 2);
    let foreign = ColdFixture::runtime(&f.old);
    let failed = foreign.adopt_clean_restart(boot, seal).unwrap_err();
    assert!(matches!(failed.failure, RestartAdoptionFailure::Rejected));
    assert_eq!(
        f.db().restart_transaction("clean").unwrap().unwrap().phase,
        RestartPhase::Sealed
    );
    f.runtime
        .adopt_clean_restart(failed.boot, failed.seal)
        .unwrap();
    let before = f.db().restart_transaction("clean").unwrap().unwrap();
    // Drop the successful runtime and acquire genuine new lifetime locks. A
    // repeated epoch/build is not proof that a fresh boot attempted the CAS.
    f.runtime = foreign;
    for (epoch, stale_seal) in stale_seals {
        drop(f.instance);
        f.instance = ColdFixture::instance(&f.old);
        let next = f.boot(&f.runtime, epoch);
        assert!(
            f.runtime
                .inspect_clean_stop_seals(next.storage_evidence())
                .unwrap()
                .is_empty()
        );
        let failed = f.runtime.adopt_clean_restart(next, stale_seal).unwrap_err();
        assert!(matches!(failed.failure, RestartAdoptionFailure::Rejected));
    }
    assert_eq!(
        f.db().restart_transaction("clean").unwrap().unwrap(),
        before
    );
    assert!(!f.runtime.has_planned_restart_handoff());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ambiguous_clean_seals_cannot_install_runtime_authority() {
    let mut f = ColdFixture::new();
    let first = f.seal("a");
    f.seal("b");
    let boot = f.boot(&f.runtime, 2);
    let candidates = f
        .runtime
        .inspect_clean_stop_seals(boot.storage_evidence())
        .unwrap();
    assert_eq!(candidates.len(), 2);
    let failed = f.runtime.adopt_clean_restart(boot, first).unwrap_err();
    assert!(matches!(failed.failure, RestartAdoptionFailure::Rejected));
    f.old
        ._storage
        .handle()
        .quarantine_ambiguous_clean_stops(
            failed.boot.storage_evidence().clone(),
            candidates
                .iter()
                .map(|seal| (seal.id().into(), seal.revision()))
                .collect(),
        )
        .unwrap();
    assert!(
        f.runtime
            .inspect_clean_stop_seals(failed.boot.storage_evidence())
            .unwrap()
            .is_empty()
    );
    for id in ["a", "b"] {
        assert_eq!(
            f.db().restart_transaction(id).unwrap().unwrap().phase,
            RestartPhase::Invalidated
        );
    }
    assert!(!f.runtime.has_planned_restart_handoff());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0);
}
