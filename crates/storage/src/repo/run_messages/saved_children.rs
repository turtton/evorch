//! Read-only projections for direct-child observations after root-only restore.
use super::*;
use crate::resume_intent::ResumeIntentRecord;

#[derive(Debug, PartialEq, Eq)]
pub struct ChildSnapshotIdentity {
    pub parent: String,
    pub header_revision: u64,
    pub snapshot_revision: u64,
}

pub struct ChildSnapshotMetadata {
    pub identity: ChildSnapshotIdentity,
    pub role: String,
    pub phase: String,
    pub restorable: bool,
    pub config_json: String,
    pub intent: Option<ResumeIntentRecord>,
    pub intent_revision: Option<u64>,
}

impl crate::Database {
    /// Enumerate only direct, nondeleted children. Row decoding failures are
    /// individual results; failure to execute or step the query aborts the read.
    pub fn direct_child_snapshot_ids(
        &self,
        parent: &str,
    ) -> Result<Vec<Result<String, StorageError>>, StorageError> {
        let mut query = self.conn.prepare_cached(&format!(
            "SELECT run_id FROM run_contexts WHERE parent_run_id=?1 AND {NOT_TOMBSTONED}"
        ))?;
        let mut rows = query.query([parent])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get(0).map_err(StorageError::from));
        }
        Ok(ids)
    }

    /// A child's descriptor and intent at the same read cut. No messages or
    /// checkpoint bodies are resolved here.
    pub fn child_snapshot_metadata(
        &self,
        run: &str,
        parent: &str,
    ) -> Result<Option<ChildSnapshotMetadata>, StorageError> {
        let conn = &self.conn;
        read_snapshot(conn, || {
            let Some(header) = header(conn, run)? else {
                return Ok(None);
            };
            if header.parent_run_id.as_deref() != Some(parent) {
                return Ok(None);
            }
            require_format(&header)?;
            let config_json = resolve_document(
                conn,
                run,
                "configuration",
                &header.config_json,
                header.config_len,
            )?;
            Ok(Some(ChildSnapshotMetadata {
                identity: ChildSnapshotIdentity {
                    parent: parent.into(),
                    header_revision: header_revision(conn, run)?
                        .ok_or_else(|| corrupt(run, "missing header revision"))?,
                    snapshot_revision: header.snapshot_revision,
                },
                role: header.role,
                phase: header.terminal_phase,
                restorable: header.restorable,
                config_json,
                intent: self.resume_intent(run)?,
                intent_revision: self.resume_intent_revision(run)?,
            }))
        })
    }

    /// Resolve the last assistant message of an unchanged snapshot using the
    /// normal body reader. Walk from the end, keeping at most one message.
    /// A changed or deleted header cannot supply a body for an older selection.
    pub fn child_snapshot_final_assistant(
        &self,
        run: &str,
        identity: &ChildSnapshotIdentity,
    ) -> Result<Option<String>, StorageError> {
        let conn = &self.conn;
        read_snapshot(conn, || {
            let header = header(conn, run)?
                .filter(|h| {
                    h.parent_run_id.as_ref() == Some(&identity.parent)
                        && h.snapshot_revision == identity.snapshot_revision
                })
                .ok_or_else(|| corrupt(run, "child snapshot changed"))?;
            if header_revision(conn, run)? != Some(identity.header_revision) {
                return Err(corrupt(run, "child snapshot header changed"));
            }
            require_format(&header)?;
            let count = usize::try_from(header.message_count)
                .map_err(|_| corrupt(run, "negative message count"))?;
            for ordinal in (0..count).rev() {
                let message = load_messages(conn, run, count, ordinal..ordinal + 1)?
                    .pop()
                    .ok_or_else(|| corrupt(run, "missing child message"))?;
                let value: Value = serde_json::from_str(&message)
                    .map_err(|_| corrupt(run, "invalid child message"))?;
                let role = value
                    .get("role")
                    .and_then(Value::as_str)
                    .ok_or_else(|| corrupt(run, "missing child message role"))?;
                if role == "assistant" {
                    return Ok(Some(message));
                }
            }
            Ok(None)
        })
    }

    /// Absence of committed manifest evidence for this exact intent generation.
    pub fn intent_has_committed_manifest(
        &self,
        run: &str,
        incarnation: &str,
        revision: u64,
    ) -> Result<bool, StorageError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM recovery_members m
             JOIN recovery_manifests g USING(manifest_id)
             WHERE m.run_id=?1 AND m.incarnation=?2 AND m.intent_revision=?3
             AND g.committed=1 AND g.superseded=0)",
            params![run, incarnation, revision],
            |row| row.get(0),
        )?)
    }
}
