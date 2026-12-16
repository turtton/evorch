use rusqlite::{Connection, OptionalExtension, params};

use crate::{RunContextRecord, StorageError};

/// Legacy entry point without runtime provenance: the snapshot is saved as an
/// atomic bundle whose sidecar is `unknown(legacy_unproven)` (ADR 0041 R1).
pub fn upsert(
    conn: &Connection,
    record: &RunContextRecord,
) -> Result<crate::RunContextReceipt, StorageError> {
    crate::repo::thread_index::stage_legacy_snapshot(conn, record)
        .map(|(_, receipt)| receipt)
        .map_err(StorageError::from)
}

/// A snapshot after credential redaction, serialized exactly as it is stored.
pub(crate) struct RedactedSnapshot {
    pub messages: serde_json::Value,
    pub messages_json: String,
    pub checkpoints: serde_json::Value,
    pub checkpoints_json: String,
    pub checkpoint_count: usize,
}

impl RedactedSnapshot {
    pub(crate) fn messages_end(&self) -> usize {
        self.messages.as_array().map_or(0, Vec::len)
    }
}

/// Unparseable JSON is reported as `Ok(None)` so callers can map it to their API.
pub(crate) fn redact(record: &RunContextRecord) -> Result<Option<RedactedSnapshot>, StorageError> {
    let redactor = secret_guard::SecretRedactor::from_env();
    let (Ok(mut messages), Ok(mut checkpoints)) = (
        serde_json::from_str::<serde_json::Value>(&record.messages_json),
        serde_json::from_str::<serde_json::Value>(&record.checkpoints_json),
    ) else {
        return Ok(None);
    };
    let mut count = 0;
    if let Some(messages) = messages.as_array_mut() {
        for message in messages {
            count += redact_message(&redactor, message)?;
        }
    } else {
        count += redactor.redact_json(&mut messages);
    }
    if let Some(checkpoints) = checkpoints.as_array_mut() {
        for checkpoint in checkpoints {
            if let Some(summary) = checkpoint.get_mut("summary") {
                count += redact_message(&redactor, summary)?;
                if let Some(projection) = checkpoint.get_mut("sdk_projection") {
                    count += redactor.redact_json(projection);
                }
            } else {
                count += redactor.redact_json(checkpoint);
            }
        }
    } else {
        count += redactor.redact_json(&mut checkpoints);
    }
    let messages_json = serde_json::to_string(&messages)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let checkpoints_json = serde_json::to_string(&checkpoints)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    if count > 0 {
        tracing::info!(run_id = %record.run_id, redacted_spans = count, "run context saved with credential redactions");
    }
    Ok(Some(RedactedSnapshot {
        checkpoint_count: checkpoints.as_array().map_or(0, Vec::len),
        messages,
        messages_json,
        checkpoints,
        checkpoints_json,
    }))
}

/// How many credential spans storing `message` (one message of a run context, as its JSON) would
/// redact: the same rule the snapshot applies, run on a copy. Zero means the saved message is
/// byte-for-byte the one given. Used by a caller that must not record a message the store would
/// have to rewrite (a message the provider's session echo must equal).
///
/// # Errors
/// The message holds a secret the store refuses to rewrite (signed or replayed provider content).
pub fn run_context_redactions(message: &serde_json::Value) -> Result<usize, StorageError> {
    let mut copy = message.clone();
    redact_message(&secret_guard::SecretRedactor::from_env(), &mut copy)
}

/// Writes the header and the changed messages of the snapshot; the bundle API owns
/// binding, sidecar and state. The caller holds the write transaction.
pub(crate) fn write(
    conn: &Connection,
    record: &RunContextRecord,
    redacted: &RedactedSnapshot,
    snapshot_revision: u64,
) -> Result<(), StorageError> {
    crate::repo::run_messages::write_snapshot(conn, record, redacted, snapshot_revision)
}

/// Only payloads are redacted: roles, tool IDs/names, and checkpoint ranges stay intact.
fn redact_message(
    redactor: &secret_guard::SecretRedactor,
    message: &mut serde_json::Value,
) -> Result<usize, StorageError> {
    let Some(blocks) = message
        .get_mut("content")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Ok(redactor.redact_json(message));
    };
    let mut count = 0;
    for block in blocks {
        let field = match block.get("type").and_then(serde_json::Value::as_str) {
            Some("anthropic") => {
                if let Some(payload) = block.get_mut("block") {
                    count += redact_anthropic_block(redactor, payload)?;
                }
                continue;
            }
            Some("responses_reasoning") => {
                reject_secret_bearing_responses_item(redactor, block)?;
                continue;
            }
            Some("text" | "reasoning") => "text",
            Some("tool_use") => "input",
            Some("tool_result") => {
                if let Some(parts) = block
                    .get_mut("content")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    for part in parts {
                        if part.get("type").and_then(serde_json::Value::as_str) != Some("image") {
                            count += redactor.redact_json(part);
                        }
                    }
                }
                continue;
            }
            _ => continue,
        };
        if let Some(payload) = block.get_mut(field) {
            count += redactor.redact_json(payload);
        }
    }
    Ok(count)
}

fn redact_anthropic_block(
    redactor: &secret_guard::SecretRedactor,
    block: &mut serde_json::Value,
) -> Result<usize, StorageError> {
    let protected_fields = crate::replay_secrets::opaque_fields("anthropic", block);
    let protected: Vec<_> = protected_fields
        .iter()
        .filter_map(|&field| {
            let object = block.as_object_mut()?;
            object.get(field)?.as_str()?;
            object.remove(field).map(|value| (field, value))
        })
        .collect();
    let count = redactor.redact_json(block);
    let signed = protected.iter().any(|(field, _)| *field == "signature");
    for (field, value) in protected {
        block.as_object_mut().unwrap().insert(field.into(), value);
    }
    if signed && count > 0 {
        return Err(StorageError::Serialization(
            "signed Anthropic content contains a secret; redaction would invalidate its signature"
                .into(),
        ));
    }
    Ok(count)
}

/// A Responses native item is replayed exactly, so storage never rewrites it.
/// Only a string `item.encrypted_content` is protected ciphertext. Every other
/// value, including unknown item fields and the origin, is scanned, and a
/// credential there refuses the whole snapshot. The diagnostic never quotes the item.
fn reject_secret_bearing_responses_item(
    redactor: &secret_guard::SecretRedactor,
    block: &serde_json::Value,
) -> Result<(), StorageError> {
    let mut plaintext = block.clone();
    if let Some(item) = plaintext.get_mut("item") {
        for field in crate::replay_secrets::opaque_fields("responses_reasoning", item) {
            item.as_object_mut().unwrap().remove(field);
        }
    }
    if redactor.redact_json(&mut plaintext) > 0 {
        return Err(StorageError::Serialization(
            "Responses reasoning item contains a secret outside its encrypted content; \
             redaction would invalidate its replay"
                .into(),
        ));
    }
    Ok(())
}

pub fn get(conn: &Connection, run_id: &str) -> Result<Option<RunContextRecord>, StorageError> {
    crate::repo::run_messages::get(conn, run_id)
}

pub(crate) fn meta(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<crate::RunContextMeta>, StorageError> {
    Ok(conn
        .prepare_cached(
            "SELECT name, role, parent_run_id, terminal_phase, updated_at_ns \
             FROM run_contexts WHERE run_id = ?1 \
             AND run_id NOT IN (SELECT run_id FROM run_tombstones)",
        )?
        .query_row([run_id], |row| {
            Ok(crate::RunContextMeta {
                name: row.get(0)?,
                role: row.get(1)?,
                parent_run_id: row.get(2)?,
                terminal_phase: row.get(3)?,
                updated_at_ns: row.get(4)?,
            })
        })
        .optional()?)
}

pub(crate) fn checkpoint_messages(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<String>, StorageError> {
    crate::repo::run_messages::checkpoint_messages(conn, run_id)
}

pub(crate) fn headers(
    conn: &Connection,
    run_ids: &[String],
) -> Result<Vec<crate::RunContextHeader>, StorageError> {
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<_> = run_ids.iter().filter(|id| seen.insert(*id)).collect();
    let ids = serde_json::to_string(&ids)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let mut statement = conn.prepare(
        "SELECT c.run_id, c.terminal_phase, c.updated_at_ns \
         FROM json_each(?1) AS requested JOIN run_contexts c ON c.run_id = requested.value \
         WHERE requested.value NOT IN (SELECT run_id FROM run_tombstones) \
         ORDER BY requested.key",
    )?;
    let rows = statement.query_map([ids], |row| {
        Ok(crate::RunContextHeader {
            run_id: row.get(0)?,
            terminal_phase: row.get(1)?,
            updated_at_ns: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn compare_and_swap_restore_state(
    conn: &Connection,
    run_id: &str,
    expected_config: &str,
    retry_config: &str,
    retry_restorable: bool,
) -> Result<bool, StorageError> {
    crate::repo::run_messages::compare_and_swap_restore_state(
        conn,
        run_id,
        expected_config,
        retry_config,
        retry_restorable,
    )
}

pub fn invalidate(conn: &Connection, run_id: &str) -> Result<(), StorageError> {
    crate::repo::run_messages::invalidate(conn, run_id)
}

/// `run_ids` and every run delegated from them, through the parent links of
/// saved contexts and of the usage ledger.
pub fn with_descendants(
    conn: &Connection,
    run_ids: &[String],
) -> Result<Vec<String>, StorageError> {
    let ids = serde_json::to_string(run_ids)
        .map_err(|error| StorageError::Serialization(error.to_string()))?;
    let mut statement = conn.prepare(
        "WITH RECURSIVE tree(run_id) AS (\
         SELECT value FROM json_each(?1) \
         UNION SELECT c.run_id FROM run_contexts c JOIN tree t ON c.parent_run_id = t.run_id \
         UNION SELECT u.run_id FROM usage_requests u JOIN tree t ON u.parent_run_id = t.run_id \
         WHERE u.run_id IS NOT NULL) \
         SELECT run_id FROM tree WHERE run_id NOT IN (SELECT run_id FROM run_tombstones) \
         ORDER BY run_id",
    )?;
    let rows = statement.query_map(params![ids], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    const SECRET: &str = "sk-test-evorch-9f8e7d6c5b4a3f2e1d";
    const CIPHERTEXT: &str = "gAAAAB3-log-capture-ciphertext==";
    const SUMMARY: &str = "log capture reasoning summary";

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<String>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock")
                .push_str(&String::from_utf8_lossy(buf));
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn record(summary: &str) -> crate::RunContextRecord {
        let block = json!({
            "type": "responses_reasoning",
            "item": {
                "type": "reasoning", "id": "rs_log_capture",
                "summary": [{"type": "summary_text", "text": summary}],
                "encrypted_content": CIPHERTEXT
            },
            "origin": {"profile": "log"}
        });
        crate::RunContextRecord {
            run_id: "run-log".into(),
            role: "worker".into(),
            name: "chat:Worker:log".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: json!([{"role": "assistant", "content": [
                {"type": "reasoning", "text": format!("legacy {SECRET}")},
                block
            ]}])
            .to_string(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        }
    }

    #[test]
    fn metadata_never_decodes_payload_and_messages_never_decodes_checkpoints() {
        let database = crate::Database::open_in_memory().unwrap();
        let record = record(&SUMMARY.repeat(300));
        super::upsert(&database.conn, &record).unwrap();
        let full = database.run_context(&record.run_id).unwrap().unwrap();
        assert_eq!(
            database.checkpoint_run_messages(&record.run_id).unwrap(),
            Some(full.messages_json)
        );
        let expected = crate::RunContextMeta {
            name: record.name,
            role: record.role,
            parent_run_id: record.parent_run_id,
            terminal_phase: record.terminal_phase,
            updated_at_ns: record.updated_at_ns,
        };
        assert_eq!(
            database.run_context_meta(&record.run_id).unwrap(),
            Some(expected.clone())
        );
        // A damaged checkpoint list is invalid to the full reader. Metadata must not
        // touch it, and reading messages alone must not touch it either.
        database
            .conn
            .execute(
                "UPDATE run_contexts SET checkpoints_json = 'not json' WHERE run_id = ?1",
                [&record.run_id],
            )
            .unwrap();
        assert!(database.run_context(&record.run_id).is_err());
        assert!(
            database
                .checkpoint_run_messages(&record.run_id)
                .unwrap()
                .is_some()
        );
        // A damaged message is an error, never an absent run or an empty conversation;
        // the metadata still does not read it.
        database
            .conn
            .execute(
                "UPDATE run_messages SET codec = 0, skeleton = x'ff' WHERE run_id = ?1",
                [&record.run_id],
            )
            .unwrap();
        assert!(database.checkpoint_run_messages(&record.run_id).is_err());
        assert_eq!(
            database.run_context_meta(&record.run_id).unwrap(),
            Some(expected)
        );
        assert_eq!(database.run_context_meta("absent").unwrap(), None);
        assert_eq!(database.checkpoint_run_messages("absent").unwrap(), None);
    }

    #[test]
    fn checkpoint_phase_and_body_cannot_mix_generations_between_connections() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::StorageConfig {
            db_path: dir.path().join("snapshots.db"),
            ..Default::default()
        };
        let reader = crate::Database::open(&config).unwrap();
        let writer = crate::Database::open(&config).unwrap();
        let mut saved = record("generation A");
        super::upsert(&writer.conn, &saved).unwrap();
        let stale = reader.run_context_meta(&saved.run_id).unwrap().unwrap();
        assert_eq!(stale.terminal_phase, "Checkpoint");
        // Explicitly interleave a committed save; no sleep or scheduler race.
        // Keep the timestamp unchanged to avoid relying on clock uniqueness.
        saved.terminal_phase = "Error".into();
        saved.messages_json = serde_json::json!([{
            "role": "assistant",
            "content": [{"type": "text", "text": "generation B"}]
        }])
        .to_string();
        super::upsert(&writer.conn, &saved).unwrap();
        assert_eq!(reader.checkpoint_run_messages(&saved.run_id).unwrap(), None);
        saved.terminal_phase = "Checkpoint".into();
        super::upsert(&writer.conn, &saved).unwrap();
        assert_eq!(
            reader.checkpoint_run_messages(&saved.run_id).unwrap(),
            Some(saved.messages_json)
        );
    }

    #[test]
    fn saving_or_refusing_native_items_never_logs_their_payloads() {
        // Given: a migrated database and a subscriber capturing every level.
        let database = crate::Database::open_in_memory().unwrap();
        let logs = Logs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .finish();

        // When: one snapshot is saved with a redaction and one is refused.
        let (saved, refused) = tracing::subscriber::with_default(subscriber, || {
            (
                super::upsert(&database.conn, &record(SUMMARY)),
                super::upsert(&database.conn, &record(&format!("{SUMMARY} {SECRET}"))),
            )
        });

        // Then: both outcomes are observable, yet no item payload reaches the log.
        saved.expect("clean native item must be saved");
        assert!(refused.is_err());
        let logs = logs.0.lock().expect("log buffer lock").clone();
        assert!(
            logs.contains("credential redactions"),
            "capture must be live"
        );
        for private in [SECRET, CIPHERTEXT, SUMMARY, "rs_log_capture"] {
            assert!(!logs.contains(private), "log leaked {private:?}");
        }
    }
}

#[cfg(test)]
mod sdk_projection_redaction_tests {
    use serde_json::json;

    // Given: a checkpoint whose summary is clean but whose typed SDK projection fields hold
    //        a credential shape
    // When: the snapshot is redacted for storage
    // Then: the credential is gone from the typed fields too, and nothing else changes
    #[test]
    fn typed_projection_fields_are_redacted_beside_the_summary() {
        let secret = ["gh", "p_", &"G".repeat(36)].concat();
        let checkpoints = json!([{
            "id": "c", "range": [1, 3], "protects_history": true,
            "summary": {"role": "user", "content": [{"type": "text", "text": "clean"}]},
            "sdk_projection": {
                "results_batch": 2,
                "progress": [{"kind": "decision", "source": 4,
                    "text": format!("Decision: token {secret}"), "original_bytes": 60}],
                "folded": [3, 9]
            }
        }]);
        let record = crate::RunContextRecord {
            run_id: "run-proj".into(),
            role: "worker".into(),
            name: "n".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: checkpoints.to_string(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        };
        let redacted = super::redact(&record).unwrap().unwrap();
        assert!(!redacted.checkpoints_json.contains(&secret));
        let saved: serde_json::Value = serde_json::from_str(&redacted.checkpoints_json).unwrap();
        let text = saved[0]["sdk_projection"]["progress"][0]["text"]
            .as_str()
            .unwrap();
        assert_eq!(text, "Decision: token [REDACTED:github-token]");
        assert_eq!(saved[0]["sdk_projection"]["folded"], json!([3, 9]));
        assert_eq!(
            saved[0]["sdk_projection"]["progress"][0]["source"],
            json!(4)
        );
        assert_eq!(saved[0]["summary"], checkpoints[0]["summary"]);
    }
}
