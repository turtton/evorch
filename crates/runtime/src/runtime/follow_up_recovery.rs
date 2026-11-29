//! The old pending IDs are a cut, not a recipe for replaying the input ledger.
use super::{PreparedRunCandidate, RuntimeError, user_inbox::UserInput};
use crate::quiesce::{DurableInput, ResumeIntent};
use std::collections::{BTreeMap, BTreeSet};
use storage::{Database, HostInputProvenance, HostInputStatus, RunContextRecord, StorageError};

fn mismatch() -> StorageError {
    StorageError::Serialization("restart pending follow-up evidence mismatch".into())
}

pub(super) fn accepted<'a>(
    db: &Database,
    intent: &'a ResumeIntent,
    root: &str,
    snapshot: Option<&RunContextRecord>,
) -> Result<Vec<&'a DurableInput>, StorageError> {
    let human: Vec<_> = intent
        .inputs
        .iter()
        .filter(|input| {
            input.trusted_user
                && intent
                    .initial_input
                    .as_ref()
                    .is_none_or(|initial| initial.id != input.id)
        })
        .collect();
    if human.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = human.iter().map(|input| input.id.clone()).collect();
    if ids.iter().any(String::is_empty) || ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
        return Err(mismatch());
    }
    let receipts: BTreeMap<_, _> = db
        .host_input_receipts(&ids)?
        .into_iter()
        .map(|receipt| (receipt.prompt_id.clone(), receipt))
        .collect();
    let delivered: BTreeSet<String> = snapshot
        .map(|row| serde_json::from_str(&row.host_inputs_json).map_err(|_| mismatch()))
        .transpose()?
        .unwrap_or_default();
    let run = intent.run_id.to_string();
    let mut pending = Vec::new();
    for input in human {
        let receipt = receipts.get(&input.id).ok_or_else(mismatch)?;
        if receipt.run_id != run
            || receipt.root_run_id != root
            || receipt.provenance != HostInputProvenance::User
        {
            return Err(mismatch());
        }
        if receipt.status != HostInputStatus::Accepted {
            continue;
        }
        if snapshot.is_none() || delivered.contains(&input.id) {
            return Err(mismatch());
        }
        pending.push(input);
    }
    Ok(pending)
}

pub(super) fn matches(cut: &[String], inputs: &[&DurableInput]) -> bool {
    cut.iter()
        .map(String::as_str)
        .eq(inputs.iter().map(|i| i.id.as_str()))
}

/// The candidate and receiver are unpublished. Reserve all slots first and
/// commit neither a second host receipt nor a new submission.
pub(super) fn stage(
    candidate: &PreparedRunCandidate,
    inputs: Vec<&DurableInput>,
) -> Result<(), RuntimeError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let permits = candidate
        .entry
        .inbox_tx
        .try_reserve_many(inputs.len())
        .map_err(|_| crate::quiesce::runtime::error("successor inbox has insufficient capacity"))?;
    for (input, permit) in inputs.into_iter().zip(permits) {
        candidate.entry.user_inbox.enqueue(Some(&input.id), |seq| {
            let queued: UserInput = (
                input.text.clone(),
                input.trusted_user,
                Some(input.id.clone()),
                seq,
                input.model_preference_update.clone(),
            );
            permit.send(queued);
            Ok::<(), RuntimeError>(())
        })?;
    }
    Ok(())
}
