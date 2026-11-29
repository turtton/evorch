//! モデルが要求したメタ操作を AgentRuntime API へ接続する。
//!
//! dispatch と共通ヘルパーをここに置き、ハンドラは責務ごとに
//! [`compaction`] / [`delegation`] / [`escalation`] / [`messaging`] / [`runs`] /
//! [`skills`] へ分離する。

mod compaction;
mod delegation;
pub(crate) use delegation::{cleanup_delegates, spawn_delegate, wait_delegates};
mod escalation;
mod history;
mod lane_instructions;
mod lane_management;
mod lane_verification;
mod lanes;
mod ledger;
mod messaging;
mod observations;
pub(crate) use observations::Observations;
mod wait_resume;
pub(crate) use wait_resume::{RETIRED_REPLY_WAIT, resume_wait};
mod questions;
mod registry;
pub use registry::META_OPS;
pub(crate) use registry::MetaOp;
#[cfg(test)]
mod codex_lite_schema_tests;
#[cfg(test)]
mod role_tests;
mod runs;
pub(crate) use runs::drop_ignored_arguments;
pub(crate) use runs::waiting::durable_contract as wait_contract;
mod skills;
mod specs;
pub(crate) use specs::tool_spec;
pub(crate) use threads::bound_result as bound_thread_result;
pub use threads::{HOST_SEARCH_MAX_LIMIT, HostSearchIndex, HostThreadHit, HostThreadSearch};
mod threads;

use agents::Role;
use serde::Deserialize;
use tools::ToolResult;

use crate::RunId;
use crate::agent_loop::LoopState;
use crate::escalation::EscalationMemo;

/// dispatch が run ループへ返す終端指示。
pub(crate) enum Terminal {
    /// run を継続する。
    Continue,
    /// 最終テキストを公開して run を正常終端させる (finish meta-op)。
    Finish(String),
    /// メモ記録済みのまま run をエスカレーション終端させる (handoff_to_lane meta-op)。
    Escalate(Box<EscalationMemo>),
}

pub(crate) struct DispatchResult {
    pub(crate) result: ToolResult,
    /// Legacy owner preview, for the live completion event only.
    pub(crate) live_content: Option<Box<str>>,
    pub(crate) terminal: Terminal,
    pub(crate) observations: Observations,
}

impl DispatchResult {
    fn set_legacy_preview(&mut self, content: String) {
        if content != self.result.content {
            self.result.note_agent_redactions(true);
            self.live_content = Some(content.into_boxed_str());
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EmptyArgs {}

#[derive(Deserialize)]
struct FinishArgs {
    result: String,
}

pub(crate) async fn dispatch(
    state: &mut LoopState,
    name: &str,
    input: serde_json::Value,
) -> DispatchResult {
    let Some(runtime) = state.runtime() else {
        return error("runtime is unavailable");
    };
    let Some(op) = MetaOp::from_name(name) else {
        return error(format!("unknown meta-op: {name}"));
    };
    if matches!(op, MetaOp::Wait | MetaOp::Delegate) {
        state.activity(event_bus::RunActivity::Children);
    }
    let mut dispatch = op.handle(state, &runtime, input).await;
    dispatch.result = bound_thread_result(name, dispatch.result);
    dispatch
}

fn finish(
    state: &LoopState,
    runtime: &crate::AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    let args = match parse::<FinishArgs>(input) {
        Ok(args) => args,
        Err(message) => return error(message),
    };
    if state
        .shared
        .executor
        .has_unobserved_shell_jobs(&state.caller_run_id().to_string())
    {
        return error(
            "Shell jobs are still running. Poll their results or stop them before finishing.",
        );
    }
    if let Err(error) = state.user_question_completion_check() {
        return self::error(error);
    }
    match runtime.pending_direct_child_questions(state.caller_run_id()) {
        Ok(children) if !children.is_empty() => {
            return error(format!(
                "Direct children need answers: {}. Use subagent_questions, then answer_subagent_question or ask_user.",
                children
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        Ok(_) => {}
        Err(reason) => return error(reason),
    }
    DispatchResult {
        observations: Observations::default(),
        result: ToolResult::success(&args.result),
        live_content: None,
        terminal: Terminal::Finish(args.result),
    }
}

pub(super) fn parse<T: for<'de> Deserialize<'de>>(input: serde_json::Value) -> Result<T, String> {
    serde_json::from_value(input).map_err(|parse_error| format!("invalid arguments: {parse_error}"))
}

pub(super) fn parse_role(name: &str) -> Result<Role, String> {
    match name.to_ascii_lowercase().as_str() {
        "orchestrator" => Ok(Role::Orchestrator),
        "explorer" => Ok(Role::Explorer),
        "worker" => Ok(Role::Worker),
        "reviewer" => Ok(Role::Reviewer),
        "web_researcher" | "webresearcher" => Ok(Role::WebResearcher),
        "planner" => Ok(Role::Planner),
        "advisor" | "oracle" => Ok(Role::Advisor),
        "multimodallooker" | "multimodal_looker" => Ok(Role::MultimodalLooker),
        "evaluator" => Ok(Role::Evaluator),
        _ => Err(serde_json::json!({
            "code": "unknown_role",
            "role": name,
            "message": format!("unknown role: {name}")
        })
        .to_string()),
    }
}

/// Reject categories that are not exposed by the public worker/reviewer delegation contract.
pub(super) fn parse_category(name: &str) -> Result<config::agent_categories::CategoryId, String> {
    config::agent_categories::CategoryId::parse(name)
        .filter(|category| category.public_guidance().is_some())
        .ok_or_else(|| format!("unknown category: {name}"))
}

pub(crate) fn parse_run_id(value: &str) -> Result<RunId, String> {
    value
        .parse::<RunId>()
        .map_err(|_| format!("invalid run_id: {value}"))
}

pub(super) fn serialize(value: &impl serde::Serialize) -> DispatchResult {
    match serde_json::to_string(value) {
        Ok(json) => {
            let mut dispatch = success(json);
            dispatch.result.mark_structured_tail();
            dispatch
        }
        Err(serialize_error) => error(format!("serialization failed: {serialize_error}")),
    }
}

pub(super) fn success(content: impl Into<String>) -> DispatchResult {
    DispatchResult {
        observations: Observations::default(),
        result: ToolResult::success(content),
        live_content: None,
        terminal: Terminal::Continue,
    }
}

pub(super) fn error(content: impl Into<String>) -> DispatchResult {
    DispatchResult {
        observations: Observations::default(),
        result: ToolResult::error(content),
        live_content: None,
        terminal: Terminal::Continue,
    }
}

#[cfg(test)]
mod private_category_tests {
    #[test]
    fn normal_delegation_reserves_internal_categories() {
        assert_eq!(
            super::parse_category("plan-review").unwrap(),
            config::agent_categories::CategoryId::PlanReview
        );
        for name in ["lesson", "lesson_review", "tool-execution"] {
            assert!(super::parse_category(name).is_err());
        }
    }
}

#[cfg(test)]
mod result_tests {
    #[test]
    fn meta_json_without_secrets_is_byte_identical_after_preparation() {
        let marker = ["<", "system-reminder>"].concat();
        let value = serde_json::json!({"items":["日本語\nquoted", marker], "size":2});
        let expected = serde_json::to_string(&value).unwrap();
        let prepared = super::serialize(&value).result.prepare_for_agent();
        assert_eq!(prepared.content, expected);
        assert!(!prepared.has_agent_redactions());
    }
}
