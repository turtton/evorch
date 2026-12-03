use crate::lenient::{Lenient, Skipped};
use crate::{StorageError, reminders::*};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

mod delivery;
pub(crate) use delivery::*;

const COLUMNS: &str = "id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,state,fired_at_ns,delivered_at_ns,receiver_run_id,wake_kind,delay_reason,failure_code,revision";

pub(crate) fn reject(code: &'static str) -> StorageError {
    StorageError::ReminderRejected(code)
}

fn immediate(conn: &Connection) -> Result<Transaction<'_>, StorageError> {
    Ok(Transaction::new_unchecked(
        conn,
        TransactionBehavior::Immediate,
    )?)
}

fn json(value: &impl serde::Serialize) -> Result<String, StorageError> {
    Ok(serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?)
}

fn row(r: &Row<'_>) -> rusqlite::Result<Reminder> {
    Ok(Reminder {
        id: r.get(0)?,
        project_id: r.get(1)?,
        thread_id: r.get(2)?,
        created_at_ns: r.get(3)?,
        due_at_ns: r.get(4)?,
        body: r.get(5)?,
        creator: if r.get_ref(6)?.as_str()? == "human" {
            ReminderCreator::Human
        } else {
            ReminderCreator::Agent {
                run_id: r.get(7)?,
                role: r.get(8)?,
            }
        },
        state: r.get(9)?,
        fired_at_ns: r.get(10)?,
        delivered_at_ns: r.get(11)?,
        receiver_run_id: r.get(12)?,
        wake_kind: r.get(13)?,
        delay_reason: r.get(14)?,
        failure_code: r.get(15)?,
        revision: r.get(16)?,
    })
}

pub(crate) fn get(
    conn: &Connection,
    thread: &str,
    id: &str,
) -> Result<Option<Reminder>, StorageError> {
    Ok(conn.query_row(
        &format!("SELECT {COLUMNS} FROM reminders WHERE id=?1 AND thread_id=?2 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)"),
        params![id, thread], row,
    ).optional()?)
}

pub(crate) fn has_undelivered(conn: &Connection, thread: &str) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM reminders WHERE thread_id=?1 AND state IN ('scheduled','pending'))",
        [thread], |r| r.get(0),
    )?)
}

pub(crate) fn counts(
    conn: &Connection,
    thread_ids: &[String],
) -> Result<std::collections::BTreeMap<String, ReminderCounts>, StorageError> {
    let mut statement = conn.prepare_cached(COUNTS_SQL)?;
    Ok(statement
        .query_map([json(&thread_ids)?], counts_row)?
        .collect::<Result<_, _>>()?)
}

/// [`counts`] that leaves out, and counts, a thread whose reminder aggregate does not decode.
pub(crate) fn counts_lenient(
    conn: &Connection,
    thread_ids: &[String],
) -> Result<Lenient<std::collections::BTreeMap<String, ReminderCounts>>, StorageError> {
    let mut skipped = Skipped::default();
    let mut found = std::collections::BTreeMap::new();
    let mut statement = conn.prepare_cached(COUNTS_SQL)?;
    let mut rows = statement.query([json(&thread_ids)?])?;
    while let Some(row) = rows.next()? {
        if let Some((thread, counts)) = skipped.row(counts_row(row).map_err(StorageError::from))? {
            found.insert(thread, counts);
        }
    }
    Ok(skipped.finish(found))
}

const COUNTS_SQL: &str = "SELECT t.value,
                count(*) FILTER(WHERE r.state IN ('scheduled','pending')),
                min(r.due_at_ns) FILTER(WHERE r.state IN ('scheduled','pending')),
                count(*) FILTER(WHERE r.state='failed'),
                count(*) FILTER(WHERE r.state IN ('delivered','cancelled','failed'))>0,
                coalesce(d.stopped, 0)
         FROM json_each(?1) t LEFT JOIN reminders r ON r.thread_id=t.value
         LEFT JOIN lane_delivery_destinations d ON d.thread_id=t.value
         WHERE t.value NOT IN (SELECT thread_id FROM thread_tombstones)
         GROUP BY t.value";

fn counts_row(r: &Row<'_>) -> rusqlite::Result<(String, ReminderCounts)> {
    Ok((
        r.get(0)?,
        ReminderCounts {
            active: r.get(1)?,
            next_ns: r.get(2)?,
            failed: r.get(3)?,
            history: r.get(4)?,
            stopped: r.get(5)?,
        },
    ))
}

pub(crate) fn page(
    conn: &Connection,
    project: &str,
    thread: &str,
    active: bool,
    after: Option<(i64, &str)>,
    limit: u32,
) -> Result<Vec<Reminder>, StorageError> {
    let (time, id) = after.map_or((None, None), |(time, id)| (Some(time), Some(id)));
    // Each mode uses the same `(due_at_ns,id)` keyset, including across ties.
    let comparison = if active { ">" } else { "<" };
    let order = if active { "ASC" } else { "DESC" };
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM reminders
         WHERE thread_id=?1 AND (project_id=?2 OR
              (?3=0 AND state='failed' AND failure_code='project_changed'))
           AND (state IN ('scheduled','pending'))=?3
           AND (?4 IS NULL OR (due_at_ns,id) {comparison} (?4,?5))
           AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
         ORDER BY due_at_ns {order},id {order} LIMIT ?6"
    ))?;
    Ok(statement
        .query_map(
            params![thread, project, active, time, id, limit.clamp(1, 201)],
            row,
        )?
        .collect::<Result<_, _>>()?)
}

/// Receipt text is deliberately not read or used to classify an input.
pub(crate) fn for_delivery_receipt(
    conn: &Connection,
    prompt: &str,
) -> Result<Option<Reminder>, StorageError> {
    let Some(id) = prompt.strip_prefix("harness-notice:reminder:") else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM reminders WHERE id=?2 AND state='delivered'
           AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
           AND receiver_run_id NOT IN (SELECT run_id FROM run_tombstones)
           AND EXISTS(SELECT 1 FROM host_input_receipts h
             WHERE h.prompt_id=?1 AND h.status='delivered'
               AND h.run_id=reminders.receiver_run_id AND h.root_run_id=h.run_id
               AND h.accepted_at_ns=reminders.delivered_at_ns
               AND json_extract(h.provenance_json,'$.kind')='reminder'
               AND json_extract(h.provenance_json,'$.destination_thread_id')=reminders.thread_id
               AND json_extract(h.provenance_json,'$.notification_id')='reminder:'||reminders.id)"
            ),
            params![prompt, id],
            row,
        )
        .optional()?)
}

pub(crate) fn create(
    conn: &Connection,
    new: &NewReminder,
    now: i64,
) -> Result<Reminder, StorageError> {
    let (kind, run, role) = match &new.creator {
        ReminderCreator::Human => ("human", None, None),
        ReminderCreator::Agent { run_id, role } => {
            ("agent", Some(run_id.as_str()), Some(role.as_str()))
        }
    };
    if [new.project_id.as_str(), &new.thread_id, &new.creation_key]
        .into_iter()
        .chain(run)
        .chain(role)
        .any(|part| part.trim().is_empty() || part.len() > 256)
    {
        return Err(reject("invalid_id"));
    }
    if new.body.len() > REMINDER_BODY_BYTES || new.body.trim().is_empty() {
        return Err(reject("invalid_body"));
    }
    crate::entity::SecretGuard::from_env().check_text("reminder", "body", &new.body)?;
    let tx = immediate(conn)?;
    let exists = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM threads WHERE thread_id=?1 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones))",
        [&new.thread_id], |r| r.get::<_, bool>(0),
    )?;
    if !exists {
        return Err(reject("unknown_thread"));
    }
    // Registration never changes a lane. Recheck its close overlay in the writer
    // transaction (the sidebar lease only serializes manual archive).
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM lanes WHERE thread_id=?1 AND current_close_id IS NOT NULL)",
        [&new.thread_id],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(reject("archived"));
    }
    let time_spec = json(&new.time)?;
    let digest = Sha256::digest(json(&(
        &new.project_id,
        &new.thread_id,
        kind,
        run,
        &new.creation_key,
    ))?);
    let id = format!("{digest:x}");
    if let Some(old) = get(&tx, &new.thread_id, &id)? {
        let saved_spec: String =
            tx.query_row("SELECT time_spec FROM reminders WHERE id=?1", [&id], |r| {
                r.get(0)
            })?;
        return if old.body == new.body && saved_spec == time_spec {
            Ok(old)
        } else {
            Err(reject("operation_conflict"))
        };
    }
    let due = match new.time {
        ReminderTime::Absolute(at) => at,
        ReminderTime::AfterNs(after) => now
            .checked_add(after)
            .ok_or_else(|| reject("deadline_range"))?,
    };
    if !due
        .checked_sub(now)
        .is_some_and(|delta| (REMINDER_MIN_DELAY_NS..=REMINDER_MAX_DELAY_NS).contains(&delta))
    {
        return Err(reject("deadline_range"));
    }
    let active: u32 = tx.query_row(
        "SELECT COUNT(*) FROM reminders WHERE thread_id=?1 AND state IN ('scheduled','pending')",
        [&new.thread_id],
        |r| r.get(0),
    )?;
    if active >= REMINDER_ACTIVE_LIMIT {
        return Err(reject("active_limit"));
    }
    if kind == "agent" {
        // Use checked_sub to preserve the open lower endpoint at i64::MIN.
        let total: u32 = tx.query_row("SELECT COUNT(*) FROM reminders WHERE thread_id=?1 AND creator_kind='agent' AND (?2 IS NULL OR created_at_ns>?2) AND created_at_ns<=?3",
            params![new.thread_id, now.checked_sub(REMINDER_DAY_NS), now], |r| r.get(0))?;
        if total >= REMINDER_ACTIVE_LIMIT {
            return Err(reject("agent_daily_limit"));
        }
    }
    tx.execute("INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![id,new.project_id,new.thread_id,now,due,new.body,kind,run,role,new.creation_key,time_spec])?;
    let result = get(&tx, &new.thread_id, &id)?.ok_or_else(|| reject("unknown_reminder"))?;
    tx.commit()?;
    Ok(result)
}

fn obsolete(conn: &Connection, id: &str) -> Result<(), StorageError> {
    conn.execute("UPDATE lane_notifications SET state='obsolete' WHERE reminder_id=?1 AND state='pending' AND receipt_prompt_id IS NULL", [id])?;
    Ok(())
}

pub(crate) fn cancel(
    conn: &Connection,
    project: &str,
    thread: &str,
    id: &str,
    human: bool,
) -> Result<Reminder, StorageError> {
    let tx = immediate(conn)?;
    let r = get(&tx, thread, id)?
        .filter(|r| {
            r.project_id == project && (human || matches!(r.creator, ReminderCreator::Agent { .. }))
        })
        .ok_or_else(|| reject("unknown_reminder"))?;
    match r.state {
        ReminderState::Delivered => return Err(reject("already_delivered")),
        ReminderState::Cancelled => return Ok(r),
        ReminderState::Failed => return Err(reject("already_failed")),
        ReminderState::Pending | ReminderState::Scheduled => {}
    }
    cancel_row(&tx, id)?;
    let result = get(&tx, thread, id)?.ok_or_else(|| reject("unknown_reminder"))?;
    tx.commit()?;
    Ok(result)
}

/// The one cancel step: the reminder and its unread outbox row change together.
fn cancel_row(conn: &Connection, id: &str) -> Result<(), StorageError> {
    conn.execute(
        "UPDATE reminders SET state='cancelled',revision=revision+1 WHERE id=?1",
        [id],
    )?;
    obsolete(conn, id)
}

/// Cancel every undelivered reminder an agent registered on `thread`, inside the
/// caller's transaction. A delivered, failed or already cancelled one is not touched,
/// so a receipt that committed first stands; a user's reminder is never touched.
pub(crate) fn cancel_agent_for_thread(
    conn: &Connection,
    thread: &str,
) -> Result<Vec<ReminderChange>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT id,revision+1 FROM reminders WHERE thread_id=?1 AND creator_kind='agent'
           AND state IN ('scheduled','pending') ORDER BY due_at_ns,id",
    )?;
    let rows = statement
        .query_map([thread], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    rows.into_iter()
        .map(|(id, revision)| {
            cancel_row(conn, &id)?;
            Ok(ReminderChange {
                thread_id: thread.to_owned(),
                id,
                revision,
            })
        })
        .collect()
}

pub(crate) fn promote_due_page(
    conn: &Connection,
    now: i64,
    startup: bool,
) -> Result<Vec<ReminderChange>, StorageError> {
    let tx = immediate(conn)?;
    let mut stmt = tx.prepare("SELECT id,thread_id,revision+1 FROM reminders WHERE state='scheduled' AND due_at_ns<=?1 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones) ORDER BY due_at_ns,id LIMIT ?2")?;
    let rows = stmt
        .query_map(
            params![now, crate::lane_delivery::LANE_DELIVERY_PAGE_MAX],
            |r| {
                Ok(ReminderChange {
                    id: r.get(0)?,
                    thread_id: r.get(1)?,
                    revision: r.get(2)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    for change in &rows {
        let (id, thread) = (&change.id, &change.thread_id);
        let reference = ReminderNoticeRef {
            notification_id: format!("reminder:{id}"),
            destination_thread_id: thread.clone(),
            reminder_id: id.clone(),
        };
        tx.execute("UPDATE reminders SET state='pending',fired_at_ns=?2,revision=revision+1,delay_reason=CASE WHEN ?3 AND due_at_ns<?2 THEN 'startup_overdue' END WHERE id=?1", params![id,now,startup])?;
        tx.execute("INSERT INTO lane_notifications(notification_id,source_kind,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload) VALUES (?1,'reminder',?2,1,'due',?2,?3,?3,?4)", params![reference.notification_id,id,thread,json(&reference)?])?;
    }
    tx.commit()?;
    Ok(rows)
}

/// Keep only an observed reason, and avoid a new revision every worker tick.
/// A hold outranks generic boundary/retry observations made after release.
pub(crate) fn note_delay(
    conn: &Connection,
    thread: &str,
    delay: ReminderDelay,
) -> Result<Vec<ReminderChange>, StorageError> {
    let tx = immediate(conn)?;
    let rows = {
        let mut stmt = tx.prepare("UPDATE reminders SET delay_reason=?2,revision=revision+1 WHERE thread_id=?1 AND state='pending' AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND delay_reason IS NOT ?2 AND (?2 IN ('archived','stopped') OR delay_reason IS NULL) RETURNING id,revision")?;
        stmt.query_map(params![thread, delay.as_str()], |r| {
            Ok(ReminderChange {
                thread_id: thread.into(),
                id: r.get(0)?,
                revision: r.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    tx.commit()?;
    Ok(rows)
}
