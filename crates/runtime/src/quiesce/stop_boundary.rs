//! Synchronous outer lifecycle boundary for every operator Stop, including direct callers.
use crate::{AgentRuntime, RunId, RuntimeError, StopScope};
use std::sync::Arc;

/// Installed once by the core. Called before runtime locks, never from inside dispatch.
/// Implementations must not retain a strong runtime reference (which would form a cycle).
pub trait StopBoundary: Send + Sync {
    fn stop(&self, delivery: StopDelivery<'_>) -> Result<(), RuntimeError>;
}

/// One-use delivery of the original Stop. Consuming it cannot recurse through the boundary.
/// Delivery still enforces runtime's capture/terminal-dispatch gate; this is not a bypass.
pub struct StopDelivery<'a> {
    runtime: &'a AgentRuntime,
    run: RunId,
    scope: StopScope,
    expected_incarnation: Option<String>,
    expected_live: Option<Vec<RunId>>,
    between_turns_only: bool,
}
impl<'a> StopDelivery<'a> {
    pub(crate) fn new(runtime: &'a AgentRuntime, run: RunId, scope: StopScope) -> Self {
        Self {
            runtime,
            run,
            scope,
            expected_incarnation: None,
            expected_live: None,
            between_turns_only: false,
        }
    }
    /// Deliver only while the run's execution is still this incarnation.
    pub(crate) fn expecting_incarnation(mut self, incarnation: String) -> Self {
        self.expected_incarnation = Some(incarnation);
        self
    }
    /// Deliver only if the enumerated targets hold no live run but exactly these.
    pub(crate) fn expecting_live_descendants(mut self, mut live: Vec<RunId>) -> Self {
        live.sort_unstable();
        self.expected_live = Some(live);
        self
    }
    pub(crate) fn between_turns_only(mut self) -> Self {
        self.between_turns_only = true;
        self
    }
    /// After the lifecycle owner chooses shutdown, commit terminal-only runtime
    /// admission before Stop. This cannot cancel/replay the pending restart.
    pub(crate) fn deliver_for_shutdown(self) -> Result<(), RuntimeError> {
        self.runtime.begin_dispatch_shutdown()?;
        self.deliver_inner(true)
    }
    pub fn deliver_during_shutdown(self) -> Result<(), RuntimeError> {
        self.runtime.begin_dispatch_shutdown()?;
        self.deliver()
    }
    pub fn deliver(self) -> Result<(), RuntimeError> {
        self.deliver_inner(false)
    }
    fn deliver_inner(self, shutdown: bool) -> Result<(), RuntimeError> {
        // Check capture in the outer boundary before probing the gates. For
        // retained endpoints, probe *all* subtree gates in ID order before
        // terminal admission can cancel the restart. Never wait here under a
        // host/coordinator lock. Shutdown waits outside those locks instead.
        let targets = self.runtime.stop_targets(self.run, self.scope);
        // Once, on this very enumeration and before any gate or terminal dispatch: a refusal
        // must not touch the targets or a restart preparation. Nothing is enumerated again.
        if let Some(expected) = &self.expected_live
            && self.runtime.live_among(targets.iter().copied()) != *expected
        {
            return Err(RuntimeError::StopTargetChanged { run_id: self.run });
        }
        let gates = targets
            .iter()
            .map(|run| self.runtime.stop_restore_gate(*run))
            .collect::<Vec<_>>();
        let retained = targets
            .iter()
            .any(|run| self.runtime.is_retained_waiting(*run));
        let stop = || {
            self.runtime.stop_with_dispatch(
                self.run,
                &targets,
                self.expected_incarnation.as_deref(),
                self.between_turns_only,
            )
        };
        if shutdown || retained || self.between_turns_only {
            // No checkpoint gate or quiesce lock while acquiring restore gates;
            // terminal dispatch in turn releases both before doing Stop I/O.
            let observed = (retained && !shutdown).then(|| {
                targets
                    .iter()
                    .map(|run| self.runtime.run_incarnation(*run).ok())
                    .collect::<Vec<_>>()
            });
            let _guards = self
                .runtime
                .lock_stop_targets(&targets, &gates, !shutdown)?;
            if observed.is_some_and(|observed| {
                targets.iter().zip(observed).any(|(run, incarnation)| {
                    self.runtime.run_incarnation(*run).ok() != incarnation
                })
            }) {
                return Err(RuntimeError::RestartBusy);
            }
            self.runtime.with_terminal_dispatch(stop)
        } else {
            self.runtime.with_terminal_dispatch(|| {
                let _guards = self.runtime.lock_stop_targets(&targets, &gates, false)?;
                stop()
            })
        }
    }
}
impl AgentRuntime {
    /// Composition-only: install before publishing the runtime or accepting commands.
    /// The lifecycle owner cannot be replaced during a preparation. Embedded runtimes
    /// that install no boundary keep their existing Stop behavior.
    pub fn install_stop_boundary(
        &self,
        boundary: Arc<dyn StopBoundary>,
    ) -> Result<(), RuntimeError> {
        self.shared
            .stop_boundary
            .set(boundary)
            .map_err(|_| RuntimeError::RestartBusy)
    }
}
