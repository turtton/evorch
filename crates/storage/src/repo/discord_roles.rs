use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::StorageError;
use crate::discord_notice::valid_id;
use crate::discord_role::*;

fn conflict(reason: &'static str) -> StorageError {
    StorageError::LaneDeliveryConflict(reason)
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

fn bad_pair(bot: &str, guild: &str) -> Result<(), StorageError> {
    if valid_id(bot) && valid_id(guild) {
        Ok(())
    } else {
        Err(StorageError::Serialization(
            "discord role: an ID is not a snowflake".into(),
        ))
    }
}

pub(crate) fn pause_state(
    conn: &Connection,
    bot: &str,
    guild: &str,
) -> Result<Option<DiscordRolePause>, StorageError> {
    let reason: Option<String> = conn
        .query_row(
            "SELECT reason FROM discord_role_pause WHERE bot_user_id=?1 AND guild_id=?2",
            params![bot, guild],
            |r| r.get(0),
        )
        .optional()?;
    // A reason this build does not know is still a stop: the safest reading is the one that needs
    // the owner.
    Ok(reason.map(|text| DiscordRolePause::parse(&text).unwrap_or(DiscordRolePause::Identity)))
}

fn pause(
    tx: &Connection,
    bot: &str,
    guild: &str,
    reason: DiscordRolePause,
    now: i64,
) -> Result<(), StorageError> {
    // The first cause stays: a later one does not hide it.
    tx.execute(
        "INSERT OR IGNORE INTO discord_role_pause(bot_user_id,guild_id,reason,paused_at) VALUES (?1,?2,?3,?4)",
        params![bot, guild, reason.as_str(), now],
    )?;
    Ok(())
}

/// A reservation of another core is an attempt whose request may have started: it ended in the
/// dark, so it is of unknown outcome and stops the role changes of its bot in its guild.
fn settle_orphans(conn: &Connection, core_epoch: &str, now: i64) -> Result<usize, StorageError> {
    let orphans: Vec<(i64, String, String)> = {
        let mut statement = conn.prepare(
            "SELECT attempt_id,bot_user_id,guild_id FROM discord_role_attempts WHERE state='reserved' AND core_epoch<>?1",
        )?;
        // A row that cannot be read is left out, not a reason to leave every other guild's orphan
        // unsettled (DC-4).
        statement
            .query_map([core_epoch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .filter_map(Result::ok)
            .collect()
    };
    for (attempt, bot, guild) in &orphans {
        conn.execute(
            "UPDATE discord_role_attempts SET state='unknown',settled_at=?2 WHERE attempt_id=?1 AND state='reserved'",
            params![attempt, now],
        )?;
        pause(conn, bot, guild, DiscordRolePause::OutcomeUnknown, now)?;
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

/// Every attempt of one bot in one guild that is still reserved, whichever core made it: the
/// owner's lifting of a stop after a recording failure closes them as unknown first, so that what
/// may have been changed while the ledger could not be written is never taken for "nothing".
pub(crate) fn settle_open_tx(
    conn: &Connection,
    bot: &str,
    guild: &str,
    now: i64,
) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let settled = tx.execute(
        "UPDATE discord_role_attempts SET state='unknown',settled_at=?3 WHERE state='reserved' AND bot_user_id=?1 AND guild_id=?2",
        params![bot, guild, now],
    )?;
    if settled > 0 {
        pause(&tx, bot, guild, DiscordRolePause::OutcomeUnknown, now)?;
    }
    tx.commit()?;
    Ok(settled)
}

/// Decide whether an attempt may be made and record it, in one transaction. The attempt exists
/// before its request starts, so a crash after that point still counts it. Reserving also retires
/// what the connections that have a rule for the role hold pending of the member, in the same
/// transaction: from here to the result, nothing of the member is delivered by them.
pub(crate) fn reserve(
    conn: &Connection,
    reservation: &DiscordRoleReservation,
    now: i64,
) -> Result<DiscordRoleReserve, StorageError> {
    reservation.validate()?;
    let tx = immediate(conn)?;
    settle_orphans(&tx, &reservation.core_epoch, now)?;
    let bot = reservation.bot_user_id.as_str();
    let guild = reservation.guild_id.as_str();
    if let Some(reason) = pause_state(&tx, bot, guild)? {
        tx.commit()?;
        return Ok(DiscordRoleReserve::Paused(reason));
    }
    // A call that already made an attempt for this person and role (a redelivery of the same call)
    // is never reserved again, whatever became of the first: it decided from the person as they
    // were then, and deciding again could turn the state around.
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_role_attempts WHERE call_id=?1 AND guild_id=?2 AND member_id=?3 AND role_id=?4)",
        params![reservation.call_id, guild, reservation.member_id, reservation.role_id],
        |r| r.get::<_, bool>(0),
    )? {
        tx.commit()?;
        return Ok(DiscordRoleReserve::Busy);
    }
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_role_attempts WHERE guild_id=?1 AND member_id=?2 AND role_id=?3 AND state IN ('reserved','unknown'))",
        params![guild, reservation.member_id, reservation.role_id],
        |r| r.get::<_, bool>(0),
    )? {
        tx.commit()?;
        return Ok(DiscordRoleReserve::Busy);
    }
    // Every attempt counts, whatever became of it and in whichever direction, and so does one
    // stamped in the future by a clock that went back: it is not shown to be old. Every parent of
    // the guild and every project of the bot counts with it.
    let spent: i64 = tx.query_row(
        "SELECT COUNT(*) FROM discord_role_attempts WHERE bot_user_id=?1 AND guild_id=?2 AND ?3 - reserved_at < ?4",
        params![bot, guild, now, DISCORD_ROLE_WINDOW_MS],
        |r| r.get(0),
    )?;
    if spent >= i64::from(DISCORD_ROLE_LIMIT) {
        tx.commit()?;
        return Ok(DiscordRoleReserve::BudgetExhausted);
    }
    // A reservation older than the window that nobody settled is a request whose result could not
    // be written down: nothing says it did not go out. It is of unknown outcome, which stops the
    // scope, whichever connection asks.
    let unsettled = tx.execute(
        "UPDATE discord_role_attempts SET state='unknown',settled_at=?3 WHERE state='reserved' AND bot_user_id=?1 AND guild_id=?2",
        params![bot, guild, now],
    )?;
    if unsettled > 0 {
        pause(&tx, bot, guild, DiscordRolePause::OutcomeUnknown, now)?;
        tx.commit()?;
        return Ok(DiscordRoleReserve::Paused(DiscordRolePause::OutcomeUnknown));
    }
    tx.execute(
        "INSERT INTO discord_role_attempts(bot_user_id,guild_id,member_id,role_id,assigned,channel_id,generation,policy,call_id,core_epoch,reserved_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            bot,
            guild,
            reservation.member_id,
            reservation.role_id,
            reservation.assigned,
            reservation.channel_id,
            reservation.generation,
            reservation.policy,
            reservation.call_id,
            reservation.core_epoch,
            now,
        ],
    )?;
    let attempt_id = tx.last_insert_rowid();
    for channel in &reservation.quiet_channels {
        tx.execute(
            "INSERT OR IGNORE INTO discord_role_attempt_channels(attempt_id,channel_id) VALUES (?1,?2)",
            params![attempt_id, channel],
        )?;
        // The pending notices the person is behind, as the author of a message or as the creator or
        // the starter of the thread a notice belongs to (the thread row holds them), are gone for good.
        tx.execute(
            "UPDATE discord_notices SET state='obsolete' WHERE state='pending' AND channel_id=?1
               AND (author_id=?2 OR EXISTS (SELECT 1 FROM discord_threads t
                WHERE t.channel_id=discord_notices.channel_id AND t.generation=discord_notices.generation
                  AND t.thread_id=discord_notices.thread_id AND (t.creator_id=?2 OR t.starter_id=?2)))",
            params![channel, reservation.member_id],
        )?;
        // So are the work candidates of the intake that stand for them and no lead has taken yet.
        super::discord_candidates::retire_of_person_in(&tx, channel, &reservation.member_id)?;
        // From now until the change is undone and confirmed, whatever the person wrote is quiet,
        // however late it is scanned.
        tx.execute(
            "INSERT OR IGNORE INTO discord_role_quiet(guild_id,channel_id,member_id,role_id,from_ms,opened_by)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![guild, channel, reservation.member_id, reservation.role_id, now, attempt_id],
        )?;
    }
    tx.commit()?;
    Ok(DiscordRoleReserve::Reserved { attempt_id })
}

/// Record what became of a reserved attempt, and the stop it causes, together.
pub(crate) fn settle(
    conn: &Connection,
    attempt_id: i64,
    result: DiscordRoleResult,
    now: i64,
) -> Result<(), StorageError> {
    let tx = immediate(conn)?;
    let (bot, guild, member, role, assigned): (String, String, String, String, bool) = tx
        .query_row(
            "SELECT bot_user_id,guild_id,member_id,role_id,assigned FROM discord_role_attempts WHERE attempt_id=?1 AND state='reserved'",
            [attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
        // Another core already settled it as unknown, or it never existed.
        .ok_or_else(|| conflict("attempt_not_reserved"))?;
    let (state, stop) = match result {
        DiscordRoleResult::Applied => ("applied", None),
        DiscordRoleResult::NotApplied => ("not_applied", None),
        DiscordRoleResult::NotAppliedPaused(reason) => ("not_applied", Some(reason)),
        DiscordRoleResult::Unknown => ("unknown", Some(DiscordRolePause::OutcomeUnknown)),
    };
    tx.execute(
        "UPDATE discord_role_attempts SET state=?2,settled_at=?3 WHERE attempt_id=?1",
        params![attempt_id, state, now],
    )?;
    if let Some(reason) = stop {
        pause(&tx, &bot, &guild, reason, now)?;
    }
    match result {
        // The role is gone from the person, confirmed: their quiet period ends here, and what was
        // written before it stays quiet however late it is scanned.
        DiscordRoleResult::Applied if !assigned => {
            tx.execute(
                "UPDATE discord_role_quiet SET until_ms=MAX(from_ms,?4)
                 WHERE guild_id=?1 AND member_id=?2 AND role_id=?3 AND until_ms IS NULL",
                params![guild, member, role, now],
            )?;
            // The role is gone from the person, so a period that a rule's absence closed has nothing to
            // take up again if the rule comes back.
            tx.execute(
                "UPDATE discord_role_quiet SET reopen_on_rule=0
                 WHERE guild_id=?1 AND member_id=?2 AND role_id=?3",
                params![guild, member, role],
            )?;
        }
        // Discord certainly did not change them: the period this attempt opened never was one.
        DiscordRoleResult::NotApplied | DiscordRoleResult::NotAppliedPaused(_) => {
            tx.execute(
                "DELETE FROM discord_role_quiet WHERE opened_by=?1 AND until_ms IS NULL",
                [attempt_id],
            )?;
            tx.execute(
                "UPDATE discord_role_quiet SET reopen_on_rule=0 WHERE opened_by=?1",
                [attempt_id],
            )?;
        }
        // Given and confirmed stays open (the role is held); unknown stays open until the owner
        // looks.
        DiscordRoleResult::Applied | DiscordRoleResult::Unknown => {}
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn pause_roles(
    conn: &Connection,
    bot: &str,
    guild: &str,
    reason: DiscordRolePause,
    now: i64,
) -> Result<(), StorageError> {
    bad_pair(bot, guild)?;
    let tx = immediate(conn)?;
    pause(&tx, bot, guild, reason, now)?;
    tx.commit()?;
    Ok(())
}

/// The owner lifts the stop. Whatever is still reserved in the scope is closed as unknown first, in
/// the same transaction, and then every attempt of unknown outcome of the scope is closed as looked
/// at: the owner is checking Discord, and nothing is sent again by itself. Nothing is re-applied or
/// reversed: a new call decides again from the member as Discord shows them.
pub(crate) fn reenable(
    conn: &Connection,
    bot: &str,
    guild: &str,
    now: i64,
) -> Result<bool, StorageError> {
    bad_pair(bot, guild)?;
    let tx = immediate(conn)?;
    // A stop that is not there lifts nothing, and what is reserved or unknown stays as it was:
    // closing them here would turn a call that is still in flight into an unknown one.
    if tx
        .query_row(
            "SELECT 1 FROM discord_role_pause WHERE bot_user_id=?1 AND guild_id=?2",
            params![bot, guild],
            |_| Ok(()),
        )
        .optional()?
        .is_none()
    {
        return Ok(false);
    }
    tx.execute(
        "UPDATE discord_role_attempts SET state='unknown',settled_at=?3 WHERE state='reserved' AND bot_user_id=?1 AND guild_id=?2",
        params![bot, guild, now],
    )?;
    tx.execute(
        "UPDATE discord_role_attempts SET state='reconciled' WHERE state='unknown' AND bot_user_id=?1 AND guild_id=?2",
        params![bot, guild],
    )?;
    // What the owner looked at is no longer unsure: the periods those attempts opened end now, and
    // what was written meanwhile stays quiet.
    tx.execute(
        "UPDATE discord_role_quiet SET until_ms=MAX(from_ms,?3) WHERE until_ms IS NULL AND opened_by IN
           (SELECT attempt_id FROM discord_role_attempts WHERE bot_user_id=?1 AND guild_id=?2 AND state='reconciled')",
        params![bot, guild, now],
    )?;
    tx.execute(
        "UPDATE discord_role_quiet SET reopen_on_rule=0 WHERE reopen_on_rule=1 AND opened_by IN
           (SELECT attempt_id FROM discord_role_attempts WHERE bot_user_id=?1 AND guild_id=?2 AND state='reconciled')",
        params![bot, guild],
    )?;
    let lifted = tx.execute(
        "DELETE FROM discord_role_pause WHERE bot_user_id=?1 AND guild_id=?2",
        params![bot, guild],
    )? > 0;
    tx.commit()?;
    Ok(lifted)
}

const DISCORD_EPOCH_MS: i64 = 1_420_070_400_000;

/// The time a snowflake carries, in milliseconds since the Unix epoch.
pub(crate) fn snowflake_ms(id: &str) -> Option<i64> {
    let number: u64 = id.parse().ok()?;
    i64::try_from(number >> 22)
        .ok()?
        .checked_add(DISCORD_EPOCH_MS)
}

/// Whether what `author` wrote in `channel`'s connection must not be noticed because of a role
/// change for them: one is reserved or of unknown outcome now, or the message (`message_id`, whose
/// time is compared) was written in a period that one kept them quiet.
pub(crate) fn author_quiet(
    conn: &Connection,
    channel: &str,
    author: &str,
    message_id: &str,
) -> Result<bool, StorageError> {
    author_quiet_at(conn, channel, author, snowflake_ms(message_id))
}

/// [`author_quiet`] for something that happened at `at` (Unix milliseconds). `None` is a time that is
/// not known: it cannot be shown to be outside a period, so it is quiet when the person has had any.
pub(crate) fn author_quiet_at(
    conn: &Connection,
    channel: &str,
    author: &str,
    at: Option<i64>,
) -> Result<bool, StorageError> {
    if super::discord_notices::author_held_back(conn, channel, author)? {
        return Ok(true);
    }
    let Some(at) = at else {
        return Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM discord_role_quiet WHERE channel_id=?1 AND member_id=?2)",
            params![channel, author],
            |r| r.get(0),
        )?);
    };
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM discord_role_quiet WHERE channel_id=?1 AND member_id=?2
           AND from_ms<=?3 AND (until_ms IS NULL OR ?3<=until_ms))",
        params![channel, author, at],
        |r| r.get(0),
    )?)
}

/// People a look just showed with the roles they hold: an open quiet period of a role they do not
/// hold ends now, unless a change for them is still under way, or an attempt for them was reserved or
/// settled at or after the look began (what the look saw may be older than it, and the period it
/// would close may be the one a later attempt opened or confirmed). It keeps a role taken away by
/// somebody else from keeping a person quiet for ever. Runs in the caller's transaction.
pub(crate) fn observe_in(
    conn: &Connection,
    channel: &str,
    observation: &DiscordRoleObservation,
) -> Result<usize, StorageError> {
    let mut ended = 0;
    for (member, roles) in &observation.members {
        if !valid_id(member) || roles.iter().any(|role| !valid_id(role)) {
            continue;
        }
        let held = serde_json::to_string(roles).unwrap_or_else(|_| "[]".into());
        ended += conn.execute(
            "UPDATE discord_role_quiet SET until_ms=MAX(from_ms,?4)
             WHERE channel_id=?1 AND member_id=?2 AND until_ms IS NULL
               AND role_id NOT IN (SELECT value FROM json_each(?3))
               AND NOT EXISTS (SELECT 1 FROM discord_role_attempts a
                 WHERE a.guild_id=discord_role_quiet.guild_id AND a.member_id=discord_role_quiet.member_id
                   AND a.role_id=discord_role_quiet.role_id
                   AND (a.state IN ('reserved','unknown') OR a.reserved_at>=?5 OR a.settled_at>=?5))",
            params![channel, member, held, observation.now_ms, observation.since_ms],
        )?;
        // A real absence also settles a period that a rule's absence closed: it is not taken up again.
        conn.execute(
            "UPDATE discord_role_quiet SET reopen_on_rule=0
             WHERE channel_id=?1 AND member_id=?2 AND reopen_on_rule=1
               AND role_id NOT IN (SELECT value FROM json_each(?3))
               AND NOT EXISTS (SELECT 1 FROM discord_role_attempts a
                 WHERE a.guild_id=discord_role_quiet.guild_id AND a.member_id=discord_role_quiet.member_id
                   AND a.role_id=discord_role_quiet.role_id
                   AND (a.state IN ('reserved','unknown') OR a.reserved_at>=?4 OR a.settled_at>=?4))",
            params![channel, member, held, observation.since_ms],
        )?;
    }
    Ok(ended)
}

/// The parent's rules now: `quieting_roles` are the roles it keeps quiet (the owner's chosen one, and
/// those with an `ignore` or `blocked` rule). A role that is not among them any more has its open
/// periods end at `now`, marked as ended by the rule's absence: it is not a look at anybody, what was
/// written before `now` stays quiet however late it is scanned, and what is written after is not held
/// back by a period of a rule that is gone. When the rule comes back, such a period is taken up again
/// from `now` as a new one (what was written while there was no rule stays noticed), unless the person
/// was meanwhile shown to be without the role (released, looked at, or looked at by the owner).
pub(crate) fn apply_rules(
    conn: &Connection,
    channel: &str,
    quieting_roles: &[String],
    now: i64,
) -> Result<usize, StorageError> {
    if quieting_roles.iter().any(|role| !valid_id(role)) {
        return Err(StorageError::Serialization(
            "discord role: an ID is not a snowflake".into(),
        ));
    }
    let kept = serde_json::to_string(quieting_roles).unwrap_or_else(|_| "[]".into());
    let tx = immediate(conn)?;
    let ended = tx.execute(
        "UPDATE discord_role_quiet SET until_ms=MAX(from_ms,?3),reopen_on_rule=1
         WHERE channel_id=?1 AND until_ms IS NULL AND role_id NOT IN (SELECT value FROM json_each(?2))",
        params![channel, kept, now],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO discord_role_quiet(guild_id,channel_id,member_id,role_id,from_ms,opened_by)
         SELECT guild_id,channel_id,member_id,role_id,?3,opened_by FROM discord_role_quiet
          WHERE channel_id=?1 AND reopen_on_rule=1 AND role_id IN (SELECT value FROM json_each(?2))",
        params![channel, kept, now],
    )?;
    tx.execute(
        "UPDATE discord_role_quiet SET reopen_on_rule=0
         WHERE channel_id=?1 AND reopen_on_rule=1 AND role_id IN (SELECT value FROM json_each(?2))",
        params![channel, kept],
    )?;
    tx.commit()?;
    Ok(ended)
}

/// [`observe_in`] in a transaction of its own, for a look that has nothing else to commit.
pub(crate) fn observe_members(
    conn: &Connection,
    channel: &str,
    observation: &DiscordRoleObservation,
) -> Result<usize, StorageError> {
    let tx = immediate(conn)?;
    let ended = observe_in(&tx, channel, observation)?;
    tx.commit()?;
    Ok(ended)
}

/// The members whose notices `channel`'s connection holds back now: a role change for them is
/// reserved, or of unknown outcome, and the connection has a rule for the role.
pub(crate) fn quiet_members(conn: &Connection, channel: &str) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT a.member_id FROM discord_role_attempts a
           JOIN discord_role_attempt_channels c ON c.attempt_id=a.attempt_id
         WHERE c.channel_id=?1 AND a.state IN ('reserved','unknown')",
    )?;
    Ok(statement
        .query_map([channel], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn attempts(
    conn: &Connection,
    guild: &str,
) -> Result<Vec<DiscordRoleAttempt>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT attempt_id,member_id,role_id,assigned,state,reserved_at FROM discord_role_attempts WHERE guild_id=?1 ORDER BY attempt_id",
    )?;
    let rows = statement
        .query_map([guild], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(
            |(attempt_id, member_id, role_id, assigned, state, reserved_at)| {
                Ok(DiscordRoleAttempt {
                    attempt_id,
                    member_id,
                    role_id,
                    assigned,
                    state: DiscordRoleAttemptState::parse(&state)
                        .ok_or_else(|| StorageError::Serialization("discord role state".into()))?,
                    reserved_at,
                })
            },
        )
        .collect()
}
