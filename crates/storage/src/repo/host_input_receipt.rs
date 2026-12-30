use rusqlite::{Connection, params};

use crate::StorageError;
use crate::host_input::{HostInputReceipt, HostInputStatus, HostInputTransition, HostInputWrite};
use crate::lenient::{Lenient, Skipped};

const COLUMNS: &str = "prompt_id, run_id, root_run_id, text, image_count, status, reason, \
                       accepted_at_ns, status_at_ns, evidence_id, provenance_json";

/// Canonical JSON array of distinct, non-empty prompt IDs in first-seen order.
pub(crate) fn normalized_ids(json: &str) -> Result<String, StorageError> {
    let ids = parse_ids(json)?;
    serde_json::to_string(&ids).map_err(|error| StorageError::Serialization(error.to_string()))
}

pub(crate) fn parse_ids(json: &str) -> Result<Vec<String>, StorageError> {
    let ids: Vec<String> = serde_json::from_str(if json.is_empty() { "[]" } else { json })
        .map_err(|error| StorageError::Serialization(format!("host inputs: {error}")))?;
    let mut seen = std::collections::HashSet::new();
    Ok(ids
        .into_iter()
        .filter(|id| !id.is_empty() && seen.insert(id.clone()))
        .collect())
}

/// Stores the receipt. Returns how many pull request auto-fix guards could not be reset for a
/// user input (see [`crate::repo::pull_request_auto_fix::notify_user_input`]).
pub(crate) fn insert(conn: &Connection, receipt: &HostInputReceipt) -> Result<u32, StorageError> {
    receipt.validate()?;
    conn.execute(
        &format!(
            "INSERT INTO host_input_receipts ({COLUMNS}, acceptance_seq) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, \
              (SELECT COALESCE(MAX(acceptance_seq), 0) + 1 FROM host_input_receipts))"
        ),
        params![
            receipt.prompt_id,
            receipt.run_id,
            receipt.root_run_id,
            receipt.text,
            0_i64, // Retired image column; attachments have no receipt-side state.
            receipt.status.as_str(),
            receipt.reason,
            receipt.accepted_at_ns,
            receipt.status_at_ns,
            receipt.evidence_id,
            serde_json::to_string(&receipt.provenance)
                .map_err(|e| StorageError::Serialization(e.to_string()))?,
        ],
    )?;
    // The writer transaction also owns evidence/reference consumption and, on
    // restore, the snapshot. An outbox failure rolls all of them back.
    crate::repo::lane_delivery::notify_user_input(conn, receipt)?;
    crate::repo::pull_request_auto_fix::notify_user_input(conn, receipt)
}

/// Move `Accepted` receipts to their requested final state and return the
/// transitions that changed a row. Final states never change here.
pub(crate) fn transition(
    conn: &Connection,
    transitions: &[HostInputTransition],
    now_ns: i64,
) -> Result<Vec<HostInputTransition>, StorageError> {
    let mut statement = conn.prepare(
        "UPDATE host_input_receipts SET status = ?2, reason = ?3, status_at_ns = ?4 \
         WHERE prompt_id = ?1 AND status = 'accepted'",
    )?;
    let mut applied = Vec::new();
    for transition in transitions {
        if !transition.status.is_terminal() {
            return Err(StorageError::Serialization(
                "host input receipts only move to a final state".into(),
            ));
        }
        if statement.execute(params![
            transition.prompt_id,
            transition.status.as_str(),
            transition.reason,
            now_ns
        ])? == 1
        {
            applied.push(transition.clone());
        }
    }
    Ok(applied)
}

/// Mark the receipts a restored run's earlier incarnations left behind as
/// `Unknown`: `Accepted` ones, and `Delivered` ones its snapshot does not hold.
/// A provenance that is not JSON is left as it is: it would otherwise fail the
/// statement, and with it the snapshot saved in the same transaction.
fn reconcile(
    conn: &Connection,
    run_id: &str,
    host_inputs: &[String],
    reason: &str,
    now_ns: i64,
) -> Result<Vec<HostInputTransition>, StorageError> {
    let held = serde_json::to_string(host_inputs)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let mut statement = conn.prepare(
        "UPDATE host_input_receipts SET status = 'unknown', reason = ?3, status_at_ns = ?4 \
         WHERE run_id = ?1 \
         AND CASE WHEN json_valid(provenance_json) \
                  THEN json_extract(provenance_json,'$.kind')='user' ELSE 0 END \
         AND (status = 'accepted' OR (status = 'delivered' AND prompt_id NOT IN \
         (SELECT value FROM json_each(?2)))) RETURNING prompt_id",
    )?;
    let rows = statement.query_map(params![run_id, held, reason, now_ns], |row| row.get(0))?;
    rows.map(|prompt_id| {
        Ok(HostInputTransition {
            prompt_id: prompt_id?,
            status: HostInputStatus::Unknown,
            reason: Some(reason.into()),
        })
    })
    .collect()
}

/// Apply a write alongside `record`, the snapshot committed in the same transaction.
pub(crate) fn apply(
    conn: &Connection,
    record: Option<&crate::RunContextRecord>,
    write: &HostInputWrite,
    now_ns: i64,
) -> Result<Vec<HostInputTransition>, StorageError> {
    let mut applied = Vec::new();
    if let Some(reason) = &write.reconcile_reason {
        let record = record.ok_or_else(|| {
            StorageError::Serialization("host input reconciliation requires a snapshot".into())
        })?;
        applied.extend(reconcile(
            conn,
            &record.run_id,
            &parse_ids(&record.host_inputs_json)?,
            reason,
            now_ns,
        )?);
    }
    for receipt in &write.inserts {
        insert(conn, receipt)?;
    }
    applied.extend(transition(conn, &write.transitions, now_ns)?);
    Ok(applied)
}

/// Accepted receipts of `run_id` become `Unknown`; returns the changed IDs.
pub(crate) fn mark_unknown(
    conn: &Connection,
    run_id: &str,
    reason: &str,
    now_ns: i64,
) -> Result<Vec<String>, StorageError> {
    let mut statement = conn.prepare(
        "UPDATE host_input_receipts SET status = 'unknown', reason = ?2, status_at_ns = ?3 \
         WHERE run_id = ?1 AND status = 'accepted' RETURNING prompt_id",
    )?;
    let rows = statement.query_map(params![run_id, reason, now_ns], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Receipts for the given prompt IDs, in request order; missing IDs are skipped.
pub(crate) fn for_ids(
    conn: &Connection,
    ids: &[String],
) -> Result<Vec<HostInputReceipt>, StorageError> {
    let ids = serde_json::to_string(ids)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let mut statement = conn.prepare(&format!(
        "SELECT {} FROM json_each(?1) AS requested \
         JOIN host_input_receipts ON host_input_receipts.prompt_id = requested.value \
         WHERE host_input_receipts.run_id NOT IN (SELECT run_id FROM run_tombstones) \
           AND host_input_receipts.root_run_id NOT IN (SELECT run_id FROM run_tombstones) \
         ORDER BY requested.key",
        COLUMNS
            .split(", ")
            .map(|column| format!("host_input_receipts.{column}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))?;
    let rows = statement.query_map([ids], from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The rows stored under cloud recovery notice IDs, in request order. Tombstoned rows are
/// returned too: they still hold their ID, so an insert of it would fail.
pub(crate) fn notice_rows(
    conn: &Connection,
    ids: &[String],
) -> Result<Vec<crate::NoticeReceiptRow>, StorageError> {
    let ids = serde_json::to_string(ids)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let mut statement = conn.prepare(
        "SELECT requested.value, receipt.run_id, receipt.status, receipt.provenance_json,
             typeof(receipt.text) = 'text' AND octet_length(receipt.text) = 0,
             receipt.evidence_id IS NULL
         FROM json_each(?1) AS requested
         JOIN host_input_receipts AS receipt ON receipt.prompt_id = requested.value
         ORDER BY requested.key",
    )?;
    let rows = statement.query_map([ids], |row| {
        // A value of another type, or text that is not UTF-8, is unreadable on its own.
        let text = |index| -> rusqlite::Result<Option<String>> {
            Ok(row.get_ref(index)?.as_str().ok().map(str::to_owned))
        };
        Ok(crate::NoticeReceiptRow {
            prompt_id: row.get(0)?,
            run_id: text(1)?,
            status: text(2)?,
            provenance_text: text(3)?,
            text_empty: row.get(4)?,
            evidence_null: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Receipts of one run, oldest first.
pub(crate) fn for_run(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<HostInputReceipt>, StorageError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM host_input_receipts WHERE run_id = ?1 AND json_extract(provenance_json,'$.kind')='user' \
         AND run_id NOT IN (SELECT run_id FROM run_tombstones) \
         AND root_run_id NOT IN (SELECT run_id FROM run_tombstones) \
         ORDER BY accepted_at_ns, prompt_id"
    ))?;
    let rows = statement.query_map([run_id], from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HostInputReceipt> {
    let status: String = row.get(5)?;
    Ok(HostInputReceipt {
        provenance: serde_json::from_str(&row.get::<_, String>(10)?).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(e))
        })?,
        prompt_id: row.get(0)?,
        run_id: row.get(1)?,
        root_run_id: row.get(2)?,
        text: row.get(3)?,
        status: HostInputStatus::parse(&status).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                format!("unknown host input status {status}").into(),
            )
        })?,
        reason: row.get(6)?,
        accepted_at_ns: row.get(7)?,
        status_at_ns: row.get(8)?,
        evidence_id: row.get(9)?,
    })
}

/// What each given submission recorded, in request order; IDs without a
/// receipt are skipped. A submission without evidence has no skills.
///
/// Only the skill names are projected out of the stored attachments, in SQL, so
/// no skill body is read into memory. A row whose evidence cannot be read
/// reports that on its own entry (`unreadable`) and never fails the others.
pub(crate) fn origins(
    conn: &Connection,
    ids: &[String],
) -> Result<Vec<crate::HostInputOrigin>, StorageError> {
    let ids = serde_json::to_string(ids)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let mut statement = conn.prepare(
        "SELECT receipt.prompt_id, receipt.text, receipt.evidence_id, evidence.id, \
                CASE WHEN evidence.id IS NULL THEN NULL \
                     WHEN NOT json_valid(evidence.attachments_json) THEN NULL \
                     WHEN json_type(evidence.attachments_json) <> 'array' THEN NULL \
                     WHEN EXISTS (SELECT 1 FROM json_each(evidence.attachments_json) AS item \
                                  WHERE CASE WHEN item.type <> 'object' THEN 1 \
                                             WHEN json_type(item.value, '$.name') IS NOT 'text' \
                                             THEN 1 ELSE 0 END = 1) THEN NULL \
                     ELSE (SELECT json_group_array(json_extract(attachment.value, '$.name') \
                                                   ORDER BY attachment.key) \
                           FROM json_each(evidence.attachments_json) AS attachment) END \
         FROM json_each(?1) AS requested \
         JOIN host_input_receipts AS receipt ON receipt.prompt_id = requested.value \
         LEFT JOIN review_evidence AS evidence ON evidence.id = receipt.evidence_id \
             AND evidence.root_run_id NOT IN (SELECT run_id FROM run_tombstones) \
             AND evidence.target_run_id NOT IN (SELECT run_id FROM run_tombstones) \
         WHERE json_extract(receipt.provenance_json,'$.kind')='user' \
           AND receipt.run_id NOT IN (SELECT run_id FROM run_tombstones) \
           AND receipt.root_run_id NOT IN (SELECT run_id FROM run_tombstones) \
         ORDER BY requested.key",
    )?;
    let rows = statement.query_map([ids], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut origins = Vec::new();
    for row in rows {
        let (prompt_id, text, evidence_id, evidence_found, names) = row?;
        let (skills, unreadable) = match (evidence_id, evidence_found, names) {
            (None, ..) => (Vec::new(), None),
            (Some(_), None, _) => (Vec::new(), Some("its evidence row is missing".to_owned())),
            (Some(_), Some(_), None) => (
                Vec::new(),
                Some("its attachments are not a list of named skills".to_owned()),
            ),
            (Some(_), Some(_), Some(names)) => match serde_json::from_str::<Vec<String>>(&names) {
                Ok(names) => (names, None),
                Err(error) => (
                    Vec::new(),
                    Some(format!("its attachments have no readable names: {error}")),
                ),
            },
        };
        origins.push(crate::HostInputOrigin {
            prompt_id,
            text,
            skills,
            unreadable,
        });
    }
    Ok(origins)
}

/// Read committed transcript input descriptors, retaining long text in SQLite.
pub(crate) fn delivered_history(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<crate::host_input::DeliveredHostInput>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT prompt_id, run_id, CASE WHEN octet_length(text) <= 16384 THEN text END, octet_length(text), accepted_at_ns,
         coalesce(prompt_id = (SELECT prompt_id FROM host_input_receipts WHERE run_id = ?1
             AND json_extract(provenance_json,'$.kind')='user' ORDER BY acceptance_seq, accepted_at_ns, prompt_id LIMIT 1), 0),
         json_extract(provenance_json,'$.kind')='reminder',
         json_extract(provenance_json,'$.kind') IN ('discord_outcome','discord_candidate')
         FROM host_input_receipts WHERE run_id = ?1 AND status = 'delivered'
         AND json_extract(provenance_json,'$.kind') IN ('user','reminder','discord_outcome','discord_candidate')
         AND run_id NOT IN (SELECT run_id FROM run_tombstones)
         AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)
         ORDER BY accepted_at_ns, prompt_id"
    )?;
    let rows = statement.query_map([run_id], |row| {
        Ok((
            crate::host_input::DeliveredHostInput {
                prompt_id: row.get(0)?,
                run_id: row.get(1)?,
                text: row.get(2)?,
                text_bytes: row.get(3)?,
                accepted_at_ns: row.get(4)?,
                first_in_run: row.get(5)?,
                reminder: None,
                discord_report: None,
            },
            row.get::<_, bool>(6)?,
            row.get::<_, bool>(7)?,
        ))
    })?;
    let mut result = Vec::new();
    for row in rows {
        let (mut input, is_reminder, is_discord_report) = row?;
        if is_reminder {
            let Some(reminder) =
                crate::repo::reminders::for_delivery_receipt(conn, &input.prompt_id)?
            else {
                continue;
            };
            input.text = None;
            input.reminder = Some(reminder);
        }
        if is_discord_report {
            let Some(report) =
                crate::repo::discord_reports::for_delivery_receipt(conn, &input.prompt_id)?
            else {
                continue;
            };
            input.text = None;
            input.discord_report = Some(report);
        }
        result.push(input);
    }
    Ok(result)
}

/// [`delivered_history`] of every run in one statement, grouped by run, without text.
pub(crate) fn delivered_headers_all(
    conn: &Connection,
) -> Result<Vec<crate::host_input::DeliveredHostInputHeader>, StorageError> {
    // `first_in_run` ranks every human receipt of the run, whatever its status, before the
    // delivered and tombstone filters, as `delivered_history` does.
    let mut statement = conn.prepare(
        "SELECT prompt_id, run_id, accepted_at_ns, text_bytes, first_in_run, is_reminder, is_discord_report FROM (
             SELECT prompt_id, run_id, root_run_id, status, accepted_at_ns,
                 octet_length(text) AS text_bytes,
                 json_extract(provenance_json,'$.kind')='reminder' AS is_reminder,
                 json_extract(provenance_json,'$.kind') IN ('discord_outcome','discord_candidate') AS is_discord_report,
                 json_extract(provenance_json,'$.kind')='user' AND
                 ROW_NUMBER() OVER (PARTITION BY run_id, json_extract(provenance_json,'$.kind')
                     ORDER BY acceptance_seq, accepted_at_ns, prompt_id) = 1 AS first_in_run
             FROM host_input_receipts WHERE json_extract(provenance_json,'$.kind') IN ('user','reminder','discord_outcome','discord_candidate'))
         WHERE status = 'delivered'
         AND run_id NOT IN (SELECT run_id FROM run_tombstones)
         AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)
         ORDER BY run_id, accepted_at_ns, prompt_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(crate::host_input::DeliveredHostInputHeader {
            prompt_id: row.get(0)?,
            run_id: row.get(1)?,
            accepted_at_ns: row.get(2)?,
            text_bytes: row.get(3)?,
            first_in_run: row.get(4)?,
            is_reminder: row.get(5)?,
            is_discord_report: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The text of each of `prompt_ids` in request order, `None` above 16 KiB as in
/// [`delivered_history`]. IDs without a human receipt of a live run are skipped.
pub(crate) fn delivered_texts(
    conn: &Connection,
    prompt_ids: &[String],
) -> Result<Vec<(String, Option<String>)>, StorageError> {
    let ids = serde_json::to_string(prompt_ids)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let mut statement = conn.prepare(
        "SELECT receipt.prompt_id,
             CASE WHEN octet_length(receipt.text) <= 16384 THEN receipt.text END
         FROM json_each(?1) AS requested
         JOIN host_input_receipts AS receipt ON receipt.prompt_id = requested.value
         WHERE json_extract(receipt.provenance_json,'$.kind')='user'
         AND receipt.run_id NOT IN (SELECT run_id FROM run_tombstones)
         AND receipt.root_run_id NOT IN (SELECT run_id FROM run_tombstones)
         ORDER BY requested.key",
    )?;
    let rows = statement.query_map([ids], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Human delivery metadata; unlike for_run, this never selects the text column.
pub(crate) fn headers_for_run(
    conn: &Connection,
    run_id: &str,
) -> Result<Vec<crate::host_input::HostInputReceiptHeader>, StorageError> {
    let mut statement = conn.prepare_cached(
        "SELECT prompt_id, run_id, status, reason FROM host_input_receipts WHERE run_id=?1
        AND json_extract(provenance_json,'$.kind')='user'
        AND run_id NOT IN (SELECT run_id FROM run_tombstones)
        AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)
        ORDER BY accepted_at_ns, prompt_id",
    )?;
    let rows = statement.query_map([run_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    rows.map(|row| {
        let (prompt_id, run_id, status, reason) = row?;
        let status = HostInputStatus::parse(&status)
            .ok_or_else(|| StorageError::Serialization("invalid host input status".into()))?;
        Ok(crate::host_input::HostInputReceiptHeader {
            prompt_id,
            run_id,
            status,
            reason,
        })
    })
    .collect()
}

/// [`headers_for_run`] that leaves out, and counts, a receipt whose columns do not decode.
/// A provenance that is not valid JSON cannot be compared with `'user'`, which would fail
/// the statement at the row, so `json_valid` tells it apart in SQL: such a receipt is
/// listed by the statement (it may be a person's) and counted here, not returned. A valid
/// provenance of another kind is not listed, as in [`headers_for_run`]. The text column
/// is not selected.
pub(crate) fn headers_for_run_lenient(
    conn: &Connection,
    run_id: &str,
) -> Result<Lenient<Vec<crate::host_input::HostInputReceiptHeader>>, StorageError> {
    let mut skipped = Skipped::default();
    let mut headers = Vec::new();
    let mut statement = conn.prepare_cached(
        "SELECT prompt_id, run_id, status, json_valid(provenance_json), reason \
         FROM host_input_receipts WHERE run_id=?1
        AND CASE WHEN json_valid(provenance_json) \
                 THEN json_extract(provenance_json,'$.kind')='user' ELSE 1 END
        AND run_id NOT IN (SELECT run_id FROM run_tombstones)
        AND root_run_id NOT IN (SELECT run_id FROM run_tombstones)
        ORDER BY accepted_at_ns, prompt_id",
    )?;
    let mut rows = statement.query([run_id])?;
    while let Some(row) = rows.next()? {
        let columns: rusqlite::Result<(String, String, String, bool, Option<String>)> = (|| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })(
        );
        let Some((prompt_id, run_id, status, valid, reason)) =
            skipped.row(columns.map_err(StorageError::from))?
        else {
            continue;
        };
        let header = (|| {
            if !valid {
                return Err(StorageError::Serialization(
                    "host input provenance is not JSON".into(),
                ));
            }
            let status = HostInputStatus::parse(&status)
                .ok_or_else(|| StorageError::Serialization("invalid host input status".into()))?;
            Ok(crate::host_input::HostInputReceiptHeader {
                prompt_id,
                run_id,
                status,
                reason,
            })
        })();
        if let Some(header) = skipped.row(header)? {
            headers.push(header);
        }
    }
    Ok(skipped.finish(headers))
}
