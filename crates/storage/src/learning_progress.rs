//! What learning already took from a source root, so that a Boundary (a lane close or a
//! long idle) offers only what changed since the last pass.
//!
//! Progress is metadata: per run the snapshot revision it was observed at and, per message
//! ordinal, the message hash and whether a job took it. Message content is never stored.
//! A message is *observed* when the same run holds the same hash at the same ordinal; a new
//! ordinal, or a changed hash at an old one, is new even when its text repeats earlier text.
use std::collections::HashMap;

use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

use crate::read::learning::{
    INITIAL_MESSAGES_PER_RUN, MAX_BYTES, MAX_RUNS, RunMeta, internal, read_window,
};
use crate::repo::run_messages::{self, corrupt};
use crate::{Database, LearningWindow, StorageError};

pub type MessageHash = [u8; 32];

/// One run's observation: the revision it was read at and every message hash, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressRun {
    pub run_id: String,
    pub snapshot_revision: u64,
    pub hashes: Vec<MessageHash>,
    /// Per ordinal: a job took the message (`false`: observed, left out).
    pub accepted: Vec<bool>,
}

/// New progress for one source root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressWrite {
    pub root: String,
    /// `Some(stored)` is a compare-and-swap on the stored progress revision (`Some(None)`:
    /// no progress yet). `None` merges: a run already stored at an equal or newer revision
    /// is kept, so an admission that did not read the progress cannot lose another's.
    pub expected_revision: Option<Option<u64>>,
    pub runs: Vec<ProgressRun>,
}

/// What a Boundary read found, before any message body was restored for `Unchanged`
/// and `Baseline`.
pub enum BoundaryPlan {
    /// Nothing was added or changed since the last pass.
    Unchanged,
    /// The root continues earlier history that cannot be matched to it. Its current
    /// content is recorded as seen, and learning resumes from what is added later.
    Baseline(ProgressWrite),
    Diff(Box<BoundaryDiff>),
}

pub struct BoundaryDiff {
    /// Only the added or changed messages, selected within the learning input limits.
    pub window: LearningWindow,
    pub progress: ProgressWrite,
    /// Identity of the selected evidence (runs, order and message hashes); it names the
    /// admitted task, so the same selection cannot be admitted twice.
    pub digest: String,
}

struct StoredRun {
    snapshot_revision: u64,
    hashes: Vec<MessageHash>,
}

struct Stored {
    revision: u64,
    runs: HashMap<String, StoredRun>,
}

fn read_stored(conn: &rusqlite::Connection, root: &str) -> Result<Option<Stored>, StorageError> {
    let Some(revision): Option<u64> = conn
        .query_row(
            "SELECT revision FROM learning_progress WHERE source_root = ?1",
            [root],
            |row| row.get(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut runs = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT run_id, snapshot_revision, message_count FROM learning_progress_runs \
         WHERE source_root = ?1",
    )?;
    let mut rows = stmt.query([root])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let count: usize = row.get(2)?;
        runs.insert(
            id,
            (
                row.get::<_, u64>(1)?,
                count,
                Vec::<MessageHash>::with_capacity(count),
            ),
        );
    }
    let mut stmt = conn.prepare_cached(
        "SELECT run_id, ordinal, msg_sha256 FROM learning_progress_messages \
         WHERE source_root = ?1 ORDER BY run_id, ordinal",
    )?;
    let mut rows = stmt.query([root])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let ordinal: usize = row.get(1)?;
        let hash: Vec<u8> = row.get(2)?;
        let entry = runs
            .get_mut(&id)
            .ok_or_else(|| progress_corrupt(root, "message rows without a run row"))?;
        if entry.2.len() != ordinal {
            return Err(progress_corrupt(
                root,
                "message ordinals are not contiguous",
            ));
        }
        entry.2.push(
            hash.try_into()
                .map_err(|_| progress_corrupt(root, "message hash length"))?,
        );
    }
    let mut checked = HashMap::new();
    for (id, (snapshot_revision, count, hashes)) in runs {
        if hashes.len() != count {
            return Err(progress_corrupt(
                root,
                "message count does not match its rows",
            ));
        }
        checked.insert(
            id,
            StoredRun {
                snapshot_revision,
                hashes,
            },
        );
    }
    Ok(Some(Stored {
        revision,
        runs: checked,
    }))
}

fn progress_corrupt(root: &str, what: &str) -> StorageError {
    StorageError::Serialization(format!(
        "learning progress of {root} is inconsistent: {what}"
    ))
}

/// Ordinals of `current` that `observed` does not account for.
///
/// A message is known when the same ordinal held the same hash. One more case is known
/// without position: when the run's history was rebuilt with something inserted in the
/// middle, the observed tail reappears, unchanged and shifted, at the end. It counts only
/// when that tail occurs exactly once, so that appended text which happens to repeat the
/// tail is never mistaken for it.
pub(crate) fn unobserved(observed: &[MessageHash], current: &[MessageHash]) -> Vec<usize> {
    let prefix = observed
        .iter()
        .zip(current)
        .take_while(|(old, new)| old == new)
        .count();
    let tail = &observed[prefix..];
    let shifted_from = (!tail.is_empty() && current.len() >= prefix + tail.len())
        .then(|| {
            let occurrences = (prefix..=current.len() - tail.len())
                .filter(|start| &current[*start..*start + tail.len()] == tail)
                .count();
            let start = current.len() - tail.len();
            (occurrences == 1 && &current[start..] == tail && start > prefix).then_some(start)
        })
        .flatten();
    (0..current.len())
        .filter(|ordinal| {
            let positional = observed.get(*ordinal) == current.get(*ordinal);
            !(positional || shifted_from.is_some_and(|start| *ordinal >= start))
        })
        .collect()
}

/// Whether `writes` still match the stored revisions.
pub(crate) fn matches_stored(
    tx: &Transaction<'_>,
    writes: &[ProgressWrite],
) -> Result<bool, StorageError> {
    for write in writes {
        let Some(expected) = write.expected_revision else {
            continue;
        };
        let stored: Option<u64> = tx
            .query_row(
                "SELECT revision FROM learning_progress WHERE source_root = ?1",
                [&write.root],
                |row| row.get(0),
            )
            .optional()?;
        if stored != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Stores `writes`; the caller has checked [`matches_stored`] in the same transaction.
pub(crate) fn apply(tx: &Transaction<'_>, writes: &[ProgressWrite]) -> Result<(), StorageError> {
    for write in writes {
        let thread: Option<String> = tx
            .query_row(
                "SELECT thread_id FROM thread_runs WHERE run_id = ?1",
                [&write.root],
                |row| row.get(0),
            )
            .optional()?;
        let created = tx.execute(
            "INSERT OR IGNORE INTO learning_progress(source_root, thread_id, revision) \
             VALUES(?1, ?2, 1)",
            params![write.root, thread],
        )? == 1;
        let mut changed = created;
        for run in &write.runs {
            let stored: Option<u64> = tx
                .query_row(
                    "SELECT snapshot_revision FROM learning_progress_runs \
                     WHERE source_root = ?1 AND run_id = ?2",
                    params![write.root, run.run_id],
                    |row| row.get(0),
                )
                .optional()?;
            if write.expected_revision.is_none()
                && stored.is_some_and(|stored| stored >= run.snapshot_revision)
            {
                continue;
            }
            let previous = previous_acceptance(tx, &write.root, &run.run_id)?;
            tx.execute(
                "DELETE FROM learning_progress_messages WHERE source_root = ?1 AND run_id = ?2",
                params![write.root, run.run_id],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO learning_progress_runs \
                 (source_root, run_id, snapshot_revision, message_count) VALUES(?1, ?2, ?3, ?4)",
                params![
                    write.root,
                    run.run_id,
                    run.snapshot_revision,
                    run.hashes.len()
                ],
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO learning_progress_messages \
                 (source_root, run_id, ordinal, msg_sha256, accepted) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (ordinal, hash) in run.hashes.iter().enumerate() {
                let kept = previous
                    .get(ordinal)
                    .is_some_and(|(old, accepted)| old == hash && *accepted);
                let accepted = kept || run.accepted.get(ordinal).copied().unwrap_or(false);
                insert.execute(params![
                    write.root,
                    run.run_id,
                    ordinal,
                    hash.as_slice(),
                    accepted
                ])?;
            }
            changed = true;
        }
        if changed && !created {
            tx.execute(
                "UPDATE learning_progress SET revision = revision + 1, \
                 thread_id = COALESCE(thread_id, ?2) WHERE source_root = ?1",
                params![write.root, thread],
            )?;
        }
    }
    Ok(())
}

fn previous_acceptance(
    tx: &Transaction<'_>,
    root: &str,
    run: &str,
) -> Result<Vec<(MessageHash, bool)>, StorageError> {
    let mut stmt = tx.prepare_cached(
        "SELECT msg_sha256, accepted FROM learning_progress_messages \
         WHERE source_root = ?1 AND run_id = ?2 ORDER BY ordinal",
    )?;
    let mut rows = stmt.query(params![root, run])?;
    let mut previous = Vec::new();
    while let Some(row) = rows.next()? {
        let hash: Vec<u8> = row.get(0)?;
        previous.push((
            hash.try_into()
                .map_err(|_| progress_corrupt(root, "message hash length"))?,
            row.get(1)?,
        ));
    }
    Ok(previous)
}

/// Metadata of a root's run tree, root first, then the most recently updated runs.
fn list_tree(conn: &rusqlite::Connection, root: &str) -> Result<Vec<RunMeta>, StorageError> {
    let (parent, _phase): (Option<String>, String) = conn
        .query_row(
            "SELECT parent_run_id, terminal_phase FROM run_contexts WHERE run_id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM run_tombstones WHERE run_id = ?1)",
            [root],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| corrupt(root, "learning root is missing or deleted"))?;
    if parent.is_some() {
        return Err(corrupt(root, "learning root has a parent"));
    }
    let mut stmt = conn.prepare(
        "WITH RECURSIVE tree(run_id) AS (SELECT ?1 \
            UNION SELECT child.run_id FROM run_contexts child JOIN tree ON child.parent_run_id = tree.run_id \
            WHERE child.run_id NOT IN (SELECT run_id FROM run_tombstones)) \
         SELECT c.run_id, c.parent_run_id, c.terminal_phase, c.snapshot_revision, c.message_count, \
                c.body_format, c.messages_len, c.non_restorable_reason \
         FROM run_contexts c JOIN tree USING(run_id) \
         ORDER BY CASE WHEN c.run_id = ?1 THEN 0 ELSE 1 END, \
                  CASE WHEN c.run_id <> ?1 THEN c.updated_at_ns END DESC, c.run_id",
    )?;
    let mut rows = stmt.query([root])?;
    let mut metas = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if row.get::<_, i64>(5)? != run_messages::BODY_FORMAT {
            return Err(StorageError::ConversionRequired {
                found: 0,
                detail: "a learning run header is not in the current body format",
            });
        }
        let messages_len: i64 = row.get(6)?;
        let meta = RunMeta {
            id,
            parent: row.get(1)?,
            phase: row.get(2)?,
            revision: row.get(3)?,
            count: row.get(4)?,
            excluded: internal(row.get::<_, Option<String>>(7)?.as_deref()),
        };
        run_messages::validate_message_metadata(conn, &meta.id, meta.count, messages_len)?;
        metas.push(meta);
    }
    Ok(metas)
}

/// `(hash, plain length)` of every message of a run, by ordinal.
fn message_rows(
    conn: &rusqlite::Connection,
    run: &str,
) -> Result<Vec<(MessageHash, i64)>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT msg_sha256, plain_len FROM run_messages WHERE run_id = ?1 ORDER BY ordinal",
    )?;
    let mut rows = stmt.query([run])?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next()? {
        let hash: Vec<u8> = row.get(0)?;
        messages.push((
            hash.try_into()
                .map_err(|_| corrupt(run, "message hash length"))?,
            row.get(1)?,
        ));
    }
    Ok(messages)
}

struct Observed {
    meta: RunMeta,
    hashes: Vec<MessageHash>,
    sizes: Vec<i64>,
    new: Vec<usize>,
}

impl Database {
    /// Whether learning has recorded progress for `root`.
    ///
    /// # Errors
    /// Returns an error for a database failure.
    pub fn learning_progress_exists(&self, root: &str) -> Result<bool, StorageError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM learning_progress WHERE source_root = ?1)",
            [root],
            |row| row.get(0),
        )?)
    }

    /// The admissions of one UTC day, for a quota check that precedes any message read.
    ///
    /// # Errors
    /// Returns an error for a database failure.
    pub fn learning_claims_on_day(&self, day: i64) -> Result<u32, StorageError> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM learning_claims WHERE utc_day = ?1",
            [day],
            |row| row.get(0),
        )?)
    }

    /// Whether a learning job that has not ended names `root` as its source.
    ///
    /// # Errors
    /// Returns an error for a database failure.
    pub fn learning_source_has_open_job(&self, root: &str) -> Result<bool, StorageError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM learning_jobs WHERE source_run_id = ?1 \
             AND state IN ('Pending', 'Started', 'Interrupted'))",
            [root],
            |row| row.get(0),
        )?)
    }

    /// Whether a Done claim already took `root`: its conversation ended and was learned from.
    ///
    /// # Errors
    /// Returns an error for a database failure.
    pub fn learning_root_done_claimed(&self, root: &str) -> Result<bool, StorageError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM learning_claim_roots r JOIN learning_claims c USING(task_id) \
             WHERE r.run_id = ?1 AND c.is_goal = 0)",
            [root],
            |row| row.get(0),
        )?)
    }

    /// The goal or Done window of the listed roots, together with what admitting it
    /// records as seen, read in one snapshot.
    ///
    /// # Errors
    /// As [`Self::learning_window`].
    pub fn learning_window_with_progress(
        &self,
        primary: &str,
        related: &[String],
    ) -> Result<(LearningWindow, Vec<ProgressWrite>), StorageError> {
        run_messages::read_snapshot(&self.conn, || {
            let window = read_window(&self.conn, primary, related)?;
            let mut writes = Vec::new();
            for root in std::iter::once(primary).chain(related.iter().map(String::as_str)) {
                let mut runs = Vec::new();
                for meta in list_tree(&self.conn, root)? {
                    if meta.excluded {
                        continue;
                    }
                    let taken: Vec<usize> = window
                        .runs
                        .iter()
                        .find(|run| run.run_id == meta.id)
                        .map(|run| run.messages.iter().map(|(ordinal, _)| *ordinal).collect())
                        .unwrap_or_default();
                    let hashes: Vec<_> = message_rows(&self.conn, &meta.id)?
                        .into_iter()
                        .map(|(hash, _)| hash)
                        .collect();
                    let accepted = flags(hashes.len(), &taken);
                    runs.push(ProgressRun {
                        run_id: meta.id,
                        snapshot_revision: meta.revision,
                        hashes,
                        accepted,
                    });
                }
                writes.push(ProgressWrite {
                    root: root.to_owned(),
                    expected_revision: None,
                    runs,
                });
            }
            Ok((window, writes))
        })
    }

    /// What was added to `root`'s run tree since learning last took from it.
    ///
    /// Everything up to the decision between `Unchanged`, `Baseline` and `Diff` is
    /// metadata; message bodies are restored only for the selected, new messages of a
    /// `Diff`. With `inherit`, a root without progress of its own continues the latest
    /// progress of an earlier root of the same thread.
    ///
    /// # Errors
    /// Returns an error for a missing or deleted root, an inconsistent record or a
    /// database failure.
    pub fn learning_boundary_plan(
        &self,
        root: &str,
        inherit: bool,
    ) -> Result<BoundaryPlan, StorageError> {
        run_messages::read_snapshot(&self.conn, || plan(&self.conn, root, inherit))
    }
}

fn plan(
    conn: &rusqlite::Connection,
    root: &str,
    inherit: bool,
) -> Result<BoundaryPlan, StorageError> {
    let metas = list_tree(conn, root)?;
    let root_phase = metas
        .first()
        .map(|meta| meta.phase.clone())
        .unwrap_or_default();
    let stored = read_stored(conn, root)?;
    let own = stored.is_some();
    let mut inherited: Option<Vec<MessageHash>> = None;
    let mut mismatch = false;
    if !own && inherit {
        let thread: Option<String> = conn
            .query_row(
                "SELECT thread_id FROM thread_runs WHERE run_id = ?1",
                [root],
                |row| row.get(0),
            )
            .optional()?;
        let earlier: Option<String> = match thread {
            Some(thread) => conn
                .query_row(
                    "SELECT source_root FROM learning_progress \
                     WHERE thread_id = ?1 AND source_root <> ?2 ORDER BY rowid DESC LIMIT 1",
                    params![thread, root],
                    |row| row.get(0),
                )
                .optional()?,
            None => None,
        };
        if let Some(earlier) = earlier
            && let Some(mut earlier_progress) = read_stored(conn, &earlier)?
        {
            inherited = earlier_progress
                .runs
                .remove(&earlier)
                .map(|run| run.hashes)
                .or_else(|| Some(Vec::new()));
        }
    }
    let mut observed = Vec::new();
    for meta in metas {
        if meta.excluded || meta.count == 0 {
            continue;
        }
        let saved = stored.as_ref().and_then(|stored| stored.runs.get(&meta.id));
        if saved.is_some_and(|saved| {
            saved.snapshot_revision == meta.revision && saved.hashes.len() == meta.count
        }) {
            continue;
        }
        let rows = message_rows(conn, &meta.id)?;
        let (hashes, sizes): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
        let basis: &[MessageHash] = match (saved, &inherited) {
            (Some(saved), _) => &saved.hashes,
            (None, Some(inherited)) if meta.parent.is_none() => inherited,
            _ => &[],
        };
        if own_basis_missing(saved.is_some(), meta.parent.is_none(), &inherited) {
            let shared = basis
                .iter()
                .zip(&hashes)
                .take_while(|(old, new)| old == new)
                .count();
            mismatch = shared == 0 && !basis.is_empty() && !hashes.is_empty();
        }
        let new = unobserved(basis, &hashes);
        observed.push(Observed {
            meta,
            hashes,
            sizes,
            new,
        });
    }
    let expected = Some(stored.as_ref().map(|stored| stored.revision));
    let whole = |observed: &[Observed], taken: &[Vec<usize>]| ProgressWrite {
        root: root.to_owned(),
        expected_revision: expected,
        runs: observed
            .iter()
            .zip(taken)
            .map(|(run, taken)| ProgressRun {
                run_id: run.meta.id.clone(),
                snapshot_revision: run.meta.revision,
                hashes: run.hashes.clone(),
                accepted: flags(run.hashes.len(), taken),
            })
            .collect(),
    };
    if mismatch {
        let none = vec![Vec::new(); observed.len()];
        return Ok(BoundaryPlan::Baseline(whole(&observed, &none)));
    }
    if observed.iter().all(|run| run.new.is_empty()) {
        return Ok(BoundaryPlan::Unchanged);
    }

    // Select within the learning input limits, newest first, a fair share per run first.
    let candidates: Vec<&Observed> = observed
        .iter()
        .filter(|run| !run.new.is_empty())
        .take(MAX_RUNS)
        .collect();
    let omitted_runs = observed.iter().filter(|run| !run.new.is_empty()).count() - candidates.len();
    let mut budget = MAX_BYTES - 2 * candidates.len() as i64;
    let mut cursor: Vec<usize> = candidates.iter().map(|run| run.new.len()).collect();
    let mut selected: Vec<Vec<usize>> = vec![Vec::new(); candidates.len()];
    for rounds in [INITIAL_MESSAGES_PER_RUN, usize::MAX] {
        for _ in 0..rounds {
            let mut progress = false;
            for ((run, cursor), selected) in candidates.iter().zip(&mut cursor).zip(&mut selected) {
                let comma = i64::from(!selected.is_empty());
                let fit = (0..*cursor)
                    .rev()
                    .find(|index| run.sizes[run.new[*index]] <= budget - comma);
                match fit {
                    Some(index) => {
                        let ordinal = run.new[index];
                        budget -= run.sizes[ordinal] + comma;
                        selected.push(ordinal);
                        *cursor = index;
                        progress = true;
                    }
                    None => *cursor = 0,
                }
            }
            if !progress {
                break;
            }
        }
    }
    let mut digest = Sha256::new();
    let mut runs = Vec::new();
    let mut taken: Vec<Vec<usize>> = vec![Vec::new(); observed.len()];
    for (run, mut ordinals) in candidates.iter().zip(selected) {
        ordinals.sort_unstable();
        if ordinals.is_empty() {
            continue;
        }
        digest.update((run.meta.id.len() as u64).to_le_bytes());
        digest.update(run.meta.id.as_bytes());
        let mut messages = Vec::new();
        for ordinal in &ordinals {
            digest.update((*ordinal as u64).to_le_bytes());
            digest.update(run.hashes[*ordinal]);
            messages.push((
                *ordinal,
                run_messages::load_learning_message(conn, &run.meta.id, *ordinal)?,
            ));
        }
        if let Some(position) = observed.iter().position(|seen| seen.meta.id == run.meta.id) {
            taken[position] = ordinals;
        }
        runs.push(
            RunMeta {
                id: run.meta.id.clone(),
                parent: run.meta.parent.clone(),
                phase: run.meta.phase.clone(),
                revision: run.meta.revision,
                count: run.meta.count,
                excluded: false,
            }
            .with_messages(messages),
        );
    }
    let digest = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(BoundaryPlan::Diff(Box::new(BoundaryDiff {
        window: LearningWindow {
            primary_phase: root_phase,
            runs,
            omitted_runs,
        },
        progress: whole(&observed, &taken),
        digest,
    })))
}

fn flags(len: usize, taken: &[usize]) -> Vec<bool> {
    let mut flags = vec![false; len];
    for ordinal in taken {
        flags[*ordinal] = true;
    }
    flags
}

/// A root run with no progress of its own is judged against an earlier root's.
fn own_basis_missing(saved: bool, is_root: bool, inherited: &Option<Vec<MessageHash>>) -> bool {
    !saved && is_root && inherited.is_some()
}

#[cfg(test)]
mod tests;
