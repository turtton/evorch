use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::discord_candidate::{
    DISCORD_OUTCOME_RECEIPT_PREFIX, DiscordOutcomeDelivery, DiscordPendingOutcome,
};
use crate::discord_notice::*;
use crate::discord_role::DiscordRoleObservation;
use crate::thread_index::{SnapshotReceipt, SnapshotWrite};
use crate::{HostInputProvenance, HostInputReceipt, HostInputStatus, StorageError};

pub(super) fn conflict(reason: &'static str) -> StorageError {
    StorageError::LaneDeliveryConflict(reason)
}

pub(super) fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

const STATE_COLUMNS: &str = "channel_id,destination_thread_id,generation,policy,initialized,cursor_message_id,scan_upper_message_id,scan_before_message_id,sync_incomplete,floor_message_id,thread_floor_ms";
const EMPTY_FLOOR: &str = "empty";

fn floor_of(text: Option<String>) -> Option<DiscordFloor> {
    match text.as_deref() {
        Some(EMPTY_FLOOR) => Some(DiscordFloor::Empty),
        Some(id) if valid_id(id) => Some(DiscordFloor::At(id.to_owned())),
        _ => None,
    }
}

pub(crate) fn scan_state(
    conn: &Connection,
    channel: &str,
) -> Result<Option<DiscordScanState>, StorageError> {
    Ok(conn
        .query_row(
            &format!("SELECT {STATE_COLUMNS} FROM discord_scan_state WHERE channel_id=?1"),
            [channel],
            |r| {
                Ok(DiscordScanState {
                    channel_id: r.get(0)?,
                    destination_thread_id: r.get(1)?,
                    generation: r.get(2)?,
                    policy: r.get(3)?,
                    initialized: r.get(4)?,
                    cursor: r.get(5)?,
                    scan_upper: r.get(6)?,
                    scan_before: r.get(7)?,
                    sync_incomplete: r.get(8)?,
                    floor: floor_of(r.get(9)?),
                    thread_floor_ms: r.get(10)?,
                })
            },
        )
        .optional()?)
}

/// Whether a role change for `author` is reserved, or of unknown outcome, and the connection of
/// `channel` has a rule for the role (ADR 0049 §4).
pub(crate) fn author_held_back(
    conn: &Connection,
    channel: &str,
    author: &str,
) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_role_attempts a
           JOIN discord_role_attempt_channels c ON c.attempt_id=a.attempt_id
         WHERE c.channel_id=?1 AND a.member_id=?2 AND a.state IN ('reserved','unknown'))",
        params![channel, author],
        |r| r.get(0),
    )?)
}

/// The condition that keeps a notice `n` (a row of `discord_notices`) from being counted, woken
/// for or adopted while a role change for its author is under way.
const NOT_HELD_BACK: &str = "NOT EXISTS (SELECT 1 FROM discord_role_attempts a
           JOIN discord_role_attempt_channels c ON c.attempt_id=a.attempt_id
         WHERE c.channel_id=n.channel_id AND a.state IN ('reserved','unknown')
           AND (a.member_id=n.author_id OR EXISTS (SELECT 1 FROM discord_threads t
                WHERE t.channel_id=n.channel_id AND t.generation=n.generation AND t.thread_id=n.thread_id
                  AND (t.creator_id=a.member_id OR t.starter_id=a.member_id))))";

/// State, receipt prompt, author and thread of a stored notice.
type StoredNotice = (String, Option<String>, Option<String>, Option<String>);

pub(super) fn pending_count(tx: &Transaction<'_>, channel: &str) -> Result<usize, StorageError> {
    Ok(tx.query_row(
        "SELECT COUNT(*) FROM discord_notices WHERE channel_id=?1 AND state='pending'",
        [channel],
        |r| r.get::<_, usize>(0),
    )?)
}

/// Notices and the sweep's progress in one transaction. A connection newer than the stored
/// one retires everything pending for the source and starts over; an older one is a stale
/// scanner and changes nothing. Another source of the same intake is never looked at: the
/// rows, the position and the room of each source are its own.
pub(crate) fn commit_page(
    conn: &Connection,
    commit: &DiscordPageCommit,
    observation: &DiscordRoleObservation,
) -> Result<DiscordPageOutcome, StorageError> {
    commit.validate()?;
    let tx = immediate(conn)?;
    let mut outcome = DiscordPageOutcome::default();
    let channel = commit.channel_id.as_str();
    let thread = commit.destination_thread_id.as_str();
    let recovered_floor = match &commit.progress {
        DiscordPageProgress::Baseline {
            recovered_floor, ..
        } => *recovered_floor,
        _ => 0,
    };
    // A connection the host retired (the owner removed it, or it moved on) takes no more pages:
    // a scanner that was still running when it was retired must not bring its notices back.
    let retired_through: u64 = tx
        .query_row(
            "SELECT retired_through FROM discord_scan_state WHERE channel_id=?1",
            [channel],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    if commit.generation <= retired_through {
        return Err(conflict("retired_source"));
    }
    let mut state = match scan_state(&tx, channel)? {
        None => {
            tx.execute(
                "INSERT INTO discord_scan_state(channel_id,destination_thread_id,generation,policy) VALUES (?1,?2,?3,?4)",
                params![channel, thread, commit.generation, commit.policy],
            )?;
            scan_state(&tx, channel)?.ok_or_else(|| conflict("scan_state_missing"))?
        }
        Some(state) if commit.generation < state.generation => {
            return Err(conflict("stale_generation"));
        }
        Some(state) if commit.generation > state.generation => {
            // A new connection: nothing pending carries over to it, whatever the
            // destination was, and the position and the flag start over. A position that
            // existed under a generation whose record the host lost is not forgiven: the
            // new connection starts with its sync marked incomplete. What was adopted
            // without the owner acting stays counted: the limit is the intake's, not the
            // source's.
            let lost = if state.initialized {
                state.generation <= recovered_floor
            } else {
                state.sync_incomplete
            };
            tx.execute(
                "UPDATE discord_notices SET state='obsolete' WHERE channel_id=?1 AND state='pending'",
                [channel],
            )?;
            // What was known of the threads under the old connection is not this one's: a
            // subscription never carries over to another connection.
            tx.execute(
                "DELETE FROM discord_threads WHERE channel_id=?1 AND generation<?2",
                params![channel, commit.generation],
            )?;
            tx.execute(
                "UPDATE discord_scan_state SET destination_thread_id=?2,generation=?3,policy=?4,initialized=0,
                   cursor_message_id=NULL,scan_upper_message_id=NULL,scan_before_message_id=NULL,
                   floor_message_id=NULL,thread_floor_ms=NULL,sync_incomplete=?5 WHERE channel_id=?1",
                params![channel, thread, commit.generation, commit.policy, lost],
            )?;
            outcome.restarted = true;
            scan_state(&tx, channel)?.ok_or_else(|| conflict("scan_state_missing"))?
        }
        Some(state) => {
            if state.destination_thread_id != thread {
                return Err(conflict("destination_mismatch"));
            }
            if commit.policy < state.policy {
                return Err(conflict("stale_policy"));
            }
            if commit.policy > state.policy {
                // Notices judged under an older policy are not deliverable, so they must
                // not take room from those the new policy lets through.
                tx.execute(
                    "UPDATE discord_notices SET state='obsolete' WHERE channel_id=?1 AND state='pending' AND policy<?2",
                    params![channel, commit.policy],
                )?;
                tx.execute(
                    "UPDATE discord_scan_state SET policy=?2 WHERE channel_id=?1",
                    params![channel, commit.policy],
                )?;
            }
            let mut state = state;
            state.policy = commit.policy;
            state
        }
    };
    // A row that says it has a position but no floor is of an earlier layout: its position
    // cannot be served, and it is not forgiven either.
    let positioned = state.initialized && state.floor.is_some();
    if let DiscordPageProgress::Baseline { latest, .. } = &commit.progress {
        if !positioned {
            let legacy = state.initialized;
            tx.execute(
                "UPDATE discord_scan_state SET initialized=1,cursor_message_id=?2,floor_message_id=?3,
                   scan_upper_message_id=NULL,scan_before_message_id=NULL,
                   sync_incomplete=(sync_incomplete OR ?4) WHERE channel_id=?1",
                params![
                    channel,
                    latest,
                    latest.as_deref().unwrap_or(EMPTY_FLOOR),
                    legacy
                ],
            )?;
        }
        tx.commit()?;
        return Ok(outcome);
    }
    if !positioned {
        return Err(conflict("not_initialized"));
    }
    let upper = match &commit.progress {
        DiscordPageProgress::Continue { upper, .. } | DiscordPageProgress::Complete { upper } => {
            upper.as_str()
        }
        DiscordPageProgress::Baseline { .. } => unreachable!("handled above"),
    };
    if state
        .scan_upper
        .as_deref()
        .is_some_and(|open| open != upper)
        || state
            .cursor
            .as_deref()
            .is_some_and(|cursor| id_cmp(upper, cursor).is_lt())
    {
        return Err(conflict("sweep_mismatch"));
    }
    if let DiscordPageProgress::Continue { before, .. } = &commit.progress
        && (id_cmp(before, upper).is_gt()
            || state
                .scan_before
                .as_deref()
                .is_some_and(|open| id_cmp(before, open).is_gt()))
    {
        return Err(conflict("sweep_regressed"));
    }
    // What the page's lookups showed ends the periods of people who no longer hold the role, before
    // the page is judged with them.
    super::discord_roles::observe_in(&tx, channel, observation)?;
    let mut pending = pending_count(&tx, channel)?;
    for notice in &commit.notices {
        let id = notice.message_id.as_str();
        if id_cmp(id, upper).is_gt() {
            return Err(conflict("message_above_sweep"));
        }
        if state
            .cursor
            .as_deref()
            .is_some_and(|cursor| id_cmp(id, cursor).is_le())
        {
            outcome.duplicates += 1;
            continue;
        }
        // Someone whose role is being changed (or may have been) is not noticed by the connections
        // that have a rule for that role, however it ends: what they write meanwhile is not
        // delivered later as if it were new. The check is in the transaction a reservation also
        // holds, so a page and a reservation are ordered, never interleaved.
        if let Some(author) = notice.author.as_deref()
            && super::discord_roles::author_quiet(&tx, channel, author, id)?
        {
            outcome.held_back += 1;
            continue;
        }
        if pending >= DISCORD_MAX_PENDING {
            outcome.dropped += 1;
            continue;
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id,author_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                discord_notification_id(channel, commit.generation, id),
                channel,
                commit.generation,
                commit.policy,
                id,
                notice.standing.as_str(),
                notice.direct_mention,
                thread,
                notice.author,
            ],
        )?;
        if inserted == 0 {
            outcome.duplicates += 1;
        } else {
            outcome.inserted += 1;
            pending += 1;
        }
    }
    if outcome.dropped > 0 || commit.undecided {
        state.sync_incomplete = true;
    }
    match &commit.progress {
        DiscordPageProgress::Continue { before, .. } => {
            tx.execute(
                "UPDATE discord_scan_state SET scan_upper_message_id=?2,scan_before_message_id=?3,sync_incomplete=?4 WHERE channel_id=?1",
                params![channel, upper, before, state.sync_incomplete],
            )?;
        }
        DiscordPageProgress::Complete { .. } => {
            tx.execute(
                "UPDATE discord_scan_state SET cursor_message_id=?2,scan_upper_message_id=NULL,scan_before_message_id=NULL,sync_incomplete=?3 WHERE channel_id=?1",
                params![channel, upper, state.sync_incomplete],
            )?;
            // Below the cursor nothing is scanned again, so settled rows no longer dedup.
            tx.execute(
                "DELETE FROM discord_notices WHERE channel_id=?1 AND state!='pending'
                   AND (LENGTH(message_id)<LENGTH(?2) OR (LENGTH(message_id)=LENGTH(?2) AND message_id<=?2))",
                params![channel, upper],
            )?;
        }
        DiscordPageProgress::Baseline { .. } => unreachable!("handled above"),
    }
    tx.commit()?;
    Ok(outcome)
}

/// The sync is no longer known to be complete: a lost permission, a cut sweep. Only the
/// owner's resume clears it.
pub(crate) fn mark_sync_incomplete(
    conn: &Connection,
    channel: &str,
    generation: u64,
) -> Result<(), StorageError> {
    let changed = conn.execute(
        "UPDATE discord_scan_state SET sync_incomplete=1 WHERE channel_id=?1 AND generation=?2",
        params![channel, generation],
    )?;
    if changed == 0 {
        return Err(conflict("stale_generation"));
    }
    Ok(())
}

/// Every source of `thread` taken together: what is pending under the connection and policy
/// each is at now, the unattended count of the intake (its own row, whatever sources it has
/// had) and whether any source is known to be incomplete.
pub(crate) fn delivery_state(
    conn: &Connection,
    thread: &str,
) -> Result<Option<DiscordDeliveryState>, StorageError> {
    let (sources, incomplete, pending): (u32, bool, u64) = conn.query_row(
        &format!(
            "SELECT COUNT(*),COALESCE(MAX(s.sync_incomplete),0),
                COALESCE(SUM((SELECT COUNT(*) FROM discord_notices n WHERE n.channel_id=s.channel_id
                       AND n.generation=s.generation AND n.policy=s.policy
                       AND n.destination_thread_id=?1 AND n.state='pending' AND {NOT_HELD_BACK})),0)
         FROM discord_scan_state s WHERE s.destination_thread_id=?1
           AND ?1 NOT IN (SELECT thread_id FROM thread_tombstones)"
        ),
        [thread],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // A count that cannot be read is not zero: the intake stays at its limit until the owner acts,
    // which replaces it, and the rest of the state is still read.
    let unattended: u32 = match conn
        .query_row(
            "SELECT unattended_batches FROM discord_intake_attention WHERE destination_thread_id=?1",
            [thread],
            |r| r.get(0),
        )
        .optional()
    {
        Ok(count) => count.unwrap_or(0),
        Err(
            rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..),
        ) => DISCORD_MAX_UNATTENDED_BATCHES,
        Err(error) => return Err(error.into()),
    };
    Ok((sources > 0).then_some(DiscordDeliveryState {
        pending,
        unattended_batches: unattended,
        sync_incomplete: incomplete,
        sources,
    }))
}

pub(crate) fn pending_destinations(
    conn: &Connection,
    after: &str,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT DISTINCT n.destination_thread_id FROM discord_notices n
           JOIN discord_scan_state s ON s.channel_id=n.channel_id AND s.generation=n.generation
             AND s.policy=n.policy AND s.destination_thread_id=n.destination_thread_id
         WHERE n.state='pending' AND n.destination_thread_id>?1 AND {NOT_HELD_BACK}
           AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
         ORDER BY n.destination_thread_id LIMIT 20"
    ))?;
    Ok(statement
        .query_map([after], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

fn sources_json(sources: &[DiscordSourceEpoch]) -> String {
    serde_json::Value::Array(
        sources
            .iter()
            .map(|source| {
                serde_json::json!({
                    "c": source.channel_id,
                    "g": source.generation,
                    "p": source.policy,
                })
            })
            .collect(),
    )
    .to_string()
}

/// Retire what a change the host has confirmed has left behind. `confirmed` is every source of
/// the host's saved ledger (all bindings the owner's configuration holds, enabled or not, whether
/// or not they resolve right now) and `issued_through` the highest connection generation that
/// ledger had issued. It is never a list of what could be served at the moment: a source that is
/// merely not resolvable, or is switched off, is still in it.
///
/// For each stored source:
/// * named by `confirmed` under a newer connection (a new destination, bot or credential): its
///   pending notices are retired and the connection is closed to scanners, so a late page of the
///   old one cannot bring them back. The position, the floor and what it recorded of a lost
///   position stay; the next page of the new connection takes the restart branch of
///   [`commit_page`].
/// * named under the same connection and a newer policy: what was judged under the older policy
///   is retired and the stored policy moves up, as a page of the newer policy would do.
/// * not named, with a generation no higher than `issued_through`: the owner removed it. Its
///   pending notices are retired and the connection is closed. A source registered after the
///   ledger was read has a generation above `issued_through` and is left alone.
/// * named by `confirmed` at what is stored or older (the ledger was read before the source
///   moved on): nothing.
///
/// Only a source's own values are touched. The unattended count belongs to the intake and no
/// source's change moves it; a position is never reset here. Applying it again changes nothing.
pub(crate) fn retire_sources(
    conn: &Connection,
    confirmed: &[DiscordSourceEpoch],
    issued_through: u64,
) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let stored: Vec<(String, u64, u64)> = {
        let mut statement = tx.prepare(
            "SELECT channel_id,generation,policy FROM discord_scan_state
             WHERE destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)",
        )?;
        statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    let mut retired = 0;
    for (channel, generation, policy) in stored {
        let named = confirmed.iter().find(|source| source.channel_id == channel);
        let close = match named {
            Some(source) if source.generation > generation => true,
            Some(source) if source.generation == generation && source.policy > policy => {
                retired += tx.execute(
                    "UPDATE discord_notices SET state='obsolete' WHERE channel_id=?1 AND state='pending' AND policy<?2",
                    params![channel, source.policy],
                )?;
                tx.execute(
                    "UPDATE discord_scan_state SET policy=?2 WHERE channel_id=?1",
                    params![channel, source.policy],
                )?;
                false
            }
            Some(_) => false,
            None => generation <= issued_through,
        };
        if close {
            retired += tx.execute(
                "UPDATE discord_notices SET state='obsolete' WHERE channel_id=?1 AND state='pending'",
                [&channel],
            )?;
            tx.execute(
                "UPDATE discord_scan_state SET retired_through=MAX(retired_through,?2) WHERE channel_id=?1",
                params![channel, generation],
            )?;
        }
    }
    tx.commit()?;
    Ok(retired)
}

/// The sync of every source of `thread` is no longer known to be complete.
pub(crate) fn mark_thread_sync_incomplete(
    conn: &Connection,
    thread: &str,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        "UPDATE discord_scan_state SET sync_incomplete=1 WHERE destination_thread_id=?1 AND sync_incomplete=0",
        [thread],
    )?)
}

/// A notice as the columns of [`pending_notices`] give it, with the two texts that are parsed
/// after the row is read: its standing and its kind.
type RawNotice = (DiscordNotice, (String, String));

fn row_notice(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawNotice> {
    let standing: String = r.get(6)?;
    Ok((
        DiscordNotice {
            notification_id: r.get(1)?,
            channel_id: r.get(2)?,
            generation: r.get(3)?,
            policy: r.get(4)?,
            message_id: r.get(5)?,
            standing: DiscordNoticeStanding::General,
            direct_mention: r.get(7)?,
            destination_thread_id: r.get(8)?,
            kind: DiscordNoticeKind::Message,
            thread_id: r.get(10)?,
            title: r.get(11)?,
            creator_role: r.get(12)?,
            source_ref: r.get(13)?,
            thread_ref: r.get(14)?,
        },
        (standing, r.get(9)?),
    ))
}

fn notice_of((mut notice, (standing, kind)): RawNotice) -> Result<DiscordNotice, StorageError> {
    notice.standing = DiscordNoticeStanding::parse(&standing)
        .ok_or_else(|| StorageError::Serialization("discord notice standing".into()))?;
    notice.kind = DiscordNoticeKind::parse(&kind)
        .ok_or_else(|| StorageError::Serialization("discord notice kind".into()))?;
    Ok(notice)
}

/// Oldest first within a source and taking turns between sources, so a source with a long
/// backlog cannot keep another's notices out of a batch. Only notices of exactly the
/// connection and policy `current` names for their source. A row that cannot be read does not
/// stop the rest: it is retired and the sync of the intake is marked incomplete, so what it
/// stood for is not taken for delivered.
pub(crate) fn pending_notices(
    conn: &Connection,
    thread: &str,
    current: &[DiscordSourceEpoch],
    limit: usize,
) -> Result<DiscordPendingBatch, StorageError> {
    if current.is_empty() {
        return Ok(DiscordPendingBatch::default());
    }
    let tx = immediate(conn)?;
    let mut batch = DiscordPendingBatch::default();
    let mut unreadable = Vec::new();
    {
        let mut statement = tx.prepare(&format!(
            "SELECT rid,notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id,
                    kind,thread_id,thread_title,creator_role,source_ref,thread_ref
             FROM (
               SELECT n.rowid AS rid,n.notification_id,n.channel_id,n.generation,n.policy,n.message_id,
                      n.standing,n.direct_mention,n.destination_thread_id,
                      n.kind,n.thread_id,n.thread_title,n.creator_role,n.source_ref,n.thread_ref,
                      ROW_NUMBER() OVER (PARTITION BY n.channel_id ORDER BY LENGTH(n.message_id),n.message_id) AS turn
               FROM discord_notices n
               WHERE n.destination_thread_id=?1 AND n.state='pending' AND {NOT_HELD_BACK}
                 AND ?1 NOT IN (SELECT thread_id FROM thread_tombstones)
                 AND EXISTS (SELECT 1 FROM json_each(?2) j
                   WHERE json_extract(j.value,'$.c')=n.channel_id
                     AND json_extract(j.value,'$.g')=n.generation
                     AND json_extract(j.value,'$.p')=n.policy))
             ORDER BY turn,channel_id LIMIT ?3"
        ))?;
        let rows = statement.query_map(
            params![
                thread,
                sources_json(current),
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |r| {
                let rowid: i64 = r.get(0)?;
                Ok((rowid, row_notice(r)))
            },
        )?;
        for row in rows {
            let (rowid, decoded) = row?;
            match decoded.map_err(StorageError::from).and_then(notice_of) {
                Ok(notice) => batch.notices.push(notice),
                Err(_) => unreadable.push(rowid),
            }
        }
    }
    if !unreadable.is_empty() {
        for rowid in &unreadable {
            tx.execute(
                "UPDATE discord_notices SET state='obsolete' WHERE rowid=?1 AND state='pending'",
                [rowid],
            )?;
        }
        mark_thread_sync_incomplete(&tx, thread)?;
        batch.quarantined = unreadable.len();
    }
    tx.commit()?;
    Ok(batch)
}

fn receipt_id(notice: &DiscordNotice) -> String {
    format!("{DISCORD_RECEIPT_PREFIX}{}", notice.notification_id)
}

/// The snapshot, the receipts and the adopted state of the notices in one transaction.
/// A notice that is not pending under exactly the connection and policy its source is at
/// fails the whole batch; one already adopted is skipped, so a replay adopts nothing twice.
/// The unattended count is the intake's: one batch counts once, whatever sources it drew on.
pub(crate) fn accept(
    conn: &Connection,
    claim: &DiscordNoticeClaim,
    write: SnapshotWrite,
    now_ns: i64,
) -> Result<Option<SnapshotReceipt>, StorageError> {
    accept_with_outcomes(conn, claim, &[], write, now_ns)
}

/// [`accept`] for a batch that may also carry the outcomes the lead recorded for candidates this
/// intake run proposed. Notices and outcomes are one batch and count once against the intake's
/// unattended room, whatever mix they are; the outcomes' own receipts commit with the snapshot.
/// An outcome that is not exactly the intake run's to take refuses the whole batch.
pub(crate) fn accept_with_outcomes(
    conn: &Connection,
    claim: &DiscordNoticeClaim,
    outcomes: &[DiscordPendingOutcome],
    write: SnapshotWrite,
    now_ns: i64,
) -> Result<Option<SnapshotReceipt>, StorageError> {
    let tx = immediate(conn)?;
    let record = &write.record;
    if record.run_id != claim.run_id
        || record.parent_run_id.is_some()
        || (claim.notices.is_empty() && outcomes.is_empty())
    {
        return Err(conflict("snapshot_destination_mismatch"));
    }
    let state = delivery_state(&tx, &claim.destination_thread_id)?
        .ok_or_else(|| conflict("destination_unknown"))?;
    let mut missing = Vec::new();
    for notice in &claim.notices {
        if notice.destination_thread_id != claim.destination_thread_id {
            return Err(conflict("stale_notice"));
        }
        let source_current: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM discord_scan_state WHERE channel_id=?1 AND destination_thread_id=?2
               AND generation=?3 AND policy=?4)",
            params![
                notice.channel_id,
                claim.destination_thread_id,
                notice.generation,
                notice.policy
            ],
            |r| r.get(0),
        )?;
        if !source_current {
            return Err(conflict("stale_generation"));
        }
        let row: Option<StoredNotice> = tx
            .query_row(
                "SELECT state,receipt_prompt_id,author_id,thread_id FROM discord_notices WHERE notification_id=?1
                   AND destination_thread_id=?2 AND channel_id=?3 AND generation=?4 AND policy=?5",
                params![
                    notice.notification_id,
                    claim.destination_thread_id,
                    notice.channel_id,
                    notice.generation,
                    notice.policy
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        match row {
            // A role change for the author (or, for a thread, its creator or starter) began after
            // the notice was claimed: it is not adopted.
            Some((state, None, author, thread))
                if state == "pending"
                    && notice_held_back(&tx, notice, author.as_deref(), thread.as_deref())? =>
            {
                return Err(conflict("held_back"));
            }
            Some((state, None, _, _)) if state == "pending" => missing.push(notice),
            Some((state, Some(_), _, _)) if state == "adopted" => {}
            _ => return Err(conflict("stale_notice")),
        }
    }
    let mut fresh_outcomes = Vec::new();
    for pending in outcomes {
        if pending.intake_thread != claim.destination_thread_id {
            return Err(conflict("stale_outcome"));
        }
        match crate::repo::discord_candidates::commit_outcome_delivery_in(
            &tx,
            &pending.candidate_id,
            pending.outcome,
            &record.run_id,
            now_ns / 1_000_000,
        )? {
            DiscordOutcomeDelivery::Delivered => fresh_outcomes.push(pending),
            DiscordOutcomeDelivery::AlreadyDelivered => {}
            DiscordOutcomeDelivery::Refused => return Err(conflict("stale_outcome")),
        }
    }
    if missing.is_empty() && fresh_outcomes.is_empty() {
        return Ok(None);
    }
    if state.paused() {
        return Err(conflict("unattended_limit"));
    }
    let snapshot =
        crate::repo::thread_index::stage_snapshot(&tx, &write).map_err(StorageError::from)?;
    for notice in missing {
        let receipt = HostInputReceipt {
            prompt_id: receipt_id(notice),
            run_id: record.run_id.clone(),
            root_run_id: record.run_id.clone(),
            text: String::new(),
            status: HostInputStatus::Delivered,
            reason: None,
            accepted_at_ns: now_ns,
            status_at_ns: now_ns,
            evidence_id: None,
            provenance: HostInputProvenance::DiscordNotice {
                notification_id: notice.notification_id.clone(),
                destination_thread_id: claim.destination_thread_id.clone(),
            },
        };
        crate::repo::host_input_receipt::insert(&tx, &receipt)?;
        tx.execute(
            "UPDATE discord_notices SET state='adopted',receipt_prompt_id=?2 WHERE notification_id=?1 AND state='pending'",
            params![notice.notification_id, receipt.prompt_id],
        )?;
    }
    for pending in fresh_outcomes {
        let receipt = HostInputReceipt {
            prompt_id: format!(
                "{DISCORD_OUTCOME_RECEIPT_PREFIX}{}:{}",
                pending.candidate_id,
                pending.outcome.as_str()
            ),
            run_id: record.run_id.clone(),
            root_run_id: record.run_id.clone(),
            text: String::new(),
            status: HostInputStatus::Delivered,
            reason: None,
            accepted_at_ns: now_ns,
            status_at_ns: now_ns,
            evidence_id: None,
            provenance: HostInputProvenance::DiscordOutcome {
                candidate_id: pending.candidate_id.clone(),
                outcome: pending.outcome.as_str().to_owned(),
                destination_thread_id: claim.destination_thread_id.clone(),
            },
        };
        crate::repo::host_input_receipt::insert(&tx, &receipt)?;
    }
    tx.execute(
        "INSERT INTO discord_intake_attention(destination_thread_id,unattended_batches) VALUES (?1,1)
         ON CONFLICT(destination_thread_id) DO UPDATE SET unattended_batches=unattended_batches+1",
        params![claim.destination_thread_id],
    )?;
    tx.commit()?;
    Ok(Some(snapshot))
}

/// The owner acted (real input, explicit resume): adoption may run again and the
/// incomplete-sync flag of every source is acknowledged.
pub(crate) fn reset_attention(conn: &Connection, thread: &str) -> Result<bool, StorageError> {
    let tx = immediate(conn)?;
    let counted = tx.execute(
        "DELETE FROM discord_intake_attention WHERE destination_thread_id=?1",
        [thread],
    )?;
    let flagged = tx.execute(
        "UPDATE discord_scan_state SET sync_incomplete=0 WHERE destination_thread_id=?1 AND sync_incomplete<>0",
        [thread],
    )?;
    tx.commit()?;
    Ok(counted + flagged > 0)
}

/// Which of `ids` are adopted. After a commit whose acknowledgement was lost this tells
/// the caller that the snapshot, the receipts and the state did commit.
pub(crate) fn adopted_ids(conn: &Connection, ids: &[String]) -> Result<Vec<String>, StorageError> {
    let json = serde_json::Value::from(ids.to_vec()).to_string();
    let mut statement = conn.prepare(
        "SELECT notification_id FROM discord_notices
         WHERE state='adopted' AND notification_id IN (SELECT value FROM json_each(?1))",
    )?;
    Ok(statement
        .query_map([json], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// The highest generation and policy version any Discord row holds, the replies', the deletions' and the candidates' included.
/// Each column is counted by itself: a value that is not an integer is not counted (it can never
/// equal one that is issued), and it does not hide the other column of its row.
pub(crate) fn high_water(conn: &Connection) -> Result<DiscordHighWater, StorageError> {
    let (generation, policy): (u64, u64) = conn.query_row(
        "SELECT COALESCE(MAX(g),0),COALESCE(MAX(p),0) FROM (
           SELECT CASE WHEN typeof(generation)='integer' THEN generation END AS g,
                  CASE WHEN typeof(policy)='integer' THEN policy END AS p FROM discord_scan_state
           UNION ALL SELECT CASE WHEN typeof(generation)='integer' THEN generation END,
                  CASE WHEN typeof(policy)='integer' THEN policy END FROM discord_notices
           UNION ALL SELECT CASE WHEN typeof(generation)='integer' THEN generation END,
                  CASE WHEN typeof(policy)='integer' THEN policy END FROM discord_threads
           UNION ALL SELECT CASE WHEN typeof(generation)='integer' THEN generation END,
                  CASE WHEN typeof(policy)='integer' THEN policy END FROM discord_reply_attempts
           UNION ALL SELECT CASE WHEN typeof(generation)='integer' THEN generation END,
                  CASE WHEN typeof(policy)='integer' THEN policy END FROM discord_delete_attempts
           UNION ALL SELECT CASE WHEN typeof(generation)='integer' THEN generation END,
                  CASE WHEN typeof(policy)='integer' THEN policy END FROM discord_candidate_posts)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(DiscordHighWater { generation, policy })
}

/// Whether a role change is under way for the author of a stored notice, or for the creator or the
/// starter of the thread it belongs to (the thread row holds them): the notice is not adopted then.
fn notice_held_back(
    tx: &Transaction<'_>,
    notice: &DiscordNotice,
    author: Option<&str>,
    thread: Option<&str>,
) -> Result<bool, StorageError> {
    let mut people: Vec<String> = author.map(str::to_owned).into_iter().collect();
    if let Some(thread) = thread {
        let origins: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT creator_id,starter_id FROM discord_threads WHERE channel_id=?1 AND generation=?2 AND thread_id=?3",
                params![notice.channel_id, notice.generation, thread],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((creator, starter)) = origins {
            people.extend(creator);
            people.extend(starter);
        }
    }
    for person in &people {
        if author_held_back(tx, &notice.channel_id, person)? {
            return Ok(true);
        }
    }
    Ok(false)
}
