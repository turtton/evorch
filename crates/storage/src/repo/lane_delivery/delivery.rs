//! Destination single flight, lease fencing and durable receipt/ACK repair.
use super::*;
/// An unreceived pending lane notice, named `$n`, whose state this build may update: the
/// tombstone conditions are those under which the fence trigger allows an update. A row whose
/// receipt ID another row holds is included.
macro_rules! queued_head {
    ($n:literal) => {
        concat!(
            $n,
            ".source_kind='lane' AND ",
            $n,
            ".state='pending' AND ",
            $n,
            ".receipt_prompt_id IS NULL AND (",
            $n,
            ".event_kind IN ('answer','instruction') OR ",
            $n,
            ".source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)) AND ",
            $n,
            ".destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND NOT EXISTS(SELECT 1 FROM lanes x WHERE x.lane_id=",
            $n,
            ".lane_id AND x.thread_id IN (SELECT thread_id FROM thread_tombstones))"
        )
    };
}
pub(crate) use queued_head;
pub(crate) const LIVE_NOTICE: &str = "n.source_kind='lane' AND (n.event_kind IN ('answer','instruction') OR n.source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)) AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND EXISTS(SELECT 1 FROM lanes l WHERE l.lane_id=n.lane_id AND l.management_revision=n.management_revision AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones))";
/// The receipt side of a delivery proof, over a notice `n` and a `host_input_receipts` row `r`
/// joined on the notice's receipt: the receipt belongs to this notice, was delivered, names
/// this notice and destination in its provenance, and its run and root still exist. A
/// provenance that is not JSON proves nothing (it is not an SQL error). Shared by the claim's
/// ACK repair and by management operations that must know a notice was received.
pub(crate) fn receipt_proof_sql(receipt_prefix: &str, provenance_kind: &str) -> String {
    let field = |name: &str| {
        format!(
            "(CASE WHEN json_valid(r.provenance_json) THEN json_extract(r.provenance_json,'$.{name}') END)"
        )
    };
    format!(
        "r.prompt_id='{receipt_prefix}'||n.notification_id AND r.status='delivered' \
         AND {kind}='{provenance_kind}' AND {id}=n.notification_id \
         AND {destination}=n.destination_thread_id \
         AND r.run_id NOT IN (SELECT run_id FROM run_tombstones) \
         AND r.root_run_id NOT IN (SELECT run_id FROM run_tombstones)",
        kind = field("kind"),
        id = field("notification_id"),
        destination = field("destination_thread_id"),
    )
}
/// Durable inbox of notices still live for the destination: not obsolete, not fenced by a
/// tombstone or a newer management revision (`LIVE_NOTICE`), and matching their stored row
/// (`classify_lane_row`), so that a notice's ID is its row's. Acknowledged notices are
/// included; receipt scans (`resume_forwarded_lane_answers`) rely on seeing them.
pub(crate) fn inbox(
    conn: &Connection,
    destination: &str,
    after: &str,
) -> Result<Vec<LaneNotification>, StorageError> {
    page(conn, destination, after, false)
}
/// The lead's reading view: [`inbox`] without acknowledged notices of closed lanes.
/// Such a notice was read and its lane is settled, so keeping it only grows every
/// later page. Unread (pending) notices of a closed lane stay listed, and a lane that
/// is reopened (its close cleared) lists its acknowledged notices again.
pub(crate) fn lead_inbox(
    conn: &Connection,
    destination: &str,
    after: &str,
) -> Result<Vec<LaneNotification>, StorageError> {
    page(conn, destination, after, true)
}
fn page(
    conn: &Connection,
    destination: &str,
    after: &str,
    hide_settled: bool,
) -> Result<Vec<LaneNotification>, StorageError> {
    live_thread(conn, destination)?;
    let settled = if hide_settled {
        " AND NOT (n.state='acked' AND EXISTS(SELECT 1 FROM lanes c WHERE c.lane_id=n.lane_id AND c.current_close_id IS NOT NULL))"
    } else {
        ""
    };
    // Read-only: a row this build cannot read or match is left out instead of failing the
    // whole listing (claims set pending ones aside). No SQL limit: rows left out must not
    // end the page early.
    let mut statement = conn.prepare(&format!(
        "SELECT {LANE_ROW_COLUMNS},i.notification_id IS NOT NULL,i.lane_id,i.instruction_seq,t.thread_id
         FROM lane_notifications n
         LEFT JOIN lane_instructions i ON i.notification_id=n.notification_id
         LEFT JOIN lanes t ON t.lane_id=i.lane_id
         WHERE n.destination_thread_id=?1 AND n.notification_id>?2 AND n.state!='obsolete' AND {LIVE_NOTICE}{settled} ORDER BY n.notification_id"
    ))?;
    let mut rows = statement.query(params![destination, after])?;
    let mut result = Vec::new();
    let mut skipped = 0usize;
    while result.len() < LANE_DELIVERY_PAGE_MAX {
        let Some(row) = rows.next()? else {
            break;
        };
        let columns = LaneRowColumns::read(row, 0)?;
        let ledger = LaneLedgerLink::read(row, 7)?;
        let Ok(notice) = read_lane_row(&columns, ledger.as_ref()) else {
            skipped += 1;
            continue;
        };
        if json(&(&result, &notice))?.len() > LANE_DELIVERY_PAGE_BYTES - 512 {
            break;
        }
        result.push(notice);
    }
    if skipped != 0 {
        tracing::warn!(
            destination_thread_id = %destination,
            skipped,
            "unreadable lane notifications skipped in inbox page"
        );
    }
    Ok(result)
}
pub(crate) fn destination(
    conn: &Connection,
    thread: &str,
) -> Result<Option<LaneDeliveryDestination>, StorageError> {
    live_thread(conn, thread)?;
    let row: Option<(u64, bool, Option<String>)> = conn
        .query_row(
            "SELECT epoch,stopped,owner_json FROM lane_delivery_destinations WHERE thread_id=?1",
            [thread],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    row.map(|(epoch, stopped, owner)| {
        Ok(LaneDeliveryDestination {
            thread_id: thread.into(),
            epoch,
            stopped,
            owner: owner.as_deref().map(parse).transpose()?,
        })
    })
    .transpose()
}
/// Binding or Stop changes fence every previous claimant. Only the authenticated
/// host's explicit resume may clear Stop; caller holds its ownership mutation guard.
pub(crate) fn bind_destination(
    conn: &Connection,
    thread: &str,
    expected: u64,
    owner: LaneDeliveryOwner,
    action: LaneDestinationAction,
) -> Result<u64, StorageError> {
    live_thread(conn, thread)?;
    id(&owner.root_run_id)?;
    let tx = transaction(conn)?;
    tx.execute(
        "INSERT OR IGNORE INTO lane_delivery_destinations(thread_id) VALUES (?1)",
        [thread],
    )?;
    let consuming_owner = owner.clone();
    let changed=tx.execute("UPDATE lane_delivery_destinations SET epoch=epoch+1,owner_json=?3,stopped=CASE ?4 WHEN 'stop' THEN 1 WHEN 'resume' THEN 0 ELSE stopped END,lease_token=NULL,lease_until_ns=NULL,last_nack=CASE ?4 WHEN 'resume' THEN NULL ELSE last_nack END WHERE thread_id=?1 AND epoch=?2",params![thread,expected,json(&owner)?,match action { LaneDestinationAction::Bind=>"bind",LaneDestinationAction::Stop=>"stop",LaneDestinationAction::ExplicitUserResume | LaneDestinationAction::ExplicitChatContinuation=>"resume" }])?;
    if changed != 1 {
        return Err(conflict("stale_destination_epoch"));
    }
    let epoch = expected
        .checked_add(1)
        .ok_or(StorageError::OutOfRange("destination epoch"))?;
    if action == LaneDestinationAction::ExplicitChatContinuation
        && active_recovery(&tx, thread)?
            .is_some_and(|episode| episode.is_activated_claim_requires_chat_resume())
    {
        // The human continued the chat the refusal asked for, whether or not its snapshot
        // changed (a live root's did not): this one episode is over.
        resolve_recovery_destination(&tx, thread)?;
    } else if matches!(
        action,
        LaneDestinationAction::ExplicitUserResume | LaneDestinationAction::ExplicitChatContinuation
    ) {
        resolve_recovery_destination_keeping_chat_resume(&tx, thread)?;
    }
    if action == LaneDestinationAction::ExplicitChatContinuation {
        consume_activated_claim_notice(&tx, thread, &consuming_owner)?;
    }
    tx.commit()?;
    Ok(epoch)
}
pub(crate) fn claim<N: OutboxNotice>(
    conn: &Connection,
    request: LaneClaimRequest,
) -> Result<LaneClaimResult<N>, StorageError> {
    live_thread(conn, &request.destination_thread_id)?;
    id(&request.token)?;
    id(&request.owner.root_run_id)?;
    if request.lease_until_ns <= request.now_ns {
        return Err(conflict("invalid_lease"));
    }
    let tx = transaction(conn)?;
    tx.execute(
        "INSERT OR IGNORE INTO lane_delivery_destinations(thread_id) VALUES (?1)",
        [&request.destination_thread_id],
    )?;
    let (epoch,stopped,owner,claim_epoch,until):(u64,bool,Option<String>,u64,Option<i64>)=tx.query_row("SELECT epoch,stopped,owner_json,claim_epoch,lease_until_ns FROM lane_delivery_destinations WHERE thread_id=?1",[&request.destination_thread_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    if epoch != request.expected_destination_epoch {
        return Err(conflict("stale_destination_epoch"));
    }
    if stopped {
        return Ok(LaneClaimResult::Stopped);
    }
    if owner
        .as_deref()
        .map(parse::<LaneDeliveryOwner>)
        .transpose()?
        .is_some_and(|owner| owner != request.owner)
    {
        return Err(conflict("stale_binding"));
    }
    let deleted: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?1)",
        [&request.owner.root_run_id],
        |r| r.get(0),
    )?;
    if deleted {
        return Err(StorageError::Tombstoned {
            run_id: Some(request.owner.root_run_id),
            thread_id: None,
        });
    }
    if until.is_some_and(|until| until > request.now_ns) {
        return Ok(LaneClaimResult::Busy);
    }
    // A committed receipt is enough to repair sender ACK state without a wake.
    // Do not touch a current claimant: owner/epoch and the lease were checked above.
    // Limit the work and require the exact non-user receipt, not just a matching ID.
    let repaired = tx.execute(
        &format!(
            "UPDATE lane_notifications SET state='acked' WHERE notification_id IN (
         SELECT n.notification_id FROM lane_notifications n
         JOIN host_input_receipts r ON r.prompt_id=n.receipt_prompt_id
         WHERE n.destination_thread_id=?1 AND n.state='pending' AND {live_notice}
           AND {receipt_proof}
           AND {repair_receipt_fence}
         ORDER BY n.notification_id LIMIT 20)",
            live_notice = N::LIVE_NOTICE,
            receipt_proof = receipt_proof_sql(N::RECEIPT_PREFIX, N::PROVENANCE_KIND),
            repair_receipt_fence = N::REPAIR_RECEIPT_FENCE,
        ),
        [&request.destination_thread_id],
    )?;
    let Candidates { rows, settled } = N::candidates(
        &tx,
        &request.destination_thread_id,
        request.allow_non_waking,
        request.now_ns,
    )?;
    let mut notifications = Vec::new();
    let mut extra_bytes = 0;
    for (value, _) in rows {
        let notice: N = parse(&value)?;
        extra_bytes += notice.presentation_reservation(&tx, &request.destination_thread_id)?;
        // This tuple serialization charges at least the escaped reference lines
        // (including their newlines). PR notices reserve no extra bytes.
        if json(&(&notifications, &notice))?.len() + extra_bytes
            > LANE_DELIVERY_PAGE_BYTES - LANE_DELIVERY_HEADER_RESERVE_BYTES
        {
            break;
        }
        notifications.push(notice);
    }
    if notifications.is_empty() {
        if repaired != 0 || settled != 0 {
            tx.commit()?;
        }
        return Ok(LaneClaimResult::Empty);
    }
    let claim_epoch = claim_epoch
        .checked_add(1)
        .ok_or(StorageError::OutOfRange("claim epoch"))?;
    tx.execute("UPDATE lane_delivery_destinations SET claim_epoch=?2,owner_json=?3,lease_token=?4,lease_until_ns=?5,last_nack=NULL WHERE thread_id=?1",params![request.destination_thread_id,claim_epoch,json(&request.owner)?,request.token,request.lease_until_ns])?;
    for notice in &notifications {
        tx.execute(
            "UPDATE lane_notifications SET claim_epoch=?2 WHERE notification_id=?1",
            params![notice.notification_id(), claim_epoch],
        )?;
    }
    tx.commit()?;
    Ok(LaneClaimResult::Claimed(LaneDeliveryClaim {
        destination_thread_id: request.destination_thread_id,
        destination_epoch: epoch,
        claim_epoch,
        token: request.token,
        lease_until_ns: request.lease_until_ns,
        owner: request.owner,
        completed_root_wake: !request.allow_non_waking,
        notifications,
    }))
}
/// Read one consistent snapshot; unlike accept/ACK, this creates no receipt or
/// delivery progress. The runtime holds its restore gate across wake admission.
pub(crate) fn validate_claim<N: OutboxNotice>(
    conn: &Connection,
    claim: &LaneDeliveryClaim<N>,
    now_ns: i64,
) -> Result<(), StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    check_claim(&tx, claim, now_ns)?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn check_claim<N: OutboxNotice>(
    conn: &Connection,
    claim: &LaneDeliveryClaim<N>,
    now_ns: i64,
) -> Result<(), StorageError> {
    live_thread(conn, &claim.destination_thread_id)?;
    let valid:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM lane_delivery_destinations WHERE thread_id=?1 AND epoch=?2 AND claim_epoch=?3 AND lease_token=?4 AND lease_until_ns>?5 AND stopped=0 AND owner_json=?6)",params![claim.destination_thread_id,claim.destination_epoch,claim.claim_epoch,claim.token,now_ns,json(&claim.owner)?],|r|r.get(0))?;
    if !valid {
        return Err(conflict("stale_claim"));
    }
    if claim.notifications.is_empty() || claim.notifications.len() > N::CLAIM_MAX {
        return Err(conflict("invalid_claim_members"));
    }
    for notice in &claim.notifications {
        notice.validate(conn, claim, received(conn, notice)?)?;
        let valid:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM lane_notifications WHERE notification_id=?1 AND claim_epoch=?2 AND destination_thread_id=?3 AND payload=?4 AND state='pending')",params![notice.notification_id(),claim.claim_epoch,claim.destination_thread_id,json(notice)?],|r|r.get(0))?;
        if !valid {
            return Err(conflict("stale_notification"));
        }
    }
    Ok(())
}
pub(crate) fn nack<N: OutboxNotice>(
    conn: &Connection,
    claim: &LaneDeliveryClaim<N>,
    reason: LaneDeliveryNack,
    now_ns: i64,
) -> Result<(), StorageError> {
    let tx = transaction(conn)?;
    // NACK must release the lease even if one member became obsolete meanwhile.
    let changed=tx.execute("UPDATE lane_delivery_destinations SET lease_token=NULL,lease_until_ns=NULL,last_nack=?6 WHERE thread_id=?1 AND epoch=?2 AND claim_epoch=?3 AND lease_token=?4 AND lease_until_ns>?5",params![claim.destination_thread_id,claim.destination_epoch,claim.claim_epoch,claim.token,now_ns,json(&reason)?])?;
    if changed != 1 {
        return Err(conflict("stale_claim"));
    }
    tx.commit()?;
    Ok(())
}
fn receipt_id<N: OutboxNotice>(notice: &N) -> String {
    format!("{}{}", N::RECEIPT_PREFIX, notice.notification_id())
}
fn received<N: OutboxNotice>(conn: &Connection, notice: &N) -> Result<bool, StorageError> {
    let receipts = crate::repo::host_input_receipt::for_ids(conn, &[receipt_id(notice)])?;
    Ok(receipts.iter().any(|receipt| {
        receipt.status == crate::HostInputStatus::Delivered
            && receipt.provenance == notice.provenance()
    }))
}
/// Host snapshot contains only the IDs missing from receipt_ids(). Fully received
/// retries do not overwrite a snapshot. Notifications are never host_inputs_json.
pub(crate) fn accept_delivery<N: OutboxNotice>(
    conn: &Connection,
    claim: &LaneDeliveryClaim<N>,
    write: crate::thread_index::SnapshotWrite,
    now_ns: i64,
    auto_fix_enabled: bool,
) -> Result<Option<crate::thread_index::SnapshotReceipt>, StorageError> {
    let tx = transaction(conn)?;
    check_claim(&tx, claim, now_ns)?;
    let record = &write.record;
    if record.run_id != claim.owner.root_run_id || record.parent_run_id.is_some() {
        return Err(conflict("snapshot_destination_mismatch"));
    }
    let mut missing = Vec::new();
    for notice in &claim.notifications {
        if !received(&tx, notice)? {
            missing.push(notice);
        }
    }
    if missing.is_empty() {
        return Ok(None);
    }
    let snapshot =
        crate::repo::thread_index::stage_snapshot(&tx, &write).map_err(StorageError::from)?;
    let mut wake_sources = std::collections::HashSet::<String>::new();
    for notice in missing {
        let receipt = crate::HostInputReceipt {
            prompt_id: receipt_id(notice),
            run_id: record.run_id.clone(),
            root_run_id: record.run_id.clone(),
            text: String::new(),
            status: crate::HostInputStatus::Delivered,
            reason: None,
            accepted_at_ns: now_ns,
            status_at_ns: now_ns,
            evidence_id: None,
            provenance: notice.provenance(),
        };
        crate::repo::host_input_receipt::insert(&tx, &receipt)?;
        tx.execute(
            "UPDATE lane_notifications SET receipt_prompt_id=?2 WHERE notification_id=?1",
            params![notice.notification_id(), receipt.prompt_id],
        )?;
        notice.adopt(&tx, claim, now_ns, auto_fix_enabled, &mut wake_sources)?;
    }
    tx.commit()?;
    Ok(Some(snapshot))
}
pub(crate) fn ack<N: OutboxNotice>(
    conn: &Connection,
    claim: &LaneDeliveryClaim<N>,
    now_ns: i64,
) -> Result<(), StorageError> {
    let tx = transaction(conn)?;
    let mut all_acked = !claim.notifications.is_empty();
    for notice in &claim.notifications {
        let acked:Option<bool>=tx.query_row("SELECT state='acked' AND destination_thread_id=?2 AND payload=?3 FROM lane_notifications WHERE notification_id=?1",params![notice.notification_id(),claim.destination_thread_id,json(notice)?],|r|r.get(0)).optional()?;
        all_acked &= acked == Some(true);
    }
    if all_acked {
        return Ok(());
    }
    check_claim(&tx, claim, now_ns)?;
    for notice in &claim.notifications {
        if !received(&tx, notice)? {
            return Err(conflict("receipt_required"));
        }
        tx.execute(
            "UPDATE lane_notifications SET state='acked' WHERE notification_id=?1",
            [notice.notification_id()],
        )?;
    }
    tx.execute("UPDATE lane_delivery_destinations SET lease_token=NULL,lease_until_ns=NULL WHERE thread_id=?1",[&claim.destination_thread_id])?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn pending_destinations(
    conn: &Connection,
    after: &str,
) -> Result<Vec<String>, StorageError> {
    // No SQL limit: destinations that cannot be read must not use up the page, which the
    // caller reads as the end of the scan when it is empty.
    const PAGE: usize = 20;
    let mut statement = conn.prepare(&format!(
        "SELECT thread_id FROM (
           SELECT n.destination_thread_id AS thread_id FROM lane_notifications n
           WHERE n.state='pending' AND ({LIVE_NOTICE} OR (n.source_kind='reminder'
             AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)))
           UNION
           SELECT d.thread_id FROM lane_delivery_destinations d
           JOIN run_contexts c ON c.run_id=json_extract(d.owner_json,'$.root_run_id')
           WHERE d.stopped=0 AND c.parent_run_id IS NULL
             AND c.terminal_phase IN ('Checkpoint','Error','Done')
             AND c.run_id NOT IN (SELECT run_id FROM run_tombstones)
             AND d.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
             AND CASE WHEN json_valid(c.config_json)
               THEN json_array_length(c.config_json,'$.spawn_credits.lane_presentations')>0 ELSE 0 END
         ) WHERE thread_id>?1 ORDER BY thread_id"
    ))?;
    let mut rows = statement.query([after])?;
    let mut destinations = Vec::new();
    let mut unreadable = 0usize;
    while destinations.len() < PAGE {
        let Some(row) = rows.next()? else {
            break;
        };
        match column(row, 0)? {
            Some(thread_id) => destinations.push(thread_id),
            None => unreadable += 1,
        }
    }
    if unreadable != 0 {
        tracing::warn!(
            unreadable,
            "unreadable lane delivery destinations skipped in scan"
        );
    }
    Ok(destinations)
}
pub(crate) fn receipt_ids<N: OutboxNotice>(
    conn: &Connection,
    claim: &LaneDeliveryClaim<N>,
) -> Result<Vec<String>, StorageError> {
    let mut ids = Vec::new();
    for notice in &claim.notifications {
        if received(conn, notice)? {
            ids.push(notice.notification_id().to_owned());
        }
    }
    Ok(ids)
}

/// Retires one row a claim settles. Only its state changes; a row that can no longer be
/// updated fails the whole claim.
fn set_aside(conn: &Connection, rowid: i64) -> Result<(), StorageError> {
    let changed = conn.execute(
        concat!(
            "UPDATE lane_notifications SET state='obsolete' WHERE rowid=?1 AND ",
            queued_head!("lane_notifications")
        ),
        [rowid],
    )?;
    if changed != 1 {
        return Err(conflict("notice_not_set_aside"));
    }
    Ok(())
}

/// What [`withdraw_unusable_instructions`] did.
#[derive(Default)]
struct Settled {
    withdrawn: usize,
    /// The row of the first instruction that passes.
    head: Option<i64>,
    /// The lane and its revision as the ledger rows were read, and the sequence number of the
    /// first withdrawn one that has one.
    lane_id: Option<String>,
    lane_revision: Option<u64>,
    first_seq: Option<u64>,
}

/// Settles the head of the instruction queue of the lane whose thread `destination` is. From
/// its oldest queued instruction in ledger order, withdraws each one this build cannot read,
/// know or match, each of an earlier management revision, and each whose receipt ID another
/// notice holds, at most one page. Returns how many were withdrawn, and the row of the first
/// one that passes, the only instruction this claim may deliver.
fn withdraw_unusable_instructions(
    conn: &Connection,
    destination: &str,
) -> Result<Settled, StorageError> {
    // One row past the page: it is only judged, and delivered if it passes.
    let mut statement = conn.prepare(&format!(
        "SELECT n.rowid,{LANE_ROW_COLUMNS},1,i.lane_id,i.instruction_seq,l.thread_id,l.management_revision,
           EXISTS(SELECT 1 FROM lane_notifications o WHERE o.receipt_prompt_id='{prefix}'||n.notification_id)
         FROM lanes l JOIN lane_instructions i ON i.lane_id=l.lane_id
         JOIN lane_notifications n ON n.notification_id=i.notification_id
         WHERE l.thread_id=?1 AND {head} ORDER BY i.instruction_seq LIMIT {limit}",
        prefix = LaneNotification::RECEIPT_PREFIX,
        head = queued_head!("n"),
        limit = LANE_DELIVERY_PAGE_MAX + 1,
    ))?;
    let mut rows = statement.query([destination])?;
    let mut unusable = Vec::new();
    let mut settled = Settled::default();
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let columns = LaneRowColumns::read(row, 1)?;
        let ledger = LaneLedgerLink::read(row, 8)?;
        let lane_revision: Option<u64> = column(row, 12)?;
        let taken: bool = row.get(13)?;
        let problem = classify_lane_row(&columns, ledger.as_ref()).or_else(|| {
            if lane_revision.is_some_and(|now| columns.management_revision != Some(now)) {
                Some(LaneNoticeProblem::StaleRevision)
            } else {
                taken.then_some(LaneNoticeProblem::ReceiptConflict)
            }
        });
        let Some(problem) = problem else {
            settled.head = Some(rowid);
            break;
        };
        if unusable.len() == LANE_DELIVERY_PAGE_MAX {
            break;
        }
        if let Some(ledger) = &ledger {
            settled.lane_id = settled.lane_id.or_else(|| ledger.lane_id.clone());
            settled.first_seq = settled.first_seq.or(ledger.instruction_seq);
        }
        settled.lane_revision = settled.lane_revision.or(lane_revision);
        unusable.push((rowid, problem));
    }
    drop(rows);
    drop(statement);
    for (rowid, problem) in &unusable {
        set_aside(conn, *rowid)?;
        // Fixed values only: the stored row may hold user data.
        tracing::warn!(
            destination_thread_id = %destination,
            rowid,
            problem = ?problem,
            "queued lane instruction withdrawn"
        );
    }
    settled.withdrawn = unusable.len();
    Ok(settled)
}

/// Retires every unreceived notice addressed to `destination` that no ledger entry holds and
/// this build cannot read, know or match, whatever its revision or kind and whether or not it
/// could be delivered. There is no limit: one left behind would fail the selection.
fn set_aside_unreadable_notices(
    conn: &Connection,
    destination: &str,
) -> Result<usize, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT n.rowid,{LANE_ROW_COLUMNS} FROM lane_notifications n
         LEFT JOIN lane_instructions i ON i.notification_id=n.notification_id
         WHERE n.destination_thread_id=?1 AND {head} AND i.notification_id IS NULL
           AND NOT EXISTS(SELECT 1 FROM lane_notifications o WHERE o.receipt_prompt_id='{prefix}'||n.notification_id)
         ORDER BY n.rowid",
        head = queued_head!("n"),
        prefix = LaneNotification::RECEIPT_PREFIX,
    ))?;
    let mut rows = statement.query([destination])?;
    let mut unreadable = Vec::new();
    while let Some(row) = rows.next()? {
        if let Some(problem) = classify_lane_row(&LaneRowColumns::read(row, 1)?, None) {
            unreadable.push((row.get::<_, i64>(0)?, problem));
        }
    }
    drop(rows);
    drop(statement);
    for (rowid, problem) in &unreadable {
        set_aside(conn, *rowid)?;
        tracing::warn!(
            destination_thread_id = %destination,
            rowid,
            problem = ?problem,
            "lane notification set aside as obsolete"
        );
    }
    Ok(unreadable.len())
}

/// The rows one claim may deliver, as (payload, notification ID), and how many rows its source
/// withdrew or retired first, which is committed even when nothing is claimed.
pub(crate) struct Candidates {
    rows: Vec<(String, String)>,
    settled: usize,
}
fn candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String)> {
    Ok((row.get(0)?, row.get(1)?))
}

/// One source per claim: the concrete notice type fixes all SQL selection and
/// receipt identity. Destination lease, fencing, snapshot adoption and ACK are shared.
pub(crate) trait OutboxNotice: Serialize + DeserializeOwned + Sized {
    const CLAIM_MAX: usize = LANE_DELIVERY_PAGE_MAX;
    const REPAIR_RECEIPT_FENCE: &'static str = "1";
    const LIVE_NOTICE: &'static str;
    const ELIGIBLE_QUERY: &'static str;
    const RECEIPT_PREFIX: &'static str;
    const PROVENANCE_KIND: &'static str;
    fn notification_id(&self) -> &str;
    /// Selects the rows of one claim, inside its transaction and after every fence.
    fn candidates(
        conn: &Connection,
        destination: &str,
        allow_non_waking: bool,
        _now_ns: i64,
    ) -> Result<Candidates, StorageError> {
        let mut statement = conn.prepare(Self::ELIGIBLE_QUERY)?;
        let rows = statement
            .query_map(params![destination, allow_non_waking], candidate)?
            .collect::<Result<_, _>>()?;
        Ok(Candidates { rows, settled: 0 })
    }
    fn presentation_reservation(
        &self,
        _conn: &Connection,
        _destination: &str,
    ) -> Result<usize, StorageError> {
        Ok(0)
    }
    fn provenance(&self) -> crate::HostInputProvenance;
    fn validate(
        &self,
        conn: &Connection,
        claim: &LaneDeliveryClaim<Self>,
        received: bool,
    ) -> Result<(), StorageError>;
    fn adopt(
        &self,
        conn: &Connection,
        claim: &LaneDeliveryClaim<Self>,
        now_ns: i64,
        auto_fix_enabled: bool,
        wake_sources: &mut std::collections::HashSet<String>,
    ) -> Result<(), StorageError>;
}
impl OutboxNotice for LaneNotification {
    const LIVE_NOTICE: &'static str = LIVE_NOTICE;
    const RECEIPT_PREFIX: &'static str = "lane-notification:";
    const PROVENANCE_KIND: &'static str = "lane_notification";
    const ELIGIBLE_QUERY: &'static str = "WITH eligible AS NOT MATERIALIZED (
           SELECT n.payload,n.notification_id,n.event_kind,COALESCE(i.instruction_seq,0) AS seq FROM lane_notifications n
           JOIN lanes l ON l.lane_id=n.lane_id
           LEFT JOIN lane_instructions i ON i.notification_id=n.notification_id
           WHERE n.destination_thread_id=?1 AND n.state='pending' AND n.source_kind='lane' AND (n.event_kind IN ('answer','instruction') OR n.source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)) AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND EXISTS(SELECT 1 FROM lanes l WHERE l.lane_id=n.lane_id AND l.management_revision=n.management_revision AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones))
             AND n.receipt_prompt_id IS NULL
             AND NOT EXISTS(SELECT 1 FROM lane_notifications o WHERE o.receipt_prompt_id='lane-notification:'||n.notification_id)
             AND (n.event_kind='answer' OR COALESCE(json_extract(l.wake_guard_json,'$.suppressed'),0)=0)
             AND (i.notification_id IS NULL OR n.rowid=?3)
         )
         SELECT payload,notification_id FROM eligible
         WHERE ?2 OR EXISTS(SELECT 1 FROM eligible WHERE event_kind IN ('question','ready','failed','answer','nudge','instruction'))
         ORDER BY CASE WHEN ?2 OR event_kind IN ('question','ready','failed','answer','nudge','instruction') THEN 0 ELSE 1 END,
                  seq, notification_id LIMIT 20";
    fn notification_id(&self) -> &str {
        &self.notification_id
    }
    /// Settles the instruction queue and the unreadable rows of the destination, then selects
    /// once: `ELIGIBLE_QUERY` takes a ledger row only as the head just judged (`?3`). The lead
    /// is told of what the queue withdrew.
    fn candidates(
        conn: &Connection,
        destination: &str,
        allow_non_waking: bool,
        now_ns: i64,
    ) -> Result<Candidates, StorageError> {
        let Settled {
            withdrawn,
            head,
            lane_id,
            lane_revision,
            first_seq,
        } = withdraw_unusable_instructions(conn, destination)?;
        if withdrawn > 0 {
            crate::repo::lane_withdrawals::after_delivery_withdrawal(
                conn,
                &crate::repo::lane_withdrawals::DeliveryWithdrawal {
                    lane_thread_id: destination,
                    lane_id: lane_id.as_deref(),
                    lane_revision,
                    first_seq,
                    count: withdrawn as u64,
                },
                now_ns,
            )?;
        }
        let retired = set_aside_unreadable_notices(conn, destination)?;
        let mut statement = conn.prepare(Self::ELIGIBLE_QUERY)?;
        let rows = statement
            .query_map(params![destination, allow_non_waking, head], candidate)?
            .collect::<Result<_, _>>()?;
        Ok(Candidates {
            rows,
            settled: withdrawn + retired,
        })
    }
    fn presentation_reservation(
        &self,
        conn: &Connection,
        destination: &str,
    ) -> Result<usize, StorageError> {
        let close_withdrawal = match self.kind {
            LaneNotificationKind::Closed { .. } => {
                crate::lane_delivery::LANE_CLOSE_WITHDRAWAL_RESERVE_BYTES
            }
            _ => 0,
        };
        Ok(
            super::user_answers::presentation_reservation(conn, destination, self)?
                + super::question_groups::presentation_reservation(conn, destination, self)?
                + close_withdrawal,
        )
    }
    fn provenance(&self) -> crate::HostInputProvenance {
        crate::HostInputProvenance::LaneNotification {
            notification_id: self.notification_id.clone(),
            destination_thread_id: self.destination_thread_id.clone(),
        }
    }
    fn validate(
        &self,
        conn: &Connection,
        claim: &LaneDeliveryClaim,
        received: bool,
    ) -> Result<(), StorageError> {
        if !received {
            crate::repo::lane_control::check_nudge(conn, self)?;
        }
        // Accepted Answer provenance may outlive the old lead; the requester
        // and current lane/destination/claim remain authoritative.
        if !matches!(
            self.kind,
            LaneNotificationKind::Answer { .. } | LaneNotificationKind::Instruction { .. }
        ) {
            live_thread(conn, &self.source_thread_id)?;
        }
        let current = lane_header(conn, &self.lane_id)?;
        if matches!(self.kind, LaneNotificationKind::Nudge { .. })
            && (current.root_run_id.as_deref() != Some(&claim.owner.root_run_id)
                || current.generation != claim.owner.generation)
        {
            return Err(StorageError::LaneOperation(
                event_bus::lane::LaneOperationError::OwnershipLost,
            ));
        }
        management(current.management_revision, self.management_revision)
    }
    fn adopt(
        &self,
        conn: &Connection,
        claim: &LaneDeliveryClaim,
        now_ns: i64,
        _auto_fix_enabled: bool,
        wake_sources: &mut std::collections::HashSet<String>,
    ) -> Result<(), StorageError> {
        crate::repo::lane_control::accept_nudge(conn, self)?;
        // Another source may already have revived this destination. Actual
        // ordinary input acceptance is progress even without a new restore.
        if !matches!(self.kind, LaneNotificationKind::Nudge { .. }) {
            resolve_recovery_destination(conn, &self.destination_thread_id)?;
        }
        let source = lane_header(conn, &self.lane_id)?;
        // An instruction is neither new work nor a reason to retire evidence: the brief
        // trigger already did that at acceptance. Receipt alone is not progress.
        if source.thread_id == self.destination_thread_id
            && !matches!(self.kind, LaneNotificationKind::Instruction { .. })
        {
            // Input that already existed when the close was made (a pending Answer,
            // replayed after a restore) is not new input: it leaves the close standing.
            let predates_close = conn
                .query_row(
                    "SELECT json_extract(c.payload,'$.at_ns') FROM lanes l JOIN lane_closes c ON c.close_id=l.current_close_id WHERE l.lane_id=?1",
                    [&self.lane_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten()
                .is_some_and(|closed_at| self.created_at_ns <= closed_at);
            crate::repo::lane_control::input_progress(
                conn,
                &self.lane_id,
                !predates_close,
                matches!(
                    self.kind,
                    LaneNotificationKind::Intervention { .. } | LaneNotificationKind::Answer { .. }
                ),
                now_ns,
            )?;
        }
        // A passive notice is not a causal notice: it neither advances the wake guard nor makes
        // the lane a wake source (it never woke the lead in the first place).
        if claim.completed_root_wake
            && !self.kind.is_passive()
            && !matches!(
                self.kind,
                LaneNotificationKind::Answer { .. } | LaneNotificationKind::Nudge { .. }
            )
            && !wake_sources.contains(&self.lane_id)
        {
            // A run-only tombstone can hide the answer without obsoleting its
            // reference. This informational passenger did not wake the lead;
            // a write to its tombstoned source root must not block the receipt
            // or the other notices that actually woke the lead.
            if matches!(self.kind, LaneNotificationKind::UserAnswered { .. })
                && conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?1)",
                    [source.root_run_id.as_deref()],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Ok(());
            }
            wake_sources.insert(self.lane_id.clone());
            let expected = guard(conn, &self.lane_id)?.revision;
            guards::update_guard_in_transaction(
                conn,
                &self.lane_id,
                expected,
                LaneGuardSignal::WakeBatch {
                    batch_id: format!("lane-batch:{}", self.notification_id),
                },
            )?;
        }
        Ok(())
    }
}
