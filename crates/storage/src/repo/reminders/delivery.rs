use super::*;
use crate::lane_delivery::{LANE_DELIVERY_HEADER_RESERVE_BYTES, LaneDeliveryOwner};
use crate::repo::lane_delivery::{OutboxNotice, check_claim};

impl OutboxNotice for ReminderNoticeRef {
    const CLAIM_MAX: usize = 1;
    const LIVE_NOTICE: &'static str = "n.source_kind='reminder' AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)";
    const RECEIPT_PREFIX: &'static str = "harness-notice:";
    const PROVENANCE_KIND: &'static str = "reminder";
    const REPAIR_RECEIPT_FENCE: &'static str = "r.run_id=r.root_run_id AND EXISTS(
        SELECT 1 FROM reminders m WHERE m.id=n.reminder_id AND m.thread_id=n.destination_thread_id
           AND m.state='delivered' AND m.receiver_run_id=r.run_id)";
    const ELIGIBLE_QUERY: &'static str = "SELECT n.payload,n.notification_id
        FROM reminders m JOIN lane_notifications n ON n.notification_id='reminder:'||m.id
        WHERE m.thread_id=?1 AND m.state='pending' AND ?2 IN (0,1)
          AND n.source_kind='reminder' AND n.destination_thread_id=m.thread_id
          AND n.state='pending' AND n.receipt_prompt_id IS NULL
          AND m.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
        ORDER BY m.due_at_ns,m.id LIMIT 1";

    fn notification_id(&self) -> &str {
        &self.notification_id
    }

    fn presentation_reservation(
        &self,
        conn: &Connection,
        thread: &str,
    ) -> Result<usize, StorageError> {
        let r = get(conn, thread, &self.reminder_id)?.ok_or_else(|| reject("unknown_reminder"))?;
        // Charge the worst of raw and JSON escaped size. The common header reserve
        // covers creator metadata (2 bounded IDs) and timestamps; the adapter also
        // checks the fully rendered size before adopting the snapshot.
        let creator_bytes = match r.creator {
            ReminderCreator::Human => 0,
            ReminderCreator::Agent { run_id, role } => json(&(run_id, role))?.len(),
        };
        Ok(json(&r.body)?.len()
            + creator_bytes.saturating_sub(LANE_DELIVERY_HEADER_RESERVE_BYTES / 2))
    }

    fn provenance(&self) -> crate::HostInputProvenance {
        crate::HostInputProvenance::Reminder {
            notification_id: self.notification_id.clone(),
            destination_thread_id: self.destination_thread_id.clone(),
        }
    }

    fn validate(
        &self,
        conn: &Connection,
        claim: &ReminderClaim,
        received: bool,
    ) -> Result<(), StorageError> {
        if self.destination_thread_id != claim.destination_thread_id
            || self.notification_id != format!("reminder:{}", self.reminder_id)
        {
            return Err(reject("stale_reminder"));
        }
        let r = get(conn, &claim.destination_thread_id, &self.reminder_id)?
            .ok_or_else(|| reject("unknown_reminder"))?;
        if received {
            return if r.state == ReminderState::Delivered
                && r.receiver_run_id.as_ref() == Some(&claim.owner.root_run_id)
            {
                Ok(())
            } else {
                Err(reject("invalid_reminder_receipt"))
            };
        }
        if r.state != ReminderState::Pending {
            return Err(reject("stale_reminder"));
        }
        check_lane(conn, &claim.destination_thread_id, &claim.owner)
    }

    fn adopt(
        &self,
        conn: &Connection,
        claim: &ReminderClaim,
        now: i64,
        _: bool,
        _: &mut std::collections::HashSet<String>,
    ) -> Result<(), StorageError> {
        let wake_kind = if claim.completed_root_wake {
            ReminderWake::Restored
        } else {
            ReminderWake::Running
        };
        let reminder = get(conn, &claim.destination_thread_id, &self.reminder_id)?
            .ok_or_else(|| reject("unknown_reminder"))?;
        // A series row consumes every occurrence that has elapsed by the receipt time, and
        // the next row is created in this same transaction: the receipt and the next
        // occurrence are one fact. The runtime builds the input from the same rule and the
        // same `now`.
        let covered = match &reminder.series {
            None => None,
            Some(ReminderSeries::Valid(row)) => {
                let aggregate = row
                    .schedule
                    .aggregate(row.index, reminder.due_at_ns, now)
                    .map_err(|_| reject("invalid_recurrence"))?;
                Some((row, aggregate))
            }
            Some(ReminderSeries::Invalid { .. }) => return Err(reject("invalid_recurrence")),
        };
        let consumed = covered.as_ref().map(|(_, a)| (a.end_index, a.last_due_ns));
        if conn.execute("UPDATE reminders SET state='delivered', delivered_at_ns=?2, receiver_run_id=?3, wake_kind=?4, covered_end_index=?5, covered_last_due_ns=?6, revision=revision+1 WHERE id=?1 AND state='pending'",
            params![self.reminder_id,now,claim.owner.root_run_id,wake_kind.as_str(),consumed.map(|c| c.0),consumed.map(|c| c.1)])? != 1 {
            return Err(reject("stale_reminder"));
        }
        if let Some((row, aggregate)) = covered
            && let Some(next) = aggregate.next
        {
            conn.execute(
                "INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec,series_id,series_index)
                 SELECT ?2,project_id,thread_id,created_at_ns,?3,body,creator_kind,creator_run_id,creator_role,?2,time_spec,series_id,?4
                 FROM reminders WHERE id=?1",
                params![
                    self.reminder_id,
                    series_row_id(&row.series_id, next.index),
                    next.due_ns,
                    next.index
                ],
            )?;
        }
        Ok(())
    }
}

fn check_lane(
    conn: &Connection,
    thread: &str,
    owner: &LaneDeliveryOwner,
) -> Result<(), StorageError> {
    let lane = conn.query_row(
        "SELECT root_run_id,generation,current_close_id IS NOT NULL FROM lanes WHERE thread_id=?1",
        [thread], |r| Ok((r.get::<_, Option<String>>(0)?,r.get::<_, u64>(1)?,r.get::<_, bool>(2)?)),
    ).optional()?;
    if lane.is_some_and(|(root, generation, closed)| {
        closed || root.as_ref() != Some(&owner.root_run_id) || generation != owner.generation
    }) {
        return Err(reject("stale_binding"));
    }
    Ok(())
}

pub(crate) fn has_pending(conn: &Connection, thread: &str) -> Result<bool, StorageError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM lane_notifications
        WHERE destination_thread_id=?1 AND source_kind='reminder' AND state='pending'
          AND destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones))",
        [thread],
        |r| r.get(0),
    )?)
}

/// Last committed harness input for this receiver with unpresented input.
/// Do not infer provenance from input
/// text or depend on an unread outbox row after ACK.
pub(crate) fn recovery_reminder(
    conn: &Connection,
    thread: &str,
    root: &str,
) -> Result<Option<Reminder>, StorageError> {
    let latest: Option<(String, String, String)> = conn.query_row(
        "SELECT prompt_id,json_extract(provenance_json,'$.kind'),json_extract(provenance_json,'$.notification_id')
         FROM host_input_receipts WHERE run_id=?1 AND root_run_id=?1 AND status='delivered'
           AND json_extract(provenance_json,'$.destination_thread_id')=?2
           AND json_extract(provenance_json,'$.kind') IN ('harness_notice','reminder')
           AND run_id NOT IN (SELECT run_id FROM run_tombstones)
           AND EXISTS(SELECT 1 FROM run_contexts c WHERE c.run_id=?1 AND c.parent_run_id IS NULL
                AND CASE WHEN json_valid(c.config_json)
                    THEN json_extract(c.config_json,'$.harness_notice_pending')=1 ELSE 0 END)
         ORDER BY acceptance_seq DESC LIMIT 1",
        params![root,thread], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    let Some((prompt, kind, notice)) = latest else {
        return Ok(None);
    };
    if kind != "reminder" {
        return Ok(None);
    }
    let id = notice
        .strip_prefix("reminder:")
        .filter(|_| prompt == format!("harness-notice:{notice}"))
        .ok_or_else(|| reject("invalid_reminder_receipt"))?;
    get(conn, thread, id)?
        .filter(|r| {
            r.state == ReminderState::Delivered && r.receiver_run_id.as_deref() == Some(root)
        })
        .map(Some)
        .ok_or_else(|| reject("invalid_reminder_receipt"))
}

/// Fail only the current leased, unread member at the revision seen by the host.
/// The host supplies the closed proof under its live binding and sidebar lease.
pub(crate) fn fail(
    conn: &Connection,
    claim: &ReminderClaim,
    revision: u64,
    failure: ReminderFailure,
    now: i64,
) -> Result<(), StorageError> {
    let tx = immediate(conn)?;
    check_claim(&tx, claim, now)?;
    let n = &claim.notifications[0];
    if tx.execute("UPDATE reminders SET state='failed',failure_code=?3,revision=revision+1 WHERE id=?1 AND revision=?2 AND state='pending'
          AND EXISTS(SELECT 1 FROM lane_notifications WHERE notification_id=?4 AND receipt_prompt_id IS NULL)
          AND NOT EXISTS(SELECT 1 FROM host_input_receipts WHERE prompt_id='harness-notice:'||?4)",
        params![n.reminder_id,revision,failure.as_str(),n.notification_id])? != 1 {
        return Err(reject("stale_reminder"));
    }
    obsolete(&tx, &n.reminder_id)?;
    tx.commit()?;
    Ok(())
}

/// For reminder destinations only, do not resolve an earlier source with no
/// work. Receipt-only recovery and forwarded answers still count as work.
pub(crate) fn has_earlier_work(
    conn: &Connection,
    thread: &str,
    pr: bool,
) -> Result<bool, StorageError> {
    let sql = if pr {
        "SELECT EXISTS(SELECT 1 FROM lane_notifications WHERE destination_thread_id=?1
              AND source_kind='pull_request_checks_failed' AND state='pending')"
    } else {
        "SELECT EXISTS(SELECT 1 FROM lane_notifications WHERE destination_thread_id=?1 AND source_kind='lane'
             AND (state='pending' OR (state='acked' AND event_kind='answer')))
            OR EXISTS(SELECT 1 FROM lane_delivery_destinations d
              JOIN run_contexts c ON c.run_id=json_extract(d.owner_json,'$.root_run_id')
              WHERE d.thread_id=?1 AND CASE WHEN json_valid(c.config_json) THEN
                 json_extract(c.config_json,'$.harness_notice_pending')=1
                 OR json_array_length(c.config_json,'$.spawn_credits.lane_presentations')>0 ELSE 0 END)"
    };
    Ok(conn.query_row(sql, [thread], |r| r.get(0))?)
}
