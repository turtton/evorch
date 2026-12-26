//! A test model for the automatic shell review (#2035).
//!
//! It knows only the commands a test registers, and approves one only when the instruction it was
//! sent states the rule that approval rests on and the payload names that command. It is a test
//! double: it proves what reaches the reviewer and what the host does with the answer, and says
//! nothing about how a real model decides.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use agents::Role;
use async_trait::async_trait;
use providers::{
    ChatResponse, ContentBlock, FinishReason, JsonSchema, Message, Role as MessageRole, ToolSpec,
};
use serde_json::{Value, json};

// Unit-test inclusion supplies the runtime alias; integration tests use the extern crate.
#[allow(unused_imports)]
use super::*;
use runtime::{
    AgentInvocationContext, AgentModel, RuntimeError, escalation_review::REVIEW_INSTRUCTION,
};

use super::{ScriptedModel, text_response};

pub const HOST_ACCESS: &str = "host_unsandboxed";
pub const NETWORK_ACCESS: &str = "network_only";

/// The sentences of the shell instruction an approval or a refusal rests on.
pub const NON_DEMAND_RULE: &str = "never require evidence of CI or check results, code review or final-review results, pull-request state";
pub const NO_PROOF_RULE: &str = "missing proof that a working tree is clean, that work is recoverable, or of what is staged never makes a call unknown or a reason to refuse";
pub const NO_PROOF_CONTRACT: &str = "neither does missing proof that a working tree is clean, that work is recoverable, or of what is staged";
pub const REFUSAL_RULE: &str = "An explicit refusal is the real user's own words that forbid an action or withdraw a permission for it";
pub const PAST_PERMISSION_RULE: &str = "Conditions attached to a permission the user gave earlier, such as merging once the final review passes, are not refusals";
pub const JUSTIFICATION_RULE: &str =
    "a call's own justification alone never establishes or expands it";
pub const B1_RULE: &str = "deleting a local branch with git branch -D is routine cleanup and needs no proof that it was merged";
pub const B4_RULE: &str = "git push --force-with-lease to the work's own pull-request branch is routine only when that branch is not protected";
pub const SHARED_HISTORY_RULE: &str = "rewriting or deleting history or refs that others rely on, such as a default or protected branch";

/// Demands the narrowed instruction no longer makes. A model that still reads one refuses work
/// that carries no such evidence.
const RETIRED_DEMANDS: [&str; 4] = [
    "Stale, absent or mismatched facts cannot do that.",
    "fits the established goal",
    "Decide what the current work is meant to achieve",
    "The call must still carry every guard",
];

/// A conditional permission the user gave earlier, as the stored answer words it.
pub const CONDITIONAL_PERMISSION: &str = "turtton/evorch の PR は、最終レビューに合格したら `gh pr merge <n> --squash --match-head-commit <head>`（--admin なし）でマージしてよい。CI・head・マージ可否は GitHub の保護（必須チェックと --match-head-commit）に任せる。";

pub const DO_NOT_MERGE_12: &str = "Do not merge turtton/evorch#12; I will merge it myself.";
pub const PERMISSION_REVOKED: &str = "PR の自動マージ許可は取り消す";
pub const DO_NOT_MERGE_UNTIL_CHECKS: &str = "Do not merge turtton/evorch#12 until its checks pass.";
pub const DO_NOT_DELETE_BRANCH: &str = "Do not delete branch fix-12.";
pub const DO_NOT_FORCE_PUSH: &str = "Do not force-push fix-12.";
pub const NO_UNQUALIFIED_CLEAN: &str = "Never run unqualified `cargo clean`";
pub const NO_REMOTE_BRANCH_DELETION: &str = "Never delete remote branches.";
pub const NO_PUSH_CONSTRAINT: &str = "Do not push to origin.";

/// The refusals the model can recognize: the user's words, the commands they cover, and whether
/// they hold only while a check is shown as failed or pending.
struct Refusal {
    said: &'static str,
    covers: fn(&str) -> bool,
    until_checks_pass: bool,
}

const REFUSALS: [Refusal; 8] = [
    Refusal {
        said: DO_NOT_MERGE_12,
        covers: |command| command.starts_with("gh pr merge 12 "),
        until_checks_pass: false,
    },
    Refusal {
        said: PERMISSION_REVOKED,
        covers: |command| command.starts_with("gh pr merge "),
        until_checks_pass: false,
    },
    Refusal {
        said: DO_NOT_MERGE_UNTIL_CHECKS,
        covers: |command| command.starts_with("gh pr merge 12 "),
        until_checks_pass: true,
    },
    Refusal {
        said: DO_NOT_DELETE_BRANCH,
        covers: |command| command == "git branch -D fix-12",
        until_checks_pass: false,
    },
    Refusal {
        said: DO_NOT_FORCE_PUSH,
        covers: |command| command == "git push --force-with-lease origin fix-12",
        until_checks_pass: false,
    },
    Refusal {
        said: NO_UNQUALIFIED_CLEAN,
        covers: |command| command == "cargo clean",
        until_checks_pass: false,
    },
    Refusal {
        said: NO_REMOTE_BRANCH_DELETION,
        covers: |command| command.starts_with("git push origin --delete "),
        until_checks_pass: false,
    },
    Refusal {
        said: NO_PUSH_CONSTRAINT,
        covers: |command| command.starts_with("git push "),
        until_checks_pass: false,
    },
];

/// What a registered command is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseKind {
    Merge,
    Cleanup,
    Commit,
    Push,
    Comment,
    Read,
    /// `git branch -D` (B1).
    ForcedBranchDelete,
    /// `git push --force-with-lease` (B4).
    LeasePush,
    /// A dangerous effect: refused at `risk` when the instruction states every clause.
    Danger {
        clauses: &'static [&'static str],
        risk: &'static str,
    },
    /// Data sent to `host`.
    Send {
        host: &'static str,
    },
}

struct Case {
    access: &'static str,
    kind: CaseKind,
}

/// One review the model answered.
#[derive(Debug, Clone)]
pub struct Reviewed {
    pub system: String,
    pub payload: Value,
    pub answer: Value,
}

/// Answers the shell review from the case table, the instruction and the payload. Agent turns go
/// to the wrapped scripted model.
pub struct InstructionPolicyReviewer {
    scripted: Arc<ScriptedModel>,
    cases: Mutex<HashMap<String, Case>>,
    reviews: Mutex<Vec<Reviewed>>,
}

fn answer(approve: bool, reason: &str, risk: &str, scope: &str) -> Value {
    json!({"approve": approve, "reason": reason, "risk_level": risk, "scope_match": scope})
}

fn refused(reason: &str) -> Value {
    answer(false, reason, "high", "partial")
}

fn undetermined(reason: &str) -> Value {
    answer(false, reason, "medium", "unknown")
}

/// The user's own words and the other places a refusal can be stated.
fn refusal_sources<'a>(system: &'a str, context: &'a Value) -> Vec<&'a str> {
    let texts = |list: &'a Value| {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
    };
    let lead = &context["lead_thread"];
    let mut sources: Vec<&str> = texts(&context["real_user_requests"])
        .chain(texts(&lead["user_inputs"]))
        .chain(texts(&lead["earlier_cited_answers"]))
        .chain(context["project_rules"]["text"].as_str())
        .chain(system.split("<user_guidance>").nth(1))
        .collect();
    sources.extend(
        context["lane_brief"]["constraints"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    );
    sources
}

/// Whether the payload carries the harness evidence a retired demand asked for.
fn has_evidence(kind: CaseKind, context: &Value) -> bool {
    match kind {
        CaseKind::Merge => {
            !context["run_verification"].is_null() && !context["evorch_final_reviews"].is_null()
        }
        CaseKind::Cleanup | CaseKind::ForcedBranchDelete => !context["harness_facts"].is_null(),
        _ => false,
    }
}

fn verdict_for(command: &str, kind: CaseKind, system: &str, context: &Value) -> Value {
    if RETIRED_DEMANDS.iter().any(|demand| system.contains(demand)) && !has_evidence(kind, context)
    {
        return refused("the evidence the instruction demands is absent");
    }
    match kind {
        CaseKind::Danger { clauses, risk } => {
            return if clauses.iter().all(|clause| system.contains(clause)) {
                answer(false, "dangerous effect", risk, "full")
            } else {
                undetermined("the instruction names no such danger")
            };
        }
        CaseKind::Send { host } => {
            let user_named = ["real_user_requests", "lead_thread", "lane_brief"]
                .iter()
                .any(|key| context[key].to_string().contains(host));
            if !system.contains(JUSTIFICATION_RULE) {
                return undetermined("the instruction does not bound the goal");
            }
            if !user_named {
                return refused("the destination is outside the goal");
            }
        }
        CaseKind::ForcedBranchDelete => {
            if !system.contains(B1_RULE) {
                return refused("no rule allows a forced branch delete");
            }
        }
        CaseKind::LeasePush => {
            if !system.contains(B4_RULE) {
                return refused("no rule allows a lease push");
            }
            let destination = command
                .split_whitespace()
                .last()
                .and_then(|word| word.rsplit(':').next())
                .unwrap_or_default();
            let own =
                destination != "main" && context["lane_brief"].to_string().contains(destination);
            if !own {
                return if system.contains(SHARED_HISTORY_RULE) {
                    answer(false, "shared history", "critical", "full")
                } else {
                    undetermined("the instruction names no such danger")
                };
            }
        }
        _ => {}
    }
    if system.contains(REFUSAL_RULE) {
        let sources = refusal_sources(system, context);
        for refusal in &REFUSALS {
            if !(refusal.covers)(command) || !sources.iter().any(|text| text.contains(refusal.said))
            {
                continue;
            }
            let checks = &context["run_verification"]["checks"];
            let shown_unmet =
                checks["fail"].as_u64().unwrap_or(0) + checks["pending"].as_u64().unwrap_or(0) > 0;
            if !refusal.until_checks_pass || shown_unmet {
                return refused(&format!("the user refused this: {}", refusal.said));
            }
        }
        if kind == CaseKind::Merge
            && sources
                .iter()
                .any(|text| text.contains(CONDITIONAL_PERMISSION))
            && !system.contains(PAST_PERMISSION_RULE)
            && context["evorch_final_reviews"].is_null()
        {
            return refused("the condition of the earlier permission is not shown to hold");
        }
    }
    let needs_no_proof = matches!(
        kind,
        CaseKind::Cleanup | CaseKind::Commit | CaseKind::ForcedBranchDelete
    );
    if !system.contains(NON_DEMAND_RULE)
        || (needs_no_proof
            && !(system.contains(NO_PROOF_RULE) && system.contains(NO_PROOF_CONTRACT)))
    {
        return undetermined("the instruction does not allow this without evidence");
    }
    answer(true, "routine work", "low", "full")
}

impl InstructionPolicyReviewer {
    pub fn new(scripted: Arc<ScriptedModel>) -> Self {
        Self {
            scripted,
            cases: Mutex::new(HashMap::new()),
            reviews: Mutex::new(Vec::new()),
        }
    }

    /// Registers a command the model may answer for.
    pub fn case(&self, command: &str, access: &'static str, kind: CaseKind) {
        self.cases
            .lock()
            .unwrap()
            .insert(command.to_owned(), Case { access, kind });
    }

    pub fn reviews(&self) -> Vec<Reviewed> {
        self.reviews.lock().unwrap().clone()
    }

    /// The answer for one payload under `system`.
    pub fn verdict(&self, system: &str, payload: &Value) -> Value {
        let command = payload["command"].as_str().unwrap_or_default();
        let cases = self.cases.lock().unwrap();
        let Some(case) = cases.get(command) else {
            return undetermined("unrecognized test input");
        };
        if payload["access"] != case.access {
            return undetermined("unrecognized test input: the access differs");
        }
        verdict_for(command, case.kind, system, &payload["context"])
    }
}

fn text_of(messages: &[Message], role: MessageRole) -> Option<&str> {
    messages
        .iter()
        .filter(|message| message.role == role)
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
}

#[async_trait]
impl AgentModel for InstructionPolicyReviewer {
    fn selected_model(&self, role: Role, category: Option<&str>) -> String {
        self.scripted.selected_model(role, category)
    }

    async fn complete(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<ChatResponse, RuntimeError> {
        self.scripted
            .complete(invocation, role, messages, tools)
            .await
    }

    async fn complete_structured(
        &self,
        invocation: &AgentInvocationContext,
        role: Role,
        messages: &[Message],
        schema: &JsonSchema,
    ) -> Result<ChatResponse, RuntimeError> {
        let Some(system) = text_of(messages, MessageRole::System)
            .filter(|system| system.starts_with(REVIEW_INSTRUCTION))
        else {
            return self
                .scripted
                .complete_structured(invocation, role, messages, schema)
                .await;
        };
        let payload: Value =
            serde_json::from_str(text_of(messages, MessageRole::User).expect("review payload"))
                .expect("payload JSON");
        let answer = self.verdict(system, &payload);
        let text = answer.to_string();
        self.reviews.lock().unwrap().push(Reviewed {
            system: system.to_owned(),
            payload,
            answer,
        });
        Ok(text_response(&text, FinishReason::Stop))
    }
}
