use crate::lenient::{Lenient, Skipped};
use crate::{StorageError, reminders::*};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};

mod delivery;
pub(crate) use delivery::*;

/// A delivery row with its series' first row, where the rule is kept. Every query reads
/// through this so that a row whose series cannot be resolved is still returned.
const FROM: &str = "reminders r LEFT JOIN reminders f ON f.id=r.series_id";
const COLUMNS: &str = "r.id,r.project_id,r.thread_id,r.created_at_ns,r.due_at_ns,r.body,r.creator_kind,r.creator_run_id,r.creator_role,r.state,r.fired_at_ns,r.delivered_at_ns,r.receiver_run_id,r.wake_kind,r.delay_reason,r.failure_code,r.revision,r.series_id,r.series_index,r.covered_end_index,r.covered_last_due_ns,f.recurrence,f.project_id,f.thread_id,f.series_id";

/// SQL form of [`series_row_id`]: the row's id is the one its series and start index give.
const SERIES_ROW_ID_OK: &str =
    "((series_index=1 AND id=series_id) OR id=series_id||'-'||series_index)";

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
    let (project_id, thread_id): (String, String) = (r.get(1)?, r.get(2)?);
    let series = series(r, &project_id, &thread_id);
    Ok(Reminder {
        id: r.get(0)?,
        project_id,
        thread_id,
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
        series,
    })
}

/// The series columns, read apart from the rest of the row: whatever is wrong with them
/// only makes this row's series `Invalid`, never the read of the row or of its page.
fn series(r: &Row<'_>, project: &str, thread: &str) -> Option<ReminderSeries> {
    let id: String = match r.get::<_, Option<String>>(17) {
        Ok(id) => id?,
        Err(_) => return Some(ReminderSeries::Invalid { series_id: None }),
    };
    let parsed = (|| -> Option<SeriesRow> {
        let first_project: String = r.get(22).ok()?;
        let first_thread: String = r.get(23).ok()?;
        let first_series: String = r.get(24).ok()?;
        let recurrence: String = r.get(21).ok()?;
        if first_project != project || first_thread != thread || first_series != id {
            return None;
        }
        let index: u32 = r.get(18).ok()?;
        // A delivery row's id is fixed by its series and start index; any other pairing
        // refers to some other series' row.
        if r.get::<_, String>(0).ok()? != series_row_id(&id, index) {
            return None;
        }
        Some(SeriesRow {
            series_id: id.clone(),
            index,
            schedule: ReminderSchedule::decode(&recurrence).ok()?,
            covered_end_index: r.get(19).ok()?,
            covered_last_due_ns: r.get(20).ok()?,
        })
    })();
    Some(match parsed {
        Some(row) => ReminderSeries::Valid(row),
        None => ReminderSeries::Invalid {
            series_id: Some(id),
        },
    })
}

pub(crate) fn get_sql() -> String {
    format!(
        "SELECT {COLUMNS} FROM {FROM} WHERE r.id=?1 AND r.thread_id=?2 AND r.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)"
    )
}

pub(crate) fn get(
    conn: &Connection,
    thread: &str,
    id: &str,
) -> Result<Option<Reminder>, StorageError> {
    Ok(conn
        .query_row(&get_sql(), params![id, thread], row)
        .optional()?)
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
        "SELECT {COLUMNS} FROM {FROM}
         WHERE r.thread_id=?1 AND (r.project_id=?2 OR
              (?3=0 AND r.state='failed' AND r.failure_code='project_changed'))
           AND (r.state IN ('scheduled','pending'))=?3
           AND (?4 IS NULL OR (r.due_at_ns,r.id) {comparison} (?4,?5))
           AND r.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
         ORDER BY r.due_at_ns {order},r.id {order} LIMIT ?6"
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
                "SELECT {COLUMNS} FROM {FROM} WHERE r.id=?2 AND r.state='delivered'
           AND r.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
           AND r.receiver_run_id NOT IN (SELECT run_id FROM run_tombstones)
           AND EXISTS(SELECT 1 FROM host_input_receipts h
             WHERE h.prompt_id=?1 AND h.status='delivered'
               AND h.run_id=r.receiver_run_id AND h.root_run_id=h.run_id
               AND h.accepted_at_ns=r.delivered_at_ns
               AND json_extract(h.provenance_json,'$.kind')='reminder'
               AND json_extract(h.provenance_json,'$.destination_thread_id')=r.thread_id
               AND json_extract(h.provenance_json,'$.notification_id')='reminder:'||r.id)"
            ),
            params![prompt, id],
            row,
        )
        .optional()?)
}

/// What differs between registering a one-time reminder and a series.
enum Spec<'a> {
    Once(ReminderTime),
    Series(&'a NewReminderSeries),
}

struct Registration<'a> {
    project_id: &'a str,
    thread_id: &'a str,
    creator: &'a ReminderCreator,
    creation_key: &'a str,
    body: &'a str,
    spec: Spec<'a>,
}

pub(crate) fn create(
    conn: &Connection,
    new: &NewReminder,
    now: i64,
) -> Result<Reminder, StorageError> {
    register(
        conn,
        &Registration {
            project_id: &new.project_id,
            thread_id: &new.thread_id,
            creator: &new.creator,
            creation_key: &new.creation_key,
            body: &new.body,
            spec: Spec::Once(new.time),
        },
        now,
    )
}

pub(crate) fn create_series(
    conn: &Connection,
    new: &NewReminderSeries,
    now: i64,
) -> Result<Reminder, StorageError> {
    register(
        conn,
        &Registration {
            project_id: &new.project_id,
            thread_id: &new.thread_id,
            creator: &new.creator,
            creation_key: &new.creation_key,
            body: &new.body,
            spec: Spec::Series(new),
        },
        now,
    )
}

fn register(conn: &Connection, new: &Registration<'_>, now: i64) -> Result<Reminder, StorageError> {
    let (kind, run, role) = match new.creator {
        ReminderCreator::Human => ("human", None, None),
        ReminderCreator::Agent { run_id, role } => {
            ("agent", Some(run_id.as_str()), Some(role.as_str()))
        }
    };
    if [new.project_id, new.thread_id, new.creation_key]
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
    crate::entity::SecretGuard::from_env().check_text("reminder", "body", new.body)?;
    let tx = immediate(conn)?;
    let exists = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM threads WHERE thread_id=?1 AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones))",
        [new.thread_id], |r| r.get::<_, bool>(0),
    )?;
    if !exists {
        return Err(reject("unknown_thread"));
    }
    // Registration never changes a lane. Recheck its close overlay in the writer
    // transaction (the sidebar lease only serializes manual archive).
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM lanes WHERE thread_id=?1 AND current_close_id IS NOT NULL)",
        [new.thread_id],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(reject("archived"));
    }
    // What was asked for, not what it resolved to: a retry compares equal even if the host's
    // zone or the clock has moved on, and is answered with the original registration.
    let time_spec = match &new.spec {
        Spec::Once(time) => json(time)?,
        Spec::Series(series) => json(&serde_json::json!({
            "repeat": series.pattern.to_string(),
            "timezone": series.timezone,
            "end": series.end,
        }))?,
    };
    let digest = Sha256::digest(json(&(
        new.project_id,
        new.thread_id,
        kind,
        run,
        new.creation_key,
    ))?);
    let id = format!("{digest:x}");
    if let Some(old) = get(&tx, new.thread_id, &id)? {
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
    let (due, recurrence) = match &new.spec {
        Spec::Once(time) => {
            let due = match time {
                ReminderTime::Absolute(at) => *at,
                ReminderTime::AfterNs(after) => now
                    .checked_add(*after)
                    .ok_or_else(|| reject("deadline_range"))?,
            };
            if !due.checked_sub(now).is_some_and(|delta| {
                (REMINDER_MIN_DELAY_NS..=REMINDER_MAX_DELAY_NS).contains(&delta)
            }) {
                return Err(reject("deadline_range"));
            }
            (due, None)
        }
        Spec::Series(series) => {
            let schedule = ReminderSchedule::resolve(
                series.pattern,
                series.timezone.as_deref(),
                series.host_zone.as_deref(),
                series.end,
            )
            .map_err(|error| reject(error.code()))?;
            let plan = schedule.plan(now).map_err(|error| reject(error.code()))?;
            (plan.first_due_ns, Some(schedule.encode()))
        }
    };
    // An open series is one row at a time, so counting open rows counts a series once.
    let active: u32 = tx.query_row(
        "SELECT COUNT(*) FROM reminders WHERE thread_id=?1 AND state IN ('scheduled','pending')",
        [new.thread_id],
        |r| r.get(0),
    )?;
    if active >= REMINDER_ACTIVE_LIMIT {
        return Err(reject("active_limit"));
    }
    if kind == "agent" {
        if recurrence.is_some() {
            let open: u32 = tx.query_row(
                "SELECT COUNT(*) FROM reminders WHERE thread_id=?1 AND creator_kind='agent' AND series_id IS NOT NULL AND state IN ('scheduled','pending')",
                [new.thread_id],
                |r| r.get(0),
            )?;
            if open >= REMINDER_AGENT_SERIES_LIMIT {
                return Err(reject("agent_series_limit"));
            }
        }
        // Only registrations count, never the rows a series later creates for itself.
        // Use checked_sub to preserve the open lower endpoint at i64::MIN.
        let total: u32 = tx.query_row("SELECT COUNT(*) FROM reminders WHERE thread_id=?1 AND creator_kind='agent' AND (series_id IS NULL OR series_id=id) AND (?2 IS NULL OR created_at_ns>?2) AND created_at_ns<=?3",
            params![new.thread_id, now.checked_sub(REMINDER_DAY_NS), now], |r| r.get(0))?;
        if total >= REMINDER_ACTIVE_LIMIT {
            return Err(reject("agent_daily_limit"));
        }
    }
    let (series_id, series_index) = recurrence
        .as_ref()
        .map_or((None, None), |_| (Some(&id), Some(1)));
    tx.execute("INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec,series_id,series_index,recurrence) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        params![id,new.project_id,new.thread_id,now,due,new.body,kind,run,role,new.creation_key,time_spec,series_id,series_index,recurrence])?;
    let result = get(&tx, new.thread_id, &id)?.ok_or_else(|| reject("unknown_reminder"))?;
    tx.commit()?;
    Ok(result)
}

fn obsolete(conn: &Connection, id: &str) -> Result<(), StorageError> {
    conn.execute("UPDATE lane_notifications SET state='obsolete' WHERE reminder_id=?1 AND state='pending' AND receipt_prompt_id IS NULL", [id])?;
    Ok(())
}

/// Cancel a one-time reminder, or a series by its id: the series' one undelivered row and
/// its unread outbox row together. A series with nothing left to deliver answers with its
/// last row's outcome, so a repeated cancel is the same answer.
pub(crate) fn cancel(
    conn: &Connection,
    project: &str,
    thread: &str,
    id: &str,
    human: bool,
) -> Result<Reminder, StorageError> {
    let tx = immediate(conn)?;
    // The same project and registrant authority applies to the registration and to
    // whichever row of its series is actually cancelled.
    let allowed = |r: &Reminder| {
        r.project_id == project
            && r.thread_id == thread
            && (human || matches!(r.creator, ReminderCreator::Agent { .. }))
    };
    let r = get(&tx, thread, id)?
        .filter(allowed)
        .ok_or_else(|| reject("unknown_reminder"))?;
    let target = match &r.series {
        None => r,
        // A later row is not a registration; only the series id cancels it.
        Some(series) if series_id_of(series) != Some(id) => {
            return Err(reject("unknown_reminder"));
        }
        Some(_) => {
            let row: Option<String> = tx
                .query_row(
                    // Only a row whose id is the one its series and index produce can be
                    // cancelled: any other pairing refers to some other series' row.
                    &format!(
                        "SELECT id FROM reminders WHERE series_id=?1 AND project_id=?2 AND thread_id=?3
                           AND (?4 OR creator_kind='agent') AND {SERIES_ROW_ID_OK}
                         ORDER BY state IN ('scheduled','pending') DESC,series_index DESC LIMIT 1"
                    ),
                    params![id, project, thread, human],
                    |row| row.get(0),
                )
                .optional()?;
            match row {
                Some(row) if row != id => get(&tx, thread, &row)?
                    .filter(allowed)
                    .ok_or_else(|| reject("unknown_reminder"))?,
                _ => r,
            }
        }
    };
    match target.state {
        ReminderState::Delivered => return Err(reject("already_delivered")),
        ReminderState::Cancelled => return Ok(target),
        ReminderState::Failed => return Err(reject("already_failed")),
        ReminderState::Pending | ReminderState::Scheduled => {}
    }
    cancel_row(&tx, &target.id)?;
    let result = get(&tx, thread, &target.id)?.ok_or_else(|| reject("unknown_reminder"))?;
    tx.commit()?;
    Ok(result)
}

/// What re-registering starts from, read without changing anything. Nothing is returned
/// for a registration of another project: after a project change the text and rule of the
/// old one are not available. A later delivery row of a series is not a registration.
pub(crate) fn template(
    conn: &Connection,
    project: &str,
    thread: &str,
    id: &str,
) -> Result<Option<ReminderTemplate>, StorageError> {
    let Some(first) = get(conn, thread, id)? else {
        return Ok(None);
    };
    if first.project_id != project {
        return Ok(None);
    }
    let active = match &first.series {
        None => matches!(
            first.state,
            ReminderState::Scheduled | ReminderState::Pending
        ),
        Some(ReminderSeries::Invalid { .. }) => return Err(reject("invalid_recurrence")),
        Some(ReminderSeries::Valid(row)) if row.series_id != id => return Ok(None),
        Some(ReminderSeries::Valid(_)) => {
            let latest: Option<String> = conn
                .query_row(
                    &format!(
                        "SELECT id FROM reminders WHERE series_id=?1 AND project_id=?2 AND thread_id=?3
                           AND {SERIES_ROW_ID_OK} ORDER BY series_index DESC LIMIT 1"
                    ),
                    params![id, project, thread],
                    |row| row.get(0),
                )
                .optional()?;
            let latest = match latest {
                Some(latest) if latest != id => get(conn, thread, &latest)?,
                _ => None,
            };
            if matches!(
                latest.as_ref().and_then(|row| row.series.as_ref()),
                Some(ReminderSeries::Invalid { .. })
            ) {
                return Err(reject("invalid_recurrence"));
            }
            latest.as_ref().unwrap_or(&first).state.is_undelivered()
        }
    };
    Ok(Some(ReminderTemplate { first, active }))
}

fn series_id_of(series: &ReminderSeries) -> Option<&str> {
    match series {
        ReminderSeries::Valid(row) => Some(&row.series_id),
        ReminderSeries::Invalid { series_id } => series_id.as_deref(),
    }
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
