//! One display-body unit before archive/delete early returns. Host/sidebar locks
//! are released before durable checks, writer roundtrip and commit notification.
//!
//! A tick runs at most one unit. What survives a tick is only the unit's position and
//! its consecutive-failure count; every eligibility input is re-read on the next try.
use super::*;
use storage::thread_retention::{
    BindingInput,
    online::OnlineClosure,
    tool_bodies::{MAX_RUNS, Request, cutoff},
};

/// Consecutive failures at the same position after which a unit is dropped (the first
/// attempt included, so at most seven retries). The next tick resumes the normal
/// alternating scan from the cursors, which had already moved past this unit.
pub(super) const MAX_UNIT_FAILURES: u8 = 8;
/// Idle selector calls per exclusion-set generation, and the set's size bound (one
/// thread per call at most).
const IDLE_SKIP_CALLS: u32 = 16;
const IDLE_SKIP_THREADS: usize = IDLE_SKIP_CALLS as usize;

/// The unit that is retried or continued by the next tick: its source, where it
/// stopped, and how many tries in a row failed there. Nothing else is kept.
#[derive(Clone, Debug)]
pub(super) struct ToolBodyUnit {
    archived: bool,
    thread: String,
    run: String,
    after: i64,
    failures: u8,
}

/// What one coordinator tick did for tool bodies. Fixed codes and numbers only (the
/// run is a parsed `RunId`), so it can be logged and compared without leaking content.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolBodyTick {
    /// `archive`, `idle` or `none` (no unit was attempted).
    pub source: &'static str,
    /// `preflight`, `select`, `canonical`, `host`, `snapshot` or `writer`.
    pub stage: &'static str,
    /// `advance`, `done`, `protected`, `consumed_hold`, `retry`, `retry_exhausted`,
    /// `no_candidate` or `not_attempted`.
    pub outcome: &'static str,
    pub reason: &'static str,
    /// Consecutive attempt number at this position, counting this one.
    pub attempt: u32,
    pub after: i64,
    pub next_after: i64,
    pub changed: usize,
    pub skipped_idle_refs: usize,
    pub run: Option<String>,
}

impl RetentionReport {
    /// Records the tick's tool body result and writes its single line to the
    /// dedicated `thread_retention::tool_bodies` target.
    pub(super) fn record_tool_body(&mut self, tick: ToolBodyTick) {
        tracing::info!(
            target: "thread_retention::tool_bodies",
            source = tick.source,
            stage = tick.stage,
            outcome = tick.outcome,
            reason = tick.reason,
            attempt = tick.attempt,
            run = tick.run.as_deref().unwrap_or("-"),
            after = tick.after,
            next_after = tick.next_after,
            changed = tick.changed,
            skipped_idle_refs = tick.skipped_idle_refs,
            "tool body tick"
        );
        self.tool_body_tick = Some(tick);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Advance,
    /// Category 2: a protection the unit's own rules honour; consumed.
    Protected,
    /// Category 3: any other hold, known or not; consumed.
    Consumed,
    /// Category 1: re-evaluation can change the result; position is kept.
    Retry,
}

struct Attempt {
    kind: Kind,
    stage: &'static str,
    reason: &'static str,
    next_after: i64,
    done: bool,
    changed: usize,
}

impl Attempt {
    fn new(kind: Kind, stage: &'static str, reason: &'static str) -> Self {
        Self {
            kind,
            stage,
            reason,
            next_after: 0,
            done: false,
            changed: 0,
        }
    }
    fn retry(stage: &'static str, reason: &'static str) -> Self {
        Self::new(Kind::Retry, stage, reason)
    }
    fn protected(stage: &'static str, reason: &'static str) -> Self {
        Self::new(Kind::Protected, stage, reason)
    }
    fn consumed(stage: &'static str, reason: &'static str) -> Self {
        Self::new(Kind::Consumed, stage, reason)
    }
    fn from_hold(stage: &'static str, reason: &'static str) -> Self {
        Self::new(classify_hold(reason), stage, reason)
    }
}

/// The closed classification of a hold reason. Anything not listed here (including a
/// reason added later) is consumed once like before, never retried.
fn classify_hold(reason: &str) -> Kind {
    match reason {
        "AdmissionChanged" | "CanonicalThreadChanged" | "ForegroundPending" => Kind::Retry,
        "ToolBodyPinned"
        | "ToolBodyLiveRun"
        | "Pinned"
        | "EvaluationSample"
        | "OpenManagedLane"
        | "UnansweredQuestion"
        | "NotDue"
        | "RecentActivity"
        | "RecentInput"
        | "LegacyActivityFallback" => Kind::Protected,
        _ => Kind::Consumed,
    }
}

enum Selection {
    Unit(ToolBodyUnit),
    Empty,
    Failed,
}

impl AutoArchiveCoordinator {
    pub fn with_tool_body_policy(mut self, after_days: u32) -> Self {
        self.tool_body_days = after_days;
        self
    }

    /// No unit was tried: this tick does not count against a retained unit.
    pub(super) fn tool_body_not_attempted(
        &self,
        report: &mut RetentionReport,
        stage: &'static str,
        reason: &'static str,
    ) {
        if self.tool_body_days == 0 {
            return;
        }
        report.record_tool_body(ToolBodyTick {
            source: "none",
            stage,
            outcome: "not_attempted",
            reason,
            ..Default::default()
        });
    }

    /// Two bounded sources take turns: blob references of idle threads, and the runs of
    /// archived threads (the only way to reach inline-only bodies). An empty source
    /// hands its turn to the other one.
    fn select_tool_body_unit(
        &mut self,
        db: &storage::Database,
        now: i64,
        report: &mut RetentionReport,
        skipped_idle_refs: &mut usize,
    ) -> Selection {
        let first_archived = self.tool_body_archived_turn;
        self.tool_body_archived_turn = !first_archived;
        for archived in [first_archived, !first_archived] {
            let found = if archived {
                db.tool_body_archived_candidate(&mut self.tool_body_archived_cursor)
                    .map(|c| {
                        c.map(|c| ToolBodyUnit {
                            archived,
                            thread: c.thread_id,
                            run: c.run_id,
                            after: c.after_event,
                            failures: 0,
                        })
                    })
            } else {
                if self.tool_body_idle_calls >= IDLE_SKIP_CALLS {
                    self.tool_body_idle_skip.clear();
                    self.tool_body_idle_calls = 0;
                }
                self.tool_body_idle_calls += 1;
                db.tool_body_candidate(&mut self.tool_body_cursor, now, &self.tool_body_idle_skip)
                    .map(|search| {
                        *skipped_idle_refs += search.skipped_refs;
                        if search.wrapped {
                            self.tool_body_idle_skip.clear();
                            self.tool_body_idle_calls = 0;
                        }
                        search.candidate.map(|c| ToolBodyUnit {
                            archived,
                            thread: c.thread_id,
                            run: c.run_id,
                            after: c.event_id.saturating_sub(1),
                            failures: 0,
                        })
                    })
            };
            match found {
                Ok(Some(unit)) => return Selection::Unit(unit),
                Ok(None) => {}
                Err(e) => {
                    report.failure(e);
                    return Selection::Failed;
                }
            }
        }
        Selection::Empty
    }

    pub(super) fn tool_body_tick(
        &mut self,
        host: &Arc<Mutex<CommandHost>>,
        authority: &AutoArchiveAuthority<'_>,
        db: &storage::Database,
        now: i64,
        bound: bool,
        report: &mut RetentionReport,
    ) {
        if self.tool_body_days == 0 {
            return;
        }
        if !bound {
            report.hold("ToolBodyBindingMismatch");
            self.tool_body_not_attempted(report, "preflight", "ToolBodyBindingMismatch");
            return;
        }
        if cutoff(now, self.tool_body_days).is_none() {
            report.hold("ToolBodyInvalidDeadline");
            self.tool_body_not_attempted(report, "preflight", "ToolBodyInvalidDeadline");
            return;
        }
        let mut skipped_idle_refs = 0;
        let unit = match self.tool_body_run.take() {
            Some(unit) => unit,
            None => match self.select_tool_body_unit(db, now, report, &mut skipped_idle_refs) {
                Selection::Unit(unit) => unit,
                Selection::Empty => {
                    report.record_tool_body(ToolBodyTick {
                        source: "none",
                        stage: "select",
                        outcome: "no_candidate",
                        reason: "NoCandidate",
                        skipped_idle_refs,
                        ..Default::default()
                    });
                    return;
                }
                Selection::Failed => {
                    report.record_tool_body(ToolBodyTick {
                        source: "none",
                        stage: "select",
                        outcome: "not_attempted",
                        reason: "SelectError",
                        skipped_idle_refs,
                        ..Default::default()
                    });
                    return;
                }
            },
        };
        // The unit is taken out of the coordinator: only the transitions below put it
        // back, so a protected or otherwise held unit cannot starve the next one.
        let attempt = self.tool_body_attempt(host, authority, db, now, &unit, report);
        let attempts = u32::from(unit.failures) + 1;
        let mut tick = ToolBodyTick {
            source: if unit.archived { "archive" } else { "idle" },
            stage: attempt.stage,
            reason: attempt.reason,
            attempt: attempts,
            after: unit.after,
            next_after: unit.after,
            changed: attempt.changed,
            skipped_idle_refs,
            run: unit
                .run
                .parse::<runtime::RunId>()
                .ok()
                .map(|r| r.to_string()),
            ..Default::default()
        };
        match attempt.kind {
            Kind::Advance if attempt.done => tick.outcome = "done",
            Kind::Advance => {
                tick.outcome = "advance";
                tick.next_after = attempt.next_after;
                self.tool_body_run = Some(ToolBodyUnit {
                    after: attempt.next_after,
                    failures: 0,
                    ..unit
                });
            }
            Kind::Protected => {
                tick.outcome = "protected";
                if !unit.archived && self.tool_body_idle_skip.len() < IDLE_SKIP_THREADS {
                    self.tool_body_idle_skip.insert(unit.thread);
                }
            }
            Kind::Consumed => tick.outcome = "consumed_hold",
            Kind::Retry => {
                let failures = unit.failures + 1;
                if failures >= MAX_UNIT_FAILURES {
                    tick.outcome = "retry_exhausted";
                } else {
                    tick.outcome = "retry";
                    self.tool_body_run = Some(ToolBodyUnit { failures, ..unit });
                }
            }
        }
        report.record_tool_body(tick);
    }

    /// One try of `unit`: everything is re-read, nothing from an earlier try is reused.
    fn tool_body_attempt(
        &mut self,
        host: &Arc<Mutex<CommandHost>>,
        authority: &AutoArchiveAuthority<'_>,
        db: &storage::Database,
        now: i64,
        unit: &ToolBodyUnit,
        report: &mut RetentionReport,
    ) -> Attempt {
        let ToolBodyUnit {
            archived,
            thread,
            run,
            after,
            ..
        } = unit;
        let (archived, after) = (*archived, *after);
        let canonical = match db.tool_body_canonical(thread) {
            Ok(Some(c)) => c,
            Ok(None) => {
                report.hold("ToolBodyCanonicalUnresolved");
                return Attempt::consumed("canonical", "ToolBodyCanonicalUnresolved");
            }
            Err(e) => {
                report.failure(e);
                return Attempt::retry("canonical", "CanonicalReadError");
            }
        };
        if canonical.runs.len() > MAX_RUNS {
            report.hold("ToolBodyCanonicalRunBudget");
            return Attempt::consumed("canonical", "ToolBodyCanonicalRunBudget");
        }
        let Ok(run_ids) = canonical
            .runs
            .iter()
            .map(|id| id.parse::<runtime::RunId>())
            .collect::<Result<Vec<_>, _>>()
        else {
            report.hold("ToolBodyRunUnresolved");
            return Attempt::consumed("canonical", "ToolBodyRunUnresolved");
        };
        // Reuse online retention's global workspace, thread and runtime run stamps.
        // The snapshot captures them before reading the sidebar, and therefore also
        // before the live check. The writer compares them only at the commit boundary.
        let scopes = OnlineClosure {
            threads: vec![thread.clone()],
            runs: run_ids.iter().map(ToString::to_string).collect(),
        };
        let source = {
            let Ok(host) = host.try_lock() else {
                report.hold("ForegroundPending");
                return Attempt::retry("host", "ForegroundPending");
            };
            host.areas.workspace.online_retention_source()
        };
        let snapshot =
            match source.and_then(|source| source.snapshot(Some(&scopes), &self.root, now)) {
                Ok(s) => s,
                Err(e) => {
                    report.failure(e);
                    return Attempt::retry("snapshot", "SnapshotError");
                }
            };
        let Some(sidebar) = snapshot
            .input
            .threads
            .iter()
            .find(|s| s.thread_id == *thread)
        else {
            report.hold("ToolBodySidebarMissing");
            return Attempt::consumed("snapshot", "ToolBodySidebarMissing");
        };
        if sidebar.pinned || canonical.pinned {
            report.hold("ToolBodyPinned");
            return Attempt::protected("snapshot", "ToolBodyPinned");
        }
        // The archive pass needs the archive on both records: the sidebar is what the
        // user sees, the database flag is what the writer re-reads.
        if archived && !(sidebar.archived && canonical.archived) {
            report.hold("ToolBodyNotArchived");
            return Attempt::consumed("snapshot", "ToolBodyNotArchived");
        }
        if sidebar.pin_revision != canonical.pin_revision
            || sidebar.created_at_s.checked_mul(1_000_000_000) != Some(canonical.created_ns)
        {
            report.hold("ToolBodySidebarChanged");
            return Attempt::consumed("snapshot", "ToolBodySidebarChanged");
        }
        // Read-only live snapshot. Unlike archive, EVERY Waiting phase and task tail
        // is protected; no Stop is sent, and unfinished goals are not inspected.
        for id in run_ids {
            report.inspected_runs += 1;
            if snapshot.runtime.retention_delete_protected(id) {
                report.hold("ToolBodyLiveRun");
                return Attempt::protected("snapshot", "ToolBodyLiveRun");
            }
        }
        let identity = match db.retention_identity() {
            Ok(id) => id,
            Err(e) => {
                report.failure(e);
                return Attempt::retry("snapshot", "IdentityError");
            }
        };
        let request = Request {
            db_identity: identity,
            binding: BindingInput {
                ownership_root: std::fs::canonicalize(&snapshot.input.ownership_root)
                    .unwrap_or_else(|_| PathBuf::from(&snapshot.input.ownership_root))
                    .to_string_lossy()
                    .into_owned(),
                sidebar_path: std::fs::canonicalize(&snapshot.input.sidebar_path)
                    .unwrap_or_else(|_| PathBuf::from(&snapshot.input.sidebar_path))
                    .to_string_lossy()
                    .into_owned(),
            },
            expected: canonical,
            run_id: run.clone(),
            after_event: after,
            now_ns: now,
            after_days: self.tool_body_days,
            archived,
        };
        #[cfg(feature = "test-support")]
        if let Some(hook) = self.after_decision.as_mut() {
            hook();
        }
        let fence = snapshot.runtime.retention_commit_fence(snapshot.before);
        match snapshot
            .writer
            .retain_tool_bodies(authority, request, fence)
        {
            Ok(p) => {
                let mut attempt = match p.hold {
                    Some(h) => {
                        report.hold(h);
                        Attempt::from_hold("writer", h)
                    }
                    None if p.done => Attempt::new(Kind::Advance, "writer", "Done"),
                    None if p.after_event > after => {
                        Attempt::new(Kind::Advance, "writer", "Progress")
                    }
                    // Not a hold, not done and not a step forward: retrying the same
                    // position would not be starvation-safe forever, so it is counted.
                    None => Attempt::retry("writer", "NoProgress"),
                };
                attempt.done = p.hold.is_none() && p.done;
                attempt.next_after = p.after_event;
                attempt.changed = p.changed;
                report.tool_bodies = Some(p);
                attempt
            }
            Err(e) => {
                report.failure(e);
                Attempt::retry("writer", "WriterError")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, classify_hold};

    #[test]
    fn hold_reasons_are_classified_in_three_closed_groups() {
        let retry = [
            "AdmissionChanged",
            "CanonicalThreadChanged",
            "ForegroundPending",
        ];
        let protected = [
            "ToolBodyPinned",
            "ToolBodyLiveRun",
            "Pinned",
            "EvaluationSample",
            "OpenManagedLane",
            "UnansweredQuestion",
            "NotDue",
            "RecentActivity",
            "RecentInput",
            "LegacyActivityFallback",
        ];
        let consumed = [
            "ToolBodySidebarMissing",
            "ToolBodySidebarChanged",
            "ToolBodyNotArchived",
            "ToolBodyCanonicalUnresolved",
            "ToolBodyCanonicalRunBudget",
            "ToolBodyRunUnresolved",
            "NotArchived",
            "CanonicalRunBudget",
            "CanonicalUnresolved",
            "ThreadMissing",
            "RunTombstoned",
            "InvalidDeadline",
            "DatabaseIdentityMismatch",
            "BindingMismatch",
            "FamilyRunBudget",
            "FamilyUnresolved",
            "ActivityProbeBudget",
            "ActivityDecodeFailed",
            "HeaderBackfillPending",
            "SomeReasonAddedLater",
        ];
        for (reasons, kind) in [
            (&retry[..], Kind::Retry),
            (&protected[..], Kind::Protected),
            (&consumed[..], Kind::Consumed),
        ] {
            for reason in reasons {
                assert_eq!(classify_hold(reason), kind, "{reason}");
            }
        }
    }
}
