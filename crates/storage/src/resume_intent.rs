//! Durable execution intent; the payload never grants execution authority.
use crate::{Database, StorageError};
use rusqlite::{OptionalExtension, params};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeIntentRecord {
    pub run_id: String,
    pub incarnation: String,
    pub payload: String,
}

/// Delivery and usage-flush failures are distinct from errors preparing or
/// writing the intent/snapshot and failures to receive the writer's reply.
#[derive(Debug, PartialEq)]
pub enum IntentCommitError<E> {
    /// The writer channel was closed before the command could be enqueued.
    NotSent,
    /// The intent/snapshot write did not start; buffered usage is retained.
    FlushUsage(StorageError),
    /// Failure preparing or writing the intent/snapshot, or a lost reply.
    Write(E),
}

impl<E: From<StorageError>> IntentCommitError<E> {
    pub(crate) fn into_write_error(self) -> E {
        match self {
            Self::NotSent => StorageError::WriterClosed.into(),
            Self::FlushUsage(error) => error.into(),
            Self::Write(error) => error,
        }
    }
}

/// Acknowledged conditional write for a completed or fenced, unregistered intent.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum ResumeIntentWriteOutcome {
    /// The still-current incarnation was updated.
    Saved,
    /// A durable successor already exists and was left unchanged.
    Replaced { current: String },
}

/// A registered execution may keep its in-memory prefix, but cannot replay a
/// rejected prefix after losing that execution. The ACK covers both outcomes.
pub struct LiveResumeIntentWrite {
    pub outcome: ResumeIntentWriteOutcome,
    pub replay_secret_detected: bool,
}

/// Read-only rejection is required for rows still owned by an unpublished cut
/// or a claim. A retained endpoint additionally supplies its original wake CAS.
#[derive(Debug)]
pub struct ReplayRevocation {
    pub expected: ResumeIntentRecord,
    pub expected_revision: u64,
    pub wake: Option<crate::recovery::restart::ArchivedWaitingWake>,
}

pub(crate) fn revoke_unowned_replay(
    conn: &rusqlite::Connection,
    request: &ReplayRevocation,
) -> Result<bool, StorageError> {
    let row = crate::recovery::member_intent(conn, &request.expected.run_id)?;
    let revision: u64 = conn.query_row(
        "SELECT revision FROM resume_intents WHERE run_id=?1",
        [&row.run_id],
        |r| r.get(0),
    )?;
    if row != request.expected || revision != request.expected_revision {
        return Err(StorageError::StaleMutation);
    }
    let value: serde_json::Value = serde_json::from_str(&row.payload)
        .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?;
    if replay_secret_detected(&value)? {
        return Ok(true);
    }
    if validate_replay(&row)? {
        return Ok(false);
    }
    let protected: bool = conn.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM recovery_members r JOIN recovery_manifests m USING(manifest_id)
           WHERE r.run_id=?1 AND m.superseded=0
         ) OR EXISTS (
           SELECT 1 FROM recovery_claim_members c JOIN recovery_claims q USING(claim_id)
           WHERE c.run_id=?1 AND q.state IN ('prepared','activated')
         )",
        [&row.run_id],
        |r| r.get(0),
    )?;
    if protected {
        return Ok(false);
    }
    if let Some(wake) = &request.wake {
        wake.check(conn, &row.run_id, &row.incarnation, revision)?;
    } else {
        let retained: bool = conn.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM recovery_members r
                JOIN restart_components c USING(manifest_id)
                WHERE r.run_id=?1 AND r.incarnation=?2 AND r.intent_revision=?3
                  AND c.disposition='archived_waiting'
             )",
            params![row.run_id, row.incarnation, revision],
            |r| r.get(0),
        )?;
        if retained {
            return Ok(false);
        }
    }
    let replacement = revoke_replay(&row, true)?;
    if conn.execute(
        "UPDATE resume_intents SET payload=?1 WHERE run_id=?2 AND incarnation=?3 AND revision=?4
          AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?2)",
        params![replacement.payload, row.run_id, row.incarnation, revision],
    )? != 1
    {
        return Err(StorageError::StaleMutation);
    }
    Ok(true)
}

pub const REPLAY_SECRET_REASON: &str = "送信済みの履歴に secret があるため再開できません。必要なら新しい thread でやり直してください。";

pub fn replay_secret_detected(value: &serde_json::Value) -> Result<bool, StorageError> {
    match value.get("replay_secret_detected") {
        None => Ok(false),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        _ => Err(StorageError::Serialization(
            "invalid replay revocation flag".into(),
        )),
    }
}

/// Inspect the original, unmodified payload with this process's guard.
pub fn validate_replay(record: &ResumeIntentRecord) -> Result<bool, StorageError> {
    let value: serde_json::Value = serde_json::from_str(&record.payload)
        .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?;
    let revoked = replay_secret_detected(&value)?;
    let clean = replay_scan_clean(&value, &secret_guard::SecretRedactor::from_env())?;
    Ok(clean && !revoked)
}

/// Whether the exact payload has no replay secret for `redactor`; the one scan
/// behind `validate_replay` and `save_live`.
fn replay_scan_clean(
    value: &serde_json::Value,
    redactor: &secret_guard::SecretRedactor,
) -> Result<bool, StorageError> {
    match crate::replay_secrets::validate_intent(value, redactor) {
        Ok(()) => Ok(true),
        Err(StorageError::ReplaySecretDetected { .. }) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Preserve receipts and side-effect evidence; only replay material is removed.
pub(crate) fn revoke_replay(
    record: &ResumeIntentRecord,
    terminal: bool,
) -> Result<ResumeIntentRecord, StorageError> {
    let mut value: serde_json::Value = serde_json::from_str(&record.payload)
        .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?;
    replay_secret_detected(&value)?;
    if !value.is_object() {
        return Err(StorageError::Serialization("invalid resume intent".into()));
    }
    value["replay_secret_detected"] = true.into();
    for field in ["provider_input", "checkpoint"] {
        value[field] = serde_json::Value::Null;
    }
    for field in ["compactions", "route_pins"] {
        value[field] = serde_json::json!([]);
    }
    value["responses_replay"] = serde_json::json!({"floor": 0, "binding": {"mode": "unbound"}});
    value["boundary_pending"] = false.into();
    if terminal {
        value["active"] = false.into();
        value["resume_requested"] = false.into();
    }
    let record = ResumeIntentRecord {
        payload: serde_json::to_string(&value)
            .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?,
        ..record.clone()
    };
    validate_payload(&record)?;
    Ok(record)
}

/// Only registered same-incarnation writes use this API. Exact saves and new
/// admissions retain their rejection contract. All decisions occur in the
/// writer transaction, including sticky revocation and incarnation fencing.
pub(crate) fn save_live(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
    terminal: Option<bool>,
) -> Result<LiveResumeIntentWrite, StorageError> {
    let tx = conn.unchecked_transaction()?;
    let current: Option<ResumeIntentRecord> = tx
        .query_row(
            "SELECT run_id, incarnation, payload FROM resume_intents WHERE run_id=?1
             AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?1)",
            [&record.run_id],
            |r| {
                Ok(ResumeIntentRecord {
                    run_id: r.get(0)?,
                    incarnation: r.get(1)?,
                    payload: r.get(2)?,
                })
            },
        )
        .optional()?;
    let current = current.ok_or_else(|| StorageError::Io("missing live resume intent".into()))?;
    if current.incarnation != record.incarnation {
        if terminal.is_none() {
            return Err(StorageError::StaleMutation);
        }
        return Ok(LiveResumeIntentWrite {
            outcome: ResumeIntentWriteOutcome::Replaced {
                current: current.incarnation,
            },
            replay_secret_detected: false,
        });
    }
    let current_value: serde_json::Value = serde_json::from_str(&current.payload)
        .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?;
    let candidate_value: serde_json::Value = serde_json::from_str(&record.payload)
        .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?;
    // One guard and one scan per payload for this call: when neither record is
    // revoked, the candidate was just scanned clean, so storing it needs no second
    // scan. The current record is still scanned every time.
    let redactor = secret_guard::SecretRedactor::from_env();
    let revoked = replay_secret_detected(&current_value)?
        || replay_secret_detected(&candidate_value)?
        || !replay_scan_clean(&candidate_value, &redactor)?
        || !replay_scan_clean(&current_value, &redactor)?;
    let replacement;
    let record = if revoked {
        replacement = revoke_replay(record, false)?;
        &replacement
    } else {
        record
    };
    let outcome = match terminal {
        None => {
            if revoked {
                save(&tx, record, Some(&record.incarnation))?;
            } else {
                store_scanned(&tx, record, Some(&record.incarnation), None)?;
            }
            ResumeIntentWriteOutcome::Saved
        }
        Some(completed) => {
            let value = if revoked {
                validate_payload(record)?
            } else {
                candidate_value
            };
            if completed && value.get("active").and_then(serde_json::Value::as_bool) != Some(false)
            {
                return Err(StorageError::Serialization(
                    "retirement requires an inactive resume intent".into(),
                ));
            }
            if !completed
                && (value
                    .get("resume_requested")
                    .and_then(serde_json::Value::as_bool)
                    != Some(false)
                    || !matches!(
                        value.get("stop_reason").and_then(serde_json::Value::as_str),
                        Some("operator_stopped" | "cancelled" | "cli_disconnected")
                    ))
            {
                return Err(StorageError::Serialization(
                    "unregistered stop requires a non-resuming stopped intent".into(),
                ));
            }
            write_current_or_replaced_in_transaction(&tx, record)?
        }
    };
    tx.commit()?;
    Ok(LiveResumeIntentWrite {
        outcome,
        replay_secret_detected: revoked,
    })
}

/// A human recovery Continue replaces exactly the released/activated revision.
#[derive(Debug, Clone)]
pub struct RecoveryContinueFence {
    pub record: ResumeIntentRecord,
    pub expected_incarnation: String,
    pub expected_revision: u64,
    pub archived_waiting: Option<Box<crate::recovery::restart::ArchivedWaitingWake>>,
}

impl Database {
    pub fn resume_intent(&self, run_id: &str) -> Result<Option<ResumeIntentRecord>, StorageError> {
        Ok(self.conn.query_row("SELECT run_id, incarnation, payload FROM resume_intents WHERE run_id=?1 AND run_id NOT IN (SELECT run_id FROM run_tombstones)", [run_id], |row| Ok(ResumeIntentRecord { run_id: row.get(0)?, incarnation: row.get(1)?, payload: row.get(2)? })).optional()?)
    }
    pub fn resume_intents(&self) -> Result<Vec<ResumeIntentRecord>, StorageError> {
        let mut query = self.conn.prepare("SELECT run_id, incarnation, payload FROM resume_intents WHERE run_id NOT IN (SELECT run_id FROM run_tombstones) ORDER BY run_id")?;
        Ok(query
            .query_map([], |row| {
                Ok(ResumeIntentRecord {
                    run_id: row.get(0)?,
                    incarnation: row.get(1)?,
                    payload: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }
}

pub(crate) fn save(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
    expected: Option<&str>,
) -> Result<(), StorageError> {
    save_with_revision(conn, record, expected, None)
}

pub(crate) fn save_with_revision(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
    expected: Option<&str>,
    revision: Option<u64>,
) -> Result<(), StorageError> {
    validate_payload(record)?;
    store_scanned(conn, record, expected, revision)
}

/// `save_with_revision` for a record whose payload the caller has already parsed,
/// flag-checked and scanned clean with this process's guard in the same call.
fn store_scanned(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
    expected: Option<&str>,
    revision: Option<u64>,
) -> Result<(), StorageError> {
    validate_predecessor(conn, record, expected, revision.is_some())?;
    // Only the recovery release -> manual admission path adds a revision fence.
    // Ordinary saves, retirement, and unregistered stops retain their own CAS.
    let changed = if let (Some(expected), Some(revision)) = (expected, revision) {
        conn.execute(
            "UPDATE resume_intents SET incarnation=?2, payload=?3 WHERE run_id=?1 AND incarnation=?4 AND revision=?5",
            params![record.run_id, record.incarnation, record.payload, expected, revision],
        )?
    } else {
        write(conn, record, expected)?
    };
    if changed != 1 {
        return Err(StorageError::Io("stale resume intent incarnation".into()));
    }
    Ok(())
}

/// Unlike ordinary saves, a continuation bound to a registered predecessor
/// needs to distinguish a failed incarnation CAS from a storage outage.
pub(crate) fn replace_current(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
    expected: &str,
) -> Result<(), StorageError> {
    validate_payload(record)?;
    validate_predecessor(conn, record, Some(expected), true)?;
    if write(conn, record, Some(expected))? != 1 {
        return Err(StorageError::StaleMutation);
    }
    Ok(())
}

pub(crate) fn validate_payload(
    record: &ResumeIntentRecord,
) -> Result<serde_json::Value, StorageError> {
    let value: serde_json::Value = serde_json::from_str(&record.payload)
        .map_err(|e| StorageError::Serialization(e.to_string()))?;
    if replay_secret_detected(&value)? && !replay_material_erased(&value) {
        return Err(StorageError::Serialization(
            "revoked resume intent contains replay material".into(),
        ));
    }
    // Observational snapshots may redact; an exact replay prefix cannot.
    crate::replay_secrets::validate_intent(&value, &secret_guard::SecretRedactor::from_env())?;
    Ok(value)
}

pub(crate) fn replay_material_erased(value: &serde_json::Value) -> bool {
    value
        .get("provider_input")
        .is_some_and(serde_json::Value::is_null)
        && value
            .get("checkpoint")
            .is_some_and(serde_json::Value::is_null)
        && value
            .get("compactions")
            .and_then(|v| v.as_array())
            .is_some_and(Vec::is_empty)
        && value
            .get("route_pins")
            .and_then(|v| v.as_array())
            .is_some_and(Vec::is_empty)
        && value.get("responses_replay")
            == Some(&serde_json::json!({"floor": 0, "binding": {"mode": "unbound"}}))
        && value.get("boundary_pending").and_then(|v| v.as_bool()) == Some(false)
}

fn validate_predecessor(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
    expected: Option<&str>,
    admission: bool,
) -> Result<(), StorageError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let previous: Option<String> = conn
        .query_row(
            "SELECT payload FROM resume_intents WHERE run_id=?1 AND incarnation=?2",
            params![record.run_id, expected],
            |r| r.get(0),
        )
        .optional()?;
    let Some(payload) = previous else {
        return Ok(());
    };
    let old = ResumeIntentRecord {
        payload,
        incarnation: expected.into(),
        ..record.clone()
    };
    let value: serde_json::Value = serde_json::from_str(&old.payload)
        .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?;
    if admission || record.incarnation != expected {
        validate_payload(&old)?;
        if replay_secret_detected(&value)? {
            return Err(StorageError::Serialization(REPLAY_SECRET_REASON.into()));
        }
    }
    let candidate: serde_json::Value = serde_json::from_str(&record.payload)
        .map_err(|_| StorageError::Serialization("invalid resume intent".into()))?;
    if replay_secret_detected(&value)? && !replay_secret_detected(&candidate)? {
        return Err(StorageError::Serialization(REPLAY_SECRET_REASON.into()));
    }
    Ok(())
}

fn write(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
    expected: Option<&str>,
) -> Result<usize, StorageError> {
    Ok(if let Some(expected) = expected {
        conn.execute("UPDATE resume_intents SET incarnation=?2, payload=?3 WHERE run_id=?1 AND incarnation=?4",
            params![record.run_id, record.incarnation, record.payload, expected])?
    } else {
        conn.execute("INSERT INTO resume_intents(run_id, incarnation, payload) VALUES (?1, ?2, ?3) ON CONFLICT(run_id) DO NOTHING",
            params![record.run_id, record.incarnation, record.payload])?
    })
}

pub(crate) fn retire(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
) -> Result<ResumeIntentWriteOutcome, StorageError> {
    if validate_payload(record)?
        .get("active")
        .and_then(serde_json::Value::as_bool)
        != Some(false)
    {
        return Err(StorageError::Serialization(
            "retirement requires an inactive resume intent".into(),
        ));
    }
    write_current_or_replaced(conn, record)
}

pub(crate) fn stop_unregistered(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
) -> Result<ResumeIntentWriteOutcome, StorageError> {
    let value = validate_payload(record)?;
    if value
        .get("resume_requested")
        .and_then(serde_json::Value::as_bool)
        != Some(false)
        || !matches!(
            value.get("stop_reason").and_then(serde_json::Value::as_str),
            Some("operator_stopped" | "cancelled" | "cli_disconnected")
        )
    {
        return Err(StorageError::Serialization(
            "unregistered stop requires a non-resuming stopped intent".into(),
        ));
    }
    write_current_or_replaced(conn, record)
}

fn write_current_or_replaced(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
) -> Result<ResumeIntentWriteOutcome, StorageError> {
    let tx = conn.unchecked_transaction()?;
    // The live writer already carries the marker forward. Legacy callers can
    // submit a stale same-incarnation value and must not clear the marker.
    validate_predecessor(&tx, record, Some(&record.incarnation), false)?;
    let outcome = write_current_or_replaced_in_transaction(&tx, record)?;
    tx.commit()?;
    Ok(outcome)
}

fn write_current_or_replaced_in_transaction(
    conn: &rusqlite::Connection,
    record: &ResumeIntentRecord,
) -> Result<ResumeIntentWriteOutcome, StorageError> {
    let outcome = if write(conn, record, Some(&record.incarnation))? == 1 {
        ResumeIntentWriteOutcome::Saved
    } else {
        // The writer transaction distinguishes a real successor from missing or
        // tombstoned rows without a check/write race. I/O errors remain errors.
        let current: Option<String> = conn
            .query_row(
                "SELECT incarnation FROM resume_intents WHERE run_id=?1
                 AND run_id NOT IN (SELECT run_id FROM run_tombstones)",
                [&record.run_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current) = current.filter(|incarnation| *incarnation != record.incarnation) else {
            return Err(StorageError::Io("stale resume intent incarnation".into()));
        };
        ResumeIntentWriteOutcome::Replaced { current }
    };
    Ok(outcome)
}

const MESSAGES_PATH: &str = "$.provider_input.request.messages";
const COMPACTIONS_PATH: &str = "$.compactions";

fn releasable_row() -> String {
    format!(
        "CASE WHEN json_valid(payload) THEN json_extract(payload, '$.active') = 0
          AND (json_array_length(payload, '{MESSAGES_PATH}') > 0
               OR json_array_length(payload, '{COMPACTIONS_PATH}') > 0)
         END"
    )
}
// Unreadable recovery evidence must neither abort startup nor unprotect a manifest.
const UNFENCED: &str = "run_id NOT IN (SELECT run_id FROM run_tombstones)
      AND run_id NOT IN (
        SELECT m.run_id FROM recovery_members m JOIN recovery_manifests f USING(manifest_id)
        WHERE f.superseded = 0 AND (
          f.committed = 0
          OR EXISTS(SELECT 1 FROM recovery_claims c
                    WHERE c.manifest_id = f.manifest_id AND c.state IN ('prepared', 'activated'))
          OR EXISTS(SELECT 1 FROM recovery_members r JOIN resume_intents i ON i.run_id = r.run_id
                    WHERE r.manifest_id = f.manifest_id AND r.resume = 1
                      AND CASE WHEN json_valid(i.payload) THEN
                        json_extract(i.payload, '$.active') = 1
                        AND json_type(i.payload, '$.stop_reason') = 'null'
                      ELSE 1 END))
        UNION
        SELECT e.run_id FROM restart_expected_members e JOIN restart_transactions t USING(restart_id)
        WHERE t.phase != 'completed' AND (
          t.phase NOT IN ('aborted', 'invalidated', 'superseded')
          OR EXISTS(SELECT 1 FROM restart_components c
                    WHERE c.restart_id = t.restart_id AND c.disposition = 'retry_pending')))";
const RELEASE_TABLES: [&str; 8] = [
    "resume_intents",
    "run_tombstones",
    "recovery_manifests",
    "recovery_members",
    "recovery_claims",
    "restart_transactions",
    "restart_expected_members",
    "restart_components",
];
const RELEASE_BATCH_ROWS: usize = 64;

fn release_supported(conn: &rusqlite::Connection) -> Result<bool, StorageError> {
    let present: usize = conn.query_row(
        &format!(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ({})",
            RELEASE_TABLES.map(|name| format!("'{name}'")).join(",")
        ),
        [],
        |row| row.get(0),
    )?;
    Ok(present == RELEASE_TABLES.len())
}

/// Inactive intents that still duplicate provider messages or compactions.
/// The rewrite advances each revision, so a row that a manifest could still
/// claim or an unfinished restart still expects is left alone. Callers run it
/// only before any recovery reads revisions: writer startup and offline
/// compaction. Databases older than the recovery tables have nothing to release.
pub(crate) fn inactive_payload_rows(
    conn: &rusqlite::Connection,
) -> Result<Vec<String>, StorageError> {
    if !release_supported(conn)? {
        return Ok(Vec::new());
    }
    let mut query = conn.prepare(&format!(
        "SELECT run_id FROM resume_intents WHERE {} AND {UNFENCED}",
        releasable_row(),
    ))?;
    let mut rows = query.query([])?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next()? {
        // The intent loader quarantines unreadable index keys; maintenance
        // must likewise leave them alone rather than prevent writer startup.
        if let Ok(run_id) = row.get_ref(0)?.as_str() {
            candidates.push(run_id.to_owned());
        }
    }
    Ok(candidates)
}

pub(crate) fn release_inactive_payloads(conn: &rusqlite::Connection) -> Result<u64, StorageError> {
    let candidates = inactive_payload_rows(conn)?;
    let releasable_row = releasable_row();
    let mut released = 0;
    for batch in candidates.chunks(RELEASE_BATCH_ROWS) {
        let tx = conn.unchecked_transaction()?;
        let mut allowed = Vec::new();
        for run in batch {
            let row = tx
                .query_row(
                    "SELECT run_id,incarnation,payload FROM resume_intents WHERE run_id=?1",
                    [run],
                    |r| {
                        Ok(ResumeIntentRecord {
                            run_id: r.get(0)?,
                            incarnation: r.get(1)?,
                            payload: r.get(2)?,
                        })
                    },
                )
                .optional();
            let row = match row {
                Ok(Some(row)) => row,
                Ok(None) | Err(rusqlite::Error::InvalidColumnType(..)) => continue,
                Err(error) => return Err(error.into()),
            };
            // Maintenance must not erase the evidence before a later Continue
            // checks the original payload. It has no execution ownership with
            // which to revoke a rejected or malformed row.
            if validate_replay(&row).unwrap_or(false) {
                allowed.push(run);
            }
        }
        if allowed.is_empty() {
            continue;
        }
        let ids = vec!["?"; allowed.len()].join(",");
        // A fence may have appeared since the scan (direct writers share a lease).
        released += tx.execute(
            &format!(
                "UPDATE resume_intents
                 SET payload = CASE
                   WHEN json_array_length(payload, '{MESSAGES_PATH}') > 0 AND
                        json_array_length(payload, '{COMPACTIONS_PATH}') > 0
                     THEN json_set(payload, '{MESSAGES_PATH}', json('[]'), '{COMPACTIONS_PATH}', json('[]'))
                   WHEN json_array_length(payload, '{MESSAGES_PATH}') > 0
                     THEN json_set(payload, '{MESSAGES_PATH}', json('[]'))
                   ELSE json_set(payload, '{COMPACTIONS_PATH}', json('[]'))
                 END
                 WHERE run_id IN ({ids}) AND {releasable_row} AND {UNFENCED}"
            ),
            rusqlite::params_from_iter(allowed),
        )? as u64;
        tx.commit()?;
    }
    Ok(released)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(incarnation: &str, payload: &str) -> ResumeIntentRecord {
        ResumeIntentRecord {
            run_id: "run-41".into(),
            incarnation: incarnation.into(),
            payload: payload.into(),
        }
    }

    const WAL_FIXTURE_DB: &str = "EVORCH_TEST_RESUME_INTENT_WAL_DB";
    const WAL_PAYLOAD: &str = r#"{"active":true,"inputs":["from WAL only"]}"#;

    fn pin_reader(config: &crate::StorageConfig) -> rusqlite::Connection {
        let reader = rusqlite::Connection::open(&config.db_path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM resume_intents", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        reader
    }

    #[test]
    fn resume_intent_wal_fixture_child() {
        use std::io::Write as _;

        let Some(path) = std::env::var_os(WAL_FIXTURE_DB) else {
            return;
        };
        let config = crate::StorageConfig {
            db_path: path.into(),
            ..Default::default()
        };
        let storage = crate::Storage::open(config.clone()).unwrap();
        let _reader = pin_reader(&config);
        storage
            .handle()
            .save_resume_intent(record("from-child", WAL_PAYLOAD), None)
            .unwrap();
        println!("resume intent ACK");
        std::io::stdout().flush().unwrap();
        // Leave the reader and writer open: normal close could checkpoint WAL.
        std::process::exit(0);
    }

    #[test]
    fn acknowledged_resume_intent_recovers_from_wal_after_process_exit() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::StorageConfig {
            db_path: dir.path().join("intents.db"),
            ..Default::default()
        };
        let storage = crate::Storage::open(config.clone()).unwrap();
        storage.handle().barrier().unwrap();
        storage.close();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "resume_intent::tests::resume_intent_wal_fixture_child",
                "--nocapture",
            ])
            .env(WAL_FIXTURE_DB, &config.db_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("resume intent ACK"),
            "{output:?}"
        );

        let main_only = crate::StorageConfig {
            db_path: dir.path().join("main-only.db"),
            ..config.clone()
        };
        std::fs::copy(&config.db_path, &main_only.db_path).unwrap();
        assert_eq!(
            Database::open(&main_only)
                .unwrap()
                .resume_intent("run-41")
                .unwrap(),
            None
        );
        assert_eq!(
            Database::open(&config)
                .unwrap()
                .resume_intent("run-41")
                .unwrap(),
            Some(record("from-child", WAL_PAYLOAD))
        );
    }

    #[test]
    fn intent_ack_flushes_usage_but_barrier_still_needs_reader_to_release_snapshot() {
        use event_bus::{BucketKey, UsageBucket, UsageSink as _};

        let dir = tempfile::tempdir().unwrap();
        let config = crate::StorageConfig {
            db_path: dir.path().join("intents.db"),
            // Isolate command-driven flushing from periodic/threshold flushing.
            flush_interval: std::time::Duration::from_secs(86_400),
            flush_max_pending: usize::MAX,
            ..Default::default()
        };
        let storage = crate::Storage::open(config.clone()).unwrap();
        let handle = storage.handle();
        let reader = pin_reader(&config);
        let expected = UsageBucket {
            key: BucketKey {
                window_start: 60,
                provider: "test".into(),
                model: "test".into(),
            },
            input_tokens: 10,
            output_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_hits: 0,
            cache_misses: 0,
            request_count: 1,
        };
        handle.submit(vec![expected.clone()]);
        handle
            .save_resume_intent(record("acked", "{}"), None)
            .unwrap();
        let db = Database::open(&config).unwrap();
        assert_eq!(
            db.metrics_range(0, 120).unwrap(),
            std::slice::from_ref(&expected)
        );
        assert!(matches!(
            handle.barrier(),
            Err(StorageError::Io(reason)) if reason.contains("writer barrier WAL flush incomplete")
        ));
        reader.execute_batch("ROLLBACK").unwrap();
        handle.barrier().unwrap();
        assert_eq!(db.metrics_range(0, 120).unwrap(), [expected]);
    }

    #[test]
    fn admitted_ids_survive_before_any_context_and_stale_incarnations_cannot_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::StorageConfig {
            db_path: dir.path().join("intents.db"),
            ..Default::default()
        };
        let storage = crate::Storage::open(config.clone()).unwrap();
        let handle = storage.handle();
        handle
            .save_resume_intent(record("old", "{\"inputs\":[\"queued\"]}"), None)
            .unwrap();
        let db = Database::open(&config).unwrap();
        assert!(db.persisted_run_ids().unwrap().contains(&"run-41".into()));
        assert!(
            handle
                .save_resume_intent(record("duplicate", "{}"), None)
                .is_err()
        );
        handle
            .save_resume_intent(record("new", "{\"inputs\":[\"kept\"]}"), Some("old".into()))
            .unwrap();
        assert!(
            handle
                .save_resume_intent(record("old", "{}"), Some("old".into()))
                .is_err()
        );
        assert_eq!(
            db.resume_intent("run-41").unwrap().unwrap().incarnation,
            "new"
        );
        storage.close();
        assert_eq!(
            Database::open(&config).unwrap().resume_intents().unwrap()[0].payload,
            "{\"inputs\":[\"kept\"]}"
        );
        assert_eq!(handle.barrier(), Err(StorageError::WriterClosed));
    }
    #[test]
    fn retirement_distinguishes_replacement_without_weakening_other_writes() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::StorageConfig {
            db_path: dir.path().join("retirement.db"),
            ..Default::default()
        };
        let storage = crate::Storage::open(config.clone()).unwrap();
        let handle = storage.handle();
        let active = record("old", r#"{"active":true,"wire":["sent"]}"#);
        let retired = record("old", r#"{"active":false,"wire":["sent"]}"#);
        handle.save_resume_intent(active.clone(), None).unwrap();
        assert!(handle.retire_resume_intent(active.clone()).is_err());
        assert!(handle.stop_unregistered_resume_intent(active).is_err());
        let stopped = record(
            "old",
            r#"{"active":true,"resume_requested":false,"stop_reason":"cancelled","wire":["sent"]}"#,
        );
        assert_eq!(
            handle
                .stop_unregistered_resume_intent(stopped.clone())
                .unwrap(),
            ResumeIntentWriteOutcome::Saved
        );
        assert_eq!(
            handle.retire_resume_intent(retired.clone()).unwrap(),
            ResumeIntentWriteOutcome::Saved
        );
        let successor = record("new", r#"{"active":true,"wire":["sent","successor"]}"#);
        handle
            .save_resume_intent(successor.clone(), Some("old".into()))
            .unwrap();
        assert_eq!(
            handle.retire_resume_intent(retired.clone()).unwrap(),
            ResumeIntentWriteOutcome::Replaced {
                current: "new".into()
            }
        );
        assert!(
            handle
                .save_resume_intent(retired.clone(), Some("old".into()))
                .is_err()
        );
        assert_eq!(
            handle
                .stop_unregistered_resume_intent(stopped.clone())
                .unwrap(),
            ResumeIntentWriteOutcome::Replaced {
                current: "new".into()
            }
        );
        let missing = ResumeIntentRecord {
            run_id: "missing".into(),
            ..retired.clone()
        };
        assert!(handle.retire_resume_intent(missing.clone()).is_err());
        assert!(
            handle
                .stop_unregistered_resume_intent(ResumeIntentRecord {
                    run_id: missing.run_id,
                    ..stopped.clone()
                })
                .is_err()
        );
        let db = Database::open(&config).unwrap();
        assert_eq!(db.resume_intent("run-41").unwrap(), Some(successor));
        db.conn.execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('run-41','thread','family')", []).unwrap();
        assert!(handle.retire_resume_intent(retired).is_err());
        assert!(handle.stop_unregistered_resume_intent(stopped).is_err());
    }

    #[test]
    fn tombstones_hide_and_fence_intents_without_resurrecting_a_deleted_run() {
        let db = Database::open_in_memory().unwrap();
        save(&db.conn, &record("old", "{}"), None).unwrap();
        db.conn.execute("INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('run-41','thread','family')", []).unwrap();
        assert!(db.resume_intents().unwrap().is_empty());
        assert!(db.resume_intent("run-41").unwrap().is_none());
        assert!(save(&db.conn, &record("new", "{}"), Some("old")).is_err());
    }
    #[test]
    fn writer_startup_releases_inactive_payloads_outside_fences() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::StorageConfig {
            db_path: dir.path().join("intents.db"),
            ..Default::default()
        };
        let intent = |run: &str| {
            if run == "run-unreadable" {
                return "not json".into();
            }
            serde_json::json!({
                "run_id": run, "incarnation": "i", "active": run == "run-live",
                "provider_input": {"edit_tool": "edit", "request": {
                    "model": "m", "messages": if run == "run-with-messages" {
                        serde_json::json!([{"role": "user", "content": []}])
                    } else {
                        serde_json::json!([])
                    },
                    "tools": [{"name": "read"}]
                }},
                "compactions": [{"summary": "duplicate"}]
            })
            .to_string()
        };
        let releasable = [
            "run-with-messages",
            "run-compactions-only",
            "run-dead-fence",
        ];
        let protected = [
            "run-live",
            "run-recovery",
            "run-restart",
            "run-tombstoned",
            "run-unreadable",
            "run-linked-to-unreadable",
        ];
        {
            let db = Database::open(&config).unwrap();
            for run in releasable.into_iter().chain(protected) {
                db.conn
                    .execute(
                        "INSERT INTO resume_intents(run_id,incarnation,payload) VALUES(?1,'i',?2)",
                        params![run, intent(run)],
                    )
                    .unwrap();
            }
            db.conn
                .execute_batch(
                    "INSERT INTO recovery_manifests(manifest_id,schema_version,member_count,edge_count,edges_json)
                     VALUES('m',1,1,0,'[]');
                     INSERT INTO recovery_members(manifest_id,run_id,incarnation,intent_revision,resume,record_json)
                     VALUES('m','run-recovery','i',0,0,'{}');
                     INSERT INTO recovery_manifests(manifest_id,schema_version,committed,member_count,edge_count,edges_json)
                     VALUES('finished',1,1,1,0,'[]'), ('unreadable',1,1,2,0,'[]');
                     INSERT INTO recovery_members(manifest_id,run_id,incarnation,intent_revision,resume,record_json)
                     VALUES('finished','run-dead-fence','i',0,1,'{}'),
                           ('unreadable','run-unreadable','i',0,1,'{}'),
                           ('unreadable','run-linked-to-unreadable','i',0,0,'{}');
                     INSERT INTO restart_transactions(restart_id,capture_id,revision,phase,metadata_json,old_builtin_tool_names_json)
                     VALUES('restart','capture',0,'captured','{}','[]');
                     INSERT INTO restart_expected_members(restart_id,run_id,root_run_id,member_json)
                     VALUES('restart','run-restart','run-restart','{}');
                     INSERT INTO run_tombstones(run_id,thread_id,family_key)
                     VALUES('run-tombstoned','thread','family');",
                )
                .unwrap();
            // Without the key check, these compactions-only rows would be new sweep candidates.
            db.conn
                .execute(
                    "INSERT INTO resume_intents(run_id,incarnation,payload)
                     VALUES(X'80','i',?1), (CAST(X'81' AS TEXT),'i',?1)",
                    [intent("run-unreadable-key")],
                )
                .unwrap();
        }

        // When: the writer opens the database
        drop(crate::Storage::open(config.clone()).unwrap());

        let db = Database::open(&config).unwrap();
        let read = |run: &str| -> (String, u64) {
            db.conn
                .query_row(
                    "SELECT payload,revision FROM resume_intents WHERE run_id=?1",
                    [run],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
        };
        for run in releasable {
            let (actual, revision) = read(run);
            let mut expected: serde_json::Value = serde_json::from_str(&intent(run)).unwrap();
            expected["provider_input"]["request"]["messages"] = serde_json::json!([]);
            expected["compactions"] = serde_json::json!([]);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&actual).unwrap(),
                expected
            );
            assert_eq!(revision, 1, "{run} must only be rewritten once");
        }
        for run in protected {
            assert_eq!(read(run), (intent(run), 0), "{run} must not be rewritten");
        }
        for key in ["80", "81"] {
            let saved: (String, u64) = db
                .conn
                .query_row(
                    "SELECT payload,revision FROM resume_intents WHERE hex(run_id)=?1",
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(saved, (intent("run-unreadable-key"), 0));
        }
        drop(crate::Storage::open(config.clone()).unwrap());
        for run in releasable {
            assert_eq!(read(run).1, 1, "{run} is already trimmed");
        }
    }

    #[test]
    fn databases_without_recovery_tables_have_nothing_to_release() {
        // Given: a database older than the recovery tables
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE resume_intents(run_id TEXT PRIMARY KEY, incarnation TEXT, payload TEXT)",
        )
        .unwrap();

        // When / Then: the release is a no-op instead of an error
        assert!(inactive_payload_rows(&conn).unwrap().is_empty());
        assert_eq!(release_inactive_payloads(&conn).unwrap(), 0);
    }

    fn text_intent(active: bool, text: &str) -> String {
        serde_json::json!({
            "active": active,
            "provider_input": {"request": {"messages": [
                {"role": "user", "content": [{"type": "text", "text": text}]}
            ]}},
        })
        .to_string()
    }

    fn intent_scans() -> usize {
        crate::replay_secrets::INTENT_SCANS.with(std::cell::Cell::get)
    }

    #[test]
    fn save_live_scans_a_clean_candidate_once_and_the_current_record_once() {
        // Given: a live intent whose replay content is clean
        let db = Database::open_in_memory().unwrap();
        save(&db.conn, &record("old", &text_intent(true, "before")), None).unwrap();

        // When: a live save and a live retirement each write a new clean payload
        let candidate = record("old", &text_intent(true, "after"));
        let before = intent_scans();
        let write = save_live(&db.conn, &candidate, None).unwrap();

        // Then: the candidate and the current record are scanned once each
        assert_eq!(intent_scans() - before, 2);
        assert!(!write.replay_secret_detected);
        assert_eq!(
            db.resume_intent("run-41").unwrap().unwrap().payload,
            candidate.payload
        );
        let retired = record("old", &text_intent(false, "after"));
        let before = intent_scans();
        save_live(&db.conn, &retired, Some(true)).unwrap();
        assert_eq!(intent_scans() - before, 2);
        assert_eq!(
            db.resume_intent("run-41").unwrap().unwrap().payload,
            retired.payload
        );
    }

    #[test]
    fn save_live_still_revokes_a_leaking_candidate_and_keeps_revocation_sticky() {
        // Given: a live intent and a candidate whose replay content holds a credential
        let db = Database::open_in_memory().unwrap();
        save(&db.conn, &record("old", &text_intent(true, "before")), None).unwrap();
        let secret = format!("sk-{}", "Ab1Cd2Ef3".repeat(3));

        // When: the candidate is saved live
        let write = save_live(
            &db.conn,
            &record("old", &text_intent(true, &format!("leak {secret}"))),
            None,
        )
        .unwrap();

        // Then: replay content is erased and the revocation flag stored
        assert!(write.replay_secret_detected);
        let stored = db.resume_intent("run-41").unwrap().unwrap();
        assert!(!stored.payload.contains(&secret));
        assert!(!validate_replay(&stored).unwrap());
        let value: serde_json::Value = serde_json::from_str(&stored.payload).unwrap();
        assert!(replay_secret_detected(&value).unwrap());

        // And: a later clean candidate cannot clear the sticky flag
        let write = save_live(
            &db.conn,
            &record("old", &text_intent(true, "clean again")),
            None,
        )
        .unwrap();
        assert!(write.replay_secret_detected);
        let stored = db.resume_intent("run-41").unwrap().unwrap();
        assert!(!stored.payload.contains("clean again"));
        assert!(!validate_replay(&stored).unwrap());
    }
}
