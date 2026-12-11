//! Process-retention policy, separate from bootstrap wiring (ADR 0045 stage 18a).
use super::BootstrappedHost;

impl BootstrappedHost {
    /// Wake arbitration only when explicit reindex retention changes.
    pub fn thread_index_work_notify(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.thread_index_owner
            .as_ref()
            .map(|owner| owner.changed())
            .unwrap_or_default()
    }
    pub fn busy(&self) -> bool {
        self.host.lock().unwrap().service().restart_gate().busy()
            // A CLI invocation keeps the core up even when nothing else shows it
            // (between its admission and the first run, or an input-only one).
            || self.host.lock().unwrap().service().restart_gate().running_invocations() != 0
            || self.evaluations.is_busy()
            // A live external owner's lease may outlast idle grace. Keep the
            // managed retry alive even before it can publish any local RunEntry.
            || self.recovery_diagnostics.as_ref().is_some_and(|d| d.has_pending_work())
            || self.runtime.has_paused_recovery()
            || !self.runtime.pending_lane_admissions().is_empty()
            || self.host.lock().unwrap().service().has_background_work()
            // A link with lanes in flight, operations queued or notices it knows of keeps the core up.
            || self.runtime.federation_has_work()
            || self.area_tasks.busy()
            || self.runtime.has_active_runs()
            || self.runtime.with_storage_reader(|db| db.has_pending_reindex())
                .map_or(true, |pending| pending.unwrap_or(false))
            || self.runtime.has_pending_question_with_live_recipient().unwrap_or(true)
            // P9 recovery does not yet restore approval authority. A pending Discord
            // confirmation is the one approval that does not retain the core (ADR 0047 §3):
            // it ends with the core, and nothing is sent without a new decision.
            || sandbox::approval::ApprovalRegistry::existing(self.runtime.event_bus().as_ref())
                .is_some_and(|registry| registry.has_retaining_pending())
            || self.runtime.list_agents().iter().any(|r| {
                self.executor.has_running_shell_jobs(&r.run_id.to_string())
            })
    }
}

#[cfg(test)]
mod tests;
