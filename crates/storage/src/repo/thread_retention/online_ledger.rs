//! Budgeted usage-ledger reads of the online closure.
//!
//! The ledger holds one row per provider request, so a run with a long history has
//! thousands of rows with the same parent. The unbudgeted reads (the canonical-thread
//! walk's fallback and the reverse/forward ledger edges) could read all of them for every
//! run. Here every run's parent is resolved by one bounded statement per evaluation
//! (`parent`) and memoized, the children are found with a distinct seek (`children`), and
//! the identifiers read are charged against `side_effect_bytes` by this module's own meter.
//!
//! A `Ledger` lives for one `closure()` call, inside one transaction. The memo is never
//! carried to another evaluation, candidate or transaction.

use super::super::closure::{Expansion, Neighbor, Position, RUN_LEDGER_STEPS, run_neighbor};
use super::{Check, Meter, count_over, held};
use crate::StorageError;
use crate::thread_retention::online::OnlineBudget;
use rusqlite::{Connection, params, types::ValueRef};
use std::collections::HashMap;

/// What the budgeted reads did, for tests that must prove which values SQLite returned and
/// which were copied.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Observed {
    /// SQLite returned an identifier value (`key` is the run asked about).
    Returned { key: String, len: u64 },
    /// A value was copied into Rust, from SQLite or from the memo.
    Cloned { memo: bool, len: u64 },
    /// A memo reuse was refused for its bytes before the value was copied.
    ReuseRefused { len: u64 },
    /// The parent of this run was read from the ledger.
    Resolved(String),
    /// The canonical-thread walk of this run began.
    Walk(String),
}

#[cfg(test)]
thread_local! {
    pub(super) static OBSERVED: std::cell::RefCell<Vec<Observed>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
macro_rules! observe {
    ($event:expr) => {
        OBSERVED.with(|log| log.borrow_mut().push($event))
    };
}
#[cfg(not(test))]
macro_rules! observe {
    ($event:expr) => {};
}

pub(super) type Sink<'a> = dyn FnMut(Neighbor) -> Result<bool, StorageError> + 'a;

/// Resolves a run's ledger parent from at most the budget's remaining rows:
/// one more than the remaining rows is read, so an excess is seen without scanning on.
/// The value is fetched only when it fits in what is left of the byte budget when the
/// statement starts (a longer identifier is never returned by SQLite).
pub(super) const PARENT_SQL: &str = "SELECT octet_length(parent_run_id), \
     CASE WHEN octet_length(parent_run_id) <= ?3 THEN parent_run_id END \
     FROM usage_requests INDEXED BY idx_usage_requests_run \
     WHERE run_id = ?1 LIMIT ?2";
/// The next distinct child of a ledger parent (first one, then the ones after `?2`).
pub(super) const FIRST_CHILD_SQL: &str = "SELECT octet_length(run_id), \
     CASE WHEN octet_length(run_id) <= ?3 THEN run_id END \
     FROM usage_requests INDEXED BY idx_usage_requests_parent_run \
     WHERE parent_run_id = ?1 AND run_id IS NOT NULL ORDER BY run_id LIMIT 1";
pub(super) const NEXT_CHILD_SQL: &str = "SELECT octet_length(run_id), \
     CASE WHEN octet_length(run_id) <= ?3 THEN run_id END \
     FROM usage_requests INDEXED BY idx_usage_requests_parent_run \
     WHERE parent_run_id = ?1 AND run_id > ?2 ORDER BY run_id LIMIT 1";
/// A run a lane owns (as its root or as a thread's run) is not part of a family through
/// the ledger.
const LANE_SQL: &str = "SELECT EXISTS(SELECT 1 FROM lanes WHERE root_run_id = ?1) \
     OR EXISTS(SELECT 1 FROM thread_runs tr JOIN lanes l ON l.thread_id = tr.thread_id \
     WHERE tr.run_id = ?1)";

pub(super) struct Ledger {
    limit_rows: u64,
    limit_bytes: u64,
    rows: u64,
    bytes: u64,
    /// Accepted parents only; `None` is a run that has no ledger parent.
    parents: HashMap<String, Option<String>>,
    lanes: HashMap<String, bool>,
}

fn bytes_over<T>(limit: u64, used: u64, key: &'static str, support: &Meter<'_>) -> Check<T> {
    count_over(
        "SideEffectByteBudget",
        ("usage_requests", key),
        (limit, used),
        None,
        support.tally(),
    )
}

fn sql_limit(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl Ledger {
    pub(super) fn new(budget: &OnlineBudget) -> Self {
        Self {
            limit_rows: budget.ledger_scan_rows,
            limit_bytes: budget.side_effect_bytes,
            rows: 0,
            bytes: 0,
            parents: HashMap::new(),
            lanes: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn note_walk(run: &str) {
        observe!(Observed::Walk(run.to_owned()));
    }

    fn remaining_bytes(&self) -> u64 {
        self.limit_bytes.saturating_sub(self.bytes)
    }

    /// The ledger parent of `run`: `None` if no row has one, a hold if the rows name more
    /// than one parent or a budget is spent. Each run reads the ledger once.
    pub(super) fn parent(
        &mut self,
        conn: &Connection,
        support: &mut Meter<'_>,
        run: &str,
    ) -> Check<Option<String>> {
        if let Some(known) = self.parents.get(run) {
            let Some(parent) = known else {
                return Ok(None);
            };
            let len = parent.len() as u64;
            let used = self.bytes.saturating_add(len);
            if used > self.limit_bytes {
                observe!(Observed::ReuseRefused { len });
                return bytes_over(self.limit_bytes, used, "parent_run_id", support);
            }
            self.bytes = used;
            observe!(Observed::Cloned { memo: true, len });
            return Ok(Some(parent.clone()));
        }
        observe!(Observed::Resolved(run.to_owned()));
        let allowed_rows = self.limit_rows.saturating_sub(self.rows).saturating_add(1);
        let remaining = self.remaining_bytes();
        let mut statement = conn.prepare_cached(PARENT_SQL)?;
        let mut rows =
            statement.query(params![run, sql_limit(allowed_rows), sql_limit(remaining)])?;
        let mut first: Option<String> = None;
        while let Some(row) = rows.next()? {
            self.rows += 1;
            *support
                .tally
                .entry(("usage_requests", "run_id"))
                .or_default() += 1;
            if self.rows > self.limit_rows {
                return count_over(
                    "LedgerScanBudget",
                    ("usage_requests", "run_id"),
                    (self.limit_rows, self.rows),
                    None,
                    support.tally(),
                );
            }
            let Some(len) = row.get::<_, Option<i64>>(0)? else {
                continue;
            };
            let len = u64::try_from(len).unwrap_or(u64::MAX);
            let used = self.bytes.saturating_add(len);
            let value = row.get_ref(1)?;
            let text = match value {
                ValueRef::Null => {
                    return bytes_over(self.limit_bytes, used, "parent_run_id", support);
                }
                ValueRef::Text(_) => value.as_str().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(1, value.data_type(), Box::new(error))
                })?,
                other => {
                    return Err(rusqlite::Error::InvalidColumnType(
                        1,
                        "parent_run_id".into(),
                        other.data_type(),
                    )
                    .into());
                }
            };
            observe!(Observed::Returned {
                key: run.to_owned(),
                len
            });
            if used > self.limit_bytes {
                return bytes_over(self.limit_bytes, used, "parent_run_id", support);
            }
            self.bytes = used;
            match &first {
                None => {
                    observe!(Observed::Cloned { memo: false, len });
                    first = Some(text.to_owned());
                }
                Some(known) if known != text => return held("LedgerParentAmbiguous"),
                Some(_) => {}
            }
        }
        drop(rows);
        self.parents.insert(run.to_owned(), first.clone());
        Ok(first)
    }

    /// Whether a lane owns `run`. Executing the statement is charged to the edge budget.
    fn is_lane(&mut self, conn: &Connection, run: &str, edges: &mut u64) -> Check<bool> {
        if let Some(lane) = self.lanes.get(run) {
            return Ok(*lane);
        }
        *edges += 1;
        let lane: bool = conn
            .prepare_cached(LANE_SQL)?
            .query_row([run], |row| row.get(0))?;
        self.lanes.insert(run.to_owned(), lane);
        Ok(lane)
    }

    /// Whether `run`'s ledger parent is an edge of its family (the run is not a lane's).
    pub(super) fn parent_edge(
        &mut self,
        conn: &Connection,
        support: &mut Meter<'_>,
        run: &str,
        edges: &mut u64,
    ) -> Check<Option<String>> {
        if self.is_lane(conn, run, edges)? {
            return Ok(None);
        }
        self.parent(conn, support, run)
    }

    /// Every distinct run the ledger names `parent` as the parent of, except a lane's.
    /// One statement per child found (and one that finds none), each charged to the edges.
    pub(super) fn children(
        &mut self,
        conn: &Connection,
        support: &mut Meter<'_>,
        parent: &str,
        edges: &mut u64,
        max_edges: u64,
        sink: &mut Sink<'_>,
    ) -> Check<Expansion> {
        let mut after: Option<String> = None;
        loop {
            if *edges >= max_edges {
                return Ok(Expansion::Budget(Position {
                    step: u32::try_from(RUN_LEDGER_STEPS.start).unwrap_or(u32::MAX),
                    after: 0,
                }));
            }
            *edges += 1;
            *support
                .tally
                .entry(("usage_requests", "parent_run_id"))
                .or_default() += 1;
            let remaining = sql_limit(self.remaining_bytes());
            let child = {
                let mut statement = conn.prepare_cached(if after.is_some() {
                    NEXT_CHILD_SQL
                } else {
                    FIRST_CHILD_SQL
                })?;
                let mut rows = match &after {
                    Some(after) => statement.query(params![parent, after, remaining])?,
                    None => statement.query(params![parent, None::<String>, remaining])?,
                };
                let Some(row) = rows.next()? else {
                    return Ok(Expansion::Done);
                };
                let len = row.get::<_, Option<i64>>(0)?.unwrap_or(0);
                let len = u64::try_from(len).unwrap_or(u64::MAX);
                let used = self.bytes.saturating_add(len);
                let value = row.get_ref(1)?;
                let text = match value {
                    ValueRef::Null => return bytes_over(self.limit_bytes, used, "run_id", support),
                    ValueRef::Text(_) => value.as_str().map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            value.data_type(),
                            Box::new(error),
                        )
                    })?,
                    other => {
                        return Err(rusqlite::Error::InvalidColumnType(
                            1,
                            "run_id".into(),
                            other.data_type(),
                        )
                        .into());
                    }
                };
                observe!(Observed::Returned {
                    key: parent.to_owned(),
                    len
                });
                if used > self.limit_bytes {
                    return bytes_over(self.limit_bytes, used, "run_id", support);
                }
                self.bytes = used;
                observe!(Observed::Cloned { memo: false, len });
                text.to_owned()
            };
            if !self.is_lane(conn, &child, edges)? && !sink(run_neighbor(conn, child.clone())?)? {
                return Ok(Expansion::Stopped);
            }
            after = Some(child);
        }
    }
}
