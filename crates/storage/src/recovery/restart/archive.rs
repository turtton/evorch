//! Retention is not activation: leave the original intent, snapshot, and
//! immutable delivery records intact, but permanently retire the manifest.
use super::*;
use crate::repo::threads;
use crate::threads::ThreadSource;
use graph_control::GraphControlCas;

const ORIGIN: &str = "archived_waiting";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivedWaitingThread {
    pub thread_id: String,
    pub root_run_id: String,
    pub project_id: String,
    pub project_root: String,
    pub lineage: Vec<String>,
    pub archive_revision: u64,
}

#[derive(Debug, Clone)]
pub struct ArchivedWaitingReceipt {
    pub thread: ArchivedWaitingThread,
    pub restart_id: String,
    pub capture_id: String,
    pub manifest_id: String,
}

#[derive(Clone)]
pub struct ArchivedWaitingWake {
    pub receipt: ArchivedWaitingReceipt,
    pub unarchived: ArchivedWaitingThread,
    pub ledger: crate::ThreadLedgerObservation,
}

impl std::fmt::Debug for ArchivedWaitingWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchivedWaitingWake")
            .field("receipt", &self.receipt)
            .field("unarchived", &self.unarchived)
            .finish_non_exhaustive()
    }
}

impl ArchivedWaitingWake {
    pub(crate) fn check(
        &self,
        conn: &Connection,
        run_id: &str,
        incarnation: &str,
        intent_revision: u64,
    ) -> Result<(), StorageError> {
        let receipt = &self.receipt;
        if !receipt.thread.same_authority_scope(&self.unarchived)
            || self.unarchived.archive_revision <= receipt.thread.archive_revision
            || receipt.thread.root_run_id != run_id
            || waiting_thread_identity(conn, &self.unarchived.thread_id, run_id)?
                != Some((self.unarchived.clone(), false))
            || !self.ledger.is_current()
        {
            return Err(StorageError::StaleMutation);
        }
        let retained = conn.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM restart_components c
                JOIN restart_transactions t USING (restart_id)
                JOIN recovery_manifests m USING (manifest_id)
                JOIN recovery_members r USING (manifest_id)
                WHERE c.disposition=?1 AND c.manifest_id=?2 AND c.restart_id=?3
                  AND t.capture_id=?4 AND t.format_version=?5
                  AND t.phase IN ('adopted','completed') AND t.adopted_epoch IS NOT NULL
                  AND m.superseded=1 AND m.committed=1
                  AND r.run_id=?6 AND r.incarnation=?7 AND r.intent_revision=?8 AND r.resume=1
                  AND c.claim_id IS NULL
                  AND NOT EXISTS (SELECT 1 FROM recovery_claims rc WHERE rc.manifest_id=c.manifest_id)
                  AND NOT EXISTS (SELECT 1 FROM recovery_graph_control g WHERE g.manifest_id=c.manifest_id)
            )",
            params![
                ORIGIN, receipt.manifest_id, receipt.restart_id, receipt.capture_id,
                RESTART_FORMAT_VERSION, run_id, incarnation, intent_revision,
            ],
            |r| r.get::<_, bool>(0),
        )?;
        if !retained {
            return Err(StorageError::StaleMutation);
        }
        Ok(())
    }
}

impl ArchivedWaitingThread {
    pub fn same_authority_scope(&self, current: &Self) -> bool {
        self.thread_id == current.thread_id
            && self.root_run_id == current.root_run_id
            && self.project_id == current.project_id
            && self.project_root == current.project_root
            && self.lineage == current.lineage
    }
}

impl Database {
    /// Best-effort diagnostics, never part of a wake's authority. Additional
    /// handoffs of the same retained incarnation did not send provider input.
    pub fn archived_waiting_source_build(
        &self,
        receipt: &ArchivedWaitingReceipt,
        incarnation: &str,
        intent_revision: u64,
    ) -> Result<Option<String>, StorageError> {
        self.conn.query_row(
            "SELECT json_extract(t.metadata_json,'$.old_build')
               FROM recovery_members current
               JOIN recovery_members r ON r.run_id=current.run_id
                  AND r.incarnation=current.incarnation AND r.intent_revision=current.intent_revision
               JOIN recovery_manifests m ON m.manifest_id=r.manifest_id
               JOIN restart_components c ON c.manifest_id=m.manifest_id
               JOIN restart_transactions t USING (restart_id)
              WHERE current.manifest_id=?1 AND current.run_id=?2
                AND current.incarnation=?3 AND current.intent_revision=?4
                AND r.resume=1 AND m.committed=1 AND m.superseded=1
                AND c.disposition=?5 AND c.claim_id IS NULL
                AND t.phase IN ('adopted','completed') AND t.adopted_epoch IS NOT NULL
                AND t.format_version=?6
              ORDER BY json_extract(t.metadata_json,'$.old_epoch'), t.restart_id
              LIMIT 1",
            params![
                receipt.manifest_id, receipt.thread.root_run_id, incarnation, intent_revision,
                ORIGIN, RESTART_FORMAT_VERSION,
            ],
            |r| r.get(0),
        ).optional().map_err(Into::into)
    }

    pub fn archived_waiting_thread(
        &self,
        thread: &str,
        root: &str,
    ) -> Result<Option<ArchivedWaitingThread>, StorageError> {
        archived_thread(&self.conn, thread, root)
    }

    pub fn waiting_thread_identity(
        &self,
        thread: &str,
        root: &str,
    ) -> Result<Option<(ArchivedWaitingThread, bool)>, StorageError> {
        waiting_thread_identity(&self.conn, thread, root)
    }

    /// Readback of the adopted transaction's archive disposition. No path may
    /// prepare this manifest again; its contents are retained as data only.
    pub fn retained_archived_waiting(
        &self,
        expected: &GraphControlCas,
    ) -> Result<bool, StorageError> {
        let current =
            self.recovery_graph_cas(&expected.restart_id, &expected.manifest.manifest_id)?;
        let mut manifest = expected.manifest.clone();
        manifest.superseded = true;
        for member in &expected.manifest.members {
            let row = super::super::member_intent(&self.conn, &member.run_id)?;
            let revision: u64 = self.conn.query_row(
                "SELECT revision FROM resume_intents WHERE run_id=?1",
                [&member.run_id],
                |r| r.get(0),
            )?;
            let value = exact_json(&row.payload)?;
            let revoked = super::super::revoked_projection(&value)?;
            if row.incarnation != member.incarnation
                || (if revoked {
                    member.intent_revision.checked_add(1) != Some(revision)
                } else {
                    revision != member.intent_revision
                })
            {
                return Ok(false);
            }
            if revoked {
                crate::resume_intent::validate_payload(&row)?;
                let receipt = value
                    .get("snapshot")
                    .cloned()
                    .and_then(|v| serde_json::from_value::<crate::RunContextReceipt>(v).ok());
                if receipt != member.snapshot {
                    return Ok(false);
                }
            }
        }
        Ok(current.capture_id == expected.capture_id
            && current.successor_epoch == expected.successor_epoch
            && matches!(
                current.phase,
                RestartPhase::Adopted | RestartPhase::Completed
            )
            && current.component.disposition == RestartDisposition::ArchivedWaiting
            && expected.component.revision.checked_add(1) == Some(current.component.revision)
            && current.membership == expected.membership
            && current.manifest == manifest
            && current.claim.is_none()
            && current.control_revision == 0)
    }
}

fn archived_thread(
    conn: &Connection,
    thread: &str,
    root: &str,
) -> Result<Option<ArchivedWaitingThread>, StorageError> {
    Ok(waiting_thread_identity(conn, thread, root)?
        .and_then(|(thread, archived)| archived.then_some(thread)))
}

fn waiting_thread_identity(
    conn: &Connection,
    thread: &str,
    root: &str,
) -> Result<Option<(ArchivedWaitingThread, bool)>, StorageError> {
    let Some(row) = threads::get(conn, thread)? else {
        return Ok(None);
    };
    let (Some(project_id), Some(project_root), Some(archive_revision)) =
        (row.project_id, row.project_root, row.archive_revision)
    else {
        return Ok(None);
    };
    if row.superseded
        || row.root_run_id.as_deref() != Some(root)
        || row.source != ThreadSource::Host
        || conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE root_run_id=?1 AND thread_id!=?2 AND superseded=0)",
            params![root, thread],
            |r| r.get::<_, bool>(0),
        )?
        || !matches!(
            threads::canonical_thread(conn, root, &mut 0)?,
            threads::CanonicalThread::Thread(current) if current == thread
        )
    {
        return Ok(None);
    }
    let mut lineage = vec![thread.to_owned()];
    let mut parent = row.parent_thread_id;
    while let Some(id) = parent {
        if lineage.len() >= 64 || lineage.contains(&id) {
            return Ok(None);
        }
        let Some(ancestor) = threads::get(conn, &id)? else {
            return Ok(None);
        };
        if ancestor.project_id.as_ref() != Some(&project_id)
            || ancestor.project_root.as_ref() != Some(&project_root)
            || ancestor.source != ThreadSource::Host
        {
            return Ok(None);
        }
        lineage.push(id);
        parent = ancestor.parent_thread_id;
    }
    Ok(Some((
        ArchivedWaitingThread {
            thread_id: thread.into(),
            root_run_id: root.into(),
            project_id,
            project_root,
            lineage,
            archive_revision,
        },
        row.archived,
    )))
}

pub(super) fn validate_cold_executable(
    conn: &Connection,
    manifest: &str,
) -> Result<Option<String>, StorageError> {
    let graph = super::super::load_for_restart(conn, manifest)?;
    for member in graph.members.iter().filter(|member| member.resume) {
        let record = exact_json(&member.record_json)?;
        let policy = record.pointer("/recipe/policy");
        if policy.and_then(|p| p.get("owner")).and_then(|v| v.as_str())
            != Some("core_owned_archived_waiting")
        {
            continue;
        }
        let thread: ArchivedWaitingThread = serde_json::from_value(
            policy
                .and_then(|p| p.get("thread"))
                .cloned()
                .ok_or_else(|| invalid("archived Waiting thread missing from clean member"))?,
        )
        .map_err(|_| invalid("invalid archived Waiting thread in clean member"))?;
        if !waiting_thread_identity(conn, &thread.thread_id, &thread.root_run_id)?.is_some_and(
            |(row, archived)| {
                !archived
                    && thread.same_authority_scope(&row)
                    && row.archive_revision > thread.archive_revision
            },
        ) {
            return Ok(Some(
                "cold Waiting requires current unarchived authority for execution".into(),
            ));
        }
    }
    Ok(None)
}

pub(super) fn retain(
    conn: &Connection,
    tx: &RestartTransaction,
    graph: &GraphControlCas,
    thread: &ArchivedWaitingThread,
) -> Result<(), StorageError> {
    if graph.restart_id != tx.metadata.restart_id
        || graph.phase != RestartPhase::Adopted
        || graph.claim.is_some()
        || graph.control_revision != 0
        || graph.component.disposition != RestartDisposition::RetryPending
        || !graph.manifest.committed
        || graph.manifest.superseded
    {
        return Err(invalid(
            "archive retention requires an unclaimed adopted graph",
        ));
    }
    graph_control::check_cas(conn, graph)?;
    if tx.manifest_digest.as_deref() != Some(&manifest_digest(conn, tx)?) {
        return Err(invalid("archive retention manifest changed"));
    }
    if archived_thread(conn, &thread.thread_id, &thread.root_run_id)?.as_ref() != Some(thread) {
        return Err(invalid("archive retention thread changed"));
    }
    if graph.manifest.members.iter().filter(|m| m.resume).count() != 1 {
        return Err(invalid("archive retention requires a single waiting root"));
    }
    let mut rejected = None;
    for member in &graph.manifest.members {
        if member.resume != (member.run_id == thread.root_run_id)
            || (member.resume && member.snapshot.is_none())
            || !graph.membership.iter().any(|row| {
                row.run_id == member.run_id
                    && row.root_run_id == thread.root_run_id
                    && row.thread_id.as_ref() == Some(&thread.thread_id)
                    && row.lane_id.is_none()
            })
            || !matches!(
                threads::canonical_thread(conn, &member.run_id, &mut 0)?,
                threads::CanonicalThread::Thread(id) if id == thread.thread_id
            )
        {
            return Err(invalid("archive retention membership changed"));
        }
        evidence(conn, member, member.intent_revision)?;
        let payload: String = conn.query_row(
            "SELECT payload FROM resume_intents WHERE run_id=?1",
            [&member.run_id],
            |r| r.get(0),
        )?;
        let intent = intent_json(&payload)?;
        if member.resume {
            let row = crate::resume_intent::ResumeIntentRecord {
                run_id: member.run_id.clone(),
                incarnation: member.incarnation.clone(),
                payload: payload.clone(),
            };
            if !crate::resume_intent::validate_replay(&row)? {
                rejected = Some((member, crate::resume_intent::revoke_replay(&row, true)?));
            }
        }
        if if member.resume {
            intent.get("active").and_then(|v| v.as_bool()) != Some(true)
                || intent.get("resume_requested").and_then(|v| v.as_bool()) != Some(false)
                || !intent.get("initial_input").is_some_and(|v| v.is_null())
                || !intent.get("stop_reason").is_some_and(|v| v.is_null())
                || !intent
                    .get("inputs")
                    .and_then(|v| v.as_array())
                    .is_some_and(Vec::is_empty)
                || !intent
                    .get("tool_intent")
                    .and_then(|v| v.as_array())
                    .is_some_and(Vec::is_empty)
                || !matches!(
                    intent
                        .pointer("/checkpoint/boundary")
                        .and_then(|v| v.as_str()),
                    // A Waiting turn can acknowledge the request at the
                    // boundary before its *next* model request.
                    Some("before_model_request" | "idle" | "tools_waiting")
                )
                || !matches!(
                    intent.pointer("/wait/activity").and_then(|v| v.as_str()),
                    Some("Idle" | "Children" | "User")
                )
        } else {
            intent.get("active").and_then(|v| v.as_bool()) != Some(false)
        } {
            return Err(invalid("archive retention is not a waiting graph"));
        }
    }
    let id = &graph.manifest.manifest_id;
    // Order matters: the supersede trigger would invalidate a RetryPending TX.
    if conn.execute(
        "UPDATE restart_components SET disposition='archived_waiting',revision=revision+1 \
         WHERE manifest_id=?1 AND revision=?2 AND disposition='retry_pending'",
        params![id, graph.component.revision],
    )? != 1
        || conn.execute(
            "UPDATE recovery_manifests SET superseded=1 WHERE manifest_id=?1 AND superseded=0",
            [id],
        )? != 1
    {
        return Err(invalid("archive retention revision changed"));
    }
    if let Some((member, row)) = rejected
        && conn.execute(
            "UPDATE resume_intents SET payload=?4 WHERE run_id=?1 AND incarnation=?2 AND revision=?3",
            params![member.run_id, member.incarnation, member.intent_revision, row.payload],
        )? != 1
    {
        return Err(invalid("archive rejection revision changed"));
    }
    Ok(())
}
