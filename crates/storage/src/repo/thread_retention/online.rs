//! Online retention: one seed, no staging/merging, no history estimate or owners.db.
//! Both preflight and confirmation call check() on their own consistent snapshot.
use super::closure::{
    Expansion, Neighbor, NodeKind, Position, RUN_LEDGER_STEPS, THREAD_UP_STEPS, expand_node,
    expand_node_range, run_neighbor, walk_neighbor,
};
use crate::repo::threads::canonical_thread_via;
use crate::thread_retention::{
    ConfirmedFamily, LegacyArchivedPolicy, NANOS_PER_DAY, RetentionInput, SidebarThread,
    ThreadRetentionPolicy,
    decision::{self, DecisionBudget, DecisionStats, FamilyMember, Verdict},
    online::{CommitFence, OnlineBudget, OnlineClosure, OnlineOutcome, OnlineRequest},
};
use crate::{Database, StorageError};
use online_ledger::{Ledger, Sink};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[path = "online_ledger.rs"]
mod online_ledger;

#[cfg(test)]
#[path = "online_tests.rs"]
mod tests;

type Check<T> = Result<T, Error>;
enum Error {
    Hold(&'static str),
    /// A budget ran out. The outcome is the same hold as `Hold`; the details are logged.
    Over(Box<Over>),
    Storage(StorageError),
}
/// Where a budget was exceeded, for one diagnostic line. It never changes the outcome.
struct Over {
    reason: &'static str,
    table: &'static str,
    key: &'static str,
    measure: Measure,
    /// Rows the meter had counted per table and key when the budget ran out.
    tally: Vec<(&'static str, &'static str, u64)>,
}
enum Measure {
    /// One limit and the value that exceeded it.
    Count {
        limit: u64,
        used: u64,
        step: Option<u32>,
    },
    /// The decision's own limits and what it had read; it has no single limit.
    Decision {
        budget: DecisionBudget,
        stats: DecisionStats,
    },
}
impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Storage(e.into())
    }
}
fn held<T>(reason: &'static str) -> Check<T> {
    Err(Error::Hold(reason))
}
fn count_over<T>(
    reason: &'static str,
    (table, key): (&'static str, &'static str),
    (limit, used): (u64, u64),
    step: Option<u32>,
    tally: Vec<(&'static str, &'static str, u64)>,
) -> Check<T> {
    Err(Error::Over(Box::new(Over {
        reason,
        table,
        key,
        measure: Measure::Count { limit, used, step },
        tally,
    })))
}
/// One line per exceeded budget: fixed codes, numbers and the thread ID only.
fn log_over(seed: &str, stage: &'static str, over: &Over) {
    let Over {
        reason,
        table,
        key,
        measure,
        tally,
    } = over;
    match measure {
        Measure::Count { limit, used, step } => tracing::info!(
            target: "thread_retention::online",
            thread = seed,
            stage,
            reason,
            table,
            key,
            limit,
            used,
            step = ?step,
            tally = ?tally,
            "online retention budget exceeded"
        ),
        Measure::Decision { budget, stats } => tracing::info!(
            target: "thread_retention::online",
            thread = seed,
            stage,
            reason,
            table,
            key,
            family_entries_limit = budget.family_entries,
            tail_rows_per_run_limit = budget.tail_rows_per_run,
            tail_rows_limit = budget.tail_rows,
            goal_decodes_limit = budget.goal_decodes,
            decode_bytes_limit = budget.decode_bytes,
            statements = stats.statements,
            tail_rows = stats.tail_rows,
            decode_bytes = stats.decode_bytes,
            goal_decodes = stats.goal_decodes,
            tally = ?tally,
            "online retention budget exceeded"
        ),
    }
}

/// Costs matching rows BEFORE filters/joins or trigger writes. LIMIT applies to
/// the indexed key, not to matching rows after an unbounded predicate. Shape
/// probes use octet_length so an oversized body is never fetched just to size it.
struct Meter<'a> {
    conn: &'a Connection,
    budget: OnlineBudget,
    rows: usize,
    bytes: u64,
    shapes: BTreeMap<&'static str, String>,
    tally: BTreeMap<(&'static str, &'static str), u64>,
}
impl<'a> Meter<'a> {
    fn new(conn: &'a Connection, budget: OnlineBudget) -> Self {
        Self {
            conn,
            budget,
            rows: 0,
            bytes: 0,
            shapes: BTreeMap::new(),
            tally: BTreeMap::new(),
        }
    }
    fn tally(&self) -> Vec<(&'static str, &'static str, u64)> {
        self.tally.iter().map(|(&(t, k), &n)| (t, k, n)).collect()
    }
    fn probe(&mut self, table: &'static str, key: &'static str, id: &str) -> Check<()> {
        let shape = if let Some(s) = self.shapes.get(table) {
            s.clone()
        } else {
            let mut s = self.conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let columns = s
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            let shape = columns
                .iter()
                .map(|c| format!("COALESCE(octet_length(\"{c}\"),0)"))
                .collect::<Vec<_>>()
                .join("+");
            self.shapes.insert(table, shape.clone());
            shape
        };
        let mut s = self.conn.prepare_cached(&format!(
            "SELECT 128+{shape} FROM {table} WHERE {key}=?1 LIMIT ?2"
        ))?;
        let remaining = self.budget.side_effect_rows.saturating_sub(self.rows);
        let rows = s.query_map(params![id, remaining.saturating_add(1) as i64], |r| {
            r.get::<_, u64>(0)
        })?;
        for row in rows {
            self.rows += 1;
            self.bytes = self.bytes.saturating_add(row?);
            *self.tally.entry((table, key)).or_default() += 1;
            if self.rows > self.budget.side_effect_rows {
                return count_over(
                    "SideEffectRowBudget",
                    (table, key),
                    (self.budget.side_effect_rows as u64, self.rows as u64),
                    None,
                    self.tally(),
                );
            }
            if self.bytes > self.budget.side_effect_bytes {
                return count_over(
                    "SideEffectByteBudget",
                    (table, key),
                    (self.budget.side_effect_bytes, self.bytes),
                    None,
                    self.tally(),
                );
            }
        }
        Ok(())
    }
}
/// Why the sink of `closure` stopped the expansion of one node.
enum Stop {
    Unresolved,
    Over {
        reason: &'static str,
        key: &'static str,
        limit: u64,
        used: u64,
    },
}
fn closure(conn: &Connection, seed: &str, budget: OnlineBudget) -> Check<OnlineClosure> {
    let deleted: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id=?1)",
        [seed],
        |r| r.get(0),
    )?;
    if deleted {
        return held("ThreadDeleted");
    }
    let mut threads = BTreeSet::from([seed.to_owned()]);
    let mut runs = BTreeSet::new();
    let mut queue = VecDeque::from([(NodeKind::Thread, seed.to_owned())]);
    let mut edges = 0;
    let mut support = Meter::new(conn, budget);
    let mut ledger = Ledger::new(&budget);
    let mut manifests = BTreeSet::new();
    while let Some((kind, id)) = queue.pop_front() {
        // These source sets appear under filters/joins in expand_node. Bounding
        // only the emitted neighbors would not bound the rows SQLite inspected.
        if matches!(kind, NodeKind::Run) {
            for (table, key) in [
                ("recovery_members", "run_id"),
                ("threads", "root_run_id"),
                ("threads", "escalation_source_run_id"),
            ] {
                support.probe(table, key, &id)?;
            }
            // Bound the IN-subquery's complete target set before its ORDER BY.
            // LIMIT on emitted neighbors alone cannot bound a sorting query.
            let mut s = conn.prepare_cached(
                "SELECT manifest_id FROM recovery_members WHERE run_id=?1 LIMIT ?2",
            )?;
            let ids = s
                .query_map(
                    params![id, budget.side_effect_rows.saturating_add(1) as i64],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            for manifest in ids {
                if manifests.insert(manifest.clone()) {
                    support.probe("recovery_members", "manifest_id", &manifest)?;
                }
            }
        }
        let mut hold: Option<Stop> = None;
        let mut sink = |neighbor: Neighbor| -> Result<bool, StorageError> {
            {
                let (kind, id, inserted) = match neighbor {
                    Neighbor::Gone(_) => {
                        hold = Some(Stop::Unresolved);
                        return Ok(false);
                    }
                    Neighbor::Thread(id) => (NodeKind::Thread, id.clone(), threads.insert(id)),
                    Neighbor::Run(id) => (NodeKind::Run, id.clone(), runs.insert(id)),
                };
                if threads.len() + runs.len() > budget.members.min(1_024) {
                    hold = Some(Stop::Over {
                        reason: "ClosureMemberBudget",
                        key: "members",
                        limit: budget.members.min(1_024) as u64,
                        used: (threads.len() + runs.len()) as u64,
                    });
                    return Ok(false);
                }
                if id.len() as u64 > budget.side_effect_bytes {
                    hold = Some(Stop::Over {
                        reason: "SideEffectByteBudget",
                        key: "member_id",
                        limit: budget.side_effect_bytes,
                        used: id.len() as u64,
                    });
                    return Ok(false);
                }
                if inserted {
                    queue.push_back((kind, id));
                }
                Ok(true)
            }
        };
        let outcome = match kind {
            NodeKind::Thread => expand_node(
                conn,
                kind,
                &id,
                Position::default(),
                &mut edges,
                budget.edges,
                &mut sink,
            )?,
            NodeKind::Run => expand_run(
                conn,
                &id,
                &mut edges,
                budget.edges,
                &mut ledger,
                &mut support,
                &mut sink,
            )?,
        };
        match hold {
            Some(Stop::Unresolved) => return held("FamilyUnresolved"),
            Some(Stop::Over {
                reason,
                key,
                limit,
                used,
            }) => {
                return count_over(
                    reason,
                    ("closure", key),
                    (limit, used),
                    None,
                    support.tally(),
                );
            }
            None => {}
        }
        if let Expansion::Budget(position) = outcome {
            let table = match kind {
                NodeKind::Thread => "thread",
                NodeKind::Run => "run",
            };
            return count_over(
                "ClosureEdgeBudget",
                (table, "edges"),
                (budget.edges, edges),
                Some(position.step),
                support.tally(),
            );
        }
    }
    Ok(OnlineClosure {
        threads: threads.into_iter().collect(),
        runs: runs.into_iter().collect(),
    })
}

/// A run's relations in the order of `RUN_STEPS`, with the canonical-thread walk and the
/// usage-ledger steps resolved by the budgeted `Ledger` instead of unbounded statements.
fn expand_run(
    conn: &Connection,
    id: &str,
    edges: &mut u64,
    max_edges: u64,
    ledger: &mut Ledger,
    support: &mut Meter<'_>,
    sink: &mut Sink<'_>,
) -> Check<Expansion> {
    if *edges >= max_edges {
        return Ok(Expansion::Budget(Position::default()));
    }
    #[cfg(test)]
    Ledger::note_walk(id);
    let mut links = 0;
    let resolved = canonical_thread_via(conn, id, &mut links, &mut |run| {
        ledger.parent(conn, support, run)
    })?;
    *edges += links.max(1);
    if let Some(neighbor) = walk_neighbor(conn, id, resolved)?
        && !sink(neighbor)?
    {
        return Ok(Expansion::Stopped);
    }
    let before_ledger = Position { step: 1, after: 0 };
    let outcome = expand_node_range(
        conn,
        NodeKind::Run,
        id,
        before_ledger,
        RUN_LEDGER_STEPS.start,
        edges,
        max_edges,
        sink,
    )?;
    if outcome != Expansion::Done {
        return Ok(outcome);
    }
    let outcome = ledger.children(conn, support, id, edges, max_edges, sink)?;
    if outcome != Expansion::Done {
        return Ok(outcome);
    }
    if *edges >= max_edges {
        return Ok(Expansion::Budget(Position {
            step: u32::try_from(RUN_LEDGER_STEPS.end - 1).unwrap_or(u32::MAX),
            after: 0,
        }));
    }
    *edges += 1;
    if let Some(parent) = ledger.parent_edge(conn, support, id, edges)?
        && !sink(run_neighbor(conn, parent)?)?
    {
        return Ok(Expansion::Stopped);
    }
    let after_ledger = Position {
        step: u32::try_from(RUN_LEDGER_STEPS.end).unwrap_or(u32::MAX),
        after: 0,
    };
    Ok(expand_node_range(
        conn,
        NodeKind::Run,
        id,
        after_ledger,
        usize::MAX,
        edges,
        max_edges,
        sink,
    )?)
}

/// Why the sidebar's effective state of one thread protects it from deletion now, in the
/// order `check()` applies. `age` and `cutoff` are the retention period and `now - age`.
fn sidebar_hold(
    t: &SidebarThread,
    legacy: LegacyArchivedPolicy,
    now_ns: i64,
    age: i64,
    cutoff: i64,
) -> Option<&'static str> {
    if t.pinned {
        return Some("Pinned");
    }
    if !t.archived {
        return Some("MemberNotArchived");
    }
    let not_due = match t.archived_at_s {
        Some(at) => {
            at < 0
                || at
                    .checked_mul(1_000_000_000)
                    .and_then(|ns| ns.checked_add(age))
                    .is_none_or(|due| now_ns < due)
        }
        None => {
            legacy == LegacyArchivedPolicy::ByLastActivity
                && t.updated_at_s
                    .checked_mul(1_000_000_000)
                    .is_none_or(|ns| ns > cutoff)
        }
    };
    not_due.then_some("MemberNotDue")
}

/// Holds a candidate whose family is already protected, before `closure` walks it all.
///
/// It follows only two relations of `closure` itself upward from the seed: the lineage
/// parent and the managing lead (`THREAD_UP_STEPS`), so every thread it reaches is a
/// member of the seed's closure. When one of them is protected by the sidebar it holds
/// with the reason `check()` would give that thread; this only changes the reason and the
/// work done, never what may be deleted. Whatever it cannot judge (a deleted or
/// unresolvable neighbor, an oversized ID, or a limit) it leaves to `closure`.
fn screen(
    conn: &Connection,
    seed: &str,
    budget: OnlineBudget,
    input: &RetentionInput,
    policy: ThreadRetentionPolicy,
) -> Check<()> {
    if policy.archived_delete_after_days == 0 {
        return Ok(());
    }
    let Some(age) = i64::from(policy.archived_delete_after_days).checked_mul(NANOS_PER_DAY) else {
        return Ok(());
    };
    let Some(cutoff) = input.now_ns.checked_sub(age) else {
        return Ok(());
    };
    let limit = budget.members.min(1_024);
    if limit == 0 || seed.len() as u64 > budget.side_effect_bytes {
        return Ok(());
    }
    let deleted: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id=?1)",
        [seed],
        |r| r.get(0),
    )?;
    if deleted {
        return Ok(());
    }
    let sidebar: BTreeMap<_, _> = input
        .threads
        .iter()
        .map(|t| (t.thread_id.as_str(), t))
        .collect();
    let mut seen = BTreeSet::from([seed.to_owned()]);
    let mut queue = VecDeque::from([seed.to_owned()]);
    let mut edges = 0;
    while let Some(id) = queue.pop_front() {
        if let Some(reason) = sidebar
            .get(id.as_str())
            .and_then(|t| sidebar_hold(t, policy.legacy, input.now_ns, age, cutoff))
        {
            return held(reason);
        }
        for steps in THREAD_UP_STEPS {
            let mut stop = false;
            let mut sink = |neighbor: Neighbor| -> Result<bool, StorageError> {
                match neighbor {
                    Neighbor::Gone(_) => {}
                    Neighbor::Run(r) => {
                        if r.len() as u64 <= budget.side_effect_bytes {
                            return Ok(true);
                        }
                    }
                    Neighbor::Thread(t) => {
                        if t.len() as u64 <= budget.side_effect_bytes
                            && (seen.contains(&t) || seen.len() < limit)
                        {
                            if seen.insert(t.clone()) {
                                queue.push_back(t);
                            }
                            return Ok(true);
                        }
                    }
                }
                stop = true;
                Ok(false)
            };
            let start = Position {
                step: u32::try_from(steps.start).unwrap_or(u32::MAX),
                after: 0,
            };
            let outcome = expand_node_range(
                conn,
                NodeKind::Thread,
                &id,
                start,
                steps.end,
                &mut edges,
                budget.edges,
                &mut sink,
            )?;
            if stop || outcome != Expansion::Done {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// The closure discovery can be run before taking the host's canonical snapshot.
impl Database {
    /// [`Self::retention_online_closure`] after a [`screen`] of the family's protection.
    pub fn retention_online_screened_closure(
        &self,
        seed: &str,
        budget: OnlineBudget,
        input: &RetentionInput,
        policy: ThreadRetentionPolicy,
    ) -> Result<OnlineOutcome, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        result(
            screen(&tx, seed, budget, input, policy)
                .and_then(|()| closure(&tx, seed, budget))
                .map(OnlineOutcome::Ready),
            seed,
            "closure",
        )
    }
    pub fn retention_online_closure(
        &self,
        seed: &str,
        budget: OnlineBudget,
    ) -> Result<OnlineOutcome, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        result(
            closure(&tx, seed, budget).map(OnlineOutcome::Ready),
            seed,
            "closure",
        )
    }
    /// Read-only common preflight. The owner checks authority and durable root
    /// binding before calling, and never treats this answer as commit permission.
    pub fn retention_online_prepare(
        &self,
        request: &OnlineRequest,
        budget: OnlineBudget,
    ) -> Result<OnlineOutcome, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        result(
            check(&tx, request, budget).map(|(c, _)| OnlineOutcome::Ready(c)),
            &request.seed,
            "prepare",
        )
    }
}
fn result(
    r: Check<OnlineOutcome>,
    seed: &str,
    stage: &'static str,
) -> Result<OnlineOutcome, StorageError> {
    match r {
        Ok(o) => Ok(o),
        Err(Error::Hold(h)) => Ok(OnlineOutcome::Hold(h)),
        Err(Error::Over(over)) => {
            log_over(seed, stage, &over);
            Ok(OnlineOutcome::Hold(over.reason))
        }
        Err(Error::Storage(e)) => Err(e),
    }
}
fn check(
    conn: &Connection,
    request: &OnlineRequest,
    budget: OnlineBudget,
) -> Check<(OnlineClosure, Vec<String>)> {
    let OnlineRequest {
        db_identity,
        seed,
        expected,
        input,
        policy,
        binding,
    } = request;
    let actual_db_id: Option<String> = conn
        .query_row(
            "SELECT db_id FROM retention_identity WHERE id=1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if actual_db_id.as_deref() != Some(db_identity.as_str()) {
        return held("DatabaseIdentityMismatch");
    }
    if policy.archived_delete_after_days == 0 {
        return held("DeletionDisabled");
    }
    if crate::migrations::backfill::backfill_pending(conn)? {
        return held("HeaderBackfillPending");
    }
    let bound = super::binding(conn)?.is_some_and(|b| {
        b.ownership_root == binding.ownership_root && b.sidebar_path == binding.sidebar_path
    });
    if !bound
        || input.ownership_root != binding.ownership_root
        || input.sidebar_path != binding.sidebar_path
    {
        return held("BindingMismatch");
    }
    let actual = closure(conn, seed, budget)?;
    if actual != *expected {
        return held("ClosureChanged");
    }
    let Some(age) = i64::from(policy.archived_delete_after_days).checked_mul(NANOS_PER_DAY) else {
        return held("InvalidDeadline");
    };
    let Some(cutoff) = input.now_ns.checked_sub(age) else {
        return held("InvalidDeadline");
    };
    let sidebar: BTreeMap<_, _> = input
        .threads
        .iter()
        .map(|t| (t.thread_id.as_str(), t))
        .collect();
    let mut family = Vec::new();
    let mut meter = Meter::new(conn, budget);
    let pending_projection: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM lanes INDEXED BY lane_management_projection_pending WHERE management_revision>1 AND management_projection_revision<management_revision)", [], |r| r.get(0))?;
    if pending_projection || super::candidates::close_projection_pending(conn, &actual.threads)? {
        return held("MembershipProjectionPending");
    }
    for id in &actual.threads {
        if crate::repo::reminders::has_undelivered(conn, id)? {
            return held("UndeliveredReminder");
        }
        let Some(t) = sidebar.get(id.as_str()) else {
            return held("SidebarMemberMissing");
        };
        if let Some(reason) = sidebar_hold(t, policy.legacy, input.now_ns, age, cutoff) {
            return held(reason);
        }
        let Some(created_ns) = t.created_at_s.checked_mul(1_000_000_000) else {
            return held("InvalidDeadline");
        };
        family.push(FamilyMember {
            thread_id: id.clone(),
            created_ns,
            runs: vec![],
        });
        for (table, key) in [
            ("threads", "thread_id"),
            ("thread_runs", "thread_id"),
            ("pr_auto_fix_state", "destination_thread_id"),
            ("pr_notices", "destination_thread_id"),
            ("lane_recovery_episodes", "destination_thread_id"),
        ] {
            meter.probe(table, key, id)?;
        }
    }
    let mut tasks = BTreeSet::new();
    for run in &actual.runs {
        for table in [
            "restart_expected_members",
            "recovery_claim_members",
            "user_question_links",
            "user_questions",
        ] {
            meter.probe(table, "run_id", run)?;
        }
        let restart: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM restart_expected_members m JOIN restart_transactions t USING(restart_id) WHERE m.run_id=?1 AND t.phase!='completed')", [run], |r| r.get(0))?;
        if restart {
            return held("RestartEvidence");
        }
        let prepared: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM recovery_claim_members m JOIN recovery_claims c USING(claim_id) WHERE m.run_id=?1 AND c.state='prepared')", [run], |r| r.get(0))?;
        if prepared {
            return held("PreparedRecoveryClaim");
        }
        for (table, key) in [
            ("thread_runs", "run_id"),
            ("lane_handoffs", "source_run_id"),
            ("lane_recovery_episodes", "saved_root_run_id"),
        ] {
            meter.probe(table, key, run)?;
        }
        let mut s = conn.prepare_cached("SELECT id FROM tasks WHERE parent_run_id=?1 LIMIT ?2")?;
        let rows = s.query_map(
            params![
                run,
                budget.tasks.saturating_sub(tasks.len()).saturating_add(1) as i64
            ],
            |r| r.get::<_, String>(0),
        )?;
        for id in rows {
            let id = id?;
            meter.bytes = meter.bytes.saturating_add(id.len() as u64 + 128);
            tasks.insert(id);
            meter.rows += 1;
            *meter.tally.entry(("tasks", "parent_run_id")).or_default() += 1;
            if meter.rows > budget.side_effect_rows {
                return count_over(
                    "SideEffectRowBudget",
                    ("tasks", "parent_run_id"),
                    (budget.side_effect_rows as u64, meter.rows as u64),
                    None,
                    meter.tally(),
                );
            }
            if tasks.len() > budget.tasks {
                return count_over(
                    "TaskBudget",
                    ("tasks", "parent_run_id"),
                    (budget.tasks as u64, tasks.len() as u64),
                    None,
                    meter.tally(),
                );
            }
            if meter.bytes > budget.side_effect_bytes {
                return count_over(
                    "SideEffectByteBudget",
                    ("tasks", "parent_run_id"),
                    (budget.side_effect_bytes, meter.bytes),
                    None,
                    meter.tally(),
                );
            }
        }
    }
    meter.rows = meter
        .rows
        .saturating_add(actual.threads.len() * 2 + actual.runs.len() + 1);
    if meter.rows > budget.side_effect_rows {
        return count_over(
            "SideEffectRowBudget",
            ("tombstones", "estimate"),
            (budget.side_effect_rows as u64, meter.rows as u64),
            None,
            meter.tally(),
        );
    }
    let Some(first) = family.first_mut() else {
        return held("FamilyUnresolved");
    };
    // Plan C consumes the union, not a second run→thread graph.
    first.runs = actual.runs.clone();
    let decision_budget = DecisionBudget::default();
    let decision = decision::decide_on_connection(conn, &family, cutoff, &decision_budget)?;
    if let Verdict::Hold(reason) = decision.verdict {
        let reason = reason.reason();
        if reason.ends_with("Budget") {
            return Err(Error::Over(Box::new(Over {
                reason,
                table: "decision",
                key: reason,
                measure: Measure::Decision {
                    budget: decision_budget,
                    stats: decision.stats,
                },
                tally: meter.tally(),
            })));
        }
        return held(reason);
    }
    Ok((actual, tasks.into_iter().collect()))
}
pub(crate) fn confirm(
    conn: &Connection,
    request: &OnlineRequest,
    budget: OnlineBudget,
    fence: &dyn CommitFence,
) -> Result<OnlineOutcome, StorageError> {
    // The first read is after taking the write lock. The queue wait is never sealed.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let (actual, tasks) = match check(&tx, request, budget) {
        Ok(v) => v,
        Err(Error::Hold(h)) => return Ok(OnlineOutcome::Hold(h)),
        Err(Error::Over(over)) => {
            log_over(&request.seed, "confirm", &over);
            return Ok(OnlineOutcome::Hold(over.reason));
        }
        Err(Error::Storage(e)) => return Err(e),
    };
    let Some(mut seal) = fence.try_seal() else {
        return Ok(OnlineOutcome::Hold("AdmissionChanged"));
    };
    let family_key = request.seed.clone();
    super::confirm::write_tombstones(
        &tx,
        &family_key,
        &actual.threads,
        &actual.runs,
        &tasks,
        request.input.now_ns,
        0,
    )?;
    let confirmed = ConfirmedFamily {
        family_key,
        threads: actual.threads,
        runs: actual.runs,
        tasks,
        estimate_bytes: 0,
    };
    tx.commit()?;
    seal.publish(&confirmed);
    // publish precedes Drop even if the caller/receiver disappeared.
    drop(seal);
    Ok(OnlineOutcome::Confirmed(confirmed))
}
