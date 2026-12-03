use super::*;
use std::collections::BTreeMap;
use storage::recovery::restart::{RestartDisposition, RestartMutation};
use workbench_host::bootstrap::BootstrapError;

struct ProductColdRecovery(
    Arc<core_instance::Instance>,
    crate::lifecycle::shutdown_watchdog::Observer,
);

impl CoreGraphRecovery {
    /// `teardown` starts the shutdown budget when a failed activation begins
    /// its internal cleanup.
    pub fn for_cold_product(
        instance: Arc<core_instance::Instance>,
        teardown: crate::lifecycle::shutdown_watchdog::Observer,
    ) -> impl CoreStartupHook {
        ProductColdRecovery(instance, teardown)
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
            Arc::new(UnsupportedRecoveryAdmin),
            Some(self.0.clone()),
        )
    }
    fn teardown_started(&self) {
        self.1.teardown_started();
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
            let validation = db.validate_clean_stop_current(boot.storage_evidence(), &seal);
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
                                whole_cut_changed = true;
                                break;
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
    for (id, revision) in db.cold_restart_candidates()? {
        if adopted.as_deref() != Some(&id) {
            inputs.writer.quarantine_cold_restart(id, revision)?;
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
    use crate::lifecycle::shutdown_watchdog::test_clock::{self, TestClock};
    use workbench_host::bootstrap::{BootstrapOptions, BootstrappedHost};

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
        let hook = CoreGraphRecovery::for_cold_product(instance, observer.clone());
        let (activation, armed) = tokio::join!(host.activate_cold_product(&hook), async {
            started.await.unwrap();
            let armed = test_clock::deadline(&observer);
            release.send(()).unwrap();
            armed
        });
        assert!(activation.is_err(), "the activation must fail");
        assert_eq!(
            test_clock::parts(armed),
            (test_clock::NORMAL_NS, test_clock::Kind::Normal)
        );
    }
}
