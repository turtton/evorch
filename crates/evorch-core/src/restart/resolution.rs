//! Memory-only reservation, held through child reap and re-observation. It is
//! not a run phase, a public restart ID, or admission to capture.
use super::*;
use workbench_protocol::namespaces::lifecycle::restart::{
    RestartPreAttemptRefusal, RestartRefusalReason, RestartResolution,
};

pub(super) struct Reservation {
    pub(super) identity: RestartResolution,
    cancel: watch::Sender<bool>,
}

pub(super) struct ResolutionLease {
    owner: RestartCoordinator,
    reservation: Arc<Reservation>,
}
impl ResolutionLease {
    pub(super) fn cancellation(&self) -> watch::Receiver<bool> {
        self.reservation.cancel.subscribe()
    }
    pub(super) fn authorizes(&self, expected: &Arc<Reservation>) -> bool {
        Arc::ptr_eq(&self.reservation, expected) && !*expected.cancel.borrow()
    }

    pub(super) fn record_refusal(&self, reason: RestartRefusalReason) {
        let mut state = self.owner.0.state.lock().unwrap();
        if state
            .resolution
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(r, &self.reservation))
        {
            state.record_diagnostic(diagnostic::DiagnosticEntry::Refusal(
                RestartPreAttemptRefusal {
                    operation_id: self.reservation.identity.operation_id.clone(),
                    reason,
                },
            ));
        }
    }
}
impl Drop for ResolutionLease {
    fn drop(&mut self) {
        let mut state = self.owner.0.state.lock().unwrap();
        if state
            .resolution
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(r, &self.reservation))
        {
            state.resolution = None;
            self.owner.0.changed.send_replace(state.revision);
        }
    }
}
impl State {
    pub(super) fn cancel_resolution(&self) {
        if let Some(reservation) = &self.resolution {
            reservation.cancel.send_replace(true);
        }
    }
}
impl RestartCoordinator {
    pub(super) fn reserve_resolution(
        &self,
        identity: RestartResolution,
    ) -> Result<ResolutionLease, RuntimeError> {
        let mut state = self.0.state.lock().unwrap();
        if state.phase != RestartPhase::Running
            || state.idle_exit_claimed
            || state.resolution.is_some()
        {
            return Err(RuntimeError::RestartBusy);
        }
        let reservation = Arc::new(Reservation {
            identity,
            cancel: watch::channel(false).0,
        });
        state.resolution = Some(reservation.clone());
        self.0.changed.send_replace(state.revision);
        Ok(ResolutionLease {
            owner: self.clone(),
            reservation,
        })
    }

    /// Shutdown signals cancellation before waiting here. Do not proceed to
    /// final host teardown while a guard launch/reap is in flight.
    pub(crate) async fn wait_for_resolution(&self) {
        let mut changed = self.subscribe();
        loop {
            if self.0.state.lock().unwrap().resolution.is_none() {
                return;
            }
            if changed.changed().await.is_err() {
                return;
            }
        }
    }
}
