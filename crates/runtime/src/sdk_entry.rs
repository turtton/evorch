//! What may start the host summary of an SDK run restored with no restart activation (ADR 0048,
//! case (2), a completed tool batch): who woke the run (its user, or for a child its parent's own
//! send), and what its restart intent proves of the point the restored snapshot stopped at. A
//! parent's send to its child also continues it when nothing is proven; the summary then marks
//! the batch as a possible duplicate.
//!
//! The evidence is read before the restore writes anything and is used up by the durable write
//! that admits the run, so that nothing runs while the intent still names it.
//!
//! It also holds what the non-human recovery allowance says when it refuses: a host summary
//! that its user did not start uses the allowance up, and until a proven completed turn or new
//! input of its user restores it, no further such summary is started
//! ([`crate::restore::RunRestoreDescriptor::sdk_unattended_boundary`]).

use crate::{checkpoint::CheckpointBoundary, quiesce::ResumeIntent};
use providers::sdk_boundary::StopPoint;

/// Which entry the spent non-human allowance refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnattendedEntry {
    /// The run's own loop, before it prepares the summary. What it already received stays.
    Loop { child: bool },
    /// A parent's send to its finished child, before anything of it is recorded.
    ParentSend,
    /// A lead input to a finished lane root, before it is reserved or received.
    Lane,
}

/// The lead's report of a lane input refused by the spent allowance. Within 256 bytes.
pub(crate) const SPENT_LANE: &str = "Lane root not continued: a host summary already continued it once without its user's input and no turn has completed since, so a lead input does not start another; the user's message or Continue on the root continues it. Nothing was recorded or sent";

/// The reason `run` is not continued by another host summary its user did not start.
#[must_use]
pub(crate) fn unattended_refusal(run: &str, entry: UnattendedEntry) -> String {
    match entry {
        UnattendedEntry::Loop { child } => {
            let next = if child {
                "Start a new child run for the remaining work."
            } else {
                "A message of its user, or Continue, continues it."
            };
            format!(
                "{run} was not continued on the Claude Agent SDK backend: a host summary already continued it once without its user's input, and no turn has completed and no input of its user has arrived since, so this wake does not start another. Nothing was sent and no tool was run again; its history, with any input it already received, stays recorded on the host. {next}"
            )
        }
        UnattendedEntry::ParentSend => format!(
            "{run} was not continued on the Claude Agent SDK backend: a host summary already continued it once without its user's input, and no turn has completed since, so its parent's send does not start another. Nothing was sent and the message was not recorded; no tool was run again. Start a new child run for the remaining work (its history stays readable)."
        ),
        UnattendedEntry::Lane => SPENT_LANE.to_owned(),
    }
}

/// The refusal of a parent's send to its child saved mid-run on the SDK backend whose session
/// record is gone: the child cannot be resumed, and it takes no host summary without it.
#[must_use]
pub(crate) fn checkpoint_child_without_record(run: &str) -> String {
    format!(
        "{run} was not continued: it was saved mid-run on the Claude Agent SDK backend and its SDK session record is gone, so its session cannot be resumed, and a child run is not continued from a host summary without that record. Nothing was sent and the message was not recorded; no tool was run again. Start a new child run for the remaining work (its history stays readable)."
    )
}

/// Who woke a restored run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Wake {
    /// Its user's message, or the user's own Continue with an empty composer.
    Human,
    /// The explicit send of the current execution of the child's live direct parent. Not the
    /// user's: it uses up the non-human allowance and confirms no stop.
    ParentSend,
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

/// Admits a user's wake, or a parent's send to its child, of a run that stopped right after
/// applying a tool batch. No other safe point shows that the results were never returned: a later
/// execution of the run can write a `BeforeModelRequest` checkpoint too.
///
/// A parent's send is the one exception (ADR 0048, case (2)): with nothing proven, or only
/// `BeforeModelRequest`, it continues the child with [`StopPoint::Unknown`].
pub(crate) fn check_entry(wake: Wake, settlement: Settlement) -> Result<StopPoint, EntryRefusal> {
    match (wake, settlement) {
        (Wake::Other, _) => Err(EntryRefusal::Source),
        (_, Settlement::Settled(CheckpointBoundary::ToolsApplied)) => Ok(StopPoint::ToolsApplied),
        (
            Wake::ParentSend,
            Settlement::Unproven | Settlement::Settled(CheckpointBoundary::BeforeModelRequest),
        ) => Ok(StopPoint::Unknown),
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

    // Given: the fixed report of a lane input refused by the spent allowance
    // When: it is measured
    // Then: all of it is within what the lead is shown of a report
    #[test]
    fn the_spent_lane_report_is_within_256_bytes() {
        assert!(SPENT_LANE.len() <= 256, "{}", SPENT_LANE.len());
        assert_eq!(
            unattended_refusal("run-1", UnattendedEntry::Lane),
            SPENT_LANE
        );
    }

    // Given: the refusal of a parent's send to a child whose session record is gone, with a run
    //        ID of full length
    // When: it is measured
    // Then: it is short enough to read whole and names the run and what to do instead
    #[test]
    fn the_refusal_without_a_session_record_is_within_400_bytes() {
        let reason = checkpoint_child_without_record("run-01mb6krkxfgv1twah8n8yykbbf");
        assert!(reason.len() <= 400, "{}", reason.len());
        assert!(
            reason.starts_with("run-01mb6krkxfgv1twah8n8yykbbf "),
            "{reason}"
        );
        assert!(reason.contains("Start a new child run"), "{reason}");
    }

    // Given: every wake and every settlement
    // When: the entry is checked
    // Then: the user's wake or the parent's send with the `ToolsApplied` safe point is admitted
    //       as proven; the parent's send alone is also admitted, as unproven, with nothing proven
    //       or `BeforeModelRequest`; anyone else is refused for the source, and everything else
    //       as unproven
    #[test]
    fn only_a_parent_send_is_admitted_without_the_applied_batch_proven() {
        use CheckpointBoundary::{
            BeforeModelRequest, Idle, Terminal, ToolsApplied, ToolsWaiting, TurnEnd,
        };
        let settlements = [
            Settlement::Settled(ToolsApplied),
            Settlement::Settled(BeforeModelRequest),
            Settlement::Settled(ToolsWaiting),
            Settlement::Settled(TurnEnd),
            Settlement::Settled(Terminal),
            Settlement::Settled(Idle),
            Settlement::Unproven,
        ];
        for settlement in settlements {
            assert_eq!(
                check_entry(Wake::Other, settlement),
                Err(EntryRefusal::Source)
            );
            let (human, parent) = match settlement {
                Settlement::Settled(ToolsApplied) => {
                    (Ok(StopPoint::ToolsApplied), Ok(StopPoint::ToolsApplied))
                }
                Settlement::Unproven | Settlement::Settled(BeforeModelRequest) => {
                    (Err(EntryRefusal::Unproven), Ok(StopPoint::Unknown))
                }
                Settlement::Settled(ToolsWaiting | TurnEnd | Terminal | Idle) => {
                    (Err(EntryRefusal::Unproven), Err(EntryRefusal::Unproven))
                }
            };
            assert_eq!(check_entry(Wake::Human, settlement), human);
            assert_eq!(check_entry(Wake::ParentSend, settlement), parent);
        }
    }
}
