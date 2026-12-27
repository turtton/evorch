use super::*;
use crate::startup_gate::Progress;
use std::collections::{BTreeMap, BTreeSet};
use storage::recovery::restart::clean_stop::ColdSealRejection;
use storage::recovery::restart::{RestartDisposition, RestartMutation};
use workbench_host::bootstrap::BootstrapError;
use workbench_protocol::handshake::StartupStep;

struct ProductColdRecovery(
    Arc<core_instance::Instance>,
    crate::lifecycle::shutdown_watchdog::Observer,
    Progress,
);

impl CoreGraphRecovery {
    /// `teardown` starts the shutdown budget when a failed activation begins
    /// its internal cleanup.
    pub fn for_cold_product(
        instance: Arc<core_instance::Instance>,
        teardown: crate::lifecycle::shutdown_watchdog::Observer,
    ) -> impl CoreStartupHook {
        // Reported to nobody: no connection subscribes to it.
        let unobserved = Progress::new(
            crate::startup_timing::ServeClock::start(),
            StartupStep::PreparingRecovery,
        );
        Self::for_cold_product_with_progress(instance, teardown, unobserved)
    }

    /// [`Self::for_cold_product`] that reports the recovery to `progress`, and
    /// fails it as the internal cleanup of a failed activation begins.
    pub fn for_cold_product_with_progress(
        instance: Arc<core_instance::Instance>,
        teardown: crate::lifecycle::shutdown_watchdog::Observer,
        progress: Progress,
    ) -> impl CoreStartupHook {
        ProductColdRecovery(instance, teardown, progress)
    }
}

impl CoreStartupHook for ProductColdRecovery {
    fn start<'a>(
        &'a self,
        inputs: CoreStartupInputs,
        services: &'a mut BackgroundServices,
    ) -> CoreStartupFuture<'a> {
        start_recovery(
            inputs,
            services,
            product_resume(),
            Some(self.0.clone()),
            Some(self.2.clone()),
        )
    }
    fn teardown_started(&self) {
        self.1.teardown_started();
        self.2.fail();
    }
}

pub(super) fn classify(
    inputs: &CoreStartupInputs,
    coordinator: &StartupCoordinator<'_>,
    instance: Arc<core_instance::Instance>,
) -> Result<BTreeMap<String, StartupBlocked>, BootstrapError> {
    let epoch = inputs
        .host
        .lock()
        .unwrap()
        .projection()
        .instance_epoch()
        .get();
    let boot = inputs.runtime.prepare_clean_cold_boot(
        instance.cold_boot_proof(epoch)?,
        inputs.startup.try_clone()?,
        &inputs.options.ownership_root,
        crate::restart::SNAPSHOT_FORMAT_VERSION,
    )?;
    let mut seals = inputs
        .runtime
        .inspect_clean_stop_seals(boot.storage_evidence())?;
    let verified = seals
        .iter()
        .map(|seal| seal.id().to_owned())
        .collect::<BTreeSet<_>>();
    let boot_identity = boot.storage_evidence().identity().clone();
    let db = storage::Database::open_read_only(&inputs.storage.db_path)?;
    // Both diagnostic cuts precede adoption/quarantine. Failure to read them
    // must not affect which seal or components this startup accepts.
    let exclusions = |selected| {
        db.cold_excluded_children(boot.storage_evidence(), selected)
            .unwrap_or_else(|_| {
                tracing::debug!("cold exclusion diagnostics unavailable");
                Vec::new()
            })
    };
    let fallback_exclusions = exclusions(None);
    let mut adopted_exclusions = Vec::new();
    let mut refused = BTreeMap::new();
    let adopted = match seals.len() {
        0 => None,
        1 => {
            let seal = seals.pop().expect("one candidate");
            let validation =
                storage::timed_startup_step("cold_classify.validate_clean_stop", None, || {
                    db.validate_clean_stop_current(boot.storage_evidence(), &seal)
                });
            match validation {
                Ok(tx) => {
                    let mut whole_cut_changed = false;
                    for component in &tx.components {
                        let id = &component.manifest_id;
                        let manifest = db.clean_stop_manifest(&tx, id)?;
                        // An archived endpoint has no executable policy or model to preview.
                        // Passive retention repeats the observation under the archive lease.
                        let archived = match captured_archive(&manifest) {
                            Ok(archived) => archived,
                            Err(_) => {
                                refuse_unreadable(&mut refused, id);
                                continue;
                            }
                        };
                        if let Some(captured) = archived {
                            match observe_archived_waiting(&inputs.runtime, &inputs.host, &captured)
                            {
                                Ok((_, _, true)) => continue,
                                Ok(_) => {}
                                Err(_) => {
                                    refused
                                        .insert(id.clone(), StartupBlocked::CurrentBindingRequired);
                                    continue;
                                }
                            }
                        }
                        match coordinator.preview_cold(&boot, &seal, &manifest) {
                            Ok(()) => (),
                            Err(ColdPreviewRejection::Component(reason)) => {
                                refused.insert(id.clone(), reason);
                            }
                            Err(ColdPreviewRejection::Transaction(reason)) => {
                                tracing::debug!(%reason, "cold transaction preview refused");
                                whole_cut_changed = true;
                                break;
                            }
                        }
                    }
                    if whole_cut_changed {
                        refused.clear();
                        None
                    } else {
                        adopted_exclusions = exclusions(Some(&seal));
                        adopt(inputs, boot, seal)?
                    }
                }
                Err(
                    storage::StorageError::Serialization(_)
                    | storage::StorageError::Tombstoned { .. },
                ) => None,
                Err(error) => return Err(error.into()),
            }
        }
        _ => {
            inputs.writer.quarantine_ambiguous_clean_stops(
                boot.storage_evidence().clone(),
                seals
                    .iter()
                    .map(|s| (s.id().to_owned(), s.revision()))
                    .collect(),
            )?;
            None
        }
    };
    inputs
        .runtime
        .record_cold_excluded_children(if adopted.is_some() {
            adopted_exclusions
        } else {
            fallback_exclusions
        });
    if verified.len() > 1 {
        log_seal_rejection(ColdSealRejection::Ambiguous);
    }
    for (id, revision) in db.cold_restart_candidates()? {
        if adopted.as_deref() != Some(&id) {
            let rejection = if verified.contains(&id) {
                None
            } else {
                db.cold_seal_rejection(&id, revision, &boot_identity)?
            };
            inputs
                .writer
                .quarantine_cold_restart(id, revision, rejection)?;
            if let Some(reason) = rejection {
                log_seal_rejection(reason);
            }
        }
    }
    if let Some(id) = adopted {
        for (manifest, reason) in &refused {
            inputs.runtime.require_recovery_manifest(manifest)?;
            let tx = db
                .restart_transaction(&id)?
                .ok_or("adopted clean stop disappeared")?;
            let component = tx
                .components
                .iter()
                .find(|component| &component.manifest_id == manifest)
                .ok_or("adopted clean component disappeared")?;
            inputs.writer.mutate_restart(
                id.clone(),
                Some(tx.revision),
                RestartMutation::Dispose {
                    manifest_id: manifest.clone(),
                    expected_revision: component.revision,
                    disposition: RestartDisposition::Quarantined,
                    claim_id: None,
                    reason: Some(format!("{reason:?}")),
                },
            )?;
        }
    } else {
        refused.clear();
    }
    Ok(refused)
}

/// A member record that passed seal verification (it is only an opaque string
/// to storage) but that this build cannot decode costs its own component only;
/// the rest of the seal stays adoptable. The component is quarantined after
/// adoption, reported and counted by `announce_needs_attention`.
fn refuse_unreadable(refused: &mut BTreeMap<String, StartupBlocked>, manifest: &str) {
    tracing::warn!(target: crate::logging::RESTART_DIAGNOSTIC_TARGET, manifest, "cold startup could not read a clean stop component; refusing only that component");
    refused.insert(manifest.to_owned(), StartupBlocked::NeedsAttention);
}

fn log_seal_rejection(reason: ColdSealRejection) {
    let reason_kind = reason.kind();
    if let ColdSealRejection::VersionMismatch {
        sealed, current, ..
    } = reason
    {
        tracing::warn!(target: crate::logging::RESTART_DIAGNOSTIC_TARGET, reason_kind, sealed, current, "cold startup did not adopt clean stop seal");
    } else {
        tracing::warn!(target: crate::logging::RESTART_DIAGNOSTIC_TARGET, reason_kind, "cold startup did not adopt clean stop seal");
    }
}

pub(super) fn announce_needs_attention(
    runtime: &runtime::AgentRuntime,
    report: &RecoveryStartupReport,
) {
    use event_bus::event::diagnostic_codes;
    use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event};
    use runtime::quiesce::RecoveryReason;
    let quarantined = report
        .components
        .iter()
        .filter(|component| component.state == RecoveryState::Quarantined)
        .count();
    let unsealed = report
        .scan
        .planning
        .skipped
        .iter()
        .filter(|outcome| outcome.reason == RecoveryReason::NoCommittedManifest)
        .count();
    if quarantined == 0 && unsealed == 0 {
        return;
    }
    let detail = format!(
        "Automatic recovery did not start {quarantined} quarantined graph(s) and {unsealed} \
         run(s) without committed capture evidence. Review recovery diagnostics before continuing.",
    );
    tracing::warn!(target: crate::logging::RESTART_DIAGNOSTIC_TARGET, %detail, "cold startup needs attention");
    runtime.event_bus().emit(Event::new(DiagnosticEvent {
        source: "restart".into(),
        severity: DiagnosticSeverity::Warning,
        code: diagnostic_codes::RESTART_COLD_NEEDS_ATTENTION.into(),
        detail,
        run_id: None,
        thread_id: None,
        call_id: None,
    }));
}

fn captured_archive(
    manifest: &storage::recovery::RecoveryManifestRecord,
) -> Result<Option<storage::recovery::restart::ArchivedWaitingThread>, serde_json::Error> {
    use runtime::quiesce::{ResumePolicy, RunRecoveryRecord};
    for member in manifest.members.iter().filter(|member| member.resume) {
        let record: RunRecoveryRecord = serde_json::from_str(&member.record_json)?;
        if let ResumePolicy::CoreOwnedArchivedWaiting { thread } = record.recipe.policy {
            return Ok(Some(thread));
        }
    }
    Ok(None)
}

fn adopt(
    inputs: &CoreStartupInputs,
    boot: runtime::ColdRestartBoot,
    seal: storage::recovery::restart::clean_stop::GenuineSeal,
) -> Result<Option<String>, BootstrapError> {
    use runtime::RestartAdoptionFailure::{Rejected, Unconfirmed};
    let id = seal.id().to_owned();
    let result = match inputs.runtime.adopt_clean_restart(boot, seal) {
        Err(failure) if failure.failure == Unconfirmed => inputs
            .runtime
            .adopt_clean_restart(failure.boot, failure.seal),
        result => result,
    };
    match result {
        Ok(()) => Ok(Some(id)),
        Err(failure) if failure.failure == Rejected => Ok(None),
        Err(failure) => Err(failure),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::HostBackend;
    use crate::lifecycle::shutdown_watchdog::test_clock::{self, TestClock};
    use crate::startup_gate::{EarlyAccept, tests::Client};
    use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};
    use workbench_protocol::handshake::HandshakeReply;

    #[tokio::test]
    async fn product_cold_start_records_an_old_seals_storage_version_mismatch() {
        use storage::recovery::quarantine::QuarantineReason;
        use storage::recovery::restart::RestartPhase;
        use storage::recovery::restart::clean_stop::{ColdBoot, ColdBootIdentity};
        use tracing_subscriber::layer::SubscriberExt;

        let dir = test_socket_dir::SplitDir::new();
        let config = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        let storage = storage::StorageConfig {
            db_path: dir.path().join("evorch-events.db"),
            ..Default::default()
        };
        let current = *storage::supported_schema_versions().unwrap().end();
        let old = current - 2;
        let previous = storage::Storage::open(storage.clone()).unwrap();
        let sealed = seal_fixture(
            &previous.handle(),
            config.identity(),
            current,
            &[(77, "old-component", "{}".into())],
        );
        // A successful seal is the previous writer's last transaction.
        previous.close();

        let id = &sealed.metadata.restart_id;
        let db = storage::Database::open(&storage).unwrap();
        let boot = ColdBoot::fixture(ColdBootIdentity {
            db_identity: db.retention_identity().unwrap(),
            config_identity: config.identity().into(),
            epoch: 2,
            build: "current-build".into(),
            handoff_version: sealed.metadata.handoff_version,
            snapshot_version: sealed.metadata.snapshot_version,
            storage_version: current,
        });
        let control = db.clean_stop_seals(&boot).unwrap();
        assert_eq!(control.len(), 1);
        assert_eq!(control[0].id(), id);
        db.rewrite_clean_seal_storage_version_for_test(id, old)
            .unwrap();
        assert!(db.clean_stop_seals(&boot).unwrap().is_empty());
        drop(db);

        let launch = core_instance::LaunchGuard::acquire(&config).unwrap();
        let instance = Arc::new(core_instance::Instance::acquire(&launch, dir.sockets()).unwrap());
        drop(launch);
        let mut host = BootstrappedHost::open_cold_product(
            BootstrapOptions {
                config_dir: dir.path().into(),
                project_root: dir.path().into(),
                ownership_root: dir.sockets().join("owners"),
            },
            &instance.identity,
        )
        .await
        .unwrap();
        // Use the production target filter, with a synchronous writer on this current-thread runtime.
        let log_path = dir.path().join("restart-test.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let subscriber = tracing_subscriber::registry().with(crate::logging::file_layer(log));
        let _guard = tracing::subscriber::set_default(subscriber);
        let hook = CoreGraphRecovery::for_cold_product(instance, TestClock::default().observer());
        host.activate_cold_product(&hook).await.unwrap();

        let db = storage::Database::open_read_only(&storage.db_path).unwrap();
        let tx = db.restart_transaction(id).unwrap().unwrap();
        assert_eq!(tx.phase, RestartPhase::Invalidated);
        assert_eq!(tx.revision, sealed.revision + 1);
        assert!(tx.adopted_epoch.is_none());
        assert_eq!(
            tx.failure_reason.unwrap(),
            format!("clean stop seal storage_version mismatch: sealed={old}, current={current}"),
        );
        let graphs = db.quarantine_snapshot(10).unwrap().graphs;
        assert_eq!(graphs.len(), 1);
        assert_eq!(&graphs[0].restart_id, id);
        assert_eq!(graphs[0].reason, QuarantineReason::ColdBoot);

        let log = std::fs::read_to_string(&log_path).unwrap();
        let line = log
            .lines()
            .find(|line| line.contains("storage_version mismatch"))
            .unwrap_or_else(|| panic!("missing saved restart diagnostic: {log}"));
        assert!(
            line.contains(crate::logging::RESTART_DIAGNOSTIC_TARGET),
            "{line}"
        );
        assert!(
            line.contains(&format!("sealed={old} current={current}")),
            "{line}"
        );
        assert!(
            !line.contains(id) && !line.contains(&sealed.metadata.config_identity),
            "{line}"
        );
        host.shutdown().await.unwrap();
    }

    /// One sealed clean stop whose components each hold one run, given as
    /// `(run number, manifest id, record_json)`.
    fn seal_fixture(
        writer: &storage::StorageHandle,
        config_identity: &str,
        storage_version: u32,
        components: &[(u64, &str, String)],
    ) -> storage::recovery::restart::RestartTransaction {
        seal_fixture_with_threads(writer, config_identity, storage_version, components, false)
    }

    /// `threaded` gives every member a thread, so an adopted graph that is not
    /// resumed counts as undisposed.
    fn seal_fixture_with_threads(
        writer: &storage::StorageHandle,
        config_identity: &str,
        storage_version: u32,
        components: &[(u64, &str, String)],
        threaded: bool,
    ) -> storage::recovery::restart::RestartTransaction {
        use storage::recovery::{
            RECOVERY_SCHEMA_VERSION, RecoveryManifestRecord, RecoveryMemberRecord,
            restart::{
                RestartExpectedMember, RestartMetadata, RestartPurpose,
                clean_stop::{Inventory, SealCommit},
            },
        };
        use storage::resume_intent::ResumeIntentRecord;

        let incarnation = "old-incarnation";
        let runs: Vec<String> = components
            .iter()
            .map(|(number, ..)| runtime::RunId::new(*number).to_string())
            .collect();
        for run in &runs {
            let intent = ResumeIntentRecord {
                run_id: run.clone(),
                incarnation: incarnation.into(),
                payload: serde_json::json!({
                    "run_id": run, "incarnation": incarnation, "active": true,
                    "stop_reason": null, "tool_intent": [], "initial_input": {"id": "initial"},
                    "wait": {"kind": "admission_queued"}
                })
                .to_string(),
            };
            writer.save_resume_intent(intent, None).unwrap();
        }
        let id = "old-seal-fixture";
        let metadata = RestartMetadata {
            restart_id: id.into(),
            capture_id: "old-capture".into(),
            config_identity: config_identity.into(),
            old_epoch: 1,
            old_build: "old-build".into(),
            purpose: RestartPurpose::CleanStop,
            handoff_version: core_instance::HANDOFF_FORMAT_VERSION,
            snapshot_version: crate::restart::SNAPSHOT_FORMAT_VERSION,
            storage_version,
            old_builtin_tool_names: BTreeSet::new(),
            old_compiled_catalog_fingerprint: None,
            new_compiled_catalog_fingerprint: None,
            old_effective_tools_fingerprint: None,
            new_effective_tools_fingerprint: None,
        };
        let step = |rev, mutation| writer.mutate_restart(id.into(), rev, mutation).unwrap();
        let tx = step(None, RestartMutation::Create(Box::new(metadata)));
        let mut tx = step(
            Some(tx.revision),
            RestartMutation::BeginCleanCapture {
                expected: runs
                    .iter()
                    .map(|run| RestartExpectedMember {
                        run_id: run.clone(),
                        incarnation: incarnation.into(),
                        root_run_id: run.clone(),
                        thread_id: threaded.then(|| format!("thread-{run}")),
                        intent_revision: 0,
                        snapshot: None,
                        clean_snapshot_header_revision: None,
                        pending_follow_up_ids: Vec::new(),
                        lane_id: None,
                    })
                    .collect(),
                inventory: Inventory {
                    members: runs.clone(),
                    edges: vec![],
                    excluded: vec![],
                },
            },
        );
        for (run, (_, manifest_id, record_json)) in runs.into_iter().zip(components) {
            tx = step(
                Some(tx.revision),
                RestartMutation::SaveComponent(RecoveryManifestRecord {
                    manifest_id: (*manifest_id).into(),
                    schema_version: RECOVERY_SCHEMA_VERSION,
                    committed: false,
                    superseded: false,
                    edges: vec![],
                    members: vec![RecoveryMemberRecord {
                        run_id: run,
                        incarnation: incarnation.into(),
                        intent_revision: 0,
                        snapshot: None,
                        resume: true,
                        record_json: record_json.clone(),
                    }],
                }),
            );
        }
        let tx = step(Some(tx.revision), RestartMutation::Commit);
        // The seal API requires a deadline; the barrier ACK is the completion signal.
        let commit =
            SealCommit::new(std::time::Instant::now() + std::time::Duration::from_secs(3600));
        writer.barrier_for_clean_stop(&commit).unwrap();
        step(
            Some(tx.revision),
            RestartMutation::SealCleanStop {
                capture_digest: tx.manifest_digest.unwrap(),
                commit,
            },
        )
    }

    /// A record this build cannot decode costs only its own component: the seal
    /// is still adopted, the unreadable component is quarantined, and the
    /// failure reaches the log and the event bus.
    #[tokio::test]
    async fn one_unreadable_component_record_does_not_stop_the_clean_stop_seal() {
        use event_bus::EventKind;
        use storage::recovery::restart::{RestartDisposition, RestartPhase};
        use tracing_subscriber::layer::SubscriberExt;

        let dir = test_socket_dir::SplitDir::new();
        let config = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        let storage = storage::StorageConfig {
            db_path: dir.path().join("evorch-events.db"),
            ..Default::default()
        };
        let current = *storage::supported_schema_versions().unwrap().end();
        let previous = storage::Storage::open(storage.clone()).unwrap();
        let good_run = runtime::RunId::new(77);
        let good_record = runtime::quiesce::RunRecoveryRecord {
            version: 1,
            run_id: good_run,
            old_incarnation: "old-incarnation".into(),
            intent_revision: 0,
            parent: None,
            root: good_run,
            thread: Some("good-thread".into()),
            project: Some(dir.path().into()),
            role: "Worker".into(),
            recipe: runtime::quiesce::RecoveryRecipe {
                settings_reference: runtime::quiesce::CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                policy: runtime::quiesce::ResumePolicy::CoreOwned,
                goal_id: None,
                lane: None,
                descriptor: None,
            },
            clean_lane: None,
            waits: vec![],
            deliveries: vec![],
            next_message_id: 1,
            completion: None,
            completion_generation: None,
            idle_turn_observed: false,
            auto_wakes: 0,
            user_reset_generation: 0,
            input_ids: vec![],
        };
        let sealed = seal_fixture(
            &previous.handle(),
            config.identity(),
            current,
            &[
                (
                    77,
                    "good-component",
                    serde_json::to_string(&good_record).unwrap(),
                ),
                (78, "bad-component", "{\"unknown\":\"format\"}".into()),
            ],
        );
        previous.close();

        let launch = core_instance::LaunchGuard::acquire(&config).unwrap();
        let instance = Arc::new(core_instance::Instance::acquire(&launch, dir.sockets()).unwrap());
        drop(launch);
        let mut host = BootstrappedHost::open_cold_product(
            BootstrapOptions {
                config_dir: dir.path().into(),
                project_root: dir.path().into(),
                ownership_root: dir.sockets().join("owners"),
            },
            &instance.identity,
        )
        .await
        .unwrap();
        let log_path = dir.path().join("restart-test.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let subscriber = tracing_subscriber::registry().with(crate::logging::file_layer(log));
        let _guard = tracing::subscriber::set_default(subscriber);
        let mut events = host.runtime.event_bus().subscribe();
        let hook = CoreGraphRecovery::for_cold_product(instance, TestClock::default().observer());
        host.activate_cold_product(&hook).await.unwrap();

        let db = storage::Database::open_read_only(&storage.db_path).unwrap();
        let tx = db
            .restart_transaction(&sealed.metadata.restart_id)
            .unwrap()
            .unwrap();
        assert_eq!(tx.phase, RestartPhase::Adopted, "the seal must be adopted");
        let component = |id: &str| tx.components.iter().find(|c| c.manifest_id == id).unwrap();
        let bad = component("bad-component");
        assert_eq!(bad.disposition, RestartDisposition::Quarantined);
        assert_eq!(bad.reason.as_deref(), Some("NeedsAttention"));

        let log = std::fs::read_to_string(&log_path).unwrap();
        let line = log
            .lines()
            .find(|line| line.contains("could not read a clean stop component"))
            .unwrap_or_else(|| panic!("missing diagnostic: {log}"));
        assert!(
            line.contains(crate::logging::RESTART_DIAGNOSTIC_TARGET),
            "{line}"
        );
        loop {
            // The attention diagnostic was emitted before startup returned.
            let event = events.recv().await.unwrap();
            if let EventKind::Diagnostic(diagnostic) = event.kind
                && diagnostic.code
                    == event_bus::event::diagnostic_codes::RESTART_COLD_NEEDS_ATTENTION
            {
                break;
            }
        }
        host.shutdown().await.unwrap();
    }

    /// The production cold hook announces the teardown to its watchdog before
    /// the failed activation's cleanup is awaited. A service that stops only
    /// when released holds that cleanup open while the deadline is read.
    #[tokio::test]
    async fn failed_cold_activation_starts_the_ordinary_budget_before_its_cleanup_finishes() {
        let dir = test_socket_dir::SplitDir::new();
        let config = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        let launch = core_instance::LaunchGuard::acquire(&config).unwrap();
        let instance = Arc::new(core_instance::Instance::acquire(&launch, dir.sockets()).unwrap());
        drop(launch);
        let mut host = BootstrappedHost::open_cold_product(
            BootstrapOptions {
                config_dir: dir.path().into(),
                project_root: dir.path().into(),
                ownership_root: dir.sockets().join("owners"),
            },
            &instance.identity,
        )
        .await
        .unwrap();
        // Recovery reads the configuration again and cannot parse this one.
        std::fs::write(dir.path().join("config.toml"), "not = [valid").unwrap();
        let (cleanup_started, started) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        host.services.start("hold-cleanup", |stop| async move {
            let _ = stop.await;
            let _ = cleanup_started.send(());
            let _ = released.await;
            Ok(())
        });
        let observer = TestClock::default().observer();
        let progress = startup_progress();
        let backend = Arc::new(HostBackend::new(
            host.host.clone(),
            instance.identity.clone(),
        ));
        let path = dir.sockets().join("startup.sock");
        let early = EarlyAccept::start(
            tokio::net::UnixListener::bind(&path).unwrap(),
            backend.clone(),
            progress.subscribe(),
        );
        let mut held = Client::hello(&path, "held").await;
        held.starting().await;
        let hook = CoreGraphRecovery::for_cold_product_with_progress(
            instance.clone(),
            observer.clone(),
            progress,
        );
        let (activation, armed) = tokio::join!(host.activate_cold_product(&hook), async {
            started.await.unwrap();
            // The cleanup is still held open: the connection has already ended,
            // without an answer.
            assert_eq!(held.reply().await, None);
            let armed = test_clock::deadline(&observer);
            release.send(()).unwrap();
            armed
        });
        assert!(activation.is_err(), "the activation must fail");
        assert_eq!(
            test_clock::parts(armed),
            (test_clock::NORMAL_NS, test_clock::Kind::Normal)
        );
        early.abort().await;
        assert_eq!(Arc::strong_count(&backend), 1);
    }

    fn startup_progress() -> Progress {
        Progress::new(
            crate::startup_timing::ServeClock::start(),
            StartupStep::PreparingRecovery,
        )
    }

    /// The number of components in the steps of one whole start.
    fn assert_recovery_steps(steps: &[StartupStep]) -> usize {
        let [
            StartupStep::PreparingRecovery,
            restoring @ ..,
            StartupStep::StartingServices,
        ] = steps
        else {
            panic!("unexpected steps: {steps:?}");
        };
        let total = restoring.len();
        for (index, step) in restoring.iter().enumerate() {
            assert_eq!(
                *step,
                StartupStep::RestoringWork {
                    current: u32::try_from(index + 1).unwrap(),
                    total: u32::try_from(total).unwrap(),
                }
            );
        }
        total
    }

    #[tokio::test]
    async fn a_cold_start_with_nothing_to_restore_reports_no_component() {
        let dir = test_socket_dir::SplitDir::new();
        let (instance, mut host) = open_cold(&dir).await;
        let progress = startup_progress();
        let hook = CoreGraphRecovery::for_cold_product_with_progress(
            instance,
            TestClock::default().observer(),
            progress.clone(),
        );
        host.activate_cold_product(&hook).await.unwrap();
        assert_eq!(assert_recovery_steps(&progress.recorded()), 0);
        host.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_cold_start_reports_each_component_it_restores() {
        let dir = test_socket_dir::SplitDir::new();
        let config = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        let storage = storage::StorageConfig {
            db_path: dir.path().join("evorch-events.db"),
            ..Default::default()
        };
        let current = *storage::supported_schema_versions().unwrap().end();
        let previous = storage::Storage::open(storage).unwrap();
        let unreadable = String::from("{\"unknown\":\"format\"}");
        seal_fixture(
            &previous.handle(),
            config.identity(),
            current,
            &[
                (77, "first-component", unreadable.clone()),
                (78, "second-component", unreadable),
            ],
        );
        previous.close();
        let (instance, mut host) = open_cold(&dir).await;
        let progress = startup_progress();
        let hook = CoreGraphRecovery::for_cold_product_with_progress(
            instance,
            TestClock::default().observer(),
            progress.clone(),
        );
        host.activate_cold_product(&hook).await.unwrap();
        assert!(assert_recovery_steps(&progress.recorded()) > 0);
        host.shutdown().await.unwrap();
    }

    // With one async worker, the synchronous recovery leaves it free: a client
    // is accepted and answered while the scan is blocked. Running the scan in
    // place would never deliver the step, and the test would not finish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_blocked_recovery_scan_does_not_stop_the_startup_handshake() {
        let dir = test_socket_dir::SplitDir::new();
        let (instance, mut host) = open_cold(&dir).await;
        let progress = startup_progress();
        let backend = Arc::new(HostBackend::new(
            host.host.clone(),
            instance.identity.clone(),
        ));
        let path = dir.sockets().join("startup.sock");
        let early = EarlyAccept::start(
            tokio::net::UnixListener::bind(&path).unwrap(),
            backend,
            progress.subscribe(),
        );
        let (at_scan, release) = progress.hold_before_scan();
        let hook = CoreGraphRecovery::for_cold_product_with_progress(
            instance,
            TestClock::default().observer(),
            progress,
        );
        let (activation, ()) = tokio::join!(host.activate_cold_product(&hook), async {
            at_scan.await.unwrap();
            let mut client = Client::hello(&path, "during-scan").await;
            assert_eq!(
                client.reply().await,
                Some(HandshakeReply::Starting(StartupStep::PreparingRecovery))
            );
            release.send(()).unwrap();
        });
        activation.unwrap();
        early.abort().await;
        host.shutdown().await.unwrap();
    }

    async fn open_cold(
        dir: &test_socket_dir::SplitDir,
    ) -> (Arc<core_instance::Instance>, BootstrappedHost) {
        let config = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        let launch = core_instance::LaunchGuard::acquire(&config).unwrap();
        let instance = Arc::new(core_instance::Instance::acquire(&launch, dir.sockets()).unwrap());
        drop(launch);
        let host = BootstrappedHost::open_cold_product(
            BootstrapOptions {
                config_dir: dir.path().into(),
                project_root: dir.path().into(),
                ownership_root: dir.sockets().join("owners"),
            },
            &instance.identity,
        )
        .await
        .unwrap();
        (instance, host)
    }

    /// What the storage alone says is undisposed under `epoch`, by the same
    /// predicates the collector uses.
    fn stored_undisposed(
        storage: &storage::StorageConfig,
        epoch: Option<workbench_protocol::wire::InstanceEpoch>,
    ) -> u64 {
        let (graphs, headers) = storage::Database::read_owned_graphs(storage, |db| {
            Ok((db.owned_graph_snapshots()?, db.recovery_graph_headers()?))
        })
        .unwrap();
        workbench_host::bootstrap::recovery_disposal::collect_undisposed(&graphs, &headers, epoch)
            .unwrap()
            .count
            .0
    }

    /// A product cold start with no seal: the collector stays closed until the
    /// cold recovery's own rebuild, then is Ready with nothing undisposed.
    #[tokio::test]
    async fn a_cold_start_without_a_seal_opens_the_collector_only_at_activation() {
        let dir = test_socket_dir::SplitDir::new();
        let (instance, mut host) = open_cold(&dir).await;
        let collector = host.graph_collector().clone();
        assert!(
            collector.snapshot().is_err(),
            "nothing has been observed before activation"
        );
        let hook = CoreGraphRecovery::for_cold_product(instance, TestClock::default().observer());
        host.activate_cold_product(&hook).await.unwrap();
        assert_eq!(collector.snapshot().unwrap().count.0, 0);
        host.shutdown().await.unwrap();
    }

    /// A graph the cold recovery adopts and quarantines is in the collector's
    /// inventory when the first request can be asked, so restart admission
    /// sees it. Before the rebuild moved after adoption it was invisible.
    #[tokio::test]
    async fn an_adopted_quarantined_graph_is_in_the_live_inventory_and_blocks_admission() {
        use storage::recovery::restart::RestartPhase;

        let dir = test_socket_dir::SplitDir::new();
        let config = core_instance::ConfigIdentity::new(dir.path()).unwrap();
        let storage = storage::StorageConfig {
            db_path: dir.path().join("evorch-events.db"),
            ..Default::default()
        };
        let current = *storage::supported_schema_versions().unwrap().end();
        let previous = storage::Storage::open(storage.clone()).unwrap();
        let sealed = seal_fixture_with_threads(
            &previous.handle(),
            config.identity(),
            current,
            &[(78, "bad-component", "{\"unknown\":\"format\"}".into())],
            true,
        );
        previous.close();

        let (instance, mut host) = open_cold(&dir).await;
        let collector = host.graph_collector().clone();
        let hook = CoreGraphRecovery::for_cold_product(instance, TestClock::default().observer());
        host.activate_cold_product(&hook).await.unwrap();

        let db = storage::Database::open_read_only(&storage.db_path).unwrap();
        let tx = db
            .restart_transaction(&sealed.metadata.restart_id)
            .unwrap()
            .unwrap();
        assert_eq!(tx.phase, RestartPhase::Adopted);
        let epoch = collector.epoch();
        assert_eq!(tx.adopted_epoch, epoch.map(|epoch| epoch.0));
        let stored = stored_undisposed(&storage, epoch);
        assert_eq!(stored, 1, "the quarantined graph is undisposed in storage");
        let snapshot = collector.snapshot().unwrap();
        assert_eq!(snapshot.count.0, stored);
        let adopted =
            storage::Database::read_owned_graphs(&storage, |db| db.owned_graph_snapshots())
                .unwrap();
        let adopted: Vec<_> = adopted
            .iter()
            .filter(|g| g.adopted_epoch == epoch.map(|epoch| epoch.0))
            .collect();
        assert_eq!(adopted.len(), 1, "one graph was adopted and quarantined");
        assert_eq!(snapshot.references.len(), 1);
        assert_eq!(
            snapshot.references[0].revision,
            workbench_protocol::wire::Revision(adopted[0].cas.component.revision),
            "the reference names the quarantined component's stored revision"
        );
        let refused = collector.admit(
            epoch.unwrap(),
            snapshot.snapshot_revision,
            &mut || Ok(()),
            |_| Arc::new(|| false),
        );
        assert!(refused.is_err(), "restart admission must see the graph");
        host.shutdown().await.unwrap();
    }

    /// The reason a collector closes reaches the saved log through the product's
    /// own file layer: its target, a fixed reason code and the manifest only.
    #[tokio::test]
    async fn closing_the_collector_is_saved_in_the_restart_diagnostic_log() {
        use runtime::runtime::graph_observation::GraphObserver;
        use tracing_subscriber::layer::SubscriberExt;

        let dir = test_socket_dir::SplitDir::new();
        let (instance, mut host) = open_cold(&dir).await;
        let log_path = dir.path().join("collector-test.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let subscriber = tracing_subscriber::registry().with(crate::logging::file_layer(log));
        let _guard = tracing::subscriber::set_default(subscriber);
        let hook = CoreGraphRecovery::for_cold_product(instance, TestClock::default().observer());
        host.activate_cold_product(&hook).await.unwrap();
        let collector = host.graph_collector().clone();
        assert_eq!(
            collector
                .begin_automatic_change("outside-manifest")
                .unwrap(),
            None
        );
        assert_eq!(
            collector.begin_automatic_change("other-manifest").unwrap(),
            None
        );

        let log = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<_> = log
            .lines()
            .filter(|line| line.contains("automatic_change_outside_inventory"))
            .collect();
        assert_eq!(lines.len(), 1, "only the transition is logged: {log}");
        let line = lines[0];
        assert!(
            line.contains("WARN evorch_core::restart_diagnostic:"),
            "{line}"
        );
        assert!(line.contains("outside-manifest"), "{line}");
        host.shutdown().await.unwrap();
    }
}
