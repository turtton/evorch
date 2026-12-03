use super::{Command, StorageHandle};
use crate::{StorageError, recovery::*};

#[cfg(test)]
pub(crate) type CleanSealTestReplies = (
    std::sync::mpsc::Receiver<Result<(), StorageError>>,
    std::sync::mpsc::Receiver<Result<Written, StorageError>>,
);

impl StorageHandle {
    /// The caller holds the run's restore/Stop gate and has no live execution.
    /// False leaves claim-owned or pending-publication evidence untouched.
    pub fn revoke_unowned_resume_replay(
        &self,
        request: crate::resume_intent::ReplayRevocation,
    ) -> Result<bool, StorageError> {
        match self.recovery_write(Write::RevokeReplay(Box::new(request)))? {
            Written::ReplayRevoked(result) => Ok(result),
            _ => unreachable!("replay revocation reply"),
        }
    }
    #[cfg(test)]
    pub(crate) fn enqueue_clean_seal_test(
        &self,
        id: String,
        revision: u64,
        capture_digest: String,
        commit: restart::clean_stop::SealCommit,
    ) -> CleanSealTestReplies {
        let (barrier, barrier_reply) = std::sync::mpsc::channel();
        self.0
            .send(Command::Barrier(Some(commit.clone()), barrier))
            .unwrap();
        let (reply, seal_reply) = std::sync::mpsc::channel();
        self.0
            .send(Command::Recovery(
                Write::Restart {
                    id,
                    expected_revision: Some(revision),
                    mutation: restart::RestartMutation::SealCleanStop {
                        capture_digest,
                        commit,
                    },
                },
                reply,
            ))
            .unwrap();
        (barrier_reply, seal_reply)
    }
    /// Explicit unsupported-graph disposal, FULL durable and relational-CAS checked.
    /// No old payload or external resource is interpreted as executable evidence.
    pub fn discard_legacy_recovery_graph(
        &self,
        expected: RecoveryGraphHeader,
    ) -> Result<(), StorageError> {
        self.recovery_write(Write::DiscardLegacy(Box::new(expected)))
            .map(|_| ())
    }

    /// Explicit manual supervisor completion; queries and automatic recovery never call this.
    pub fn finish_recovery_graph_control(
        &self,
        expected: graph_control::GraphControlRecord,
    ) -> Result<graph_control::GraphControlRecord, StorageError> {
        match self.recovery_write(Write::GraphFinish(expected))? {
            Written::GraphControl(record) => Ok(record),
            _ => unreachable!("graph finish reply"),
        }
    }
    /// Persist per-thread observations without creating executable authority.
    pub fn write_recovery_graph_progress(
        &self,
        request: graph_progress::GraphThreadProgressWrite,
    ) -> Result<graph_progress::GraphThreadProgress, StorageError> {
        match self.recovery_write(Write::GraphProgress(Box::new(request)))? {
            Written::GraphProgress(result) => Ok(result),
            _ => unreachable!("graph progress reply"),
        }
    }
    /// Caller retains its owner guards until this FULL writer reply or readback.
    pub fn write_recovery_graph_control(
        &self,
        request: graph_control::GraphControlWrite,
    ) -> Result<graph_control::GraphControlRecord, StorageError> {
        match self.recovery_write(Write::GraphControl(Box::new(request)))? {
            Written::GraphControl(record) => Ok(record),
            _ => unreachable!("graph control reply"),
        }
    }
    /// Per-writer deterministic fault for the next restart mutation only.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn inject_restart_write_fault(&self, after_commit: bool) -> Result<(), StorageError> {
        self.recovery_write(Write::RestartWriteFault { after_commit })
            .map(|_| ())
    }

    /// Quarantine unreadable restart evidence without decoding a partial graph.
    pub fn quarantine_cold_restart(
        &self,
        id: String,
        expected_revision: u64,
    ) -> Result<(), StorageError> {
        self.quarantine_cold_restart_with_reason(id, expected_revision, None)
    }
    /// Like `quarantine_cold_restart`, with diagnostics bound to the same revision.
    pub fn quarantine_cold_restart_with_reason(
        &self,
        id: String,
        expected_revision: u64,
        rejection: Option<restart::clean_stop::ColdSealRejection>,
    ) -> Result<(), StorageError> {
        self.recovery_write(Write::RestartColdQuarantine {
            id,
            expected_revision,
            rejection,
        })
        .map(|_| ())
    }
    /// Classify the entire ambiguous set before changing any seal.
    pub fn quarantine_ambiguous_clean_stops(
        &self,
        boot: restart::clean_stop::ColdBoot,
        candidates: Vec<(String, u64)>,
    ) -> Result<(), StorageError> {
        self.recovery_write(Write::AmbiguousCleanStopQuarantine { boot, candidates })
            .map(|_| ())
    }
    /// Independent of manifest/member decoding and terminal intent persistence.
    pub fn invalidate_restart(
        &self,
        id: String,
        expected_revision: u64,
        reason: String,
    ) -> Result<(), StorageError> {
        self.recovery_write(Write::RestartInvalidation {
            id,
            expected_revision,
            reason,
        })
        .map(|_| ())
    }

    /// FULL-durable revision CAS. On an uncertain acknowledgement read back the
    /// same restart ID; never issue another capture or reopen optimistically.
    pub fn mutate_restart(
        &self,
        id: String,
        expected_revision: Option<u64>,
        mutation: restart::RestartMutation,
    ) -> Result<restart::RestartTransaction, StorageError> {
        match self.recovery_write(Write::Restart {
            id,
            expected_revision,
            mutation,
        })? {
            Written::Restart(tx) => Ok(*tx),
            _ => unreachable!("restart reply"),
        }
    }
    /// Validate process-local shared startup evidence without reserving a claim.
    pub fn validate_recovery_startup(
        &self,
        startup: &crate::RecoveryStartupComplete,
        db_path: &std::path::Path,
        ownership_root: &std::path::Path,
    ) -> Result<(), StorageError> {
        startup.validate(&self.2.db_path, ownership_root)?;
        startup.validate(db_path, ownership_root)
    }
    pub fn prepare_recovery_manifest(
        &self,
        record: RecoveryManifestRecord,
    ) -> Result<(), StorageError> {
        self.recovery_write(Write::Prepare(record)).map(|_| ())
    }
    pub fn commit_recovery_manifest(&self, id: String) -> Result<(), StorageError> {
        self.recovery_write(Write::Commit(id)).map(|_| ())
    }
    pub fn claim_recovery_manifest(
        &self,
        request: RecoveryClaimRequest,
    ) -> Result<RecoveryClaim, StorageError> {
        match self.recovery_write(Write::Claim(request))? {
            Written::Claimed(c) => Ok(c),
            _ => unreachable!("claim command reply"),
        }
    }
    /// Read DB revision again immediately before the later activation boundary.
    pub fn validate_recovery_claim(&self, id: String) -> Result<(), StorageError> {
        self.recovery_write(Write::Validate(id)).map(|_| ())
    }
    /// Inspect an existing reservation without a new claim or revision. The
    /// returned opaque evidence is tied to this DB and does not grant authority.
    pub fn validate_prepared_claim(
        &self,
        id: String,
        startup: &crate::RecoveryStartupComplete,
        ownership_root: &std::path::Path,
    ) -> Result<ValidatedPreparedClaim, StorageError> {
        startup.validate(&self.2.db_path, ownership_root)?;
        match self.recovery_write(Write::InspectPrepared(id))? {
            Written::Validated(evidence) => Ok(ValidatedPreparedClaim::from_evidence(
                self.2.db_path.clone(),
                *evidence,
            )),
            _ => unreachable!("prepared evidence command reply"),
        }
    }
    /// The runtime's prepare entry point must hold shared startup evidence for
    /// this writer's DB and its current ownership root.
    pub fn claim_recovery_component(
        &self,
        request: RecoveryClaimRequest,
        startup: &crate::RecoveryStartupComplete,
        ownership_root: &std::path::Path,
    ) -> Result<RecoveryClaim, StorageError> {
        startup.validate(&self.2.db_path, ownership_root)?;
        self.claim_recovery_manifest(request)
    }
    /// FULL-durable all-member activation. No snapshot consumption marker is written.
    pub fn activate_recovery_claim(
        &self,
        request: RecoveryActivationRequest,
    ) -> Result<RecoveryClaim, StorageError> {
        match self.recovery_write(Write::Activate(request))? {
            Written::Claimed(claim) => Ok(claim),
            _ => unreachable!("activation command reply"),
        }
    }
    /// Release only a provably unexecuted claim, without undoing intent revisions.
    pub fn release_recovery_claim(
        &self,
        claim_id: String,
        reason: String,
    ) -> Result<RecoveryClaim, StorageError> {
        self.release_prepared_claim_if_unexecuted(claim_id, reason)
            .map(|outcome| outcome.claim)
    }

    /// The all-member old-incarnation/revision check and release happen inside
    /// the same FULL writer transaction. Explicit Stop is reported separately.
    pub fn release_prepared_claim_if_unexecuted(
        &self,
        claim_id: String,
        reason: String,
    ) -> Result<RecoveryReleaseOutcome, StorageError> {
        match self.recovery_write(Write::Release { claim_id, reason })? {
            Written::Released(outcome) => Ok(outcome),
            _ => unreachable!("release command reply"),
        }
    }
    /// The caller must hold current ownership mutation guards and its local
    /// unpublished-control fences. Every payload/revision/claim identity is CAS
    /// checked together; a conflict never counts as a successful Stop.
    pub fn stop_quarantined_recovery_intents(
        &self,
        claim_id: String,
        expected: Vec<(crate::resume_intent::ResumeIntentRecord, u64)>,
        stopped: Vec<crate::resume_intent::ResumeIntentRecord>,
    ) -> Result<(), StorageError> {
        self.recovery_write(Write::StopQuarantined {
            claim_id,
            expected,
            stopped,
        })
        .map(|_| ())
    }
    /// Pause the next graph-control commit at an explicit test-only rendezvous.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn pause_next_graph_write(
        &self,
        reached: std::sync::mpsc::Sender<bool>,
        released: std::sync::mpsc::Receiver<()>,
    ) -> Result<(), StorageError> {
        self.lane_job(false, move |_| {
            crate::recovery::install_graph_write_pause(crate::recovery::GraphWritePause {
                reached,
                released,
            })
        })
    }
    fn recovery_write(&self, write: Write) -> Result<Written, StorageError> {
        self.request(|reply| Command::Recovery(write, reply))
    }
}
