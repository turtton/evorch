//! Component-scoped graph receipts and durable, revision-fenced claims (PR 06a).
//! Payloads are runtime-owned. No method here starts work or grants authority.
mod activation;
pub mod format;
pub use format::{RECOVERY_SCHEMA_VERSION, RecoveryGraphHeader, RestartHeader};
pub mod cli_continuity;
pub mod graph_control;
pub mod graph_progress;
pub mod owned_graphs;
pub mod quarantine;
pub mod restart;
pub use activation::*;
mod prepared;
pub use prepared::{RecoveryReleaseOutcome, ValidatedPreparedClaim};
mod inspection;
pub use inspection::{
    RecoveryClaimMatch, RecoveryClaimSnapshot, RecoveryContinueEvidence, RecoveryIntentObservation,
};
#[cfg(test)]
mod continue_evidence_tests;
#[cfg(test)]
mod intent_load_tests;
#[cfg(test)]
mod single_manifest_tests;

use crate::{Database, RunContextReceipt, StorageError};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryEdge {
    pub from: String,
    pub to: String,
    pub kind: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryMemberRecord {
    pub run_id: String,
    pub incarnation: String,
    pub intent_revision: u64,
    pub snapshot: Option<RunContextReceipt>,
    pub resume: bool,
    pub record_json: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryManifestRecord {
    pub manifest_id: String,
    pub schema_version: u32,
    pub committed: bool,
    pub superseded: bool,
    pub edges: Vec<RecoveryEdge>,
    pub members: Vec<RecoveryMemberRecord>,
}
/// Diagnostic codes deliberately exclude SQLite errors and runtime payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryProblem {
    UnsupportedFormat,
    CorruptManifest,
    CorruptMember,
    MissingMember,
    MissingEdge,
}
#[derive(Debug)]
pub struct RecoveryLoad {
    pub manifest_id: String,
    pub record: Result<RecoveryManifestRecord, RecoveryProblem>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecoveryClaimState {
    Prepared,
    Activated,
    Released { reason: String },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryClaimMember {
    pub run_id: String,
    pub old_incarnation: String,
    pub reserved_revision: u64,
    pub new_incarnation: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryClaim {
    pub claim_id: String,
    pub manifest_id: String,
    pub state: RecoveryClaimState,
    pub members: Vec<RecoveryClaimMember>,
}
#[derive(Debug, Clone)]
pub struct RecoveryClaimRequest {
    pub claim_id: String,
    pub manifest_id: String,
    /// New incarnation identities only. Claims leave the old intent unchanged.
    pub incarnations: Vec<(String, String)>,
}
#[derive(Debug)]
pub(crate) enum Write {
    RevokeReplay(Box<crate::resume_intent::ReplayRevocation>),
    #[cfg(any(test, feature = "recovery-test-support"))]
    RestartWriteFault {
        after_commit: bool,
    },
    DiscardLegacy(Box<RecoveryGraphHeader>),
    RestartColdQuarantine {
        id: String,
        expected_revision: u64,
        rejection: Option<restart::clean_stop::ColdSealRejection>,
    },
    AmbiguousCleanStopQuarantine {
        boot: restart::clean_stop::ColdBoot,
        candidates: Vec<(String, u64)>,
    },
    RestartInvalidation {
        id: String,
        expected_revision: u64,
        reason: String,
    },
    Restart {
        id: String,
        expected_revision: Option<u64>,
        mutation: restart::RestartMutation,
    },
    GraphControl(Box<graph_control::GraphControlWrite>),
    GraphFinish(graph_control::GraphControlRecord),
    GraphProgress(Box<graph_progress::GraphThreadProgressWrite>),
    Prepare(RecoveryManifestRecord),
    Commit(String),
    Claim(RecoveryClaimRequest),
    Validate(String),
    InspectPrepared(String),
    Activate(RecoveryActivationRequest),
    Release {
        claim_id: String,
        reason: String,
    },
    StopQuarantined {
        claim_id: String,
        expected: Vec<(crate::resume_intent::ResumeIntentRecord, u64)>,
        stopped: Vec<crate::resume_intent::ResumeIntentRecord>,
    },
}
#[derive(Debug)]
pub(crate) enum Written {
    ReplayRevoked(bool),
    Restart(Box<restart::RestartTransaction>),
    Saved,
    GraphControl(graph_control::GraphControlRecord),
    GraphProgress(graph_progress::GraphThreadProgress),
    Claimed(RecoveryClaim),
    Validated(Box<prepared::PreparedClaimEvidence>),
    Released(RecoveryReleaseOutcome),
    ColdPublicationRefused(String),
}

fn invalid(reason: &str) -> StorageError {
    StorageError::Serialization(reason.into())
}
fn exact_json(payload: &str) -> Result<serde_json::Value, StorageError> {
    let mut value = serde_json::from_str(payload).map_err(|_| invalid("invalid recovery JSON"))?;
    if secret_guard::SecretRedactor::from_env().redact_json(&mut value) != 0 {
        return Err(invalid("recovery evidence contains credentials"));
    }
    Ok(value)
}

/// Structural cut validation does not grant replay eligibility. The original
/// intent is classified by the typed guard before reservation/publication.
fn intent_json(payload: &str) -> Result<serde_json::Value, StorageError> {
    let value = serde_json::from_str(payload).map_err(|_| invalid("invalid resume intent JSON"))?;
    crate::resume_intent::replay_secret_detected(&value)?;
    Ok(value)
}

pub type RecoveryClaimLoad = (String, Result<RecoveryClaim, RecoveryProblem>);
pub type RecoveryIntentLoad = (
    Option<String>,
    Result<crate::resume_intent::ResumeIntentRecord, StorageError>,
);
impl Database {
    /// A bad payload/attribute is isolated to its manifest, not the entire scan.
    pub fn recovery_manifests(&self) -> Result<Vec<RecoveryLoad>, StorageError> {
        load_all(&self.conn)
    }
    /// One manifest as `recovery_manifests()` yields it (same decoder), read in one
    /// snapshot so its header, members and restart format come from one commit.
    /// An absent ID loads as `Err(CorruptManifest)`, which planning treats as blocked.
    pub fn recovery_manifest(&self, id: &str) -> Result<RecoveryLoad, StorageError> {
        // A `RecoveryProblem` stays data, as in `load_all`.
        let record =
            crate::repo::run_messages::read_snapshot(&self.conn, || Ok(load(&self.conn, id)))?;
        Ok(RecoveryLoad {
            manifest_id: id.into(),
            record,
        })
    }
    /// Relational identities remain available even if a member payload cannot decode.
    pub fn recovery_manifest_run_ids(&self, manifest: &str) -> Result<Vec<String>, StorageError> {
        let mut q = self
            .conn
            .prepare("SELECT run_id FROM recovery_members WHERE manifest_id=?1 ORDER BY run_id")?;
        // A malformed identity is diagnosed by recovery_manifests; keep its readable peers.
        Ok(q.query_map([manifest], |row| row.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect())
    }
    /// Decode each claim independently so one damaged component cannot hide its peers.
    pub fn recovery_claim_loads(&self) -> Result<Vec<RecoveryClaimLoad>, StorageError> {
        let mut q = self
            .conn
            .prepare("SELECT claim_id,manifest_id FROM recovery_claims ORDER BY claim_id")?;
        let mut rows = q.query([])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            let manifest = row
                .get::<_, String>(1)
                .unwrap_or_else(|_| "unreadable".into());
            let record = row
                .get::<_, String>(0)
                .map_err(|_| RecoveryProblem::CorruptManifest)
                .and_then(|id| {
                    claim(&self.conn, &id).map_err(|_| RecoveryProblem::CorruptManifest)
                });
            result.push((manifest, record));
        }
        Ok(result)
    }
    /// Recovery scanning keeps row decoding failures attached to their identity.
    ///
    /// Rows are handed to `visit` one at a time, in `run_id` order, and are dropped as soon
    /// as it returns: no payload outlives its own visit, so a scan costs one row of memory,
    /// not the whole table. A row that cannot be read reaches `visit` with the identity
    /// that could be read and the error; only a failure of the statement or the cursor
    /// aborts the scan (the rows already visited then stay with the caller, who must
    /// discard them). `visit` runs while the connection is in use, and callers that reach this
    /// through a shared handle hold its lock meanwhile: it must not call back into the database.
    pub fn for_each_recovery_intent(
        &self,
        mut visit: impl FnMut(RecoveryIntentLoad),
    ) -> Result<(), StorageError> {
        let mut q=self.conn.prepare("SELECT run_id,incarnation,payload FROM resume_intents WHERE NOT EXISTS(SELECT 1 FROM run_tombstones t WHERE t.run_id=resume_intents.run_id) ORDER BY run_id")?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, String>(0).ok();
            let record = (|| {
                Ok(crate::resume_intent::ResumeIntentRecord {
                    run_id: row.get(0)?,
                    incarnation: row.get(1)?,
                    payload: row.get(2)?,
                })
            })();
            visit((id, record));
        }
        Ok(())
    }
    /// Every row of [`Database::for_each_recovery_intent`] at once. Holding all payloads
    /// is exactly what the streaming scan exists to avoid, so production code must not
    /// call this.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn recovery_intent_loads(&self) -> Result<Vec<RecoveryIntentLoad>, StorageError> {
        let mut result = Vec::new();
        self.for_each_recovery_intent(|load| result.push(load))?;
        Ok(result)
    }
    pub fn recovery_claims(&self) -> Result<Vec<RecoveryClaim>, StorageError> {
        let mut q = self
            .conn
            .prepare("SELECT claim_id FROM recovery_claims ORDER BY claim_id")?;
        let ids = q
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter().map(|id| claim(&self.conn, &id)).collect()
    }
    pub fn resume_intent_revision(&self, run: &str) -> Result<Option<u64>, StorageError> {
        Ok(self.conn.query_row("SELECT revision FROM resume_intents WHERE run_id=?1 AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?1)",[run],|r|r.get(0)).optional()?)
    }
}
fn load_all(conn: &Connection) -> Result<Vec<RecoveryLoad>, StorageError> {
    let mut q = conn.prepare("SELECT manifest_id FROM recovery_manifests ORDER BY manifest_id")?;
    let mut rows = q.query([])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        match row.get::<_, String>(0) {
            Ok(id) => result.push(RecoveryLoad {
                record: load(conn, &id),
                manifest_id: id,
            }),
            Err(_) => result.push(RecoveryLoad {
                record: Err(RecoveryProblem::CorruptManifest),
                manifest_id: "unreadable".into(),
            }),
        }
    }
    Ok(result)
}
fn load(conn: &Connection, id: &str) -> Result<RecoveryManifestRecord, RecoveryProblem> {
    load_manifest(conn, id).map_err(|(problem, _)| problem)
}

fn load_for_restart(conn: &Connection, id: &str) -> Result<RecoveryManifestRecord, StorageError> {
    load_manifest(conn, id).map_err(|(problem, sqlite)| {
        sqlite.map_or_else(
            || StorageError::Serialization(format!("invalid restart manifest: {problem:?}")),
            Into::into,
        )
    })
}

fn load_manifest(
    conn: &Connection,
    id: &str,
) -> Result<RecoveryManifestRecord, (RecoveryProblem, Option<rusqlite::Error>)> {
    use RecoveryProblem::*;
    let (schema_version,committed,superseded,count,edge_count,edges):(u32,bool,bool,usize,usize,String)=conn.query_row(
        "SELECT schema_version,committed,superseded,member_count,edge_count,edges_json FROM recovery_manifests WHERE manifest_id=?1",[id],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).map_err(|e|(CorruptManifest,Some(e)))?;
    if schema_version != RECOVERY_SCHEMA_VERSION {
        return Err((UnsupportedFormat, None));
    }
    let restart_format: Option<u32> = conn.query_row("SELECT t.format_version FROM restart_transactions t JOIN restart_components c USING(restart_id) WHERE c.manifest_id=?1", [id], |r| r.get(0)).optional().map_err(|e| (CorruptManifest, Some(e)))?;
    if restart_format.is_some_and(|v| v != restart::RESTART_FORMAT_VERSION) {
        return Err((UnsupportedFormat, None));
    }
    let edges: Vec<RecoveryEdge> =
        serde_json::from_str(&edges).map_err(|_| (CorruptManifest, None))?;
    if edges.len() != edge_count {
        return Err((MissingEdge, None));
    }
    let mut q=conn.prepare("SELECT run_id,incarnation,intent_revision,snapshot_json,resume,record_json FROM recovery_members WHERE manifest_id=?1 ORDER BY run_id").map_err(|e|(CorruptManifest,Some(e)))?;
    let members = q
        .query_map([id], |r| {
            let snapshot: Option<String> = r.get(3)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u64>(2)?,
                snapshot,
                r.get::<_, bool>(4)?,
                r.get::<_, String>(5)?,
            ))
        })
        .map_err(|e| (CorruptManifest, Some(e)))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| (CorruptMember, Some(e)))?
        .into_iter()
        .map(
            |(run_id, incarnation, intent_revision, snapshot, resume, record_json)| {
                let snapshot = snapshot
                    .map(|s| serde_json::from_str(&s))
                    .transpose()
                    .map_err(|_| (CorruptMember, None))?;
                Ok(RecoveryMemberRecord {
                    run_id,
                    incarnation,
                    intent_revision,
                    snapshot,
                    resume,
                    record_json,
                })
            },
        )
        .collect::<Result<Vec<_>, _>>()?;
    if members.len() != count || count == 0 {
        return Err((MissingMember, None));
    }
    let ids: BTreeSet<_> = members.iter().map(|m| m.run_id.as_str()).collect();
    if edges
        .iter()
        .any(|e| !ids.contains(e.from.as_str()) || !ids.contains(e.to.as_str()))
    {
        return Err((MissingEdge, None));
    }
    Ok(RecoveryManifestRecord {
        manifest_id: id.into(),
        schema_version,
        committed,
        superseded,
        edges,
        members,
    })
}

#[cfg(any(test, feature = "recovery-test-support"))]
thread_local! {static RESTART_WRITE_FAULT: std::cell::Cell<Option<bool>> = const {std::cell::Cell::new(None)};}
#[cfg(any(test, feature = "recovery-test-support"))]
fn restart_write_fault(after_commit: bool) -> Result<(), StorageError> {
    if RESTART_WRITE_FAULT.with(|f| {
        if f.get() == Some(after_commit) {
            f.set(None);
            true
        } else {
            false
        }
    }) {
        return Err(invalid("injected restart write acknowledgement failure"));
    }
    Ok(())
}
// Explicit one-shot, per-writer rendezvous. Test builds only; no authority or
// alternative write path, and an uninstalled hook never waits.
#[cfg(any(test, feature = "recovery-test-support"))]
pub(crate) struct GraphWritePause {
    pub reached: std::sync::mpsc::Sender<bool>,
    pub released: std::sync::mpsc::Receiver<()>,
}
#[cfg(any(test, feature = "recovery-test-support"))]
thread_local! {static GRAPH_WRITE_PAUSE: std::cell::RefCell<Option<GraphWritePause>> = const {std::cell::RefCell::new(None)};}
#[cfg(any(test, feature = "recovery-test-support"))]
pub(crate) fn install_graph_write_pause(pause: GraphWritePause) -> Result<(), StorageError> {
    GRAPH_WRITE_PAUSE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_some() {
            return Err(invalid("graph write pause already installed"));
        }
        *slot = Some(pause);
        Ok(())
    })
}
#[cfg(any(test, feature = "recovery-test-support"))]
fn graph_write_pause(after_commit: bool) {
    let pause = GRAPH_WRITE_PAUSE.with(|slot| slot.borrow_mut().take());
    if let Some(pause) = pause
        && pause.reached.send(after_commit).is_ok()
        && pause.released.recv().is_ok()
        && !after_commit
    {
        GRAPH_WRITE_PAUSE.with(|slot| *slot.borrow_mut() = Some(pause));
    }
}
/// Every graph write is FULL-durable and atomic; no partial claim or consumption.
#[cfg(test)]
fn write(conn: &Connection, command: Write) -> Result<Written, StorageError> {
    write_after_barrier(conn, command, false)
}

pub(crate) fn write_after_barrier(
    conn: &Connection,
    command: Write,
    barrier_acked: bool,
) -> Result<Written, StorageError> {
    let seal_commit = match &command {
        Write::Restart {
            mutation: restart::RestartMutation::SealCleanStop { commit, .. },
            ..
        } => {
            if !barrier_acked {
                return Err(invalid("clean stop seal requires same-writer Barrier ACK"));
            }
            commit.check()?;
            Some(commit.clone())
        }
        _ => None,
    };
    #[cfg(any(test, feature = "recovery-test-support"))]
    let restart_command = matches!(
        &command,
        Write::GraphControl(_)
            | Write::GraphFinish(_)
            | Write::GraphProgress(_)
            | Write::Activate(_)
            | Write::Restart { .. }
            | Write::RestartInvalidation { .. }
            | Write::RestartColdQuarantine { .. }
            | Write::AmbiguousCleanStopQuarantine { .. }
    );
    #[cfg(any(test, feature = "recovery-test-support"))]
    let graph_command = matches!(&command, Write::GraphControl(_)) || seal_commit.is_some();
    let previous: i64 = conn.pragma_query_value(None, "synchronous", |r| r.get(0))?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        let result = match command {
            Write::RevokeReplay(request) => {
                Written::ReplayRevoked(crate::resume_intent::revoke_unowned_replay(&tx, &request)?)
            }
            Write::DiscardLegacy(expected) => {
                format::discard_legacy(&tx, &expected)?;
                Written::Saved
            }
            #[cfg(any(test, feature = "recovery-test-support"))]
            Write::RestartWriteFault { after_commit } => {
                RESTART_WRITE_FAULT.with(|f| f.set(Some(after_commit)));
                Written::Saved
            }
            Write::RestartColdQuarantine {
                id,
                expected_revision,
                rejection,
            } => {
                restart::quarantine_cold(&tx, &id, expected_revision, rejection)?;
                Written::Saved
            }
            Write::AmbiguousCleanStopQuarantine { boot, candidates } => {
                restart::clean_stop::quarantine_ambiguous(&tx, &boot, &candidates)?;
                Written::Saved
            }
            Write::RestartInvalidation {
                id,
                expected_revision,
                reason,
            } => {
                restart::invalidate(&tx, &id, expected_revision, &reason)?;
                Written::Saved
            }
            Write::Restart {
                id,
                expected_revision,
                mutation,
            } => {
                let refusal = if let restart::RestartMutation::RetainArchivedWaiting {
                    graph, ..
                } = &mutation
                {
                    restart::clean_stop::guard_publication(
                        &tx,
                        &graph.manifest.manifest_id,
                        Some(&id),
                    )?
                } else {
                    None
                };
                match refusal {
                    Some(reason) => Written::ColdPublicationRefused(reason),
                    None => Written::Restart(Box::new(restart::mutate(
                        &tx,
                        &id,
                        expected_revision,
                        mutation,
                    )?)),
                }
            }
            Write::GraphProgress(request) => {
                Written::GraphProgress(graph_progress::write(&tx, &request)?)
            }
            Write::GraphFinish(expected) => {
                Written::GraphControl(graph_control::finish(&tx, &expected)?)
            }
            Write::GraphControl(request) => {
                Written::GraphControl(graph_control::write(&tx, &request)?)
            }
            Write::Prepare(record) => {
                prepare(&tx, &record)?;
                Written::Saved
            }
            Write::Commit(id) => {
                commit(&tx, &id)?;
                Written::Saved
            }
            Write::Claim(request) => {
                match timed_guard_publication(&tx, "claim", &request.manifest_id)? {
                    Some(reason) => Written::ColdPublicationRefused(reason),
                    None => Written::Claimed(prepare_claim(&tx, &request)?),
                }
            }
            Write::Activate(request) => {
                let manifest: String = tx.query_row(
                    "SELECT manifest_id FROM recovery_claims WHERE claim_id=?1",
                    [&request.claim_id],
                    |row| row.get(0),
                )?;
                match timed_guard_publication(&tx, "activate", &manifest)? {
                    Some(reason) => Written::ColdPublicationRefused(reason),
                    None => Written::Claimed(activation::activate(&tx, &request)?),
                }
            }
            Write::Release { claim_id, reason } => {
                Written::Released(prepared::release(&tx, &claim_id, &reason)?)
            }
            Write::InspectPrepared(id) => {
                Written::Validated(Box::new(prepared::inspect(&tx, &id)?))
            }
            Write::StopQuarantined {
                claim_id,
                expected,
                stopped,
            } => {
                inspection::stop_quarantined(&tx, &claim_id, &expected, &stopped)?;
                Written::Saved
            }
            Write::Validate(id) => {
                validate_claim(&tx, &id)?;
                Written::Saved
            }
        };
        #[cfg(any(test, feature = "recovery-test-support"))]
        if restart_command {
            restart_write_fault(false)?;
        }
        #[cfg(any(test, feature = "recovery-test-support"))]
        if graph_command {
            graph_write_pause(false);
        }
        if let Some(commit) = &seal_commit {
            commit.acquire_commit()?;
        }
        tx.commit()?;
        if let Some(commit) = &seal_commit {
            commit.mark_committed();
        }
        #[cfg(any(test, feature = "recovery-test-support"))]
        if graph_command {
            graph_write_pause(true);
        }
        #[cfg(any(test, feature = "recovery-test-support"))]
        if restart_command {
            restart_write_fault(true)?;
        }
        Ok(result)
    })();
    // Never turn a committed transaction into a retryable error.
    if let Err(error) = conn.pragma_update(None, "synchronous", previous) {
        tracing::warn!(%error,"recovery retained FULL synchronous mode");
    }
    match result {
        Ok(Written::ColdPublicationRefused(reason)) => {
            Err(StorageError::RecoveryGraphConflict(reason))
        }
        other => other,
    }
}
/// The publication guard of a claim or an activation, under a span that says
/// which of the two it is, with the time the guard took.
fn timed_guard_publication(
    conn: &Connection,
    kind: &'static str,
    manifest_id: &str,
) -> Result<Option<String>, StorageError> {
    tracing::info_span!(
        target: crate::STARTUP_TIMING_LOG_TARGET,
        "guard_publication",
        kind,
        manifest_id
    )
    .in_scope(|| {
        let started = std::time::Instant::now();
        let refusal = restart::clean_stop::guard_publication(conn, manifest_id, None);
        tracing::info!(
            target: crate::STARTUP_TIMING_LOG_TARGET,
            site = "guard_publication",
            outcome = match &refusal {
                Ok(None) => "ok",
                Ok(Some(_)) => "refused",
                Err(_) => "err",
            },
            elapsed_us = started.elapsed().as_micros() as u64,
        );
        refusal
    })
}
fn prepare(conn: &Connection, record: &RecoveryManifestRecord) -> Result<(), StorageError> {
    if record.schema_version != 2
        || record.committed
        || record.superseded
        || record.members.is_empty()
    {
        return Err(invalid("invalid preparing manifest"));
    }
    let ids: BTreeSet<_> = record.members.iter().map(|m| m.run_id.as_str()).collect();
    if ids.len() != record.members.len()
        || record
            .edges
            .iter()
            .any(|e| !ids.contains(e.from.as_str()) || !ids.contains(e.to.as_str()))
    {
        return Err(invalid("invalid recovery membership"));
    }
    for m in &record.members {
        exact_json(&m.record_json)?;
    }
    // Only unfinished captures overlapping this component are obsolete.
    for m in &record.members {
        conn.execute("DELETE FROM recovery_manifests WHERE committed=0 AND manifest_id IN (SELECT manifest_id FROM recovery_members WHERE run_id=?1)",[&m.run_id])?;
    }
    conn.execute("INSERT INTO recovery_manifests(manifest_id,schema_version,member_count,edge_count,edges_json) VALUES(?1,?2,?3,?4,?5)",params![record.manifest_id,record.schema_version,record.members.len(),record.edges.len(),serde_json::to_string(&record.edges).map_err(|_|invalid("invalid edges"))?])?;
    for m in &record.members {
        conn.execute("INSERT INTO recovery_members(manifest_id,run_id,incarnation,intent_revision,snapshot_json,resume,record_json) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![record.manifest_id,m.run_id,m.incarnation,m.intent_revision,m.snapshot.as_ref().map(serde_json::to_string).transpose().map_err(|_|invalid("invalid snapshot receipt"))?,m.resume,m.record_json])?;
    }
    Ok(())
}
fn evidence(
    conn: &Connection,
    m: &RecoveryMemberRecord,
    revision: u64,
) -> Result<(), StorageError> {
    evidence_kind(conn, m, revision, false)
}

fn reserved_evidence(
    conn: &Connection,
    m: &RecoveryMemberRecord,
    revision: u64,
) -> Result<(), StorageError> {
    evidence_kind(conn, m, revision, true)
}

fn evidence_kind(
    conn: &Connection,
    m: &RecoveryMemberRecord,
    revision: u64,
    allow_revocation: bool,
) -> Result<(), StorageError> {
    let row:Option<(String,u64,String)>=conn.query_row("SELECT incarnation,revision,payload FROM resume_intents WHERE run_id=?1 AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?1)",[&m.run_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let Some((inc, rev, payload)) = row else {
        return Err(invalid("missing or tombstoned recovery member"));
    };
    if inc != m.incarnation || rev != revision {
        return Err(invalid("recovery intent revision conflict"));
    }
    let value = intent_json(&payload)?;
    let revoked = allow_revocation
        && m.intent_revision.checked_add(1) == Some(revision)
        && revoked_projection(&value)?;
    if m.resume && crate::resume_intent::replay_secret_detected(&value)? && !revoked {
        return Err(invalid(
            "recovery member has no reserved revocation evidence",
        ));
    }
    if revoked {
        crate::resume_intent::validate_payload(&crate::resume_intent::ResumeIntentRecord {
            run_id: m.run_id.clone(),
            incarnation: inc.clone(),
            payload: payload.clone(),
        })?;
    }
    if value.get("run_id").and_then(|v| v.as_str()) != Some(m.run_id.as_str())
        || value.get("incarnation").and_then(|v| v.as_str()) != Some(inc.as_str())
    {
        return Err(invalid("recovery intent identity mismatch"));
    }
    if m.resume
        && !revoked
        && (value.get("active").and_then(|v| v.as_bool()) != Some(true)
            || !value
                .get("stop_reason")
                .is_some_and(serde_json::Value::is_null))
    {
        return Err(invalid("recovery member stopped or terminal"));
    }
    if m.resume
        && value
            .get("tool_intent")
            .and_then(|v| v.as_array())
            .is_none_or(|calls| !calls.is_empty())
    {
        return Err(invalid("unconfirmed recovery effects"));
    }
    match &m.snapshot {
        Some(receipt) => {
            let referenced = value
                .pointer("/checkpoint/snapshot")
                .or_else(|| value.get("snapshot"))
                .cloned()
                .and_then(|value| serde_json::from_value::<RunContextReceipt>(value).ok());
            if referenced.as_ref() != Some(receipt) {
                return Err(invalid("intent snapshot receipt mismatch"));
            }
            let snapshot = crate::repo::run_context::get(conn, &m.run_id)?
                .ok_or_else(|| invalid("missing recovery snapshot"))?;
            if !receipt.matches(&snapshot) {
                return Err(invalid("recovery snapshot changed"));
            }
            if m.resume {
                let descriptor: serde_json::Value = serde_json::from_str(&snapshot.config_json)
                    .map_err(|_| invalid("corrupt recovery descriptor"))?;
                if descriptor
                    .get("non_restorable_reason")
                    .and_then(|v| v.as_str())
                    == Some("snapshot_consumed")
                {
                    return Err(invalid("recovery snapshot consumed"));
                }
            }
        }
        None => {
            if m.resume
                && !revoked
                && (value
                    .get("initial_input")
                    .is_none_or(serde_json::Value::is_null)
                    || !matches!(
                        value.pointer("/wait/kind").and_then(|v| v.as_str()),
                        Some("admission" | "admission_queued")
                    ))
            {
                return Err(invalid("recovery member has no safe snapshot"));
            }
        }
    }
    Ok(())
}

/// Accepted only together with the original identity, receipt and exactly the
/// reserved revision. A flag or a terminal phase by itself is not evidence.
fn revoked_projection(value: &serde_json::Value) -> Result<bool, StorageError> {
    if !crate::resume_intent::replay_secret_detected(value)? {
        return Ok(false);
    }
    Ok(value.get("active").and_then(|v| v.as_bool()) == Some(false)
        && value.get("resume_requested").and_then(|v| v.as_bool()) == Some(false)
        && value
            .get("stop_reason")
            .is_some_and(serde_json::Value::is_null)
        && crate::resume_intent::replay_material_erased(value))
}

pub(crate) fn member_intent(
    conn: &Connection,
    id: &str,
) -> Result<crate::resume_intent::ResumeIntentRecord, StorageError> {
    Ok(conn.query_row(
        "SELECT run_id,incarnation,payload FROM resume_intents WHERE run_id=?1",
        [id],
        |r| {
            Ok(crate::resume_intent::ResumeIntentRecord {
                run_id: r.get(0)?,
                incarnation: r.get(1)?,
                payload: r.get(2)?,
            })
        },
    )?)
}
fn commit(conn: &Connection, id: &str) -> Result<(), StorageError> {
    let record = load(conn, id).map_err(|_| invalid("corrupt recovery manifest"))?;
    if record.committed || record.superseded {
        return Err(invalid("manifest is not preparing"));
    }
    for m in &record.members {
        evidence(conn, m, m.intent_revision)?;
    }
    for m in &record.members {
        conn.execute("UPDATE recovery_manifests SET superseded=1 WHERE committed=1 AND manifest_id!=?1 AND manifest_id IN (SELECT manifest_id FROM recovery_members WHERE run_id=?2)",params![id,m.run_id])?;
    }
    conn.execute(
        "UPDATE recovery_manifests SET committed=1 WHERE manifest_id=?1",
        [id],
    )?;
    Ok(())
}
fn prepare_claim(
    conn: &Connection,
    request: &RecoveryClaimRequest,
) -> Result<RecoveryClaim, StorageError> {
    graph_control::check_prepare(conn, &request.manifest_id)?;
    let record =
        load(conn, &request.manifest_id).map_err(|_| invalid("corrupt recovery manifest"))?;
    if !record.committed || record.superseded {
        return Err(invalid("manifest is not committed"));
    }
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM recovery_claims WHERE manifest_id=?1)",
        [&request.manifest_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(invalid("recovery manifest already claimed"));
    }
    let candidates: Vec<_> = record.members.iter().filter(|m| m.resume).collect();
    if candidates.is_empty() || candidates.len() != request.incarnations.len() {
        return Err(invalid("invalid recovery claim membership"));
    }
    let ids: BTreeSet<_> = request
        .incarnations
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    if ids.len() != candidates.len() {
        return Err(invalid("duplicate recovery claim member"));
    }
    for m in &record.members {
        evidence(conn, m, m.intent_revision)?;
    }
    conn.execute(
        "INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES(?1,?2,'prepared')",
        params![request.claim_id, request.manifest_id],
    )?;
    let mut executable = 0;
    for m in candidates {
        let new = request
            .incarnations
            .iter()
            .find(|(id, _)| id == &m.run_id)
            .map(|(_, new)| new)
            .filter(|new| !new.is_empty() && *new != &m.incarnation)
            .ok_or_else(|| invalid("missing new recovery incarnation"))?;
        conn.execute("INSERT INTO recovery_claim_members(claim_id,run_id,old_incarnation,reserved_revision,new_incarnation) VALUES(?1,?2,?3,?4,?5)",params![request.claim_id,m.run_id,m.incarnation,m.intent_revision+1,new])?;
        let original = member_intent(conn, &m.run_id)?;
        let changed = if crate::resume_intent::validate_replay(&original)? {
            executable += 1;
            conn.execute("UPDATE resume_intents SET revision=revision+1 WHERE run_id=?1 AND incarnation=?2 AND revision=?3",params![m.run_id,m.incarnation,m.intent_revision])?
        } else {
            let revoked = crate::resume_intent::revoke_replay(&original, true)?;
            conn.execute("UPDATE resume_intents SET payload=?4 WHERE run_id=?1 AND incarnation=?2 AND revision=?3",params![m.run_id,m.incarnation,m.intent_revision,revoked.payload])?
        };
        if changed != 1 {
            return Err(invalid("recovery claim CAS conflict"));
        }
    }
    if executable == 0 {
        return activation::release(
            conn,
            &request.claim_id,
            crate::resume_intent::REPLAY_SECRET_REASON,
        );
    }
    claim(conn, &request.claim_id)
}
fn claim(conn: &Connection, id: &str) -> Result<RecoveryClaim, StorageError> {
    let (manifest_id, state, reason): (String, String, Option<String>) = conn.query_row(
        "SELECT manifest_id,state,release_reason FROM recovery_claims WHERE claim_id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let state = match state.as_str() {
        "prepared" => RecoveryClaimState::Prepared,
        "activated" => RecoveryClaimState::Activated,
        "released" => RecoveryClaimState::Released {
            reason: reason.unwrap_or_default(),
        },
        _ => return Err(invalid("invalid recovery claim state")),
    };
    let mut q=conn.prepare("SELECT run_id,old_incarnation,reserved_revision,new_incarnation FROM recovery_claim_members WHERE claim_id=?1 ORDER BY run_id")?;
    let members = q
        .query_map([id], |r| {
            Ok(RecoveryClaimMember {
                run_id: r.get(0)?,
                old_incarnation: r.get(1)?,
                reserved_revision: r.get(2)?,
                new_incarnation: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RecoveryClaim {
        claim_id: id.into(),
        manifest_id,
        state,
        members,
    })
}
fn validate_claim(conn: &Connection, id: &str) -> Result<(), StorageError> {
    let (claim, record) = prepared::membership(conn, id)?;
    for m in &record.members {
        let revision = if m.resume {
            claim
                .members
                .iter()
                .find(|c| c.run_id == m.run_id)
                .ok_or_else(|| invalid("missing recovery claim member"))?
                .reserved_revision
        } else {
            m.intent_revision
        };
        reserved_evidence(conn, m, revision)?;
    }
    Ok(())
}
