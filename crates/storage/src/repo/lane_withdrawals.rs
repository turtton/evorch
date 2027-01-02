//! What a withdrawal of undelivered lane instructions leaves behind (ADR 0044 §5): a notice to
//! the lane's lead, or, when it cannot be told, a record that is listed while it exists. The
//! records an update collected start as `not_yet` and are told once delivery starts.
use event_bus::lane::{LaneNotification, LaneNotificationKind, WithdrawalCause};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::StorageError;
use crate::lane_delivery::{
    LaneWithdrawalRow, LaneWithdrawalRowNotice, MAX_LANE_WITHDRAWAL_REASON,
};
use crate::lanes::{LaneRecord, lane_id_is_nameable};
use crate::repo::lane_delivery::column;

// The only reasons a record holds: fixed text, never stored or user data.
const NO_LEAD: &str = "the lane has no lead";
const LINK_ENDED: &str = "the link to the lead's core has ended";
const LEAD_DELETED: &str = "the lead's thread was deleted";
const NOT_WRITTEN: &str = "the notice could not be written";

/// One withdrawal to report.
struct Withdrawal<'a> {
    lane_id: &'a str,
    lane_thread_id: &'a str,
    /// The lane's revision now, which its notice carries.
    management_revision: u64,
    count: u64,
    cause: WithdrawalCause,
    change_revision: u64,
    at_ns: i64,
}

/// Where a notice was written.
enum Sent {
    /// The outbox of a lead of this core.
    Outbox,
    /// The journal of a lead on another core.
    Journal,
}

/// Why a notice was not written.
enum Failure {
    /// The stored data makes it impossible; writing it again cannot succeed.
    Data,
    /// The database failed; the transaction has to fail with it.
    Database,
}

fn withdrawal_failure(error: &StorageError) -> Failure {
    let data = error.is_data_decode_error()
        || match error {
            StorageError::SecretDetected { .. }
            | StorageError::Tombstoned { .. }
            | StorageError::LaneDeliveryConflict(_)
            | StorageError::StaleRevision { .. }
            | StorageError::LaneNotFound { .. } => true,
            StorageError::Sqlite(error) => {
                error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
            }
            _ => false,
        };
    if data {
        Failure::Data
    } else {
        Failure::Database
    }
}

/// Writes the notice of `withdrawal` to `lead` all or nothing. `false` when the stored data
/// makes it impossible. `suffix` tells apart withdrawals of one cause and change revision.
fn notify(
    conn: &Connection,
    withdrawal: &Withdrawal<'_>,
    lead: &str,
    suffix: Option<&str>,
) -> Result<bool, StorageError> {
    let notice = LaneNotification {
        notification_id: String::new(),
        lane_id: withdrawal.lane_id.to_owned(),
        management_revision: withdrawal.management_revision,
        source_thread_id: withdrawal.lane_thread_id.to_owned(),
        destination_thread_id: lead.to_owned(),
        kind: LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions: withdrawal.count,
            cause: withdrawal.cause,
            change_revision: withdrawal.change_revision,
        },
        report_seq: None,
        created_at_ns: withdrawal.at_ns,
    };
    conn.execute_batch("SAVEPOINT withdrawal_notice")?;
    match crate::repo::lane_delivery::enqueue_keyed(conn, notice, suffix) {
        Ok(_) => {
            conn.execute_batch("RELEASE withdrawal_notice")?;
            Ok(true)
        }
        Err(error) => {
            let rolled_back =
                conn.execute_batch("ROLLBACK TO withdrawal_notice; RELEASE withdrawal_notice");
            match withdrawal_failure(&error) {
                Failure::Data => {
                    rolled_back?;
                    // No error text: it may name stored data.
                    tracing::warn!(
                        lane_id = %withdrawal.lane_id,
                        "the notice of withdrawn lane instructions could not be written"
                    );
                    Ok(false)
                }
                Failure::Database => Err(error),
            }
        }
    }
}

/// Tells `lead` of the withdrawal, or says why it cannot be told.
fn tell(
    conn: &Connection,
    withdrawal: &Withdrawal<'_>,
    lead: Option<&str>,
    suffix: Option<&str>,
) -> Result<Result<Sent, &'static str>, StorageError> {
    let Some(lead) = lead else {
        return Ok(Err(NO_LEAD));
    };
    let sent = if lead.starts_with("fed-proxy-") {
        // A journal write for an ended relation does nothing and succeeds, so it is asked first.
        let peer = match crate::repo::federation::peer_of_proxy(conn, lead) {
            Ok(peer) => peer,
            Err(error) if error.is_data_decode_error() => {
                tracing::warn!(
                    lane_id = %withdrawal.lane_id,
                    %error,
                    "the remote lead peer row is unreadable; the withdrawal notice could not be written"
                );
                return Ok(Err(NOT_WRITTEN));
            }
            Err(error) => return Err(error),
        };
        match peer {
            Some(peer)
                if crate::repo::federation::is_active_for(conn, &peer, withdrawal.lane_id)? =>
            {
                Sent::Journal
            }
            _ => return Ok(Err(LINK_ENDED)),
        }
    } else {
        let deleted: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM thread_tombstones WHERE thread_id=?1)",
            [lead],
            |row| row.get(0),
        )?;
        if deleted {
            return Ok(Err(LEAD_DELETED));
        }
        Sent::Outbox
    };
    if notify(conn, withdrawal, lead, suffix)? {
        Ok(Ok(sent))
    } else {
        Ok(Err(NOT_WRITTEN))
    }
}

/// A record of a withdrawal whose lead could not be told.
fn record(
    conn: &Connection,
    withdrawal: &Withdrawal<'_>,
    reason: &'static str,
) -> Result<(), StorageError> {
    conn.execute(
        "INSERT INTO lane_instruction_withdrawals(lane_id,withdrawn_instructions,cause,change_revision,notice,reason,recorded_at_ns) VALUES (?1,?2,?3,?4,'unreachable',?5,?6)",
        params![
            withdrawal.lane_id,
            withdrawal.count,
            withdrawal.cause.as_str(),
            withdrawal.change_revision,
            reason,
            withdrawal.at_ns
        ],
    )?;
    Ok(())
}

/// Reports the instructions a management change withdrew, in its transaction: the lead after
/// the change is told unless it made the change itself. `lane` is the lane after the change.
/// Returns whether a lead of this core has a new notice.
pub(crate) fn after_management_change(
    conn: &Connection,
    lane: &LaneRecord,
    actor_thread_id: Option<&str>,
    count: u64,
    at_ns: i64,
) -> Result<bool, StorageError> {
    let lead = lane.lead_thread_id.as_deref();
    if lead.is_some() && lead == actor_thread_id {
        return Ok(false);
    }
    let withdrawal = Withdrawal {
        lane_id: &lane.lane_id,
        lane_thread_id: &lane.thread_id,
        management_revision: lane.management_revision,
        count,
        cause: WithdrawalCause::ManagementChange,
        change_revision: lane.management_revision,
        at_ns,
    };
    match tell(conn, &withdrawal, lead, None)? {
        Ok(Sent::Outbox) => Ok(true),
        Ok(Sent::Journal) => Ok(false),
        Err(reason) => {
            record(conn, &withdrawal, reason)?;
            Ok(false)
        }
    }
}

/// What a claim withdrew, as its selection read it. A column that does not decode is absent.
pub(crate) struct DeliveryWithdrawal<'a> {
    pub(crate) lane_thread_id: &'a str,
    pub(crate) lane_id: Option<&'a str>,
    pub(crate) lane_revision: Option<u64>,
    /// The first instruction withdrawn whose sequence number can be read: ledger entries are
    /// never removed before their lane nor withdrawn twice, so it names this withdrawal.
    pub(crate) first_seq: Option<u64>,
    pub(crate) count: u64,
}

/// Reports the instructions a claim withdrew, in its transaction. The cause is exact only for
/// an earlier management revision. Only a database failure fails the claim.
pub(crate) fn after_delivery_withdrawal(
    conn: &Connection,
    withdrawn: &DeliveryWithdrawal<'_>,
    now_ns: i64,
) -> Result<(), StorageError> {
    let (Some(lane_id), Some(revision)) = (withdrawn.lane_id, withdrawn.lane_revision) else {
        tracing::warn!("withdrawn lane instructions could not be reported or recorded");
        return Ok(());
    };
    let withdrawal = Withdrawal {
        lane_id,
        lane_thread_id: withdrawn.lane_thread_id,
        management_revision: revision,
        count: withdrawn.count,
        cause: WithdrawalCause::UpdateEarlierManagement,
        change_revision: revision,
        at_ns: now_ns,
    };
    // Read apart from the lane's other columns, so that damage to it leaves a record.
    let lead = conn
        .query_row(
            "SELECT lead_thread_id FROM lanes WHERE lane_id=?1",
            [lane_id],
            |row| column::<Option<String>>(row, 0).map_err(into_sqlite),
        )
        .optional()?
        .flatten();
    let outcome = match (lead, withdrawn.first_seq) {
        (Some(lead), Some(seq)) => {
            tell(conn, &withdrawal, lead.as_deref(), Some(&format!("s{seq}")))?
        }
        _ => Err(NOT_WRITTEN),
    };
    if let Err(reason) = outcome {
        record(conn, &withdrawal, reason)?;
    }
    Ok(())
}

/// A database failure of [`column`] raised inside a row mapper.
fn into_sqlite(error: StorageError) -> rusqlite::Error {
    match error {
        StorageError::Sqlite(error) => error,
        other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
    }
}

/// Tells the leads of the withdrawals still `not_yet`, at most `limit` of them after record
/// `after_id`, each in a transaction of its own. Returns the ID to continue after, or `None`
/// when no record is left. One that fails stays `not_yet` for a later bind.
pub(crate) fn send_pending(
    conn: &Connection,
    after_id: i64,
    limit: usize,
    at_ns: i64,
) -> Result<Option<i64>, StorageError> {
    let limit = limit.max(1);
    let ids: Vec<i64> = conn
        .prepare(
            "SELECT withdrawal_id FROM lane_instruction_withdrawals WHERE notice='not_yet' AND withdrawal_id>?1 ORDER BY withdrawal_id LIMIT ?2",
        )?
        .query_map(
            params![after_id, i64::try_from(limit).unwrap_or(i64::MAX)],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    for id in &ids {
        if let Err(error) = send_one(conn, *id, at_ns) {
            tracing::warn!(
                withdrawal_id = id,
                %error,
                "the lead of a collected withdrawal could not be told"
            );
        }
    }
    Ok(ids.last().copied().filter(|_| ids.len() == limit))
}

fn send_one(conn: &Connection, id: i64, at_ns: i64) -> Result<(), StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let row = tx
        .query_row(
            "SELECT w.lane_id,w.withdrawn_instructions,w.cause,w.change_revision,l.thread_id,l.management_revision,l.lead_thread_id,
               l.thread_id IN (SELECT thread_id FROM thread_tombstones)
             FROM lane_instruction_withdrawals w LEFT JOIN lanes l ON l.lane_id=w.lane_id
             WHERE w.withdrawal_id=?1 AND w.notice='not_yet'",
            [id],
            |row| {
                let read = || -> Result<_, StorageError> {
                    Ok((
                        column::<String>(row, 0)?,
                        column::<u64>(row, 1)?,
                        column::<String>(row, 2)?,
                        column::<u64>(row, 3)?,
                        column::<String>(row, 4)?,
                        column::<u64>(row, 5)?,
                        column::<Option<String>>(row, 6)?,
                        column::<bool>(row, 7)?,
                    ))
                };
                read().map_err(into_sqlite)
            },
        )
        .optional()?;
    let Some((lane_id, count, cause, change_revision, thread, revision, lead, deleted)) = row
    else {
        return Ok(());
    };
    // A deleted lane keeps its record until it is reclaimed with the lane.
    if deleted == Some(true) {
        return Ok(());
    }
    let (Some(lane_id), Some(count), Some(cause), Some(change_revision)) = (
        lane_id,
        count,
        cause.as_deref().and_then(cause_from_str),
        change_revision,
    ) else {
        tracing::warn!(
            withdrawal_id = id,
            "unreadable withdrawal record left unsent"
        );
        return Ok(());
    };
    let outcome = match (thread, revision, lead) {
        (Some(thread), Some(revision), Some(lead)) => {
            let withdrawal = Withdrawal {
                lane_id: &lane_id,
                lane_thread_id: &thread,
                management_revision: revision,
                count,
                cause,
                change_revision,
                at_ns,
            };
            tell(&tx, &withdrawal, lead.as_deref(), None)?
        }
        _ => Err(NOT_WRITTEN),
    };
    let (notice, reason) = match outcome {
        Ok(_) => ("sent", None),
        Err(reason) => ("unreachable", Some(reason)),
    };
    tx.execute(
        "UPDATE lane_instruction_withdrawals SET notice=?2,reason=?3 WHERE withdrawal_id=?1 AND notice='not_yet'",
        params![id, notice, reason],
    )?;
    tx.commit()?;
    Ok(())
}

fn cause_from_str(cause: &str) -> Option<WithdrawalCause> {
    [
        WithdrawalCause::ManagementChange,
        WithdrawalCause::UpdateClosedLane,
        WithdrawalCause::UpdateEarlierManagement,
    ]
    .into_iter()
    .find(|known| known.as_str() == cause)
}

/// The withdrawal records of the lanes `thread` is or leads, oldest first. A record that
/// cannot be read or shown is listed as unreadable.
pub(crate) fn records(
    conn: &Connection,
    thread: &str,
) -> Result<Vec<LaneWithdrawalRow>, StorageError> {
    // Indexed branches rather than an OR.
    let mut statement = conn.prepare(
        "SELECT w.lane_id,w.withdrawn_instructions,w.cause,w.change_revision,w.recorded_at_ns,w.notice,w.reason
         FROM lane_instruction_withdrawals w
         WHERE w.lane_id IN (
           SELECT lane_id FROM lanes WHERE thread_id=?1 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
           UNION
           SELECT lane_id FROM lanes WHERE lead_thread_id=?1 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
         )
         ORDER BY w.withdrawal_id",
    )?;
    let mut rows = statement.query([thread])?;
    let mut records = Vec::new();
    let guard = crate::entity::SecretGuard::from_env();
    while let Some(row) = rows.next()? {
        let lane_id = column::<String>(row, 0)?.filter(|id| lane_id_is_nameable(id));
        let count = column::<u64>(row, 1)?;
        let cause = column::<String>(row, 2)?
            .as_deref()
            .and_then(cause_from_str);
        let change_revision = column::<u64>(row, 3)?;
        let recorded_at_ns = column::<i64>(row, 4)?;
        let notice = match (
            column::<String>(row, 5)?.as_deref(),
            column::<Option<String>>(row, 6)?,
        ) {
            (Some("not_yet"), Some(None)) => Some(LaneWithdrawalRowNotice::NotYet),
            (Some("sent"), Some(None)) => Some(LaneWithdrawalRowNotice::Sent),
            (Some("unreachable"), Some(Some(reason)))
                if reason.len() <= MAX_LANE_WITHDRAWAL_REASON
                    && guard
                        .check_text("lane_instruction_withdrawal", "reason", &reason)
                        .is_ok() =>
            {
                Some(LaneWithdrawalRowNotice::Unreachable { reason })
            }
            _ => None,
        };
        records.push(
            match (count, cause, change_revision, recorded_at_ns, notice) {
                (
                    Some(withdrawn_instructions),
                    Some(cause),
                    Some(change_revision),
                    Some(recorded_at_ns),
                    Some(notice),
                ) => LaneWithdrawalRow::Record {
                    lane_id,
                    withdrawn_instructions,
                    cause,
                    change_revision,
                    recorded_at_ns,
                    notice,
                },
                _ => LaneWithdrawalRow::Unreadable { lane_id },
            },
        );
    }
    Ok(records)
}

#[cfg(test)]
#[path = "lane_withdrawals/tests.rs"]
mod tests;
