//! Graph startup and bounded activation jobs.
use crate::recovery_startup::*;
use crate::startup_gate::Progress;
use std::{
    collections::BTreeSet,
    sync::{
        Arc, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tracing::Instrument as _;
use workbench_host::areas::workspace::SidebarArchiveLease;
use workbench_host::bootstrap::{
    core_startup::{
        CoreStartupDiagnostics, CoreStartupFuture, CoreStartupHook, CoreStartupInputs,
        RecoveryAdminPort,
    },
    recovery::catalog::RecoveryCatalog,
    services::BackgroundServices,
};
use workbench_protocol::handshake::StartupStep;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryState {
    Activated,
    Blocked,
    Released,
    Quarantined,
    Skipped,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RecoveryDiagnostic {
    pub manifest_id: String,
    pub runs: Vec<runtime::RunId>,
    pub state: RecoveryState,
    pub reason: Option<StartupBlocked>,
    pub manual_continue: bool,
}
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RecoveryStartupReport {
    pub scan: StartupScan,
    pub components: Vec<RecoveryDiagnostic>,
}
pub mod admin;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod clean_cold;
use admin::{RecoveryAdminActor, RecoveryAdminContext, RecoveryAdminHandler, RecoveryRequest};

#[derive(Clone)]
pub struct RecoveryDiagnostics {
    report: Arc<RwLock<RecoveryStartupReport>>,
    retry_count: Arc<AtomicUsize>,
    retry_ids: Arc<RwLock<BTreeSet<String>>>,
    jobs: Arc<AtomicUsize>,
    admin: Arc<RecoveryAdminActor>,
}
impl RecoveryDiagnostics {
    fn publish_retry(&self, retry: &BTreeSet<String>) {
        *self
            .retry_ids
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = retry.clone();
        self.retry_count.store(retry.len(), Ordering::Release);
    }
}
impl CoreStartupDiagnostics for RecoveryDiagnostics {
    fn automatic_retry_pending(&self, manifest: &str) -> bool {
        self.retry_ids
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(manifest)
    }
    fn has_pending_work(&self) -> bool {
        self.retry_count.load(Ordering::Acquire) != 0 || self.jobs.load(Ordering::Acquire) != 0
    }
    fn recovery_admin(&self) -> &dyn RecoveryAdminPort {
        self.admin.as_ref()
    }
    fn snapshot(&self) -> serde_json::Value {
        serde_json::to_value(
            &*self
                .report
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .expect("payload-free report is serializable")
    }
}
/// Core startup implementation; embedded open remains unchanged.
pub struct CoreGraphRecovery;
impl CoreStartupHook for CoreGraphRecovery {
    fn start<'a>(
        &'a self,
        inputs: CoreStartupInputs,
        services: &'a mut BackgroundServices,
    ) -> CoreStartupFuture<'a> {
        start_recovery(inputs, services, product_resume(), None, None)
    }
}
/// The manual Resume of the product: an existing Prepared claim only, under the authority checks
/// of [`crate::recovery_admin::ExistingPreparedResume`].
fn product_resume() -> Arc<dyn RecoveryAdminHandler> {
    Arc::new(crate::recovery_admin::ExistingPreparedResume::default())
}
/// Installs the leaf implementation without introducing a host-to-core dependency.
pub struct CoreGraphRecoveryWithAdmin(Arc<dyn RecoveryAdminHandler>);
impl CoreGraphRecovery {
    pub fn with_admin_handler(
        handler: Arc<dyn RecoveryAdminHandler>,
    ) -> CoreGraphRecoveryWithAdmin {
        CoreGraphRecoveryWithAdmin(handler)
    }
}
impl CoreStartupHook for CoreGraphRecoveryWithAdmin {
    fn start<'a>(
        &'a self,
        inputs: CoreStartupInputs,
        services: &'a mut BackgroundServices,
    ) -> CoreStartupFuture<'a> {
        start_recovery(inputs, services, self.0.clone(), None, None)
    }
}
fn start_recovery<'a>(
    inputs: CoreStartupInputs,
    services: &'a mut BackgroundServices,
    handler: Arc<dyn RecoveryAdminHandler>,
    cold_instance: Option<Arc<core_instance::Instance>>,
    progress: Option<Progress>,
) -> CoreStartupFuture<'a> {
    Box::pin(async move {
        match inputs.mode {
            workbench_host::bootstrap::core_startup::CoreBootMode::Cold => {
                if inputs.runtime.has_planned_restart_handoff() {
                    return Err("planned proof in cold bootstrap".into());
                }
                // The learning cleanup requires the old graphs to be quarantined. A
                // product cold start does that in `clean_cold::classify`, so its
                // cleanup runs after the classification.
                if cold_instance.is_none() {
                    inputs.runtime.quarantine_cold_restarts()?;
                    inputs.runtime.quarantine_cold_learning_from_proc()?;
                }
            }
            workbench_host::bootstrap::core_startup::CoreBootMode::PlannedHandoff => {
                if cold_instance.is_some() || !inputs.runtime.has_planned_restart_handoff() {
                    return Err("planned bootstrap requires inherited proof".into());
                }
            }
        }
        let config = config::Config::load_strict(&config::LoadOptions {
            user_config_dir: Some(inputs.options.config_dir.clone()),
            project_dir: Some(inputs.options.project_root.clone()),
            read_env: false,
            ..Default::default()
        })?;
        let catalog = RecoveryCatalog::preload_for_projects(
            &inputs.options,
            &config,
            &inputs.projects,
            services,
        )
        .await?;
        catalog.publish_projects(&inputs.runtime, &inputs.projects);
        let (admin, mut requests) = RecoveryAdminActor::channel();
        let diagnostics = RecoveryDiagnostics {
            report: Default::default(),
            retry_count: Default::default(),
            retry_ids: Default::default(),
            jobs: Default::default(),
            admin: Arc::new(admin),
        };
        let output = diagnostics.clone();
        let (ready, started) = tokio::sync::oneshot::channel();
        let services_progress = progress.clone();
        services.start("graph-recovery", |mut stop| async move {
                let product_cold = cold_instance.is_some();
                let start_inputs = inputs.startup.try_clone()?;
                let coordinator = match first_pass(product_cold, || StartupCoordinator::new(StartupInputs {
                    runtime: &inputs.runtime,
                    storage: &inputs.storage, writer: &inputs.writer,
                    options: &inputs.options, projects: &inputs.projects,
                }, start_inputs, catalog)) {
                    Ok(coordinator) => coordinator,
                    Err(reason) => {
                        let _ = ready.send(Err(format!("graph startup fence: {reason:?}")));
                        return Ok(());
                    }
                };
                #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                let refused = match cold_instance {
                    Some(instance) => match first_pass(product_cold, || clean_cold::classify(&inputs, &coordinator, instance)) {
                        Ok(refused) => refused,
                        Err(error) => {
                            let _ = ready.send(Err(format!("cold graph classification: {error}")));
                            return Ok(());
                        }
                    },
                    None => Default::default(),
                };
                #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                if product_cold {
                    if let Err(error) = first_pass(product_cold, || inputs.runtime.quarantine_cold_learning_from_proc()) {
                        let _ = ready.send(Err(format!("cold learning cleanup: {error}")));
                        return Ok(());
                    }
                    // The one rebuild of a product cold start: the seal is adopted
                    // and every classify write is acknowledged, no attempt has run.
                    if let Err(error) = first_pass(product_cold, || inputs.runtime.rebuild_graph_observation()) {
                        let _ = ready.send(Err(format!("cold graph observation: {error}")));
                        return Ok(());
                    }
                }
                #[cfg(test)]
                if let Some(progress) = &progress {
                    first_pass(product_cold, || progress.before_scan());
                }
                let scan = match first_pass(product_cold, || coordinator.scan()) {
                    Ok(scan) => scan,
                    Err(reason) => {
                        let _ = ready.send(Err(format!("graph startup scan: {reason:?}")));
                        return Ok(());
                    }
                };
                let mut report = RecoveryStartupReport { scan, components: vec![] };
                let mut retry = BTreeSet::new();
                let total = report.scan.components.len();
                for (index, component) in report.scan.components.iter().enumerate() {
                    let group = tracing::info_span!(
                        target: storage::STARTUP_TIMING_LOG_TARGET,
                        "recovery_group",
                        group = index + 1,
                        total,
                        manifest_id = component.manifest_id.as_str(),
                        runs = component.runs.len(),
                    );
                    if let Some(progress) = &progress {
                        progress.set(StartupStep::RestoringWork {
                            current: u32::try_from(index + 1).unwrap_or(u32::MAX),
                            total: u32::try_from(total).unwrap_or(u32::MAX),
                        });
                    }
                    let outcome = async {
                        let started = std::time::Instant::now();
                        admin::reconcile(&inputs.runtime).await;
                        let job = admin::JobGuard::start(&output.jobs, &inputs.work_changed);
                        let outcome = first_pass(product_cold, || {
                            attempt(&coordinator, &inputs.runtime, &inputs.host, component)
                        });
                        admin::reconcile(&inputs.runtime).await;
                        drop(job);
                        tracing::info!(
                            target: storage::STARTUP_TIMING_LOG_TARGET,
                            site = "recovery_group",
                            outcome = outcome.code(),
                            elapsed_us = started.elapsed().as_micros() as u64,
                        );
                        outcome
                    }
                    .instrument(group)
                    .await;
                    match outcome {
                        AutomaticAttempt::Finished(outcome) => {
                            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                            let outcome = RecoveryDiagnostic {
                                reason: refused.get(&component.manifest_id).copied().or(outcome.reason),
                                ..outcome
                            };
                            report.components.push(outcome);
                        }
                        AutomaticAttempt::Capacity => { retry.insert(component.manifest_id.clone()); }
                        AutomaticAttempt::Contended => {}
                    }
                }
                // The retries below are not part of the start.
                drop(progress);
                output.publish_retry(&retry);
                *output.report.write().unwrap_or_else(std::sync::PoisonError::into_inner) = report.clone();
                #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                if product_cold {
                    clean_cold::announce_needs_attention(&inputs.runtime, &report);
                }
                inputs.work_changed.notify_one();
                tracing::info!(report = %serde_json::to_string(&report)?, "core graph startup recovery");
                let _ = ready.send(Ok(()));
                // Only process-local capacity contention is retried. There is
                // no external owner/lease to poll or adopt.
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                tick.tick().await;
                let mut manual_tick = tokio::time::interval(Duration::from_secs(1));
                manual_tick.tick().await;
                loop {
                    tokio::select! { biased;
                        _ = &mut stop => break,
                        request = requests.recv() => {
                            let Some(request) = request else { break; };
                            match request {
                                RecoveryRequest::Retry { manifest_id, reply } => {
                                    retry.insert(manifest_id);
                                    output.publish_retry(&retry);
                                    let _ = reply.send(Ok(vec![]));
                                }
                                RecoveryRequest::Resume { request, reply } => {
                                    // Admission already owns the graph reservation. It is
                                    // not an automatic retry even if the old display is Blocked.
                                    let was_retry = retry.remove(&request.manifest_id);
                                    output.publish_retry(&retry);
                                    let id = request.manifest_id.clone();
                                    let context = RecoveryAdminContext::for_job(&coordinator, &inputs.host);
                                    let result = admin::run_job(context, handler.clone(), request, &output.jobs, &inputs.work_changed).await;
                                    // A refused manual Resume hands the graph back to the
                                    // capacity retry; one that wrote manual_idle is then
                                    // dropped by the next tick as Contended.
                                    if was_retry && result.is_err() {
                                        retry.insert(id);
                                        output.publish_retry(&retry);
                                    }
                                    admin::reconcile(&inputs.runtime).await;
                                    admin::reconcile_manual(
                                        RecoveryAdminContext::for_job(&coordinator, &inputs.host),
                                        handler.clone(),
                                    ).await;
                                    let _ = reply.send(result);
                                }
                            }
                            output.publish_retry(&retry);
                            inputs.work_changed.notify_one();
                        }
                        _ = tick.tick(), if !retry.is_empty() => {
                            let Some(_producer) = inputs.runtime.producer_gate().try_enter() else { continue; };
                            let scan = match coordinator.scan() {
                                Ok(scan) => scan,
                                Err(reason) => {
                                    for current in report.components.iter_mut().filter(|c| retry.contains(&c.manifest_id)) {
                                        current.state = RecoveryState::Quarantined;
                                        current.reason = Some(reason);
                                        current.manual_continue = false;
                                    }
                                    *output.report.write().unwrap_or_else(std::sync::PoisonError::into_inner) = report;
                                    output.publish_retry(&BTreeSet::new());
                                    inputs.work_changed.notify_one();
                                    return Err(format!("graph retry scan: {reason:?}").into());
                                }
                            };
                            // Retention or an external writer may remove a component
                            // while it is waiting for capacity. Do not retain a phantom retry
                            // or imply that its old receipt is still executable.
                            for id in retry.iter().filter(|id| !scan.components.iter().any(|c| c.manifest_id == **id)).cloned().collect::<Vec<_>>() {
                                retry.remove(&id);
                                if let Some(current) = report.components.iter_mut().find(|c| c.manifest_id == id) {
                                    current.state = RecoveryState::Quarantined;
                                    current.reason = Some(StartupBlocked::NeedsAttention);
                                    current.manual_continue = false;
                                }
                            }
                            for component in scan.components.iter().filter(|c| retry.contains(&c.manifest_id)).cloned().collect::<Vec<_>>() {
                                admin::reconcile(&inputs.runtime).await;
                                let job = admin::JobGuard::start(&output.jobs, &inputs.work_changed);
                                let outcome = attempt(&coordinator, &inputs.runtime, &inputs.host, &component);
                                admin::reconcile(&inputs.runtime).await;
                                drop(job);
                                match outcome {
                                    AutomaticAttempt::Finished(outcome) => {
                                        if outcome.state != RecoveryState::Blocked { retry.remove(&component.manifest_id); }
                                        if let Some(current) = report.components.iter_mut().find(|c| c.manifest_id == component.manifest_id) { *current = outcome; }
                                        else { report.components.push(outcome); }
                                    }
                                    AutomaticAttempt::Contended => { retry.remove(&component.manifest_id); }
                                    AutomaticAttempt::Capacity => {}
                                }
                            }
                            output.publish_retry(&retry);
                            report.scan = scan;
                            *output.report.write().unwrap_or_else(std::sync::PoisonError::into_inner) = report.clone();
                            inputs.work_changed.notify_one();
                            tracing::info!(report = %serde_json::to_string(&report)?, "core graph recovery retry");
                        }
                        _ = manual_tick.tick() => {
                            admin::reconcile_manual(
                                RecoveryAdminContext::for_job(&coordinator, &inputs.host),
                                handler.clone(),
                            ).await;
                        }
                    }
                }
                output.publish_retry(&BTreeSet::new());
                inputs.work_changed.notify_one();
                Ok(())
            });
        started
            .await?
            .map_err(|reason| -> workbench_host::bootstrap::BootstrapError { reason.into() })?;
        if let Some(progress) = services_progress {
            progress.set(StartupStep::StartingServices);
        }
        Ok(Arc::new(diagnostics) as Arc<dyn CoreStartupDiagnostics>)
    })
}

/// The synchronous steps of the first pass. A product cold start runs them off
/// the async workers, so the connections of the startup are served meanwhile.
fn first_pass<T>(product_cold: bool, work: impl FnOnce() -> T) -> T {
    if product_cold {
        crate::startup_gate::off_executor(work)
    } else {
        work()
    }
}

pub(crate) enum AutomaticAttempt {
    Finished(RecoveryDiagnostic),
    Contended,
    Capacity,
}

impl AutomaticAttempt {
    /// The fixed outcome code of a group's timing line.
    fn code(&self) -> &'static str {
        match self {
            Self::Finished(diagnostic) => match diagnostic.state {
                RecoveryState::Activated => "activated",
                RecoveryState::Blocked => "blocked",
                RecoveryState::Released => "released",
                RecoveryState::Quarantined => "quarantined",
                RecoveryState::Skipped => "skipped",
            },
            Self::Contended => "contended",
            Self::Capacity => "capacity",
        }
    }
}

/// Keep the original graph slot until command binding publication has settled.
/// Unwinding drops the slot only after the publication closure has unwound.
pub(crate) fn publish_activation(
    (runs, reservation): (Vec<runtime::RunId>, runtime::ActivatedReservation),
    publish: impl FnOnce(),
) -> Vec<runtime::RunId> {
    publish();
    reservation.release();
    runs
}

pub(crate) fn attempt(
    coordinator: &StartupCoordinator<'_>,
    runtime: &runtime::AgentRuntime,
    host: &Arc<std::sync::Mutex<workbench_host::CommandHost>>,
    component: &ComponentStatus,
) -> AutomaticAttempt {
    attempt_observed(coordinator, runtime, host, component, |_| {})
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutomaticAttemptEvent {
    BeforeActivation,
    BeforeDecline(StartupBlocked),
}

// The observer is a no-op in production. Tests park the real path at these
// boundaries to arrange an activation failure and exercise manual admission.
pub(crate) fn attempt_observed(
    coordinator: &StartupCoordinator<'_>,
    runtime: &runtime::AgentRuntime,
    host: &Arc<std::sync::Mutex<workbench_host::CommandHost>>,
    component: &ComponentStatus,
    mut observe: impl FnMut(AutomaticAttemptEvent),
) -> AutomaticAttempt {
    // Keep ownership outside the fallible preparation closure: dropping that
    // closure must not admit a manual attempt before decline/cleanup finishes.
    let mut reservation = if matches!(
        component.disposition,
        Disposition::Prepared | Disposition::AwaitingAuthority
    ) {
        match runtime.reserve_automatic_activation(&component.manifest_id) {
            Ok(reservation) => Some(reservation),
            Err(runtime::RuntimeError::ActivationReservationUnavailable { reason }) => {
                return match reason {
                    runtime::ActivationReservationProblem::Contended => AutomaticAttempt::Contended,
                    runtime::ActivationReservationProblem::Capacity => AutomaticAttempt::Capacity,
                };
            }
            Err(error) => {
                tracing::warn!(%error, manifest_id = %component.manifest_id, "automatic recovery reservation unavailable");
                return AutomaticAttempt::Capacity;
            }
        }
    } else {
        None
    };
    // A definite activation failure returns this same original reservation.
    // Unknown returns None: its original supervisor keeps ownership instead.
    let mut failed_activation_reservation = None;
    let mut observation_confirmed = true;
    let (retained, _archive_lease) = match reservation
        .as_ref()
        .filter(|_| {
            runtime
                .require_recovery_manifest(&component.manifest_id)
                .is_ok()
        })
        .map(|reservation| {
            disposition_archived_waiting(runtime, host, &component.manifest_id, reservation)
        })
        .transpose()
    {
        Ok(Some((retained, lease))) => (Ok(retained), lease),
        Ok(None) => (Ok(false), None),
        Err(error) => (Err(error), None),
    };
    let (state, reason) = match component.disposition {
        Disposition::Released => (RecoveryState::Released, Some(StartupBlocked::Released)),
        Disposition::AlreadyActivated => (
            RecoveryState::Quarantined,
            Some(StartupBlocked::AlreadyActivated),
        ),
        Disposition::Superseded => (RecoveryState::Skipped, None),
        Disposition::NeedsAttention => (
            RecoveryState::Quarantined,
            Some(StartupBlocked::NeedsAttention),
        ),
        Disposition::Prepared | Disposition::AwaitingAuthority if matches!(retained, Ok(true)) => {
            (RecoveryState::Skipped, None)
        }
        Disposition::Prepared | Disposition::AwaitingAuthority if retained.is_err() => {
            let error = retained.unwrap_err();
            tracing::warn!(%error, manifest_id = %component.manifest_id, "archive waiting retention was not confirmed");
            // In particular, don't decline/release a failed or unknown CAS:
            // the original manifest and snapshots may still be authoritative.
            observation_confirmed = false;
            (
                RecoveryState::Quarantined,
                Some(StartupBlocked::NeedsAttention),
            )
        }
        Disposition::Prepared | Disposition::AwaitingAuthority => {
            match coordinator
                .prepare(&component.manifest_id)
                .and_then(|prepared| {
                    let held_reservation = reservation
                        .as_ref()
                        .expect("executable disposition reserved at attempt start");
                    runtime
                        .check_automatic_activation(held_reservation)
                        .map_err(|_| StartupBlocked::NeedsAttention)?;
                    let bindings = prepared.command_bindings();
                    let guard = host
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .service()
                        .begin_root_recovery(bindings)
                        .map_err(|_| StartupBlocked::CurrentBindingRequired)?;
                    // No host lock spans activation/DB/runtime work. The guard
                    // also removes the admission fence on error or unwind.
                    observe(AutomaticAttemptEvent::BeforeActivation);
                    let activated = prepared
                        .activate(
                            runtime,
                            reservation
                                .take()
                                .expect("reservation held until activation"),
                        )
                        .map_err(|failure| {
                            failed_activation_reservation = failure.reservation;
                            StartupBlocked::NeedsAttention
                        })?;
                    Ok(publish_activation(activated, || {
                        host.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .service_mut()
                            .complete_root_recovery(guard);
                    }))
                }) {
                Ok(_) => (RecoveryState::Activated, None),
                // Missing metadata must hold even Prepared claims: no adoption,
                // activation, provider admission, or conditional release.
                Err(StartupBlocked::CatalogUnavailable) => (
                    RecoveryState::Quarantined,
                    Some(StartupBlocked::NeedsAttention),
                ),
                Err(reason) => {
                    observe(AutomaticAttemptEvent::BeforeDecline(reason));
                    match coordinator.decline(&component.manifest_id) {
                        Ok(()) => (RecoveryState::Released, Some(reason)),
                        Err(_) => {
                            let reason = if coordinator
                                .cleanup_activated(&component.manifest_id)
                                .is_ok()
                            {
                                StartupBlocked::AlreadyActivated
                            } else {
                                // The lower API intentionally erases writer error
                                // details. An old DB snapshot cannot prove a failed
                                // decline was NotApplied: keep management closed.
                                observation_confirmed = false;
                                reason
                            };
                            (RecoveryState::Quarantined, Some(reason))
                        }
                    }
                }
            }
        }
    };
    // Failure disposition includes conditional release and paused-state cleanup.
    // Only now may a competing manual attempt acquire this original graph slot.
    if let Some(token) = &failed_activation_reservation {
        if observation_confirmed {
            token.confirm_graph_observation();
        } else {
            token.mark_graph_observation_unavailable();
        }
    }
    if let Some(token) = &reservation {
        if observation_confirmed {
            token.confirm_graph_observation();
        } else {
            token.mark_graph_observation_unavailable();
        }
    }
    drop(failed_activation_reservation);
    drop(reservation);
    AutomaticAttempt::Finished(RecoveryDiagnostic {
        manifest_id: component.manifest_id.clone(),
        runs: component.runs.clone(),
        state,
        reason,
        manual_continue: state == RecoveryState::Released
            || reason == Some(StartupBlocked::AlreadyActivated),
    })
}

fn disposition_archived_waiting(
    runtime: &runtime::AgentRuntime,
    host: &std::sync::Mutex<workbench_host::CommandHost>,
    manifest: &str,
    reservation: &runtime::AutomaticActivationReservation,
) -> Result<(bool, Option<SidebarArchiveLease>), String> {
    let Some(captured) = runtime
        .planned_archive_candidate(manifest)
        .map_err(|e| e.to_string())?
    else {
        return Ok((false, None));
    };
    let (lease, current, archived) = observe_archived_waiting(runtime, host, &captured)?;
    // Keep the file lock through ordinary activation if the successor's
    // current authority is unarchived, as well as through passive publication.
    let retained = if archived {
        runtime
            .retain_planned_archived_waiting(manifest, reservation, current)
            .map_err(|e| e.to_string())?
    } else {
        false
    };
    Ok((retained, Some(lease)))
}

type ArchiveObservation = (
    SidebarArchiveLease,
    storage::recovery::restart::ArchivedWaitingThread,
    bool,
);
fn observe_archived_waiting(
    runtime: &runtime::AgentRuntime,
    host: &std::sync::Mutex<workbench_host::CommandHost>,
    captured: &storage::recovery::restart::ArchivedWaitingThread,
) -> Result<ArchiveObservation, String> {
    let archive = host
        .lock()
        .map_err(|_| "host archive authority unavailable")?
        .sidebar_archive_reader()
        .ok_or("host archive authority unavailable")?;
    let lease = archive.lock_waiting()?;
    let db = runtime
        .open_storage_reader()
        .ok_or("archive storage unavailable")?
        .map_err(|e| e.to_string())?;
    let archives = archive.observe(&db)?;
    let (current, archived) = db
        .waiting_thread_identity(&captured.thread_id, &captured.root_run_id)
        .map_err(|e| e.to_string())?
        .ok_or("archive Waiting thread disappeared")?;
    if !captured.same_authority_scope(&current)
        || current.archive_revision < captured.archive_revision
        || archives
            .get(&current.thread_id)
            .is_none_or(|observed| !observed.matches_waiting_thread(&current, archived))
    {
        return Err("archive Waiting authority changed".into());
    }
    Ok((lease, current, archived))
}

#[cfg(test)]
mod tests;
