use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::StorageError;
use crate::discord_notice::valid_id;
use crate::discord_reply::*;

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
            "discord reply: an ID is not a snowflake".into(),
        ))
    }
}

pub(crate) fn pause_state(
    conn: &Connection,
    bot: &str,
    channel: &str,
) -> Result<Option<DiscordReplyPause>, StorageError> {
    let reason: Option<String> = conn
        .query_row(
            "SELECT reason FROM discord_reply_pause WHERE bot_user_id=?1 AND channel_id=?2",
            params![bot, channel],
            |r| r.get(0),
        )
        .optional()?;
    // A reason this build does not know is still a stop: the safest reading is the one
    // that needs the owner.
    Ok(reason.map(|text| DiscordReplyPause::parse(&text).unwrap_or(DiscordReplyPause::Identity)))
}

fn pause(
    tx: &Connection,
    bot: &str,
    channel: &str,
    reason: DiscordReplyPause,
    now: i64,
) -> Result<(), StorageError> {
    // The first cause stays: a later one does not hide it.
    tx.execute(
        "INSERT OR IGNORE INTO discord_reply_pause(bot_user_id,channel_id,reason,paused_at) VALUES (?1,?2,?3,?4)",
        params![bot, channel, reason.as_str(), now],
    )?;
    Ok(())
}

/// A reservation of another core is an attempt whose POST may have started: it ended in
/// the dark, so it is of unknown outcome and stops the replies of its bot in its channel.
pub(crate) fn settle_orphans(
    conn: &Connection,
    core_epoch: &str,
    now: i64,
) -> Result<usize, StorageError> {
    let orphans: Vec<(i64, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT attempt_id,bot_user_id,channel_id FROM discord_reply_attempts WHERE state='reserved' AND core_epoch<>?1",
        )?;
        statement
            .query_map([core_epoch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    for (attempt, bot, channel) in &orphans {
        conn.execute(
            "UPDATE discord_reply_attempts SET state='unknown',settled_at=?2 WHERE attempt_id=?1 AND state='reserved'",
            params![attempt, now],
        )?;
        pause(conn, bot, channel, DiscordReplyPause::OutcomeUnknown, now)?;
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

/// Every attempt of one bot in one channel that is still reserved, whichever core made it:
/// the owner's re-enabling after a recording failure closes them as unknown (which stops the
/// bot's replies, then lifted by the re-enabling itself). Other bindings are untouched.
pub(crate) fn settle_open_tx(
    conn: &Connection,
    bot: &str,
    channel: &str,
    now: i64,
) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let settled = tx.execute(
        "UPDATE discord_reply_attempts SET state='unknown',settled_at=?3 WHERE state='reserved' AND bot_user_id=?1 AND channel_id=?2",
        params![bot, channel, now],
    )?;
    if settled > 0 {
        pause(&tx, bot, channel, DiscordReplyPause::OutcomeUnknown, now)?;
    }
    tx.commit()?;
    Ok(settled)
}

/// Decide whether an attempt may be made and record it, in one transaction. The attempt
/// exists before its POST starts, so a crash after that point still counts it.
pub(crate) fn reserve(
    conn: &Connection,
    reservation: &DiscordReplyReservation,
    now: i64,
) -> Result<DiscordReplyReserve, StorageError> {
    reservation.validate()?;
    let tx = immediate(conn)?;
    settle_orphans(&tx, &reservation.core_epoch, now)?;
    let bot = reservation.bot_user_id.as_str();
    let channel = reservation.channel_id.as_str();
    if let Some(reason) = pause_state(&tx, bot, channel)? {
        tx.commit()?;
        return Ok(DiscordReplyReserve::Paused(reason));
    }
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_reply_attempts WHERE channel_id=?1 AND target_message_id=?2 AND state IN ('reserved','sent','unknown'))",
        params![channel, reservation.target_message_id],
        |r| r.get::<_, bool>(0),
    )? {
        tx.commit()?;
        return Ok(DiscordReplyReserve::TargetTaken);
    }
    if reservation.mode == DiscordReplyMode::Auto {
        // Every attempt counts, whatever became of it, and so does one stamped in the
        // future by a clock that went back: it is not shown to be old.
        let spent: i64 = tx.query_row(
            "SELECT COUNT(*) FROM discord_reply_attempts WHERE bot_user_id=?1 AND channel_id=?2 AND mode='auto' AND ?3 - reserved_at < ?4",
            params![bot, channel, now, DISCORD_REPLY_WINDOW_MS],
            |r| r.get(0),
        )?;
        if spent >= i64::from(DISCORD_AUTO_REPLY_LIMIT) {
            tx.commit()?;
            return Ok(DiscordReplyReserve::BudgetExhausted);
        }
    }
    tx.execute(
        "INSERT INTO discord_reply_attempts(bot_user_id,channel_id,generation,policy,target_message_id,digest,mode,core_epoch,reserved_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            bot,
            channel,
            reservation.generation,
            reservation.policy,
            reservation.target_message_id,
            reservation.digest,
            reservation.mode.as_str(),
            reservation.core_epoch,
            now,
        ],
    )?;
    let attempt_id = tx.last_insert_rowid();
    tx.commit()?;
    Ok(DiscordReplyReserve::Reserved { attempt_id })
}

/// Record what became of a reserved attempt, and the stop it causes, together.
pub(crate) fn settle(
    conn: &Connection,
    attempt_id: i64,
    result: DiscordReplyResult,
    now: i64,
) -> Result<(), StorageError> {
    let tx = immediate(conn)?;
    let (bot, channel): (String, String) = tx
        .query_row(
            "SELECT bot_user_id,channel_id FROM discord_reply_attempts WHERE attempt_id=?1 AND state='reserved'",
            [attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        // Another core already settled it as unknown, or it never existed.
        .ok_or_else(|| conflict("attempt_not_reserved"))?;
    let (state, stop) = match result {
        DiscordReplyResult::Sent => ("sent", None),
        DiscordReplyResult::NotDelivered => ("not_delivered", None),
        DiscordReplyResult::NotDeliveredPaused(reason) => ("not_delivered", Some(reason)),
        DiscordReplyResult::Unknown => ("unknown", Some(DiscordReplyPause::OutcomeUnknown)),
    };
    tx.execute(
        "UPDATE discord_reply_attempts SET state=?2,settled_at=?3 WHERE attempt_id=?1",
        params![attempt_id, state, now],
    )?;
    if let Some(reason) = stop {
        pause(&tx, &bot, &channel, reason, now)?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn pause_replies(
    conn: &Connection,
    bot: &str,
    channel: &str,
    reason: DiscordReplyPause,
    now: i64,
) -> Result<(), StorageError> {
    bad_pair(bot, channel)?;
    let tx = immediate(conn)?;
    pause(&tx, bot, channel, reason, now)?;
    tx.commit()?;
    Ok(())
}

/// The owner re-enables replies. A target whose outcome is unknown stays taken.
pub(crate) fn reenable(conn: &Connection, bot: &str, channel: &str) -> Result<bool, StorageError> {
    bad_pair(bot, channel)?;
    Ok(conn.execute(
        "DELETE FROM discord_reply_pause WHERE bot_user_id=?1 AND channel_id=?2",
        params![bot, channel],
    )? > 0)
}

pub(crate) fn attempts(
    conn: &Connection,
    channel: &str,
) -> Result<Vec<DiscordReplyAttempt>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT attempt_id,target_message_id,mode,state,reserved_at,generation,policy FROM discord_reply_attempts WHERE channel_id=?1 ORDER BY attempt_id",
    )?;
    let rows = statement
        .query_map([channel], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(
            |(attempt_id, target, mode, state, reserved_at, generation, policy)| {
                Ok(DiscordReplyAttempt {
                    attempt_id,
                    target_message_id: target,
                    mode: if mode == "auto" {
                        DiscordReplyMode::Auto
                    } else {
                        DiscordReplyMode::Confirmed
                    },
                    state: DiscordReplyAttemptState::parse(&state)
                        .ok_or_else(|| StorageError::Serialization("discord reply state".into()))?,
                    reserved_at,
                    generation: u64::try_from(generation).unwrap_or(0),
                    policy: u64::try_from(policy).unwrap_or(0),
                })
            },
        )
        .collect()
}
