//! One process-local lifecycle owner. There is deliberately no wire/production request handler.
//! Lock order: coordinator -> host gate / runtime. Direct runtime Stop enters the
//! installed boundary before taking any runtime lock; runtime never calls back while locked.
pub mod public;
use runtime::{
    AgentRuntime, RunId, RuntimeError, StopScope,
    producer::{ProducerGate, ProducerPause},
    quiesce::{RestartAttempt, RestartBlocker},
};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use workbench_host::bootstrap::{
    BootstrappedHost,
    restart::{HostRestartGate, HostRestartPhase, RestartStopHandler, SealedRestart},
};

mod diagnostic;
pub use diagnostic::{
    AttemptDiagnostic, PreparationCause, PreparationCauseReason, PreparationDiagnostic,
    PreparationFailure, PreparationStage,
};
use diagnostic::{FailureCause, classify_failure};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod clean_stop;
mod finalization;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub use finalization::FinalizationEnvironment;
pub use finalization::FinalizationTarget;
mod force;
use force::ForcePhase;
pub use force::{PreparationPolicy, SNAPSHOT_FORMAT_VERSION};
mod preparing;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod resolution;
mod stop;
const PREPARATION_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartPhase {
    Running,
    Requested,
    PreparingDrains,
    WaitingSafePoint,
    Sealing,
    Sealed,
    Capturing,
    Finalizing,
    Cancelling,
    FailedClosed,
    ShuttingDown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartCancelReason {
    ApprovalPending { pending: usize },
}
impl RestartPhase {
    pub const fn retains_process(self) -> bool {
        !matches!(self, Self::Running)
    }
}

enum PrepareError {
    Runtime(RuntimeError),
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Ledger(PreparationFailure, Option<FailureCause>),
}
impl From<RuntimeError> for PrepareError {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartId {
    owner: uuid::Uuid,
    generation: u64,
}
impl RestartId {
    // Public management IDs use the 5a-I AdminId alphabet (no colon). This is
    // projection only; generation/attempt ownership remain in the #710 owner.
    pub(crate) fn public_id(self) -> workbench_protocol::namespaces::lifecycle::AdminId {
        workbench_protocol::namespaces::lifecycle::AdminId::new(format!(
            "{}.{}",
            self.owner, self.generation
        ))
        .expect("bounded internal restart ID")
    }
    pub fn generation(self) -> u64 {
        self.generation
    }
}
#[derive(Clone, Debug)]
pub struct RestartSnapshot {
    pub id: Option<RestartId>,
    pub phase: RestartPhase,
    pub revision: u64,
    pub blockers: Vec<RestartBlocker>,
    /// Blockers before truncation. While this coordinator owns a cancellation,
    /// `blockers` is the bounded list fixed when it began, not a live value.
    pub blocker_total: usize,
    pub active_producers: usize,
    pub cancel_reason: Option<RestartCancelReason>,
    /// The current attempt's wait, or how the last one ended.
    pub diagnostic: Option<AttemptDiagnostic>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub refusal:
        Option<workbench_protocol::namespaces::lifecycle::restart::RestartPreAttemptRefusal>,
    /// Pre-admission resolver reservation; there is no restart ID at this stage.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub resolving: Option<workbench_protocol::namespaces::lifecycle::restart::RestartResolution>,
}
struct State {
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    clean_stop: Option<clean_stop::CleanStop>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    shutdown_watchdog: Option<crate::lifecycle::shutdown_watchdog::Observer>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    resolution: Option<Arc<resolution::Reservation>>,
    idle_exit_claimed: bool,
    id: Option<RestartId>,
    phase: RestartPhase,
    revision: u64,
    generation: u64,
    attempt: Option<RestartAttempt>,
    pauses: Vec<ProducerPause>,
    sealed: Option<SealedRestart>,
    recipes: Option<std::collections::BTreeMap<RunId, runtime::quiesce::RecoveryRecipe>>,
    finalization:
        Option<Arc<tokio::sync::Mutex<workbench_host::bootstrap::planned_exit::PlannedExit>>>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    recipe_source: Option<Arc<public::RecipeSourceProof>>,
    capture_started: bool,
    force: ForcePhase,
    finalization_id: Option<RestartId>,
    finalization_done: bool,
    completed_stage: Option<workbench_host::bootstrap::planned_exit::ExitStage>,
    worker: Option<tokio::task::AbortHandle>,
    learning_pause: Option<runtime::learning_suspend::LearningPause>,
    suspension: Option<Arc<runtime::learning_suspend::LearningSuspension>>,
    evaluation_pause: Option<ProducerPause>,
    preparation_deadline: Option<tokio::time::Instant>,
    cancel_reason: Option<RestartCancelReason>,
    preparation_stage: PreparationStage,
    operation: Option<workbench_protocol::namespaces::lifecycle::AdminId>,
    joined_operations: Vec<workbench_protocol::namespaces::lifecycle::AdminId>,
    diagnostics: std::collections::VecDeque<diagnostic::DiagnosticEntry>,
    /// Set while this coordinator itself runs `cancel_restart_quiesce` without
    /// holding this mutex (#886). Its presence alone marks ownership.
    owned_cancel: Option<OwnedCancel>,
}
/// The blockers observed when the owned cancellation began, bounded like the
/// status projection, and their count before truncation.
struct OwnedCancel {
    id: RestartId,
    blockers: Vec<RestartBlocker>,
    total: usize,
}
impl OwnedCancel {
    fn new(id: RestartId, mut blockers: Vec<RestartBlocker>) -> Self {
        let total = blockers.len();
        blockers.truncate(workbench_protocol::namespaces::lifecycle::MAX_RESTART_BLOCKERS);
        Self {
            id,
            blockers,
            total,
        }
    }
}
impl State {
    /// The cancellation this coordinator is running for the current attempt.
    fn owned_cancel(&self) -> Option<&OwnedCancel> {
        self.owned_cancel
            .as_ref()
            .filter(|owned| Some(owned.id) == self.id)
    }
    fn retains_process(&self) -> bool {
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        if self.resolution.is_some() {
            return true;
        }
        self.phase.retains_process()
    }
}
#[cfg(test)]
type PreflightHook = Arc<dyn Fn(RestartId) + Send + Sync>;
struct Inner {
    owner: uuid::Uuid,
    runtime: AgentRuntime,
    gate: HostRestartGate,
    producers: Vec<ProducerGate>,
    preparing: workbench_host::bootstrap::restart::PreparingServices,
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    #[cfg(test)]
    preflight_hook: Mutex<Option<PreflightHook>>,
    #[cfg(test)]
    after_host_drain: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    hooks: tests::CancelWindowHooks,
}
/// A revocable observation, NOT the consumable capture capability. Keeping any
/// number of waiters alive cannot delay the coordinator's capture boundary.
pub struct SealedObservation {
    owner: std::sync::Weak<Inner>,
    id: RestartId,
}
impl SealedObservation {
    pub fn validate(&self, runtime: &AgentRuntime) -> Result<(), RuntimeError> {
        let inner = self.owner.upgrade().ok_or(RuntimeError::RestartBusy)?;
        let state = inner.state.lock().unwrap();
        if state.id != Some(self.id) {
            return Err(RuntimeError::RestartBusy);
        }
        state
            .sealed
            .as_ref()
            .ok_or(RuntimeError::RestartBusy)?
            .validate(runtime)
    }
}
#[derive(Clone)]
pub struct RestartCoordinator(Arc<Inner>);
impl RestartCoordinator {
    pub fn new(host: &BootstrappedHost) -> Self {
        // Collect composition before taking the host lock: it also reads host services.
        let producers = host.restart_producers();
        let mut command_host = host.host.lock().unwrap();
        if let Some(handler) = command_host.service().restart_stop_handler() {
            let any: Arc<dyn std::any::Any + Send + Sync> = handler;
            let existing = any
                .downcast::<Self>()
                .unwrap_or_else(|_| panic!("host already has another lifecycle owner"));
            return (*existing).clone();
        }
        let coordinator = Self::from_parts(
            host.runtime.clone(),
            command_host.service().restart_gate(),
            producers,
            host.restart_preparing_services(),
        );
        command_host
            .service_mut()
            .set_restart_stop_handler(Arc::new(coordinator.clone()));
        coordinator
    }
    fn from_parts(
        runtime: AgentRuntime,
        gate: HostRestartGate,
        producers: Vec<ProducerGate>,
        preparing: workbench_host::bootstrap::restart::PreparingServices,
    ) -> Self {
        let coordinator = Self(Arc::new(Inner {
            owner: uuid::Uuid::new_v4(),
            runtime,
            gate,
            producers,
            preparing,
            state: Mutex::new(State {
                #[cfg(any(
                    target_os = "linux",
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                shutdown_watchdog: None,
                #[cfg(any(
                    target_os = "linux",
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                clean_stop: None,
                #[cfg(any(
                    target_os = "linux",
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                resolution: None,
                idle_exit_claimed: false,
                id: None,
                phase: RestartPhase::Running,
                revision: 0,
                generation: 0,
                attempt: None,
                pauses: vec![],
                sealed: None,
                recipes: None,
                finalization: None,
                #[cfg(any(
                    target_os = "linux",
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                recipe_source: None,
                capture_started: false,
                force: ForcePhase::default(),
                finalization_id: None,
                finalization_done: false,
                completed_stage: None,
                worker: None,
                learning_pause: None,
                suspension: None,
                evaluation_pause: None,
                preparation_deadline: None,
                cancel_reason: None,
                preparation_stage: PreparationStage::EvaluationDrain,
                operation: None,
                joined_operations: Vec::new(),
                diagnostics: Default::default(),
                owned_cancel: None,
            }),
            changed: watch::channel(0).0,
            #[cfg(test)]
            preflight_hook: Mutex::new(None),
            #[cfg(test)]
            after_host_drain: Mutex::new(None),
            #[cfg(test)]
            hooks: Default::default(),
        }));
        coordinator
            .0
            .runtime
            .install_stop_boundary(Arc::new(stop::CoreStopBoundary(Arc::downgrade(
                &coordinator.0,
            ))))
            .expect("runtime already has another lifecycle owner");
        coordinator
    }
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub(crate) fn set_shutdown_watchdog(
        &self,
        observer: crate::lifecycle::shutdown_watchdog::Observer,
    ) -> std::io::Result<()> {
        let mut state = self.0.state.lock().unwrap();
        if state.shutdown_watchdog.is_some() || state.capture_started {
            return Err(std::io::Error::other(
                "watchdog must be installed once, before capture",
            ));
        }
        observer.installed_publisher();
        state.shutdown_watchdog = Some(observer);
        Ok(())
    }
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }
    fn publish(&self, state: &mut State, phase: RestartPhase) {
        if phase == RestartPhase::FailedClosed {
            state.cancel_reason = None;
        }
        if state.phase != phase
            && matches!(phase, RestartPhase::FailedClosed | RestartPhase::Running)
            && let Some(diagnostic) = state
                .diagnostics
                .back()
                .and_then(diagnostic::DiagnosticEntry::as_attempt)
            && diagnostic.attempt.generation == state.generation
        {
            diagnostic.log_terminal();
        }
        state.phase = phase;
        state.revision = state.revision.wrapping_add(1);
        #[cfg(test)]
        self.0.hooks.published(phase);
        self.0.changed.send_replace(state.revision);
    }
    pub fn snapshot(&self) -> RestartSnapshot {
        self.snapshot_for(None)
    }
    fn snapshot_for(
        &self,
        operation: Option<&workbench_protocol::namespaces::lifecycle::AdminId>,
    ) -> RestartSnapshot {
        let state = self.0.state.lock().unwrap();
        // An owned cancellation may hold runtime's quiesce mutex across a writer
        // ACK: show the blockers fixed when it began instead of waiting for it.
        let (blockers, blocker_total) = match state.owned_cancel() {
            Some(owned) => (owned.blockers.clone(), owned.total),
            None => {
                let blockers = self.0.runtime.restart_blockers();
                let total = blockers.len();
                (blockers, total)
            }
        };
        let diagnostic = state.attempt_diagnostic(&blockers, blocker_total, operation);
        RestartSnapshot {
            id: state.id,
            phase: state.phase,
            revision: state.revision,
            blockers,
            blocker_total,
            active_producers: self.0.producers.iter().map(ProducerGate::active).sum(),
            cancel_reason: state.cancel_reason,
            diagnostic,
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            refusal: state.pre_attempt_refusal(operation),
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            resolving: state
                .resolution
                .as_ref()
                .map(|r| &r.identity)
                .filter(|r| {
                    operation.is_none_or(|op| {
                        r.operation_id == *op || state.joined_operations.contains(op)
                    })
                })
                .map(
                    |r| workbench_protocol::namespaces::lifecycle::restart::RestartResolution {
                        operation_id: operation.unwrap_or(&r.operation_id).clone(),
                        target_id: r.target_id.clone(),
                    },
                ),
        }
    }
    pub fn busy(&self) -> bool {
        self.0.state.lock().unwrap().retains_process()
    }
    /// Linearize idle exit against work that can start without the client.
    pub(crate) fn try_claim_idle_exit(&self) -> bool {
        let mut state = self.0.state.lock().unwrap();
        if state.retains_process() {
            return false;
        }
        state.idle_exit_claimed = true;
        true
    }
    /// Joining or dropping a waiter never owns cancellation. The detached worker does.
    pub fn request(&self) -> Result<RestartId, RuntimeError> {
        self.request_inner(None, PREPARATION_LIMIT)
    }
    /// Internal planned path only: no wire handler/capability advertises restart.
    pub fn request_planned(
        &self,
        recipes: std::collections::BTreeMap<RunId, runtime::quiesce::RecoveryRecipe>,
    ) -> Result<RestartId, RuntimeError> {
        self.0.runtime.preflight_restart_capture(&recipes)?;
        self.request_inner(Some(recipes), PREPARATION_LIMIT)
    }
    fn request_inner(
        &self,
        recipes: Option<std::collections::BTreeMap<RunId, runtime::quiesce::RecoveryRecipe>>,
        preparation_limit: std::time::Duration,
    ) -> Result<RestartId, RuntimeError> {
        self.request_with_source(recipes, preparation_limit, None, None, None)
    }
    pub(crate) fn request_with_source(
        &self,
        recipes: Option<std::collections::BTreeMap<RunId, runtime::quiesce::RecoveryRecipe>>,
        policy: impl Into<PreparationPolicy>,
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        recipe_source: Option<Arc<public::RecipeSourceProof>>,
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
        recipe_source: Option<()>,
        operation: Option<workbench_protocol::namespaces::lifecycle::AdminId>,
        ledger: Option<&storage::ThreadLedgerObservation>,
    ) -> Result<RestartId, RuntimeError> {
        self.request_at_boundary(
            recipes,
            policy,
            recipe_source,
            operation,
            ledger,
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            None,
        )
    }
    fn request_at_boundary(
        &self,
        recipes: Option<std::collections::BTreeMap<RunId, runtime::quiesce::RecoveryRecipe>>,
        policy: impl Into<PreparationPolicy>,
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        recipe_source: Option<Arc<public::RecipeSourceProof>>,
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))] _: Option<()>,
        operation: Option<workbench_protocol::namespaces::lifecycle::AdminId>,
        ledger: Option<&storage::ThreadLedgerObservation>,
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        reservation: Option<&resolution::ResolutionLease>,
    ) -> Result<RestartId, RuntimeError> {
        let mut state = self.0.state.lock().unwrap();
        if state.idle_exit_claimed {
            return Err(RuntimeError::RestartBusy);
        }
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        match (&state.resolution, reservation) {
            (None, None) => {}
            (Some(active), Some(lease)) if lease.authorizes(active) => {}
            _ => return Err(RuntimeError::RestartBusy),
        }
        if matches!(
            state.phase,
            RestartPhase::Requested
                | RestartPhase::PreparingDrains
                | RestartPhase::WaitingSafePoint
                | RestartPhase::Sealing
                | RestartPhase::Sealed
        ) {
            // A caller cannot upgrade an existing reversible attempt to planned.
            if recipes.is_some() {
                return Err(RuntimeError::RestartBusy);
            }
            return Ok(state.id.unwrap());
        }
        if state.phase != RestartPhase::Running {
            return Err(RuntimeError::RestartBusy);
        }
        // Invocation preflight: before the storage check, the gate and any capture.
        // The claim and invocation admission share the gate's lock, so no CLI
        // invocation can start behind a preflight that found none.
        self.0.gate.claim_restart_admission().map_err(|block| {
            RuntimeError::RestartRefusedByInvocations {
                running: block.running,
            }
        })?;
        let pending = self.0.runtime.pending_approvals().len();
        if pending > 0 {
            self.0.gate.release_restart_admission();
            return Err(RuntimeError::RestartRefusedByApprovals { pending });
        }
        // Runtime does its atomic storage-health preflight BEFORE any host gate changes.
        if let Err(error) = self.0.runtime.check_restart_preparation() {
            self.0.gate.release_restart_admission();
            return Err(error);
        }
        if ledger.is_some_and(|ledger| !ledger.is_current()) {
            self.0.gate.release_restart_admission();
            return Err(RuntimeError::RestartLedgerChanged);
        }
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        {
            state.resolution = None;
        }
        state.cancel_reason = None;
        state.owned_cancel = None;
        state.generation = state
            .generation
            .checked_add(1)
            .expect("restart generation exhausted");
        let id = RestartId {
            owner: self.0.owner,
            generation: state.generation,
        };
        state.id = Some(id);
        state.operation = operation;
        state.preparation_stage = PreparationStage::EvaluationDrain;
        state.recipes = recipes;
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        {
            state.recipe_source = recipe_source;
        }
        state.learning_pause = Some(self.0.runtime.pause_learning());
        state.evaluation_pause = Some(self.0.preparing.evaluations.producers.pause());
        let policy = policy.into();
        state.force = ForcePhase::new(policy);
        state.preparation_deadline = Some(tokio::time::Instant::now() + policy.natural_wait);
        self.publish(&mut state, RestartPhase::PreparingDrains);
        let worker = self.clone();
        state.worker = Some(
            tokio::spawn(async move {
                worker.drive_preparing(id).await;
            })
            .abort_handle(),
        );
        Ok(id)
    }
    async fn prepare(
        &self,
        id: RestartId,
        attempt: &RestartAttempt,
    ) -> Result<SealedRestart, PrepareError> {
        self.preparation_stage(id, PreparationStage::ProducerDrain);
        for producer in &self.0.producers {
            producer.drained().await;
        }
        self.preparation_stage(id, PreparationStage::SafePoints);
        let _ = self
            .0
            .runtime
            .fence_dispatch_restart_attempt(attempt)
            .await?;
        #[cfg(test)]
        self.0.hooks.before_sealing();
        {
            let mut state = self.0.state.lock().unwrap();
            // An owned cancellation may hold runtime's quiesce mutex: never
            // wait for it here, and never seal what is being cancelled.
            if state.id != Some(id) || state.owned_cancel().is_some() {
                return Err(RuntimeError::RestartBusy.into());
            }
            self.0.runtime.begin_restart_sealing(attempt)?;
            self.0
                .gate
                .transition(id.generation, HostRestartPhase::Sealing);
            self.publish(&mut state, RestartPhase::Sealing);
        }
        self.preparation_stage(id, PreparationStage::HostDrain);
        self.0.gate.drained().await;
        #[cfg(test)]
        if let Some(hook) = self.0.after_host_drain.lock().unwrap().take() {
            hook();
        }
        // Accepted inputs may invalidate an ACK: re-evaluate after ingress drained.
        self.preparation_stage(id, PreparationStage::SafePoints);
        let fence = self
            .0
            .runtime
            .fence_dispatch_restart_attempt(attempt)
            .await?;
        {
            let state = self.0.state.lock().unwrap();
            if state.id != Some(id) {
                return Err(RuntimeError::RestartBusy.into());
            }
        }
        self.preparation_stage(id, PreparationStage::DispatchTailDrain);
        self.0.runtime.drain_dispatch_tails(&fence).await?;
        self.preparation_stage(id, PreparationStage::LearningDrain);
        self.0
            .runtime
            .drain_learning_for_restart()
            .await
            .map_err(|reason| RuntimeError::Model { reason })?;
        let pending = self.0.runtime.pending_approvals().len();
        if pending > 0 {
            return Err(RuntimeError::RestartRefusedByApprovals { pending }.into());
        }
        self.preparation_stage(id, PreparationStage::StorageSeal);
        let sealed = self
            .0
            .gate
            .sealed(&self.0.runtime, id.generation, fence)
            .await?;
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        {
            let source = self.0.state.lock().unwrap().recipe_source.clone();
            if let Some(expected) = source {
                self.preparation_stage(id, PreparationStage::SealedLedgerValidation);
                match public::read_ledger_refusal(
                    &self.0.runtime,
                    &*expected.source,
                    Some(&expected.ledgers),
                )
                .await
                {
                    Ok(None) if expected.bindings.is_current() => {}
                    Ok(refusal) => {
                        let cause = refusal
                            .and_then(|refusal| refusal.cause)
                            .map(FailureCause::Recipe);
                        return Err(PrepareError::Ledger(
                            PreparationFailure::BindingChanged,
                            cause,
                        ));
                    }
                    Err(_) => {
                        return Err(PrepareError::Ledger(PreparationFailure::Storage, None));
                    }
                }
            }
        }
        Ok(sealed)
    }
    // Called only in coordinator -> runtime order. Watch notifications are hints;
    // the opaque attempt is rechecked under runtime's lock on every observation.
    fn synchronize_attempt(
        &self,
        state: &mut State,
        attempt: &RestartAttempt,
    ) -> runtime::quiesce::RestartAttemptState {
        use runtime::quiesce::RestartAttemptState as Status;
        let status = self.0.runtime.restart_attempt_state(attempt);
        match status {
            Status::Active => {}
            Status::Cancelling => {
                state.sealed = None;
                if state.phase != RestartPhase::Cancelling {
                    self.0
                        .gate
                        .transition(state.generation, HostRestartPhase::Cancelling);
                    self.publish(state, RestartPhase::Cancelling);
                }
            }
            Status::Cancelled => {
                state.worker = None;
                state.sealed = None;
                self.reopened(state);
            }
            Status::Failed | Status::Superseded => {
                let reason = self
                    .0
                    .runtime
                    .restart_failure()
                    .as_ref()
                    .map_or(PreparationFailure::DrainFailed, classify_failure);
                self.record_preparation_failure(state, reason, None);
                state.worker = None;
                state.sealed = None;
                self.0
                    .gate
                    .transition(state.generation, HostRestartPhase::FailedClosed);
                self.publish(state, RestartPhase::FailedClosed);
            }
            Status::ShuttingDown => {
                self.0.runtime.learning_gate().close();
                self.0.preparing.evaluations.producers.close();
                state.worker = None;
                state.sealed = None;
                state.id = None;
                for producer in &self.0.producers {
                    producer.close();
                }
                self.0
                    .gate
                    .transition(state.generation, HostRestartPhase::ShuttingDown);
                self.publish(state, RestartPhase::ShuttingDown);
            }
        }
        status
    }
    async fn drive(&self, id: RestartId, attempt: RestartAttempt) {
        let deadline = {
            let mut state = self.0.state.lock().unwrap();
            if state.id != Some(id) {
                return;
            }
            if state.owned_cancel().is_none() {
                self.publish(&mut state, RestartPhase::WaitingSafePoint);
            }
            state.preparation_deadline.unwrap()
        };
        let mut runtime_changes = self.0.runtime.subscribe_restart_state();
        let mut producer_changes: Vec<_> = self
            .0
            .producers
            .iter()
            .map(ProducerGate::subscribe)
            .collect();
        let prepare = self.prepare(id, &attempt);
        tokio::pin!(prepare);
        let mut prepared = false;
        let mut expired = false;
        let mut refused = false;
        loop {
            let owned = {
                let mut state = self.0.state.lock().unwrap();
                if state.id != Some(id) {
                    return;
                }
                if state.owned_cancel().is_some() {
                    // The owner reports the cancellation's result. Subscribe
                    // under this guard, then wait for it outside.
                    Some(self.subscribe())
                } else {
                    use runtime::quiesce::RestartAttemptState as Status;
                    if !matches!(
                        self.synchronize_attempt(&mut state, &attempt),
                        Status::Active | Status::Cancelling
                    ) {
                        return;
                    }
                    None
                }
            };
            if let Some(mut changed) = owned {
                #[cfg(test)]
                self.0.hooks.worker_waits_for_owner();
                let _ = changed.changed().await;
                continue;
            }
            #[cfg(test)]
            self.0.hooks.worker_selects();
            tokio::select! {
                _ = tokio::time::sleep_until(deadline), if !expired => {
                    expired = true;
                    self.natural_deadline_reached(id, &attempt);
                }
                pending = approval_raised(&self.0.runtime), if !refused => {
                    refused = true;
                    self.cancel_for_approvals(id, pending);
                }
                result = &mut prepare, if !prepared => {
                    prepared = true;
                    let cancellation = {
                        let mut state = self.0.state.lock().unwrap();
                        if state.id != Some(id) { return; }
                        // An owned cancellation makes this result obsolete.
                        if state.owned_cancel().is_some()
                            || self.synchronize_attempt(&mut state, &attempt) != runtime::quiesce::RestartAttemptState::Active {
                            None
                        } else {
                            match result {
                                Ok(sealed) => {
                                    state.sealed = Some(sealed);
                                    self.publish(&mut state, RestartPhase::Sealed);
                                    None
                                }
                                #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                                Err(PrepareError::Ledger(reason, cause)) => Some((None, reason, cause)),
                                Err(PrepareError::Runtime(RuntimeError::RestartRefusedByApprovals { pending })) => {
                                    Some((
                                        Some(RestartCancelReason::ApprovalPending { pending }),
                                        PreparationFailure::ApprovalPending,
                                        None,
                                    ))
                                }
                                Err(PrepareError::Runtime(error)) => {
                                    // A concurrent direct Stop may have invalidated prepare.
                                    // Atomically fail only an active attempt, then observe again.
                                    let reason = classify_failure(&error);
                                    // If Stop already won, synchronize without attributing
                                    // the obsolete prepare result to a drain failure.
                                    if self.0.runtime.fail_restart_attempt_with(&attempt, error).is_ok() {
                                        let reason = self.0.runtime.restart_failure().as_ref()
                                            .map_or(reason, classify_failure);
                                        self.record_preparation_failure(&mut state, reason, None);
                                    }
                                    self.synchronize_attempt(&mut state, &attempt);
                                    None
                                }
                            }
                        }
                    };
                    if let Some((reason, diagnostic, cause)) = cancellation {
                        // No capture proof was published. Serialize with Stop via
                        // the same cancellation path as a raised approval.
                        refused |= reason.is_some();
                        let _ = self.cancel_with_diagnostic(id, None, reason, diagnostic, cause);
                    }
                }
                _ = producer_change(&mut producer_changes) => {
                    let mut state = self.0.state.lock().unwrap();
                    if state.id != Some(id) { return; }
                    let phase = state.phase; self.publish(&mut state, phase);
                }
                changed = runtime_changes.changed() => {
                    if changed.is_err() { return; }
                    let mut state = self.0.state.lock().unwrap();
                    if state.id != Some(id) { return; }
                    let phase = state.phase; self.publish(&mut state, phase);
                }
            }
            // Remain alive after Sealed: direct runtime Stop is an existing API.
        }
    }
    pub async fn wait_sealed(&self, id: RestartId) -> Result<SealedObservation, RuntimeError> {
        let mut changed = self.subscribe();
        loop {
            {
                let state = self.0.state.lock().unwrap();
                if state.id != Some(id)
                    || matches!(
                        state.phase,
                        RestartPhase::FailedClosed | RestartPhase::ShuttingDown
                    )
                {
                    return Err(RuntimeError::RestartBusy);
                }
                if let Some(sealed) = &state.sealed {
                    sealed.validate(&self.0.runtime)?;
                    return Ok(SealedObservation {
                        owner: Arc::downgrade(&self.0),
                        id,
                    });
                }
            }
            changed
                .changed()
                .await
                .map_err(|_| RuntimeError::RestartBusy)?;
        }
    }
    fn abort_worker(state: &mut State) {
        if let Some(worker) = state.worker.take() {
            worker.abort();
        }
        state.sealed = None;
    }
    fn reopened(&self, state: &mut State) {
        if let Err(error) = self.0.runtime.check_restart_preparation() {
            self.record_preparation_failure(state, classify_failure(&error), None);
            state.pauses = self.0.producers.iter().map(ProducerGate::pause).collect();
            self.0
                .gate
                .transition(state.generation, HostRestartPhase::FailedClosed);
            self.publish(state, RestartPhase::FailedClosed);
            return;
        }
        if let Some(pause) = state.learning_pause.take() {
            let restored = if let Some(suspension) = state.suspension.take() {
                self.0
                    .runtime
                    .cancel_learning_suspension(pause, suspension)
                    .is_ok()
            } else {
                self.0.runtime.resume_learning(pause)
            };
            if !restored {
                state.preparation_stage = PreparationStage::LearningDrain;
                self.record_preparation_failure(state, PreparationFailure::DrainFailed, None);
                state.pauses = self.0.producers.iter().map(ProducerGate::pause).collect();
                self.0
                    .gate
                    .transition(state.generation, HostRestartPhase::FailedClosed);
                self.publish(state, RestartPhase::FailedClosed);
                return;
            }
        }
        if let Some(pause) = state.evaluation_pause.take() {
            self.0.preparing.evaluations.producers.resume(pause);
        }
        for (producer, pause) in self.0.producers.iter().zip(state.pauses.drain(..)) {
            producer.resume(pause);
        }
        self.record_preparation_failure(state, PreparationFailure::Cancelled, None);
        if let Some(diagnostic) = state
            .diagnostics
            .back_mut()
            .and_then(diagnostic::DiagnosticEntry::as_attempt_mut)
            && Some(diagnostic.attempt) == state.id
        {
            diagnostic.retryable = true;
        }
        state.id = None;
        state.operation = None;
        state.joined_operations.clear();
        state.attempt = None;
        state.recipes = None;
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        {
            state.recipe_source = None;
        }
        state.preparation_deadline = None;
        self.0
            .gate
            .transition(state.generation, HostRestartPhase::Open);
        self.publish(state, RestartPhase::Running);
    }
    pub fn cancel(&self, id: RestartId) -> Result<(), RuntimeError> {
        self.cancel_checked(id, None, None)
    }
    fn cancel_for_approvals(&self, id: RestartId, pending: usize) {
        let _ = self.cancel_checked(
            id,
            None,
            Some(RestartCancelReason::ApprovalPending { pending }),
        );
    }
    fn cancel_checked(
        &self,
        id: RestartId,
        revision: Option<u64>,
        reason: Option<RestartCancelReason>,
    ) -> Result<(), RuntimeError> {
        let diagnostic = match reason {
            Some(RestartCancelReason::ApprovalPending { .. }) => {
                PreparationFailure::ApprovalPending
            }
            None => PreparationFailure::Cancelled,
        };
        self.cancel_with_diagnostic(id, revision, reason, diagnostic, None)
    }
    fn cancel_with_diagnostic(
        &self,
        id: RestartId,
        revision: Option<u64>,
        reason: Option<RestartCancelReason>,
        diagnostic: PreparationFailure,
        cause: Option<FailureCause>,
    ) -> Result<(), RuntimeError> {
        let mut state = self.0.state.lock().unwrap();
        if state.id != Some(id)
            || revision.is_some_and(|revision| revision != state.revision)
            || state.capture_started
            || matches!(
                state.phase,
                RestartPhase::FailedClosed | RestartPhase::ShuttingDown
            )
        {
            return Err(RuntimeError::RestartBusy);
        }
        // One owner per attempt: neither a second cancellation nor its reason
        // or diagnostic while the first runs outside this mutex.
        if state.owned_cancel().is_some() {
            return Err(RuntimeError::RestartBusy);
        }
        let blockers = self.0.runtime.restart_blockers();
        self.record_observed_preparation_failure(&mut state, diagnostic, cause, &blockers);
        if reason.is_some() {
            state.cancel_reason = reason;
        }
        let Some(attempt) = state.attempt.clone() else {
            Self::abort_worker(&mut state);
            self.reopened(&mut state);
            return if state.phase == RestartPhase::Running {
                Ok(())
            } else {
                Err(RuntimeError::RestartBusy)
            };
        };
        self.begin_owned_cancel(&mut state, id, blockers);
        drop(state);
        let (result, phase) = self.run_owned_cancel(id, &attempt);
        if phase == Some(RestartPhase::FailedClosed) {
            return Err(RuntimeError::RestartBusy);
        }
        result.map(|_| ())
    }
    /// Fix the cancellation's owner, display and phase in one critical section.
    /// The attempt and its pauses stay in place until the owner settles it.
    fn begin_owned_cancel(&self, state: &mut State, id: RestartId, blockers: Vec<RestartBlocker>) {
        state.owned_cancel = Some(OwnedCancel::new(id, blockers));
        state.sealed = None;
        self.0
            .gate
            .transition(id.generation, HostRestartPhase::Cancelling);
        self.publish(state, RestartPhase::Cancelling);
    }
    /// Called with no coordinator or public guard held: runtime may wait for a
    /// writer ACK while persisting the invalidation (#886). Returns runtime's
    /// result and the phase it settled, `None` if the attempt was invalidated.
    fn run_owned_cancel(
        &self,
        id: RestartId,
        attempt: &RestartAttempt,
    ) -> (
        Result<runtime::quiesce::ResumeReceipt, RuntimeError>,
        Option<RestartPhase>,
    ) {
        #[cfg(test)]
        self.0.hooks.before_owned_cancel();
        let result = self.0.runtime.cancel_restart_quiesce(attempt);
        let phase = self.settle_owned_cancel(id, attempt, &result);
        (result, phase)
    }
    /// Reflect the returned cancellation on the same attempt only.
    fn settle_owned_cancel(
        &self,
        id: RestartId,
        attempt: &RestartAttempt,
        result: &Result<runtime::quiesce::ResumeReceipt, RuntimeError>,
    ) -> Option<RestartPhase> {
        use runtime::quiesce::RestartAttemptState as Status;
        let mut state = self.0.state.lock().unwrap();
        // Shutdown invalidated the ID and discarded the owner (clean stop waits
        // for it instead); another runtime attempt keeps its own state.
        if state.id != Some(id)
            || state
                .attempt
                .as_ref()
                .is_none_or(|current| current.generation() != attempt.generation())
            || state
                .owned_cancel
                .as_ref()
                .is_none_or(|owned| owned.id != id)
        {
            return None;
        }
        state.owned_cancel = None;
        let revision = state.revision;
        let status = self.synchronize_attempt(&mut state, attempt);
        if let (Err(error), Status::Active) = (result, status) {
            // The attempt was not cancelled: fail it with the original error,
            // then observe whichever transition actually won.
            if self
                .0
                .runtime
                .fail_restart_attempt_with(attempt, error.clone())
                .is_ok()
            {
                self.record_preparation_failure(&mut state, classify_failure(error), None);
            }
            self.synchronize_attempt(&mut state, attempt);
        }
        if state.revision == revision {
            // Wake waiters even though the phase stays Cancelling.
            let phase = state.phase;
            self.publish(&mut state, phase);
        }
        Some(state.phase)
    }
    /// Only operator shutdown calls the destructive host drain; this just closes admission.
    pub fn transition_to_shutdown(&self) {
        let mut state = self.0.state.lock().unwrap();
        if !state.capture_started {
            Self::abort_worker(&mut state);
        }
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        state.cancel_resolution();
        state.id = None;
        // An owner still waiting in runtime must not settle a shut-down state.
        state.owned_cancel = None;
        for producer in &self.0.producers {
            producer.close();
        }
        self.0.runtime.learning_gate().close();
        self.0.preparing.evaluations.producers.close();
        self.0
            .gate
            .transition(state.generation, HostRestartPhase::ShuttingDown);
        self.publish(&mut state, RestartPhase::ShuttingDown);
    }
}
impl RestartStopHandler for RestartCoordinator {
    fn stop(&self, run: RunId, scope: StopScope) -> Result<(), RuntimeError> {
        // Direct and host Stop share the runtime-installed outer boundary.
        self.0.runtime.stop(run, scope)
    }
}

impl RestartSnapshot {
    /// Allowlist fields: never serialize runtime errors, incarnation strings or tool output.
    pub fn to_dto(&self) -> workbench_protocol::namespaces::lifecycle::RestartStatus {
        use workbench_protocol::namespaces::lifecycle as dto;
        let phase = match self.phase {
            RestartPhase::Running => dto::RestartPhase::Running,
            RestartPhase::Requested => dto::RestartPhase::Requested,
            RestartPhase::PreparingDrains => dto::RestartPhase::PreparingDrains,
            RestartPhase::WaitingSafePoint => dto::RestartPhase::WaitingSafePoint,
            RestartPhase::Sealing => dto::RestartPhase::Sealing,
            RestartPhase::Sealed => dto::RestartPhase::Sealed,
            RestartPhase::Capturing => dto::RestartPhase::Capturing,
            RestartPhase::Finalizing => dto::RestartPhase::Finalizing,
            RestartPhase::Cancelling => dto::RestartPhase::Cancelling,
            RestartPhase::FailedClosed => dto::RestartPhase::FailedClosed,
            RestartPhase::ShuttingDown => dto::RestartPhase::ShuttingDown,
        };
        let blockers: Vec<_> = self
            .blockers
            .iter()
            .take(dto::MAX_RESTART_BLOCKERS)
            .map(|blocker| {
                use runtime::quiesce::RestartBlockerKind as Kind;
                dto::RestartBlocker {
                    run: workbench_protocol::ids::RunId::new(blocker.run.to_string())
                        .expect("runtime run id"),
                    kind: match blocker.kind {
                        Kind::InFlightAdmission => dto::RestartBlockerKind::InFlightAdmission,
                        Kind::AcceptedResumePending => {
                            dto::RestartBlockerKind::AcceptedResumePending
                        }
                        Kind::AwaitingSafePoint => dto::RestartBlockerKind::AwaitingSafePoint,
                        Kind::ShellRunning => dto::RestartBlockerKind::ShellRunning,
                        Kind::ShellResultUnobserved => {
                            dto::RestartBlockerKind::ShellResultUnobserved
                        }
                        Kind::UnconfirmedRunJs => dto::RestartBlockerKind::UnconfirmedRunJs,
                        Kind::UnfinishedToolBatch => dto::RestartBlockerKind::UnfinishedToolBatch,
                        Kind::ApprovalPending => dto::RestartBlockerKind::ApprovalPending,
                    },
                }
            })
            .collect();
        dto::RestartStatus {
            restart_id: self.id.map(|id| {
                workbench_protocol::ids::RestartId::new(id.public_id().as_str())
                    .expect("restart id")
            }),
            phase,
            revision: self.revision,
            blocker_total: self.blocker_total as u64,
            blocker_omitted: (self.blocker_total - blockers.len()) as u64,
            blockers,
            active_producers: self.active_producers as u64,
            cancel_reason: self.cancel_reason.map(|reason| match reason {
                RestartCancelReason::ApprovalPending { pending } => {
                    dto::RestartCancelReason::ApprovalPending {
                        pending: pending as u64,
                    }
                }
            }),
        }
    }
}

async fn approval_raised(runtime: &AgentRuntime) -> usize {
    let mut changes =
        sandbox::approval::ApprovalRegistry::for_bus(&runtime.event_bus()).subscribe();
    loop {
        let pending = runtime.pending_approvals().len();
        if pending > 0 {
            return pending;
        }
        if let Err(tokio::sync::broadcast::error::RecvError::Closed) = changes.recv().await {
            std::future::pending::<()>().await;
        }
    }
}

async fn producer_change(receivers: &mut [watch::Receiver<u64>]) {
    std::future::poll_fn(|cx| {
        for receiver in receivers.iter_mut() {
            let changed = receiver.changed();
            tokio::pin!(changed);
            if std::future::Future::poll(changed.as_mut(), cx).is_ready() {
                return std::task::Poll::Ready(());
            }
        }
        std::task::Poll::Pending
    })
    .await
}
#[cfg(all(
    test,
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
mod shutdown_watchdog_tests;
#[cfg(test)]
pub(crate) mod tests;
