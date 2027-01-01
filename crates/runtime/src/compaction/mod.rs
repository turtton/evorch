pub(crate) mod cut;
pub(crate) mod diagnostics;
pub(crate) mod estimator;
pub(crate) mod idle;
pub(crate) mod policy;
pub(crate) mod progress;
pub(crate) mod sdk_after_batch;
pub(crate) mod sdk_projection;
pub(crate) mod sdk_result_correspondence;
pub(crate) mod sdk_result_section;
pub(crate) mod sdk_stopped;
pub(crate) mod summary;

#[cfg(test)]
mod window_tests;

/// Estimated tokens of a provider-side compaction request: instructions, the compacted
/// history and the tool definitions it carries.
pub(crate) fn official_request_tokens(
    instructions: &[Message],
    compacted: &[Message],
    tools: &[providers::ToolSpec],
) -> u64 {
    let history: Vec<_> = instructions.iter().chain(compacted).cloned().collect();
    estimator::estimate_request(&history, tools, None, None)
}

use std::sync::atomic::Ordering;

use event_bus::event::diagnostic_codes;
use event_bus::{CompactionEvent, CompactionReason, DiagnosticEvent, DiagnosticSeverity, Event};
use providers::{ContentBlock, Message, Role};

use crate::RuntimeError;
use crate::agent_loop::LoopState;
use crate::context::CompactionCheckpoint;
use crate::tool_input_secret::{Boundary, check_messages};

pub(crate) use self::cut::BoundaryMode;
use self::cut::{CutBoundary, select_cut};
use self::estimator::estimate_tokens;
use self::policy::{
    GuardDecision, SummarizerKindSel, ThresholdDecision, guard_decision, threshold_decision,
};
use self::sdk_projection::{first_user_index, is_plain_user};
use self::summary::{
    ModelSummarizer, StructuralSummarizer, Summarizer, SummaryInput, enforce_max_bytes,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionOutcome {
    pub(crate) estimated_tokens_before: u64,
    pub(crate) estimated_tokens_after: u64,
    pub(crate) compacted_range: (usize, usize),
    pub(crate) checkpoint_id: String,
    pub(crate) summary: String,
    pub(crate) still_above_threshold: bool,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub(crate) enum CompactionError {
    #[error("compaction has no safe message range to replace")]
    NothingToCompact,
    #[error("compaction cooldown is active")]
    Cooldown,
    #[error("compaction budget for this run is exhausted")]
    BudgetExhausted,
    #[error("compaction already completed at the current turn boundary")]
    AlreadyThisBoundary,
    #[error("compaction is already in flight")]
    InFlight,
    #[error("compaction is disabled")]
    Disabled,
    #[error("context usage is below the automatic compaction threshold")]
    TooSmall,
    #[error("compaction summary failed: {0}")]
    SummarizeFailed(String),
    #[error("cannot prepare durable context boundary: {0}")]
    PrepareFailed(String),
    #[error("cannot prepare durable context boundary: {0}")]
    SdkBoundary(#[from] providers::sdk_boundary::BoundaryError),
    #[error("cannot prepare durable context boundary: {0}")]
    UnsentBoundary(#[from] providers::provider::claude_agent_sdk::UnsentError),
    #[error("the input saved after the stopped boundary cannot follow it: {0}")]
    StoppedTail(String),
    #[error("idle compaction was cancelled before it committed")]
    Interrupted,
    /// The continuation of a finished run is refused: the complete reason, as the user is told.
    #[error("{0}")]
    Finished(String),
    /// The non-human recovery allowance is used up: the complete reason, as the user is told.
    #[error("{0}")]
    UnattendedSpent(String),
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
}

/// The raw index of the assistant message of the tool batch the SDK session of a run waits on:
/// the last assistant step of what the model was shown called tools. The batch's results may
/// all be in the history, some of them, or none (an agent's `compact` call is one of the calls
/// of the batch and returns after its own compaction), and the session has been given none of
/// them.
fn open_batch_index(context: &crate::AgentContext) -> Option<usize> {
    context
        .visible_indexed()
        .into_iter()
        .rfind(|(_, message)| message.role == Role::Assistant)
        .filter(|(_, message)| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        })
        .map(|(index, _)| index)
}

impl CompactionError {
    pub(crate) fn is_tool_input_secret(&self) -> bool {
        matches!(
            self,
            Self::Runtime(RuntimeError::ToolInputSecretDetected { .. })
        )
    }
}

/// Speed and Daybreak of the next request's member. The identity string of
/// [`selected_model`] carries neither, so a summary or compaction sent to that member asks
/// for them: the switch destination first, then an interactive override, then the pin.
pub(crate) fn selected_attributes(
    state: &LoopState,
    member: Option<&routing::MemberKey>,
) -> config::ModelAttributes {
    if let Some(member) = member {
        return member.attributes;
    }
    if state.task.config.review_basis.is_none()
        && let Some(preference) = state.channels.model_preference_rx.borrow().clone()
    {
        return config::ModelAttributes::new(preference.speed, preference.daybreak);
    }
    state.shared.model.selected_attributes_for_invocation(
        &crate::AgentInvocationContext {
            run_id: state.caller_run_id().to_string(),
            category: state.task.config.category.clone(),
            review_basis: state.task.config.review_basis.clone(),
            ..Default::default()
        },
        state.run_role(),
    )
}

/// Resolve the identity of the next request, including an interactive override.
pub(crate) fn selected_model(state: &LoopState) -> String {
    let preference = if state.task.config.review_basis.is_none() {
        state.channels.model_preference_rx.borrow().clone()
    } else {
        None
    };
    if let Some(preference) = preference {
        let model = preference.model.or_else(|| {
            state
                .shared
                .model
                .available_profiles()
                .into_iter()
                .find(|profile| profile.name == preference.profile)
                .and_then(|profile| profile.default_model)
        });
        if let Some(model) = model {
            return format!("{}/{model}", preference.profile);
        }
    }
    state.shared.model.selected_model_for_invocation(
        &crate::AgentInvocationContext {
            run_id: state.caller_run_id().to_string(),
            category: state.task.config.category.clone(),
            review_basis: state.task.config.review_basis.clone(),
            ..Default::default()
        },
        state.run_role(),
    )
}

pub(crate) async fn compact_now(
    state: &mut LoopState,
    reason: CompactionReason,
) -> Result<CompactionOutcome, CompactionError> {
    let result = compact_now_with(state, reason, None).await;
    if let Err(error) = &result
        && error.is_tool_input_secret()
    {
        state.finish_error(error.to_string());
    }
    result
}

/// The idle compaction of a conversation waiting for input: the frozen request to
/// summarize from, and the fence an input uses to win against it.
pub(crate) struct IdleRun<'a> {
    pub(crate) snapshot: &'a crate::btw::BtwSnapshot,
    pub(crate) fence: std::sync::Arc<crate::idle_compaction::IdleFence>,
}

/// Compacts while the run waits for input. An input cancels the fence and the work is
/// dropped, up to the moment the commit takes the fence; the previous state is restored.
pub(crate) async fn compact_idle(
    state: &mut LoopState,
    reason: CompactionReason,
    idle: IdleRun<'_>,
) -> Result<CompactionOutcome, CompactionError> {
    compact_now_with(state, reason, Some(idle)).await
}

async fn compact_now_with(
    state: &mut LoopState,
    reason: CompactionReason,
    idle: Option<IdleRun<'_>>,
) -> Result<CompactionOutcome, CompactionError> {
    // The host summary of a run whose next request is actually served by the resident SDK
    // backend is made for the run's own compactions: a manual one, the automatic one (the
    // threshold and the hard-window retry) and an agent's, and for the idle compaction of a run
    // whose last request went to that backend (6b-I: the host's own summary, no model request,
    // whatever the idle summary of every other backend does). Model-switch compactions stay as
    // they were. A session the SDK holds open on a tool batch is stopped kill-first and the cut
    // ends before that batch, which the host draws once it is complete.
    let idle_toward_sdk = idle
        .as_ref()
        .is_some_and(|idle| idle.snapshot.origin().resident_sdk);
    let own_reason = idle.is_none()
        && matches!(
            reason,
            CompactionReason::Manual | CompactionReason::Automatic | CompactionReason::Agent
        );
    // The completion of a stopped boundary has its destination proved already (and read without
    // moving anything) by the caller: it is never asked again here.
    let sdk_summary = (own_reason || idle_toward_sdk)
        && (state.compaction.sdk_recovery.is_some() || sdk_summary_destination(state).await);
    if idle_toward_sdk && !sdk_summary {
        // The frozen request went to the SDK, so no summary model can take it over, and the
        // run's next request no longer goes there: nothing is replaced.
        return Err(CompactionError::PrepareFailed(
            "the run's next request is no longer routed to the SDK backend".into(),
        ));
    }
    let before = (
        state.compaction.sdk_projection,
        state.compaction.sdk_own_summary,
        state.compaction.sdk_open_batch,
    );
    state.compaction.sdk_projection |= sdk_summary;
    state.compaction.sdk_own_summary = sdk_summary;
    state.compaction.sdk_open_batch = (sdk_summary && !idle_toward_sdk)
        .then(|| open_batch_index(&state.context))
        .flatten();
    let result = compact_now_inner(state, reason, idle, sdk_summary, &[]).await;
    (
        state.compaction.sdk_projection,
        state.compaction.sdk_own_summary,
        state.compaction.sdk_open_batch,
    ) = before;
    result
}

/// The summary of a restarted run whose tool wait was sealed (ADR 0048 b2 5a): the run is
/// activated, its wait has ended and the host has recorded the original results, and the SDK
/// session that held the wait is gone. The history is replaced once by a checkpoint and a new
/// session takes the run over, on a boundary of the run's restart (`restart`: the restart that
/// found it and the seal), the checkpoint and nothing else. The holding-back rules of a
/// compaction do not apply: a restart is not the run's own compaction.
///
/// `None` when the run's next request is not served by the resident SDK backend: the seal
/// then describes nothing the host summarizes.
pub(crate) async fn compact_sealed_restart(
    state: &mut LoopState,
    restart: Vec<providers::sdk_boundary::BoundaryFact>,
) -> Result<Option<CompactionOutcome>, CompactionError> {
    if !sdk_summary_destination(state).await {
        return Ok(None);
    }
    compact_restart(state, restart).await.map(Some)
}

/// The summary of a restarted run whose saved SDK record cannot be resumed in place for the
/// reasons a restart's host summary replaces (ADR 0048 b2 3b, 5c-U): its transcript copy is truly
/// missing, another SDK, Claude Code or Node wrote it, it cannot be trusted (unreadable, a lost
/// tail, other content or other opaque blocks, for a record with nothing unfinished and one unsent
/// input; an extended copy stays refused), or (when `restart` also names the tool
/// batch the run stopped after) that finished batch never reached the session. The provider names
/// the finding before anything is prepared; every other judgement (a record that resumes, a
/// refusal, a record it cannot read) is left to the run's own request. The same one-shot summary as
/// a sealed wait follows, with the restart as its evidence: the compaction setting, cooldown and
/// per-run limits do not apply.
///
/// `None` when nothing is to be replaced.
pub(crate) async fn compact_restart_found(
    state: &mut LoopState,
    restart: Vec<providers::sdk_boundary::BoundaryFact>,
) -> Result<Option<CompactionOutcome>, CompactionError> {
    if !sdk_summary_destination(state).await {
        return Ok(None);
    }
    let before = state.context.visible_messages();
    let invocation = agent_invocation(state);
    let boundary = providers::sdk_boundary::SdkBoundary::new(
        state.sdk_boundary.reserve_id(),
        state.task.run_id.to_string(),
        restart.clone(),
    )?;
    let finding = state
        .shared
        .model
        .restart_summary_finding(crate::SdkBoundaryRequest {
            invocation: &invocation,
            role: state.run_role(),
            boundary: &boundary,
            before: &before,
            after: &before,
            tools: &state.tool_specs,
            open_batch: false,
            recovery: false,
        })
        .await
        .map_err(|refusal| CompactionError::PrepareFailed(refusal.0))?;
    if finding.is_none() {
        return Ok(None);
    }
    compact_restart(state, restart).await.map(Some)
}

/// Whether a restored run with no restart activation and nothing declared has a saved SDK record
/// that only a host summary can replace for its tool catalog, or for the completed batch named
/// beside the unactivated restore: asks the provider for its finding on `facts`. The question
/// is read-only and moves nothing: the route is resolved on a copy of the run's affinity
/// (`recovery: true`), so no route or backend is pinned and the summary destination is not
/// asked; whatever is pinned is pinned later, by the summary that follows a finding. An error or
/// `None` leaves the run to its own request.
pub(crate) async fn probe_unactivated_finding(
    state: &LoopState,
    facts: &[providers::sdk_boundary::BoundaryFact],
) -> Result<Option<providers::sdk_boundary::Finding>, CompactionError> {
    let before = state.context.visible_messages();
    let invocation = agent_invocation(state);
    let boundary = providers::sdk_boundary::SdkBoundary::new(
        uuid::Uuid::new_v4().to_string(),
        state.task.run_id.to_string(),
        facts.to_vec(),
    )?;
    state
        .shared
        .model
        .restart_summary_finding(crate::SdkBoundaryRequest {
            invocation: &invocation,
            role: state.run_role(),
            boundary: &boundary,
            before: &before,
            after: &before,
            tools: &state.tool_specs,
            open_batch: false,
            recovery: true,
        })
        .await
        .map_err(|refusal| CompactionError::PrepareFailed(refusal.0))
}

/// Waits for the resident place the summary's staging launches on, before anything is prepared
/// (ADR 0048, EX-1). The request slot goes back first. The wait has no time bound; it ends with a
/// place, a cancel, a quiesce that wants an acknowledgement (`ResidentWithdrawn`: nothing was
/// prepared, and the caller acknowledges at its safe point and asks again), or a clean stop that
/// retires the run (`clean_retired`, the run leaves without an error). Dropping the wait takes
/// the queue entry, the marker and an unused place with it. `None` when the run needs no place
/// from here.
async fn wait_for_restart_place(
    state: &mut LoopState,
) -> Result<Option<crate::RestartPlace>, CompactionError> {
    state.release_initial_provider_reservation();
    let call = crate::MainCall {
        resident_yield: Some(state.resident_yield()),
        ..crate::MainCall::default()
    };
    let invocation = agent_invocation(state);
    let model = std::sync::Arc::clone(&state.shared.model);
    let role = state.run_role();
    let tools = state.tool_specs.clone();
    let runtime = state.shared.runtime.clone();
    let mut cancel = state.channels.cancel_rx.clone();
    cancel.borrow_and_update();
    tokio::select! {
        biased;
        _ = preparation_interrupted(&mut cancel) => {
            Err(CompactionError::PrepareFailed("context preparation interrupted".into()))
        }
        () = crate::AgentRuntime::wait_clean_stop_retirement(runtime) => {
            state.clean_retired = true;
            Err(CompactionError::PrepareFailed("the run was retired by a clean stop".into()))
        }
        place = model.wait_for_restart_place(&invocation, role, &tools, &call) => {
            place.map_err(CompactionError::from)
        }
    }
}

async fn compact_restart(
    state: &mut LoopState,
    restart: Vec<providers::sdk_boundary::BoundaryFact>,
) -> Result<CompactionOutcome, CompactionError> {
    compact_restart_with(state, restart, None).await
}

/// The host summary that continues a finished SDK run in a new session (ADR 0048, host summary
/// boundary of a finished run): the history before the last point the host proved a turn
/// complete (or the latest checkpoint) is summarized, the input since then is carried in the
/// checkpoint, and the user input the run has not answered stays raw after it. The boundary is
/// the compaction and the finished-run fact beside it, and nothing else. The provider has judged
/// the old session's stop and holds the durable mark of the continuation; nothing is sent here
/// and no call is dispatched.
///
/// A destination that is no longer the SDK backend is an error: the run's accepted input would
/// stay marked, and a request elsewhere would not be the continuation that was accepted.
pub(crate) async fn compact_finished(
    state: &mut LoopState,
    plan: crate::sdk_finished::FinishedPlan,
) -> Result<CompactionOutcome, CompactionError> {
    if !sdk_summary_destination(state).await {
        return Err(CompactionError::PrepareFailed(
            "the run's next request is no longer routed to the SDK backend".into(),
        ));
    }
    let restart = vec![providers::sdk_boundary::BoundaryFact::Finished(
        providers::sdk_boundary::FinishedFact {
            phase: plan.phase,
            last_request_unknown: plan.unknown,
            redo: plan.redo.map(|redo| redo.evidence),
        },
    )];
    compact_restart_with(state, restart, Some(plan)).await
}

async fn compact_restart_with(
    state: &mut LoopState,
    restart: Vec<providers::sdk_boundary::BoundaryFact>,
    finished: Option<crate::sdk_finished::FinishedPlan>,
) -> Result<CompactionOutcome, CompactionError> {
    // Every summary of a restart or a finished run passes here, so this is where a second one
    // that neither its user nor a restart activation started is refused, before anything is
    // queued, staged or sent. An activation is bounded elsewhere (#2087).
    if state.sdk_unattended_boundary && !state.sdk_user_origin && !state.sdk_boundary.has_restart()
    {
        return Err(CompactionError::UnattendedSpent(
            crate::sdk_entry::unattended_refusal(
                &state.task.run_id.to_string(),
                crate::sdk_entry::UnattendedEntry::Loop {
                    child: state.task.parent.is_some(),
                },
            ),
        ));
    }
    state.restart_place = wait_for_restart_place(state).await?;
    // This attempt's facts alone decide the notice of its checkpoint.
    let unproven = restart.iter().any(|fact| {
        matches!(
            fact,
            providers::sdk_boundary::BoundaryFact::CompletedBatch {
                stopped_at: providers::sdk_boundary::StopPoint::Unknown,
                ..
            }
        )
    });
    let before = (
        state.compaction.sdk_projection,
        state.compaction.restart_summary,
        state.compaction.finished,
        state.compaction.batch_return_unknown,
    );
    state.compaction.sdk_projection = true;
    state.compaction.restart_summary = true;
    state.compaction.finished = finished;
    state.compaction.batch_return_unknown = unproven;
    let result = compact_now_inner(state, CompactionReason::Manual, None, true, &restart).await;
    // A place the staging did not use (the compaction ended first) goes back here.
    state.restart_place = None;
    (
        state.compaction.sdk_projection,
        state.compaction.restart_summary,
        state.compaction.finished,
        state.compaction.batch_return_unknown,
    ) = before;
    let outcome = result?;
    if unproven {
        // The new session has the run now: the provider's record keeps a second summary out.
        // Only the memory is cleared; the next snapshot that is saved leaves the mark out.
        state.sdk_batch_return_unknown = None;
    }
    state.compaction.restart_b_pending = true;
    Ok(outcome)
}

/// The invocation of the run's next Agent request, as the loop makes it.
fn agent_invocation(state: &LoopState) -> crate::AgentInvocationContext {
    crate::AgentInvocationContext {
        summary_stage: Default::default(),
        video_history: state.video.history(&state.context.messages),
        sdk_boundary: None,
        attempts: None,
        turn: Some(state.turn.clone()),
        category: state.task.config.category.clone(),
        review_basis: state.task.config.review_basis.clone(),
        run_id: state.task.run_id.to_string(),
        model_preference: state.channels.model_preference_rx.borrow().clone(),
        purpose: event_bus::RequestPurpose::Agent,
        model_system_destination: state.model_system_destination(),
        btw: None,
        cache_observation: None,
    }
}

async fn sdk_summary_destination(state: &LoopState) -> bool {
    state
        .shared
        .model
        .sdk_summary_destination(
            &agent_invocation(state),
            state.run_role(),
            &state.tool_specs,
        )
        .await
        .unwrap_or(false)
}

/// What a host summary may leave after the checkpoint: the session it starts holds nothing, so
/// everything the host sends it next is one ordinary user input.
fn only_user_input_after(context: &crate::AgentContext) -> Result<(), CompactionError> {
    let kept_raw = context
        .visible_messages()
        .iter()
        .filter(|message| message.role != Role::System)
        .any(|message| {
            message.role != Role::User
                || message.content.iter().any(|block| {
                    matches!(
                        block,
                        ContentBlock::ToolResult { .. }
                            | ContentBlock::ToolUse { .. }
                            | ContentBlock::Reasoning { .. }
                            | ContentBlock::Compaction { .. }
                    )
                })
        });
    if kept_raw {
        return Err(CompactionError::PrepareFailed(
            "the history kept after the checkpoint holds more than user input, which a new SDK session cannot be given".into(),
        ));
    }
    Ok(())
}

/// Starts the session that will take the run over, before the host commits the checkpoint. A
/// refusal changes nothing the run holds; a session that was stopped for it is the old one's
/// copy, which the run's record still names. `member` is the role-chain member the boundary
/// moves the run to, when a member switch is what requires the checkpoint.
async fn prepare_sdk_session(
    state: &mut LoopState,
    candidate: &crate::AgentContext,
    checkpoint: &str,
    invocation: &crate::AgentInvocationContext,
    member: Option<&str>,
    restart: &[providers::sdk_boundary::BoundaryFact],
) -> Result<(crate::PreparedSdkBoundary, String), CompactionError> {
    // Over an open tool batch the new session starts from the conversation without it: the
    // batch's results reach the session in B, drawn by the host once the batch is complete.
    let open = state.compaction.sdk_open_batch;
    let starts_from = open.map_or_else(
        || candidate.clone(),
        |first| candidate.truncated_before(first),
    );
    only_user_input_after(&starts_from)?;
    if state.interrupted().is_some() {
        return Err(CompactionError::PrepareFailed(
            "context preparation interrupted".into(),
        ));
    }
    let run = state.task.run_id.to_string();
    let id = state.sdk_boundary.reserve_id();
    let facts = restart
        .iter()
        .cloned()
        .chain(std::iter::once(
            providers::sdk_boundary::BoundaryFact::Compaction {
                checkpoint: checkpoint.to_owned(),
            },
        ))
        .chain(member.map(|to| providers::sdk_boundary::BoundaryFact::Member { to: to.to_owned() }))
        .collect();
    let boundary = providers::sdk_boundary::SdkBoundary::new(id.clone(), run, facts)?;
    let before = state.context.visible_messages();
    let after = starts_from.visible_messages();
    // The place a restart summary waited for launches its staging; any other boundary stages by
    // a single try, and a place it has no use for goes back here.
    let place = state
        .restart_place
        .take()
        .filter(|_| !restart.is_empty() && open.is_none());
    let request = crate::SdkBoundaryRequest {
        invocation,
        role: state.run_role(),
        boundary: &boundary,
        before: &before,
        after: &after,
        tools: &state.tool_specs,
        open_batch: open.is_some(),
        recovery: state.compaction.sdk_recovery.is_some(),
    };
    let prepared = match place {
        Some(place) => {
            state
                .shared
                .model
                .prepare_sdk_boundary_placed(request, place)
                .await
        }
        None => state.shared.model.prepare_sdk_boundary(request).await,
    }
    .map_err(|refusal| CompactionError::PrepareFailed(refusal.0))?
    .ok_or_else(|| {
        CompactionError::PrepareFailed(
            "the run's next request is no longer routed to the SDK backend".into(),
        )
    })?;
    Ok((prepared, id))
}

async fn compact_now_inner(
    state: &mut LoopState,
    reason: CompactionReason,
    idle: Option<IdleRun<'_>>,
    sdk_summary: bool,
    restart: &[providers::sdk_boundary::BoundaryFact],
) -> Result<CompactionOutcome, CompactionError> {
    state.release_initial_provider_reservation();
    let mut operation =
        progress::Operation::new(state.shared.bus.clone(), state.caller_run_id().to_string());
    let mut candidate = state.context.clone();
    // A redo over a committed checkpoint of the started boundary summarizes as if it were not
    // there; it is put back before the new one.
    let aborted = state
        .compaction
        .finished
        .and_then(|plan| plan.redo)
        .and_then(|redo| redo.aborted)
        .and_then(|index| candidate.set_aside_checkpoint(index));
    // The completion of a stopped boundary is built from the history it stopped on: input saved
    // after it is set aside here and put back once the checkpoint and projection are made.
    let tail_at = state
        .compaction
        .sdk_recovery
        .as_ref()
        .and_then(|expected| expected.tail);
    let held_tail = tail_at
        .filter(|start| *start <= candidate.messages.len())
        .map(|start| candidate.messages.split_off(start));
    let previous_compaction = state.compaction.clone();
    let mut events = Vec::new();
    let mut cancel = state.channels.cancel_rx.clone();
    cancel.borrow_and_update();
    let (snapshot, fence) = match idle {
        Some(IdleRun { snapshot, fence }) => (Some(snapshot), Some(fence)),
        None => (None, None),
    };
    let abort = async {
        match &fence {
            Some(fence) => fence.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let boundary_mode = match reason {
        CompactionReason::Automatic | CompactionReason::Manual | CompactionReason::Agent => {
            BoundaryMode::AllowToolRounds
        }
        CompactionReason::Idle { .. } | CompactionReason::ModelSwitch => BoundaryMode::UserOnly,
    };
    let result = tokio::select! {
        biased;
        _ = preparation_interrupted(&mut cancel) => Err(CompactionError::PrepareFailed("context preparation interrupted".into())),
        () = abort => Err(CompactionError::Interrupted),
        result = compact_candidate(state, &mut candidate, reason, boundary_mode, None, snapshot, &mut events, &mut operation) => result,
    };
    state.compaction.in_flight = false;
    state
        .channels
        .compaction_busy
        .store(false, Ordering::SeqCst);
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            if state.interrupted().is_some()
                || error.is_tool_input_secret()
                || matches!(
                    error,
                    CompactionError::PrepareFailed(_) | CompactionError::Interrupted
                )
            {
                state.compaction = previous_compaction;
            }
            if error == CompactionError::NothingToCompact
                && !matches!(reason, CompactionReason::Idle { .. })
            {
                // Automatic compaction is retried at every boundary while the context
                // stays above the threshold; report it once until a compaction commits.
                // An idle attempt is opportunistic and stays silent.
                if reason != CompactionReason::Automatic {
                    diagnostics::emit_nothing_to_compact(state, reason);
                } else if !state.compaction.nothing_to_compact_reported {
                    state.compaction.nothing_to_compact_reported = true;
                    diagnostics::emit_nothing_to_compact(state, reason);
                }
            }
            return Err(error);
        }
    };
    if let Some(checkpoint) = aborted {
        candidate.reinstate_before_latest(checkpoint);
    }
    if let Some(start) = tail_at {
        let refusal = match held_tail {
            Some(tail) if candidate.messages.len() == start => {
                candidate.messages.extend(tail);
                // The same check as the window check of the candidate itself, made with the
                // input that follows the boundary: the first request after it must fit.
                let tokens = estimate_tokens(&candidate.visible_messages())
                    .saturating_add(state.estimated_tool_tokens());
                let (window, _) = state.resolved_context_window();
                (tokens >= window).then(|| {
                    format!(
                        "with it the first request after the boundary does not fit the context window (about {tokens} tokens of {window})"
                    )
                })
            }
            _ => Some("the history changed while the boundary was prepared".to_owned()),
        };
        if let Some(why) = refusal {
            let error = CompactionError::StoppedTail(why);
            failure_diagnostic(state, reason, &error.to_string());
            state.compaction = previous_compaction;
            return Err(error);
        }
    }
    // The session that takes the run over is ready (and holds nothing) before the history is
    // replaced; the host's commit is the switch, and the session is adopted only after it.
    let staged = if sdk_summary {
        let invocation = agent_invocation(state);
        match prepare_sdk_session(
            state,
            &candidate,
            &result.checkpoint_id,
            &invocation,
            None,
            restart,
        )
        .await
        {
            Ok(staged) => Some(staged),
            Err(error) => {
                failure_diagnostic(state, reason, &error.to_string());
                state.compaction = previous_compaction;
                return Err(error);
            }
        }
    } else {
        None
    };
    if let (Some(expected), Some((prepared, _))) = (&state.compaction.sdk_recovery, &staged) {
        // The checkpoint of a stopped boundary is committed only if the request that follows it
        // is still the one the candidate session was started for: the preparation can take a
        // while, and the run's selection or configuration may have changed meanwhile.
        let expected = expected.clone();
        let recomputed = sdk_stopped::recompute(state).await;
        let drift = sdk_stopped::boundary_drift(
            &expected,
            prepared.first_request(),
            recomputed.as_ref().map(Option::as_ref).map_err(|_| ()),
            sdk_stopped::generation_of(state),
        );
        if !drift.is_empty() {
            drop(staged);
            let error = CompactionError::PrepareFailed(format!(
                "the request that follows the boundary changed while the boundary was prepared ({}); nothing was committed",
                drift.join(", ")
            ));
            failure_diagnostic(state, reason, &error.to_string());
            state.compaction = previous_compaction;
            return Err(error);
        }
    }
    if let Err(error) = install_prepared_context_with(
        state,
        candidate,
        true,
        fence.as_ref(),
        providers::cache_observation::CacheMarks::compaction(),
    ) {
        // The new session is released with `staged`: the host did not commit, so the old
        // session's record (and its copy, for a completed turn) is the run's and nothing was
        // replaced. The failure is shown, not only logged; an input that won the idle fence is
        // not a failure.
        if sdk_summary && error != CompactionError::Interrupted {
            failure_diagnostic(state, reason, &error.to_string());
        }
        state.compaction = previous_compaction;
        return Err(error);
    }
    let adopted =
        staged.map(|(prepared, boundary)| prepared.adopt(&boundary, &result.checkpoint_id));
    if committed_context(state, events).contains(&operation.id) {
        operation.committed();
    }
    if let Some(Err(refusal)) = adopted {
        let error = CompactionError::PrepareFailed(format!(
            "checkpoint {} is committed but the SDK session could not take the run over: {}",
            result.checkpoint_id, refusal.0
        ));
        failure_diagnostic(state, reason, &error.to_string());
        return Err(error);
    }
    if sdk_summary && (state.compaction.sdk_open_batch.is_some() || fence.is_some()) {
        // B carries what is not complete yet (a batch's results) or what has not arrived yet (an
        // idle checkpoint is committed while the run waits, so the next input starts B): no other
        // compaction may replace the history before the request that starts from this checkpoint
        // is answered.
        state.compaction.restart_b_pending = true;
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn compact_candidate(
    state: &mut LoopState,
    context: &mut crate::AgentContext,
    reason: CompactionReason,
    boundary_mode: BoundaryMode,
    selected: Option<&str>,
    idle: Option<&crate::btw::BtwSnapshot>,
    events: &mut Vec<Event>,
    operation: &mut progress::Operation,
) -> Result<CompactionOutcome, CompactionError> {
    // K: a summary of a history that ends in an SDK rejection nobody continued would be answered
    // by a model that never saw the batch. Nothing is sent.
    if crate::sdk_rejection::pending(&context.messages, crate::sdk_rejection::Extent::Safe) {
        return Err(CompactionError::PrepareFailed(
            crate::sdk_rejection::CONTINUATION_REFUSED.into(),
        ));
    }
    let settings = state.shared.compaction.clone();
    let visible = context.visible_messages();
    let estimated_before = if selected.is_some() {
        estimate_tokens(&visible).saturating_add(state.estimated_tool_tokens())
    } else {
        state.estimated_context_tokens(&visible)
    };
    let (window, window_source) = selected.map_or_else(
        || state.resolved_context_window(),
        |selected| {
            policy::resolve_window(
                &settings,
                selected,
                state.shared.model.catalog_context_window(selected),
            )
        },
    );
    let at_limit = estimated_before >= window;
    if let Some(decision) = guard_decision(&state.compaction, &settings)
        .filter(|_| !state.compaction.restart_summary && state.compaction.sdk_recovery.is_none())
    {
        // At the hard window boundary, or when a model switch is already a cache
        // boundary, cooldown and same-turn suppression are secondary to making the
        // next request fit. The attempt budget remains.
        if !((at_limit || reason == CompactionReason::ModelSwitch)
            && matches!(
                decision,
                GuardDecision::Cooldown | GuardDecision::AlreadyThisBoundary
            ))
        {
            return Err(error_from_guard(decision));
        }
    }
    if reason == CompactionReason::Automatic && state.compaction.sdk_recovery.is_none() {
        // The post-compaction latch is only for proactive compression.
        if state.compaction.auto_suspended && !at_limit {
            return Err(CompactionError::TooSmall);
        }
        match threshold_decision(&settings, estimated_before, window) {
            ThresholdDecision::Trigger => {}
            ThresholdDecision::BelowThreshold => return Err(CompactionError::TooSmall),
        }
    }
    // The setting, the cooldown, the limits and the threshold have had their say. An SDK run
    // whose session waits on a tool batch is cut before that batch (see below).
    let open_batch = state.compaction.sdk_open_batch;

    // Only model-switch checkpoints replace raw history for future compaction.
    // Ordinary checkpoints are re-summarized from raw history, but the new cut
    // must advance past the existing replacement.
    // An idle compaction instead cuts the history the model was actually sent: the
    // raw text an ordinary checkpoint hides is neither summarized nor resent.
    let idle_reason = matches!(reason, CompactionReason::Idle { .. });
    let sdk = state.compaction.sdk_projection;
    // The idle summary asked of a model: every backend but the resident SDK, whose idle
    // compaction is the host's own projection of the whole finished turn (6b-I).
    let idle_compaction = idle_reason && !sdk;
    let indexed = if idle_compaction {
        if !idle::checkpoints_are_ordinary_text(context) {
            return Err(CompactionError::NothingToCompact);
        }
        context.visible_indexed()
    } else {
        context.compaction_view()
    };
    let compaction_messages: Vec<_> = indexed.iter().map(|(_, message)| message.clone()).collect();
    let protected_prefix = usize::from(
        compaction_messages
            .first()
            .is_some_and(|message| message.role == Role::System),
    );
    let protected_checkpoint = context
        .latest_checkpoint()
        .filter(|checkpoint| checkpoint.protects_history);
    let ordinary_raw_checkpoint = context
        .latest_checkpoint()
        .filter(|checkpoint| !checkpoint.protects_history && !idle_compaction);
    let min_end = ordinary_raw_checkpoint.map_or(0, |checkpoint| {
        indexed.partition_point(|(index, _)| *index <= checkpoint.range.1)
    });
    let summary_index = protected_checkpoint.and_then(|checkpoint| {
        indexed.iter().position(|(index, message)| {
            *index == checkpoint.range.1 - 1 && message == &checkpoint.summary
        })
    });
    // A session that starts from a checkpoint is given user input only, so nothing but the
    // latest input may stay raw after the cut.
    let mut finished_cut = state.compaction.finished.map(|plan| {
        let (carry_from, raw_from) = crate::sdk_finished::bounds(
            &context.messages,
            context
                .latest_checkpoint()
                .map(|checkpoint| checkpoint.range.1),
            &plan,
        );
        FinishedCut {
            carry_from,
            raw_from,
            unknown: plan.unknown,
            unanswered_first: plan.unanswered_first,
            fit: FinishedFit {
                outside_tokens: 0,
                window,
            },
        }
    });
    let mut plan = if let Some(finished) = finished_cut {
        // A finished run's continuation: everything before the input the run has not answered
        // is the checkpoint's; that input stays raw after it.
        let end = indexed.partition_point(|(index, _)| *index < finished.raw_from);
        cut::select_cut_before(&compaction_messages, protected_prefix, end)
            .ok_or(CompactionError::NothingToCompact)?
    } else if state.compaction.restart_summary || (idle_reason && sdk) {
        // A finished turn waits for its next input: the whole history is the checkpoint's and
        // that input is the one user message that follows it.
        cut::select_whole_cut(&compaction_messages, protected_prefix)
            .ok_or(CompactionError::NothingToCompact)?
    } else if let Some(first) = open_batch.filter(|_| sdk) {
        let end = indexed
            .iter()
            .position(|(index, _)| *index == first)
            .ok_or_else(|| {
                CompactionError::PrepareFailed(
                    "the tool batch the SDK session waits on is not in the history".into(),
                )
            })?;
        cut::select_cut_before(&compaction_messages, protected_prefix, end)
            .ok_or(CompactionError::NothingToCompact)?
    } else {
        select_cut(
            &compaction_messages,
            if sdk { 0 } else { settings.keep_recent_tokens },
            protected_prefix,
            boundary_mode,
            min_end,
        )
        .or_else(|| {
            // A large protected summary can itself exceed the next window even when
            // there is no complete later turn. Re-summarize that summary, never raw calls.
            let start = summary_index?;
            Some(cut::CutPlan {
                start,
                end: start + 1,
                boundary: CutBoundary::User,
            })
        })
        .ok_or(CompactionError::NothingToCompact)?
    };
    if let Some(summary_index) = summary_index {
        if plan.end <= summary_index {
            plan = cut::CutPlan {
                start: summary_index,
                end: summary_index + 1,
                boundary: CutBoundary::User,
            };
        }
        // Expanding the raw replacement must also carry its existing summary into
        // the new summarizer input, rather than silently dropping that evidence.
        plan.start = plan.start.min(summary_index);
    }
    // Check the typed cut before native compaction or any summary can consume it.
    if !idle_compaction {
        check_messages(
            indexed[plan.start..plan.end]
                .iter()
                .map(|(i, message)| (*i, message)),
            Boundary::Compaction,
        )?;
    }
    // The official compaction request carries the same system messages as an ordinary
    // generation request (all of the window's System messages, in order); the compacted
    // history is the rest of the slice.
    let instructions: Vec<_> = compaction_messages
        .iter()
        .filter(|message| message.role == Role::System)
        .cloned()
        .collect();
    let compacted: Vec<_> = compaction_messages[plan.start..plan.end]
        .iter()
        .filter(|message| message.role != Role::System)
        .cloned()
        .collect();
    let idle_instruction = (idle_compaction && plan.end < compaction_messages.len())
        .then(|| idle::instruction(&compaction_messages, plan.end));
    let mapped_start = indexed[plan.start].0;
    let mapped_end = indexed
        .get(plan.end)
        .map_or(context.messages.len(), |(index, _)| *index);
    plan.start = match ordinary_raw_checkpoint {
        // A scope change can remove reasoning-only messages before the first
        // projected message in the slice. Carry their raw indices forward, but
        // do not widen the slice across any message still in the projection.
        Some(checkpoint)
            if checkpoint.range.0 < mapped_start
                && indexed[..plan.start]
                    .last()
                    .is_none_or(|(index, _)| *index < checkpoint.range.0) =>
        {
            checkpoint.range.0
        }
        _ => mapped_start,
    };
    plan.end = mapped_end;
    let protects_history = sdk
        || context
            .latest_checkpoint()
            .is_some_and(|checkpoint| checkpoint.protects_history);
    if let Some(checkpoint) = context
        .latest_checkpoint()
        .filter(|checkpoint| checkpoint.protects_history || idle_compaction || sdk)
    {
        plan.start = plan.start.min(checkpoint.range.0);
        plan.end = plan.end.max(checkpoint.range.1);
    }
    // The purpose stays a raw message before the range, never copied into a body.
    if sdk {
        if let Some(purpose) = first_user_index(&context.messages)
            && (plan.start..plan.end).contains(&purpose)
        {
            plan.start = purpose + 1;
        }
        if plan.start >= plan.end {
            return Err(CompactionError::NothingToCompact);
        }
    }
    if let Some(cut) = finished_cut.as_mut() {
        // What the new session's first request holds besides the checkpoint: the messages the
        // range leaves (the System messages inside it stay visible) and the tool catalog.
        let staying: Vec<_> = context
            .visible_indexed()
            .into_iter()
            .filter(|(index, message)| {
                *index < plan.start || *index >= plan.end || message.role == Role::System
            })
            .map(|(_, message)| message)
            .collect();
        cut.fit.outside_tokens =
            estimate_tokens(&staying).saturating_add(state.estimated_tool_tokens());
    }
    // The column of the batch the session waits on is drawn from what the checkpoint leaves of
    // the one summary limit: its share is held back from the body.
    let column_reserve = match open_batch.filter(|_| sdk) {
        Some(first) => sdk_after_batch::reserve(
            &context.messages,
            first,
            usize::try_from(settings.max_summary_bytes).unwrap_or(usize::MAX),
            &format!(
                "ckpt-{}-{}",
                state.caller_run_id(),
                state.compaction.checkpoint_seq
            ),
            state.candidate_route(),
        )?,
        None => sdk_after_batch::Reserve::default(),
    };
    // cut の protected floor が先頭 User(goal) を保護するため、goal は raw 履歴全体から取得する。
    let goal = first_user_text(&context.messages);
    let text_view = (!idle_compaction).then(|| context.text_compaction_view());
    if let Some(Ok(view)) = &text_view {
        check_compaction_range(&view.indexed, plan.start..plan.end)?;
    }

    // 予算は要約「試行」で消費する (要約失敗のまま同一応答内で compact を
    // 連呼される増幅を stop するため、成功時のみの counting では不十分)。
    // An idle attempt is opportunistic: it must not use up the budget that the
    // window-limit compaction of the same run needs later.
    if !idle_reason && !state.compaction.restart_summary {
        state.compaction.compaction_count = state.compaction.compaction_count.saturating_add(1);
    }
    // The operation becomes observable only here: a guard, threshold or cut
    // rejection above did no work, so it must not surface as a started (and then
    // aborted) compaction.
    operation.start(state);
    state.compaction.in_flight = true;
    state.channels.compaction_busy.store(true, Ordering::SeqCst);
    let model_preference = selected
        .filter(|_| state.task.config.review_basis.is_none())
        .and_then(|selected| selected.split_once("/"))
        .map(|(profile, model)| {
            let attributes = selected_attributes(state, None);
            crate::ModelPreference {
                profile: profile.into(),
                model: Some(model.into()),
                speed: attributes.speed,
                daybreak: attributes.daybreak,
                reasoning_effort: None,
            }
        })
        .or_else(|| {
            if state.task.config.review_basis.is_none() {
                state.channels.model_preference_rx.borrow().clone()
            } else {
                None
            }
        });
    let invocation = crate::AgentInvocationContext {
        sdk_boundary: None,
        model_system_destination: None,
        btw: None,
        attempts: None,
        turn: Some(state.turn.clone()),
        run_id: state.caller_run_id().to_string(),
        category: state.task.config.category.clone(),
        review_basis: state.task.config.review_basis.clone(),
        model_preference: model_preference.clone(),
        purpose: event_bus::RequestPurpose::Compaction,
        cache_observation: None,
        summary_stage: crate::SummaryStage::Whole,
        video_history: state.video.history(&state.context.messages),
    };
    let official = if idle_compaction || sdk {
        // The provider-side compaction would send the cut alone and an opaque result
        // cannot replace a partial range, so an idle compaction always writes text. The
        // SDK projection never asks a model or a provider for the summary.
        Ok(None)
    } else {
        state
            .shared
            .model
            .compact_context(
                &invocation,
                state.run_role(),
                &compacted,
                &instructions,
                &state.tool_specs,
            )
            .await
    };
    let official = match official {
        Ok(result) => result,
        Err(error @ RuntimeError::ToolInputSecretDetected { .. }) => return Err(error.into()),
        Err(error) => {
            state.compaction.record_failure(&settings);
            tracing::warn!("公式 compaction に失敗したため Summarizer へフォールバックします");
            failure_diagnostic(
                state,
                reason,
                &format!("official compaction failed; falling back to the summarizer: {error}"),
            );
            None
        }
    };
    let mut sdk_built: Option<SdkParts> = None;
    let (summary_result, summary_usage) = if let Some(result) = &official {
        // Before the response we only know that compaction is running.
        // Unsupported/failed native calls must never be classified as Official.
        operation.path(event_bus::CompactionMode::Official);
        (
            Ok("[provider-side API compaction]".to_owned()),
            Some(if result.usage_reported {
                result.usage
            } else {
                // Unreported: charge the request that was sent (instructions, history and
                // tool definitions) instead of a free call. The reply is an opaque blob.
                estimator::estimated_usage(
                    official_request_tokens(&instructions, &compacted, &state.tool_specs),
                    &providers::Message {
                        role: providers::Role::Assistant,
                        content: Vec::new(),
                    },
                )
            }),
        )
    } else if idle_compaction {
        let input = SummaryInput {
            goal,
            compacted: &compacted,
            boundary: plan.boundary,
        };
        if settings.summarizer == SummarizerKindSel::Structural {
            operation.path(event_bus::CompactionMode::Structural);
            (
                structural_summary(&input, None, settings.max_summary_bytes).await,
                None,
            )
        } else {
            let (Some(snapshot), Some(instruction)) = (idle, idle_instruction) else {
                state.compaction.in_flight = false;
                state
                    .channels
                    .compaction_busy
                    .store(false, Ordering::SeqCst);
                return Err(CompactionError::PrepareFailed(
                    "idle compaction has no settled request to summarize from".into(),
                ));
            };
            match idle::summarize(state, snapshot, instruction, operation).await {
                (Ok(summary), usage) => (Ok(summary), usage),
                (Err(error), usage) => {
                    operation.path(event_bus::CompactionMode::Structural);
                    failure_diagnostic(
                        state,
                        reason,
                        &format!("idle summary failed; using the structural summary: {error}"),
                    );
                    (
                        structural_summary(&input, None, settings.max_summary_bytes).await,
                        usage,
                    )
                }
            }
        }
    } else if sdk {
        operation.path(event_bus::CompactionMode::Structural);
        split_sdk(
            sdk_parts(
                state,
                context,
                (plan.start, plan.end),
                text_view.as_ref(),
                column_reserve,
                idle_reason,
                finished_cut,
            ),
            &mut sdk_built,
        )
    } else {
        match text_view.expect("non-idle compaction has a text projection") {
            Ok(view) => {
                let protected = view
                    .protected
                    .as_ref()
                    .filter(|(index, _)| *index >= plan.start && *index < plan.end)
                    .map(|(_, body)| body.as_str());
                let messages: Vec<_> = view
                    .indexed
                    .into_iter()
                    .filter(|(index, _)| *index >= plan.start && *index < plan.end)
                    .map(|(_, message)| message)
                    .collect();
                summarize_range(
                    state,
                    reason,
                    model_preference,
                    &SummaryInput {
                        goal,
                        compacted: &messages,
                        boundary: plan.boundary,
                    },
                    false,
                    protected,
                    operation,
                )
                .await
            }
            Err(reason) => (
                Err(summary::SummarizeError::Model(crate::RuntimeError::Model {
                    reason: reason.into(),
                })),
                None,
            ),
        }
    };
    if let Some(usage) = summary_usage {
        state.budget.usage(usage);
    }
    state.compaction.in_flight = false;
    state
        .channels
        .compaction_busy
        .store(false, Ordering::SeqCst);
    let summary = match summary_result {
        // A finished run's summary is bounded by the window check below, not by the byte limit:
        // its required parts and the record of its calls may be larger.
        Ok(summary) if official.is_some() || finished_cut.is_some() => summary,
        Ok(summary) => enforce_max_bytes(&summary, settings.max_summary_bytes),
        Err(error) => {
            state.compaction.record_failure(&settings);
            if let summary::SummarizeError::Model(
                error @ RuntimeError::ToolInputSecretDetected { .. },
            ) = error
            {
                return Err(error.into());
            }
            if matches!(error, summary::SummarizeError::ProtectedContent { .. }) {
                return Err(CompactionError::PrepareFailed(error.to_string()));
            }
            if let summary::SummarizeError::SdkProjection(
                sdk_projection::ProjectionError::Finished(reason),
            ) = error
            {
                return Err(CompactionError::Finished(reason));
            }
            let error = CompactionError::SummarizeFailed(error.to_string());
            failure_diagnostic(state, reason, &error.to_string());
            return Err(error);
        }
    };
    // max_summary_bytes=0 などで要約本文が空になる設定を黙って成功扱いしない。
    if summary.is_empty() {
        state.compaction.record_failure(&settings);
        let error = CompactionError::SummarizeFailed(
            "summary became empty after max_summary_bytes enforcement".to_string(),
        );
        failure_diagnostic(state, reason, &error.to_string());
        return Err(error);
    }

    let checkpoint_id = format!(
        "ckpt-{}-{}",
        state.caller_run_id(),
        state.compaction.checkpoint_seq
    );
    let summary_message = Message {
        role: Role::User,
        content: vec![match official {
            Some(result) => {
                // The editing tool of the route that asked is the evidence a later request (after a
                // restart included) needs to know the blob may be replayed as it is.
                let mut origin = result.origin;
                if let Some(origin) = origin.as_mut() {
                    origin.edit_tool = state
                        .shared
                        .model
                        .edit_tool_for_run(
                            &state.caller_run_id().to_string(),
                            state.run_role(),
                            state.task.config.category.as_deref(),
                        )
                        .map(|tool| tool.as_str().to_owned());
                }
                ContentBlock::Compaction {
                    encrypted_content: result.encrypted_content,
                    origin,
                }
            }
            None => ContentBlock::Text {
                text: format!("[COMPACTION CHECKPOINT {checkpoint_id}]\n{summary}"),
            },
        }],
    };
    let mut checkpoint = CompactionCheckpoint {
        id: checkpoint_id.clone(),
        summary: summary_message,
        range: (plan.start, plan.end),
        protects_history,
        sdk_projection: None,
    };
    // What the checkpoint leaves of the one summary limit is the room of the column.
    let column_room = {
        let limit = usize::try_from(settings.max_summary_bytes).unwrap_or(usize::MAX);
        let attachment: usize = sdk_built.as_ref().map_or(0, |parts| {
            parts
                .attachment
                .iter()
                .map(|block| match block {
                    ContentBlock::Text { text } => text.len(),
                    _ => 0,
                })
                .sum()
        });
        limit.saturating_sub(
            format!("[COMPACTION CHECKPOINT {checkpoint_id}]\n").len() + summary.len() + attachment,
        )
    };
    attach_projection_or_memory(state, &mut checkpoint, sdk_built)?;
    if let Some(first) = open_batch.filter(|_| sdk) {
        // The cut ends exactly before the batch the session waits on. A batch that is complete
        // is drawn now, so that the window check below counts its column and not its raw
        // messages; one that is not is drawn by the host when it completes.
        let data = checkpoint
            .sdk_projection
            .as_mut()
            .filter(|_| plan.end == first);
        let Some(data) = data else {
            return Err(CompactionError::PrepareFailed(
                "the cut does not end before the tool batch the SDK session waits on".into(),
            ));
        };
        let drawn = sdk_after_batch::draw_column(
            &context.messages,
            first,
            column_room,
            &checkpoint_id,
            state.candidate_route(),
        )?
        .map(|column| crate::context::DrawnColumn {
            last: column.last,
            text: column.text,
        });
        data.after_batch = Some(crate::context::AfterBatch {
            first,
            room: column_room,
            drawn,
        });
    }
    let mut prepared = context.clone();
    prepared.apply_checkpoint(checkpoint);
    let fitted = match open_batch.filter(|_| sdk) {
        // A batch that is not drawn yet is not part of what B carries: its raw messages are not
        // counted, and the projection with its column is checked when it is drawn.
        Some(first) if prepared.undrawn_after_batch().is_some() => prepared
            .visible_indexed()
            .into_iter()
            .filter(|(index, _)| *index < first)
            .map(|(_, message)| message)
            .collect(),
        _ => prepared.visible_messages(),
    };
    let estimated_after = estimate_tokens(&fitted).saturating_add(state.estimated_tool_tokens());
    if protects_history && estimated_after >= window {
        if finished_cut.is_some() {
            return Err(CompactionError::Finished(
                crate::sdk_finished::does_not_fit(
                    &state.caller_run_id().to_string(),
                    estimated_after,
                    window,
                ),
            ));
        }
        return Err(CompactionError::PrepareFailed(
            "protected history does not fit the target context window".into(),
        ));
    }
    let still_above_threshold = estimated_after as f64 / window as f64 >= settings.threshold;
    let outcome = CompactionOutcome {
        estimated_tokens_before: estimated_before,
        estimated_tokens_after: estimated_after,
        compacted_range: (plan.start, plan.end),
        checkpoint_id: checkpoint_id.clone(),
        summary: summary.clone(),
        still_above_threshold,
    };

    *context = prepared;
    // A compact tool may still have an outstanding ToolUse. Append the latest
    // procedure only at the next complete request boundary, after all results.
    // Provider usage describes the pre-compaction input and cannot be reused.
    state.compaction.last_usage_estimated_tokens = None;
    state.compaction.nothing_to_compact_reported = false;
    state.compaction.consecutive_failures = 0;
    state.compaction.retry_after_turn = 0;
    state.compaction.checkpoint_seq = state.compaction.checkpoint_seq.saturating_add(1);
    state.compaction.last_compaction_turn = Some(state.compaction.turn_counter);
    state.compaction.compacted_this_boundary = true;
    // 圧縮成功後は自動トリガを一時停止する。閾値未満の境界観測で再武装される。
    state.compaction.auto_suspended = true;
    state.compaction.last_estimated_tokens = estimated_after;
    events.push(Event::new(CompactionEvent::Compacted {
        operation_id: operation.id.clone(),
        run_id: state.caller_run_id().to_string(),
        reason,
        threshold: match reason {
            CompactionReason::Idle {
                threshold_percent, ..
            } => f64::from(threshold_percent) / 100.0,
            _ => settings.threshold,
        },
        context_window_tokens: window,
        window_source,
        estimated_tokens_before: estimated_before,
        estimated_tokens_after: estimated_after,
        compacted_range_start: plan.start,
        compacted_range_end: plan.end,
        checkpoint_id,
        summary,
    }));

    Ok(outcome)
}

/// Summarizes `input` with the role's chain, falling back to the structural summary.
///
/// Structural fallback preserves trusted protected text verbatim, even when it
/// is outside its ordinary recent-message heuristic. It fails rather than
/// silently truncating that body (ADR 0030: official → chain → structural).
async fn summarize_range(
    state: &LoopState,
    reason: CompactionReason,
    model_preference: Option<crate::ModelPreference>,
    input: &SummaryInput<'_>,
    text_tool_history: bool,
    protected: Option<&str>,
    operation: &mut progress::Operation,
) -> (
    Result<String, summary::SummarizeError>,
    Option<providers::Usage>,
) {
    let settings = &state.shared.compaction;
    if settings.summarizer == SummarizerKindSel::Structural {
        operation.path(event_bus::CompactionMode::Structural);
        return (
            structural_summary(input, protected, settings.max_summary_bytes).await,
            None,
        );
    }
    let mut summary_progress = operation.path(event_bus::CompactionMode::ModelSummary);
    let summarizer = ModelSummarizer {
        turn: Some(state.turn.clone()),
        model: state.shared.model.clone(),
        role: state.run_role(),
        run_id: state.caller_run_id().to_string(),
        category: state.task.config.category.clone(),
        review_basis: state.task.config.review_basis.clone(),
        model_preference,
        idle_timeout: std::time::Duration::from_secs(settings.summary_idle_timeout_secs),
        timeout: std::time::Duration::from_secs(settings.summary_timeout_secs),
    };
    // With a compactor chain and no explicit model, the run's own model comes first, then the
    // compactor's chain, then the rest of the role's chain, one request each with its own
    // deadlines. A model-switch re-summary and an explicit model keep the one request they
    // always were.
    let stages = summary_stages(reason, &summarizer);
    let (result, usage) = summarizer
        .summarize_in_stages(
            input,
            text_tool_history,
            &stages,
            Some(&mut summary_progress),
            |stage, error| {
                failure_diagnostic(
                    state,
                    reason,
                    &format!("summary with {stage:?} failed; trying the next model: {error}"),
                );
            },
        )
        .await;
    match result {
        Ok(summary) => (Ok(summary), usage),
        Err(
            error @ summary::SummarizeError::Model(RuntimeError::ToolInputSecretDetected { .. }),
        ) => (Err(error), usage),
        Err(error) => {
            operation.path(event_bus::CompactionMode::Structural);
            failure_diagnostic(
                state,
                reason,
                &format!("summary model failed; using the structural summary: {error}"),
            );
            (
                structural_summary(input, protected, settings.max_summary_bytes).await,
                usage,
            )
        }
    }
}

async fn structural_summary(
    input: &SummaryInput<'_>,
    protected: Option<&str>,
    max_bytes: u64,
) -> Result<String, summary::SummarizeError> {
    let Some(body) = protected else {
        return StructuralSummarizer.summarize(input).await;
    };
    if body.len() as u64 > max_bytes {
        return Err(summary::SummarizeError::ProtectedContent {
            required: body.len(),
            limit: max_bytes,
        });
    }
    let ordinary = StructuralSummarizer.summarize(input).await?;
    // Reserve the original body before spending any budget on lossy structural
    // sections. This is provenance from a checkpoint, not a string heuristic.
    let remaining = max_bytes.saturating_sub(body.len() as u64);
    if remaining == 0 {
        return Ok(body.to_owned());
    }
    Ok(format!(
        "{body}\n{}",
        enforce_max_bytes(&ordinary, remaining - 1)
    ))
}

/// Prepares the context before the run's requests move to `selected` (ADR 0030).
///
/// A requested re-summary replaces the previous editing interface's history, even
/// without a checkpoint. History above the target's window × threshold is compacted.
/// Both replace history at an explicit boundary; later requests preserve its prefix.
pub(crate) async fn prepare_model_switch(
    state: &mut LoopState,
    selected: &str,
    resummarize: bool,
    member: Option<routing::MemberKey>,
) -> Result<(), CompactionError> {
    state.release_initial_provider_reservation();
    let mut candidate = state.context.clone();
    let selecting_input = state
        .input_selection_transition
        .as_ref()
        .is_some_and(|transition| !transition.prepared);
    // Why the switch is prepared decides which boundary (if any) the next request may claim.
    let marks = if selecting_input {
        providers::cache_observation::CacheMarks::user_selection()
    } else if let Some(member) = &member {
        providers::cache_observation::CacheMarks::role_chain(Some(
            crate::cache_boot::member_identity(member),
        ))
    } else {
        providers::cache_observation::CacheMarks::other_switch()
    };
    let mut destination = member;
    if selecting_input && destination.is_none() && candidate.model_system.is_some() {
        destination = state
            .shared
            .model
            .initial_prompt_selection(
                &crate::AgentInvocationContext {
                    run_id: state.caller_run_id().to_string(),
                    category: state.task.config.category.clone(),
                    review_basis: state.task.config.review_basis.clone(),
                    model_preference: state.channels.model_preference_rx.borrow().clone(),
                    ..Default::default()
                },
                state.run_role(),
                !state.tool_specs.is_empty(),
            )
            .map_err(|error| CompactionError::PrepareFailed(error.to_string()))?
            .map(|actual| actual.target.member_key());
    }
    let attributes = selected_attributes(state, destination.as_ref());
    let preference = destination
        .as_ref()
        .map(|key| (key.profile.as_str(), key.model.as_str()))
        .or_else(|| selected.split_once('/'))
        .map(|(profile, model)| crate::ModelPreference {
            profile: profile.into(),
            model: Some(model.into()),
            speed: attributes.speed,
            daybreak: attributes.daybreak,
            reasoning_effort: None,
        });
    if let (Some(frozen), Some(destination)) = (&mut candidate.model_system, destination) {
        let result = if selecting_input {
            frozen.accept_e1(destination)
        } else if frozen.destination() != destination {
            frozen.apply(&mut candidate.messages, destination)
        } else {
            Ok(())
        };
        result.map_err(|error| CompactionError::PrepareFailed(error.into()))?;
    }
    let invocation = crate::AgentInvocationContext {
        summary_stage: Default::default(),
        video_history: Default::default(),
        sdk_boundary: None,
        model_system_destination: None,
        btw: None,
        attempts: None,
        run_id: state.caller_run_id().to_string(),
        turn: Some(state.turn.clone()),
        category: state.task.config.category.clone(),
        review_basis: state.task.config.review_basis.clone(),
        // The final-review router has already moved its pin to the next frozen
        // candidate. Resolve by that pin, not an interactive override.
        model_preference: if state.task.config.review_basis.is_some() {
            None
        } else if selecting_input {
            state.channels.model_preference_rx.borrow().clone()
        } else {
            preference
        },
        purpose: event_bus::RequestPurpose::Agent,
        cache_observation: None,
    };
    let mut cancel = state.channels.cancel_rx.clone();
    cancel.borrow_and_update();
    let scope = tokio::select! {
        biased;
        _ = preparation_interrupted(&mut cancel) => return Err(CompactionError::PrepareFailed("context preparation interrupted".into())),
        scope = state.shared.model.resolve_replay_scope(&invocation, state.run_role(), &state.tool_specs) =>
            scope.map_err(|error| CompactionError::PrepareFailed(error.to_string()))?,
    };
    // A ModelSwitch is an explicit boundary even for providers without a scope.
    candidate.responses_replay = crate::ResponsesReplayState::reset(candidate.messages.len());
    candidate
        .responses_replay
        .prepare(scope, candidate.messages.len());
    if marks.role_chain
        && let Some(member) = marks.role_chain_destination.clone()
    {
        // The request the run makes next, as routing resolves it once the pin has moved: the
        // member and its effective settings (role and category generation, reasoning effort), not
        // the bare model the switch names. The candidate is prepared and checked for exactly
        // what the first request after the switch will be.
        let next_request = crate::AgentInvocationContext {
            model_system_destination: candidate
                .model_system
                .as_ref()
                .map(|frozen| frozen.destination()),
            ..agent_invocation(state)
        };
        if member_summary_grounded(state, &next_request, &candidate, &member).await? {
            return prepare_member_summary(
                state,
                selected,
                candidate,
                marks,
                &next_request,
                member,
            )
            .await;
        }
    }
    prepare_candidate(state, selected, resummarize, candidate, marks).await
}

/// Whether the switch to `member` is one the SDK backend follows with a host summary (b2 plan,
/// 7b): the run's last ordinary request there was refused for certain and its session is gone,
/// so its copy cannot move to the member in place. A request the member cannot be sent (its
/// limits, the role's settings) is refused here, before anything of the history changes.
async fn member_summary_grounded(
    state: &LoopState,
    invocation: &crate::AgentInvocationContext,
    candidate: &crate::AgentContext,
    member: &str,
) -> Result<bool, CompactionError> {
    let boundary = match providers::sdk_boundary::SdkBoundary::new(
        uuid::Uuid::new_v4().to_string(),
        state.task.run_id.to_string(),
        vec![providers::sdk_boundary::BoundaryFact::Member {
            to: member.to_owned(),
        }],
    ) {
        Ok(boundary) => boundary,
        Err(error) => return Err(CompactionError::SdkBoundary(error)),
    };
    let before = state.context.visible_messages();
    let after = candidate.visible_messages();
    match state
        .shared
        .model
        .sdk_member_summary_grounded(crate::SdkBoundaryRequest {
            invocation,
            role: state.run_role(),
            boundary: &boundary,
            before: &before,
            after: &after,
            tools: &state.tool_specs,
            open_batch: false,
            recovery: false,
        })
        .await
    {
        Ok(grounded) => Ok(grounded),
        Err(refusal) => Err(CompactionError::PrepareFailed(refusal.0)),
    }
}

/// The switch to `member` after a refused request on the SDK backend (b2 plan, 7b): the history
/// is replaced once by a host checkpoint, and a new session of the member takes the run over
/// from it, so the first request after the switch carries the checkpoint and the latest input to
/// a session that holds nothing. No compaction guard applies (a member switch is not a
/// compaction decision), no model summarizes (the SDK projection is structural), and the
/// refused attempt's session is already gone. The commit is the switch; a refusal before it
/// leaves the run's history and record as they were.
async fn prepare_member_summary(
    state: &mut LoopState,
    selected: &str,
    mut candidate: crate::AgentContext,
    mut marks: providers::cache_observation::CacheMarks,
    invocation: &crate::AgentInvocationContext,
    member: String,
) -> Result<(), CompactionError> {
    state.release_initial_provider_reservation();
    let mut operation =
        progress::Operation::new(state.shared.bus.clone(), state.caller_run_id().to_string());
    let previous_compaction = state.compaction.clone();
    let mut cancel = state.channels.cancel_rx.clone();
    cancel.borrow_and_update();
    state.compaction.sdk_projection = true;
    marks.compaction = true;
    let result = tokio::select! {
        biased;
        _ = preparation_interrupted(&mut cancel) => Err(CompactionError::PrepareFailed("context preparation interrupted".into())),
        result = member_summary_steps(state, selected, &mut candidate, &marks, invocation, &member, &mut operation) => result,
    };
    state.compaction.in_flight = false;
    state
        .channels
        .compaction_busy
        .store(false, Ordering::SeqCst);
    state.compaction.sdk_projection = previous_compaction.sdk_projection;
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            state.compaction = previous_compaction;
            Err(error)
        }
    }
}

async fn member_summary_steps(
    state: &mut LoopState,
    selected: &str,
    candidate: &mut crate::AgentContext,
    marks: &providers::cache_observation::CacheMarks,
    invocation: &crate::AgentInvocationContext,
    member: &str,
    operation: &mut progress::Operation,
) -> Result<(), CompactionError> {
    let original = candidate.checkpoints().len();
    let mut events = Vec::new();
    resummarize_history(state, candidate, &mut events, operation).await?;
    let checkpoint = candidate
        .checkpoints()
        .last()
        .filter(|_| candidate.checkpoints().len() > original)
        .map(|checkpoint| checkpoint.id.clone())
        .ok_or_else(|| {
            CompactionError::PrepareFailed(
                "the history holds nothing a host summary could replace".into(),
            )
        })?;
    let settings = state.shared.compaction.clone();
    let (window, _) = policy::resolve_window(
        &settings,
        selected,
        state.shared.model.catalog_context_window(selected),
    );
    if estimate_tokens(&candidate.visible_messages()).saturating_add(state.estimated_tool_tokens())
        >= window
    {
        return Err(CompactionError::PrepareFailed(
            "protected history does not fit the target context window".into(),
        ));
    }
    let (prepared, boundary_id) =
        prepare_sdk_session(state, candidate, &checkpoint, invocation, Some(member), &[]).await?;
    install_prepared_context(state, candidate.clone(), true, marks.clone())?;
    if committed_context(state, events).contains(&operation.id) {
        operation.committed();
    }
    prepared.adopt(&boundary_id, &checkpoint).map_err(|refusal| {
        CompactionError::PrepareFailed(format!(
            "checkpoint {checkpoint} is committed but the SDK session could not take the run over: {}",
            refusal.0
        ))
    })
}

/// The switch of a run whose summary boundary has not been sent its first request (B) to
/// another member, SDK or not, e.g. after a 429 refused B. The checkpoint is committed and stays: the
/// history is not summarized again, the working memory (already in the checkpoint) is not
/// attached again, and nothing is compacted. A destination that cannot take the checkpoint as it
/// is (its editing interface differs, or it does not fit its window) is refused before any
/// history changes, with the reason.
async fn prepare_unsent_boundary_switch(
    state: &mut LoopState,
    selected: &str,
    resummarize: bool,
    candidate: crate::AgentContext,
    marks: providers::cache_observation::CacheMarks,
    boundary: &providers::provider::claude_agent_sdk::UnsentBoundary,
) -> Result<(), CompactionError> {
    let refused = |why: &str| {
        CompactionError::PrepareFailed(format!(
            "the summary boundary {} (checkpoint {}) was not sent its first request and cannot move to {selected}: {why}; the history was not changed",
            boundary.boundary_id, boundary.checkpoint
        ))
    };
    if resummarize {
        return Err(refused(
            "the destination needs the history summarized again (its editing interface differs), which would replace the committed checkpoint",
        ));
    }
    let settings = state.shared.compaction.clone();
    let (window, _) = policy::resolve_window(
        &settings,
        selected,
        state.shared.model.catalog_context_window(selected),
    );
    let estimated = estimate_tokens(&candidate.visible_messages())
        .saturating_add(state.estimated_tool_tokens());
    if estimated >= window {
        return Err(refused(
            "the checkpoint does not fit the destination's context window",
        ));
    }
    install_prepared_context(state, candidate, false, marks)?;
    state.compaction.in_flight = false;
    state
        .channels
        .compaction_busy
        .store(false, Ordering::SeqCst);
    Ok(())
}

pub(crate) async fn prepare_responses_scope(
    state: &mut LoopState,
    selected: &str,
    scope: Option<providers::ResolvedResponsesScope>,
) -> Result<(), CompactionError> {
    state.release_initial_provider_reservation();
    let mut candidate = state.context.clone();
    // Binding a scope for the first time (a restored run, a conversation without scope yet)
    // moves no replay floor and changes no sent input; only replacing a bound scope does.
    let marks = if candidate.responses_replay.scope().is_some() {
        providers::cache_observation::CacheMarks::responses_scope()
    } else {
        providers::cache_observation::CacheMarks::default()
    };
    // A compaction blob replays only under the endpoint and account that produced it. One that
    // cannot (saved before origins existed, or produced under another account) is never read or
    // sent: the history is re-summarized from its raw messages, once, at this boundary.
    let resummarize = scope.as_ref().is_some_and(|scope| {
        scope.dialect == providers::ResponsesDialect::Codex
            && candidate.visible_messages().iter().any(|message| {
                message.content.iter().any(|block| {
                    matches!(block, ContentBlock::Compaction { origin, .. }
                        if !origin.as_ref().is_some_and(|o| o.replayable_under(scope)))
                })
            })
    });
    candidate
        .responses_replay
        .prepare(scope, candidate.messages.len());
    prepare_candidate(state, selected, resummarize, candidate, marks).await
}

async fn prepare_candidate(
    state: &mut LoopState,
    selected: &str,
    resummarize: bool,
    mut candidate: crate::AgentContext,
    marks: providers::cache_observation::CacheMarks,
) -> Result<(), CompactionError> {
    // A run that holds a summary boundary not yet sent its first request keeps the committed
    // checkpoint for whatever member the request goes to next; this is asked before anything
    // of the history is prepared again.
    match providers::provider::claude_agent_sdk::unsent_boundary(&state.caller_run_id().to_string())
    {
        Ok(Some(boundary)) => {
            return prepare_unsent_boundary_switch(
                state,
                selected,
                resummarize,
                candidate,
                marks,
                &boundary,
            )
            .await;
        }
        Ok(None) => {}
        Err(error) => return Err(error.into()),
    }
    let mut operation =
        progress::Operation::new(state.shared.bus.clone(), state.caller_run_id().to_string());
    // Re-summary and a subsequent fit compaction are separate operations,
    // even though their checkpoints commit at the same request boundary.
    let mut fit_operation =
        progress::Operation::new(state.shared.bus.clone(), state.caller_run_id().to_string());
    let previous_compaction = state.compaction.clone();
    let original_checkpoints = candidate.checkpoints().len();
    let mut events = Vec::new();
    let mut cancel = state.channels.cancel_rx.clone();
    cancel.borrow_and_update();
    let preparation = async {
        if resummarize {
            resummarize_history(state, &mut candidate, &mut events, &mut operation).await?;
        }
        let settings = state.shared.compaction.clone();
        let (window, _) = policy::resolve_window(
            &settings,
            selected,
            state.shared.model.catalog_context_window(selected),
        );
        // Usage from the old scope must not inflate the candidate estimate.
        let estimated = estimate_tokens(&candidate.visible_messages())
            .saturating_add(state.estimated_tool_tokens());
        if estimated as f64 >= window as f64 * settings.threshold
            && let Err(error) = compact_candidate(
                state,
                &mut candidate,
                CompactionReason::ModelSwitch,
                BoundaryMode::UserOnly,
                Some(selected),
                None,
                &mut events,
                &mut fit_operation,
            )
            .await
        {
            tracing::warn!(%error, selected, "compaction before the model switch could not proceed");
            if error.is_tool_input_secret() || matches!(error, CompactionError::PrepareFailed(_)) {
                return Err(error);
            }
        }
        let replaced = candidate.checkpoints().len() != original_checkpoints;
        if !replaced {
            let mut boundary = Message {
                role: Role::User,
                content: Vec::new(),
            };
            attach_working_memory(state, &mut boundary)?;
            if !boundary.content.is_empty() {
                candidate.messages.push(boundary);
            }
        }
        // Include the final working-memory attachment in the same fit check as
        // the protected replacement; neither is allowed to bypass rollback.
        if candidate
            .checkpoints()
            .iter()
            .any(|checkpoint| checkpoint.protects_history)
            && estimate_tokens(&candidate.visible_messages())
                .saturating_add(state.estimated_tool_tokens())
                >= window
        {
            return Err(CompactionError::PrepareFailed(
                "protected history does not fit the target context window".into(),
            ));
        }
        install_prepared_context(state, candidate, replaced, marks)?;
        let published = committed_context(state, events);
        if published.contains(&operation.id) {
            operation.committed();
        }
        if published.contains(&fit_operation.id) {
            fit_operation.committed();
        }
        Ok(())
    };
    let result = tokio::select! {
        biased;
        _ = preparation_interrupted(&mut cancel) => Err(CompactionError::PrepareFailed("context preparation interrupted".into())),
        result = preparation => result,
    };
    state.compaction.in_flight = false;
    state
        .channels
        .compaction_busy
        .store(false, Ordering::SeqCst);
    if result.is_err() {
        state.compaction = previous_compaction;
    }
    result
}

fn check_compaction_range(
    indexed: &[(usize, Message)],
    range: std::ops::Range<usize>,
) -> Result<(), RuntimeError> {
    check_messages(
        indexed
            .iter()
            .filter(|(index, _)| range.contains(index))
            .map(|(index, message)| (*index, message)),
        Boundary::Compaction,
    )
}

/// Reuses the text re-summary boundary for both opaque checkpoints and editing
/// interface switches. Include the completed tool batch at the tail: the ordinary
/// compaction cut deliberately retains that batch, which would replay old edit calls.
async fn resummarize_history(
    state: &mut LoopState,
    context: &mut crate::AgentContext,
    events: &mut Vec<Event>,
    operation: &mut progress::Operation,
) -> Result<(), CompactionError> {
    let messages = &context.messages;
    let sdk = state.compaction.sdk_projection;
    let mut start = usize::from(
        messages
            .first()
            .is_some_and(|message| message.role == Role::System),
    );
    if sdk {
        // The purpose is the first user message, whatever its blocks; it stays raw.
        if let Some(purpose) = first_user_index(messages) {
            start = start.max(purpose + 1);
        }
    } else if messages.get(start).is_some_and(|message| {
        message.role == Role::User
            && matches!(message.content.first(), Some(ContentBlock::Text { .. }))
            && message.content.iter().all(|block| {
                !matches!(
                    block,
                    ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
                )
            })
    }) {
        start += 1;
    }
    // Keep the newest plain user input verbatim, but never keep an old tool batch.
    let mut end = messages.len();
    if sdk {
        // Every trailing user message without tool blocks is undelivered input, images
        // included; a message that also holds results is carried by the checkpoint.
        while end > start && is_plain_user(&messages[end - 1]) {
            end -= 1;
        }
    } else if messages.last().is_some_and(|message| {
        message.role == Role::User
            && matches!(message.content.first(), Some(ContentBlock::Text { .. }))
            && message.content.iter().all(|block| {
                !matches!(
                    block,
                    ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
                )
            })
    }) {
        end = end.saturating_sub(1);
    }
    if let Some(latest) = context.latest_checkpoint() {
        start = start.min(latest.range.0);
        end = end.max(latest.range.1);
    }
    if start >= end {
        return Ok(());
    }
    operation.start(state);
    let settings = state.shared.compaction.clone();
    let estimated_before = state.estimated_context_tokens(&context.visible_messages());
    let (window, window_source) = state.resolved_context_window();
    let view = context
        .text_compaction_view()
        .map_err(|reason| CompactionError::PrepareFailed(reason.into()))?;
    check_compaction_range(&view.indexed, start..end)?;
    let protected = view
        .protected
        .as_ref()
        .filter(|(index, _)| *index >= start && *index < end)
        .map(|(_, body)| body.as_str());
    let projected: Vec<_> = view
        .indexed
        .into_iter()
        .filter(|(i, _)| *i >= start && *i < end)
        .map(|(_, m)| m)
        .collect();
    state.compaction.in_flight = true;
    state.channels.compaction_busy.store(true, Ordering::SeqCst);
    let compacted = projected.as_slice();
    let goal = first_user_text(&context.messages);
    let model_preference = state.channels.model_preference_rx.borrow().clone();
    let mut sdk_built: Option<SdkParts> = None;
    let (result, usage) = if sdk {
        operation.path(event_bus::CompactionMode::Structural);
        split_sdk(
            sdk_parts(
                state,
                context,
                (start, end),
                None,
                sdk_after_batch::Reserve::default(),
                false,
                None,
            ),
            &mut sdk_built,
        )
    } else {
        summarize_range(
            state,
            CompactionReason::ModelSwitch,
            model_preference,
            &SummaryInput {
                goal,
                compacted,
                boundary: CutBoundary::User,
            },
            true,
            protected,
            operation,
        )
        .await
    };
    state.compaction.in_flight = false;
    state
        .channels
        .compaction_busy
        .store(false, Ordering::SeqCst);
    if let Some(usage) = usage {
        state.budget.usage(usage);
    }
    if let Err(summary::SummarizeError::Model(
        error @ RuntimeError::ToolInputSecretDetected { .. },
    )) = result
    {
        return Err(error.into());
    }
    let result = result.map_err(|error| CompactionError::PrepareFailed(error.to_string()))?;
    let summary = enforce_max_bytes(&result, settings.max_summary_bytes);
    if summary.is_empty() {
        return Err(CompactionError::SummarizeFailed("empty re-summary".into()));
    }
    let checkpoint_id = format!(
        "ckpt-{}-{}",
        state.caller_run_id(),
        state.compaction.checkpoint_seq
    );
    let mut checkpoint = CompactionCheckpoint {
        id: checkpoint_id.clone(),
        summary: Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: format!("[COMPACTION CHECKPOINT {checkpoint_id}]\n{summary}"),
            }],
        },
        range: (start, end),
        protects_history: true,
        sdk_projection: None,
    };
    attach_projection_or_memory(state, &mut checkpoint, sdk_built)?;
    let estimated_after = estimate_tokens(&checkpoint.project(&context.messages))
        .saturating_add(state.estimated_tool_tokens());
    let mut prepared = context.clone();
    prepared.apply_checkpoint(checkpoint);
    *context = prepared;
    // Provider usage describes the replaced history and cannot be reused.
    state.compaction.last_usage_estimated_tokens = None;
    state.compaction.nothing_to_compact_reported = false;
    state.compaction.checkpoint_seq = state.compaction.checkpoint_seq.saturating_add(1);
    state.compaction.last_estimated_tokens = estimated_after;
    events.push(Event::new(CompactionEvent::Compacted {
        operation_id: operation.id.clone(),
        run_id: state.caller_run_id().to_string(),
        reason: CompactionReason::ModelSwitch,
        threshold: settings.threshold,
        context_window_tokens: window,
        window_source,
        estimated_tokens_before: estimated_before,
        estimated_tokens_after: estimated_after,
        compacted_range_start: start,
        compacted_range_end: end,
        checkpoint_id,
        summary,
    }));
    Ok(())
}

async fn preparation_interrupted(cancel: &mut tokio::sync::watch::Receiver<crate::RunInterrupt>) {
    loop {
        if cancel.borrow_and_update().is_interrupted() {
            return;
        }
        if cancel.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn committed_context(state: &mut LoopState, events: Vec<Event>) -> Vec<String> {
    if !events.is_empty() {
        state.boundary_context_deferred = false;
    }
    state.last_usage = None;
    state.compaction.last_usage_estimated_tokens = None;
    let mut published = Vec::new();
    for event in events {
        let operation = match &event.kind {
            event_bus::EventKind::Compaction(CompactionEvent::Compacted {
                operation_id, ..
            }) => Some(operation_id.clone()),
            _ => None,
        };
        if state.shared.bus.emit(event) > 0
            && let Some(operation) = operation
        {
            published.push(operation);
        }
    }
    published
}

fn install_prepared_context(
    state: &mut LoopState,
    prepared: crate::AgentContext,
    replaced_history: bool,
    marks: providers::cache_observation::CacheMarks,
) -> Result<(), CompactionError> {
    install_prepared_context_with(state, prepared, replaced_history, None, marks)
}

/// [`install_prepared_context`] for an idle compaction when `fence` is given: the commit
/// takes the fence right before its last durable step (the writer's COMMIT, or the swap
/// of the live context without a store), and an input that took it first wins.
fn install_prepared_context_with(
    state: &mut LoopState,
    prepared: crate::AgentContext,
    replaced_history: bool,
    fence: Option<&std::sync::Arc<crate::idle_compaction::IdleFence>>,
    marks: providers::cache_observation::CacheMarks,
) -> Result<(), CompactionError> {
    if state.interrupted().is_some() {
        return Err(CompactionError::PrepareFailed(
            "context preparation interrupted".into(),
        ));
    }
    // X: no replacement while the history ends in an SDK rejection that was not continued.
    if crate::sdk_rejection::pending(&state.context.messages, crate::sdk_rejection::Extent::Safe) {
        return Err(CompactionError::PrepareFailed(
            crate::sdk_rejection::CONTINUATION_REFUSED.into(),
        ));
    }
    if fence.is_some_and(|fence| fence.is_cancelled()) {
        return Err(CompactionError::Interrupted);
    }
    let old_directories = state.told_directories.clone();
    let old_instructions = state.allowed_instructions.clone();
    let old_rule_injections = state.project_rule_injections.clone();
    let old_pending = state.boundary_pending;
    let old_transition = state.input_selection_transition.clone();
    if let Some(transition) = &mut state.input_selection_transition {
        transition.prepared = true;
    }
    if replaced_history {
        state.told_directories.rewrite_pending = true;
        state.allowed_instructions.forget_history();
        state.project_rule_injections.forget_history();
    }
    state.boundary_pending = true;
    // A summary its user did not start uses the allowance up in the very snapshot that holds its
    // checkpoint.
    let old_allowance = state.sdk_unattended_boundary;
    let revision_before = state.context.snapshot_revision.get();
    if state.compaction.restart_summary && !state.sdk_user_origin {
        state.sdk_unattended_boundary = true;
    }
    // The evidence is saved with the context it describes and published only once that
    // commit succeeded; a failed, cancelled or fenced-out replacement leaves both untouched.
    state.cache_candidate = Some(state.cache_observation.snapshot_with(&marks));
    let persisted = match fence {
        Some(fence) => {
            crate::restore::persist_prepared_context_gated(state, &prepared, fence.clone())
        }
        None => crate::restore::persist_prepared_context(state, &prepared),
    };
    let failure = match persisted {
        Err(error) => Some(if fence.is_some_and(|fence| fence.is_cancelled()) {
            CompactionError::Interrupted
        } else {
            CompactionError::PrepareFailed(error.to_string())
        }),
        // Without a store nothing reached the writer, so the fence is taken here.
        Ok(_) if fence.is_some_and(|fence| !fence.begin_commit()) => {
            Some(CompactionError::Interrupted)
        }
        Ok(_) => None,
    };
    state.cache_candidate = None;
    if let Some(failure) = failure {
        state.told_directories = old_directories;
        state.allowed_instructions = old_instructions;
        state.project_rule_injections = old_rule_injections;
        state.boundary_pending = old_pending;
        state.input_selection_transition = old_transition;
        // A moved revision says the checkpoint was committed, whatever failed after it: the
        // allowance it used stays used.
        if state.context.snapshot_revision.get() == revision_before {
            state.sdk_unattended_boundary = old_allowance;
        }
        return Err(failure);
    }
    state.cache_observation.commit(&marks);
    state.sdk_boundary.declare_committed(
        &marks,
        prepared
            .checkpoints()
            .last()
            .map(|checkpoint| checkpoint.id.clone()),
    );
    state.context = prepared;
    Ok(())
}

fn attach_working_memory(state: &LoopState, message: &mut Message) -> Result<(), CompactionError> {
    let note = match state.runtime() {
        Some(runtime) => state
            .continuity
            .latest_note(&runtime, state.caller_run_id())
            .map_err(|error| CompactionError::PrepareFailed(error.to_string()))?,
        None => state.continuity.inherited_note.clone(),
    };
    message.content.extend(
        state
            .continuity
            .blocks(note.as_ref())
            .map_err(|error| CompactionError::PrepareFailed(error.to_string()))?,
    );
    Ok(())
}

/// Where a finished run's checkpoint carries input from, and where the raw history that stays
/// after it starts (raw indices; see [`crate::sdk_finished::bounds`]), which notice of a
/// possible duplicate rides with it, and what is known of the first request it has to fit.
#[derive(Clone, Copy)]
struct FinishedCut {
    carry_from: usize,
    raw_from: usize,
    unknown: bool,
    unanswered_first: bool,
    fit: FinishedFit,
}

/// The estimate of the new session's first request without its checkpoint, and the window it
/// has to fit.
#[derive(Clone, Copy)]
struct FinishedFit {
    outside_tokens: u64,
    window: u64,
}

/// What the SDK projection hands the checkpoint: its body, the typed data, the user input
/// that rides with the results, and the working-memory attachment counted in the budget.
struct SdkParts {
    body: String,
    data: crate::context::SdkProjection,
    carried: Vec<ContentBlock>,
    attachment: Vec<ContentBlock>,
}

/// Builds the SDK checkpoint parts for the raw `range`. The attachment is read once and
/// counted first, with the checkpoint line, so nothing is added after the size check.
/// A failure to read the note or to build the body fails the compaction, and so does a
/// latest checkpoint the projection cannot read: the projection never looks behind it.
/// The raw messages it reads again from inside the previous range get the secret check
/// that the visible projection of the compaction does not give them, before any of their
/// values is read (matched, rendered or put in an error).
fn sdk_parts(
    state: &LoopState,
    context: &crate::AgentContext,
    range: (usize, usize),
    view: Option<&Result<crate::context::TextCompactionView, &'static str>>,
    column_reserve: sdk_after_batch::Reserve,
    idle: bool,
    finished: Option<FinishedCut>,
) -> Result<SdkParts, summary::SummarizeError> {
    if let Some(Err(unreadable)) = view {
        return Err(sdk_projection::ProjectionError::UnreadableProtected(unreadable).into());
    }
    let mut scratch = Message {
        role: Role::User,
        content: Vec::new(),
    };
    attach_working_memory(state, &mut scratch).map_err(sdk_projection::ProjectionError::Note)?;
    let attachment = scratch.content;
    let checkpoint_id = format!(
        "ckpt-{}-{}",
        state.caller_run_id(),
        state.compaction.checkpoint_seq
    );
    let counted = format!("[COMPACTION CHECKPOINT {checkpoint_id}]\n").len()
        + attachment
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text.len(),
                _ => 0,
            })
            .sum::<usize>();
    let limit = usize::try_from(state.shared.compaction.max_summary_bytes).unwrap_or(usize::MAX);
    // A finished run's checkpoint also carries the notice of where its inputs come from, the input
    // since its last proved turn and, when the host cannot prove its last request was settled, the
    // notice of a possible duplicate. The byte limit does not bound them: the window check of the
    // candidate does.
    let carry = |cut: FinishedCut, form| -> Result<Vec<ContentBlock>, summary::SummarizeError> {
        let mut blocks = vec![ContentBlock::Text {
            text: sdk_projection::NOT_FROM_USER_NOTICE.to_owned(),
        }];
        let notice = if cut.unanswered_first {
            Some(sdk_projection::FIRST_REQUEST_NOTICE)
        } else {
            cut.unknown.then_some(sdk_projection::DUPLICATE_NOTICE)
        };
        if let Some(notice) = notice {
            blocks.push(ContentBlock::Text {
                text: notice.to_owned(),
            });
        }
        let is_notice = |message, block| {
            context
                .provenance
                .is_native_input(&context.messages, message, block)
                == Some(false)
        };
        blocks.extend(sdk_projection::finished_carried_blocks(
            &context.messages,
            (cut.carry_from, cut.raw_from),
            form,
            &is_notice,
        )?);
        Ok(blocks)
    };
    let finished_refusal = |error: sdk_projection::ProjectionError| match (finished, error) {
        (
            Some(_),
            error @ (sdk_projection::ProjectionError::Batch(_)
            | sdk_projection::ProjectionError::Correspondence(_)
            | sdk_projection::ProjectionError::Overflow { .. }),
        ) => sdk_projection::ProjectionError::Finished(crate::sdk_finished::inconsistent(
            &format!("a tool batch of its history cannot be recorded: {error}"),
        )),
        (_, error) => error,
    };
    // The memo has been read once and the history is located and checked once; only the build is
    // repeated. The checkpoint's share of the limit leaves the column's share out: `wanted`
    // first, and, if the checkpoint's own required part does not fit then, `required` once more.
    let mut inputs = sdk_projection::Inputs {
        messages: &context.messages,
        range,
        previous: context.latest_checkpoint(),
        budget: 0,
        counted,
        candidate_route: state.candidate_route(),
        finished: finished.map(|cut| sdk_projection::FinishedBuild {
            whole_calls_from: cut.carry_from,
        }),
    };
    let located = sdk_projection::locate(&inputs)?;
    check_messages(
        located
            .hidden_reads()
            .into_iter()
            .map(|index| (index, &context.messages[index])),
        Boundary::Compaction,
    )
    .map_err(summary::SummarizeError::Model)?;
    let mut column = column_reserve.wanted;
    let built = loop {
        let held = counted.saturating_add(column);
        // A finished run's body keeps its required rows also when nothing is left of the limit.
        let budget = match finished {
            Some(_) => Some(limit.saturating_sub(held)),
            None => limit.checked_sub(held),
        };
        let attempt = match budget {
            Some(budget) => {
                inputs.budget = budget;
                inputs.counted = held;
                sdk_projection::build(&inputs, &located)
            }
            None => Err(sdk_projection::ProjectionError::Overflow {
                required: held,
                limit,
            }),
        };
        match attempt {
            Ok(built) => break built,
            Err(sdk_projection::ProjectionError::Overflow { .. })
                if column > column_reserve.required =>
            {
                column = column_reserve.required;
            }
            Err(failure) => return Err(finished_refusal(failure).into()),
        }
    };
    let finished_blocks = match finished {
        Some(cut) => {
            let range = (cut.carry_from, cut.raw_from);
            if let Err(missing) =
                sdk_projection::calls_recorded(&context.messages, range, &built.data)
            {
                let why = match missing {
                    sdk_projection::CallsRecord::Mismatched => {
                        "a tool batch of its history does not match its results"
                    }
                    sdk_projection::CallsRecord::Omitted => "a call of its history is not recorded",
                };
                return Err(sdk_projection::ProjectionError::Finished(
                    crate::sdk_finished::inconsistent(why),
                )
                .into());
            }
            let whole = carry(cut, sdk_projection::CarryForm::Whole)?;
            // A lenient estimate of the new session's first request: when it reaches the
            // compaction threshold, the host notices are given by reference. The window check
            // of the candidate refuses what still does not fit.
            let mut content = vec![ContentBlock::Text {
                text: format!("[COMPACTION CHECKPOINT {checkpoint_id}]\n{}", built.body),
            }];
            content.extend(whole.iter().cloned());
            content.extend(attachment.iter().cloned());
            let checkpoint = Message {
                role: Role::User,
                content,
            };
            let tokens = cut
                .fit
                .outside_tokens
                .saturating_add(estimate_tokens(&[checkpoint]));
            Some(
                match threshold_decision(&state.shared.compaction, tokens, cut.fit.window) {
                    ThresholdDecision::Trigger => {
                        carry(cut, sdk_projection::CarryForm::NoticesByReference)?
                    }
                    ThresholdDecision::BelowThreshold => whole,
                },
            )
        }
        None => None,
    };
    Ok(SdkParts {
        body: built.body,
        data: built.data,
        carried: if let Some(blocks) = finished_blocks {
            blocks
        } else if idle {
            // The turn an idle checkpoint covers was answered: its input is handed on as a record
            // of answered input (with its place in the history and its state), never as the
            // latest instruction, which the new session would read as one still to be done.
            sdk_projection::answered_inputs(&context.messages, range, &context.provenance)?
        } else {
            let notice = state
                .compaction
                .batch_return_unknown
                .then(|| ContentBlock::Text {
                    text: sdk_projection::BATCH_RETURN_NOTICE.to_owned(),
                });
            notice
                .into_iter()
                .chain(sdk_projection::carried_blocks(&context.messages, range))
                .collect()
        },
        attachment,
    })
}

/// Hands the built parts to the caller's summary slot, in the shape of a summary result.
fn split_sdk(
    built: Result<SdkParts, summary::SummarizeError>,
    slot: &mut Option<SdkParts>,
) -> (
    Result<String, summary::SummarizeError>,
    Option<providers::Usage>,
) {
    match built {
        Ok(parts) => {
            let body = parts.body.clone();
            *slot = Some(parts);
            (Ok(body), None)
        }
        Err(failure) => (Err(failure), None),
    }
}

fn attach_projection_or_memory(
    state: &LoopState,
    checkpoint: &mut CompactionCheckpoint,
    built: Option<SdkParts>,
) -> Result<(), CompactionError> {
    let Some(parts) = built else {
        return attach_working_memory(state, &mut checkpoint.summary);
    };
    checkpoint.summary.content.extend(parts.carried);
    checkpoint.summary.content.extend(parts.attachment);
    checkpoint.sdk_projection = Some(parts.data);
    Ok(())
}

/// Guard skips (cooldown, below threshold, ...) are routine and not reported; only an
/// attempted compaction whose provider call or summary failed is.
fn failure_diagnostic(state: &LoopState, reason: CompactionReason, error: &str) {
    state.shared.bus.emit(Event::new(DiagnosticEvent {
        source: "compaction".into(),
        severity: DiagnosticSeverity::Warning,
        code: diagnostic_codes::COMPACTION_FAILED.into(),
        detail: format!(
            "{error}\nreason={reason:?} summarizer={:?}",
            state.shared.compaction.summarizer
        ),
        run_id: Some(state.task.run_id.to_string()),
        thread_id: None,
        call_id: None,
    }));
}

const fn error_from_guard(decision: GuardDecision) -> CompactionError {
    match decision {
        GuardDecision::Disabled => CompactionError::Disabled,
        GuardDecision::InFlight => CompactionError::InFlight,
        GuardDecision::AlreadyThisBoundary => CompactionError::AlreadyThisBoundary,
        GuardDecision::Cooldown => CompactionError::Cooldown,
        GuardDecision::BudgetExhausted => CompactionError::BudgetExhausted,
    }
}

fn first_user_text(messages: &[Message]) -> Option<&str> {
    messages
        .iter()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Compaction { .. } => {
                tracing::warn!("この処理では compaction block をスキップします");
                None
            }
            ContentBlock::Image { .. }
            | ContentBlock::Reasoning { .. }
            | ContentBlock::Anthropic { .. }
            | ContentBlock::ResponsesReasoning { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. } => None,
        })
}

/// The candidates of a model summary, one request each (see [`ModelSummarizer`]). A
/// model-switch re-summary and an explicit model are the one request they always were.
fn summary_stages(
    reason: CompactionReason,
    summarizer: &ModelSummarizer,
) -> Vec<crate::SummaryStage> {
    if reason == CompactionReason::ModelSwitch || summarizer.model_preference.is_some() {
        return vec![crate::SummaryStage::Whole];
    }
    summarizer.model.summary_stages(
        &crate::AgentInvocationContext {
            run_id: summarizer.run_id.clone(),
            category: summarizer.category.clone(),
            review_basis: summarizer.review_basis.clone(),
            purpose: event_bus::RequestPurpose::Compaction,
            ..Default::default()
        },
        summarizer.role,
    )
}
