//! Diagnostic readback is not an incarnation capability or permission to replay.
use super::*;
use crate::resume_intent::ResumeIntentRecord;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryIntentObservation {
    pub run_id: String,
    /// Missing and tombstoned rows are both unavailable for recovery.
    pub intent: Option<ResumeIntentRecord>,
    pub revision: Option<u64>,
}

/// Claim, manifest and all current member intents from one SQLite read snapshot.
/// Contradictions are preserved, not interpreted as successful activation/Stop.
#[derive(Clone, PartialEq, Eq)]
pub struct RecoveryClaimSnapshot {
    pub claim: RecoveryClaim,
    pub manifest: RecoveryManifestRecord,
    pub intents: Vec<RecoveryIntentObservation>,
}

impl std::fmt::Debug for RecoveryClaimSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecoveryClaimSnapshot")
            .field("claim_id", &self.claim.claim_id)
            .field("manifest_id", &self.manifest.manifest_id)
            .field("member_count", &self.intents.len())
            .finish_non_exhaustive()
    }
}

/// One claim that names a run's current intent incarnation, matched as an explicit
/// Continue matches it: a prepared or released claim by its old incarnation, an activated
/// one by its new incarnation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryClaimMatch {
    pub claim_id: String,
    pub state: RecoveryClaimState,
}

/// What a Continue of one run reads: its intent, the intent's revision and the claims of
/// the run that match the intent's incarnation, in `claim_id` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryContinueEvidence {
    pub intent: ResumeIntentRecord,
    pub revision: u64,
    pub matches: Vec<RecoveryClaimMatch>,
}

impl Database {
    /// The intent, its revision and the matching claims of `run_id` from one read
    /// transaction. Only this run's claim rows are read: another run's corrupt claim
    /// does not reach it, while an unreadable state or identity of this run's own rows
    /// is an error, never "no match". `None` when the run has no intent.
    ///
    /// # Errors
    /// SQLite access fails or a claim row of this run is unreadable.
    pub fn recovery_continue_evidence(
        &self,
        run_id: &str,
    ) -> Result<Option<RecoveryContinueEvidence>, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(intent) = self.resume_intent(run_id)? else {
            return Ok(None);
        };
        let revision = self
            .resume_intent_revision(run_id)?
            .ok_or_else(|| invalid("missing intent revision"))?;
        let mut q = tx.prepare(
            "SELECT c.claim_id,c.state,c.release_reason,m.old_incarnation,m.new_incarnation,\
                    c.manifest_id,m.reserved_revision \
             FROM recovery_claim_members m JOIN recovery_claims c USING(claim_id) \
             WHERE m.run_id=?1 ORDER BY c.claim_id",
        )?;
        let mut rows = q.query([run_id])?;
        let mut matches = Vec::new();
        while let Some(row) = rows.next()? {
            let claim_id: String = row.get(0)?;
            let state: String = row.get(1)?;
            let reason: Option<String> = row.get(2)?;
            let (old, new): (String, String) = (row.get(3)?, row.get(4)?);
            // Read as the claim reader does, so a row it would refuse is refused here too.
            let _: (String, u64) = (row.get(5)?, row.get(6)?);
            let (state, incarnation) = match state.as_str() {
                "prepared" => (RecoveryClaimState::Prepared, old),
                "activated" => (RecoveryClaimState::Activated, new),
                "released" => (
                    RecoveryClaimState::Released {
                        reason: reason.unwrap_or_default(),
                    },
                    old,
                ),
                _ => return Err(invalid("invalid recovery claim state")),
            };
            if incarnation == intent.incarnation {
                matches.push(RecoveryClaimMatch { claim_id, state });
            }
        }
        drop(rows);
        drop(q);
        tx.commit()?;
        Ok(Some(RecoveryContinueEvidence {
            intent,
            revision,
            matches,
        }))
    }

    /// Whether graph recovery still owns `run_id`: it may yet activate it, or a claim
    /// holds it. Read only and independent of any restart's phase. Quarantined and
    /// discarded components, and manifests of a closed restart, do not own it.
    ///
    /// * a `retry_pending` component whose expected member it is (a restart that
    ///   captured it, whether or not a claim exists yet),
    /// * a claim of the run's current intent incarnation, matched as
    ///   `prepare_recovery_continue` does: a prepared claim by its old incarnation, an
    ///   activated one by its new incarnation (an activated claim is kept as evidence after
    ///   a later incarnation began, and then owns nothing),
    /// * a committed, non-superseded manifest outside any restart whose resumable
    ///   member matches the run's current intent incarnation and revision.
    ///
    /// # Errors
    /// SQLite access fails; the caller must not treat an unknown ownership as unowned.
    pub fn recovery_graph_owns_run(&self, run_id: &str) -> Result<bool, StorageError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM restart_expected_members m \
                 JOIN restart_components c ON c.restart_id=m.restart_id AND c.manifest_id=m.manifest_id \
                 WHERE m.run_id=?1 AND c.disposition='retry_pending') \
             OR EXISTS(SELECT 1 FROM recovery_claim_members cm \
                 JOIN recovery_claims c USING(claim_id) \
                 JOIN resume_intents ci ON ci.run_id=cm.run_id \
                 WHERE cm.run_id=?1 \
                 AND ((c.state='prepared' AND cm.old_incarnation=ci.incarnation) \
                   OR (c.state='activated' AND cm.new_incarnation=ci.incarnation))) \
             OR EXISTS(SELECT 1 FROM recovery_members rm \
                 JOIN recovery_manifests g USING(manifest_id) \
                 JOIN resume_intents i ON i.run_id=rm.run_id \
                      AND i.incarnation=rm.incarnation AND i.revision=rm.intent_revision \
                 WHERE rm.run_id=?1 AND rm.resume=1 AND g.committed=1 AND g.superseded=0 \
                 AND NOT EXISTS(SELECT 1 FROM restart_components c WHERE c.manifest_id=g.manifest_id) \
                 AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?1))",
            [run_id],
            |row| row.get(0),
        )?)
    }

    /// Raw relational identities owned by graph recovery, independent of payload
    /// decoding. Orphan intents without a manifest are deliberately NOT included.
    /// An unreadable identity fails closed instead of silently dropping a member.
    pub fn recovery_owned_run_ids(
        &self,
        quarantined_manifests: &BTreeSet<String>,
    ) -> Result<BTreeSet<String>, StorageError> {
        let quarantined = serde_json::to_string(quarantined_manifests)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        let tx = self.conn.unchecked_transaction()?;
        let incomplete: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM recovery_manifests g \
             WHERE ((g.committed=1 AND g.superseded=0) OR g.manifest_id IN (SELECT value FROM json_each(?1))) \
             AND (g.member_count<1 OR g.member_count!=(SELECT count(*) FROM recovery_members m WHERE m.manifest_id=g.manifest_id))) \
             OR EXISTS(SELECT 1 FROM recovery_claims c WHERE c.state!='released' AND \
             (NOT EXISTS(SELECT 1 FROM recovery_manifests g WHERE g.manifest_id=c.manifest_id) \
             OR (SELECT count(*) FROM recovery_claim_members m WHERE m.claim_id=c.claim_id)=0 \
             OR (SELECT count(*) FROM recovery_claim_members m WHERE m.claim_id=c.claim_id) \
                 !=(SELECT count(*) FROM recovery_members m WHERE m.manifest_id=c.manifest_id AND m.resume=1)))",
            [&quarantined], |row| row.get(0),
        )?;
        if incomplete {
            return Err(invalid("graph ownership identities unavailable"));
        }
        let mut q = tx.prepare(
            "SELECT m.run_id FROM recovery_members m JOIN recovery_manifests g USING(manifest_id) \
             WHERE (g.committed=1 AND g.superseded=0) \
                OR g.manifest_id IN (SELECT value FROM json_each(?1)) \
             UNION SELECT m.run_id FROM recovery_claim_members m JOIN recovery_claims c USING(claim_id) \
             WHERE c.state!='released'
             UNION SELECT run_id FROM restart_expected_members
             UNION SELECT root_run_id FROM restart_expected_members
             UNION SELECT run_id FROM restart_excluded_members
             UNION SELECT root_run_id FROM restart_excluded_members ORDER BY 1",
        )?;
        let ids = q
            .query_map([quarantined], |row| row.get::<_, String>(0))?
            .collect::<Result<BTreeSet<_>, _>>()?;
        drop(q);
        tx.commit()?;
        Ok(ids)
    }

    /// ACK-loss resolution must not combine a pre-commit claim with post-commit
    /// intents. A read error is indeterminate, never an authorization to release.
    pub fn recovery_claim_snapshot(&self, id: &str) -> Result<RecoveryClaimSnapshot, StorageError> {
        let tx = self.conn.unchecked_transaction()?;
        let claim = super::claim(&tx, id)?;
        let manifest =
            load(&tx, &claim.manifest_id).map_err(|_| invalid("corrupt recovery manifest"))?;
        // Include unexpected claim members as well: they cannot disappear from
        // diagnostics just because they are absent from a damaged manifest.
        let ids = manifest
            .members
            .iter()
            .map(|m| m.run_id.as_str())
            .chain(claim.members.iter().map(|m| m.run_id.as_str()))
            .collect::<BTreeSet<_>>();
        let intents = ids
            .into_iter()
            .map(|id| intent(&tx, id))
            .collect::<Result<Vec<_>, _>>()?;
        tx.commit()?;
        Ok(RecoveryClaimSnapshot {
            claim,
            manifest,
            intents,
        })
    }
}

pub(super) fn intent(
    conn: &Connection,
    run_id: &str,
) -> Result<RecoveryIntentObservation, StorageError> {
    let current = conn
        .query_row(
            "SELECT incarnation,payload,revision FROM resume_intents WHERE run_id=?1 \
             AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=?1)",
            [run_id],
            |row| {
                Ok((
                    ResumeIntentRecord {
                        run_id: run_id.into(),
                        incarnation: row.get(0)?,
                        payload: row.get(1)?,
                    },
                    row.get::<_, u64>(2)?,
                ))
            },
        )
        .optional()?;
    let (intent, revision) = match current {
        Some((intent, revision)) => (Some(intent), Some(revision)),
        None => (None, None),
    };
    Ok(RecoveryIntentObservation {
        run_id: run_id.into(),
        intent,
        revision,
    })
}

/// Called only inside the recovery writer's FULL transaction. No incarnation is
/// learned as authority from the current row: it must be the claim's new one.
pub(super) fn stop_quarantined(
    conn: &Connection,
    claim_id: &str,
    expected: &[(ResumeIntentRecord, u64)],
    stopped: &[ResumeIntentRecord],
) -> Result<(), StorageError> {
    let claim = super::claim(conn, claim_id)?;
    let ids = expected
        .iter()
        .map(|(r, _)| r.run_id.as_str())
        .collect::<BTreeSet<_>>();
    let claimed = claim
        .members
        .iter()
        .map(|m| m.run_id.as_str())
        .collect::<BTreeSet<_>>();
    let supplied = stopped
        .iter()
        .map(|r| r.run_id.as_str())
        .collect::<BTreeSet<_>>();
    let manifest =
        load(conn, &claim.manifest_id).map_err(|_| invalid("corrupt recovery manifest"))?;
    let mut covered = ids.clone();
    for member in claim
        .members
        .iter()
        .filter(|m| !ids.contains(m.run_id.as_str()))
    {
        let observed = intent(conn, &member.run_id)?;
        let original = manifest
            .members
            .iter()
            .find(|m| m.run_id == member.run_id)
            .ok_or_else(|| invalid("quarantine revocation member missing"))?;
        let row = observed
            .intent
            .as_ref()
            .ok_or_else(|| invalid("quarantine revocation missing"))?;
        let revision = observed
            .revision
            .ok_or_else(|| invalid("quarantine revocation revision missing"))?;
        let payload = exact_json(&row.payload)?;
        let identity = exact_json(&original.record_json)?;
        let receipt = payload
            .get("snapshot")
            .cloned()
            .and_then(|value| serde_json::from_value::<RunContextReceipt>(value).ok());
        if row.incarnation != member.old_incarnation
            || original.incarnation != member.old_incarnation
            || original.intent_revision.checked_add(1) != Some(member.reserved_revision)
            || !(revision == member.reserved_revision
                || (claim.state == RecoveryClaimState::Activated
                    && member.reserved_revision.checked_add(1) == Some(revision)))
            || receipt != original.snapshot
            || payload.get("run_id").and_then(serde_json::Value::as_str)
                != Some(member.run_id.as_str())
            || payload
                .get("incarnation")
                .and_then(serde_json::Value::as_str)
                != Some(member.old_incarnation.as_str())
            || payload.get("role") != identity.get("role")
            || payload.get("parent_run_id") != identity.get("parent")
            || !revoked_projection(&payload)?
        {
            return Err(invalid("quarantine revocation evidence changed"));
        }
        crate::resume_intent::validate_payload(row)?;
        covered.insert(member.run_id.as_str());
    }
    if covered != claimed
        || ids != supplied
        || ids.len() != expected.len()
        || ids.len() != stopped.len()
    {
        return Err(invalid("quarantine Stop membership mismatch"));
    }
    for (before, revision) in expected {
        let member = claim
            .members
            .iter()
            .find(|m| m.run_id == before.run_id)
            .ok_or_else(|| invalid("quarantine Stop member missing"))?;
        let after = stopped
            .iter()
            .find(|r| r.run_id == before.run_id)
            .ok_or_else(|| invalid("quarantine Stop payload missing"))?;
        let current = intent(conn, &before.run_id)?;
        if before.incarnation != member.new_incarnation
            || after.incarnation != before.incarnation
            || current.intent.as_ref() != Some(before)
            || current.revision != Some(*revision)
        {
            return Err(invalid(
                "quarantine Stop identity/revision/payload conflict",
            ));
        }
        let mut payload = exact_json(&before.payload)?;
        payload["replay_secret_detected"] =
            crate::resume_intent::replay_secret_detected(&payload)?.into();
        if payload.get("run_id").and_then(serde_json::Value::as_str) != Some(before.run_id.as_str())
            || payload
                .get("incarnation")
                .and_then(serde_json::Value::as_str)
                != Some(before.incarnation.as_str())
        {
            return Err(invalid("quarantine Stop payload identity mismatch"));
        }
        let mut requested = exact_json(&after.payload)?;
        requested["replay_secret_detected"] =
            crate::resume_intent::replay_secret_detected(&requested)?.into();
        let reason = requested
            .get("stop_reason")
            .and_then(serde_json::Value::as_str);
        if !matches!(reason, Some("operator_stopped" | "cancelled")) {
            return Err(invalid("quarantine Stop requires explicit Stop/Cancel"));
        }
        let fields = payload
            .as_object_mut()
            .ok_or_else(|| invalid("invalid quarantine Stop payload"))?;
        fields.insert("active".into(), false.into());
        fields.insert("resume_requested".into(), false.into());
        fields.insert("stop_reason".into(), reason.unwrap().into());
        if payload != requested {
            return Err(invalid("quarantine Stop changes unrelated intent fields"));
        }
        crate::resume_intent::save_with_revision(
            conn,
            after,
            Some(&before.incarnation),
            Some(*revision),
        )?;
    }
    Ok(())
}
