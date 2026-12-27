//! Logical cold activation uses real instance/lease proof and writer seals.
//! Signal handling and process exit remain product tests in the next PR.
use super::fixture::Fixture;
use super::*;
use crate::{AgentRuntime, ColdRestartBoot, RestartAdoptionFailure};
use core_instance::{ConfigIdentity, Instance, LaunchGuard};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};
use storage::recovery::restart::{
    RestartDisposition, RestartMetadata, RestartMutation, RestartPhase, RestartPurpose,
    RestartTransaction,
    clean_stop::{GenuineSeal, Inventory, SealCommit},
};

const FIXTURE_BUDGET: Duration = Duration::from_secs(24 * 60 * 60);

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
    fn validate_checkpoint_compatibility(
        &self,
        invocation: &crate::AgentInvocationContext,
        role: crate::Role,
        pins: &[crate::RoutePinRecord],
        input: Option<&ProviderInput>,
    ) -> Result<(), crate::RuntimeError> {
        self.0
            .validate_checkpoint_compatibility(invocation, role, pins, input)
    }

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
        let tools = crate::edit_tools::for_model(self, tools);
        let mut response = self.0.complete(invocation, role, messages, &tools).await?;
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
            old_build: core_instance::running_build_identity().unwrap(),
            purpose: RestartPurpose::CleanStop,
            handoff_version: core_instance::HANDOFF_FORMAT_VERSION,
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
        let commit = SealCommit::new(Instant::now() + FIXTURE_BUDGET);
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
    ) -> RestartTransaction {
        self.capture_runs(BTreeMap::from([(run, policy)]), id).await
    }

    async fn capture_runs(
        &mut self,
        runs: BTreeMap<RunId, ResumePolicy>,
        id: &str,
    ) -> RestartTransaction {
        let count = runs.len();
        let tx = self.capture_runs_unchecked(runs, id).await;
        assert_eq!(tx.expected.len(), count, "{tx:?}");
        tx
    }

    /// [`Self::capture_runs`] for a graph the capture may exclude.
    async fn capture_runs_unchecked(
        &mut self,
        runs: BTreeMap<RunId, ResumePolicy>,
        id: &str,
    ) -> RestartTransaction {
        let attempt = self.old.runtime.begin_clean_stop().unwrap();
        self.old.runtime.wait_quiesced().await.unwrap();
        self.old
            .runtime
            .interrupt_clean_stop(&attempt, tokio::time::Instant::now() + FIXTURE_BUDGET)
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
        let recipes = runs
            .into_iter()
            .map(|(run, policy)| {
                (
                    run,
                    RecoveryRecipe {
                        settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                        policy,
                        goal_id: None,
                        lane: None,
                        descriptor: None,
                    },
                )
            })
            .collect();
        self.old
            .runtime
            .write_clean_stop_capture(&capture, &recipes, &BTreeSet::new(), &BTreeSet::new(), tx)
            .unwrap()
    }

    async fn seal_run(&mut self, run: RunId, policy: ResumePolicy) -> GenuineSeal {
        let tx = self.capture_run(run, policy, "initial").await;
        self.seal_capture(tx)
    }

    fn seal_capture(&mut self, tx: RestartTransaction) -> GenuineSeal {
        let id = tx.metadata.restart_id;
        let writer = self.old._storage.handle();
        let commit = SealCommit::new(Instant::now() + FIXTURE_BUDGET);
        writer.barrier_for_clean_stop(&commit).unwrap();
        writer
            .mutate_restart(
                id.clone(),
                Some(tx.revision),
                RestartMutation::SealCleanStop {
                    capture_digest: tx.manifest_digest.unwrap(),
                    commit,
                },
            )
            .unwrap();
        let seal = self
            .db()
            .read_clean_stop_seal(&id, *storage::supported_schema_versions().unwrap().end())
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
    super::recovery_06a_tests::assert_component_matches_plan(&f.runtime);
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

#[derive(Clone, Copy, Debug)]
enum SiblingWrite {
    None,
    HealthyRelease,
    Stop,
    StopThenRelease,
    Terminal,
    Tombstone,
    ManifestSupersede,
    ManifestDelete,
    SnapshotHeader,
    FollowUp,
}

async fn exercise_sibling_write(write: SiblingWrite) {
    let mut f = ColdFixture::new();
    let a = f.old.start();
    let b = f.old.start();
    let follow_up = "captured-follow-up";
    if matches!(write, SiblingWrite::SnapshotHeader | SiblingWrite::FollowUp) {
        f.old.runtime.begin_clean_stop().unwrap();
        f.old
            .runtime
            .send_user_input(a, "queued".into(), Some(follow_up.into()))
            .unwrap();
    }
    let tx = f
        .capture_runs(
            BTreeMap::from([(a, ResumePolicy::CoreOwned), (b, ResumePolicy::CoreOwned)]),
            "siblings",
        )
        .await;
    let a_member = tx
        .expected
        .iter()
        .find(|m| m.run_id == a.to_string())
        .unwrap();
    if matches!(write, SiblingWrite::SnapshotHeader | SiblingWrite::FollowUp) {
        assert!(a_member.clean_snapshot_header_revision.is_some());
        assert_eq!(a_member.pending_follow_up_ids, [follow_up]);
    }
    let seal = f.seal_capture(tx);
    let boot = f.boot(&f.runtime, 2);
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 2);
    let prepare = |run| {
        let component = plan.components.iter().find(|c| c.runs == [run]).unwrap();
        let (startup, root) = f.startup();
        f.runtime
            .prepare_component(component, startup, &root)
            .unwrap()
    };
    let a_claim = prepare(a);
    let mut b_claim = prepare(b);
    f.runtime
        .restore_relations_and_continuations(&mut b_claim)
        .unwrap();
    let reservation = f
        .runtime
        .reserve_automatic_activation(&b_claim.claim().manifest_id)
        .unwrap();
    let writer = f.old._storage.handle();
    let run = a.to_string();
    match write {
        SiblingWrite::None => (),
        SiblingWrite::HealthyRelease => f
            .runtime
            .release_prepared_component(&a_claim, "manual retry")
            .unwrap(),
        SiblingWrite::Stop | SiblingWrite::StopThenRelease => {
            f.runtime.stop(a, crate::StopScope::SelfOnly).unwrap();
            let intent =
                ResumeIntent::decode(f.db().resume_intent(&run).unwrap().unwrap()).unwrap();
            assert_eq!(intent.stop_reason, Some(StopReason::OperatorStopped));
            if matches!(write, SiblingWrite::StopThenRelease) {
                assert_eq!(
                    f.db()
                        .restart_transaction("siblings")
                        .unwrap()
                        .unwrap()
                        .phase,
                    RestartPhase::Invalidated
                );
                f.runtime
                    .release_prepared_component(&a_claim, "stopped")
                    .unwrap();
            }
        }
        SiblingWrite::Terminal => {
            let mut record = f.db().resume_intent(&run).unwrap().unwrap();
            let mut intent = ResumeIntent::decode(record.clone()).unwrap();
            intent.active = false;
            intent.stop_reason = Some(StopReason::Terminal);
            record.payload = serde_json::to_string(&intent).unwrap();
            assert!(matches!(
                writer.retire_resume_intent(record).unwrap(),
                storage::resume_intent::ResumeIntentWriteOutcome::Saved
            ));
        }
        SiblingWrite::SnapshotHeader => writer.invalidate_run_context(&run).unwrap(),
        SiblingWrite::FollowUp => {
            let applied = writer
                .transition_host_inputs(&[storage::HostInputTransition {
                    prompt_id: follow_up.into(),
                    status: storage::HostInputStatus::Withdrawn,
                    reason: None,
                }])
                .unwrap();
            assert_eq!(applied.len(), 1);
        }
        SiblingWrite::Tombstone
        | SiblingWrite::ManifestSupersede
        | SiblingWrite::ManifestDelete => {
            let db = rusqlite::Connection::open(&f.old.config.db_path).unwrap();
            db.pragma_update(None, "foreign_keys", true).unwrap();
            let changed = match write {
                // Both retention paths refuse live restart evidence before
                // reaching their common terminal INSERT. Exercise it directly.
                SiblingWrite::Tombstone => db.execute("INSERT INTO run_tombstones (run_id,thread_id,family_key) VALUES (?1,'thread','family')", [&run]),
                SiblingWrite::ManifestSupersede => db.execute("UPDATE recovery_manifests SET superseded=1 WHERE manifest_id=?1", [&a_claim.claim().manifest_id]),
                SiblingWrite::ManifestDelete => db.execute("DELETE FROM recovery_manifests WHERE manifest_id=?1", [&a_claim.claim().manifest_id]),
                _ => unreachable!(),
            }.unwrap();
            assert_eq!(changed, 1);
        }
    }
    // Read back before trying B. Publication's defensive check must not be
    // what first notices A's committed mutation.
    let durable = f.db().restart_transaction("siblings").unwrap().unwrap();
    let activated = f
        .runtime
        .activate_component(b_claim, ColdFixture::authority(b), reservation);
    if matches!(write, SiblingWrite::None | SiblingWrite::HealthyRelease) {
        assert_eq!(durable.phase, RestartPhase::Adopted, "{write:?}");
        if matches!(write, SiblingWrite::HealthyRelease) {
            assert!(
                durable
                    .components
                    .iter()
                    .any(|c| c.disposition == RestartDisposition::Released)
            );
        }
        let (runs, active) = activated.unwrap();
        assert_eq!(runs, [b]);
        assert_eq!(
            f.db()
                .restart_transaction("siblings")
                .unwrap()
                .unwrap()
                .phase,
            RestartPhase::Adopted
        );
        active.release();
        f.old.model.entered.notified().await;
        assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 1);
        f.runtime.cancel(b).unwrap();
        f.runtime.wait(b).await.unwrap();
        return;
    }
    assert_eq!(durable.phase, RestartPhase::Invalidated, "{write:?}");
    assert!(
        durable
            .failure_reason
            .unwrap()
            .contains("transaction needs attention"),
        "{write:?}"
    );
    assert!(
        durable
            .components
            .iter()
            .all(|c| c.disposition == RestartDisposition::Quarantined),
        "{write:?}"
    );
    assert!(activated.is_err(), "{write:?}");
    if matches!(write, SiblingWrite::StopThenRelease) {
        let claim = f
            .db()
            .recovery_claims()
            .unwrap()
            .into_iter()
            .find(|c| c.claim_id == a_claim.claim().claim_id)
            .unwrap();
        assert!(matches!(claim.state, RecoveryClaimState::Released { .. }));
    }
    assert!(f.runtime.list_agents().is_empty(), "{write:?}");
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 0, "{write:?}");
}

#[tokio::test]
async fn cold_writer_invalidates_sibling_publication_at_each_evidence_change() {
    for write in [
        SiblingWrite::None,
        SiblingWrite::HealthyRelease,
        SiblingWrite::Stop,
        SiblingWrite::Terminal,
        SiblingWrite::Tombstone,
        SiblingWrite::ManifestSupersede,
        SiblingWrite::ManifestDelete,
        SiblingWrite::SnapshotHeader,
        SiblingWrite::FollowUp,
    ] {
        exercise_sibling_write(write).await;
    }
}

#[tokio::test]
async fn cold_stop_then_release_cannot_reopen_sibling_activation() {
    exercise_sibling_write(SiblingWrite::StopThenRelease).await;
}

async fn captured_archived_waiting() -> (
    ColdFixture,
    RunId,
    storage::recovery::restart::ArchivedWaitingThread,
    GenuineSeal,
    crate::RunConfig,
) {
    let mut f = ColdFixture::new();
    let executor = f.old.runtime.shared.executor.lock().unwrap().clone();
    f.old.runtime = AgentRuntime::new(
        f.old.runtime.shared.bus.clone(),
        executor.clone(),
        Arc::new(ArchiveModel(f.old.model.clone())),
    )
    .with_run_store(RunStore::open(&f.old.config, f.old._storage.handle()).unwrap());
    let project = f.old._dir.path().canonicalize().unwrap();
    let mut events = f.old.runtime.shared.bus.subscribe();
    let config = crate::RunConfig {
        project_root: Some(project.clone()),
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let run = f
        .old
        .runtime
        .delegate_chat(
            "cold-archive",
            // Keep this fixture independent of the goal-bound plan tools
            // attached to normal Orchestrator/Worker chats.
            crate::Role::Reviewer,
            "work".into(),
            config.clone(),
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
            && run_id == run.to_string()
        {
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
    let bus = Arc::new(event_bus::EventBus::new(256));
    f.runtime = AgentRuntime::new(bus, executor, Arc::new(ArchiveModel(f.old.model.clone())))
        .with_run_store(RunStore::open(&f.old.config, f.old._storage.handle()).unwrap());
    (f, run, thread, seal, config)
}

#[tokio::test]
async fn cold_archive_retention_publishes_only_a_passive_endpoint() {
    let (f, run, thread, seal, _) = captured_archived_waiting().await;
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
async fn cold_waiting_rechecks_archive_at_full_activation_and_runs_after_unarchive() {
    let (f, run, thread, seal, config) = captured_archived_waiting().await;
    let boot = f.boot(&f.runtime, 2);
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1);
    let component = &plan.components[0];
    let write_archive = {
        let writer = f.old._storage.handle();
        let thread = thread.clone();
        move |archived, revision| {
            writer
                .upsert_threads_host(&[storage::threads::ThreadUpsert {
                    thread_id: thread.thread_id.clone(),
                    root_run_id: Some(thread.root_run_id.clone()),
                    project_id: Some(thread.project_id.clone()),
                    project_root: Some(thread.project_root.clone()),
                    archived: Some(archived),
                    archive_revision: revision,
                    ..Default::default()
                }])
                .unwrap();
        }
    };
    let (startup, root) = f.startup();
    assert!(
        f.runtime
            .prepare_component(component, startup, &root)
            .is_err()
    );
    assert!(f.db().recovery_claims().unwrap().is_empty());
    write_archive(false, 2);
    f.runtime.bind_thread_root(&thread.thread_id, run).unwrap();
    let (startup, root) = f.startup();
    let mut paused = f
        .runtime
        .prepare_component(component, startup, &root)
        .unwrap();
    let claim = paused.claim().clone();
    let authority = || crate::CurrentRecoveryAuthority {
        members: BTreeMap::from([(run, config.clone())]),
    };
    f.runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let rearchive = write_archive.clone();
    f.runtime.on_execution(
        crate::runtime::HookPoint::RecoveryBeforeActivation,
        &f.runtime.execution_snapshot(run).unwrap(),
        move || rearchive(true, 3),
    );
    let reservation = f
        .runtime
        .reserve_automatic_activation(&component.manifest_id)
        .unwrap();
    let Err(rejected) = f
        .runtime
        .activate_component(paused, authority(), reservation)
    else {
        panic!("archived Waiting became runnable");
    };
    assert!(
        rejected
            .to_string()
            .contains("requires current unarchived authority"),
        "{rejected}"
    );
    drop(rejected);
    assert_eq!(
        f.db().recovery_claims().unwrap(),
        std::slice::from_ref(&claim)
    );
    assert!(f.runtime.list_agents().is_empty());
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 1);
    write_archive(false, 4);
    let (startup, root) = f.startup();
    let proof = f
        .old
        ._storage
        .handle()
        .validate_prepared_claim(claim.claim_id.clone(), &startup, &root)
        .unwrap();
    let mut paused = f
        .runtime
        .adopt_prepared_claim(proof, startup, &root, &authority())
        .unwrap();
    f.runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let reservation = f
        .runtime
        .reserve_automatic_activation(&component.manifest_id)
        .unwrap();
    let (runs, active) = f
        .runtime
        .activate_component(paused, authority(), reservation)
        .unwrap();
    assert_eq!(runs, [run]);
    active.release();
    f.runtime
        .send_message(run, "after unarchive".into())
        .unwrap();
    f.old.model.entered.notified().await;
    assert_eq!(f.old.model.calls.load(Ordering::SeqCst), 2);
    f.runtime.cancel(run).unwrap();
    f.runtime.wait(run).await.unwrap();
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
    super::recovery_06a_tests::assert_component_matches_plan(&f.runtime);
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

/// What a cancelled child leaves behind when the core stops while its parent still waits.
struct CancelledChild {
    f: ColdFixture,
    parent: RunId,
    child: RunId,
    events: event_bus::EventReceiver,
}

impl CancelledChild {
    /// The runs of an idle chat model, so that the parent and the child both stand in `Waiting`.
    fn idle_runtime(f: &ColdFixture, bus: Arc<event_bus::EventBus>) -> AgentRuntime {
        let executor = f.old.runtime.shared.executor.lock().unwrap().clone();
        AgentRuntime::new(bus, executor, Arc::new(ArchiveModel(f.old.model.clone())))
            .with_run_store(RunStore::open(&f.old.config, f.old._storage.handle()).unwrap())
    }

    async fn until_waiting(events: &mut event_bus::EventReceiver, run: RunId) {
        loop {
            let event = events.recv().await.unwrap();
            if let event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged { run_id, to, .. },
            ) = event.kind
                && run_id == run.to_string()
            {
                assert!(!matches!(
                    to,
                    event_bus::AgentRunPhase::Done
                        | event_bus::AgentRunPhase::Error
                        | event_bus::AgentRunPhase::Stopped
                ));
                if to == event_bus::AgentRunPhase::Waiting {
                    return;
                }
            }
        }
    }

    /// An Orchestrator chat waiting for input with one child (`child` is its configuration), the
    /// child then cancelled by its parent.
    async fn new(child_config: impl FnOnce(&ColdFixture) -> crate::RunConfig) -> Self {
        let mut f = ColdFixture::new();
        let child_config = child_config(&f);
        let bus = f.old.runtime.shared.bus.clone();
        f.old.runtime = Self::idle_runtime(&f, bus.clone());
        let mut events = bus.subscribe();
        // A thread-less root: a chat's goal-bound thread is a separate recovery concern.
        let parent = f.old.runtime.delegate_background(
            crate::Role::Worker,
            "work".into(),
            crate::RunConfig {
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        );
        f.old.model.entered.notified().await;
        f.old.model.release.add_permits(1);
        Self::until_waiting(&mut events, parent).await;
        let child = f
            .old
            .runtime
            .delegate_background_as_child(parent, crate::Role::Worker, "child", child_config)
            .unwrap();
        f.old.model.entered.notified().await;
        f.old.model.release.add_permits(1);
        Self::until_waiting(&mut events, child).await;
        f.old.runtime.cancel(child).unwrap();
        let _ = f.old.runtime.wait(child).await;
        // The child's end wakes its parent: the parent reads it in one more turn and waits again.
        f.old.model.entered.notified().await;
        f.old.model.release.add_permits(1);
        Self::until_waiting(&mut events, parent).await;
        let this = Self {
            f,
            parent,
            child,
            events,
        };
        let intent = this.f.old.intent(child);
        assert!(!intent.active, "{intent:?}");
        assert_eq!(
            intent.stop_reason,
            Some(StopReason::Cancelled),
            "{intent:?}"
        );
        assert!(this.f.old.intent(parent).active);
        this
    }

    fn child_config() -> crate::RunConfig {
        crate::RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        }
    }

    /// A clean stop of the parent's graph, sealed.
    async fn seal(&mut self, recipes: BTreeMap<RunId, ResumePolicy>) -> RestartTransaction {
        self.f.capture_runs_unchecked(recipes, "initial").await
    }

    fn both(&self) -> BTreeMap<RunId, ResumePolicy> {
        BTreeMap::from([
            (self.parent, ResumePolicy::CoreOwned),
            (self.child, ResumePolicy::CoreOwned),
        ])
    }

    /// The successor adopts the seal and restores the graph; the parent is activated.
    async fn restore(&mut self, seal: GenuineSeal) -> (RecoveryPlan, Vec<RunId>) {
        let bus = Arc::new(event_bus::EventBus::new(256));
        self.f.runtime = Self::idle_runtime(&self.f, bus.clone());
        self.events = bus.subscribe();
        let boot = self.f.boot(&self.f.runtime, 2);
        self.f.runtime.adopt_clean_restart(boot, seal).unwrap();
        let plan = self.f.runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1, "{plan:?}");
        let (startup, root) = self.f.startup();
        let mut paused = self
            .f
            .runtime
            .prepare_component(&plan.components[0], startup, &root)
            .unwrap();
        self.f
            .runtime
            .restore_relations_and_continuations(&mut paused)
            .unwrap();
        let reservation = self
            .f
            .runtime
            .reserve_automatic_activation(&plan.components[0].manifest_id)
            .unwrap();
        let (runs, active) = self
            .f
            .runtime
            .activate_component(paused, ColdFixture::authority(self.parent), reservation)
            .unwrap();
        active.release();
        (plan, runs)
    }
}

// Given: a waiting Orchestrator whose child was cancelled before the stop
// When: a clean stop captures the graph
// Then: the cancelled child (non-root, inactive, `Cancelled`) does not exclude the component:
//       both members are expected and one component is sealed
#[tokio::test]
async fn a_cancelled_child_does_not_exclude_its_waiting_parent_from_a_clean_stop() {
    let mut g = CancelledChild::new(|_| CancelledChild::child_config()).await;
    let tx = g.seal(g.both()).await;
    assert_eq!(tx.expected.len(), 2, "{tx:?}");
    let seal = g.f.seal_capture(tx);
    let (plan, activated) = g.restore(seal).await;
    assert_eq!(plan.components[0].runs, [g.parent]);
    assert_eq!(
        plan.report.skipped,
        [RecoveryOutcome {
            manifest_id: Some(plan.components[0].manifest_id.clone()),
            runs: vec![g.child],
            reason: RecoveryReason::Cancelled,
        }]
    );
    assert_eq!(activated, [g.parent]);
}

// Given: the same graph, but the root itself was cancelled or stopped (not only the child)
// When: a clean stop captures it
// Then: the component is still excluded: only a settled cancelled descendant is tolerated
#[tokio::test]
async fn a_cancelled_or_stopped_root_still_excludes_its_component() {
    for cancel in [true, false] {
        let mut g = CancelledChild::new(|_| CancelledChild::child_config()).await;
        if cancel {
            g.f.old.runtime.cancel(g.parent).unwrap();
        } else {
            g.f.old
                .runtime
                .stop(g.parent, crate::StopScope::SelfOnly)
                .unwrap();
        }
        let _ = g.f.old.runtime.wait(g.parent).await;
        let tx = g.seal(g.both()).await;
        assert!(tx.expected.is_empty(), "cancel={cancel}: {tx:?}");
        assert!(tx.components.is_empty(), "cancel={cancel}: {tx:?}");
    }
}

/// What a restored graph says about a cancelled child, read through the runtime's own APIs.
struct RestoredChild<'a> {
    runtime: &'a AgentRuntime,
    events: &'a mut event_bus::EventReceiver,
    parent: RunId,
    child: RunId,
}

impl RestoredChild<'_> {
    /// The parent can neither continue the child nor ask whether it could, nothing registers it
    /// again, and no model request or intent write follows.
    fn assert_never_continued(&mut self, calls: &dyn Fn() -> usize) {
        let before = calls();
        let refused = self
            .runtime
            .send_agent_message(
                self.parent,
                self.child,
                event_bus::AgentMessageKind::Send,
                "continue the cancelled child",
                None,
            )
            .expect_err("a cancelled child is not continued");
        assert!(format!("{refused:?}").contains("Cancelled"), "{refused:?}");
        let availability = self
            .runtime
            .continuation_availability(self.parent, self.child)
            .expect_err("a cancelled child cannot continue");
        assert!(availability.contains("取り消"), "{availability}");
        let restored = self
            .events
            .drain_pending_snapshot()
            .into_iter()
            .any(|event| {
                matches!(
                    &event.kind,
                    event_bus::EventKind::Lifecycle(
                        event_bus::LifecycleEvent::AgentRunRestored { run_id, .. }
                    ) if *run_id == self.child.to_string()
                )
            });
        assert!(!restored, "the cancelled child was restored");
        assert_eq!(calls(), before, "a model request was made for the child");
    }
}

// Given: the cancelled child of a cold-restored graph
// When: its parent sends to it or asks whether it could continue
// Then: both are refused for the cancellation, the child is never restored, the model gets no
//       request and the child's durable intent does not change (it stays terminal)
#[tokio::test]
async fn a_cancelled_child_restored_by_a_cold_stop_is_never_continued() {
    let mut g = CancelledChild::new(|_| CancelledChild::child_config()).await;
    let tx = g.seal(g.both()).await;
    let seal = g.f.seal_capture(tx);
    let child_id = g.child.to_string();
    let intent_before = g.f.db().resume_intent(&child_id).unwrap();
    let calls_before = g.f.old.model.calls.load(Ordering::SeqCst);
    let (_, activated) = g.restore(seal).await;
    assert_eq!(activated, [g.parent]);
    let model = g.f.old.model.clone();
    let mut restored = RestoredChild {
        runtime: &g.f.runtime,
        events: &mut g.events,
        parent: g.parent,
        child: g.child,
    };
    restored.assert_never_continued(&|| model.calls.load(Ordering::SeqCst));
    assert_eq!(model.calls.load(Ordering::SeqCst), calls_before);
    assert_eq!(g.f.db().resume_intent(&child_id).unwrap(), intent_before);
}

/// A child with the identity a lane gives its descendants: the lane's scope, a project, a model
/// choice and the chat flags.
fn lane_child_config(f: &ColdFixture) -> crate::RunConfig {
    crate::RunConfig {
        lane_scope: Some(event_bus::LaneScope::Lane),
        project_root: Some(f.old._dir.path().canonicalize().unwrap()),
        model_preference: Some(crate::ModelPreference {
            profile: "lane-profile".into(),
            model: Some("lane-model".into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        interactive: true,
        keep_alive: true,
        ..Default::default()
    }
}

/// The member of the current inventory for `run`, as the next restart's recipe check sees it.
fn inventory_of(runtime: &AgentRuntime, run: RunId) -> crate::RestartRecipeMember {
    runtime
        .restart_recipe_inventory()
        .unwrap()
        .into_iter()
        .find(|member| member.run == run)
        .unwrap_or_else(|| panic!("{run} is in the inventory"))
}

/// What the saved descriptor of `run` says its lane and context fingerprint are.
fn saved_identity(f: &ColdFixture, run: RunId) -> (bool, String) {
    let record = f.db().run_context(&run.to_string()).unwrap().unwrap();
    let descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    let fingerprint = storage::recovery::restart::restart_digest(&(
        &descriptor.project_root,
        &descriptor.model_preference,
        descriptor.interactive,
        descriptor.keep_alive,
    ))
    .unwrap();
    (descriptor.lane_scope.is_some(), fingerprint)
}

// Given: a lane's cancelled child (lane scope, project, model choice and chat flags set) and a
//        clean stop of the graph
// When: the successor restores it
// Then: the finished child's next-restart view is what it was before the stop and what its saved
//       descriptor says (lane flag and context fingerprint included), so the next restart's
//       recipe check does not reject it; no execution is built for it (it is no candidate and
//       no model request is made)
#[tokio::test]
async fn a_restored_cancelled_child_keeps_the_identity_the_next_restart_compares() {
    let mut g = CancelledChild::new(lane_child_config).await;
    let before = inventory_of(&g.f.old.runtime, g.child);
    assert!(before.lane, "{before:?}");
    let tx = g.seal(g.both()).await;
    let seal = g.f.seal_capture(tx);
    let calls_before = g.f.old.model.calls.load(Ordering::SeqCst);
    let (plan, activated) = g.restore(seal).await;
    assert_eq!(activated, [g.parent]);
    assert_eq!(
        plan.components[0].runs,
        [g.parent],
        "no candidate for the child"
    );
    let after = inventory_of(&g.f.runtime, g.child);
    let view = |member: &crate::RestartRecipeMember| {
        (
            member.lane,
            member.context_fingerprint.clone(),
            member.parent,
            member.role.clone(),
            member.setup,
            member.internal,
            member.thread.clone(),
            member.conversation,
        )
    };
    assert_eq!(view(&after), view(&before));
    assert_eq!(
        (after.lane, after.context_fingerprint.clone()),
        saved_identity(&g.f, g.child)
    );
    assert_eq!(g.f.old.model.calls.load(Ordering::SeqCst), calls_before);
}

impl CancelledChild {
    /// The planned capture of both runs, then the successor that adopts it and activates the
    /// parent. Returns the successor, its events and the plan it executed.
    async fn restore_planned(&self) -> (AgentRuntime, event_bus::EventReceiver, RecoveryPlan) {
        let f = &self.f.old;
        f.runtime.request_quiesce();
        f.runtime.wait_quiesced().await.unwrap();
        let fence = f.runtime.fence_dispatch_restart().await.unwrap();
        f.runtime.drain_dispatch_tails(&fence).await.unwrap();
        let recipe = || RecoveryRecipe {
            settings_reference: crate::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
            policy: ResumePolicy::CoreOwned,
            goal_id: None,
            lane: None,
            descriptor: None,
        };
        let records = f
            .runtime
            .capture_recovery_records(
                &f.runtime.fence_dispatch_restart().await.unwrap(),
                &BTreeMap::from([(self.parent, recipe()), (self.child, recipe())]),
            )
            .unwrap();
        f.runtime
            .save_recovery_graph("paused-test", &records)
            .unwrap();
        let bus = Arc::new(event_bus::EventBus::new(256));
        let runtime = Self::idle_runtime(&self.f, bus.clone());
        runtime.install_planned_recovery_fixture().unwrap();
        let events = bus.subscribe();
        let root = f._dir.path().join("ownership");
        let leases = storage::shared_with_wait(&f.config.db_path, &root, Duration::ZERO).unwrap();
        let startup = leases
            .recovery_startup_complete(&f.config.db_path, &root)
            .unwrap();
        let plan = runtime.recovery_plan().unwrap();
        assert_eq!(plan.components.len(), 1, "{plan:?}");
        let mut paused = runtime
            .prepare_component(&plan.components[0], startup, &root)
            .unwrap();
        runtime
            .restore_relations_and_continuations(&mut paused)
            .unwrap();
        let reservation = runtime
            .reserve_automatic_activation(&plan.components[0].manifest_id)
            .unwrap();
        let (runs, active) = runtime
            .activate_component(paused, ColdFixture::authority(self.parent), reservation)
            .unwrap();
        active.release();
        assert_eq!(runs, [self.parent]);
        (runtime, events, plan)
    }
}

// Given: a planned restart of a graph whose child was cancelled before the stop
// When: the successor restores the graph
// Then: the cancelled child is a finished endpoint that cannot be continued: the parent's send
//       and its availability check are refused for the cancellation, nothing registers the child
//       again, and the child's saved state is untouched
#[tokio::test]
async fn a_cancelled_child_restored_by_a_planned_restart_is_never_continued() {
    let g = CancelledChild::new(|_| CancelledChild::child_config()).await;
    let child_id = g.child.to_string();
    let (runtime, mut events, plan) = g.restore_planned().await;
    assert_eq!(
        plan.components[0].runs,
        [g.parent],
        "no candidate for the child"
    );
    let saved = storage::Database::open(&g.f.old.config)
        .unwrap()
        .run_context(&child_id)
        .unwrap();
    let model = g.f.old.model.clone();
    let mut restored = RestoredChild {
        runtime: &runtime,
        events: &mut events,
        parent: g.parent,
        child: g.child,
    };
    restored.assert_never_continued(&|| model.calls.load(Ordering::SeqCst));
    assert_eq!(
        storage::Database::open(&g.f.old.config)
            .unwrap()
            .run_context(&child_id)
            .unwrap(),
        saved
    );
}

// Given: a planned restart of a graph whose cancelled child carries a lane's scope, a project,
//        a model choice and the chat flags
// When: the successor restores it
// Then: the finished child's next-restart view is what it was before the stop and what its
//       saved descriptor says, so the next restart's recipe check does not reject it
#[tokio::test]
async fn a_cancelled_child_restored_by_a_planned_restart_keeps_the_identity_the_next_restart_compares()
 {
    let g = CancelledChild::new(lane_child_config).await;
    let before = inventory_of(&g.f.old.runtime, g.child);
    assert!(before.lane, "{before:?}");
    let (runtime, _events, _plan) = g.restore_planned().await;
    let after = inventory_of(&runtime, g.child);
    let (saved_lane, saved_fingerprint) = saved_identity(&g.f, g.child);
    assert_eq!(after.lane, before.lane);
    assert_eq!(after.lane, saved_lane);
    assert_eq!(after.context_fingerprint, before.context_fingerprint);
    assert_eq!(after.context_fingerprint, saved_fingerprint);
}

/// The receipt a snapshot reference names, if it names a run context.
fn run_context_receipt(
    reference: Option<&crate::checkpoint::SnapshotReference>,
) -> Option<storage::RunContextReceipt> {
    match reference {
        Some(crate::checkpoint::SnapshotReference::RunContext { receipt }) => Some(receipt.clone()),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum AfterRestore {
    /// The restored child finishes normally.
    Finish,
    /// It finishes, then its run context is rewritten outside its run.
    Tamper,
    /// Its terminal snapshot cannot be saved.
    TerminalSaveFails,
}

/// A waiting parent and its live chat child (interactive without keep-alive: it waits after its
/// first turn and finishes the first turn after a restore, a restored loop being `resumed`),
/// stopped cleanly and restored by the successor. The child then takes its turn as `after` says
/// and the successor is stopped cleanly again. Returns the first stop's checkpoint receipt of
/// the child, the child's durable intent before the second stop, the second capture and its
/// exclusions.
async fn restored_child_then_second_clean_stop(
    after: AfterRestore,
) -> (
    Option<storage::RunContextReceipt>,
    ResumeIntent,
    RestartTransaction,
    Vec<(String, String)>,
    RunId,
) {
    let mut f = ColdFixture::new();
    f.old.model.release.add_permits(64);
    let bus = f.old.runtime.shared.bus.clone();
    f.old.runtime = CancelledChild::idle_runtime(&f, bus.clone());
    let mut events = bus.subscribe();
    let parent_config = || crate::RunConfig {
        interactive: true,
        keep_alive: true,
        ..Default::default()
    };
    let child_config = || crate::RunConfig {
        interactive: true,
        keep_alive: false,
        ..Default::default()
    };
    let parent =
        f.old
            .runtime
            .delegate_background(crate::Role::Worker, "work".into(), parent_config());
    CancelledChild::until_waiting(&mut events, parent).await;
    let child = f
        .old
        .runtime
        .delegate_background_as_child(parent, crate::Role::Worker, "child", child_config())
        .unwrap();
    CancelledChild::until_waiting(&mut events, child).await;
    let both = BTreeMap::from([
        (parent, ResumePolicy::CoreOwned),
        (child, ResumePolicy::CoreOwned),
    ]);
    let tx = f.capture_runs(both.clone(), "initial").await;
    let first = run_context_receipt(f.old.intent(child).checkpoint.as_ref().map(|c| &c.snapshot));
    assert!(first.is_some());
    let seal = f.seal_capture(tx);
    let bus = Arc::new(event_bus::EventBus::new(256));
    f.runtime = CancelledChild::idle_runtime(&f, bus.clone());
    let mut events = bus.subscribe();
    let boot = f.boot(&f.runtime, 2);
    f.runtime.adopt_clean_restart(boot, seal).unwrap();
    let plan = f.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let (startup, root) = f.startup();
    let mut paused = f
        .runtime
        .prepare_component(&plan.components[0], startup, &root)
        .unwrap();
    f.runtime
        .restore_relations_and_continuations(&mut paused)
        .unwrap();
    let reservation = f
        .runtime
        .reserve_automatic_activation(&plan.components[0].manifest_id)
        .unwrap();
    let authority = crate::CurrentRecoveryAuthority {
        members: BTreeMap::from([(parent, parent_config()), (child, child_config())]),
    };
    let (runs, active) = f
        .runtime
        .activate_component(paused, authority, reservation)
        .unwrap();
    active.release();
    assert_eq!(runs.len(), 2, "{runs:?}");
    if after == AfterRestore::TerminalSaveFails {
        rusqlite::Connection::open(&f.old.config.db_path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_done_update BEFORE UPDATE ON run_contexts WHEN NEW.terminal_phase = 'Done' BEGIN SELECT RAISE(ABORT, 'injected terminal snapshot failure'); END;
                 CREATE TRIGGER reject_done_insert BEFORE INSERT ON run_contexts WHEN NEW.terminal_phase = 'Done' BEGIN SELECT RAISE(ABORT, 'injected terminal snapshot failure'); END;",
            )
            .unwrap();
    }
    f.runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            "finish now",
            None,
        )
        .unwrap();
    let phase = f.runtime.wait(child).await.unwrap();
    assert!(
        matches!(
            phase,
            event_bus::AgentRunPhase::Done | event_bus::AgentRunPhase::Error
        ),
        "{phase:?}"
    );
    // The child's end wakes the parent: wait until it has run and waits again.
    let mut parent_ran = false;
    loop {
        if let event_bus::EventKind::Lifecycle(event_bus::LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            ..
        }) = events.recv().await.unwrap().kind
            && run_id == parent.to_string()
        {
            if to == event_bus::AgentRunPhase::Running {
                parent_ran = true;
            } else if to == event_bus::AgentRunPhase::Waiting && parent_ran {
                break;
            }
        }
    }
    let db = f.db();
    let intent =
        ResumeIntent::decode(db.resume_intent(&child.to_string()).unwrap().unwrap()).unwrap();
    assert!(!intent.active, "{intent:?}");
    if after != AfterRestore::TerminalSaveFails {
        // Common precondition: the intent names the child's committed terminal snapshot.
        let bundle = db.snapshot_bundle(&child.to_string()).unwrap().unwrap();
        assert_eq!(bundle.record.terminal_phase, "Done");
        assert!(
            run_context_receipt(intent.snapshot.as_ref())
                .is_some_and(|r| r.matches(&bundle.record)),
            "{intent:?}"
        );
    }
    drop(db);
    if after == AfterRestore::Tamper {
        let mut changed = f.db().run_context(&child.to_string()).unwrap().unwrap();
        changed.updated_at_ns = changed.updated_at_ns.checked_add(1).unwrap();
        f.old
            ._storage
            .handle()
            .upsert_run_context_receipt(&changed)
            .unwrap();
    }
    std::mem::swap(&mut f.old.runtime, &mut f.runtime);
    let tx = f.capture_runs_unchecked(both, "second").await;
    let excluded: Vec<(String, String)> = rusqlite::Connection::open(&f.old.config.db_path)
        .unwrap()
        .prepare("SELECT run_id, reason FROM restart_excluded_members WHERE restart_id='second'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    (first, intent, tx, excluded, child)
}

// Given: a parent and its live child restored by a clean stop; the child then finishes
// When: the successor is stopped cleanly again
// Then: both are captured and nothing is excluded; the finished child no longer carries the
//       checkpoint it was restored with
#[tokio::test]
async fn a_restored_child_that_finishes_is_captured_by_the_next_clean_stop() {
    let (_, intent, tx, excluded, _) =
        restored_child_then_second_clean_stop(AfterRestore::Finish).await;
    assert!(excluded.is_empty(), "{excluded:?}");
    assert_eq!(tx.expected.len(), 2, "{tx:?}");
    assert!(intent.checkpoint.is_none(), "{intent:?}");
}

// Given: the same graph, the finished child's run context then rewritten outside its run
// When: the successor is stopped cleanly again
// Then: the component is still excluded for a snapshot the intent does not name
#[tokio::test]
async fn a_restored_child_rewritten_outside_its_run_is_still_excluded() {
    let (_, _, tx, excluded, child) =
        restored_child_then_second_clean_stop(AfterRestore::Tamper).await;
    assert!(tx.expected.is_empty(), "{tx:?}");
    assert!(
        excluded.contains(&(child.to_string(), "snapshot receipt not current".into())),
        "{excluded:?}"
    );
}

// Given: the same graph, but the restored child's terminal snapshot cannot be saved
// When: the child ends and the successor is stopped cleanly again
// Then: its intent keeps the checkpoint it was restored with, as before this change, and the
//       component is still excluded
#[tokio::test]
async fn a_restored_child_whose_terminal_save_fails_keeps_its_checkpoint_and_is_excluded() {
    let (first, intent, tx, excluded, child) =
        restored_child_then_second_clean_stop(AfterRestore::TerminalSaveFails).await;
    assert_eq!(
        run_context_receipt(intent.checkpoint.as_ref().map(|c| &c.snapshot)),
        first,
        "{intent:?}"
    );
    assert!(tx.expected.is_empty(), "{tx:?}");
    assert!(
        excluded
            .iter()
            .any(|(run, reason)| *run == child.to_string()
                && [
                    "snapshot receipt not current",
                    "terminal snapshot not current"
                ]
                .contains(&reason.as_str())),
        "{excluded:?}"
    );
}

// Given: a waiting run that recorded its own restart checkpoint at a safe point
// When: it is stopped during that quiesce and saves its terminal snapshot
// Then: it keeps that checkpoint, as before this change (only an inherited one is retired)
#[tokio::test]
async fn a_checkpoint_the_run_recorded_itself_survives_its_terminal_snapshot() {
    let mut f = ColdFixture::new();
    f.old.model.release.add_permits(64);
    let bus = f.old.runtime.shared.bus.clone();
    f.old.runtime = CancelledChild::idle_runtime(&f, bus.clone());
    let mut events = bus.subscribe();
    let run = f.old.runtime.delegate_background(
        crate::Role::Worker,
        "work".into(),
        crate::RunConfig {
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    );
    CancelledChild::until_waiting(&mut events, run).await;
    f.old.runtime.request_quiesce();
    f.old.runtime.wait_quiesced().await.unwrap();
    let recorded = f.old.intent(run).checkpoint.expect("safe-point checkpoint");
    f.old.runtime.stop(run, crate::StopScope::SelfOnly).unwrap();
    assert_eq!(
        f.old.runtime.wait(run).await.unwrap(),
        event_bus::AgentRunPhase::Stopped
    );
    let intent = f.old.intent(run);
    let terminal = f.db().snapshot_bundle(&run.to_string()).unwrap().unwrap();
    assert_eq!(terminal.record.terminal_phase, "Stopped");
    assert!(
        run_context_receipt(intent.snapshot.as_ref()).is_some_and(|r| r.matches(&terminal.record))
    );
    assert_eq!(intent.checkpoint, Some(recorded));
}
