//! What the two tests of the `eval_start` catalog change (`[eval_candidate]`) share: the whole
//! definition of the build before it, written out and never derived from the current one.
//! Included by `cache_preservation_e2e` and `claude_agent_sdk_restart`.
#![allow(dead_code)]

use std::sync::Arc;

use providers::ToolSpec;
use serde_json::{Value, json};
use tools::Tool;

use crate::evaluator_report_fixture::OldWords;

pub const START: &str = "eval_start";

/// `eval_start`'s description before `[eval_candidate]` existed.
pub const PREDECESSOR_DESCRIPTION: &str = "Start an evaluation of a candidate overlay on a pinned sample, optionally with other samples as regression checks. It needs no user approval: it starts at once, and its result carries user_cost_summary (the cost estimate, the budget's conversion to money, what is billed outside it and the stop conditions), which you tell the user in the conversation. Each sample replays in the background. After telling the user the group and the cost, call wait with no arguments: it returns when the group ends, with the group id to read once with eval_report, and a notice also arrives. Check eval_report for progress only when you need it; never call it repeatedly to detect completion. Defaults: repeat eval.repeat_target for the sample, eval.repeat_regression for regression samples.";

/// `candidate`'s description before `[eval_candidate]` existed.
pub const PREDECESSOR_CANDIDATE: &str = "The candidate overlay as TOML, merged over the user's configuration and the common overlay. With a role_profile active, change role_profiles.<name> rather than agents or routing; eval, tools and comment_checker cannot change. A candidate must change something both sides do not share, and cannot change a role's model together with a tool description.";

/// `eval_start`'s input before `[eval_candidate]` existed.
pub fn predecessor_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "thread_id": {"type": "string", "minLength": 1, "description": "The pinned sample the evaluation is about."},
            "candidate": {"type": "string", "minLength": 1, "description": PREDECESSOR_CANDIDATE},
            "common": {"type": "string", "minLength": 1, "description": "An overlay both the baseline and the candidate run under, as TOML: only agents, routing, role_profile and role_profiles. Use it to fix the model under evaluation on both sides."},
            "regression_thread_ids": {"type": "array", "items": {"type": "string", "minLength": 1}, "description": "Other pinned samples the candidate must not make worse."},
            "repeat": {"type": "integer", "minimum": 1},
            "regression_repeat": {"type": "integer", "minimum": 1},
        },
        "required": ["thread_id", "candidate"],
        "additionalProperties": false,
    })
}

/// The catalog of the build before this change: the successor's with that `eval_start`.
pub fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let mut old = successor.to_vec();
    let start = old
        .iter_mut()
        .find(|tool| tool.name == START)
        .expect("eval_start is in the Evaluator's catalog");
    start.description = PREDECESSOR_DESCRIPTION.into();
    start.description_overridden = false;
    start.input_schema = predecessor_schema();
    old
}

/// `tools` as the build before this change offered them.
pub fn predecessor_tools(tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
    tools
        .into_iter()
        .map(|tool| match tool.name() {
            START => Arc::new(OldWords::new(
                tool,
                PREDECESSOR_DESCRIPTION.to_owned(),
                predecessor_schema(),
            )) as Arc<dyn Tool>,
            _ => tool,
        })
        .collect()
}
