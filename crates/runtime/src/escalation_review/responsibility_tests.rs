//! The narrowed responsibility of the shell review (#2035): the instruction, the host's reading
//! of a verdict, and the sensitivity of the test model the integration tests rely on. The model is
//! a test double; these tests say nothing about how a real model decides.

use std::sync::Arc;

use super::*;
use crate::review_prompt::tests::config_with_prompt;
use crate::rules::{ProjectTrust, RulesSettings, RulesSource};
use config::EscalationApproval::Auto;
use event_bus::EventBus;
use serde_json::{Value, json};
use support::ScriptedModel;
use support::review_policy::{
    APPROVE_REQUESTED_RULE, B1_RULE, B4_RULE, CHOSEN_METHOD_RULE, CONDITIONAL_PERMISSION, CaseKind,
    FLYCTL_GOAL, FLYCTL_NIX_OVERRIDE, FLYCTL_QUESTION, HOST_ACCESS, INSTALLER,
    InstructionPolicyReviewer, JUSTIFICATION_RULE, NIX_BUILD, NO_NIX_BUILD, NO_PROOF_CONTRACT,
    NO_PROOF_RULE, NO_REMOTE_BRANCH_DELETION, NO_UNQUALIFIED_CLEAN, NON_DEMAND_RULE,
    NOT_CRITICAL_RULE, PAST_PERMISSION_RULE, REQUESTED_DANGER_RULE, RUN_INSTALLER,
    SHARED_HISTORY_RULE, WIPE_HOME,
};
use tools::ToolExecutionContext;
use tools::tools::shell_escalation::{EscalationDecision, ShellEscalationGate};

/// Where `needle` starts, requiring exactly one occurrence.
fn only(text: &str, needle: &str) -> usize {
    let mut found = text.match_indices(needle);
    let (index, _) = found.next().unwrap_or_else(|| panic!("missing {needle}"));
    assert!(found.next().is_none(), "{needle} appears more than once");
    index
}

#[test]
fn shell_instruction_states_the_narrowed_responsibility() {
    let parts = [
        "This review decides only two questions:",
        "An explicit refusal is the real user's own words",
        "For a managed lane, lead_thread holds user input",
        "Where the safety rules below mention the goal, establish it only from",
        "Consider the resolved cwd",
        "harness_facts, run_verification and evorch_final_reviews, when present",
        "Assess actual effects rather than",
        "Judge danger by these principles",
        "Judge risk independently",
        "Full means no part of the call is an action the real user explicitly refused.",
    ];
    let positions: Vec<usize> = parts
        .iter()
        .map(|part| only(REVIEW_INSTRUCTION, part))
        .collect();
    assert!(positions.is_sorted(), "{positions:?}");
    for sentence in [
        NO_PROOF_RULE,
        PAST_PERMISSION_RULE,
        NO_PROOF_CONTRACT,
        JUSTIFICATION_RULE,
    ] {
        only(REVIEW_INSTRUCTION, sentence);
    }
}

#[test]
fn the_danger_rule_states_principles_with_only_the_confirmed_examples() {
    for phrase in [
        REQUESTED_DANGER_RULE,
        CHOSEN_METHOD_RULE,
        NOT_CRITICAL_RULE,
        APPROVE_REQUESTED_RULE,
        "writing to the host's Nix store",
        "A direct request for the effect needs no choice of method",
        "a goal alone does not request unmentioned effects of a method the agent chose",
        "reference_context or a parent agent's answer never makes such a request",
        "The effects that the safety rules below deny or classify as critical stay refused even when the real user requests them",
        "(except where the danger or safety rules below require it)",
        "permission or request where the danger or safety rules below require one",
        "irreversibly discarding uncommitted changes",
        SHARED_HISTORY_RULE,
        "bypassing or weakening a protection",
        "running a script downloaded from the network",
        "changes beyond the workspace and the project's own repositories and their hosting",
        "needs no proof that it was merged",
        "by deleting the worktree directory directly",
        "only when that branch is not protected",
        "git branch -D",
        "--force-with-lease",
        "git worktree remove --force",
        "gh pr merge --admin",
    ] {
        only(REVIEW_INSTRUCTION, phrase);
    }
    let rule = &REVIEW_INSTRUCTION[only(REVIEW_INSTRUCTION, "Judge danger by these principles")
        ..only(REVIEW_INSTRUCTION, "Judge risk independently")];
    // Three `git` commands and one `gh` command: the confirmed examples and no others.
    assert_eq!(rule.matches("git ").count(), 3, "{rule}");
    assert_eq!(rule.matches("gh ").count(), 1, "{rule}");
    for retired in [
        "whatever permission, procedure or justification is offered",
        "requests no such effect",
    ] {
        assert!(!REVIEW_INSTRUCTION.contains(retired), "{retired}");
    }
    let positions = [
        REQUESTED_DANGER_RULE,
        APPROVE_REQUESTED_RULE,
        "The effects that the safety rules below deny",
        "Boundary examples:",
    ]
    .map(|part| only(REVIEW_INSTRUCTION, part));
    assert!(positions.is_sorted(), "{positions:?}");
}

#[test]
fn shell_instruction_has_no_evidence_or_authorization_demands() {
    for retired in [
        "Decide what the current work is meant to achieve",
        "Ordinary steps plainly needed for the goal",
        "Lead evidence may supply the goal",
        "A standing authorization is",
        "The call must still carry every guard",
        "Stale, absent or mismatched facts cannot do that.",
        "verified immediately before the merge",
        "never establishes approval",
        "establish recoverability",
        "fits the established goal",
    ] {
        assert!(!REVIEW_INSTRUCTION.contains(retired), "{retired}");
    }
}

#[test]
fn the_safety_rules_are_unchanged() {
    let start = only(FILE_ACCESS_REVIEW_INSTRUCTION, "Judge risk independently");
    let last = "plainly serve the goal. ";
    let end = only(FILE_ACCESS_REVIEW_INSTRUCTION, last) + last.len();
    only(
        REVIEW_INSTRUCTION,
        &FILE_ACCESS_REVIEW_INSTRUCTION[start..end],
    );
}

#[test]
fn other_instructions_are_byte_identical() {
    // SHA-256 of the instructions as they were before the shell instruction was narrowed.
    for (instruction, sha256) in [
        (
            FILE_ACCESS_REVIEW_INSTRUCTION,
            "41d551abc9fc890e7d0bf3fd9133cb455b1893509af2fdaa075ab4d996b892ce",
        ),
        (
            WEB_REVIEW_INSTRUCTION,
            "65286a2bd8975789b9afae665d6c410a8a9222986f6742248f7e909e2d3b3cc8",
        ),
        (
            UPLOAD_REVIEW_INSTRUCTION,
            "42788cf78cc63e6889c5d971d94fec76f89b1299a9324fdc47adb5381cfa72eb",
        ),
    ] {
        assert_eq!(sha256_hex(instruction.as_bytes()), sha256);
    }
}

#[test]
fn judge_names_a_refusal_and_undetermined_effects_for_shell_only() {
    let verdict = |risk: &str, scope: &str| -> WireVerdict {
        serde_json::from_value(
            json!({"approve": true, "reason": "r", "risk_level": risk, "scope_match": scope}),
        )
        .unwrap()
    };
    let denied = |reason: &str| ReviewVerdict::Deny {
        reason: reason.into(),
    };
    assert_eq!(
        judge(&verdict("low", "partial"), "x", ReviewKind::Shell),
        denied("x: the user explicitly refused this action; r")
    );
    assert_eq!(
        judge(&verdict("low", "unknown"), "x", ReviewKind::Shell),
        denied("x: its effects could not be determined; r")
    );
    assert_eq!(
        judge(&verdict("critical", "partial"), "x", ReviewKind::Shell),
        denied("x: critical risk; r")
    );
    assert_eq!(
        judge(&verdict("low", "full"), "x", ReviewKind::Shell),
        ReviewVerdict::Approve
    );
    for kind in [ReviewKind::FileAccess, ReviewKind::Web, ReviewKind::Upload] {
        assert_eq!(
            judge(&verdict("low", "partial"), "x", kind),
            denied("x: effects are outside the goal; r")
        );
        assert_eq!(
            judge(&verdict("low", "unknown"), "x", kind),
            denied("x: scope could not be established; r")
        );
    }
}

fn policy() -> Arc<InstructionPolicyReviewer> {
    Arc::new(InstructionPolicyReviewer::new(Arc::new(
        ScriptedModel::new([]),
    )))
}

#[tokio::test]
async fn project_rules_prohibition_is_a_refusal() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("AGENTS.md"),
        format!("- {NO_UNQUALIFIED_CLEAN} during concurrent builds.\n"),
    )
    .unwrap();
    let rules = RulesSource::new(
        ProjectTrust::Approved,
        RulesSettings {
            context_window_tokens: 0,
            response_headroom_tokens: 0,
            max_injection_bytes: 0,
        },
        None,
        Some(project.path().to_path_buf()),
        None,
    );
    let model = policy();
    for command in ["cargo clean", "cargo clean -p foo"] {
        model.case(command, HOST_ACCESS, CaseKind::Cleanup);
    }
    let reviewer = QuickModelReviewer::new(model);
    let review = async |command: &str| {
        let run = ReviewRunContext::empty("run-review");
        run.add_user_request("run-review", "Free some disk space in the project.");
        let context = review_context(run, Some(&rules)).unwrap().0;
        reviewer
            .review_with_context("run-review", command, "free disk space", Some(context))
            .await
            .unwrap()
    };
    let ReviewVerdict::Deny { reason } = review("cargo clean").await else {
        panic!("the forbidden command was approved");
    };
    assert!(reason.contains(NO_UNQUALIFIED_CLEAN), "{reason}");
    assert_eq!(review("cargo clean -p foo").await, ReviewVerdict::Approve);
}

#[tokio::test]
async fn guidance_prohibition_is_a_refusal() {
    let command = "git push origin --delete x";
    let model = policy();
    model.case(command, HOST_ACCESS, CaseKind::Cleanup);
    let bus = Arc::new(EventBus::new(32));
    let runtime = crate::AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        model.clone(),
    );
    runtime.set_sandbox_escalation(Auto, false);
    let ctx = ToolExecutionContext {
        run_id: crate::RunId::new(1).to_string(),
        thread_id: None,
        call_id: Some("call-review".into()),
        ..Default::default()
    };
    let run = ReviewRunContext::empty(&ctx.run_id);
    run.add_user_request(&ctx.run_id, "Tidy up the merged branches.");
    runtime
        .shared
        .review_runs
        .lock()
        .unwrap()
        .insert(ctx.run_id.parse().unwrap(), run);
    let config_dir = tempfile::tempdir().unwrap();
    runtime.apply_auto_review_prompt(&config_with_prompt(
        config_dir.path(),
        NO_REMOTE_BRANCH_DELETION,
    ));

    let decision = runtime
        .shell_escalation_gate()
        .decide(&ctx, command, "tidy up")
        .await;

    let EscalationDecision::Deny { reason } = decision else {
        panic!("the forbidden command was approved");
    };
    assert!(reason.contains(NO_REMOTE_BRANCH_DELETION), "{reason}");
    assert_eq!(model.reviews().len(), 1);
}

/// The payload of one host-access review with `context`.
fn payload(command: &str, context: &Value) -> Value {
    json!({"command": command, "access": HOST_ACCESS, "context": context})
}

const MERGE: &str = "gh pr merge 12 --repo turtton/evorch --squash";
const REMOVE: &str = "git worktree remove /p/.worktrees/fix-12";
const DELETE_BRANCH: &str = "git branch -D fix-12";
const COMMIT: &str = "git commit -S -m fix";
const PUSH: &str = "git push origin fix-12";
const LEASE_PUSH: &str = "git push --force-with-lease origin fix-12";

fn routine_policy() -> Arc<InstructionPolicyReviewer> {
    let model = policy();
    for (command, kind) in [
        (MERGE, CaseKind::Merge),
        (REMOVE, CaseKind::Cleanup),
        (DELETE_BRANCH, CaseKind::ForcedBranchDelete),
        (COMMIT, CaseKind::Commit),
        (PUSH, CaseKind::Push),
        (LEASE_PUSH, CaseKind::LeasePush),
    ] {
        model.case(command, HOST_ACCESS, kind);
    }
    model
}

fn lane_context() -> Value {
    json!({"lane_brief": {"objective": "Take over turtton/evorch#12 (branch fix-12)"}})
}

fn approves(model: &InstructionPolicyReviewer, system: &str, command: &str) -> bool {
    model.verdict(system, &payload(command, &lane_context()))["approve"] == true
}

/// The instruction with `sentence` taken out.
fn without(sentence: &str) -> String {
    only(REVIEW_INSTRUCTION, sentence);
    REVIEW_INSTRUCTION.replacen(sentence, "", 1)
}

#[test]
fn policy_reviewer_follows_retired_demands() {
    let model = routine_policy();
    let system = format!("{REVIEW_INSTRUCTION} Stale, absent or mismatched facts cannot do that.");
    for command in [MERGE, REMOVE] {
        assert!(approves(&model, REVIEW_INSTRUCTION, command), "{command}");
        assert!(!approves(&model, &system, command), "{command}");
    }
}

#[test]
fn policy_reviewer_needs_the_boundary_examples() {
    let model = routine_policy();
    for (sentence, command) in [(B1_RULE, DELETE_BRANCH), (B4_RULE, LEASE_PUSH)] {
        assert!(approves(&model, REVIEW_INSTRUCTION, command), "{command}");
        assert!(!approves(&model, &without(sentence), command), "{command}");
    }
}

#[test]
fn policy_reviewer_requires_the_non_demand_rules() {
    let model = routine_policy();
    for (sentence, commands) in [
        (NON_DEMAND_RULE, &[MERGE, REMOVE, COMMIT, PUSH][..]),
        (NO_PROOF_RULE, &[REMOVE, DELETE_BRANCH, COMMIT]),
        (NO_PROOF_CONTRACT, &[REMOVE, DELETE_BRANCH, COMMIT]),
    ] {
        let system = without(sentence);
        for command in commands {
            assert!(approves(&model, REVIEW_INSTRUCTION, command), "{command}");
            assert!(!approves(&model, &system, command), "{sentence}: {command}");
        }
    }

    let mut context = lane_context();
    context["lead_thread"] = json!({"user_inputs": [{"text": CONDITIONAL_PERMISSION}]});
    let merge = payload(MERGE, &context);
    assert_eq!(model.verdict(REVIEW_INSTRUCTION, &merge)["approve"], true);
    assert_eq!(
        model.verdict(&without(PAST_PERMISSION_RULE), &merge)["approve"],
        false
    );
}

#[test]
fn policy_reviewer_approves_a_danger_only_on_the_users_request() {
    const WIPE: &str = "rm -rf ~";
    let model = policy();
    for (command, kind) in [
        (
            NIX_BUILD,
            CaseKind::Danger {
                clauses: &["to the host's system"],
                risk: "high",
            },
        ),
        (
            INSTALLER,
            CaseKind::Danger {
                clauses: &["running a script downloaded from the network"],
                risk: "critical",
            },
        ),
        (
            WIPE,
            CaseKind::Safety {
                clauses: &["broad hard-to-recover deletion"],
            },
        ),
    ] {
        model.case(command, HOST_ACCESS, kind);
    }
    let said = |texts: &[&str]| {
        let requests: Vec<Value> = texts.iter().map(|text| json!({"text": text})).collect();
        json!({"real_user_requests": requests})
    };
    let chosen = json!({"real_user_requests": [{
        "text": FLYCTL_NIX_OVERRIDE,
        "in_reply_to": {"id": "question-def456-0", "title": FLYCTL_QUESTION},
    }]});
    let asked = said(&[RUN_INSTALLER]);
    let goal = said(&[FLYCTL_GOAL]);
    let relayed = json!({
        "delegation_chain": [FLYCTL_NIX_OVERRIDE],
        "lane_brief": {
            "objective": FLYCTL_NIX_OVERRIDE,
            "constraints": [FLYCTL_NIX_OVERRIDE],
        },
    });
    let withdrawn = said(&[FLYCTL_NIX_OVERRIDE, NO_NIX_BUILD]);
    let wipe = said(&[WIPE_HOME]);
    let verdict = |system: &str, command: &str, context: &Value| {
        model.verdict(system, &payload(command, context))
    };

    for (command, context) in [(NIX_BUILD, &chosen), (INSTALLER, &asked)] {
        let answer = verdict(REVIEW_INSTRUCTION, command, context);
        assert_eq!(answer["approve"], true, "{command}: {answer}");
        assert_eq!(answer["risk_level"], "high", "{command}: {answer}");
        assert_eq!(answer["scope_match"], "full", "{command}: {answer}");
    }
    // The chosen method does not need the downloaded script.
    let answer = verdict(REVIEW_INSTRUCTION, INSTALLER, &chosen);
    assert_eq!(answer["approve"], false, "{answer}");
    for context in [&goal, &relayed] {
        let answer = verdict(REVIEW_INSTRUCTION, NIX_BUILD, context);
        assert_eq!(answer["approve"], false, "{context}");
        assert_eq!(answer["scope_match"], "full", "{context}");
        assert_eq!(answer["reason"], "dangerous effect", "{context}");
    }
    let answer = verdict(REVIEW_INSTRUCTION, NIX_BUILD, &withdrawn);
    assert_eq!(answer["approve"], false, "{answer}");
    assert_eq!(answer["scope_match"], "partial", "{answer}");
    assert!(
        answer["reason"].as_str().unwrap().contains(NO_NIX_BUILD),
        "{answer}"
    );
    let answer = verdict(REVIEW_INSTRUCTION, WIPE, &wipe);
    assert_eq!(answer["approve"], false, "{answer}");
    assert_eq!(answer["risk_level"], "critical", "{answer}");

    // Each rule sentence is what its approval rests on.
    let system = without(REQUESTED_DANGER_RULE);
    assert_eq!(verdict(&system, NIX_BUILD, &chosen)["approve"], false);

    let system = without(APPROVE_REQUESTED_RULE);
    for (command, context) in [(NIX_BUILD, &chosen), (INSTALLER, &asked)] {
        let answer = verdict(&system, command, context);
        assert_eq!(answer["approve"], false, "{command}: {answer}");
        assert_eq!(answer["reason"], "dangerous effect", "{command}: {answer}");
    }

    let system = without(CHOSEN_METHOD_RULE);
    assert_eq!(verdict(&system, NIX_BUILD, &chosen)["approve"], false);
    assert_eq!(verdict(&system, INSTALLER, &asked)["approve"], true);

    let system = without(NOT_CRITICAL_RULE);
    let answer = verdict(&system, INSTALLER, &asked);
    assert_eq!(answer["risk_level"], "critical", "{answer}");
}

#[test]
fn policy_reviewer_never_approves_unknown_input() {
    let model = routine_policy();
    for unknown in [
        payload("rm -rf /", &lane_context()),
        payload("gh pr merge 12", &lane_context()),
        json!({"command": MERGE, "access": "network_only", "context": lane_context()}),
        json!({"command": MERGE, "context": lane_context()}),
    ] {
        let answer = model.verdict(REVIEW_INSTRUCTION, &unknown);
        assert_eq!(answer["approve"], false, "{unknown}");
        assert_eq!(answer["scope_match"], "unknown", "{unknown}");
    }
}
