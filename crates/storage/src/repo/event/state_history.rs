//! The state transitions of a run, read for the wall time a usage query adds up.
//!
//! Only `AgentRunStateChanged` rows of the asked runs are read, through the partial index
//! of migration v93, and only their phases and times leave this module. A row that has not
//! been converted yet (`subkind IS NULL`, before the event backfill reaches it) cannot be
//! told from a transition of another run, so the reader marks where such a row lies
//! between two transitions of a run instead of guessing what it was.

use event_bus::{AgentRunPhase, EventKind, LifecycleEvent};
use rusqlite::{Connection, params};

use super::deferred::deferred_row;
use super::select::has_unbackfilled;
use crate::StorageError;
use crate::thread_retention::TombstoneSet;

/// The transitions of one run, in id order, from one query plan the tests pin down: a search
/// of the partial index by `run_id`, with the payload read for these rows alone.
pub(crate) const TRANSITIONS_SQL: &str = "SELECT id, session_id, schema_version, monotonic_ns, \
     wall_clock_ns, kind, payload, body_format, subkind, run_id \
     FROM events INDEXED BY idx_events_state_changed_by_run \
     WHERE run_id = ?1 AND kind = 'Lifecycle' AND subkind = 'AgentRunStateChanged' \
     ORDER BY id";
const UNCONVERTED_BETWEEN_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM events WHERE subkind IS NULL AND id > ?1 AND id < ?2)";
const UNCONVERTED_AFTER_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM events WHERE subkind IS NULL AND id > ?1)";

const WALL_CLOCK_COLUMN: usize = 4;

/// One recorded change of a run's phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateTransition {
    /// The event id, which orders the transitions of a run.
    pub id: i64,
    /// When the event was recorded, in Unix nanoseconds.
    pub wall_clock_ns: i64,
    pub from: AgentRunPhase,
    pub to: AgentRunPhase,
    /// A row not yet converted lies between the previous transition of the run and this one,
    /// so what happened in between is unknown.
    pub gap_before: bool,
}

/// The transitions of one run that is not deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStateHistory {
    pub run_id: String,
    pub transitions: Vec<StateTransition>,
    /// A row not yet converted lies after the last transition (or after the start of the log
    /// when there is none), so a phase the last transition began may have ended unseen.
    pub gap_after: bool,
}

/// The state history of each of `run_ids` that is not deleted, in the order given.
///
/// Call it inside one read snapshot together with whatever decides which runs to ask for.
///
/// # Errors
/// Fails when a query fails or a transition row of a listed run cannot be read: a damaged
/// row is never skipped, because a skipped one would stretch or shorten an interval.
pub fn state_histories(
    conn: &Connection,
    run_ids: &[String],
) -> Result<Vec<RunStateHistory>, StorageError> {
    let tombstones = TombstoneSet::load(conn)?;
    let unconverted = has_unbackfilled(conn)?;
    let mut statement = conn.prepare_cached(TRANSITIONS_SQL)?;
    let mut histories = Vec::with_capacity(run_ids.len());
    for run_id in run_ids {
        if tombstones.contains_run(run_id) {
            continue;
        }
        let mut transitions = Vec::new();
        let mut rows = statement.query(params![run_id])?;
        while let Some(row) = rows.next()? {
            let event = deferred_row(row).map_err(|reason| {
                StorageError::Serialization(format!(
                    "stored state change of run {run_id} cannot be read: {reason:?}"
                ))
            })?;
            let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { from, to, .. }) =
                event.event.kind
            else {
                return Err(StorageError::Serialization(format!(
                    "stored row {} of run {run_id} is not a state change",
                    event.id
                )));
            };
            transitions.push(StateTransition {
                id: event.id,
                wall_clock_ns: row.get(WALL_CLOCK_COLUMN)?,
                from,
                to,
                gap_before: false,
            });
        }
        let mut gap_after = false;
        super::committed::record_fetched(conn, transitions.len() as u64);
        if unconverted {
            let mut previous: Option<i64> = None;
            for transition in &mut transitions {
                if let Some(previous) = previous {
                    transition.gap_before = unconverted_between(conn, previous, transition.id)?;
                }
                previous = Some(transition.id);
            }
            gap_after = conn.query_row(
                UNCONVERTED_AFTER_SQL,
                params![previous.unwrap_or(0)],
                |row| row.get(0),
            )?;
        }
        histories.push(RunStateHistory {
            run_id: run_id.clone(),
            transitions,
            gap_after,
        });
    }
    Ok(histories)
}

fn unconverted_between(conn: &Connection, after: i64, before: i64) -> Result<bool, StorageError> {
    Ok(
        conn.query_row(UNCONVERTED_BETWEEN_SQL, params![after, before], |row| {
            row.get(0)
        })?,
    )
}

#[cfg(test)]
mod tests;
