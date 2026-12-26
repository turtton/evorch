use super::*;
use runtime::quiesce::LifecycleInterrupt;
use std::time::Duration;
use tokio::time::Instant;

/// Version 4 includes lifecycle interruption receipts and retained archive Waiting endpoints.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 5;

const INTERRUPT_LIMIT: Duration = Duration::from_secs(30);

/// Internal policy. Existing callers passing a duration never interrupt tools.
#[derive(Clone, Copy)]
pub struct PreparationPolicy {
    pub natural_wait: Duration,
    pub interrupt_on_timeout: bool,
}

impl From<Duration> for PreparationPolicy {
    fn from(natural_wait: Duration) -> Self {
        Self {
            natural_wait,
            interrupt_on_timeout: false,
        }
    }
}

#[derive(Default)]
pub(super) struct ForcePhase {
    enabled: bool,
    deadline: Option<Instant>,
}

impl ForcePhase {
    pub(super) fn new(policy: PreparationPolicy) -> Self {
        Self {
            enabled: cfg!(any(
                target_os = "linux",
                all(target_os = "macos", target_arch = "aarch64")
            )) && policy.interrupt_on_timeout,
            deadline: None,
        }
    }

    pub(super) fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

impl RestartCoordinator {
    /// The policy is fixed at admission and cannot be upgraded by a joiner.
    /// This internal entry point preflights recipes; public requests use their
    /// own admission path with the same policy type.
    pub fn request_planned_with_policy(
        &self,
        recipes: std::collections::BTreeMap<RunId, runtime::quiesce::RecoveryRecipe>,
        policy: PreparationPolicy,
    ) -> Result<RestartId, RuntimeError> {
        self.0.runtime.preflight_restart_capture(&recipes)?;
        self.request_with_source(Some(recipes), policy, None, None, None)
    }

    pub(super) fn natural_deadline_reached(&self, id: RestartId, attempt: &RestartAttempt) {
        let mut state = self.0.state.lock().unwrap();
        // A deadline after an owned cancellation began neither cancels again
        // nor replaces its reason, and must not wait for runtime here.
        if state.id != Some(id) || state.capture_started || state.owned_cancel().is_some() {
            return;
        }
        let pending = self.0.runtime.pending_approvals().len();
        if pending != 0 {
            drop(state);
            self.cancel_for_approvals(id, pending);
            return;
        }
        let deadline = state.preparation_deadline.unwrap() + INTERRUPT_LIMIT;
        if !state.force.enabled
            || !matches!(
                state.phase,
                RestartPhase::WaitingSafePoint | RestartPhase::Sealing
            )
            || state.preparation_stage != PreparationStage::SafePoints
            || self
                .0
                .runtime
                .begin_lifecycle_interrupt(attempt, LifecycleInterrupt::Restart, deadline)
                .is_err()
        {
            drop(state);
            self.cancel_for_failure(id, PreparationFailure::Deadline, None);
            return;
        }
        // The fixed additional budget starts at the original deadline, not at
        // whichever observation first happens to poll this transition.
        state.preparation_deadline = Some(deadline);
        state.force.deadline = Some(deadline);
        state.preparation_stage = PreparationStage::ForcedSafePoints;
        let phase = state.phase;
        self.publish(&mut state, phase);
        let owner = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            // Capture replaces the preparation worker. The force deadline
            // remains active independently and must not cancel that finalizer.
            tokio::time::sleep_until(deadline).await;
            if let Some(owner) = owner.upgrade() {
                RestartCoordinator(owner).force_deadline_reached(id);
            }
        });
    }

    fn force_deadline_reached(&self, id: RestartId) {
        let mut state = self.0.state.lock().unwrap();
        if state.id != Some(id) || !state.force.expired() || state.owned_cancel().is_some() {
            return;
        }
        if state.capture_started {
            if matches!(
                state.phase,
                RestartPhase::Capturing | RestartPhase::Finalizing
            ) {
                self.record_preparation_failure(
                    &mut state,
                    PreparationFailure::InterruptDeadline,
                    None,
                );
                if let Some(attempt) = &state.attempt {
                    let _ = self.0.runtime.fail_restart_attempt(
                        attempt,
                        "restart interrupt deadline expired after capture",
                    );
                }
                self.0
                    .gate
                    .transition(id.generation, HostRestartPhase::FailedClosed);
                self.publish(&mut state, RestartPhase::FailedClosed);
            }
        } else {
            drop(state);
            self.cancel_for_failure(id, PreparationFailure::InterruptDeadline, None);
        }
    }
}
