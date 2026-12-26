//! Irreversible in-process clean-stop authority, separate from planned exec.
use super::*;
use crate::{AgentRuntime, RuntimeError};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[derive(Clone)]
pub struct CleanStopAttempt(RestartAttempt);

pub struct CleanStopCapture {
    attempt: CleanStopAttempt,
    pub(crate) acknowledged: std::collections::BTreeMap<RunId, (String, u64)>,
    pub(crate) running_shells: BTreeSet<RunId>,
}

impl AgentRuntime {
    /// Admission-only fence; never waits for the manual-launch or intent lock.
    pub fn close_clean_stop_admission(&self) {
        self.shared
            .quiesce
            .clean_admission_closed
            .store(true, Ordering::Release);
    }

    #[cfg(feature = "recovery-test-support")]
    pub fn with_manual_launch_gate_for_test<T>(&self, accepted: impl FnOnce() -> T) -> T {
        let _guard = self.shared.quiesce.manual_launch_gate.lock().unwrap();
        accepted()
    }

    pub fn begin_clean_stop(&self) -> Result<CleanStopAttempt, RuntimeError> {
        if !cfg!(any(
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )) {
            return Err(RuntimeError::RestartBusy);
        }
        let _manual = self.shared.quiesce.manual_launch_gate.lock().unwrap();
        let mut inner = self.shared.quiesce.lock();
        if inner.clean_stop {
            return Ok(CleanStopAttempt(RestartAttempt::for_clean_stop(
                self.shared.dispatch_tails.clone(),
                inner.generation,
            )));
        }
        if inner.shutting_down || self.shared.dispatch_tails.capture_started() {
            return Err(RuntimeError::RestartBusy);
        }
        inner.generation = inner
            .generation
            .checked_add(1)
            .ok_or(RuntimeError::RestartBusy)?;
        inner.requested = true;
        self.close_clean_stop_admission();
        inner.clean_stop = true;
        inner.clean_initial_active = inner
            .intents
            .values()
            .filter(|i| i.active)
            .map(|i| i.run_id)
            .collect();
        inner.planned = false;
        inner.cancelling = false;
        inner.sealing = false;
        inner.force = None;
        inner.acks.clear();
        inner.blockers.clear();
        if inner.failure.is_none() {
            inner.phase = QuiesceState::WaitingForSafePoints;
        }
        self.shared.quiesce.changed();
        Ok(CleanStopAttempt(RestartAttempt::for_clean_stop(
            self.shared.dispatch_tails.clone(),
            inner.generation,
        )))
    }

    fn clean_stop_matches(&self, inner: &Inner, attempt: &CleanStopAttempt) -> bool {
        inner.clean_stop
            && inner.generation == attempt.0.generation()
            && Arc::ptr_eq(&attempt.0.owner, &self.shared.dispatch_tails)
    }

    pub fn clean_stop_safe_points(&self, attempt: &CleanStopAttempt) -> Result<bool, RuntimeError> {
        let inner = self.shared.quiesce.lock();
        if !self.clean_stop_matches(&inner, attempt) || inner.clean_retire {
            return Err(RuntimeError::RestartBusy);
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        Ok(inner.clean_stops_in_flight == 0
            && inner.intents.values().all(|intent| {
                !intent.active
                    || inner.unstarted.contains(&intent.run_id)
                    || inner.has_current_ack(intent)
            }))
    }

    pub fn interrupt_clean_stop(
        &self,
        attempt: &CleanStopAttempt,
        deadline: tokio::time::Instant,
    ) -> Result<BTreeSet<RunId>, RuntimeError> {
        let mut inner = self.shared.quiesce.lock();
        if !self.clean_stop_matches(&inner, attempt) || inner.clean_capture || inner.clean_retire {
            return Err(RuntimeError::RestartBusy);
        }
        if inner.clean_dispatch_closed {
            return Err(RuntimeError::RestartBusy);
        }
        let bus = self.event_bus();
        tools::ToolExecutor::close_new_dispatch(&bus);
        inner.clean_dispatch_closed = true;
        let shell_owners = inner
            .intents
            .keys()
            .filter(|run| self.running_restart_shell_job(**run).is_some())
            .copied()
            .collect();
        inner.clean_running_shells = shell_owners;
        drop(inner);
        let registry = sandbox::approval::ApprovalRegistry::for_bus(&bus);
        let (approvals, owners) = registry.fence_for_shutdown_and_owners();
        self.shared.quiesce.lock().clean_settle_approvals = owners
            .into_iter()
            .filter_map(|run| run.parse::<RunId>().ok())
            .collect();
        self.begin_clean_stop_interrupt(&attempt.0, deadline, &approvals)?;
        Ok(self.shared.quiesce.lock().clean_running_shells.clone())
    }

    pub fn clean_stop_capture_ready(
        &self,
        attempt: &CleanStopAttempt,
    ) -> Result<bool, RuntimeError> {
        let inner = self.shared.quiesce.lock();
        if !self.clean_stop_matches(&inner, attempt) || !inner.clean_approvals_fenced {
            return Err(RuntimeError::RestartBusy);
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        Ok(inner.clean_stops_in_flight == 0
            && inner.clean_settle_approvals.iter().all(|run| {
                inner.clean_running_shells.contains(run)
                    || inner
                        .intents
                        .get(run)
                        .is_none_or(|i| !i.active || inner.has_current_ack(i))
            }))
    }

    pub fn reserve_clean_stop_capture(
        &self,
        attempt: &CleanStopAttempt,
    ) -> Result<CleanStopCapture, RuntimeError> {
        let mut inner = self.shared.quiesce.lock();
        if !self.clean_stop_matches(&inner, attempt)
            || !inner.clean_dispatch_closed
            || !inner.clean_approvals_fenced
            || inner.clean_capture
            || inner.clean_retire
            || inner.clean_stops_in_flight != 0
        {
            return Err(RuntimeError::RestartBusy);
        }
        if let Some(error) = &inner.failure {
            return Err(error.clone());
        }
        inner.clean_capture = true;
        Ok(CleanStopCapture {
            attempt: attempt.clone(),
            acknowledged: inner
                .acks
                .iter()
                .filter_map(|(id, (_, incarnation, revision))| {
                    let intent = inner.intents.get(id)?;
                    inner
                        .has_current_ack(intent)
                        .then(|| (*id, (incarnation.clone(), *revision)))
                })
                .collect(),
            running_shells: inner.clean_running_shells.clone(),
        })
    }

    pub fn validate_clean_stop_capture(
        &self,
        capture: &CleanStopCapture,
    ) -> Result<(), RuntimeError> {
        let inner = self.shared.quiesce.lock();
        if !self.clean_stop_matches(&inner, &capture.attempt) || !inner.clean_capture {
            return Err(RuntimeError::RestartBusy);
        }
        inner.failure.clone().map_or(Ok(()), Err)
    }

    pub(crate) fn clean_dispatch_closed(&self) -> bool {
        self.shared.quiesce.lock().clean_dispatch_closed
    }

    pub(crate) fn clean_stop_ack_is_current(
        &self,
        capture: &CleanStopCapture,
        intent: &ResumeIntent,
    ) -> bool {
        let inner = self.shared.quiesce.lock();
        self.clean_stop_matches(&inner, &capture.attempt)
            && capture
                .acknowledged
                .get(&intent.run_id)
                .is_some_and(|(incarnation, revision)| {
                    incarnation == &intent.incarnation
                        && *revision
                            == inner
                                .revisions
                                .get(&intent.run_id)
                                .copied()
                                .unwrap_or_default()
                })
    }

    pub(crate) fn clean_stop_requested(&self) -> bool {
        self.shared.quiesce.lock().clean_stop
    }

    pub(crate) fn clean_retiring(&self) -> bool {
        self.shared.quiesce.lock().clean_retire
    }

    pub(crate) fn mark_clean_stop_cleanup_failed(&self, reason: String) {
        self.shared.quiesce.fail_with(runtime::error(reason));
    }

    pub fn retire_clean_stop(&self, attempt: &CleanStopAttempt) -> Result<(), RuntimeError> {
        let mut inner = self.shared.quiesce.lock();
        if !self.clean_stop_matches(&inner, attempt) {
            return Err(RuntimeError::RestartBusy);
        }
        tools::ToolExecutor::close_new_dispatch(&self.event_bus());
        inner.clean_dispatch_closed = true;
        inner.clean_retire = true;
        drop(inner);
        sandbox::approval::ApprovalRegistry::for_bus(&self.event_bus()).fence_for_shutdown();
        self.shared.quiesce.clean_retirement.send_replace(true);
        self.shared.quiesce.changed();
        Ok(())
    }

    pub(crate) async fn wait_clean_stop_retirement(
        runtime: std::sync::Weak<crate::runtime::Shared>,
    ) {
        let Some(mut retirement) = runtime
            .upgrade()
            .map(|rt| rt.quiesce.clean_retirement.subscribe())
        else {
            return std::future::pending::<()>().await;
        };
        if retirement.wait_for(|retiring| *retiring).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    pub(super) fn with_clean_stop_delivery<T>(
        &self,
        mut inner: std::sync::MutexGuard<'_, Inner>,
        checkpoint: std::sync::MutexGuard<'_, ()>,
        call: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        debug_assert!(inner.clean_stop);
        if inner.clean_capture || inner.clean_retire {
            return Err(RuntimeError::RestartBusy);
        }
        inner.clean_stops_in_flight += 1;
        drop(inner);
        drop(checkpoint);
        struct StopLease<'a>(&'a Coordinator);
        impl Drop for StopLease<'_> {
            fn drop(&mut self) {
                self.0.lock().clean_stops_in_flight -= 1;
                self.0.changed();
            }
        }
        let _lease = StopLease(&self.shared.quiesce);
        let result = call();
        result.and_then(|value| self.restart_failure().map_or(Ok(value), Err))
    }
}

impl Coordinator {
    pub(crate) fn clean_admission_closed(&self) -> bool {
        self.clean_admission_closed.load(Ordering::Acquire)
    }
}

impl Inner {
    fn has_current_ack(&self, intent: &ResumeIntent) -> bool {
        self.acks.get(&intent.run_id).is_some_and(|(g, i, r)| {
            *g == self.generation
                && i == &intent.incarnation
                && self
                    .revisions
                    .get(&intent.run_id)
                    .copied()
                    .unwrap_or_default()
                    == *r
        })
    }
}
