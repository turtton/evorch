use super::*;
use runtime::quiesce::{StopBoundary, StopDelivery};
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
        let state = self.0.state.lock().unwrap();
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
        // The guard is held across delivery: a clean stop or a shutdown cannot start in between.
        let result = delivery.deliver();
        drop(state);
        result
    }
}
