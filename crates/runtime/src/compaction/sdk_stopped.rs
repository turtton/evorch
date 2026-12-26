//! The completion of a Claude Agent SDK summary boundary that stopped the run's session and was
//! never committed (a stage that stopped the old session, then could not start the session that
//! was to take the run over).
//!
//! The provider's records say such a boundary exists (see `stopped_boundary`); the host's own
//! checkpoints say whether it committed. A boundary that was not committed is completed by
//! running the same compaction again: the host rebuilds the same cut and projection, the provider
//! stages them again under the identity of the stopped session, and the checkpoint is committed
//! only if the request that follows is still the one the new session was started for. Nothing
//! else may replace the run's history or send the run's next request in the meantime.

use std::sync::Arc;

use event_bus::CompactionReason;
use providers::provider::claude_agent_sdk::{StoppedBoundary, UnsentError};
use providers::{ContentBlock, Role};

use super::policy::{CompactionLoopState, SdkRecoveryExpectation};
use crate::agent_loop::LoopState;
use crate::{AgentModel, SdkFirstRequest};

/// What the provider's records say of a run's stopped boundary.
pub(crate) type Record = Result<Option<StoppedBoundary>, UnsentError>;

/// How a run stands against its stopped boundary, from the records and the host's checkpoints.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// No unfinished boundary, or one the host committed (the run's next request completes it).
    Clear,
    /// The boundary stopped the session and the host did not commit it: it is completed first.
    Recover(StoppedBoundary),
    /// The boundary cannot be completed: the run goes no further, with this reason.
    Stop(String),
}

#[cfg(test)]
pub(crate) type RecordReader = Box<dyn Fn(&str) -> Record>;

#[cfg(test)]
thread_local! {
    pub(crate) static RECORD: std::cell::RefCell<Option<RecordReader>> =
        const { std::cell::RefCell::new(None) };
}

/// The provider's record of `run`'s stopped boundary.
pub(crate) fn record(run: &str) -> Record {
    #[cfg(test)]
    if let Some(answer) = RECORD.with(|record| record.borrow().as_ref().map(|read| read(run))) {
        return answer;
    }
    providers::provider::claude_agent_sdk::stopped_boundary(run)
}

fn stopped_sentence(run: &str, held: &StoppedBoundary) -> String {
    format!(
        "{run} cannot go on: the summary boundary {} (checkpoint {}) stopped its Claude Agent SDK session, and no new session took the run over before the host committed the checkpoint (see the CompactionFailed diagnostic).",
        held.boundary_id, held.checkpoint
    )
}

/// The reason a run with a stopped boundary goes no further by an ordinary request: its records
/// are left as they are, and continuing the run without a new message completes the same
/// boundary.
pub(crate) fn held_message(run: &str, held: &StoppedBoundary) -> String {
    format!(
        "{} The run's history and session record are unchanged and no tool was run again; continue the run without a new message to complete the same boundary (a new message is refused until then).",
        stopped_sentence(run, held)
    )
}

/// The reason a new message to a run with a stopped boundary is refused: nothing of it is saved
/// (not the history, the receipt or the model selection), because the boundary completes only
/// from the history it stopped on.
pub(crate) fn input_refused_message(run: &str, held: &StoppedBoundary) -> String {
    format!(
        "{} The new message was not accepted and nothing was saved: the run's history, its input receipts and its model selection are unchanged, and no tool was run again. Continue the run without a new message to complete the same boundary, then send the message.",
        stopped_sentence(run, held)
    )
}

/// Classifies `record` against the host's checkpoints (`committed` says whether the host holds a
/// checkpoint of that ID).
pub(crate) fn classify(run: &str, record: &Record, committed: impl Fn(&str) -> bool) -> Class {
    match record {
        Ok(None) => Class::Clear,
        Ok(Some(held)) => match &held.refusal {
            Some(refusal) => Class::Stop(format!(
                "{} The boundary cannot be completed ({refusal}); nothing was sent and the records are left as they are.",
                stopped_sentence(run, held)
            )),
            None if committed(&held.checkpoint) => Class::Clear,
            None => Class::Recover(held.clone()),
        },
        // The mark of a finished run's continuation is readable and says what can be done.
        Err(error @ UnsentError::FinishedUnsettled { .. }) => Class::Stop(error.to_string()),
        Err(error) => Class::Stop(format!(
            "{run} cannot go on: the record of its stopped Claude Agent SDK summary boundary cannot be read ({error}); nothing was sent and the records are left as they are."
        )),
    }
}

/// Why a finished run's started continuation can never be redone, when it cannot: the run has a
/// checkpoint (`compacted`) and no answer at all (`unanswered`), which the first-request gate
/// refuses, so the promise of a redo that its mark's own refusal makes would not hold.
pub(crate) fn never_redone(
    run: &str,
    record: &Record,
    compacted: bool,
    unanswered: impl FnOnce() -> bool,
) -> Option<&'static str> {
    (matches!(record, Err(UnsentError::FinishedUnsettled { .. }))
        && compacted
        && matches!(
            providers::provider::claude_agent_sdk::staged_of(run),
            Ok(Some(staged)) if !staged.redone
        )
        && unanswered())
    .then_some(crate::sdk_finished::UNANSWERED_NOT_REDONE)
}

/// How the run of `state` stands against its stopped boundary, from its own records, history and
/// checkpoints.
pub(crate) fn standing(state: &LoopState) -> Class {
    let run = state.task.run_id.to_string();
    let held = record(&run);
    let compacted = !state.context.checkpoints().is_empty();
    let unanswered = || crate::restore::holds_no_answer(&state.context.messages);
    if let Some(reason) = never_redone(&run, &held, compacted, unanswered) {
        return Class::Stop(reason.into());
    }
    classify(&run, &held, |id| committed(state, id))
}

/// The reason an ordinary request of the run must not be made, with the run's own records and
/// checkpoints: its boundary is to be completed first, or cannot be.
pub(crate) fn stopping_reason(state: &LoopState) -> Option<String> {
    let run = state.task.run_id.to_string();
    match standing(state) {
        Class::Clear => None,
        Class::Recover(held) => Some(held_message(&run, &held)),
        Class::Stop(reason) => Some(reason),
    }
}

pub(crate) fn committed(state: &LoopState, checkpoint: &str) -> bool {
    state
        .context
        .checkpoints()
        .iter()
        .any(|existing| existing.id == checkpoint)
}

/// What the completion of a stopped boundary proved before it began: the first request that
/// follows it and the configuration it was proved under (the model that holds it).
pub(crate) struct Recovered {
    pub first: SdkFirstRequest,
    pub generation: Arc<dyn AgentModel>,
}

/// How one attempt at completing a stopped boundary ended.
pub(crate) enum Recovery {
    /// The boundary is complete: committed, and the new session took the run over.
    Recovered(Box<Recovered>),
    /// The checkpoint is committed but the new session could not take the run over: the run's
    /// next request completes the boundary as for any committed one.
    Committed(Box<Recovered>),
    /// A tool input that must not be kept stopped the run (it is already finished).
    Secret,
    /// Nothing was committed and the run goes no further, with this reason.
    Stopped(String),
}

/// The refusal of a recovery attempt that ended without a commit, as the run's end reason.
fn before_commit(run: &str, held: &StoppedBoundary, safe: &str) -> String {
    format!(
        "{run} cannot go on: the summary boundary {} (checkpoint {}) that stopped its Claude Agent SDK session could not be completed ({safe}). Nothing was committed: the run's history and session record are unchanged and no tool was run again; continue the run without a new message to try the same boundary again.",
        held.boundary_id, held.checkpoint
    )
}

fn prefix(run: &str, held: &StoppedBoundary) -> String {
    format!(
        "{run} cannot go on: the summary boundary {} (checkpoint {})",
        held.boundary_id, held.checkpoint
    )
}

/// The refusal of a stopped boundary whose saved history cannot be completed with the input
/// that was saved after it. Unlike [`before_commit`], trying again does not help: the saved
/// input stays in the history.
fn tail_refused(run: &str, held: &StoppedBoundary, why: &str) -> String {
    format!(
        "{} cannot be completed with the input saved after it ({why}). Nothing was committed: the run's history and session record are unchanged and no tool was run again. Continuing the run, with or without a new message, does not change this; the saved input stays in the run's history.",
        prefix(run, held)
    )
}

/// Where input saved after the stopped boundary begins, when the boundary is to be rebuilt
/// without it: the raw index of its first message. `cut` is the number of non-System messages
/// the boundary stopped on.
///
/// `Ok(None)`: nothing follows the boundary, or only tool results (the existing path, which
/// this does not touch). `Err`: the boundary cannot be completed with what follows it, with why.
/// Only index and shape are read here, so nothing can panic on a history that does not fit.
pub(crate) fn tail_of(
    context: &crate::AgentContext,
    cut: usize,
) -> Result<Option<usize>, &'static str> {
    let visible = context.visible_indexed();
    let non_system = |message: &providers::Message| message.role != Role::System;
    let count = visible
        .iter()
        .filter(|(_, message)| non_system(message))
        .count();
    if count < cut {
        return Err("the history is shorter than the one the boundary stopped on");
    }
    if count == cut {
        return Ok(None);
    }
    let Some(position) = visible
        .iter()
        .enumerate()
        .filter(|(_, (_, message))| non_system(message))
        .nth(cut)
        .map(|(position, _)| position)
    else {
        return Err("the history is shorter than the one the boundary stopped on");
    };
    let results_only = |message: &providers::Message| {
        message.role == Role::User
            && !message.content.is_empty()
            && message
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::ToolResult { .. }))
    };
    if visible[position..]
        .iter()
        .filter(|(_, message)| non_system(message))
        .all(|(_, message)| results_only(message))
    {
        return Ok(None);
    }
    let start = visible[position].0;
    // The cut must be a position of the raw history the boundary can continue from: not a
    // summary, a drawn column or a message a replay scope dropped.
    let continues = context.messages.get(start..).is_some_and(|raw| {
        raw.len() == visible.len() - position
            && visible[position..]
                .iter()
                .zip(raw)
                .enumerate()
                .all(|(offset, ((index, shown), raw))| *index == start + offset && shown == raw)
    }) && context
        .latest_checkpoint()
        .is_none_or(|checkpoint| start >= checkpoint.range.1);
    if !continues {
        return Err("the history does not continue the boundary's at the position it records");
    }
    // Only what the SDK delivers as a user input: text and images. Anything else would be
    // committed and then refused by the new session.
    let plain = context.messages[start..]
        .iter()
        .filter(|message| non_system(message))
        .all(|message| {
            message.role == Role::User
                && message.content.iter().all(|block| {
                    matches!(
                        block,
                        ContentBlock::Text { .. } | ContentBlock::Image { .. }
                    )
                })
        });
    if !plain {
        return Err(
            "the input saved after it is not user input alone (tool results, model output or other blocks are mixed in)",
        );
    }
    if let Some(first) = super::open_batch_index(context)
        && super::sdk_result_section::match_batch(&context.messages[..start], first).is_err()
    {
        return Err("a tool batch it waited on had no complete results before it");
    }
    Ok(Some(start))
}

fn destination_message(run: &str, held: &StoppedBoundary, cause: &str) -> String {
    format!(
        "{} stopped its Claude Agent SDK session and can be completed only there, but the run's next request {cause}. The run's history and session record are unchanged and nothing was sent; select the Claude Agent SDK model and continue the run without a new message to complete the boundary.",
        prefix(run, held)
    )
}

fn selection_message(run: &str, held: &StoppedBoundary, why: &str) -> String {
    format!(
        "{} stopped its Claude Agent SDK session, and the model selection changed since then to one that is not proven to be that session's ({why}). The run's history and session record are unchanged and nothing was sent; select the model the run was on and continue the run without a new message.",
        prefix(run, held)
    )
}

/// The invocation of the run's next Agent request as the completion of a stopped boundary reads
/// it: a model selection that has not produced a request yet is not a destination of the system
/// instructions (see [`returns_to_stopped_member`] for how it is told apart from the session's).
pub(crate) fn recovery_invocation(state: &LoopState) -> crate::AgentInvocationContext {
    crate::AgentInvocationContext {
        model_system_destination: state
            .context
            .model_system
            .as_ref()
            .map(crate::FrozenModelSystem::destination),
        ..super::agent_invocation(state)
    }
}

fn address(model: &Arc<dyn AgentModel>) -> usize {
    Arc::as_ptr(model).cast::<()>() as usize
}

fn generation_model(state: &LoopState) -> Arc<dyn AgentModel> {
    state
        .shared
        .model
        .invocation_snapshot()
        .unwrap_or_else(|| Arc::clone(&state.shared.model))
}

/// The address of the model that holds the run's configuration now. The model that proved the
/// request is held for the whole attempt, so a replaced configuration has another address.
pub(crate) fn generation_of(state: &LoopState) -> usize {
    address(&generation_model(state))
}

/// The request that follows the boundary, as the run's records say it now.
pub(crate) async fn recompute(state: &LoopState) -> Result<Option<SdkFirstRequest>, ()> {
    let invocation = recovery_invocation(state);
    state
        .shared
        .model
        .sdk_recovery_request(
            &invocation,
            state.run_role(),
            &state.context.visible_messages(),
            &state.tool_specs,
            &state.context.responses_replay,
        )
        .await
        .map_err(|_| ())
}

/// What changed between the proof of a stopped boundary's request and the moment its checkpoint
/// would be committed: the request the candidate session was started for, the request as the
/// records say it now, and the configuration.
pub(crate) fn boundary_drift(
    expected: &SdkRecoveryExpectation,
    prepared: Option<&SdkFirstRequest>,
    recomputed: Result<Option<&SdkFirstRequest>, ()>,
    generation: usize,
) -> Vec<&'static str> {
    let mut found = Vec::new();
    if prepared != Some(&expected.first) {
        found.push("prepared request");
    }
    if recomputed != Ok(Some(&expected.first)) {
        found.push("request at commit");
    }
    if generation != expected.generation {
        found.push("configuration");
    }
    found
}

/// Whether a model selection not yet turned into a request is the member the stopped session
/// was started for: the same member (the one the run's system instructions were frozen for, or
/// else the member of its last request) and the same editing tool as that request, where the
/// request's own records give one. What the scope or a model switch would need is proved by the
/// request that was resolved (see `sdk_recovery_request`); the session's identity, by the
/// provider when the boundary is staged again.
pub(crate) fn returns_to_stopped_member(
    frozen: Option<&routing::MemberKey>,
    last: Option<(&routing::MemberKey, &config::EditToolConfig)>,
    proved: &SdkFirstRequest,
) -> Result<(), &'static str> {
    let Some(expected) = frozen.or(last.map(|(member, _)| member)) else {
        return Err("nothing records the member the stopped session was started for");
    };
    if proved.route.member_key() != *expected {
        return Err("the selected member is not the stopped session's");
    }
    if let Some((_, edit_tool)) = last
        && *edit_tool != proved.edit_tool
    {
        return Err("the editing tool differs from the stopped session's");
    }
    Ok(())
}

/// Completes the stopped boundary `held` of the run: the same compaction, under the proofs
/// above, with nothing held back that was approved when the boundary began.
pub(crate) async fn recover(state: &mut LoopState, held: &StoppedBoundary) -> Recovery {
    let run = state.task.run_id.to_string();
    let generation = generation_model(state);
    let invocation = recovery_invocation(state);
    let visible = state.context.visible_messages();
    let proved = generation
        .sdk_recovery_request(
            &invocation,
            state.run_role(),
            &visible,
            &state.tool_specs,
            &state.context.responses_replay,
        )
        .await;
    let first = match proved {
        Ok(Some(first)) => first,
        Ok(None) => {
            return Recovery::Stopped(destination_message(
                &run,
                held,
                "does not go to the Claude Agent SDK",
            ));
        }
        Err(error) => {
            return Recovery::Stopped(destination_message(
                &run,
                held,
                &format!(
                    "cannot be served there ({})",
                    sentence_of(&error.to_string())
                ),
            ));
        }
    };
    if state
        .input_selection_transition
        .as_ref()
        .is_some_and(|transition| !transition.prepared)
    {
        let frozen = state
            .context
            .model_system
            .as_ref()
            .map(crate::FrozenModelSystem::destination);
        let last = state
            .last_provider_input
            .as_ref()
            .map(|input| (input.member_key(), input.edit_tool));
        if let Err(why) = returns_to_stopped_member(
            frozen.as_ref(),
            last.as_ref().map(|(member, edit)| (member, edit)),
            &first,
        ) {
            return Recovery::Stopped(selection_message(&run, held, why));
        }
    }
    let tail = match tail_of(&state.context, held.cut) {
        Ok(tail) => tail,
        Err(why) => return Recovery::Stopped(tail_refused(&run, held, why)),
    };
    state.compaction.sdk_recovery = Some(SdkRecoveryExpectation {
        first: first.clone(),
        generation: address(&generation),
        tail,
    });
    let result = super::compact_now(state, CompactionReason::Automatic).await;
    state.compaction.sdk_recovery = None;
    let recovered = Recovered { first, generation };
    match result {
        Err(super::CompactionError::StoppedTail(why)) => {
            Recovery::Stopped(tail_refused(&run, held, &why))
        }
        Ok(_) => Recovery::Recovered(Box::new(recovered)),
        Err(error) if error.is_tool_input_secret() => Recovery::Secret,
        Err(_) if committed(state, &held.checkpoint) => Recovery::Committed(Box::new(recovered)),
        Err(error) => Recovery::Stopped(before_commit(
            &run,
            held,
            &super::diagnostics::safe_description(&error),
        )),
    }
}

/// The text of an error up to its first line and a bounded length, for a reason shown to the user.
fn sentence_of(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
}

/// Reads the outcome of [`recover`] for the loop. A completed or committed boundary holds every
/// other compaction until the request that starts from its checkpoint (B) is answered, whether
/// or not a tool batch is open: the new session holds nothing, and B carries what it has not seen.
///
/// # Errors
/// The attempt that did not end in a boundary the run goes on from: handed back as it was.
pub(crate) fn take_recovered(
    outcome: Recovery,
    compaction: &mut CompactionLoopState,
) -> Result<Recovered, Recovery> {
    match outcome {
        Recovery::Recovered(recovered) | Recovery::Committed(recovered) => {
            compaction.restart_b_pending = true;
            Ok(*recovered)
        }
        other @ (Recovery::Secret | Recovery::Stopped(_)) => Err(other),
    }
}

#[cfg(test)]
mod tests;
