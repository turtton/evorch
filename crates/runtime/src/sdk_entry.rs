//! What may start the host summary of an SDK run restored with no restart activation (ADR 0048,
//! case (2), a completed tool batch): who woke the run, and what its restart intent proves of the
//! point the restored snapshot stopped at.
//!
//! The evidence is read before the restore writes anything and is used up by the durable write
//! that admits the run, so that nothing runs while the intent still names it.

use crate::{checkpoint::CheckpointBoundary, quiesce::ResumeIntent};

/// Who woke a restored run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Wake {
    /// Its user's message, or the user's own Continue with an empty composer.
    Human,
    /// Anything else: a runtime wake, a delivery, a retained wait, a deferred resume, a child.
    #[default]
    Other,
}

/// What the restart intent proves of the point the restored snapshot stopped at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settlement {
    Settled(CheckpointBoundary),
    Unproven,
}

/// Why a restored run takes no host summary of its completed batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryRefusal {
    /// The one who woke the run may not start it.
    Source,
    /// Nothing proves the batch was never returned to the SDK session.
    Unproven,
}

/// The safe point `intent` proves for `record`, the saved record as the restore found it: a
/// checkpoint of the very snapshot the intent last saved, on a run that had not ended and whose
/// restore aborts no wait (an aborted wait was still open in that snapshot).
pub(crate) fn settlement(
    intent: &ResumeIntent,
    record: &storage::RunContextRecord,
    waits_aborted: bool,
) -> Settlement {
    match &intent.checkpoint {
        Some(checkpoint)
            if record.terminal_phase == "Checkpoint"
                && !waits_aborted
                && checkpoint.snapshot.available(Some(record))
                && intent.snapshot.as_ref() == Some(&checkpoint.snapshot) =>
        {
            Settlement::Settled(checkpoint.boundary)
        }
        _ => Settlement::Unproven,
    }
}

/// Admits a user's wake of a run that stopped right after applying a tool batch. No other safe
/// point shows that the results were never returned: a later execution of the run can write a
/// `BeforeModelRequest` checkpoint too.
pub(crate) fn check_entry(
    wake: Wake,
    settlement: Settlement,
) -> Result<CheckpointBoundary, EntryRefusal> {
    if wake != Wake::Human {
        return Err(EntryRefusal::Source);
    }
    match settlement {
        Settlement::Settled(boundary @ CheckpointBoundary::ToolsApplied) => Ok(boundary),
        _ => Err(EntryRefusal::Unproven),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::{RunCheckpoint, SnapshotReference};
    use crate::quiesce::ResumeWait;

    fn record(terminal_phase: &str) -> storage::RunContextRecord {
        storage::RunContextRecord {
            run_id: "run-1".into(),
            parent_run_id: None,
            name: String::new(),
            role: "worker".into(),
            config_json: "{}".into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: terminal_phase.into(),
            restorable: true,
            updated_at_ns: 7,
            host_inputs_json: "[]".into(),
        }
    }

    fn reference(record: &storage::RunContextRecord) -> SnapshotReference {
        use sha2::{Digest, Sha256};
        SnapshotReference::RunContext {
            receipt: storage::RunContextReceipt {
                updated_at_ns: record.updated_at_ns,
                messages_end: 0,
                sha256: format!("{:x}", Sha256::digest(record.messages_json.as_bytes())),
            },
        }
    }

    fn intent(boundary: CheckpointBoundary, record: &storage::RunContextRecord) -> ResumeIntent {
        let snapshot = reference(record);
        ResumeIntent {
            version: 1,
            run_id: crate::RunId::new(1),
            incarnation: "incarnation".into(),
            parent_run_id: None,
            role: "worker".into(),
            wait: ResumeWait::SafePoint,
            initial_input: None,
            inputs: Vec::new(),
            active: true,
            replay_secret_detected: false,
            resume_requested: false,
            stop_reason: None,
            checkpoint: Some(RunCheckpoint {
                snapshot: snapshot.clone(),
                boundary,
                checkpointed_at_ms: 1,
            }),
            snapshot: Some(snapshot),
            tool_intent: Vec::new(),
            provider_input: None,
            boundary_pending: false,
            responses_replay: Default::default(),
            compactions: Vec::new(),
            route_pins: Vec::new(),
        }
    }

    // Given: the intent of a stop, and the saved record the restore found
    // When: any condition of the evidence is not met: another snapshot, no checkpoint, a run that
    //       had already ended, or a restore that aborts a wait
    // Then: nothing is proven; with all of them met the checkpoint's own safe point is
    #[test]
    fn the_evidence_needs_the_very_snapshot_of_an_unended_run_with_no_open_wait() {
        let saved = record("Checkpoint");
        let proven = intent(CheckpointBoundary::ToolsApplied, &saved);
        assert_eq!(
            settlement(&proven, &saved, false),
            Settlement::Settled(CheckpointBoundary::ToolsApplied)
        );
        assert_eq!(settlement(&proven, &saved, true), Settlement::Unproven);
        for ended in ["Done", "Error", "Stopped"] {
            // The receipt still matches: it does not compare the phase.
            assert_eq!(
                settlement(&proven, &record(ended), false),
                Settlement::Unproven,
                "{ended}"
            );
        }
        let mut changed = saved.clone();
        changed.updated_at_ns += 1;
        assert_eq!(settlement(&proven, &changed, false), Settlement::Unproven);

        let mut moved_on = proven.clone();
        moved_on.snapshot = Some(reference(&changed));
        assert_eq!(settlement(&moved_on, &saved, false), Settlement::Unproven);

        let mut without = proven;
        without.checkpoint = None;
        assert_eq!(settlement(&without, &saved, false), Settlement::Unproven);
    }

    // Given: every wake and every settlement
    // When: the entry is checked
    // Then: only the user's wake with the `ToolsApplied` safe point is admitted; anyone else is
    //       refused for the source, and every other safe point as unproven
    #[test]
    fn only_a_human_wake_after_the_applied_batch_is_admitted() {
        use CheckpointBoundary::{BeforeModelRequest, ToolsApplied, ToolsWaiting, TurnEnd};
        let settlements = [
            Settlement::Settled(ToolsApplied),
            Settlement::Settled(BeforeModelRequest),
            Settlement::Settled(ToolsWaiting),
            Settlement::Settled(TurnEnd),
            Settlement::Unproven,
        ];
        for settlement in settlements {
            assert_eq!(
                check_entry(Wake::Other, settlement),
                Err(EntryRefusal::Source)
            );
            let expected = if settlement == Settlement::Settled(ToolsApplied) {
                Ok(ToolsApplied)
            } else {
                Err(EntryRefusal::Unproven)
            };
            assert_eq!(check_entry(Wake::Human, settlement), expected);
        }
    }
}
