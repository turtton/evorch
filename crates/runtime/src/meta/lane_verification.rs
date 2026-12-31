//! Model-facing lane verification tools. Caller/role/purpose are runtime facts.
use super::{DispatchResult, Terminal, error, parse, serialize};
use crate::lane_verification::{operation, parse_id, storage_error};
use crate::{AgentRuntime, RunPurpose, agent_loop::LoopState};
use event_bus::lane::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    lane_id: String,
    ready_seq: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Close {
    lane_id: String,
    ready_seq: u64,
    expected_management_revision: u64,
    expected_request_revision: u64,
    note: String,
    #[serde(default)]
    verification_ref: Option<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    verification_ref: String,
    verdict: LaneVerificationVerdict,
    checks: Vec<LaneCriterionCheck>,
    evidence_refs: Vec<String>,
    #[serde(default)]
    findings: Vec<String>,
}
fn failure(e: crate::lanes::LaneError) -> DispatchResult {
    error(json!({"error":{"code":e.code,"message":e.message}}).to_string())
}
pub(super) async fn verify(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    input: Value,
) -> DispatchResult {
    let args: Target = match parse(input) {
        Ok(a) => a,
        Err(e) => return error(e),
    };
    if let Some(reason) = crate::federation_link::unsupported(&args.lane_id) {
        return failure(reason);
    }
    match runtime
        .verify_lane(state.caller_run_id(), &args.lane_id, args.ready_seq)
        .await
    {
        Ok(v) => {
            // Normal delegate accounting: only starting a child consumes credit;
            // submit does not replenish it. First observed terminal output does.
            if state.budget.mark_spawned(&v.reviewer_run_id) {
                state.budget.mark_progress();
            }
            serialize(&json!({
                "verification_ref": v.verification_id.to_string(),
                "state": v.state,
                "reviewer_run_id": v.reviewer_run_id,
                // What lane_close compares, as seen when the review started.
                "ready_seq": v.target.ready_seq,
                "management_revision": v.target.management_revision,
                "request_revision": v.target.request_revision,
                "brief_revision": v.target.brief_revision,
                "caveats": v.caveats,
            }))
        }
        Err(e) => failure(e),
    }
}
pub(super) fn close(state: &LoopState, runtime: &AgentRuntime, input: Value) -> DispatchResult {
    let args: Close = match parse(input) {
        Ok(a) => a,
        Err(e) => return error(e),
    };
    if crate::federation_link::is_federated_lane_id(&args.lane_id) {
        if args.verification_ref.is_some() {
            return failure(crate::lanes::LaneError::new(
                "federation_unsupported",
                "a Reviewer record cannot be attached to a lane running on a cluster core",
            ));
        }
        let request = crate::lane_close::LaneCloseRequest {
            lane_id: args.lane_id.clone(),
            ready_seq: args.ready_seq,
            expected_management_revision: args.expected_management_revision,
            expected_request_revision: args.expected_request_revision,
            note: args.note.clone(),
            verification_id: None,
        };
        return match runtime.federation_close(state.caller_run_id(), &request) {
            Ok(body) => serialize(&body),
            Err(e) => failure(e),
        };
    }
    let verification_id = match args.verification_ref.as_deref().map(parse_id).transpose() {
        Ok(id) => id,
        Err(e) => return failure(e),
    };
    match runtime.close_lane(
        state.caller_run_id(),
        crate::lane_close::LaneCloseRequest {
            lane_id: args.lane_id,
            ready_seq: args.ready_seq,
            expected_management_revision: args.expected_management_revision,
            expected_request_revision: args.expected_request_revision,
            note: args.note,
            verification_id,
        },
    ) {
        Ok(result) => serialize(&close_body(&result)),
        Err(e) => failure(e),
    }
}
fn close_body(result: &event_bus::lane::LaneCloseResult) -> Value {
    let mut body = json!({
        "lane_id": result.lane_id,
        "close_id": result.close_id,
        "kind": result.kind,
        "outcome": result.outcome,
        "ready_seq": result.ready_seq,
        "closed_revision": result.closed_revision,
        "management_revision": result.management_revision,
        "brief_revision": result.brief_revision,
        "artifact_revision": result.artifact_revision,
        "review": result.review.as_ref().map(|r| json!({
            "verification_ref": r.verification_id.to_string(),
            "state": r.state,
            "verdict": r.verdict,
            "targets_this_ready": r.targets_this_ready,
            "caveats": r.caveats.len(),
            "artifact_rechecked_at_close": r.artifact_rechecked_at_close,
        })),
        "withdrawn_instructions": result.withdrawn_instructions,
    });
    if result.withdrawn_instructions.is_some_and(|count| count > 0) {
        body["note"] = crate::lane_delivery::WITHDRAWN_BY_CLOSE_NOTE.into();
    }
    body
}
/// `body` for the terminal text, with decoded keys and strings protected. A body
/// with nothing to protect is kept byte for byte.
fn terminal_body(args: &Submit, body: &str) -> String {
    let Ok(value) = serde_json::to_value(args) else {
        return secret_guard::redact_text_to_fixed_point(
            &secret_guard::SecretRedactor::from_env(),
            body,
        )
        .text;
    };
    let safe = secret_guard::json_redacted(&secret_guard::SecretRedactor::from_env(), &value);
    if safe.replacements == 0 && !safe.omitted {
        body.to_owned()
    } else {
        safe.text
    }
}

pub(super) fn submit(state: &LoopState, runtime: &AgentRuntime, input: Value) -> DispatchResult {
    let RunPurpose::LaneVerification {
        verification_id,
        lead_root,
    } = state.run_config().purpose
    else {
        return failure(operation(LaneOperationError::NotResponder));
    };
    if state.run_role() != agents::Role::Reviewer || state.task.parent != Some(lead_root) {
        return failure(operation(LaneOperationError::NotResponder));
    }
    let args: Submit = match parse(input) {
        Ok(a) => a,
        Err(e) => return error(e),
    };
    if parse_id(&args.verification_ref).ok() != Some(verification_id) {
        return failure(operation(LaneOperationError::NotResponder));
    }
    let body = match serde_json::to_string(&args) {
        Ok(s) if s.len() <= 24 * 1024 => s,
        _ => return failure(operation(LaneOperationError::InvalidInput)),
    };
    if args.evidence_refs.len() > 8
        || args
            .evidence_refs
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 256)
        || args.findings.len() > 32
        || args
            .findings
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 1024)
        || (args.verdict == LaneVerificationVerdict::Approved
            && (!args.findings.is_empty() || args.evidence_refs.is_empty()))
    {
        return failure(operation(LaneOperationError::VerificationRejected));
    }
    if let Err(e) = runtime.validate_run_mutation(state.caller_run_id()) {
        return failure(crate::lanes::LaneError::new("reviewer_incomplete", e));
    }
    let Some(store) = runtime.shared.run_store.get() else {
        return failure(crate::lanes::LaneError::new(
            "storage_unavailable",
            "verification requires storage",
        ));
    };
    // The submitted body and its digest stay as written; only the terminal text
    // the run publishes as its final result is protected by its decoded values.
    let shown = terminal_body(&args, &body);
    let submission = LaneVerificationSubmission {
        verdict: args.verdict,
        checks: args.checks,
        result_ref: format!("lane-review:{}", state.caller_run_id()),
        result_digest: format!("{:x}", Sha256::digest(body.as_bytes())),
    };
    match store.handle.submit_lane_verification(
        verification_id,
        state.caller_run_id().to_string(),
        submission,
        crate::run_store::review_time_ns(),
    ) {
        Ok(_) => {
            let mut result = tools::ToolResult::success(
                json!({"submitted":true,"verification_ref":args.verification_ref}).to_string(),
            );
            result.mark_structured_tail();
            DispatchResult {
                observations: Default::default(),
                live_content: None,
                result,
                terminal: Terminal::Finish(format!("[independent lane verification] {shown}")),
            }
        }
        Err(e) => failure(storage_error(e)),
    }
}
pub(super) fn spec(name: &str) -> providers::ToolSpec {
    let target = json!({"lane_id":{"type":"string"},"ready_seq":{"type":"integer","minimum":1}});
    let (description, properties, required) = match name {
        "lane_verify" => (
            "Optionally request an independent read-only Reviewer for the current ready report of a lane you manage. Starts a normal child and uses delegate spawn credit. Best effort: a fixed artifact revision is recommended (full commit SHA, or SHA-256 of exactly one regular file <=64 MiB) but not required; when the artifact or the lane's own PR facts cannot be observed or do not match, the review still starts and the observation limits are recorded and passed to the Reviewer. The Reviewer judges only what it can observe. The review never decides whether you may close: it is a reference for your own judgement. Returns verification_ref/reviewer_run_id and the revisions lane_close compares; wait for that child. Ready is not closed.",
            target,
            vec!["lane_id", "ready_seq"],
        ),
        "lane_close" => {
            let mut p = target;
            p["expected_management_revision"] = json!({"type":"integer","minimum":0});
            p["expected_request_revision"] = json!({"type":"integer","minimum":0});
            p["note"] = json!({"type":"string","minLength":1,"maxLength":2048});
            p["verification_ref"] = json!({"type":"string","pattern":"^[0-9a-f]{32}$"});
            (
                "Close a lane you manage on your own judgement, ending its management ledger entry; this is not a system-verified acceptance. Required: you are the lane's current lead, the lane is attached or summary, ready_seq is its latest report and that report is a Ready reported for the lane's current brief (a Ready for an older brief is rejected as stale_brief; ask for a new Ready), and expected_management_revision / expected_request_revision still match. The revisions come from the lane: take ready_seq (latest_report.report_seq), management_revision and request_revision together from the lane's lane_list entry, or from its Ready notification, which holds the values as of that report (lane_verify also returns them). They can move after that; on a stale_* rejection, which returns the current revisions, re-read lane_list and decide again. note is your reason, kept in the close record. Not required and not checked here: an immutable artifact revision, a clean checkout, fresh PR facts, a Reviewer or its approval; no Git, GitHub or file is read. Optional verification_ref (a lane_verify result of this lane, in any state) is attached for reference only. The record keeps the Ready's artifact_refs/revision as reported, the attached review's state and verdict, and its observation limits; nothing is re-observed at close. Retry with the same arguments returns the same close_id with outcome already_closed; after new lane input, a new report or a brief or management change the close is cleared and the same arguments are rejected as stale_request (never closed again silently). Two things leave a standing close in place: runtime recovery or failure diagnostics (Harness reports restore_failed, chat_resume_required, activated_claim_requires_chat_resume, setup_required, runtime_failed), which are still recorded and visible, and input that already existed when the close was made (such as a pending Answer delivered after a restore). At once, pauses the lane thread's PR monitoring and auto-fix, holds the user's reminders and cancels undelivered agent reminders. After the closed-lane archive grace period set by the user (never, when that setting is off), archives the lane thread and its descendants (not the lead), which also pauses their PR monitoring, and lets idle scratch and attachments be collected. Does not stop, detach or delete the lane. To recommend, not require: put a full commit SHA, PR URL or artifact file in your lane's Ready (lane_report) when you can.",
                p,
                vec![
                    "lane_id",
                    "ready_seq",
                    "expected_management_revision",
                    "expected_request_revision",
                    "note",
                ],
            )
        }
        "submit_lane_verification" => (
            "Submit exactly once for your runtime-assigned verification_ref and finish the review. Check every zero-based criterion of the brief you were started with, using evidence you actually observed. Approve only when every check passes, evidence_refs are nonempty and findings are empty; otherwise reject with concrete findings. Only the assigned Reviewer purpose may submit, not a lead, Worker, Advisor or another Reviewer. Your result is a reference for the lead's own close decision; it does not close the lane.",
            json!({"verification_ref":{"type":"string","pattern":"^[0-9a-f]{32}$"},"verdict":{"enum":["approved","rejected"]},"checks":{"type":"array","maxItems":32,"items":{"type":"object","properties":{"criterion_index":{"type":"integer","minimum":0},"passed":{"type":"boolean"},"evidence_refs":{"type":"array","maxItems":8,"items":{"type":"string","maxLength":256}}},"required":["criterion_index","passed","evidence_refs"],"additionalProperties":false}},"evidence_refs":{"type":"array","maxItems":8,"items":{"type":"string","maxLength":256}},"findings":{"type":"array","maxItems":32,"items":{"type":"string","maxLength":1024}}}),
            vec!["verification_ref", "verdict", "checks", "evidence_refs"],
        ),
        _ => unreachable!(),
    };
    providers::ToolSpec {
        description_overridden: false,
        codex_nullable_closed_v1: false,
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    fn submission(findings: Vec<String>) -> Submit {
        Submit {
            verification_ref: "verification-1".into(),
            verdict: LaneVerificationVerdict::Rejected,
            checks: Vec::new(),
            evidence_refs: vec!["lane-review:1".into()],
            findings,
        }
    }

    #[test]
    fn terminal_text_is_protected_by_decoded_values_while_the_submitted_body_stays() {
        let secret = ["AK", "IA", "ABCDEFGHIJKLMNOP"].concat();
        let args = submission(vec![format!("trace\n{secret}")]);
        let body = serde_json::to_string(&args).unwrap();
        let kept = body.contains(&secret);
        assert!(kept, "the submitted body was rewritten");
        let shown = terminal_body(&args, &body);
        let safe = !shown.contains(&secret);
        assert!(safe, "the terminal text kept the credential");
    }

    #[test]
    fn terminal_text_without_a_credential_is_the_submitted_body() {
        let args = submission(vec!["plain\nfinding".into()]);
        let body = serde_json::to_string(&args).unwrap();
        assert!(
            terminal_body(&args, &body) == body,
            "the terminal text changed"
        );
    }
}
