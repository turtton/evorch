//! The continuation of a run that had finished (Done, Error or Stopped) after the Claude Agent
//! SDK backend answered it, when its user sends it a message (ADR 0048, host summary boundary
//! of a finished run).
//!
//! The run holds no SDK session: it ended with the run. What continues it is one host summary
//! that starts a new session, and what keeps the run from being started any other way, or
//! summarized twice, while that is under way is a durable mark in the run's `intent.json` (see
//! [`super::intent::FinishedMark`]). This module is the runtime's side of the mark: it writes
//! the pending mark when the host accepts the input, and reads it back, and nothing else. The
//! stage of the boundary (the stop judgement, the staged mark, its removal when the new session
//! takes the run over) is the provider's own, in `client` and `hub`.

use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use super::{
    hub,
    intent::{FinishedMark, FinishedStage, Intent},
    store::RunDir,
};

/// What the host accepted from the user for a finished run: the host's ID of the prompt, the
/// place (messages before it, System excluded) the input takes in the run's history and the
/// digest of its text. The mark carries no text: the input stays in the host's own record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedInput {
    pub prompt_id: String,
    pub position: usize,
    pub text_digest: String,
}

impl AcceptedInput {
    /// The digest a text is recorded and compared by.
    #[must_use]
    pub fn digest_of(text: &str) -> String {
        let digest = sha2::Sha256::digest(text.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// A pending mark, as the host reads it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingView {
    pub input: AcceptedInput,
    /// The number of the stop refusal the continuation was last refused with.
    pub refusal: Option<u64>,
    /// The host could not prove the run's last request was settled.
    pub unknown: bool,
    /// The last point (messages, System excluded) the host proved a turn complete.
    pub completed: Option<usize>,
}

/// What the provider knows about whether the run's last SDK request was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastRequest {
    Settled,
    Unsettled,
    /// Nothing is recorded about it: only the host's own proof of a completed turn can say.
    NoEvidence,
}

/// The evidence of the run's last request. This build keeps none: the host's proof of a
/// completed turn is the only evidence there is.
#[must_use]
pub const fn last_request_evidence(_run_id: &str) -> LastRequest {
    LastRequest::NoEvidence
}

fn run_dir_of(run_id: &str) -> Result<RunDir, String> {
    hub::host_services()
        .map(|host| host.run_dir(run_id))
        .ok_or_else(|| {
            "the core has not installed its process ledger and session directory".to_owned()
        })
}

/// The mark of `run_id` when it is a pending one of this very run and the run holds no session
/// record: one that can be taken up again by the same run.
fn pending_in(dir: &RunDir, run_id: &str) -> Result<Option<Intent>, String> {
    match dir.read() {
        Ok(None) => {}
        Ok(Some(_)) => return Err("the run holds a session record".to_owned()),
        Err(refusal) => return Err(refusal.to_string()),
    }
    let intent = match dir.read_intent_raw() {
        Ok(Some(intent)) => intent,
        Ok(None) => return Ok(None),
        Err(refusal) => return Err(refusal.to_string()),
    };
    let pending = intent.run_id == run_id
        && intent
            .finished
            .as_ref()
            .is_some_and(|mark| mark.stage == FinishedStage::Pending);
    if !pending {
        return Err(
            "the run holds a boundary record that is not a pending continuation of its own"
                .to_owned(),
        );
    }
    Ok(Some(intent))
}

/// The pending mark of `run_id`, if the run holds one of its own and nothing else (no staged
/// mark, no other boundary record, no session record). `Ok(None)` when it holds no record at
/// all. Nothing is changed.
///
/// # Errors
/// What the record is, when it is anything else or cannot be read.
pub fn pending_of(run_id: &str) -> Result<Option<PendingView>, String> {
    let dir = run_dir_of(run_id)?;
    Ok(pending_in(&dir, run_id)?.and_then(|intent| {
        intent.finished.map(|mark| PendingView {
            input: mark.input,
            refusal: mark.refusal,
            unknown: mark.unknown,
            completed: mark.completed,
        })
    }))
}

/// Records, durably and before the host writes anything for the input, that `input` was
/// accepted for the finished run `run_id`. A pending mark of the run is taken up again: the
/// input replaces its input, the proof of completion it holds is kept, and its refusal is not
/// (it was the refusal of the earlier input).
///
/// # Errors
/// The run holds a staged mark or any other boundary record, a session record, or the record
/// cannot be read or saved. Nothing was recorded then.
pub fn accept_input(
    run_id: &str,
    input: AcceptedInput,
    unknown: bool,
    completed: Option<usize>,
) -> Result<(), String> {
    let dir = run_dir_of(run_id)?;
    let completed = match pending_in(&dir, run_id)? {
        Some(held) => held.finished.and_then(|mark| mark.completed).or(completed),
        None => completed,
    };
    let intent = Intent::finished_pending(
        run_id,
        FinishedMark {
            stage: FinishedStage::Pending,
            input,
            refusal: None,
            unknown,
            completed,
        },
    );
    dir.write_intent(&intent)
        .map_err(|refusal| refusal.to_string())
}

/// Writes a finished-run mark as given, with no check of what the run holds. Tests only.
///
/// # Errors
/// The mark could not be saved.
#[cfg(feature = "live-test-endpoints")]
pub fn write_finished_mark_for_tests(
    run_id: &str,
    staged: Option<(&str, &str)>,
    input: AcceptedInput,
) -> Result<(), String> {
    use super::intent::IntentKey;
    let dir = run_dir_of(run_id)?;
    let mark = FinishedMark {
        stage: FinishedStage::Pending,
        input,
        refusal: None,
        unknown: false,
        completed: None,
    };
    let pending = Intent::finished_pending(run_id, mark);
    let intent = match staged {
        None => pending,
        Some((boundary_id, checkpoint)) => {
            let key = IntentKey {
                checkpoint: checkpoint.to_owned(),
                cut: 1,
                before_digest: "before".to_owned(),
                after_len: 1,
                after_digest: "after".to_owned(),
            };
            pending
                .finished_staged(boundary_id, key)
                .ok_or_else(|| "no mark".to_owned())?
        }
    };
    dir.write_intent(&intent)
        .map_err(|refusal| refusal.to_string())
}

#[cfg(test)]
mod tests;
