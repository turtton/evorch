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
