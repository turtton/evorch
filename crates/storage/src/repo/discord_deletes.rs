use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::StorageError;
use crate::discord_delete::*;
use crate::discord_notice::valid_id;

fn conflict(reason: &'static str) -> StorageError {
    StorageError::LaneDeliveryConflict(reason)
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

fn bad_pair(bot: &str, channel: &str) -> Result<(), StorageError> {
    if valid_id(bot) && valid_id(channel) {
        Ok(())
    } else {
        Err(StorageError::Serialization(
            "discord delete: an ID is not a snowflake".into(),
        ))
    }
}

pub(crate) fn pause_state(
    conn: &Connection,
    bot: &str,
    channel: &str,
) -> Result<Option<DiscordDeletePause>, StorageError> {
    let reason: Option<String> = conn
        .query_row(
            "SELECT reason FROM discord_delete_pause WHERE bot_user_id=?1 AND channel_id=?2",
            params![bot, channel],
            |r| r.get(0),
        )
        .optional()?;
    // A reason this build does not know is still a stop: the safest reading is the one that needs
    // the owner.
    Ok(reason.map(|text| DiscordDeletePause::parse(&text).unwrap_or(DiscordDeletePause::Identity)))
}

fn pause(
    tx: &Connection,
    bot: &str,
    channel: &str,
    reason: DiscordDeletePause,
    now: i64,
) -> Result<(), StorageError> {
    // The first cause stays: a later one does not hide it.
    tx.execute(
        "INSERT OR IGNORE INTO discord_delete_pause(bot_user_id,channel_id,reason,paused_at) VALUES (?1,?2,?3,?4)",
        params![bot, channel, reason.as_str(), now],
    )?;
    Ok(())
}

/// A reservation of another core is an attempt whose DELETE may have started: it ended in the
/// dark, so it is of unknown outcome and stops the deletions of its bot in its parent.
pub(crate) fn settle_orphans(
    conn: &Connection,
    core_epoch: &str,
    now: i64,
) -> Result<usize, StorageError> {
    let orphans: Vec<(i64, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT attempt_id,bot_user_id,channel_id FROM discord_delete_attempts WHERE state='reserved' AND core_epoch<>?1",
        )?;
        statement
            .query_map([core_epoch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    for (attempt, bot, channel) in &orphans {
        conn.execute(
            "UPDATE discord_delete_attempts SET state='unknown',settled_at=?2 WHERE attempt_id=?1 AND state='reserved'",
            params![attempt, now],
        )?;
        pause(conn, bot, channel, DiscordDeletePause::OutcomeUnknown, now)?;
    }
    Ok(orphans.len())
}

pub(crate) fn settle_orphans_tx(
    conn: &Connection,
    core_epoch: &str,
    now: i64,
) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let settled = settle_orphans(&tx, core_epoch, now)?;
    tx.commit()?;
    Ok(settled)
}

/// Every attempt of one bot in one parent that is still reserved, whichever core made it: the
/// owner's lifting of a stop after a recording failure closes them as unknown first, so that what
/// may have been deleted while the ledger could not be written is never taken for "nothing".
pub(crate) fn settle_open_tx(
    conn: &Connection,
    bot: &str,
    channel: &str,
    now: i64,
) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let settled = tx.execute(
        "UPDATE discord_delete_attempts SET state='unknown',settled_at=?3 WHERE state='reserved' AND bot_user_id=?1 AND channel_id=?2",
        params![bot, channel, now],
    )?;
    if settled > 0 {
        pause(&tx, bot, channel, DiscordDeletePause::OutcomeUnknown, now)?;
    }
    tx.commit()?;
    Ok(settled)
}

/// Decide whether an attempt may be made and record it, in one transaction. The attempt exists
/// before its DELETE starts, so a crash after that point still counts it.
pub(crate) fn reserve(
    conn: &Connection,
    reservation: &DiscordDeleteReservation,
    now: i64,
) -> Result<DiscordDeleteReserve, StorageError> {
    reservation.validate()?;
    let tx = immediate(conn)?;
    settle_orphans(&tx, &reservation.core_epoch, now)?;
    let bot = reservation.bot_user_id.as_str();
    let channel = reservation.channel_id.as_str();
    if let Some(reason) = pause_state(&tx, bot, channel)? {
        tx.commit()?;
        return Ok(DiscordDeleteReserve::Paused(reason));
    }
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_delete_attempts WHERE target_channel_id=?1 AND target_message_id=?2 AND state IN ('reserved','deleted','unknown'))",
        params![reservation.target_channel_id, reservation.target_message_id],
        |r| r.get::<_, bool>(0),
    )? {
        tx.commit()?;
        return Ok(DiscordDeleteReserve::TargetTaken);
    }
    // Every attempt counts, whatever became of it, and so does one stamped in the future by a clock
    // that went back: it is not shown to be old. The parent's threads count with the parent.
    let spent: i64 = tx.query_row(
        "SELECT COUNT(*) FROM discord_delete_attempts WHERE bot_user_id=?1 AND channel_id=?2 AND ?3 - reserved_at < ?4",
        params![bot, channel, now, DISCORD_DELETE_WINDOW_MS],
        |r| r.get(0),
    )?;
    if spent >= i64::from(DISCORD_DELETE_LIMIT) {
        tx.commit()?;
        return Ok(DiscordDeleteReserve::BudgetExhausted);
    }
    // A reservation older than the window that nobody settled is a DELETE whose result could not be
    // written down (the core that made it could not write the result or the stop, and is still
    // running or was restarted as the same core): nothing says it did not go out. It is of unknown
    // outcome, which stops the scope, whichever connection asks and whatever the connection that
    // made it remembers.
    let unsettled = tx.execute(
        "UPDATE discord_delete_attempts SET state='unknown',settled_at=?3 WHERE state='reserved' AND bot_user_id=?1 AND channel_id=?2",
        params![bot, channel, now],
    )?;
    if unsettled > 0 {
        pause(&tx, bot, channel, DiscordDeletePause::OutcomeUnknown, now)?;
        tx.commit()?;
        return Ok(DiscordDeleteReserve::Paused(
            DiscordDeletePause::OutcomeUnknown,
        ));
    }
    tx.execute(
        "INSERT INTO discord_delete_attempts(bot_user_id,channel_id,target_channel_id,generation,policy,target_message_id,call_id,core_epoch,reserved_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            bot,
            channel,
            reservation.target_channel_id,
            reservation.generation,
            reservation.policy,
            reservation.target_message_id,
            reservation.call_id,
            reservation.core_epoch,
            now,
        ],
    )?;
    let attempt_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(DiscordDeleteReserve::Reserved { attempt_id })
}

/// Record what became of a reserved attempt, and the stop it causes, together.
pub(crate) fn settle(
    conn: &Connection,
    attempt_id: i64,
    result: DiscordDeleteResult,
    now: i64,
) -> Result<(), StorageError> {
    let tx = immediate(conn)?;
    let (bot, channel): (String, String) = tx
        .query_row(
            "SELECT bot_user_id,channel_id FROM discord_delete_attempts WHERE attempt_id=?1 AND state='reserved'",
            [attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        // Another core already settled it as unknown, or it never existed.
        .ok_or_else(|| conflict("attempt_not_reserved"))?;
    let (state, stop) = match result {
        DiscordDeleteResult::Deleted => ("deleted", None),
        DiscordDeleteResult::NotDeleted => ("not_deleted", None),
        DiscordDeleteResult::NotDeletedPaused(reason) => ("not_deleted", Some(reason)),
        DiscordDeleteResult::Unknown => ("unknown", Some(DiscordDeletePause::OutcomeUnknown)),
    };
    tx.execute(
        "UPDATE discord_delete_attempts SET state=?2,settled_at=?3 WHERE attempt_id=?1",
        params![attempt_id, state, now],
    )?;
    if let Some(reason) = stop {
        pause(&tx, &bot, &channel, reason, now)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn pause_deletes(
    conn: &Connection,
    bot: &str,
    channel: &str,
    reason: DiscordDeletePause,
    now: i64,
) -> Result<(), StorageError> {
    bad_pair(bot, channel)?;
    let tx = immediate(conn)?;
    pause(&tx, bot, channel, reason, now)?;
    tx.commit()?;
    Ok(())
}

/// The owner lifts the stop. Whatever is still reserved in the scope is closed as unknown first, in
/// the same transaction (the owner is looking at Discord, and nothing can tell a DELETE that went
/// out from one that did not), and a target whose outcome is unknown stays taken.
pub(crate) fn reenable(
    conn: &Connection,
    bot: &str,
    channel: &str,
    now: i64,
) -> Result<bool, StorageError> {
    bad_pair(bot, channel)?;
    let tx = immediate(conn)?;
    // A stop that is not there lifts nothing, and what is reserved or unknown stays as it was:
    // closing them here would turn a call that is still in flight into an unknown one.
    if tx
        .query_row(
            "SELECT 1 FROM discord_delete_pause WHERE bot_user_id=?1 AND channel_id=?2",
            params![bot, channel],
            |_| Ok(()),
        )
        .optional()?
        .is_none()
    {
        return Ok(false);
    }
    tx.execute(
        "UPDATE discord_delete_attempts SET state='unknown',settled_at=?3 WHERE state='reserved' AND bot_user_id=?1 AND channel_id=?2",
        params![bot, channel, now],
    )?;
    let lifted = tx.execute(
        "DELETE FROM discord_delete_pause WHERE bot_user_id=?1 AND channel_id=?2",
        params![bot, channel],
    )? > 0;
    tx.commit()?;
    Ok(lifted)
}

pub(crate) fn attempts(
    conn: &Connection,
    channel: &str,
) -> Result<Vec<DiscordDeleteAttempt>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT attempt_id,target_channel_id,target_message_id,state,reserved_at FROM discord_delete_attempts WHERE channel_id=?1 ORDER BY attempt_id",
    )?;
    let rows = statement
        .query_map([channel], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(
            |(attempt_id, target_channel_id, target_message_id, state, reserved_at)| {
                Ok(DiscordDeleteAttempt {
                    attempt_id,
                    target_channel_id,
                    target_message_id,
                    state: DiscordDeleteAttemptState::parse(&state).ok_or_else(|| {
                        StorageError::Serialization("discord delete state".into())
                    })?,
                    reserved_at,
                })
            },
        )
        .collect()
}
