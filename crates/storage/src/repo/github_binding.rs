use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::StorageError;
use crate::github_binding::{GithubBindingRow, GithubExpect, GithubObserveOutcome, ObservedGithub};
use crate::lenient::Skipped;
use crate::repo::{github_candidates, github_notices};

/// The fingerprint of a binding whose removal was observed.
const REMOVED: &str = "removed";

macro_rules! columns {
    () => {
        "binding_key, project_root, intake_thread, generation, config_revision, config_fp, \
         removed"
    };
}

/// The one decoder of a binding row. The constraints of the table are checked again, so a
/// row written around them does not decode either.
fn decode(row: &Row<'_>) -> Result<GithubBindingRow, StorageError> {
    let binding_key: String = row.get(0)?;
    if binding_key.is_empty() {
        return Err(StorageError::OutOfRange("github binding key"));
    }
    let issued = |index: usize, what: &'static str| -> Result<u64, StorageError> {
        u64::try_from(row.get::<_, i64>(index)?)
            .ok()
            .filter(|value| *value > 0)
            .ok_or(StorageError::OutOfRange(what))
    };
    Ok(GithubBindingRow {
        binding_key,
        project_root: row.get(1)?,
        intake_thread: row.get(2)?,
        generation: issued(3, "github binding generation")?,
        config_revision: issued(4, "github binding revision")?,
        config_fp: row.get(5)?,
        removed: match row.get::<_, i64>(6)? {
            0 => false,
            1 => true,
            _ => return Err(StorageError::OutOfRange("github binding removal flag")),
        },
    })
}

pub(crate) fn row_of(
    conn: &Connection,
    key: &str,
) -> Result<Option<GithubBindingRow>, StorageError> {
    conn.query_row(
        concat!(
            "SELECT ",
            columns!(),
            " FROM github_binding_state WHERE binding_key = ?1"
        ),
        [key],
        |row| Ok(decode(row)),
    )
    .optional()?
    .transpose()
}

pub(crate) fn thread_bound(conn: &Connection, thread: &str) -> Result<bool, StorageError> {
    let mut statement = conn.prepare_cached(concat!(
        "SELECT ",
        columns!(),
        " FROM github_binding_state WHERE intake_thread = ?1"
    ))?;
    let mut rows = statement.query([thread])?;
    let mut bound = false;
    // Every row of the thread is decoded: one that cannot be read fails the answer.
    while let Some(row) = rows.next()? {
        let stored = decode(row)?;
        bound |= !stored.removed;
    }
    Ok(bound)
}

pub(crate) fn expect_current(
    conn: &Connection,
    expect: &GithubExpect,
) -> Result<bool, StorageError> {
    match row_of(conn, &expect.binding_key) {
        Ok(stored) => Ok(stored.is_some_and(|row| {
            !row.removed
                && row.generation == expect.generation
                && row.config_revision == expect.config_revision
        })),
        Err(error) if error.is_data_decode_error() => Ok(false),
        Err(error) => Err(error),
    }
}

/// The last generation and revision issued. `None` when they do not decode.
pub(crate) struct Counters {
    generation: u64,
    revision: u64,
}

impl Counters {
    fn read(conn: &Connection) -> Result<Option<Self>, StorageError> {
        let stored = conn
            .query_row(
                "SELECT last_generation, last_revision FROM github_intake_state WHERE id = 1",
                [],
                |row| {
                    let issued = |index| -> rusqlite::Result<Option<u64>> {
                        Ok(u64::try_from(row.get::<_, i64>(index)?).ok())
                    };
                    Ok(issued(0)?.zip(issued(1)?))
                },
            )
            .optional()
            .map_err(StorageError::from);
        match stored {
            Ok(found) => Ok(found.flatten().map(|(generation, revision)| Self {
                generation,
                revision,
            })),
            Err(error) if error.is_data_decode_error() => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn next(last: &mut u64) -> Result<u64, StorageError> {
        *last = last
            .checked_add(1)
            .ok_or(StorageError::OutOfRange("github intake counter"))?;
        Ok(*last)
    }

    fn generation(&mut self) -> Result<u64, StorageError> {
        Self::next(&mut self.generation)
    }

    pub(crate) fn revision(&mut self) -> Result<u64, StorageError> {
        Self::next(&mut self.revision)
    }

    fn write(&self, conn: &Connection) -> Result<(), StorageError> {
        conn.execute(
            "UPDATE github_intake_state SET last_generation = ?1, last_revision = ?2 \
             WHERE id = 1",
            params![self.generation, self.revision],
        )?;
        Ok(())
    }
}

type StoredRows = BTreeMap<String, GithubBindingRow>;

/// The rows that decode, by key, after the ones that do not were deleted; their keys are
/// returned where they can be read.
fn quarantine(conn: &Connection) -> Result<(StoredRows, Vec<Option<String>>), StorageError> {
    let mut statement = conn.prepare(concat!(
        "SELECT ",
        columns!(),
        ", rowid FROM github_binding_state ORDER BY rowid"
    ))?;
    let mut rows = statement.query([])?;
    let mut skipped = Skipped::default();
    let mut stored = StoredRows::new();
    let mut damaged: Vec<(i64, Option<String>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(7)?;
        match skipped.row(decode(row))? {
            Some(binding) => {
                stored.insert(binding.binding_key.clone(), binding);
            }
            None => damaged.push((rowid, row.get(0).ok())),
        }
    }
    drop(rows);
    for (rowid, _) in &damaged {
        conn.execute("DELETE FROM github_binding_state WHERE rowid = ?1", [rowid])?;
    }
    Ok((stored, damaged.into_iter().map(|(_, key)| key).collect()))
}

fn put(conn: &Connection, row: &GithubBindingRow) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO github_binding_state(binding_key, project_root, intake_thread, \
         generation, config_revision, config_fp, removed) VALUES (?1,?2,?3,?4,?5,?6,?7) \
         ON CONFLICT(binding_key) DO UPDATE SET project_root = excluded.project_root, \
         intake_thread = excluded.intake_thread, generation = excluded.generation, \
         config_revision = excluded.config_revision, config_fp = excluded.config_fp, \
         removed = excluded.removed",
        params![
            row.binding_key,
            row.project_root,
            row.intake_thread,
            row.generation,
            row.config_revision,
            row.config_fp,
            row.removed
        ],
    )?;
    Ok(())
}

/// Commits one observation in one immediate transaction.
pub(crate) fn observe(
    conn: &Connection,
    observed: &ObservedGithub,
) -> Result<GithubObserveOutcome, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let Some(mut counters) = Counters::read(&tx)? else {
        return Ok(GithubObserveOutcome::StateUnreadable);
    };
    let (mut rows, quarantined) = quarantine(&tx)?;
    let mut changed = !quarantined.is_empty();

    for seen in &observed.bindings {
        let before = rows.get(&seen.binding_key);
        let after = match (before, &seen.identity) {
            // A binding that was never usable has no row.
            (None, None) => continue,
            (None, Some(identity)) => GithubBindingRow {
                binding_key: seen.binding_key.clone(),
                project_root: identity.project_root.clone(),
                intake_thread: identity.intake_thread.clone(),
                generation: counters.generation()?,
                config_revision: counters.revision()?,
                config_fp: seen.config_fp.clone(),
                removed: false,
            },
            (Some(stored), identity) => {
                let mut row = stored.clone();
                if let Some(identity) = identity
                    && (row.project_root != identity.project_root
                        || row.intake_thread != identity.intake_thread)
                {
                    row.generation = counters.generation()?;
                    row.project_root.clone_from(&identity.project_root);
                    row.intake_thread.clone_from(&identity.intake_thread);
                }
                if row.config_fp != seen.config_fp || row.removed {
                    row.config_revision = counters.revision()?;
                    row.config_fp.clone_from(&seen.config_fp);
                }
                row.removed = false;
                row
            }
        };
        // What was read for an earlier generation is never delivered to the next one.
        if before.is_none_or(|stored| stored.generation != after.generation) {
            changed |= github_notices::drop_binding(&tx, &after.binding_key)? > 0;
            changed |= github_notices::drop_other_generation_inbox(
                &tx,
                &after.binding_key,
                after.generation,
            )? > 0;
        }
        if let Some(repos) = &seen.repos {
            changed |= github_notices::drop_unlisted_repos(&tx, &after.binding_key, repos)? > 0;
        }
        if before != Some(&after) {
            put(&tx, &after)?;
            rows.insert(after.binding_key.clone(), after);
            changed = true;
        }
    }

    if observed.enumerable {
        let listed: BTreeSet<&str> = observed
            .bindings
            .iter()
            .map(|seen| seen.binding_key.as_str())
            .collect();
        for row in rows
            .values_mut()
            .filter(|row| !row.removed && !listed.contains(row.binding_key.as_str()))
        {
            row.removed = true;
            row.config_fp = REMOVED.into();
            row.config_revision = counters.revision()?;
            put(&tx, row)?;
            github_notices::drop_binding(&tx, &row.binding_key)?;
            changed = true;
        }
    }

    // After the removals are recorded and before the counters are saved: a replaced route
    // draws a revision.
    let routes = github_candidates::apply_routes_in(&tx, &observed.bindings, &rows, &mut counters)?;
    changed |= routes.changed;

    if changed {
        counters.write(&tx)?;
    }
    tx.commit()?;
    Ok(GithubObserveOutcome::Committed {
        rows: rows.into_values().collect(),
        quarantined,
        changed,
        diagnostics: routes.diagnostics,
    })
}
