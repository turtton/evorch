//! The continuation of a root run that had finished (Done, Error or Stopped) after the Claude
//! Agent SDK backend answered it, or before any answer to its first SDK request was adopted,
//! when its user sends it a message or presses Continue (empty composer) on it, or, for a lane
//! root the backend answered, when an input of its lead wakes it (ADR 0048, host summary
//! boundary of a finished run).
//!
//! The run's SDK session ended with it. What continues it is one host summary that starts a new
//! session, made from the host's own record of the run. This module holds what that needs to
//! decide from the saved history alone: the host's proof that a turn was complete, where the
//! summary's carried input starts and where the current input starts, whether the user's
//! confirmation names the input the host accepted, and the words every refusal says. The marks
//! that keep the run from being started another way live in the provider; the entry points are
//! in `runtime::chat_restore`; the summary itself is `compaction::compact_finished`.

use providers::provider::claude_agent_sdk::{AcceptedInput, PendingView, verify_staged_redo};
use providers::sdk_boundary::{FinishedPhase, RedoEvidence};
use providers::{ContentBlock, Message, Role};

use crate::restore::{conversation_end, conversation_len};
use crate::{AgentContext, CompactionCheckpoint};

/// What lets a finished run continue: the message its user sent, the user's explicit
/// Continue (empty composer) where no refusal is held, which supplies the host's fixed input,
/// that Continue confirming the stop that refused such a message or input, that Continue on a
/// continuation that was started and never taken over, which it redoes, or a lane delivery
/// that carries an input of the lane root's lead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Basis {
    Input,
    Continue,
    Confirmed(u64),
    Lane,
    Redo,
}

/// What the restore of a [`Basis::Continue`] does with the fixed input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContinueInput {
    /// The fixed input is added to the history, once.
    Append,
    /// The run already holds the host's own Continue input, which is taken up unchanged.
    Retake,
}

/// The prefix of the host's ID of a Continue input. A client may use it for a message too, so
/// it proves nothing by itself.
pub(crate) const CONTINUE_INPUT_PREFIX: &str = "continue-input:";

/// The one fixed input of the user's Continue on a finished run.
pub(crate) const CONTINUE_INPUT: &str = "[Continue] The user pressed Continue without a message: continue the existing request from where it stopped. This grants no new permission or approval; approvals earlier in this conversation are history. Check whether an operation with external side effects was already done before repeating it.";

/// Whether `input` has the form of a Continue input (the ID's prefix and the fixed text's
/// digest). A cheap first look only: an ordinary message can have the same form.
#[must_use]
pub(crate) fn is_continue_text(input: &AcceptedInput) -> bool {
    input.prompt_id.starts_with(CONTINUE_INPUT_PREFIX)
        && input.text_digest == AcceptedInput::digest_of(CONTINUE_INPUT)
}

impl crate::restore::RestoredState {
    /// Adds the fixed input of a Continue to the history, as a block the host generated.
    pub(crate) fn append_continue_input(&mut self) {
        let at = self.messages.len();
        self.messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: CONTINUE_INPUT.into(),
            }],
        });
        self.provenance.generated_since(&self.messages, at);
        // The saved turn no longer ends the history: the loop goes to the summary instead of
        // waiting for input.
        self.turn_completed = false;
        debug_assert!(
            self.responses_replay
                .validate(&self.messages, &self.checkpoints)
                .is_ok()
        );
    }
}

/// Whether the loop of a continued run receives a lane input before its summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneAccept {
    None,
    OnReceipt,
}

/// The one redo of a started continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RedoPlan {
    /// The place, among the run's checkpoints, of the one the started boundary committed, if
    /// it committed it: the latest one.
    pub(crate) aborted: Option<usize>,
    /// The record the run's input was verified against.
    pub(crate) evidence: RedoEvidence,
}

/// What the loop of a continued finished run takes with it to its summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FinishedPlan {
    pub(crate) phase: FinishedPhase,
    /// The host cannot prove the run's last SDK request was settled.
    pub(crate) unknown: bool,
    /// The last point (messages, System excluded) the host proved a turn complete.
    pub(crate) completed: Option<usize>,
    pub(crate) lane: LaneAccept,
    pub(crate) redo: Option<RedoPlan>,
    /// Set for [`Basis::Continue`] alone.
    pub(crate) continue_input: Option<ContinueInput>,
    /// No answer to the run's first SDK request was adopted into its history: there is no
    /// settled history, only input that may already have been processed.
    pub(crate) unanswered_first: bool,
}

/// Why a lane root that a lane input woke was not continued, as its lead is told. Each report
/// is a fixed text: the error itself stays on the root and in the diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaneContinuationFailure {
    StopUnconfirmed,
    StopUnreadable,
    NotReceived,
    Refused,
}

impl LaneContinuationFailure {
    /// `committed` says whether the input's receipt was committed: after it, the input has
    /// been received whatever refused the continuation.
    #[must_use]
    pub(crate) fn classify(committed: bool, reason: &str) -> Self {
        use providers::provider::claude_agent_sdk::{STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG};
        if !committed {
            Self::NotReceived
        } else if reason.contains(STOP_UNREADABLE_TAG) {
            Self::StopUnreadable
        } else if reason.contains(STOP_UNCONFIRMED_TAG) {
            Self::StopUnconfirmed
        } else {
            Self::Refused
        }
    }

    /// The lead's report. Why, and what to do next, are within its first 256 bytes.
    #[must_use]
    pub(crate) const fn summary(self) -> &'static str {
        match self {
            Self::StopUnconfirmed => {
                "Lane root not continued: its old Claude Agent SDK processes are not confirmed stopped, so nothing was sent; your input stays in its conversation. Once they are gone, press Continue on the lane's root (empty composer), or send the input again."
            }
            Self::StopUnreadable => {
                "Lane root not continued: the records of its old Claude Agent SDK processes cannot be read, so nothing was sent; your input stays in its conversation. Inspect the root's diagnostic, then send the input again."
            }
            Self::NotReceived => {
                "Lane root not continued: the input it was woken for was not received, so nothing was sent. An input still pending is delivered again; otherwise send it again."
            }
            Self::Refused => {
                "Lane root not continued: the host summary that would continue it on the Claude Agent SDK backend was refused, so nothing was sent; your input stays in its conversation. See the root's diagnostic; send the input again or open a new lane."
            }
        }
    }
}

/// The end of a woken lane root whose input was received and whose continuation was then
/// refused. `guidance` is what the user can do about a stop that is not confirmed.
#[must_use]
pub(crate) fn refused_lane_input(run: &str, error: &str, guidance: &str) -> String {
    let mut text = format!(
        "{run} could not be continued on the Claude Agent SDK backend for a lane input: its continuation was refused ({error}).{guidance} The lane input stays in this conversation and nothing was sent for it; no tool was run again."
    );
    if error.contains(providers::provider::claude_agent_sdk::STOP_UNCONFIRMED_TAG) {
        text.push_str(" Once the old processes are gone, press Continue with an empty composer on the root: it continues that input as it stands; the lead can also send its input again.");
    }
    text
}

/// The end of a woken lane root that did not receive its input.
#[must_use]
pub(crate) fn lane_input_not_received(run: &str) -> String {
    format!(
        "{run} was not continued on the Claude Agent SDK backend: the lane input it was woken for was not received, so nothing was sent and no tool was run again. An input still pending is delivered again; otherwise the lead sends it again."
    )
}

/// Where the checkpoint `id` of a started boundary is among the run's `checkpoints`: `None`
/// if the host did not commit it.
///
/// # Errors
/// A later checkpoint follows it, so the history it was made over is not the run's any more.
pub(crate) fn aborted_checkpoint(
    checkpoints: &[CompactionCheckpoint],
    id: &str,
) -> Result<Option<usize>, &'static str> {
    match checkpoints
        .iter()
        .position(|checkpoint| checkpoint.id == id)
    {
        None => Ok(None),
        Some(index) if index + 1 == checkpoints.len() => Ok(Some(index)),
        Some(_) => Err("a later checkpoint follows the one of the started boundary"),
    }
}

/// Proves that `context` is the history the started boundary of `run` was made over: the view
/// before its checkpoint and, if the host committed it, the view with it. Nothing is changed.
///
/// # Errors
/// Why it is not.
pub(crate) fn verify_redo(context: &AgentContext, run: &str, redo: RedoPlan) -> Result<(), String> {
    let Some(index) = redo.aborted else {
        return verify_staged_redo(run, redo.evidence, "", &context.visible_messages(), None);
    };
    let mut without = context.clone();
    let checkpoint = without
        .set_aside_checkpoint(index)
        .ok_or("the checkpoint of the started boundary is not the latest one")?;
    verify_staged_redo(
        run,
        redo.evidence,
        &checkpoint.id,
        &without.visible_messages(),
        Some(&context.visible_messages()),
    )
}

#[must_use]
pub(crate) fn phase_of(terminal_phase: &str) -> Option<FinishedPhase> {
    match terminal_phase {
        "Done" => Some(FinishedPhase::Done),
        "Error" => Some(FinishedPhase::Error),
        "Stopped" => Some(FinishedPhase::Stopped),
        _ => None,
    }
}

/// Whether the run's last request is known to have been settled: what the provider recorded
/// about it, else (nothing recorded) only the host's own proof of a completed turn.
#[must_use]
pub(crate) fn last_request_unknown(run_id: &str, completed: Option<usize>) -> bool {
    use providers::provider::claude_agent_sdk::{LastRequest, last_request_evidence};
    match last_request_evidence(run_id) {
        LastRequest::Settled => false,
        LastRequest::Unsettled => true,
        LastRequest::NoEvidence => completed.is_none(),
    }
}

fn has_block(message: &Message, matches: impl Fn(&ContentBlock) -> bool) -> bool {
    message.content.iter().any(matches)
}

pub(crate) fn has_tool_use(message: &Message) -> bool {
    has_block(message, |block| {
        matches!(block, ContentBlock::ToolUse { .. })
    })
}

pub(crate) fn has_tool_result(message: &Message) -> bool {
    has_block(message, |block| {
        matches!(block, ContentBlock::ToolResult { .. })
    })
}

/// A user message that holds neither a tool call nor a tool result: the purpose, an input the
/// user sent or a notice the host recorded.
pub(crate) fn is_plain_user(message: &Message) -> bool {
    message.role == Role::User && !has_tool_use(message) && !has_tool_result(message)
}

fn non_system(messages: &[Message]) -> impl Iterator<Item = &Message> {
    messages
        .iter()
        .filter(|message| message.role != Role::System)
}

/// The host's proof that the saved history ends a completed turn, read from the saved record
/// before a notice or the new input is added to it: the descriptor's `completed_turn_end` is
/// exactly the saved length and the history ends in an assistant message that calls no tool.
/// Done alone proves nothing: a turn can end in Done with the record of its completion lost.
/// The proof is the position (messages, System excluded) the turn ended at.
#[must_use]
pub(crate) fn prove_completion(
    saved: &[Message],
    completed_turn_end: Option<usize>,
) -> Option<usize> {
    (completed_turn_end == Some(saved.len())
        && saved
            .last()
            .is_some_and(|last| last.role == Role::Assistant && !has_tool_use(last)))
    .then(|| conversation_len(saved))
}

/// The tool batch with which a run ended its own turn by calling `finish`, as raw indices of
/// the history: the assistant message that holds the calls, and the end of the final text the
/// host added for the finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FinishBatch {
    pub(crate) batch_at: usize,
    pub(crate) end: usize,
}

/// Whether the history ends in a whole tool batch closed by a successful `finish`: the last
/// message is the assistant's one text, every call of the last assistant message before it has
/// exactly one result and nothing but those results stands between them, and exactly one
/// `finish` of them succeeded, with that very text as its result.
#[must_use]
pub(crate) fn finish_batch(saved: &[Message]) -> Option<FinishBatch> {
    let (last, before) = saved.split_last()?;
    let [ContentBlock::Text { text }] = last.content.as_slice() else {
        return None;
    };
    if last.role != Role::Assistant {
        return None;
    }
    let batch_at = before
        .iter()
        .rposition(|message| message.role == Role::Assistant)?;
    let mut calls = std::collections::HashMap::new();
    for block in &before[batch_at].content {
        if let ContentBlock::ToolUse { id, name, input } = block
            && calls.insert(id.as_str(), (name.as_str(), input)).is_some()
        {
            return None;
        }
    }
    if calls.is_empty() {
        return None;
    }
    let mut results = std::collections::HashMap::new();
    for message in &before[batch_at + 1..] {
        if message.role != Role::User || message.content.is_empty() {
            return None;
        }
        for block in &message.content {
            let ContentBlock::ToolResult {
                tool_call_id,
                is_error,
                ..
            } = block
            else {
                return None;
            };
            if !calls.contains_key(tool_call_id.as_str())
                || results.insert(tool_call_id.as_str(), *is_error).is_some()
            {
                return None;
            }
        }
    }
    if results.len() != calls.len() {
        return None;
    }
    let mut finished = calls
        .iter()
        .filter(|(id, (name, _))| *name == "finish" && results.get(*id) == Some(&false));
    let (_, (_, input)) = finished.next()?;
    (finished.next().is_none()
        && input.get("result").and_then(serde_json::Value::as_str) == Some(text.as_str()))
    .then_some(FinishBatch {
        batch_at,
        end: saved.len(),
    })
}

/// The host's proof, from the history alone, that a run saved as Done ended its turn with its
/// own `finish`: the position (messages, System excluded) the turn ended at. Done alone proves
/// nothing, and a saved record's `completed_turn_end` is not set by a `finish`.
#[must_use]
pub(crate) fn prove_finish_end(saved: &[Message], terminal_phase: &str) -> Option<usize> {
    (terminal_phase == "Done" && finish_batch(saved).is_some()).then(|| conversation_len(saved))
}

/// The host's proof that the saved record of a finished run ends a turn: a completed text turn
/// ([`prove_completion`]), else the run's own `finish` ([`prove_finish_end`]).
#[must_use]
pub(crate) fn finished_completion(
    saved: &[Message],
    completed_turn_end: Option<usize>,
    terminal_phase: &str,
) -> Option<usize> {
    prove_completion(saved, completed_turn_end).or_else(|| prove_finish_end(saved, terminal_phase))
}

/// The completion point a lead input may continue a finished lane root from, if there is one.
/// A mark the run already holds (`held`) is the same boundary, not yet started, taken up again:
/// the proof of its first attempt stands, whatever the phase is now. Without one, only a run that
/// ended Done with a proven end is settled: an Error or Stopped root needs its user.
#[must_use]
pub(crate) fn lane_settlement(
    held: Option<&PendingView>,
    saved: &[Message],
    completed_turn_end: Option<usize>,
    terminal_phase: &str,
) -> Option<usize> {
    match held {
        Some(held) => held.completed,
        None if terminal_phase == "Done" => {
            finished_completion(saved, completed_turn_end, terminal_phase)
        }
        None => None,
    }
}

/// Why a lead input does not continue a finished lane root with no proven completed turn. As the
/// lead is shown it (after the report's own opening words) it is within 256 bytes.
pub(crate) const LANE_UNSETTLED: &str = "this run was served by the Claude Agent SDK backend and has finished without a turn proven complete, so a lead input cannot continue it; the user must press Continue or send a message on the root (nothing was sent now)";

/// Why a lead input does not continue a finished lane root while a close stands for its lane.
/// At most 219 bytes, so that the lead is shown all of it.
pub(crate) const LANE_CLOSED: &str = "this run's lane is closed, so a lead input does not continue the finished root; the user must press Continue or send a message on the root (nothing was sent now)";

/// Why a lane input does not continue a finished lane root when its lane is detached, or when
/// an input it would deliver, or the lane's oldest queued instruction, is not proven to come
/// from the lane's current lead and management. At most 219 bytes.
pub(crate) const LANE_STALE: &str = "a lane input for this run is not proven to come from its lane's current lead and management, or the lane is detached; the user must press Continue or send a message on the root (nothing was sent now)";

/// Whether a proof of completion (`completed`, messages without System) still names, in
/// `messages`, the end of a turn: the history has that many messages, and the last of them is an
/// assistant message that calls no tool.
#[must_use]
pub(crate) fn completion_holds(messages: &[Message], completed: usize) -> bool {
    completed >= 1
        && completed <= conversation_len(messages)
        && non_system(messages)
            .nth(completed - 1)
            .is_some_and(|message| message.role == Role::Assistant && !has_tool_use(message))
}

/// Whether every first SDK answer the run adopted (`@first-sdk-end`) is in the saved history: at
/// a place the history has, and an assistant message. A run whose first answer was an
/// interrupted tool batch has its answer omitted from the saved history, and no summary of it
/// can start a new session.
#[must_use]
pub(crate) fn first_answer_saved(saved: &[Message], pins: &[crate::RoutePinRecord]) -> bool {
    let ends: Vec<usize> = pins
        .iter()
        .filter(|pin| pin.chain == crate::compose::backend::FIRST_SDK_END_PIN_CHAIN)
        .map(|pin| pin.position)
        .collect();
    let len = conversation_len(saved);
    !ends.is_empty()
        && ends.iter().all(|end| {
            (1..=len).contains(end)
                && non_system(saved)
                    .nth(end - 1)
                    .is_some_and(|message| message.role == Role::Assistant)
        })
}

/// Where the summary's carried input starts (raw index): the latest of the point the host
/// proved a turn complete, the end of the latest checkpoint and the message after the purpose.
/// Nothing before it is quoted again: what a checkpoint hid stays hidden, and what the proof
/// covers was answered.
#[must_use]
pub(crate) fn carry_start(
    messages: &[Message],
    checkpoint_end: Option<usize>,
    completed: Option<usize>,
) -> usize {
    let purpose = messages
        .iter()
        .position(is_plain_user)
        .map_or(0, |index| index + 1);
    let proven = completed.and_then(|completed| conversation_end(messages, completed));
    [Some(purpose), proven, checkpoint_end]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0)
}

/// Where the current input starts (raw index): after the last assistant message and the last
/// message that holds a tool result, and not before `carry`. Everything from here on is user
/// input the new session has not answered; the summary's carried input ends here.
#[must_use]
pub(crate) fn raw_from(messages: &[Message], carry: usize) -> usize {
    let after_assistant = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant)
        .map_or(0, |index| index + 1);
    let after_result = messages
        .iter()
        .rposition(has_tool_result)
        .map_or(0, |index| index + 1);
    carry.max(after_assistant).max(after_result)
}

/// The raw range of the history a finished run's checkpoint takes input from: from
/// [`carry_start`] to the start of the current input ([`raw_from`]), which stays raw after it.
/// A run whose first request got no adopted answer keeps only its first input raw: a checkpoint
/// cannot be empty, so everything after that input is inside it.
#[must_use]
pub(crate) fn bounds(
    messages: &[Message],
    checkpoint_end: Option<usize>,
    plan: &FinishedPlan,
) -> (usize, usize) {
    let carry = carry_start(messages, checkpoint_end, plan.completed);
    let end = if plan.unanswered_first {
        messages.len()
    } else {
        raw_from(messages, carry)
    };
    (carry, end)
}

/// Whether the history holds user input the new session has not answered, in the raw tail or,
/// for a run whose first request got no adopted answer, after its first input.
#[must_use]
pub(crate) fn delivers_input(
    messages: &[Message],
    checkpoint_end: Option<usize>,
    plan: &FinishedPlan,
) -> bool {
    let (carry, end) = bounds(messages, checkpoint_end, plan);
    input_follows(messages, if plan.unanswered_first { carry } else { end })
}

/// Whether the history holds user input from `raw_from` on: what the new session is given as
/// its current input.
#[must_use]
pub(crate) fn input_follows(messages: &[Message], raw_from: usize) -> bool {
    messages.get(raw_from..).is_some_and(|tail| {
        non_system(tail).any(is_plain_user) && non_system(tail).all(is_plain_user)
    })
}

/// Whether the history still holds, where the host put it, the input that was accepted: the
/// `position`-th message (System excluded) is a user message of that one text, and it is not
/// before the current input's start (`carry`'s `raw_from`).
#[must_use]
pub(crate) fn input_in_place(messages: &[Message], input: &AcceptedInput, raw_from: usize) -> bool {
    let at_or_after = messages
        .get(..raw_from)
        .is_some_and(|before| input.position >= conversation_len(before));
    at_or_after
        && non_system(messages)
            .nth(input.position)
            .is_some_and(|message| {
                is_plain_user(message)
                    && matches!(
                        message.content.as_slice(),
                        [ContentBlock::Text { text }]
                            if AcceptedInput::digest_of(text) == input.text_digest
                    )
            })
}

const WAS_SERVED: &str = "this run was served by the Claude Agent SDK backend and";

/// Why a finished run is not continued by a delivery that is neither a message of its user nor
/// an input of a lane root's lead nor, for a child, a send of its parent (another lane wake, a
/// retained wait, a report held for a child): its SDK session ended with it.
pub(crate) const BLOCKED: &str = "this run was served by the Claude Agent SDK backend and has finished; its SDK session ended with it. Send a message to the root conversation or press Continue there (nothing was sent now), or start a new run or thread";

/// A restore refused over a continuation that was started and never taken over, on a finished
/// record: only the user's Continue on the root goes on.
pub(crate) const STAGED_REFUSED: &str = "this run's continuation was started, but its new Claude Agent SDK session never took the run over; this request was not accepted and nothing was sent. Press Continue with an empty composer on the root: it redoes the continuation once from the host's own record, after confirming that the old processes are gone (its input is marked as a possible duplicate)";

/// The same, for a run with no adopted answer to its first SDK request whose started
/// continuation the host committed: the first-request gate refuses it, so no Continue redoes it.
pub(crate) const UNANSWERED_NOT_REDONE: &str = "this run's continuation was started, but its new Claude Agent SDK session never took the run over, and it cannot be redone: no answer to the run's first SDK request is in its history and the host already committed the continuation's checkpoint. Nothing was done now: no session or summary was started, nothing was sent to the model and no tool was run again. Start a new run or thread (its history stays readable)";

/// The redo of a started continuation was refused. Only a refusal for an unconfirmed stop is
/// known to have left the record as it was.
#[must_use]
pub(crate) fn refused_redo(run: &str, error: &str, unconfirmed: bool) -> String {
    if unconfirmed {
        format!(
            "{run} was not redone: the old session's stop could not be confirmed ({error}). Nothing was sent and no tool was run again; the started continuation's record is unchanged, and a message is not accepted for it. Once the old processes are gone, press Continue with an empty composer on the root to redo it."
        )
    } else {
        format!(
            "{run} was not redone on the Claude Agent SDK backend ({error}). Nothing was sent for it and no tool was run again."
        )
    }
}

/// The same, while the end of the run's session is still being carried out.
pub(crate) const RELEASING: &str = "this run was served by the Claude Agent SDK backend and has just finished; its SDK session is still being released, and nothing was sent. Send the message again in a moment, or start a new run or thread";

/// A finished run's history is not continued under a new run ID.
pub(crate) const NEW_RUN: &str = "this run was served by the Claude Agent SDK backend and has finished; its history is not continued under a new run ID, and nothing was sent. Send a message to the thread's root conversation itself to continue it, or start a new run or thread";

/// A resume without a message that neither continues the finished run nor confirms the refusal
/// it holds.
pub(crate) const UNCONFIRMED_CONTINUE: &str = "this run was served by the Claude Agent SDK backend and has finished; this resume was not your Continue on the finished root (a Continue pressed while the run was still stopping only confirms a stop refusal it showed, and an internal resume continues nothing), or the stop refusal it confirms is no longer the one the root holds, and nothing was sent. Press Continue with an empty composer on the root again, or send a message to it; the messages already sent stay in it and are continued with it";

/// The run finished before its first SDK request was answered.
pub(crate) fn first_request_unproven(new_run: bool) -> String {
    let mut reason = format!(
        "{WAS_SERVED} finished before its first SDK request was answered; evorch cannot prove whether that request was sent, so the run is not started afresh and nothing was sent. Start a new run or thread (its history stays readable)"
    );
    if new_run {
        reason.push_str(" Its history is not continued under a new run ID either.");
    }
    reason
}

/// The run's first SDK answer is not in its saved history.
pub(crate) const FIRST_ANSWER_UNSAVED: &str = "this run's first Claude Agent SDK answer is not provably in its saved history (it may have been an interrupted tool batch), so no summary of it can start a new session, and nothing was sent; no tool was run again. Start a new run or thread (its history stays readable)";

/// The saved records of the run do not agree with what the continuation needs.
pub(crate) fn inconsistent(detail: &str) -> String {
    format!(
        "{WAS_SERVED} has finished, but its records do not allow a continuation ({detail}), so nothing was sent and no tool was run again. Start a new run or thread (its history stays readable)"
    )
}

/// No user input follows the run's settled history, when its continuation starts.
#[must_use]
pub(crate) fn no_input_follows(run: &str) -> String {
    format!(
        "{run} was not continued on the Claude Agent SDK backend: no user input follows its settled history, so nothing was sent and no tool was run again. Send a message to the root conversation to continue it."
    )
}

/// The first request of the new session would not fit the context window, even with the host
/// notices of the summary given by reference.
#[must_use]
pub(crate) fn does_not_fit(run: &str, tokens: u64, window: u64) -> String {
    format!(
        "{run} could not be continued on the Claude Agent SDK backend: the first request of its new session is estimated at {tokens} tokens, which does not fit the context window of {window} tokens, so nothing was sent and no tool was run again. Start a new run or thread and include what is still needed (its history stays readable)."
    )
}

/// A parent's send to its finished child while the stop of the child's old session cannot be
/// confirmed: nothing was recorded, and the parent sends again.
#[must_use]
pub(crate) fn child_stop_unconfirmed(run: &str, refusal: &str) -> String {
    format!(
        "{run} was not continued on the Claude Agent SDK backend: {refusal} Nothing was sent and the message was not recorded in the run; no tool was run again. Send it again from this parent once the old processes are gone; if it keeps being refused for the same reason, start a new run (its history stays readable)."
    )
}

/// The host summary that continues a finished child was refused: the parent's message is in the
/// child's history, and the parent's next one takes it along.
#[must_use]
pub(crate) fn refused_child_summary(run: &str, error: &str, guidance: &str) -> String {
    format!(
        "{run} could not be continued on the Claude Agent SDK backend: the host summary that starts a new SDK session for this finished run was refused ({error}).{guidance} The parent's message stays in this run's history and nothing was sent for it; no tool was run again. The parent's next message continues the run with every message it holds, once the old session's stop can be confirmed."
    )
}

/// The host summary that continues the run was refused. `guidance` is what the user can do
/// about a stop that is not confirmed; `unconfirmed` says it is that refusal.
#[must_use]
pub(crate) fn refused_summary(run: &str, error: &str, guidance: &str, unconfirmed: bool) -> String {
    let mut text = format!(
        "{run} could not be continued on the Claude Agent SDK backend: the host summary that starts a new SDK session for this finished run was refused ({error}).{guidance} Your input (message or Continue) stays in this conversation and nothing was sent for it; no tool was run again."
    );
    if unconfirmed {
        text.push_str(" Once the old processes are gone, press Continue with an empty composer on the root: it continues that message as it stands; if that is refused, send a message again and both are continued.");
    }
    text
}

#[cfg(test)]
mod tests;
