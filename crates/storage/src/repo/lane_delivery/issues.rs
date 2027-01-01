//! The lane notices of one thread that the current checks find a problem with. Read-only: it
//! changes no delivery, wake or receipt, and looks at no Stop, lease or wake guard.
use std::collections::BTreeMap;

use super::*;
use crate::lanes::{kind_is_showable, lane_id_is_nameable};

/// The lane notices addressed to `thread`, or of a lane it leads or is, in row order. Only the
/// rows with a problem are returned. A column that does not decode is a problem of its row; a
/// failure of the database is an error. A row the instruction ledger holds belongs to its
/// ledger lane, whatever its columns name, and is listed to that lane's thread and current
/// lead only.
pub(crate) fn record_issues(
    conn: &Connection,
    thread: &str,
) -> Result<Vec<LaneRecordIssueRow>, StorageError> {
    // Indexed branches rather than an OR. A ledger row needs only its lane's thread to exist;
    // for any other the tombstone conditions are those of `LIVE_NOTICE`. No state or revision
    // leaves a row out.
    let mut statement = conn.prepare(&format!(
        "WITH candidates(rid) AS (
           SELECT rowid FROM lane_notifications WHERE destination_thread_id=?1 AND source_kind='lane'
           UNION
           SELECT rowid FROM lane_notifications WHERE source_kind='lane' AND source_key IN (SELECT lane_id FROM lanes WHERE lead_thread_id=?1 OR thread_id=?1)
           UNION
           SELECT n.rowid FROM lanes a JOIN lane_instructions li ON li.lane_id=a.lane_id
             JOIN lane_notifications n ON n.notification_id=li.notification_id
             WHERE a.lead_thread_id=?1 OR a.thread_id=?1
         )
         SELECT {LANE_ROW_COLUMNS},n.state,n.receipt_prompt_id IS NOT NULL,
           CASE WHEN i.notification_id IS NULL THEN l.management_revision ELSE t.management_revision END,
           i.notification_id IS NOT NULL,i.lane_id,i.instruction_seq,t.thread_id,
           EXISTS(SELECT 1 FROM host_input_receipts r WHERE r.prompt_id=n.receipt_prompt_id AND {proof}),
           EXISTS(SELECT 1 FROM lane_notifications o WHERE o.receipt_prompt_id='{prefix}'||n.notification_id AND o.rowid<>n.rowid)
         FROM candidates c
         JOIN lane_notifications n ON n.rowid=c.rid
         LEFT JOIN lanes l ON l.lane_id=n.lane_id
         LEFT JOIN lane_instructions i ON i.notification_id=n.notification_id
         LEFT JOIN lanes t ON t.lane_id=i.lane_id
         WHERE (i.notification_id IS NULL
             AND l.lane_id IS NOT NULL
             AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
             AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
             AND (n.event_kind IN ('answer','instruction')
                  OR n.source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)))
           OR (t.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
             AND (t.thread_id=?1 OR t.lead_thread_id=?1))
         ORDER BY n.rowid",
        prefix = LaneNotification::RECEIPT_PREFIX,
        proof = receipt_proof_sql(
            LaneNotification::RECEIPT_PREFIX,
            LaneNotification::PROVENANCE_KIND
        ),
    ))?;
    let mut rows = statement.query([thread])?;
    // Per ledger lane, read once: its two oldest pending instructions.
    let mut heads = BTreeMap::new();
    let mut issues = Vec::new();
    while let Some(row) = rows.next()? {
        let columns = LaneRowColumns::read(row, 0)?;
        let state: Option<String> = column(row, 7)?;
        let has_receipt: bool = row.get(8)?;
        let lane_revision: Option<u64> = column(row, 9)?;
        let ledger = LaneLedgerLink::read(row, 10)?;
        let proven: bool = row.get(14)?;
        let taken: bool = row.get(15)?;
        let pending = state.as_deref() == Some("pending");
        let problem = classify_lane_row(&columns, ledger.as_ref()).or_else(|| {
            if !pending {
                None
            } else if lane_revision.is_some_and(|now| columns.management_revision != Some(now)) {
                Some(LaneNoticeProblem::StaleRevision)
            } else if !has_receipt && taken {
                Some(LaneNoticeProblem::ReceiptConflict)
            } else if has_receipt && !proven {
                Some(LaneNoticeProblem::ReceiptUnproven)
            } else {
                None
            }
        });
        let Some(problem) = problem else {
            continue;
        };
        let instruction_seq = ledger.as_ref().and_then(|entry| entry.instruction_seq);
        let ledger_lane = ledger.as_ref().and_then(|entry| entry.lane_id.as_deref());
        let holds_back_instructions = match (ledger_lane, instruction_seq) {
            (Some(lane_id), Some(seq)) if pending => {
                if !heads.contains_key(lane_id) {
                    heads.insert(lane_id.to_owned(), oldest_pending(conn, lane_id)?);
                }
                matches!(heads[lane_id].as_slice(), [Some(oldest), _] if *oldest == seq)
            }
            _ => false,
        };
        let state = match state.as_deref() {
            Some("pending") => LaneNoticeState::Pending,
            Some("acked") => LaneNoticeState::Acknowledged,
            Some("obsolete") if ledger.is_some() && !has_receipt => LaneNoticeState::Withdrawn,
            Some("obsolete") => LaneNoticeState::Retired,
            _ => LaneNoticeState::Unknown,
        };
        let receipt = match (has_receipt, proven) {
            (false, _) => LaneNoticeReceipt::NotReceived,
            (true, true) => LaneNoticeReceipt::Received,
            (true, false) => LaneNoticeReceipt::ReceivedUnproven,
        };
        let lane_id = if ledger.is_some() {
            ledger_lane.map(str::to_owned)
        } else {
            columns.lane_id
        };
        issues.push(LaneRecordIssueRow {
            lane_id: lane_id.filter(|id| lane_id_is_nameable(id)),
            kind: columns.event_kind.filter(|kind| kind_is_showable(kind)),
            instruction_seq,
            problem,
            state,
            receipt,
            holds_back_instructions,
        });
    }
    Ok(issues)
}

/// The sequence numbers of the lane's two oldest queued instructions: the ones a claim may
/// still settle or deliver (`queued_head!`).
fn oldest_pending(conn: &Connection, lane_id: &str) -> Result<Vec<Option<u64>>, StorageError> {
    let mut statement = conn.prepare_cached(concat!(
        "SELECT p.instruction_seq FROM lane_instructions p JOIN lane_notifications pn ON pn.notification_id=p.notification_id WHERE p.lane_id=?1 AND ",
        queued_head!("pn"),
        " ORDER BY p.instruction_seq LIMIT 2"
    ))?;
    let mut rows = statement.query([lane_id])?;
    let mut sequences = Vec::new();
    while let Some(row) = rows.next()? {
        sequences.push(column(row, 0)?);
    }
    Ok(sequences)
}
