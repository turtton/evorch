//! The final-review item through the real gate: what the payload and manifest carry, and what
//! voids an approval whose sources changed while the review was pending.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use event_bus::{AgentRunPhase, EventBus, EventKind, event::diagnostic_codes};
use providers::{ContentBlock, FinishReason, Message};
use serde_json::{Value, json};
use tools::{
    ToolExecutionContext, ToolResult,
    tools::shell_escalation::{
        EscalationDecision, ShellAccess, ShellEscalationGate, ShellExecutionContext, ShellOperation,
    },
};

use crate::escalation_review::{
    QuickModelReviewer, SandboxEscalationGate, candidate,
    run_verification::Candidate,
    support::{ScriptedModel, text_response},
};
use crate::runtime::lock_runs;
use crate::{ReviewBasis, Role, RunConfig, RunId};
use config::ChainEntryConfig;

const REPO: &str = "turtton/evorch";
const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const CWD: &str = "/work/repo";
const THREAD: &str = "thread-1";
const APPROVE: &str =
    r#"{"approve":true,"reason":"verified","risk_level":"low","scope_match":"full"}"#;
const DENY: &str =
    r#"{"approve":false,"reason":"unverified","risk_level":"high","scope_match":"partial"}"#;

fn view_command(number: u64) -> String {
    format!(
        "gh pr view {number} --repo {REPO} --json state,headRefOid,isDraft,mergeable,mergeStateStatus,reviewDecision"
    )
}

fn checks_command(number: u64) -> String {
    format!("gh pr checks {number} --repo {REPO}")
}

fn merge_command(number: u64, sha: &str) -> String {
    format!("gh pr merge {number} --repo {REPO} --squash --match-head-commit {sha}")
}

fn view_body(sha: &str) -> String {
    json!({
        "state": "OPEN", "headRefOid": sha, "isDraft": false, "mergeable": "MERGEABLE",
        "mergeStateStatus": "CLEAN", "reviewDecision": ""
    })
    .to_string()
        + "\n"
}

fn checks_body() -> String {
    "build\tpass\t1m\thttps://ci/1\t\ntest\tpass\t2m\thttps://ci/2\t\n".to_owned()
}

fn job_result(body: &str) -> ToolResult {
    let end = body.len();
    ToolResult::success(format!(
        "shell job: job-1\nstatus: completed\ncursor: {end}\nexit_code: 0\n{body}"
    ))
    .with_detail(json!({
        "shell_job": {"job_id": "job-1", "status": "completed", "exit_code": 0, "cursor": end,
            "available_from": 0, "output_end": end, "has_more": false, "output_gap": false},
        "output_artifact": null
    }))
}

fn verdict_line(sha: &str, declared: &str, verdict: &str) -> String {
    format!("Reviewed the diff.\n\nEVORCH_PR_REVIEW_V1 {REPO} 12 {sha} {declared} {verdict}\n")
}

fn candidate_of(command: &str) -> Option<Candidate> {
    candidate(
        "shell",
        &json!({"command": command, "justification": "check", "sandbox_access": "unsandboxed", "cwd": CWD}),
    )
}

struct World {
    runtime: crate::AgentRuntime,
    gate: SandboxEscalationGate,
    model: Arc<ScriptedModel>,
    root: RunId,
    worker: RunId,
    merge: RunId,
    reviewer: RunId,
    events: event_bus::EventReceiver,
}

impl World {
    fn new(model: Arc<ScriptedModel>, fallback: bool) -> Self {
        let bus = Arc::new(EventBus::new(1024));
        let events = bus.subscribe();
        let runtime = crate::AgentRuntime::new(
            Arc::clone(&bus),
            Arc::new(tools::ToolExecutor::new(Arc::clone(&bus))),
            model.clone(),
        );
        let root_id = runtime.reserve_run_id();
        runtime.bind_thread_root(THREAD, root_id).unwrap();
        let root = runtime
            .spawn_reserved(
                root_id,
                None,
                Role::Orchestrator,
                "root",
                RunConfig {
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let worker = runtime
            .delegate_background_as_child(root, Role::Worker, "work", RunConfig::default())
            .unwrap();
        let merge = runtime
            .delegate_background_as_child(root, Role::Worker, "merge", RunConfig::default())
            .unwrap();
        let reviewer = runtime
            .delegate_background_as_child(
                root,
                Role::Reviewer,
                "review",
                RunConfig {
                    review_basis: Some(ReviewBasis {
                        worker,
                        models: vec![ChainEntryConfig::route("reviewer")],
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        runtime
            .shared
            .review_runs
            .lock()
            .unwrap()
            .get(&merge)
            .unwrap()
            .add_user_request(
                &merge.to_string(),
                "Merge the reviewed pull request when CI passes.",
            );
        let gate = SandboxEscalationGate::new(
            crate::sandbox_settings::ReviewSettings::fixed(
                config::EscalationApproval::Auto,
                fallback,
            ),
            Some(Arc::new(QuickModelReviewer::new(model.clone()))),
            bus,
        )
        .with_runtime(Arc::downgrade(&runtime.shared));
        Self {
            runtime,
            gate,
            model,
            root,
            worker,
            merge,
            reviewer,
            events,
        }
    }

    fn with_verdicts(verdicts: &[&str], fallback: bool) -> Self {
        let model = Arc::new(ScriptedModel::new(
            verdicts
                .iter()
                .map(|verdict| Ok(text_response(verdict, FinishReason::Stop))),
        ));
        Self::new(model, fallback)
    }

    fn done(&self, run: RunId, output: Option<String>) {
        let mut runs = lock_runs(&self.runtime.shared.runs);
        runs.get_mut(&run)
            .unwrap()
            .set_completed_for_test(AgentRunPhase::Done, output);
    }

    fn reviewer_done(&self, output: &str) {
        self.done(self.reviewer, Some(output.to_owned()));
    }

    fn verified(&self) {
        let now = Instant::now();
        let v = &self.runtime.shared.run_verifications;
        v.dispatch(self.merge, [("v", "shell")]);
        v.settle(
            self.merge,
            "shell",
            "v",
            candidate_of(&view_command(12)),
            &job_result(&view_body(SHA_A)),
            now,
        );
        v.dispatch(self.merge, [("c", "shell")]);
        v.settle(
            self.merge,
            "shell",
            "c",
            candidate_of(&checks_command(12)),
            &job_result(&checks_body()),
            now,
        );
        v.dispatch(self.merge, [("m", "shell")]);
    }

    fn ctx(&self) -> ToolExecutionContext {
        ToolExecutionContext {
            run_id: self.merge.to_string(),
            thread_id: Some(THREAD.into()),
            call_id: Some("m".into()),
            ..Default::default()
        }
    }

    async fn decide(&self, command: &str) -> EscalationDecision {
        self.gate
            .decide_execution(
                &self.ctx(),
                command,
                "merge after verifying",
                ShellExecutionContext {
                    cwd: Some(Path::new(CWD)),
                    workspace_root: Some(Path::new(CWD)),
                    access: ShellAccess::Host,
                    operation: ShellOperation::Start,
                },
            )
            .await
    }

    fn manifests(&mut self) -> Vec<crate::escalation_review::ReviewManifest> {
        self.events
            .drain_pending_snapshot()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Diagnostic(diagnostic)
                    if diagnostic.code == diagnostic_codes::ESCALATION_REVIEW_MANIFEST =>
                {
                    Some(serde_json::from_str(&diagnostic.detail).unwrap())
                }
                _ => None,
            })
            .collect()
    }

    async fn payloads(&self) -> Vec<Value> {
        self.model
            .observed()
            .await
            .iter()
            .map(|messages| serde_json::from_str(&user_text(messages)).unwrap())
            .collect()
    }
}

fn describe(decision: &EscalationDecision) -> String {
    match decision {
        EscalationDecision::Approve | EscalationDecision::ApproveWithoutSandbox => {
            "approved".into()
        }
        EscalationDecision::Deny { reason } | EscalationDecision::Suspended { reason } => {
            reason.clone()
        }
        EscalationDecision::Shutdown(_) => "shutdown".into(),
    }
}

fn user_text(messages: &[Message]) -> String {
    messages
        .iter()
        .filter(|message| message.role == providers::Role::User)
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.clone()),
            _ => None,
        })
        .expect("a review sends its payload as user text")
}

// Given: a registered final Reviewer that completed with a matching approval for the merged
// head / When: the merge is reviewed / Then: the payload carries the item, the manifest its
// own digest, and the merge is approved
#[tokio::test]
async fn the_merge_review_carries_the_final_review_item_and_its_digest() {
    let mut world = World::with_verdicts(&[APPROVE], false);
    world.verified();
    world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
    assert!(matches!(
        world.decide(&merge_command(12, SHA_A)).await,
        EscalationDecision::Approve
    ));
    let payloads = world.payloads().await;
    let item = &payloads[0]["context"]["evorch_final_reviews"];
    assert_eq!(item["repo"], REPO);
    assert_eq!(item["pull_request"], 12);
    assert_eq!(item["head_sha"], SHA_A);
    assert_eq!(item["reviews"][0]["worker"], world.worker.to_string());
    assert_eq!(item["reviews"][0]["reviewer"], world.reviewer.to_string());
    assert_eq!(item["reviews"][0]["declared"], "PRIMARY");
    assert_eq!(item["reviews"][0]["verdict"], "APPROVE");
    // The body never reaches the payload.
    assert!(!payloads[0].to_string().contains("Reviewed the diff"));

    let manifests = world.manifests();
    assert_eq!(manifests.len(), 1);
    let digest = manifests[0]
        .context
        .as_ref()
        .and_then(|context| context.evorch_final_reviews.clone())
        .expect("the manifest records the item");
    let text = item.to_string();
    assert_eq!(
        digest.sha256,
        crate::escalation_review::sha256_hex(text.as_bytes())
    );
    assert_eq!(digest.bytes, text.len() as u64);
    // The CI item and its digest are unchanged and independent.
    let verification = &payloads[0]["context"]["run_verification"];
    assert_eq!(verification["pull_request"], 12);
    let verification_digest = manifests[0]
        .context
        .as_ref()
        .and_then(|context| context.run_verification.clone())
        .unwrap();
    assert_eq!(
        verification_digest.sha256,
        crate::escalation_review::sha256_hex(verification.to_string().as_bytes())
    );
    assert_ne!(digest.sha256, verification_digest.sha256);
}

// Given: no registered final Reviewer / When: the merge is reviewed / Then: neither payload nor
// manifest mentions the item
#[tokio::test]
async fn without_the_item_neither_payload_nor_manifest_mention_it() {
    let mut world = World::with_verdicts(&[APPROVE], false);
    world.verified();
    assert!(matches!(
        world.decide(&merge_command(12, SHA_A)).await,
        EscalationDecision::Approve
    ));
    let payloads = world.payloads().await;
    assert!(payloads[0]["context"].get("evorch_final_reviews").is_none());
    assert!(!payloads[0].to_string().contains("evorch_final_reviews"));
    let manifests = world.manifests();
    assert!(
        manifests[0]
            .context
            .as_ref()
            .unwrap()
            .evorch_final_reviews
            .is_none()
    );
    assert!(
        !serde_json::to_string(&manifests[0])
            .unwrap()
            .contains("evorch_final_reviews")
    );
}

// Given: a merge command without an explicit repository / When: reviewed / Then: the CI item is
// still presented and no final-review item is
#[tokio::test]
async fn an_implicit_repository_gets_only_the_ci_item() {
    let world = World::with_verdicts(&[APPROVE], false);
    world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
    let now = Instant::now();
    let v = &world.runtime.shared.run_verifications;
    let implicit_view =
        "gh pr view 12 --json state,headRefOid,isDraft,mergeable,mergeStateStatus,reviewDecision"
            .to_owned();
    v.dispatch(world.merge, [("v", "shell")]);
    v.settle(
        world.merge,
        "shell",
        "v",
        candidate_of(&implicit_view),
        &job_result(&view_body(SHA_A)),
        now,
    );
    v.dispatch(world.merge, [("c", "shell")]);
    v.settle(
        world.merge,
        "shell",
        "c",
        candidate_of("gh pr checks 12"),
        &job_result(&checks_body()),
        now,
    );
    v.dispatch(world.merge, [("m", "shell")]);
    let command = format!("gh pr merge 12 --squash --match-head-commit {SHA_A}");
    assert!(matches!(
        world.decide(&command).await,
        EscalationDecision::Approve
    ));
    let payloads = world.payloads().await;
    assert!(payloads[0]["context"].get("run_verification").is_some());
    assert!(payloads[0]["context"].get("evorch_final_reviews").is_none());
}

// Given: a review in progress / When: the Reviewer's output disappears before the model answers
// / Then: the approval is voided without counting a denial
#[tokio::test]
async fn a_reviewer_that_stops_being_completed_voids_a_pending_approval() {
    let release = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(ScriptedModel::gated(
        [Ok(text_response(APPROVE, FinishReason::Stop))],
        release.clone(),
    ));
    let world = World::new(model.clone(), false);
    world.verified();
    world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
    let command = merge_command(12, SHA_A);
    let pending = world.decide(&command);
    let change = async {
        model.wait_for_request(0).await;
        let mut runs = lock_runs(&world.runtime.shared.runs);
        runs.get_mut(&world.reviewer)
            .unwrap()
            .set_phase_for_test(AgentRunPhase::Running);
        release.notify_one();
    };
    let (decision, ()) = tokio::join!(pending, change);
    assert!(
        matches!(&decision, EscalationDecision::Deny { reason } if reason == "review context changed during review"),
        "{}",
        describe(&decision)
    );
    assert_eq!(
        world.runtime.shared.escalation_denials.denials(world.merge),
        0
    );
}

// Given: a review in progress / When: the same Reviewer is replaced by a new completion with
// the same text, a different verdict, or another approving Reviewer is added / Then: each
// change voids the approval
#[tokio::test]
async fn a_new_generation_or_a_changed_set_voids_a_pending_approval() {
    for change in ["same_text", "other_verdict", "added_reviewer"] {
        let release = Arc::new(tokio::sync::Notify::new());
        let model = Arc::new(ScriptedModel::gated(
            [Ok(text_response(APPROVE, FinishReason::Stop))],
            release.clone(),
        ));
        let world = World::new(model.clone(), false);
        world.verified();
        world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
        let command = merge_command(12, SHA_A);
        let pending = world.decide(&command);
        let mutation = async {
            model.wait_for_request(0).await;
            match change {
                "same_text" => {
                    // A new generation with the identical text.
                    world.done(
                        world.reviewer,
                        Some(verdict_line(SHA_A, "PRIMARY", "APPROVE")),
                    );
                    let mut runs = lock_runs(&world.runtime.shared.runs);
                    runs.get_mut(&world.reviewer)
                        .unwrap()
                        .set_completion_generation_for_test(9_999);
                }
                "other_verdict" => {
                    world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "REQUEST_CHANGES"));
                }
                "added_reviewer" => {
                    let added = world
                        .runtime
                        .delegate_background_as_child(
                            world.root,
                            Role::Reviewer,
                            "review 2",
                            RunConfig {
                                review_basis: Some(ReviewBasis {
                                    worker: world.worker,
                                    models: vec![ChainEntryConfig::route("reviewer")],
                                }),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                    world.done(
                        added,
                        Some(verdict_line(SHA_A, "PRIMARY", "REQUEST_CHANGES")),
                    );
                }
                _ => unreachable!(),
            }
            release.notify_one();
        };
        let (decision, ()) = tokio::join!(pending, mutation);
        assert!(
            matches!(&decision, EscalationDecision::Deny { reason } if reason == "review context changed during review"),
            "{change}: {}",
            describe(&decision)
        );
    }
}

// Given: auto review with fallback to the user / When: the sources change while the model fails
// / Then: the user is not asked and no approval is produced
#[tokio::test]
async fn a_changed_set_prevents_fallback_after_a_model_failure() {
    let release = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(ScriptedModel::gated(
        [Err(crate::RuntimeError::Model {
            reason: "provider failed".into(),
        })],
        release.clone(),
    ));
    let world = World::new(model.clone(), true);
    world.verified();
    world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
    let mut events = world.runtime.shared.bus.subscribe();
    let command = merge_command(12, SHA_A);
    let pending = world.decide(&command);
    let mutation = async {
        model.wait_for_request(0).await;
        world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "REQUEST_CHANGES"));
        release.notify_one();
    };
    let (decision, ()) = tokio::join!(pending, mutation);
    assert!(
        matches!(&decision, EscalationDecision::Deny { reason } if reason.starts_with("review context changed during review")),
        "{}",
        describe(&decision)
    );
    assert!(
        !events.drain_pending_snapshot().iter().any(|event| matches!(
            event.kind,
            EventKind::Tool(event_bus::ToolEvent::ApprovalRequested { .. })
        )),
        "no user prompt"
    );
}

// Given: a human approval pending after a model denial / When: the sources change before the
// human answers / Then: the human's approval is voided
#[tokio::test]
async fn a_changed_set_voids_a_human_approval_pending_after_a_model_denial() {
    let model = Arc::new(ScriptedModel::new([Ok(text_response(
        DENY,
        FinishReason::Stop,
    ))]));
    let world = World::new(model, true);
    world.verified();
    world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
    let mut events = world.runtime.shared.bus.subscribe();
    let command = merge_command(12, SHA_A);
    let pending = world.decide(&command);
    let answer = async {
        loop {
            if let EventKind::Tool(event_bus::ToolEvent::ApprovalRequested { call_id, .. }) =
                events.recv().await.unwrap().kind
            {
                world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "REQUEST_CHANGES"));
                sandbox::approval::ApprovalRegistry::for_bus(&world.runtime.shared.bus)
                    .resolve_presented(&call_id, true, sandbox::approval::ApprovalProvenance::CLI)
                    .expect("resolve live approval");
                break;
            }
        }
    };
    let (decision, ()) = tokio::join!(pending, answer);
    assert!(
        matches!(&decision, EscalationDecision::Deny { reason } if reason.starts_with("review context changed during review")),
        "{}",
        describe(&decision)
    );
}

// Given: a stale Reviewer approval for another head / When: the merge pins this head / Then:
// the item is absent
#[tokio::test]
async fn a_verdict_for_another_head_is_not_presented() {
    let world = World::with_verdicts(&[APPROVE], false);
    world.verified();
    world.reviewer_done(&verdict_line(SHA_B, "PRIMARY", "APPROVE"));
    assert!(matches!(
        world.decide(&merge_command(12, SHA_A)).await,
        EscalationDecision::Approve
    ));
    let payloads = world.payloads().await;
    assert!(payloads[0]["context"].get("evorch_final_reviews").is_none());
    let _ = Duration::ZERO;
}

// Given: a compound or reversed view/checks sequence / When: the merge is reviewed / Then:
// neither item is presented, because the run's own verification never pins the target
#[tokio::test]
async fn compound_or_reversed_checks_give_neither_item() {
    for commands in [
        vec![
            format!("{} && {}", view_command(12), checks_command(12)),
            format!("{} && {}", checks_command(12), view_command(12)),
        ],
        vec![checks_command(12), view_command(12)],
    ] {
        let world = World::with_verdicts(&[APPROVE], false);
        world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
        let now = Instant::now();
        let v = &world.runtime.shared.run_verifications;
        for (index, command) in commands.iter().enumerate() {
            let id = format!("c{index}");
            v.dispatch(world.merge, [(id.as_str(), "shell")]);
            let body = if command.starts_with("gh pr view") {
                view_body(SHA_A)
            } else if command.contains("&&") {
                format!("{}\n{}", view_body(SHA_A), checks_body())
            } else {
                checks_body()
            };
            v.settle(
                world.merge,
                "shell",
                &id,
                candidate_of(command),
                &job_result(&body),
                now,
            );
        }
        v.dispatch(world.merge, [("m", "shell")]);
        assert!(matches!(
            world.decide(&merge_command(12, SHA_A)).await,
            EscalationDecision::Approve
        ));
        let payloads = world.payloads().await;
        assert!(payloads[0]["context"].get("run_verification").is_none());
        assert!(payloads[0]["context"].get("evorch_final_reviews").is_none());
        assert!(!payloads[0].to_string().contains("evorch_final_reviews"));
    }
}

// Given: the file-access review route / When: it runs with a registered final Reviewer / Then:
// the item is never part of it: only the shell merge review gets the evidence
#[tokio::test]
async fn the_file_access_route_never_carries_the_item() {
    let world = World::with_verdicts(&[APPROVE], false);
    world.reviewer_done(&verdict_line(SHA_A, "PRIMARY", "APPROVE"));
    let request = tools::tools::shell_escalation::FileAccessRequest {
        tool: "read".into(),
        paths: vec!["/outside/notes".into()],
        write: false,
        justification: "read notes".into(),
        change: None,
        read_range: None,
        search: None,
    };
    assert!(matches!(
        world.gate.decide_file_access(&world.ctx(), &request).await,
        EscalationDecision::Approve
    ));
    let payloads = world.payloads().await;
    assert!(payloads[0]["context"].get("evorch_final_reviews").is_none());
    assert!(!payloads[0].to_string().contains("evorch_final_reviews"));
}
