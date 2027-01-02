//! One process-local lifecycle owner: the runtime Stop boundary, the host Stop handler, clean
//! stop and shutdown. The product has no planned restart.
//! Lock order: coordinator -> host gate / runtime. Direct runtime Stop enters the
//! installed boundary before taking any runtime lock; runtime never calls back while locked.
pub mod public;
use runtime::{
    AgentRuntime, RunId, RuntimeError, StopScope, producer::ProducerGate, quiesce::RestartBlocker,
};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use workbench_host::bootstrap::{
    BootstrappedHost,
    restart::{HostRestartGate, HostRestartPhase, RestartStopHandler},
};

mod diagnostic;
pub use diagnostic::{PreparationCause, PreparationCauseReason};
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod clean_stop;
mod stop;
/// Version 4 includes lifecycle interruption receipts and retained archive Waiting endpoints.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 5;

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
    /// Blockers before truncation.
    pub blocker_total: usize,
    pub active_producers: usize,
    pub cancel_reason: Option<RestartCancelReason>,
}
struct State {
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    clean_stop: Option<clean_stop::CleanStop>,
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    shutdown_watchdog: Option<crate::lifecycle::shutdown_watchdog::Observer>,
    phase: RestartPhase,
    revision: u64,
    generation: u64,
}
struct Inner {
    runtime: AgentRuntime,
    gate: HostRestartGate,
    producers: Vec<ProducerGate>,
    preparing: workbench_host::bootstrap::restart::PreparingServices,
    state: Mutex<State>,
    changed: watch::Sender<u64>,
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
                phase: RestartPhase::Running,
                revision: 0,
                generation: 0,
            }),
            changed: watch::channel(0).0,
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
        if state.shutdown_watchdog.is_some() {
            return Err(std::io::Error::other("watchdog must be installed once"));
        }
        observer.installed_publisher();
        state.shutdown_watchdog = Some(observer);
        Ok(())
    }
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }
    fn publish(&self, state: &mut State, phase: RestartPhase) {
        state.phase = phase;
        state.revision = state.revision.wrapping_add(1);
        self.0.changed.send_replace(state.revision);
    }
    pub fn snapshot(&self) -> RestartSnapshot {
        let state = self.0.state.lock().unwrap();
        let blockers = self.0.runtime.restart_blockers();
        let blocker_total = blockers.len();
        RestartSnapshot {
            id: None,
            phase: state.phase,
            revision: state.revision,
            blockers,
            blocker_total,
            active_producers: self.0.producers.iter().map(ProducerGate::active).sum(),
            cancel_reason: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.0.state.lock().unwrap().phase.retains_process()
    }
    /// Whether the idle exit may go ahead, read under the coordinator's lock.
    pub(crate) fn try_claim_idle_exit(&self) -> bool {
        !self.0.state.lock().unwrap().phase.retains_process()
    }
    /// Only operator shutdown calls the destructive host drain; this just closes admission.
    pub fn transition_to_shutdown(&self) {
        let mut state = self.0.state.lock().unwrap();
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

#[cfg(all(
    test,
    any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))
))]
mod shutdown_watchdog_tests;
#[cfg(test)]
pub(crate) mod tests;
