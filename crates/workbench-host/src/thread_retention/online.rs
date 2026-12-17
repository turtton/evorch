//! One candidate; no host lock across SQL, Stop, queue waits or ACK.
use super::*;
use crate::areas::workspace::OnlineSnapshot;
use std::time::{Duration, Instant};

const HOLD_RELOG: Duration = Duration::from_secs(24 * 60 * 60);
/// A seed held over budget is evaluated again after this long (tick time).
const BUDGET_RETRY_NS: i64 = NANOS_PER_DAY;
use storage::thread_retention::{
    BindingInput, NANOS_PER_DAY, ThreadRetentionPolicy,
    online::{OnlineBudget, OnlineClosure, OnlineOutcome, OnlineRequest},
};
impl AutoArchiveCoordinator {
    pub fn with_delete_policy(mut self, policy: ThreadRetentionPolicy) -> Self {
        self.online_policy = Some(policy);
        self
    }
    pub fn with_send_slot(mut self, slot: Arc<Mutex<()>>) -> Self {
        self.send_slot = slot;
        self
    }
    fn snapshot(
        &self,
        host: &Arc<Mutex<CommandHost>>,
        closure: Option<&OnlineClosure>,
        now: i64,
        report: &mut RetentionReport,
    ) -> Option<OnlineSnapshot> {
        let Ok(host) = host.try_lock() else {
            report.hold("ForegroundPending");
            return None;
        };
        // Only the shared handle is taken under the host mutex; the sidebar repair may wait
        // for the database writer and must not hold up a foreground operation.
        let start = Instant::now();
        let source = host.areas.workspace.online_retention_source();
        drop(host);
        report.host_lock_ns = report
            .host_lock_ns
            .max(start.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        match source.and_then(|source| source.snapshot(closure, &self.root, now)) {
            Ok(s) => Some(s),
            Err(e) => {
                report.failure(e);
                None
            }
        }
    }
    fn reclaim_deleted_attachment(
        &mut self,
        snapshot: &OnlineSnapshot,
        db: &storage::Database,
        report: &mut RetentionReport,
    ) {
        let id =
            match db.retention_tombstoned_thread_after(self.deleted_attachment_after.as_deref()) {
                Ok(Some(id)) => id,
                Ok(None) => {
                    self.deleted_attachment_after = None;
                    return;
                }
                Err(error) => {
                    report.failure(error);
                    return;
                }
            };
        // Advance even on failure; a busy/oversized bucket cannot starve another.
        self.deleted_attachment_after = Some(id.clone());
        // The caller checked the binding; attachment failure must not suppress this hint.
        if let Some(hint) = &snapshot.scratch_hint {
            hint(&id);
            report.scratch_hints += 1;
        }
        let result = (|| -> Result<(), String> {
            let root = snapshot
                .runtime
                .attachment_root()
                .map_err(|e| e.to_string())?;
            let _lock = root.try_lock_thread(&id).map_err(|e| e.to_string())?;
            report.attachment_calls += 1;
            root.remove_thread(&id).map_err(|e| e.to_string())
        })();
        if let Err(error) = result {
            report.hold("DeletedAttachmentCleanupPending");
            tracing::debug!(thread = id, %error, "deleted attachment cleanup will retry");
        }
    }
    /// Count the hold and say why this seed is held. A seed is logged when its reason
    /// changes and again once per `HOLD_RELOG` while it stays held, so the newest log
    /// files always name the reason of every seed still held (the core log rotates
    /// within days). Bounded by the candidates; fixed codes and the thread ID only; the
    /// line goes to a target the core saves.
    fn seed_hold(&mut self, seed: &str, reason: &'static str, report: &mut RetentionReport) {
        self.seed_hold_at(seed, reason, report, Instant::now());
    }
    fn seed_hold_at(
        &mut self,
        seed: &str,
        reason: &'static str,
        report: &mut RetentionReport,
        now: Instant,
    ) -> bool {
        report.hold(reason);
        let due = self
            .logged_holds
            .get(seed)
            .is_none_or(|(r, at)| *r != reason || now.saturating_duration_since(*at) >= HOLD_RELOG);
        if due {
            self.logged_holds.insert(seed.into(), (reason, now));
            tracing::info!(
                target: "thread_retention::online",
                thread = seed,
                reason,
                budget = reason.ends_with("Budget"),
                "online retention candidate held"
            );
        }
        due
    }
    /// The reason while a budget hold from the last day is still waiting. A hold that has
    /// reached its time, or was made at a later clock reading, is dropped so the seed is
    /// evaluated again.
    fn waiting_budget_hold(&mut self, seed: &str, now: i64) -> Option<&'static str> {
        let &(reason, at) = self.budget_holds.get(seed)?;
        if (0..BUDGET_RETRY_NS).contains(&now.saturating_sub(at)) {
            return Some(reason);
        }
        self.budget_holds.remove(seed);
        None
    }
    fn online_hold(
        &mut self,
        seed: &str,
        reason: &'static str,
        now: i64,
        report: &mut RetentionReport,
    ) {
        if reason.ends_with("Budget") {
            if !self.budget_holds.contains_key(seed) {
                tracing::warn!(
                    thread = seed,
                    reason,
                    "online retention candidate held over budget; evaluated again after a day"
                );
            }
            self.budget_holds.insert(seed.into(), (reason, now));
        }
        self.seed_hold(seed, reason, report);
    }
    pub(super) fn online_tick(
        &mut self,
        host: &Arc<Mutex<CommandHost>>,
        authority: &AutoArchiveAuthority<'_>,
        db: &storage::Database,
        now: i64,
        bound: bool,
        report: &mut RetentionReport,
    ) {
        if !bound {
            report.hold("BindingMismatch");
            return;
        }
        let Some(policy) = self.online_policy else {
            return;
        };
        // Tombstones remain the durable cleanup intent after sidebar removal,
        // including when new confirmations have since been disabled.
        let Some(initial) = self.snapshot(host, None, now, report) else {
            return;
        };
        self.reclaim_deleted_attachment(&initial, db, report);
        if policy.archived_delete_after_days == 0 {
            report.hold("DeletionDisabled");
            return;
        }
        let Some(period) = i64::from(policy.archived_delete_after_days).checked_mul(NANOS_PER_DAY)
        else {
            report.hold("PolicyOverflow");
            return;
        };
        let mut candidates = initial
            .input
            .threads
            .iter()
            .filter(|t| {
                t.archived
                    && !t.pinned
                    && t.archived_at_s.is_none_or(|s| {
                        s.checked_mul(1_000_000_000)
                            .and_then(|s| s.checked_add(period))
                            .is_some_and(|due| due <= now)
                    })
            })
            .map(|t| t.thread_id.clone())
            .collect::<Vec<_>>();
        candidates.sort();
        // Bounded by the candidates: a seed that is gone or no longer due is forgotten.
        self.logged_holds
            .retain(|seed, _| candidates.binary_search(seed).is_ok());
        self.budget_holds
            .retain(|seed, _| candidates.binary_search(seed).is_ok());
        if candidates.is_empty() {
            self.delete_after = None;
            report.hold("NoDeleteCandidate");
            return;
        }
        let seed = if let Some(after) = &self.delete_after {
            candidates
                .iter()
                .find(|s| *s > after)
                .unwrap_or(&candidates[0])
                .clone()
        } else if !self.delete_started {
            self.delete_started = true;
            candidates[(now.unsigned_abs() / 1_000_000_000) as usize % candidates.len()].clone()
        } else {
            candidates[0].clone()
        };
        self.delete_after = Some(seed.clone());
        if let Some(reason) = self.waiting_budget_hold(&seed, now) {
            // A waiting hold is not a new event, but is still re-logged daily.
            self.seed_hold(&seed, reason, report);
            return;
        }
        let budget = OnlineBudget::default();
        let screened = db.retention_online_screened_closure(&seed, budget, &initial.input, policy);
        let closure = match screened {
            Ok(OnlineOutcome::Ready(c)) => c,
            Ok(OnlineOutcome::Hold(h)) => {
                self.online_hold(&seed, h, now, report);
                return;
            }
            Ok(_) => {
                self.seed_hold(&seed, "ClosureUnavailable", report);
                return;
            }
            Err(e) => {
                report.failure(e);
                return;
            }
        };
        let Some(mut snapshot) = self.snapshot(host, Some(&closure), now, report) else {
            return;
        };
        if snapshot
            .before
            .iter()
            .any(|(_, v)| v.pending != 0 || v.failed != 0)
        {
            self.seed_hold(&seed, "AdmissionPending", report);
            return;
        }
        let mut idle = Vec::new();
        for id in &closure.runs {
            let Ok(run) = id.parse::<runtime::RunId>() else {
                self.seed_hold(&seed, "RunUnresolved", report);
                return;
            };
            report.inspected_runs += 1;
            if snapshot.runtime.retention_run_protected(run) {
                self.seed_hold(&seed, "LiveRun", report);
                return;
            }
            if snapshot.runtime.retention_delete_protected(run) {
                if snapshot.runtime.is_between_chat_turns(run) {
                    idle.push(run);
                } else {
                    self.seed_hold(&seed, "TaskNotQuiescent", report);
                    return;
                }
            }
        }
        for thread in &closure.threads {
            if snapshot
                .runtime
                .thread_goal(thread)
                .is_some_and(|g| g.phase != event_bus::ThreadGoalPhase::Complete)
            {
                self.seed_hold(&seed, "ActiveGoal", report);
                return;
            }
        }
        snapshot.input.sidebar_path = std::fs::canonicalize(&snapshot.input.sidebar_path)
            .unwrap_or_else(|_| PathBuf::from(&snapshot.input.sidebar_path))
            .to_string_lossy()
            .into_owned();
        snapshot.input.ownership_root = std::fs::canonicalize(&self.root)
            .unwrap_or_else(|_| self.root.clone())
            .to_string_lossy()
            .into_owned();
        let binding = BindingInput {
            ownership_root: snapshot.input.ownership_root.clone(),
            sidebar_path: snapshot.input.sidebar_path.clone(),
        };
        let db_identity = match db.retention_identity() {
            Ok(id) => id,
            Err(e) => {
                report.failure(e);
                return;
            }
        };
        let request = OnlineRequest {
            db_identity,
            seed: seed.clone(),
            expected: closure,
            input: snapshot.input,
            policy,
            binding,
        };
        match db.retention_online_prepare(&request, budget) {
            Ok(OnlineOutcome::Ready(_)) => {}
            Ok(OnlineOutcome::Hold(h)) => {
                self.online_hold(&seed, h, now, report);
                return;
            }
            Ok(_) => {
                self.seed_hold(&seed, "PreflightUnavailable", report);
                return;
            }
            Err(e) => {
                report.failure(e);
                return;
            }
        }
        // Producer permit covers the existing durable Stop, outside the host lock.
        if !idle.is_empty() {
            let start = Instant::now();
            for run in idle.into_iter().take(1) {
                match snapshot.runtime.stop_retention_idle(run, &snapshot.before) {
                    Ok(()) => report.stopped_runs += 1,
                    Err(e) => {
                        report.failure(e);
                        break;
                    }
                }
            }
            report.idle_stop_ns = start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
            self.seed_hold(&seed, "IdleStopping", report);
            return;
        }
        let fence = snapshot.runtime.retention_commit_fence(snapshot.before);
        let start = Instant::now();
        match snapshot
            .writer
            .confirm_retention_online(authority, request, budget, fence)
        {
            Ok(OnlineOutcome::Confirmed(family)) => {
                report.confirmed = family.threads.len();
                // The thread is gone for good: nothing of its runs may stay behind, so the
                // SDK sessions and copies of those runs end here, outside the writer's seal.
                for run in &family.runs {
                    providers::provider::forget_agent_sdk_run(run);
                }
                self.snapshot(host, None, now, report); // Later snapshots repair failures.
            }
            Ok(OnlineOutcome::Hold(h)) => self.online_hold(&seed, h, now, report),
            Ok(_) => self.seed_hold(&seed, "ConfirmationUnavailable", report),
            Err(e) => report.failure(e),
        }
        report.writer_roundtrip_ns = start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        report.seal_ns = snapshot.runtime.retention_max_seal_ns();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage::thread_retention::AutoArchivePolicy;

    #[test]
    fn a_seed_logs_on_a_new_reason_and_once_a_day_while_it_stays_held() {
        let mut c = AutoArchiveCoordinator::new(
            storage::StorageConfig::default(),
            PathBuf::new(),
            AutoArchivePolicy::default(),
        );
        let mut report = RetentionReport::default();
        let t0 = Instant::now();
        assert!(c.seed_hold_at("t1", "LiveRun", &mut report, t0));
        assert!(!c.seed_hold_at("t1", "LiveRun", &mut report, t0 + HOLD_RELOG / 2));
        assert!(c.seed_hold_at("t1", "LiveRun", &mut report, t0 + HOLD_RELOG));
        assert!(!c.seed_hold_at(
            "t1",
            "LiveRun",
            &mut report,
            t0 + HOLD_RELOG + HOLD_RELOG / 2
        ));
        assert!(c.seed_hold_at("t1", "TaskBudget", &mut report, t0 + HOLD_RELOG));
        assert!(c.seed_hold_at("t2", "LiveRun", &mut report, t0 + HOLD_RELOG));
        assert_eq!(report.holds.get("LiveRun"), Some(&5));
        assert_eq!(report.holds.get("TaskBudget"), Some(&1));
        c.online_hold("t3", "TaskBudget", 7, &mut report);
        assert_eq!(c.budget_holds.get("t3"), Some(&("TaskBudget", 7)));
        assert_eq!(
            c.logged_holds.get("t3").map(|(r, _)| *r),
            Some("TaskBudget")
        );
    }

    #[test]
    fn a_ledger_budget_waits_a_day_but_an_ambiguous_ledger_parent_is_asked_again() {
        let mut c = AutoArchiveCoordinator::new(
            storage::StorageConfig::default(),
            PathBuf::new(),
            AutoArchivePolicy::default(),
        );
        let mut report = RetentionReport::default();
        let at = 5 * NANOS_PER_DAY;
        c.online_hold("scan", "LedgerScanBudget", at, &mut report);
        c.online_hold("ambiguous", "LedgerParentAmbiguous", at, &mut report);
        assert_eq!(c.waiting_budget_hold("scan", at), Some("LedgerScanBudget"));
        assert_eq!(
            c.waiting_budget_hold("scan", at + NANOS_PER_DAY - 1),
            Some("LedgerScanBudget")
        );
        assert_eq!(c.waiting_budget_hold("scan", at + NANOS_PER_DAY), None);
        assert_eq!(c.waiting_budget_hold("ambiguous", at), None);
        assert!(!c.budget_holds.contains_key("ambiguous"));
        assert_eq!(
            c.logged_holds.get("ambiguous").map(|(reason, _)| *reason),
            Some("LedgerParentAmbiguous")
        );
        assert_eq!(report.holds.get("LedgerScanBudget"), Some(&1));
        assert_eq!(report.holds.get("LedgerParentAmbiguous"), Some(&1));
    }

    #[test]
    fn a_budget_hold_waits_a_day_of_tick_time_and_is_then_evaluated_again() {
        let mut c = AutoArchiveCoordinator::new(
            storage::StorageConfig::default(),
            PathBuf::new(),
            AutoArchivePolicy::default(),
        );
        let mut report = RetentionReport::default();
        let at = 5 * NANOS_PER_DAY;
        c.online_hold("t", "TaskBudget", at, &mut report);
        c.online_hold("o", "LiveRun", at, &mut report);
        assert_eq!(c.waiting_budget_hold("t", at), Some("TaskBudget"));
        assert_eq!(
            c.waiting_budget_hold("t", at + NANOS_PER_DAY - 1),
            Some("TaskBudget")
        );
        assert_eq!(c.waiting_budget_hold("t", at + NANOS_PER_DAY), None);
        assert!(!c.budget_holds.contains_key("t"));
        // A clock that went back is not a reason to wait longer.
        c.online_hold("t", "TaskBudget", at, &mut report);
        assert_eq!(c.waiting_budget_hold("t", at - 1), None);
        assert!(!c.budget_holds.contains_key("t"));
        // Only budget holds are timed.
        assert_eq!(c.waiting_budget_hold("o", at), None);
    }
}
