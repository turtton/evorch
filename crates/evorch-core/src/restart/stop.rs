use super::*;
use runtime::quiesce::{RestartAttemptState, StopBoundary, StopDelivery};
use std::sync::Weak;

// Weak ownership avoids runtime -> boundary -> coordinator -> runtime cycles.
pub(super) struct CoreStopBoundary(pub(super) Weak<Inner>);
impl StopBoundary for CoreStopBoundary {
    fn stop(&self, delivery: StopDelivery<'_>) -> Result<(), RuntimeError> {
        let core = RestartCoordinator(self.0.upgrade().ok_or(RuntimeError::RestartBusy)?);
        core.stop_at_boundary(delivery)
    }
}
impl RestartCoordinator {
    fn stop_at_boundary(&self, delivery: StopDelivery<'_>) -> Result<(), RuntimeError> {
        let mut state = self.0.state.lock().unwrap();
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        if state.clean_stop.is_some() {
            drop(state);
            return delivery.deliver();
        }
        if state.phase == RestartPhase::ShuttingDown {
            // Shutdown drain uses its own delivery; an operator arriving here
            // still must not wait on an in-flight retained wake.
            drop(state);
            return delivery.deliver_during_shutdown();
        }
        // The irreversible boundary is published under this very mutex.
        // FailedClosed still admits terminal-only Stop, never cancel/replay.
        if state.capture_started {
            return if state.phase == RestartPhase::FailedClosed {
                delivery.deliver()
            } else {
                Err(RuntimeError::RestartBusy)
            };
        }
        // Our own cancellation may be waiting for a writer ACK under runtime's
        // quiesce mutex: answer before delivery or any runtime observation.
        if state.owned_cancel().is_some() {
            return Err(RuntimeError::RestartBusy);
        }
        // Observed under this guard before delivery changes the runs; shown
        // only if this Stop goes on to cancel the attempt itself.
        let blockers = state
            .attempt
            .is_some()
            .then(|| self.0.runtime.restart_blockers());
        #[cfg(test)]
        self.0.hooks.stop_delivers();
        // Do not publish Cancelling before terminal admission accepts the Stop.
        let result = delivery.deliver();
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        if result.is_ok() {
            state.cancel_resolution();
        }
        if let Some(attempt) = state.attempt.clone() {
            let status = self.synchronize_attempt(&mut state, &attempt);
            // A successful Stop cancels preparation even before runtime sealing.
            // After sealing, delivery may already have finished that cancellation.
            if result.is_ok() && status == RestartAttemptState::Active {
                let id = state.id.expect("an attempt has an ID");
                self.begin_owned_cancel(&mut state, id, blockers.unwrap_or_default());
                drop(state);
                self.run_owned_cancel(id, &attempt).0?;
            }
        } else if result.is_ok() && state.phase == RestartPhase::PreparingDrains {
            Self::abort_worker(&mut state);
            // No runtime attempt exists: only our learning/evaluation pauses resume.
            self.reopened(&mut state);
        }
        result
    }
}
