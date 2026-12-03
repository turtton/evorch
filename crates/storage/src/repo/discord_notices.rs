use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::discord_notice::*;
use crate::thread_index::{SnapshotReceipt, SnapshotWrite};
use crate::{HostInputProvenance, HostInputReceipt, HostInputStatus, StorageError};

fn conflict(reason: &'static str) -> StorageError {
    StorageError::LaneDeliveryConflict(reason)
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

const STATE_COLUMNS: &str = "channel_id,destination_thread_id,generation,policy,initialized,cursor_message_id,scan_upper_message_id,scan_before_message_id,sync_incomplete,unattended_batches";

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
                    unattended_batches: r.get(9)?,
                })
            },
        )
        .optional()?)
}

fn pending_count(tx: &Transaction<'_>, channel: &str) -> Result<usize, StorageError> {
    Ok(tx.query_row(
        "SELECT COUNT(*) FROM discord_notices WHERE channel_id=?1 AND state='pending'",
        [channel],
        |r| r.get::<_, usize>(0),
    )?)
}

/// Notices and the sweep's progress in one transaction. A connection newer than the
/// stored one retires everything pending for the channel and starts over; an older one is
/// a stale scanner and changes nothing.
pub(crate) fn commit_page(
    conn: &Connection,
    commit: &DiscordPageCommit,
) -> Result<DiscordPageOutcome, StorageError> {
    commit.validate()?;
    let tx = immediate(conn)?;
    let mut outcome = DiscordPageOutcome::default();
    let channel = commit.channel_id.as_str();
    let thread = commit.destination_thread_id.as_str();
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_scan_state WHERE destination_thread_id=?1 AND channel_id<>?2 AND generation>?3)",
        params![thread, channel, commit.generation],
        |r| r.get::<_, bool>(0),
    )? {
        // The intake moved to a connection newer than this scanner's.
        return Err(conflict("stale_generation"));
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
            // destination was, and the position, the budget and the flag start over.
            tx.execute(
                "UPDATE discord_notices SET state='obsolete' WHERE channel_id=?1 AND state='pending'",
                [channel],
            )?;
            tx.execute(
                "UPDATE discord_scan_state SET destination_thread_id=?2,generation=?3,policy=?4,initialized=0,
                   cursor_message_id=NULL,scan_upper_message_id=NULL,scan_before_message_id=NULL,
                   sync_incomplete=0,unattended_batches=0 WHERE channel_id=?1",
                params![channel, thread, commit.generation, commit.policy],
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
    if let DiscordPageProgress::Baseline { latest } = &commit.progress {
        if !state.initialized {
            tx.execute(
                "UPDATE discord_scan_state SET initialized=1,cursor_message_id=?2 WHERE channel_id=?1",
                params![channel, latest],
            )?;
        }
        tx.commit()?;
        return Ok(outcome);
    }
    if !state.initialized {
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
        if pending >= DISCORD_MAX_PENDING {
            outcome.dropped += 1;
            continue;
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO discord_notices(notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                discord_notification_id(channel, commit.generation, id),
                channel,
                commit.generation,
                commit.policy,
                id,
                notice.standing.as_str(),
                notice.direct_mention,
                thread,
            ],
        )?;
        if inserted == 0 {
            outcome.duplicates += 1;
        } else {
            outcome.inserted += 1;
            pending += 1;
        }
    }
    if outcome.dropped > 0 {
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

pub(crate) fn delivery_state(
    conn: &Connection,
    thread: &str,
) -> Result<Option<DiscordDeliveryState>, StorageError> {
    Ok(conn
        .query_row(
            "SELECT s.generation,s.unattended_batches,s.sync_incomplete,
                    (SELECT COUNT(*) FROM discord_notices n WHERE n.channel_id=s.channel_id
                       AND n.generation=s.generation AND n.policy=s.policy
                       AND n.destination_thread_id=?1 AND n.state='pending')
             FROM discord_scan_state s WHERE s.destination_thread_id=?1
               AND ?1 NOT IN (SELECT thread_id FROM thread_tombstones)
             ORDER BY s.generation DESC LIMIT 1",
            [thread],
            |r| {
                Ok(DiscordDeliveryState {
                    generation: r.get(0)?,
                    unattended_batches: r.get(1)?,
                    sync_incomplete: r.get(2)?,
                    pending: r.get(3)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn pending_destinations(
    conn: &Connection,
    after: &str,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT n.destination_thread_id FROM discord_notices n
           JOIN discord_scan_state s ON s.channel_id=n.channel_id AND s.generation=n.generation
             AND s.policy=n.policy AND s.destination_thread_id=n.destination_thread_id
         WHERE n.state='pending' AND n.destination_thread_id>?1
           AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
           AND NOT EXISTS (SELECT 1 FROM discord_scan_state newer
             WHERE newer.destination_thread_id=n.destination_thread_id AND newer.generation>s.generation)
         ORDER BY n.destination_thread_id LIMIT 20",
    )?;
    Ok(statement
        .query_map([after], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// Retire what the connection or the policy has left behind: a notice of an older
/// connection, or one judged under another policy version. Visibility is judged at
/// detection, so a policy that moved on may have hidden its author.
pub(crate) fn obsolete_stale(
    conn: &Connection,
    thread: &str,
    generation: u64,
    policy: u64,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        "UPDATE discord_notices SET state='obsolete'
         WHERE destination_thread_id=?1 AND state='pending' AND (generation<?2 OR (generation=?2 AND policy<>?3))",
        params![thread, generation, policy],
    )?)
}

fn row_notice(r: &rusqlite::Row<'_>) -> rusqlite::Result<(DiscordNotice, String)> {
    let standing: String = r.get(5)?;
    Ok((
        DiscordNotice {
            notification_id: r.get(0)?,
            channel_id: r.get(1)?,
            generation: r.get(2)?,
            policy: r.get(3)?,
            message_id: r.get(4)?,
            standing: DiscordNoticeStanding::General,
            direct_mention: r.get(6)?,
            destination_thread_id: r.get(7)?,
        },
        standing,
    ))
}

const NOTICE_COLUMNS: &str = "notification_id,channel_id,generation,policy,message_id,standing,direct_mention,destination_thread_id";

fn notice_of(
    (mut notice, standing): (DiscordNotice, String),
) -> Result<DiscordNotice, StorageError> {
    notice.standing = DiscordNoticeStanding::parse(&standing)
        .ok_or_else(|| StorageError::Serialization("discord notice standing".into()))?;
    Ok(notice)
}

/// Oldest first, only notices of exactly this connection and policy.
pub(crate) fn pending_notices(
    conn: &Connection,
    thread: &str,
    generation: u64,
    policy: u64,
    limit: usize,
) -> Result<Vec<DiscordNotice>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {NOTICE_COLUMNS} FROM discord_notices
         WHERE destination_thread_id=?1 AND state='pending' AND generation=?2 AND policy=?3
           AND ?1 NOT IN (SELECT thread_id FROM thread_tombstones)
         ORDER BY LENGTH(message_id),message_id LIMIT ?4"
    ))?;
    let rows = statement
        .query_map(
            params![
                thread,
                generation,
                policy,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            row_notice,
        )?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(notice_of).collect()
}

fn receipt_id(notice: &DiscordNotice) -> String {
    format!("{DISCORD_RECEIPT_PREFIX}{}", notice.notification_id)
}

/// The snapshot, the receipts and the adopted state of the notices in one transaction.
/// A notice that is not pending under exactly the claimed connection and policy fails the
/// whole batch; one already adopted is skipped, so a replay adopts nothing twice.
pub(crate) fn accept(
    conn: &Connection,
    claim: &DiscordNoticeClaim,
    write: SnapshotWrite,
    now_ns: i64,
) -> Result<Option<SnapshotReceipt>, StorageError> {
    let tx = immediate(conn)?;
    let record = &write.record;
    if record.run_id != claim.run_id || record.parent_run_id.is_some() || claim.notices.is_empty() {
        return Err(conflict("snapshot_destination_mismatch"));
    }
    let state = delivery_state(&tx, &claim.destination_thread_id)?
        .ok_or_else(|| conflict("destination_unknown"))?;
    if state.generation != claim.generation {
        return Err(conflict("stale_generation"));
    }
    let mut missing = Vec::new();
    for notice in &claim.notices {
        if notice.destination_thread_id != claim.destination_thread_id
            || notice.generation != claim.generation
            || notice.policy != claim.policy
        {
            return Err(conflict("stale_notice"));
        }
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT state,receipt_prompt_id FROM discord_notices WHERE notification_id=?1
                   AND destination_thread_id=?2 AND generation=?3 AND policy=?4",
                params![
                    notice.notification_id,
                    claim.destination_thread_id,
                    claim.generation,
                    claim.policy
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((state, None)) if state == "pending" => missing.push(notice),
            Some((state, Some(_))) if state == "adopted" => {}
            _ => return Err(conflict("stale_notice")),
        }
    }
    if missing.is_empty() {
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
    tx.execute(
        "UPDATE discord_scan_state SET unattended_batches=unattended_batches+1
         WHERE destination_thread_id=?1 AND generation=?2",
        params![claim.destination_thread_id, claim.generation],
    )?;
    tx.commit()?;
    Ok(Some(snapshot))
}

/// The owner acted (real input, explicit resume): adoption may run again and the
/// incomplete-sync flag is acknowledged.
pub(crate) fn reset_attention(conn: &Connection, thread: &str) -> Result<bool, StorageError> {
    Ok(conn.execute(
        "UPDATE discord_scan_state SET unattended_batches=0,sync_incomplete=0
         WHERE destination_thread_id=?1 AND (unattended_batches<>0 OR sync_incomplete<>0)",
        [thread],
    )? > 0)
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
