//! The lane notices of one thread that the current checks find a problem with. Read-only: it
//! changes no delivery, wake or receipt, and looks at no Stop, lease or wake guard.
use std::collections::BTreeMap;

use rusqlite::{Row, types::FromSql};

use super::classify::{LaneLedgerLink, LaneRowColumns, classify_lane_row};
use super::*;
use crate::lanes::{kind_is_showable, lane_id_is_nameable};

/// The lane notices addressed to `thread`, or of a lane it leads or is, in row order. Only the
/// rows with a problem are returned. A column that does not decode is a problem of its row; a
/// failure of the database is an error.
pub(crate) fn record_issues(
    conn: &Connection,
    thread: &str,
) -> Result<Vec<LaneRecordIssueRow>, StorageError> {
    // Two indexed branches rather than an OR. The tombstone conditions are those of
    // `LIVE_NOTICE`, plus the ledger's rows: a lane's oldest queued instruction of a deleted
    // sender can still hold the later ones back. No state or revision leaves a row out.
    let mut statement = conn.prepare(&format!(
        "WITH candidates(rid) AS (
           SELECT rowid FROM lane_notifications WHERE destination_thread_id=?1 AND source_kind='lane'
           UNION
           SELECT rowid FROM lane_notifications WHERE source_kind='lane' AND source_key IN (SELECT lane_id FROM lanes WHERE lead_thread_id=?1 OR thread_id=?1)
         )
         SELECT n.notification_id,n.lane_id,n.event_kind,n.source_thread_id,n.destination_thread_id,n.management_revision,n.payload,n.state,
           n.receipt_prompt_id IS NOT NULL,l.management_revision,
           i.notification_id IS NOT NULL,i.lane_id,i.instruction_seq,t.thread_id,
           EXISTS(SELECT 1 FROM host_input_receipts r WHERE r.prompt_id=n.receipt_prompt_id AND {proof}),
           EXISTS(SELECT 1 FROM lane_notifications o WHERE o.receipt_prompt_id='{prefix}'||n.notification_id AND o.rowid<>n.rowid)
         FROM candidates c
         JOIN lane_notifications n ON n.rowid=c.rid
         JOIN lanes l ON l.lane_id=n.lane_id
         LEFT JOIN lane_instructions i ON i.notification_id=n.notification_id
         LEFT JOIN lanes t ON t.lane_id=i.lane_id
         WHERE l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
           AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
           AND (n.event_kind IN ('answer','instruction')
                OR i.notification_id IS NOT NULL
                OR n.source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones))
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
        let columns = LaneRowColumns {
            notification_id: column(row, 0)?,
            lane_id: column(row, 1)?,
            event_kind: column(row, 2)?,
            source_thread_id: column(row, 3)?,
            destination_thread_id: column(row, 4)?,
            management_revision: column(row, 5)?,
            payload: column(row, 6)?,
        };
        let state: Option<String> = column(row, 7)?;
        let has_receipt: bool = row.get(8)?;
        let lane_revision: Option<u64> = column(row, 9)?;
        let ledger = if row.get(10)? {
            Some(LaneLedgerLink {
                lane_id: column(row, 11)?,
                instruction_seq: column(row, 12)?,
                lane_thread_id: column::<Option<String>>(row, 13)?.flatten(),
            })
        } else {
            None
        };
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
        issues.push(LaneRecordIssueRow {
            lane_id: columns.lane_id.filter(|id| lane_id_is_nameable(id)),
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

/// The sequence numbers of the lane's two oldest pending instructions, with the claim's
/// predicate for the one it takes: pending, whether or not it holds a receipt.
fn oldest_pending(conn: &Connection, lane_id: &str) -> Result<Vec<Option<u64>>, StorageError> {
    let mut statement = conn.prepare_cached(
        "SELECT p.instruction_seq FROM lane_instructions p JOIN lane_notifications pn ON pn.notification_id=p.notification_id WHERE p.lane_id=?1 AND pn.state='pending' ORDER BY p.instruction_seq LIMIT 2",
    )?;
    let mut rows = statement.query([lane_id])?;
    let mut sequences = Vec::new();
    while let Some(row) = rows.next()? {
        sequences.push(column(row, 0)?);
    }
    Ok(sequences)
}

/// `None` for a column that does not decode; any other failure is the database's.
fn column<T: FromSql>(row: &Row<'_>, index: usize) -> Result<Option<T>, StorageError> {
    match row.get(index) {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            let error = StorageError::from(error);
            if error.is_data_decode_error() {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}
