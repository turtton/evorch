//! Core-owned automatic archive, authorized by dedicated DB/root writer leases.
mod online;
mod tool_bodies;
use crate::CommandHost;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, RandomState};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak, mpsc};
use storage::thread_retention::decision::DecisionStats;
use storage::thread_retention::{AutoArchiveAuthority, AutoArchivePolicy};
pub use tool_bodies::ToolBodyTick;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    /// Per-tick counts, not global candidate totals. Reasons contain no message text.
    pub holds: BTreeMap<&'static str, usize>,
    /// What the family decision of this tick read, if one ran.
    pub decision: Option<DecisionStats>,
    pub inspected_runs: usize,
    pub tool_bodies: Option<storage::thread_retention::tool_bodies::Progress>,
    /// What this tick did for tool bodies (also the one `thread_retention::tool_bodies`
    /// log line); `None` when tool body retention is off or the tick ended before it.
    pub tool_body_tick: Option<ToolBodyTick>,
    pub published: usize,
    pub attachment_calls: usize,
    pub scratch_hints: usize,
    /// Lanes whose closed-lane archive was decided this tick (at most one).
    pub closed_lane_archives: usize,
    pub failures: Vec<String>,
    pub confirmed: usize,
    pub stopped_runs: usize,
    pub host_lock_ns: u64,
    pub idle_stop_ns: u64,
    pub writer_roundtrip_ns: u64,
    pub seal_ns: u64,
}
impl RetentionReport {
    pub(crate) fn hold(&mut self, reason: &'static str) {
        *self.holds.entry(reason).or_default() += 1;
    }
    pub(crate) fn failure(&mut self, error: impl std::fmt::Display) {
        if self.failures.len() < 8 {
            self.failures
                .push(error.to_string().chars().take(256).collect());
        }
    }
}
/// What is kept between ticks is where the next scan starts, plus two volatile
/// tool body items: the unit being continued or retried (its source, thread, run,
/// position and consecutive-failure count, never an eligibility verdict) and a small
/// set of idle-source threads just seen protected. Every verdict is taken from the
/// canonical sources inside one tick: a retry re-reads canonical state, sidebar, live
/// state, snapshot, fence and the writer request. One family decision, one
/// publication, one `remove_thread` and one scratch member at most per tick, and one
/// tool body unit.
///
/// Tool body units: a failure that re-evaluation can change (`AdmissionChanged`, a
/// foreground lock held after the candidate was chosen, canonical/snapshot/writer
/// errors, `CanonicalThreadChanged`, a writer pass that did not advance) keeps the
/// unit at the same position and is retried by the next tick; the 8th consecutive
/// failure at one position drops it (at most 7 retries) and the normal alternating
/// scan resumes. Protections are consumed at once, as is every other hold. The
/// idle-source set holds at most 16 thread IDs, is cleared every 16 idle selector
/// calls, at a cursor wrap and with the coordinator, and only delays candidates: the
/// writer still decides every rewrite. When tool body retention is on, each tick
/// writes at most one line to the `thread_retention::tool_bodies` target (fixed
/// codes and numbers only), which the core saves to its log file.
pub struct AutoArchiveCoordinator {
    pub(crate) config: storage::StorageConfig,
    root: PathBuf,
    pub(crate) policy: AutoArchivePolicy,
    pub(crate) after_family: Option<String>,
    pub(crate) cleanup_after: Option<String>,
    close_projection_after: Option<String>,
    recovery: Option<Arc<dyn crate::bootstrap::core_startup::CoreStartupDiagnostics>>,
    stopped: bool,
    last_holds: BTreeMap<&'static str, usize>,
    online_policy: Option<storage::thread_retention::ThreadRetentionPolicy>,
    /// Days after an explicit lane close before the lane is archived; 0 turns the sweep off.
    closed_lane_days: u32,
    tool_body_days: u32,
    tool_body_cursor: storage::thread_retention::tool_bodies::Cursor,
    tool_body_run: Option<tool_bodies::ToolBodyUnit>,
    /// Idle-source threads just seen protected (volatile, bounded, see the type doc).
    tool_body_idle_skip: BTreeSet<String>,
    tool_body_idle_calls: u32,
    tool_body_archived_turn: bool,
    tool_body_archived_cursor: storage::thread_retention::tool_bodies::ArchivedCursor,
    delete_turn: bool,
    delete_after: Option<String>,
    delete_started: bool,
    deleted_attachment_after: Option<String>,
    /// The reason and tick time (ns) of each seed held over budget (volatile, bounded by the
    /// delete candidates). Such a seed is evaluated again once a day.
    budget_holds: BTreeMap<String, (&'static str, i64)>,
    /// The reason and time last logged per seed (volatile, bounded by the delete candidates).
    logged_holds: BTreeMap<String, (&'static str, std::time::Instant)>,
    send_slot: Arc<Mutex<()>>,
    #[cfg(feature = "test-support")]
    pub(crate) after_decision: Option<Box<dyn FnMut() + Send>>,
    #[cfg(feature = "test-support")]
    pub(crate) before_archive_save: Option<Box<dyn FnOnce() + Send>>,
}
impl AutoArchiveCoordinator {
    pub fn new(config: storage::StorageConfig, root: PathBuf, policy: AutoArchivePolicy) -> Self {
        Self::new_seeded(config, root, policy, RandomState::new().hash_one(()))
    }

    pub(crate) fn new_seeded(
        config: storage::StorageConfig,
        root: PathBuf,
        policy: AutoArchivePolicy,
        startup_seed: u64,
    ) -> Self {
        Self {
            config,
            root,
            policy,
            after_family: None,
            cleanup_after: None,
            close_projection_after: None,
            recovery: None,
            stopped: false,
            last_holds: BTreeMap::new(),
            online_policy: None,
            tool_body_days: 0,
            closed_lane_days: 0,
            tool_body_cursor: Default::default(),
            tool_body_run: None,
            tool_body_idle_skip: BTreeSet::new(),
            tool_body_idle_calls: 0,
            // A core may get only one tick before stopping. Give both sources a
            // chance at that tick, independent of the archive event-ID offset.
            tool_body_archived_turn: startup_seed & 1 == 0,
            tool_body_archived_cursor:
                storage::thread_retention::tool_bodies::ArchivedCursor::with_startup_seed(
                    startup_seed >> 1,
                ),
            delete_turn: false,
            delete_after: None,
            delete_started: false,
            deleted_attachment_after: None,
            budget_holds: BTreeMap::new(),
            logged_holds: BTreeMap::new(),
            send_slot: Arc::new(Mutex::new(())),
            #[cfg(feature = "test-support")]
            after_decision: None,
            #[cfg(feature = "test-support")]
            before_archive_save: None,
        }
    }
    pub(crate) fn with_close_recovery(
        mut self,
        recovery: Option<Arc<dyn crate::bootstrap::core_startup::CoreStartupDiagnostics>>,
    ) -> Self {
        self.recovery = recovery;
        self
    }

    pub(crate) fn recovery_pending(&self) -> bool {
        self.recovery.as_ref().is_some_and(|d| d.has_pending_work())
    }

    /// Archive a lane `days` days after its explicit close; 0 never archives by a close.
    #[must_use]
    pub fn with_closed_lane_archive_policy(mut self, days: u32) -> Self {
        self.closed_lane_days = days;
        self
    }

    /// Lanes closed at or before this time are due; `None` when the sweep is off.
    fn closed_lane_cutoff(&self, now_ns: i64) -> Option<i64> {
        if self.closed_lane_days == 0 {
            return None;
        }
        let grace = i64::from(self.closed_lane_days).saturating_mul(86_400 * 1_000_000_000);
        Some(now_ns.saturating_sub(grace))
    }

    /// Decides the archive of the oldest closed lane whose grace ended, one per tick. The decision is
    /// one writer transaction; the sidebar and `threads.archived` follow through the pending close
    /// projection that the same tick continues with.
    fn closed_lane_sweep(
        &self,
        db: &storage::Database,
        writer: Option<&storage::StorageHandle>,
        cleanup_bound: bool,
        now_ns: i64,
        report: &mut RetentionReport,
    ) {
        let Some(cutoff) = self.closed_lane_cutoff(now_ns) else {
            return;
        };
        match db.due_lane_close(cutoff) {
            Ok(None) => {}
            Ok(Some(_)) => match writer.filter(|_| cleanup_bound) {
                None => report.hold("BindingMismatch"),
                Some(writer) => match writer.archive_due_lane_close(cutoff, now_ns) {
                    Ok(Some(_)) => report.closed_lane_archives += 1,
                    Ok(None) => {}
                    Err(error) => report.failure(error),
                },
            },
            Err(error) => report.failure(error),
        }
    }

    /// Runs between the family decision and the admission re-check (a test places an
    /// admission exactly there).
    #[cfg(feature = "test-support")]
    pub fn on_decision(&mut self, hook: impl FnMut() + Send + 'static) {
        self.after_decision = Some(Box::new(hook));
    }
    pub fn stop(&mut self) {
        self.stopped = true;
    }
    pub fn tick(
        &mut self,
        host: &Arc<Mutex<CommandHost>>,
        authority: Option<&AutoArchiveAuthority<'_>>,
        now_ns: i64,
    ) -> RetentionReport {
        let mut report = RetentionReport::default();
        if self.stopped {
            report.hold("StopRequested");
            return report;
        }
        // Nothing but this report precedes the check: no database, host, sidebar or
        // attachment access, so another process holding any of them is never disturbed.
        let Some(authority) = authority else {
            report.hold("AuthorityUnavailable");
            self.tool_body_not_attempted(&mut report, "preflight", "AuthorityUnavailable");
            self.log(&report);
            return report;
        };
        if let Err(error) = authority.validate(&self.config.db_path, &self.root) {
            report.hold("AuthorityUnavailable");
            report.failure(error);
            self.tool_body_not_attempted(&mut report, "preflight", "AuthorityUnavailable");
            return report;
        }
        let slot = self.send_slot.clone();
        let _send_permit = slot.lock().unwrap_or_else(|e| e.into_inner());
        let host_arc = host;
        let Ok(host) = host_arc.try_lock() else {
            report.hold("ForegroundPending");
            self.tool_body_not_attempted(&mut report, "preflight", "ForegroundPending");
            return report;
        };
        if !host
            .areas
            .workspace
            .accepts_auto_archive_authority(authority, &self.root)
        {
            report.hold("AuthorityUnavailable");
            self.tool_body_not_attempted(&mut report, "preflight", "AuthorityUnavailable");
            return report;
        }
        let binding = host.areas.workspace.auto_archive_binding();
        let workspace = host.areas.workspace.close_projection_source();
        drop(host);
        // Connection setup, filesystem durability and the writer ACK are outside the host mutex.
        let db = match storage::Database::open(&self.config) {
            Ok(db) => db,
            Err(error) => {
                report.failure(error);
                self.tool_body_not_attempted(&mut report, "preflight", "DatabaseOpenError");
                return report;
            }
        };
        let cleanup_bound = binding.as_ref().is_some_and(|(writer, sidebar)| {
            match runtime::thread_retention::binding::ensure_binding(
                &db,
                writer,
                authority,
                runtime::thread_retention::binding::BindingPaths {
                    ownership_root: &self.root,
                    sidebar_path: sidebar,
                },
                &self.config.db_path,
                now_ns,
            ) {
                Ok(runtime::thread_retention::binding::BindingStatus::Bound) => true,
                Ok(status) => {
                    report.failure(format!("root cleanup disabled: {status:?}"));
                    false
                }
                Err(error) => {
                    report.failure(error);
                    false
                }
            }
        });
        self.closed_lane_sweep(
            &db,
            binding.as_ref().map(|(writer, _)| writer),
            cleanup_bound,
            now_ns,
            &mut report,
        );
        match db.pending_close_projection_after(self.close_projection_after.as_deref()) {
            Ok(Some(lane)) if cleanup_bound => {
                self.close_projection_after = Some(lane.clone());
                match workspace.project_pending_close(&db, &lane, !self.recovery_pending()) {
                    Ok(hints) => report.scratch_hints += hints,
                    Err(error) => report.failure(error),
                }
                self.tool_body_not_attempted(&mut report, "preflight", "CloseProjection");
                self.log(&report);
                return report;
            }
            Ok(Some(_)) => report.hold("BindingMismatch"),
            Ok(None) => self.close_projection_after = None,
            Err(error) => report.failure(error),
        }
        self.tool_body_tick(host_arc, authority, &db, now_ns, cleanup_bound, &mut report);
        if self.online_policy.is_some() {
            let deleting = self.delete_turn;
            self.delete_turn = !self.delete_turn;
            if deleting {
                self.online_tick(host_arc, authority, &db, now_ns, cleanup_bound, &mut report);
                self.log(&report);
                return report;
            }
        }
        let Ok(host) = host_arc.try_lock() else {
            report.hold("ForegroundPending");
            return report;
        };
        let locked = std::time::Instant::now();
        if !host
            .areas
            .workspace
            .accepts_auto_archive_authority(authority, &self.root)
        {
            report.hold("AuthorityUnavailable");
            return report;
        }
        host.areas
            .workspace
            .auto_archive_tick(self, &db, now_ns, &mut report);
        drop(host);
        report.host_lock_ns = report
            .host_lock_ns
            .max(u64::try_from(locked.elapsed().as_nanos()).unwrap_or(u64::MAX));
        workspace.archive_cleanup_tick(self, &db, now_ns, &mut report, cleanup_bound);
        self.log(&report);
        report
    }
    fn log(&mut self, report: &RetentionReport) {
        if self.last_holds != report.holds
            || !report.failures.is_empty()
            || report.published > 0
            || report.closed_lane_archives > 0
        {
            tracing::info!(target:"thread_retention",holds=?report.holds,published=report.published,closed_lane_archives=report.closed_lane_archives,inspected_runs=report.inspected_runs,decision=?report.decision,attachment_calls=report.attachment_calls,scratch_hints=report.scratch_hints,failures=report.failures.len(),"auto archive tick");
            self.last_holds = report.holds.clone();
        }
    }
}
/// Dedicated blocking owner; retains the exact startup writer leases until joined.
enum OwnerCommand {
    Stop,
    #[cfg(any(test, feature = "test-support"))]
    Tick(i64, mpsc::Sender<RetentionReport>),
}
pub struct AutoArchiveOwner {
    producer: runtime::producer::ProducerGate,
    stop: mpsc::Sender<OwnerCommand>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl AutoArchiveOwner {
    pub fn start(
        host: Weak<Mutex<CommandHost>>,
        mut coordinator: AutoArchiveCoordinator,
        leases: Arc<storage::WriterLeases>,
        producer: runtime::producer::ProducerGate,
        #[cfg(any(test, feature = "test-support"))] manual_fixture: bool,
    ) -> std::io::Result<Self> {
        let (stop, receive) = mpsc::channel();
        let admission = producer.clone();
        let worker = std::thread::Builder::new()
            .name("auto-archive".into())
            .spawn(move || {
                #[cfg(not(any(test, feature = "test-support")))]
                let manual_fixture = false;
                loop {
                    let message = if manual_fixture {
                        receive
                            .recv()
                            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                    } else {
                        receive.recv_timeout(std::time::Duration::from_secs(5))
                    };
                    let now = match message {
                        Ok(OwnerCommand::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        #[cfg(any(test, feature = "test-support"))]
                        Ok(OwnerCommand::Tick(now, reply)) => {
                            let report = if let (Some(_permit), Some(host)) =
                                (admission.try_enter(), host.upgrade())
                            {
                                coordinator.tick(&host, leases.authority().as_ref(), now)
                            } else {
                                let mut report = RetentionReport::default();
                                report.hold("ProducerPaused");
                                report
                            };
                            let _ = reply.send(report);
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .ok()
                            .and_then(|d| i64::try_from(d.as_nanos()).ok()),
                    };
                    let Some(_permit) = admission.try_enter() else {
                        continue;
                    };
                    let Some(host) = host.upgrade() else {
                        break;
                    };
                    if let Some(now) = now {
                        coordinator.tick(&host, leases.authority().as_ref(), now);
                    }
                }
                coordinator.stop();
            })?;
        Ok(Self {
            producer,
            stop,
            worker: Some(worker),
        })
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn tick_for_test(&self, now_ns: i64) -> Result<RetentionReport, String> {
        self.begin_tick_for_test(now_ns)?
            .recv()
            .map_err(|_| "archive tick reply lost".into())
    }
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn begin_tick_for_test(
        &self,
        now_ns: i64,
    ) -> Result<mpsc::Receiver<RetentionReport>, String> {
        let (reply, receive) = mpsc::channel();
        self.stop
            .send(OwnerCommand::Tick(now_ns, reply))
            .map_err(|_| "archive worker stopped")?;
        Ok(receive)
    }
    pub fn request_stop(&self) {
        self.producer.close();
        let _ = self.stop.send(OwnerCommand::Stop);
    }
    pub fn shutdown(&mut self) -> Result<(), String> {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| "auto archive worker panicked".to_owned())?;
        }
        Ok(())
    }
}
impl Drop for AutoArchiveOwner {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
