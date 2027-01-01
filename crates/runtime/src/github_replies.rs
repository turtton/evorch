//! A lead's replies about GitHub candidates: `send` with a `reply_to` in the candidate name
//! space. A reply is not a message: it is checked against the ledger, the caller's own receipt
//! and the binding's current view, stored, and answered `recorded` or `recorded_instruction`.
//! The intake takes it from its inbox when it is live; a stopped one is never woken for it.
//! Everything returns at once while no delivery sink is declared, and no product build declares
//! one.

use serde_json::Value;
use storage::github_candidate::{
    GITHUB_CANDIDATE_PREFIX, GITHUB_INSTRUCTION_MAX_CHARS, GithubCandidateOutcome, GithubReply,
    GithubReplyRecord, GithubReplyRecorded,
};

use crate::agent_loop::LoopState;
use crate::discord_candidates::same_project;
use crate::github_delivery::GithubDeliverySink;
use crate::meta::{DispatchResult, error, success};
use crate::{AgentRuntime, Role, RunPurpose};

const SHAPE: &str = "A reply to a GitHub candidate takes exactly run_id, kind=\"reply\", reply_to and a non-empty message";
const TOO_LONG: &str = "instruction too long (max 1000 characters)";
const UNAVAILABLE: &str = "This candidate cannot be answered from this conversation";
const CONFLICT: &str = "This candidate already has a state that cannot change to that one";
const LIMIT: &str =
    "The intake already has its limit of instructions waiting; try again after it took them";

/// The reply the call spells, or why it is not one. The limit is on what the caller typed; the
/// stored instruction is its redacted text, whole.
pub(crate) fn parse_reply(input: &Value) -> Result<(String, GithubReply), &'static str> {
    let object = input.as_object().ok_or(SHAPE)?;
    let text = |key: &str| object.get(key).and_then(Value::as_str).ok_or(SHAPE);
    if object.len() != 4 || text("kind")? != "reply" {
        return Err(SHAPE);
    }
    let run_id = text("run_id")?.to_owned();
    let message = text("message")?;
    let reply = match GithubCandidateOutcome::parse(message) {
        Some(state) => GithubReply::State(state),
        None if message.trim().is_empty() => return Err(SHAPE),
        None if message.chars().count() > GITHUB_INSTRUCTION_MAX_CHARS => return Err(TOO_LONG),
        None => {
            let redactor = secret_guard::SecretRedactor::from_env();
            GithubReply::Instruction(
                secret_guard::redact_text_to_fixed_point(&redactor, message).text,
            )
        }
    };
    Ok((run_id, reply))
}

impl AgentRuntime {
    /// The candidate route of `send`: `None` when it is not this route's (no delivery sink, or
    /// no reply into the GitHub candidate name space). Otherwise the call is answered here and
    /// never becomes a message.
    pub(crate) fn github_candidate_reply(
        &self,
        state: &LoopState,
        input: &Value,
    ) -> Option<DispatchResult> {
        let sink = self.shared.github_delivery.get()?.clone();
        let reply_to = input.get("reply_to").and_then(Value::as_str)?;
        if !reply_to.starts_with(GITHUB_CANDIDATE_PREFIX) {
            return None;
        }
        Some(self.record_github_candidate_reply(state, input, reply_to, sink.as_ref()))
    }

    fn record_github_candidate_reply(
        &self,
        state: &LoopState,
        input: &Value,
        candidate_id: &str,
        sink: &dyn GithubDeliverySink,
    ) -> DispatchResult {
        let (intake_run_id, reply) = match parse_reply(input) {
            Ok(parsed) => parsed,
            Err(refusal) => return error(refusal),
        };
        let instruction = matches!(reply, GithubReply::Instruction(_));
        let Some((record, intake_thread)) =
            self.github_reply_record(state, candidate_id, intake_run_id, reply, sink)
        else {
            return error(UNAVAILABLE);
        };
        let recorded = self
            .delivery_store()
            .ok()
            .and_then(|store| store.handle.record_github_reply(record).ok());
        match recorded {
            Some(GithubReplyRecorded::Recorded) => {
                self.schedule_github_delivery(&intake_thread);
                success(if instruction {
                    "recorded_instruction"
                } else {
                    "recorded"
                })
            }
            Some(GithubReplyRecorded::Conflict) => error(CONFLICT),
            Some(GithubReplyRecorded::InstructionLimit) => error(LIMIT),
            Some(GithubReplyRecorded::Refused) | None => error(UNAVAILABLE),
        }
    }

    /// The record the caller may make, and the intake thread to tell, when the caller is the
    /// conversation root that leads the candidate's binding now. The ledger judges the rest:
    /// the receipt of this very run, the route and the intake run named. A live intake is not
    /// required.
    fn github_reply_record(
        &self,
        state: &LoopState,
        candidate_id: &str,
        intake_run_id: String,
        reply: GithubReply,
        sink: &dyn GithubDeliverySink,
    ) -> Option<(GithubReplyRecord, String)> {
        let caller = state.caller_run_id();
        self.validate_run_mutation(caller).ok()?;
        let config = state.run_config();
        let normal = state.run_role() == Role::Orchestrator
            && state.task.parent.is_none()
            && config.lane_scope.is_none()
            && matches!(config.purpose, RunPurpose::General);
        let thread = state.thread_id.clone()?;
        let root = config.project_root.as_ref()?.to_string_lossy().into_owned();
        if !normal || self.current_thread_root(&thread) != Some(caller) {
            return None;
        }
        let store = self.delivery_store().ok()?;
        if store.handle.lane_by_thread(&thread).ok()?.is_some() {
            return None;
        }
        let row = store
            .handle
            .github_candidate(candidate_id.to_owned())
            .ok()??;
        if !same_project(&root, &row.project_key) {
            return None;
        }
        let view = sink.binding_view(&row.binding_key)?;
        if view.lead_thread.as_deref() != Some(thread.as_str())
            || view.expect.generation != row.generation
        {
            return None;
        }
        Some((
            GithubReplyRecord {
                candidate_id: row.candidate_id,
                lead_thread: thread,
                lead_run_id: caller.to_string(),
                intake_run_id,
                reply,
                expect: view.expect,
                now_ns: crate::run_store::review_time_ns(),
            },
            row.intake_thread,
        ))
    }
}
