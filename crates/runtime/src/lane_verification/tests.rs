use super::*;
use crate::lane_close::{BEFORE_CLOSE_COMMIT, LaneCloseRequest};
mod management;
mod restart;
use agents::Role;
use event_bus::{EventBus, EventKind, LifecycleEvent};
use providers::{ContentBlock, FinishReason, Message, ToolSpec};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Default)]
enum Mode {
    #[default]
    Approve,
    Reject,
    Silent,
    Error,
    Hold,
}
type RecordedRequest = (String, Vec<Message>, Vec<ToolSpec>);
#[derive(Default)]
struct Model {
    mode: Mutex<Mode>,
    override_id: Mutex<Option<String>>,
    requests: Mutex<Vec<RecordedRequest>>,
    provider_inputs: Mutex<std::collections::HashMap<String, crate::quiesce::ProviderInput>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl crate::AgentModel for Model {
    fn checkpoint_provider_input(&self, run: &str) -> Option<crate::quiesce::ProviderInput> {
        self.provider_inputs.lock().unwrap().get(run).cloned()
    }
    async fn complete(
        &self,
        ctx: &crate::AgentInvocationContext,
        role: Role,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<providers::ChatResponse, crate::RuntimeError> {
        // Record the fixed mock provider's exact input at the call boundary,
        // so the real safe-point/seal path can be exercised without a bypass.
        self.provider_inputs.lock().unwrap().insert(
            ctx.run_id.clone(),
            crate::quiesce::ProviderInput {
                profile: "test".into(),
                protocol: model::ApiProtocol::OpenAiCompletions,
                edit_tool: config::EditToolConfig::Edit,
                affinity_key: ctx.run_id.clone(),
                replay: None,
                request: providers::ChatRequest {
                    sdk_boundary: None,
                    model: "test".into(),
                    messages: messages.to_vec(),
                    tools: tools.to_vec(),
                    tool_choice: None,
                    temperature: None,
                    max_tokens: None,
                    reasoning_effort: None,
                    service_tier: None,
                    output_schema: None,
                    observation: None,
                    responses_replay: None,
                    access_program: None,
                },
            },
        );
        self.requests
            .lock()
            .unwrap()
            .push((ctx.run_id.clone(), messages.to_vec(), tools.to_vec()));
        if messages.last().is_some_and(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        }) {
            return Ok(text("tool result observed"));
        }
        if let Some(id) = messages
            .last()
            .filter(|m| m.role == providers::Role::User)
            .and_then(|m| {
                m.content.iter().find_map(|b| match b {
                    ContentBlock::Text { text } => text.strip_prefix("FORGED_SUBMIT "),
                    _ => None,
                })
            })
        {
            return Ok(tool(
                "submit_lane_verification",
                json!({"verification_ref":id,"verdict":"approved","checks":[{"criterion_index":0,"passed":true,"evidence_refs":["artifact.txt"]}],"evidence_refs":["artifact.txt"]}),
            ));
        }
        if role == Role::Reviewer {
            let mode = loop {
                let mode = *self.mode.lock().unwrap();
                if matches!(mode, Mode::Hold) {
                    self.entered.notify_one();
                    self.release.notified().await;
                } else {
                    break mode;
                }
            };
            match mode {
                Mode::Hold => {
                    self.entered.notify_one();
                    std::future::pending::<()>().await;
                }
                Mode::Error => {
                    return Err(crate::RuntimeError::Model {
                        reason: "injected reviewer failure".into(),
                    });
                }
                Mode::Silent => return Ok(text("no structured submission")),
                Mode::Approve | Mode::Reject => {}
            }
            let prompt = messages
                .iter()
                .flat_map(|m| m.content.iter())
                .find_map(|b| match b {
                    ContentBlock::Text { text } if text.contains("verification_ref ") => Some(text),
                    _ => None,
                })
                .unwrap();
            let id = prompt
                .split("verification_ref ")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .trim_end_matches(',');
            let override_id = self.override_id.lock().unwrap().clone();
            let id = override_id.as_deref().unwrap_or(id);
            return Ok(tool(
                "submit_lane_verification",
                json!({"verification_ref":id,"verdict":if matches!(mode,Mode::Approve){"approved"}else{"rejected"},"checks":[{"criterion_index":0,"passed":matches!(mode,Mode::Approve),"evidence_refs":["artifact.txt"]}],"evidence_refs":["artifact.txt"],"findings":if matches!(mode,Mode::Approve){Vec::<String>::new()}else{vec!["missing required output".into()]}}),
            ));
        }
        Ok(text("idle"))
    }
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "test".into()
    }
}
fn text(value: &str) -> providers::ChatResponse {
    providers::ChatResponse {
        usage_reported: true,
        message: Message {
            role: providers::Role::Assistant,
            content: vec![ContentBlock::Text { text: value.into() }],
        },
        finish_reason: FinishReason::Stop,
        usage: Default::default(),
    }
}
fn tool(name: &str, input: Value) -> providers::ChatResponse {
    let mut r = text("");
    r.finish_reason = FinishReason::ToolUse;
    r.message.content = vec![ContentBlock::ToolUse {
        id: "submission".into(),
        name: name.into(),
        input,
    }];
    r
}
struct Fixture {
    runtime: AgentRuntime,
    model: Arc<Model>,
    storage: storage::Storage,
    events: event_bus::EventReceiver,
    dir: test_socket_dir::SplitDir,
    lead: RunId,
    lane: crate::lanes::LaneOpened,
}
impl Fixture {
    async fn new(mode: Mode) -> Self {
        let dir = test_socket_dir::SplitDir::new();
        std::fs::write(dir.path().join("artifact.txt"), b"verified contents").unwrap();
        let config = storage::StorageConfig {
            db_path: dir.path().join("lanes.db"),
            ..Default::default()
        };
        let storage = storage::Storage::open(config.clone()).unwrap();
        let bus = Arc::new(EventBus::new(4096));
        let events = bus.subscribe();
        let model = Arc::new(Model::default());
        *model.mode.lock().unwrap() = mode;
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            model.clone(),
        )
        .with_run_store(crate::RunStore::open(&config, storage.handle()).unwrap());
        runtime.set_project_root(dir.path().to_owned()).unwrap();
        let lead = runtime
            .delegate_chat(
                "lead",
                Role::Orchestrator,
                "coordinate".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut f = Self {
            runtime,
            model,
            storage,
            events,
            dir,
            lead,
            lane: crate::lanes::LaneOpened {
                lane_id: String::new(),
                thread_id: String::new(),
                root_run_id: RunId::new(0),
                policy: LanePolicy::Attached,
                created: false,
                started: false,
            },
        };
        f.phase(lead, AgentRunPhase::Waiting).await;
        f.storage
            .handle()
            .link_pull_request(storage::pull_requests::LinkPullRequest {
                thread_id: "lead".into(),
                key: storage::pull_requests::PullRequestKey::github("owner/repo", 1).unwrap(),
                expected_revision: 0,
                at_ns: 1,
            })
            .unwrap();
        f.lane = f
            .runtime
            .open_lane(
                lead,
                "open",
                event_bus::LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "independent deliverable".into(),
                    inputs: vec![],
                    deliverables: vec!["artifact.txt".into()],
                    acceptance_criteria: vec!["artifact is correct".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
            )
            .unwrap();
        f.phase(f.lane.root_run_id, AgentRunPhase::Waiting).await;
        f.report();
        f
    }
    async fn phase(&mut self, run: RunId, phase: AgentRunPhase) {
        loop {
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) = self.events.recv().await.unwrap().kind
                && run_id == run.to_string()
            {
                assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
                if to == phase {
                    return;
                }
            }
        }
    }
    fn report(&self) {
        self.storage
            .handle()
            .append_lane_report_with_delivery(
                self.lane.lane_id.clone(),
                1,
                event_bus::LaneReportInput {
                    artifact_revision: Some(ArtifactRevision::Sha256(format!(
                        "{:x}",
                        Sha256::digest(b"verified contents")
                    ))),
                    failure_episode: None,
                    status: event_bus::LaneStatus::Ready,
                    summary: "ready".into(),
                    artifact_refs: vec![event_bus::LaneArtifactRef::Path {
                        path: "artifact.txt".into(),
                    }],
                    needs_human: false,
                    question_refs: vec![],
                    reason_code: None,
                    producer: event_bus::lane::LaneReportProducer::LaneAgent,
                },
                crate::run_store::review_time_ns(),
            )
            .unwrap();
    }
    async fn verify(&self) -> LaneVerification {
        let seq = self
            .storage
            .handle()
            .lane(&self.lane.lane_id)
            .unwrap()
            .unwrap()
            .latest_report_seq;
        self.runtime
            .verify_lane(self.lead, &self.lane.lane_id, seq)
            .await
            .unwrap()
    }
    /// The close a lead sends after observing what `v` was started for.
    fn close_request(
        &self,
        v: Option<&LaneVerification>,
        target: &LaneVerificationTarget,
    ) -> LaneCloseRequest {
        LaneCloseRequest {
            lane_id: self.lane.lane_id.clone(),
            ready_seq: target.ready_seq,
            expected_management_revision: target.management_revision,
            expected_request_revision: target.request_revision,
            note: "accepted on my own judgement".into(),
            verification_id: v.map(|v| v.verification_id),
        }
    }
    async fn close(&self, v: &LaneVerification) -> Result<LaneCloseResult, LaneError> {
        self.runtime
            .close_lane(self.lead, self.close_request(Some(v), &v.target))
    }
    async fn cleanup(&self) {
        for run in [self.lead, self.lane.root_run_id] {
            self.runtime.cancel(run).unwrap();
            let _ = self.runtime.wait(run).await;
        }
    }
}
#[tokio::test]
async fn approved_reviewer_completes_and_close_is_idempotent_without_pr() {
    let f = Fixture::new(Mode::Approve).await;
    let v = f.verify().await;
    let reviewer = v.reviewer_run_id.parse().unwrap();
    f.runtime.wait(reviewer).await.unwrap();
    let saved = f
        .storage
        .handle()
        .lane_verification(v.verification_id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, LaneVerificationState::Completed);
    let closed = f.close(&v).await.unwrap();
    assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
    assert_eq!(closed.kind, LaneCloseKind::LeadClosed);
    let review = closed.review.clone().unwrap();
    assert_eq!(review.verification_id, v.verification_id);
    assert_eq!(review.verdict, Some(LaneVerificationVerdict::Approved));
    assert!(!review.artifact_rechecked_at_close);
    let retry = f.close(&v).await.unwrap();
    // A retry without the review attached still returns the close that stands.
    let alternate = f
        .runtime
        .close_lane(f.lead, f.close_request(None, &v.target))
        .unwrap();
    assert_eq!(alternate.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(alternate.review, closed.review);
    assert_eq!(alternate.close_id, closed.close_id);
    assert_eq!(retry.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(retry.close_id, closed.close_id);
    {
        let requests = f.model.requests.lock().unwrap();
        let (_, _, tools) = requests
            .iter()
            .find(|(run, _, _)| run == &v.reviewer_run_id)
            .unwrap();
        assert!(tools.iter().any(|t| t.name == "submit_lane_verification"));
        assert!(!tools.iter().any(|t| matches!(
            t.name.as_str(),
            "delegate" | "shell" | "write" | "submit_goal_review" | "lane_close"
        )));
    }
    let submission = saved.submission.unwrap();
    assert_eq!(
        f.storage
            .handle()
            .submit_lane_verification(
                v.verification_id,
                v.reviewer_run_id.clone(),
                submission,
                crate::run_store::review_time_ns()
            )
            .unwrap_err()
            .to_string(),
        "already_submitted"
    );
    f.cleanup().await;
}
#[tokio::test]
async fn no_review_outcome_blocks_a_lead_close() {
    for mode in [Mode::Silent, Mode::Error, Mode::Hold, Mode::Reject] {
        let f = Fixture::new(mode).await;
        let v = f.verify().await;
        let reviewer = v.reviewer_run_id.parse().unwrap();
        let closed = if matches!(mode, Mode::Hold) {
            // The Reviewer is still running; the lead decides without waiting for it.
            f.model.entered.notified().await;
            let closed = f.close(&v).await.unwrap();
            f.runtime.cancel(reviewer).unwrap();
            let _ = f.runtime.wait(reviewer).await;
            closed
        } else {
            let _ = f.runtime.wait(reviewer).await;
            f.close(&v).await.unwrap()
        };
        assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
        assert_eq!(closed.kind, LaneCloseKind::LeadClosed);
        let review = closed.review.unwrap();
        match mode {
            Mode::Reject => {
                assert_eq!(review.state, LaneVerificationState::Completed);
                assert_eq!(review.verdict, Some(LaneVerificationVerdict::Rejected));
            }
            // Still running when the lead decided: attached as it was.
            Mode::Hold => {
                assert_eq!(review.state, LaneVerificationState::Pending);
                assert_eq!(review.verdict, None);
            }
            // Ended without a submission (silently or by failing): Incomplete, which is not
            // a rejection and is not shown as still under review.
            _ => {
                assert_eq!(review.state, LaneVerificationState::Incomplete);
                assert_eq!(review.verdict, None);
            }
        }
        if matches!(mode, Mode::Hold) {
            // The cancelled Reviewer's verification is written back as Incomplete; the
            // close that was already decided keeps the state it saw.
            let saved = f
                .storage
                .handle()
                .lane_verification(v.verification_id)
                .unwrap()
                .unwrap();
            assert_eq!(saved.state, LaneVerificationState::Incomplete);
        }
        f.cleanup().await;
    }
}
#[tokio::test]
async fn a_new_close_tells_the_hosts_to_read_the_lane_again_and_one_that_stood_does_not() {
    let f = Fixture::new(Mode::Approve).await;
    let v = f.verify().await;
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    let mut seen = f.runtime.event_bus().subscribe();
    let closes = |seen: &mut event_bus::EventReceiver| {
        seen.drain_pending_snapshot()
            .into_iter()
            .filter(|event| {
                matches!(&event.kind, EventKind::Diagnostic(d)
                    if d.source == "lane_delivery"
                        && d.code == event_bus::event::diagnostic_codes::LANE_CLOSED
                        && d.thread_id.as_deref() == Some(f.lane.thread_id.as_str()))
            })
            .count()
    };
    assert_eq!(closes(&mut seen), 0);
    let closed = f.close(&v).await.unwrap();
    assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
    assert_eq!(closes(&mut seen), 1);
    let again = f.close(&v).await.unwrap();
    assert_eq!(again.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(closes(&mut seen), 0);
    f.cleanup().await;
}
/// What the hosts hear about `lane`: a lane-delivery diagnostic on its thread
/// with the input code, and a brief revision ledger event.
fn host_signals(
    seen: &mut event_bus::EventReceiver,
    lane: &crate::lanes::LaneOpened,
) -> (usize, usize) {
    let (mut diagnostics, mut revisions) = (0, 0);
    for event in seen.drain_pending_snapshot() {
        match &event.kind {
            EventKind::Diagnostic(d)
                if d.source == "lane_delivery"
                    && d.code == event_bus::event::diagnostic_codes::LANE_INPUT_ACCEPTED
                    && d.thread_id.as_deref() == Some(lane.thread_id.as_str()) =>
            {
                diagnostics += 1;
            }
            EventKind::Ledger(event_bus::LedgerEvent::LaneBriefRevised { lane_id, .. })
                if *lane_id == lane.lane_id =>
            {
                revisions += 1;
            }
            _ => {}
        }
    }
    (diagnostics, revisions)
}
#[tokio::test]
async fn a_user_input_that_clears_the_close_tells_the_hosts_to_read_the_lane_again() {
    let mut f = Fixture::new(Mode::Approve).await;
    let v = f.verify().await;
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    f.close(&v).await.unwrap();
    let lane_id = f.lane.lane_id.clone();
    assert!(
        f.storage
            .handle()
            .current_lane_close(lane_id.clone())
            .unwrap()
            .is_some()
    );
    let mut seen = f.runtime.event_bus().subscribe();
    f.runtime
        .send_message(f.lane.root_run_id, "please continue the lane".into())
        .unwrap();
    let lane_root = f.lane.root_run_id;
    f.phase(lane_root, AgentRunPhase::Waiting).await;
    assert!(
        f.storage
            .handle()
            .current_lane_close(lane_id)
            .unwrap()
            .is_none()
    );
    let (inputs, _) = host_signals(&mut seen, &f.lane);
    assert_eq!(inputs, 1);
    f.cleanup().await;
}
#[tokio::test]
async fn a_brief_revision_that_clears_the_close_is_announced_and_a_supplement_is_not() {
    let f = Fixture::new(Mode::Approve).await;
    let v = f.verify().await;
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    f.close(&v).await.unwrap();
    let lane = f.storage.handle().lane(&f.lane.lane_id).unwrap().unwrap();
    let instruct = |operation_id: &str, brief_revision, action| {
        f.runtime
            .send_lane_instruction(
                f.lead,
                crate::lane_instructions::LaneInstructionRequest {
                    operation_id: operation_id.into(),
                    lane_id: f.lane.lane_id.clone(),
                    expected_management_revision: lane.management_revision,
                    expected_brief_revision: brief_revision,
                    action,
                },
            )
            .unwrap()
    };
    let mut seen = f.runtime.event_bus().subscribe();
    instruct(
        "supplement",
        lane.brief_revision,
        crate::lane_instructions::LaneInstructionAction::Supplement {
            message: "also mind the edge case".into(),
        },
    );
    assert_eq!(host_signals(&mut seen, &f.lane), (0, 0));
    assert!(
        f.storage
            .handle()
            .current_lane_close(f.lane.lane_id.clone())
            .unwrap()
            .is_some()
    );
    let mut revised = lane.brief.clone();
    revised.objective = "a different deliverable".into();
    let revision = |operation_id| {
        instruct(
            operation_id,
            lane.brief_revision,
            crate::lane_instructions::LaneInstructionAction::ReviseBrief {
                brief: revised.clone(),
            },
        )
    };
    revision("revise");
    assert!(
        f.storage
            .handle()
            .current_lane_close(f.lane.lane_id.clone())
            .unwrap()
            .is_none()
    );
    assert_eq!(host_signals(&mut seen, &f.lane), (0, 1));
    // A retry is answered from the receipt and announces nothing again.
    assert!(revision("revise").operation.replayed);
    assert_eq!(host_signals(&mut seen, &f.lane), (0, 0));
    f.cleanup().await;
}
#[tokio::test]
async fn a_changed_artifact_and_a_new_report_do_not_rewrite_evidence_and_a_stale_close_is_rejected()
{
    let f = Fixture::new(Mode::Approve).await;
    let v = f.verify().await;
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    let old = f
        .storage
        .handle()
        .lane_verification(v.verification_id)
        .unwrap();
    // A close never re-observes the artifact.
    std::fs::write(f.dir.path().join("artifact.txt"), b"unreviewed edit").unwrap();
    let request = f.close_request(Some(&v), &v.target);
    f.runtime.close_lane(f.lead, request.clone()).unwrap();
    f.report();
    assert!(
        f.storage
            .handle()
            .current_lane_close(f.lane.lane_id.clone())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        f.runtime.close_lane(f.lead, request).unwrap_err().code,
        "stale_ready"
    );
    assert_eq!(
        f.storage
            .handle()
            .lane_verification(v.verification_id)
            .unwrap(),
        old
    );
    f.cleanup().await;
}
#[tokio::test]
async fn verify_starts_a_reviewer_with_a_caveat_when_the_artifact_changed() {
    let f = Fixture::new(Mode::Approve).await;
    std::fs::write(f.dir.path().join("artifact.txt"), b"edited since the Ready").unwrap();
    let v = f.verify().await;
    assert!(
        v.caveats.iter().any(|c| c.contains("artifact differs")),
        "{:?}",
        v.caveats
    );
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    let closed = f.close(&v).await.unwrap();
    assert_eq!(closed.review.unwrap().caveats, v.caveats);
    f.cleanup().await;
}
#[tokio::test]
async fn a_revised_brief_makes_an_older_ready_unclosable_by_the_lead() {
    let f = Fixture::new(Mode::Approve).await;
    let lane = f.storage.handle().lane(&f.lane.lane_id).unwrap().unwrap();
    let mut brief = lane.brief.clone();
    brief.constraints.push("a new constraint".into());
    f.storage
        .handle()
        .revise_lane_brief(&lane.lane_id, lane.brief_revision, brief, 3)
        .unwrap();
    // The lead re-reads every revision after the revision and still holds the old Ready.
    let now = f
        .storage
        .handle()
        .lane_close_context(f.lane.lane_id.clone())
        .unwrap();
    let request = LaneCloseRequest {
        lane_id: f.lane.lane_id.clone(),
        ready_seq: now.latest_ready_seq.unwrap(),
        expected_management_revision: now.management_revision,
        expected_request_revision: now.request_revision,
        note: "closing the old Ready".into(),
        verification_id: None,
    };
    assert_eq!(
        f.runtime.close_lane(f.lead, request).unwrap_err().code,
        "stale_brief"
    );
    assert!(
        f.storage
            .handle()
            .current_lane_close(f.lane.lane_id.clone())
            .unwrap()
            .is_none()
    );
    // A Ready for the revised brief closes.
    f.report();
    let now = f
        .storage
        .handle()
        .lane_close_context(f.lane.lane_id.clone())
        .unwrap();
    let request = LaneCloseRequest {
        lane_id: f.lane.lane_id.clone(),
        ready_seq: now.latest_ready_seq.unwrap(),
        expected_management_revision: now.management_revision,
        expected_request_revision: now.request_revision,
        note: "closing the new Ready".into(),
        verification_id: None,
    };
    f.runtime.close_lane(f.lead, request).unwrap();
    f.cleanup().await;
}
#[tokio::test]
async fn a_root_replaced_between_authorization_and_commit_cannot_close() {
    let f = Fixture::new(Mode::Approve).await;
    let now = f
        .storage
        .handle()
        .lane_close_context(f.lane.lane_id.clone())
        .unwrap();
    let request = LaneCloseRequest {
        lane_id: f.lane.lane_id.clone(),
        ready_seq: now.latest_ready_seq.unwrap(),
        expected_management_revision: now.management_revision,
        expected_request_revision: now.request_revision,
        note: "close".into(),
        verification_id: None,
    };
    let db = f.dir.path().join("lanes.db");
    BEFORE_CLOSE_COMMIT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            // Stop followed by a restart: the lead thread's root is another run now.
            rusqlite::Connection::open(db)
                .unwrap()
                .execute(
                    "UPDATE threads SET root_run_id='the-restarted-root' WHERE thread_id='lead'",
                    [],
                )
                .unwrap();
        }))
    });
    assert_eq!(
        f.runtime.close_lane(f.lead, request).unwrap_err().code,
        "not_current_lead"
    );
    assert!(
        f.storage
            .handle()
            .current_lane_close(f.lane.lane_id.clone())
            .unwrap()
            .is_none()
    );
    f.cleanup().await;
}
#[tokio::test]
async fn pr_requirement_is_explicit_and_lane_never_inherits_parent_pr() {
    let f = Fixture::new(Mode::Approve).await;
    assert!(
        f.storage
            .handle()
            .pull_request_thread_state("lead")
            .unwrap()
            .primary()
            .cloned()
            .is_some()
    );
    assert!(
        f.storage
            .handle()
            .pull_request_thread_state(&f.lane.thread_id)
            .unwrap()
            .primary()
            .cloned()
            .is_none()
    );
    let mut lane = f.storage.handle().lane(&f.lane.lane_id).unwrap().unwrap();
    lane.brief.verification_requirements.pull_request = true;
    // Test the enforcement entry directly; the serialized brief is also checked by
    // storage's revision CAS when a real brief update races verify/submit/close.
    assert_eq!(
        f.runtime.verification_pr(&lane).await.unwrap_err().code,
        "evidence_unavailable"
    );
    // For a review that is only a caveat, never a refusal.
    let (evidence, review, caveats) = f.runtime.verification_pr_advisory(&lane).await;
    assert!(evidence.is_none() && review.is_none());
    assert_eq!(caveats.len(), 1);
    f.cleanup().await;
}
#[test]
fn artifact_paths_are_single_regular_files_inside_allowed_roots() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let roots = vec![dir.path().to_owned()];
    let file = dir.path().join("one");
    std::fs::write(&file, b"data").unwrap();
    assert_eq!(
        file_digest(&file, &roots).unwrap(),
        format!("{:x}", Sha256::digest(b"data"))
    );
    assert_eq!(
        file_digest(dir.path(), &roots).unwrap_err().code,
        "evidence_unavailable"
    );
    let escape = outside.path().join("escape");
    std::fs::write(&escape, b"data").unwrap();
    assert_eq!(
        file_digest(&escape, &roots).unwrap_err().code,
        "evidence_unavailable"
    );
    #[cfg(unix)]
    {
        let link = dir.path().join("symlink");
        std::os::unix::fs::symlink(escape, &link).unwrap();
        assert_eq!(
            file_digest(&link, &roots).unwrap_err().code,
            "evidence_unavailable"
        );
    }
}
#[test]
fn reviewer_purpose_is_required_and_wrong_roles_get_no_submit_capability() {
    for role in [
        Role::Orchestrator,
        Role::Worker,
        Role::Advisor,
        Role::Reviewer,
    ] {
        let general = crate::ExecutionPolicy::for_role(role)
            .for_run_config(&RunConfig::default(), role == Role::Orchestrator);
        assert!(general.authorize("submit_lane_verification").is_err());
        let config = RunConfig {
            purpose: RunPurpose::LaneVerification {
                verification_id: VerificationId([1; 16]),
                lead_root: RunId::new(1),
            },
            ..Default::default()
        };
        let policy = crate::ExecutionPolicy::for_role(role).for_run_config(&config, false);
        assert_eq!(
            policy.authorize("submit_lane_verification").is_ok(),
            role == Role::Reviewer
        );
        assert!(policy.authorize("shell").is_err());
        assert!(policy.authorize("lane_close").is_err());
    }
    for invalid in ["", "éééééééééééééééé", "0000000000000000000000000000000g"] {
        assert!(parse_id(invalid).is_err());
    }
    assert_eq!(
        parse_id(&VerificationId([1; 16]).to_string()).unwrap(),
        VerificationId([1; 16])
    );
}

struct Clock(std::sync::atomic::AtomicI64);
impl crate::pull_requests::WallClock for Clock {
    fn now_ns(&self) -> i64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}
struct Environment {
    run: String,
    thread: String,
}
impl crate::pull_requests::ThreadEnvironment for Environment {
    fn thread_of_run(&self, run: &str) -> Option<String> {
        (run == self.run).then(|| self.thread.clone())
    }
    fn checkout_directories(&self, _: &str) -> Vec<PathBuf> {
        vec![]
    }
}
fn facts() -> storage::pull_requests::PullRequestFacts {
    use storage::pull_requests::*;
    PullRequestFacts {
        state: PullRequestState::Open,
        base_branch: "main".into(),
        head_repository: Some("owner/repo".into()),
        head_branch: "feature".into(),
        head_sha: "a".repeat(40),
        checks: vec![],
        checks_complete: true,
        review_decision: ReviewDecision::Approved,
    }
}
fn require_pr(f: &Fixture) -> LaneRecord {
    let lane = f.storage.handle().lane(&f.lane.lane_id).unwrap().unwrap();
    let mut brief = lane.brief;
    brief.verification_requirements.pull_request = true;
    f.storage
        .handle()
        .revise_lane_brief(&lane.lane_id, lane.brief_revision, brief, 2)
        .unwrap();
    f.report();
    f.storage.handle().lane(&lane.lane_id).unwrap().unwrap()
}
fn install_pr(
    f: &Fixture,
) -> (
    crate::pull_requests::PullRequestService,
    Arc<Clock>,
    crate::pull_requests::FakePullRequestSource,
    storage::pull_requests::PullRequestKey,
) {
    let key = storage::pull_requests::PullRequestKey::github("owner/repo", 2).unwrap();
    f.storage
        .handle()
        .link_pull_request(storage::pull_requests::LinkPullRequest {
            thread_id: f.lane.thread_id.clone(),
            key: key.clone(),
            expected_revision: 0,
            at_ns: 2,
        })
        .unwrap();
    let clock = Arc::new(Clock(std::sync::atomic::AtomicI64::new(1_000_000_000_000)));
    let source = crate::pull_requests::FakePullRequestSource::default();
    let service =
        crate::pull_requests::PullRequestService::start(crate::pull_requests::ServiceParts {
            storage: f.storage.handle(),
            source: Arc::new(source.clone()),
            environment: Arc::new(Environment {
                run: f.lane.root_run_id.to_string(),
                thread: f.lane.thread_id.clone(),
            }),
            bus: f.runtime.shared.bus.clone(),
            settings: config::PullRequestsConfig {
                enabled: true,
                ..Default::default()
            },
            clock: clock.clone(),
        })
        .unwrap();
    f.runtime
        .shared
        .pull_requests
        .set(service.clone())
        .unwrap_or_else(|_| panic!("already installed"));
    (service, clock, source, key)
}
#[tokio::test]
async fn fresh_pr_versions_are_bound_to_a_review_and_a_close_never_fetches_or_checks_them() {
    use crate::pull_requests::WallClock;
    use storage::pull_requests::*;
    let f = Fixture::new(Mode::Approve).await;
    let lane = require_pr(&f);
    let (service, clock, source, key) = install_pr(&f);
    assert_eq!(
        f.runtime.verification_pr(&lane).await.unwrap_err().code,
        "evidence_unavailable"
    );
    // Missing PR facts: the review still starts, with the missing facts noted.
    let early = f
        .runtime
        .verify_lane(f.lead, &lane.lane_id, lane.latest_report_seq)
        .await
        .unwrap();
    assert!(early.pr_evidence.is_none());
    assert!(
        early
            .caveats
            .iter()
            .any(|c| c.contains("PR facts were not available")),
        "{:?}",
        early.caveats
    );
    f.runtime
        .wait(early.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    let seq = f.storage.handle().begin_pull_request_fetch(&key).unwrap();
    f.storage
        .handle()
        .commit_pull_request_fetch(&key, seq, facts(), clock.now_ns())
        .unwrap();
    let v = f.verify().await;
    assert!(v.pr_evidence.is_some());
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    let original = f
        .storage
        .handle()
        .lane_verification(v.verification_id)
        .unwrap();
    // A newer same-content fresh fetch can be used by close, not by rewriting v.
    let seq = f.storage.handle().begin_pull_request_fetch(&key).unwrap();
    f.storage
        .handle()
        .commit_pull_request_fetch(&key, seq, facts(), clock.now_ns() + 1)
        .unwrap();
    let fetches_before_close = source.calls().len();
    let closed = f.close(&v).await.unwrap();
    assert_eq!(
        source.calls().len(),
        fetches_before_close,
        "close must never fetch"
    );
    assert_eq!(closed.review.unwrap().pr_evidence, v.pr_evidence);
    clock.0.store(
        clock.now_ns() + 61_000_000_000,
        std::sync::atomic::Ordering::SeqCst,
    );
    // TooOld facts, no refresh: the close that stands is returned.
    assert_eq!(
        f.close(&v).await.unwrap().outcome,
        LaneCloseOutcome::AlreadyClosed
    );
    let seq = f.storage.handle().begin_pull_request_fetch(&key).unwrap();
    f.storage
        .handle()
        .fail_pull_request_fetch(
            &key,
            seq,
            FetchFailure {
                kind: FetchErrorKind::Network,
                message: "injected".into(),
            },
            clock.now_ns(),
        )
        .unwrap();
    assert_eq!(
        f.close(&v).await.unwrap().outcome,
        LaneCloseOutcome::AlreadyClosed
    ); // LastFetchFailed

    assert_eq!(
        f.storage
            .handle()
            .lane_verification(v.verification_id)
            .unwrap(),
        original
    );
    service.shutdown();
    f.cleanup().await;
}
#[tokio::test]
async fn relink_head_and_required_facts_changes_never_reject_a_close() {
    use crate::pull_requests::WallClock;
    for change in ["head", "checks", "link"] {
        let f = Fixture::new(Mode::Approve).await;
        require_pr(&f);
        let (service, clock, source, key) = install_pr(&f);
        let seq = f.storage.handle().begin_pull_request_fetch(&key).unwrap();
        f.storage
            .handle()
            .commit_pull_request_fetch(&key, seq, facts(), clock.now_ns())
            .unwrap();
        let v = f.verify().await;
        f.runtime
            .wait(v.reviewer_run_id.parse().unwrap())
            .await
            .unwrap();
        if change == "link" {
            f.storage
                .handle()
                .link_pull_request(storage::pull_requests::LinkPullRequest {
                    thread_id: f.lane.thread_id.clone(),
                    key: storage::pull_requests::PullRequestKey::github("owner/repo", 3).unwrap(),
                    expected_revision: 1,
                    at_ns: 3,
                })
                .unwrap();
        } else {
            let mut changed = facts();
            if change == "head" {
                changed.head_sha = "b".repeat(40);
            } else {
                changed.checks_complete = false;
            }
            let seq = f.storage.handle().begin_pull_request_fetch(&key).unwrap();
            f.storage
                .handle()
                .commit_pull_request_fetch(&key, seq, changed, clock.now_ns())
                .unwrap();
        }
        let fetches_before_close = source.calls().len();
        let closed = f.close(&v).await.unwrap();
        assert_eq!(closed.review.unwrap().pr_evidence, v.pr_evidence);
        assert_eq!(
            source.calls().len(),
            fetches_before_close,
            "close never fetches"
        );
        service.shutdown();
        f.cleanup().await;
    }
}
#[tokio::test]
async fn only_current_lead_can_verify_and_detached_lanes_are_not_closable() {
    let f = Fixture::new(Mode::Hold).await;
    let v = f.verify().await;
    f.model.entered.notified().await;
    assert_eq!(
        f.runtime
            .verify_lane(f.lane.root_run_id, &f.lane.lane_id, 1)
            .await
            .unwrap_err()
            .code,
        "not_current_lead"
    );
    assert_eq!(
        f.runtime
            .verify_lane(f.lead, &f.lane.lane_id, 0)
            .await
            .unwrap_err()
            .code,
        "stale_ready"
    );
    let lane = f.storage.handle().lane(&f.lane.lane_id).unwrap().unwrap();
    f.storage
        .handle()
        .apply_lane_management_transition(
            storage::lane_management::LaneManagementRequest {
                operation_id: format!("transition:{}", 3),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: lane.management_revision,
                action: storage::lane_management::LaneManagementAction::Detach,
            },
            storage::lane_management::LaneManagementActor::User,
            None,
            3,
        )
        .unwrap();
    let request = f.close_request(Some(&v), &v.target);
    assert_eq!(
        f.runtime
            .close_lane(f.lane.root_run_id, request.clone())
            .unwrap_err()
            .code,
        "not_current_lead"
    );
    assert_eq!(f.close(&v).await.unwrap_err().code, "not_attached");
    f.runtime
        .cancel(v.reviewer_run_id.parse().unwrap())
        .unwrap();
    let _ = f.runtime.wait(v.reviewer_run_id.parse().unwrap()).await;
    f.cleanup().await;
}

#[tokio::test]
async fn forged_lead_worker_advisor_and_different_verification_reviewer_cannot_submit() {
    let mut f = Fixture::new(Mode::Hold).await;
    let v = f.verify().await;
    f.model.entered.notified().await;
    let prompt = format!("FORGED_SUBMIT {}", v.verification_id);
    f.runtime.send_message(f.lead, prompt.clone()).unwrap();
    f.phase(f.lead, AgentRunPhase::Waiting).await;
    for role in [Role::Worker, Role::Advisor, Role::Reviewer] {
        let run = f
            .runtime
            .delegate_background_as_child(f.lead, role, prompt.clone(), RunConfig::default())
            .unwrap();
        f.runtime.wait(run).await.unwrap();
    }
    assert_eq!(
        f.storage
            .handle()
            .lane_verification(v.verification_id)
            .unwrap()
            .unwrap()
            .state,
        LaneVerificationState::Pending
    );
    *f.model.mode.lock().unwrap() = Mode::Approve;
    *f.model.override_id.lock().unwrap() = Some(v.verification_id.to_string());
    let other = f.verify().await;
    f.runtime
        .wait(other.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    assert_ne!(other.verification_id, v.verification_id);
    // The held Reviewer still runs; the other one ended without a submission.
    for (id, expected) in [
        (v.verification_id, LaneVerificationState::Pending),
        (other.verification_id, LaneVerificationState::Incomplete),
    ] {
        let saved = f.storage.handle().lane_verification(id).unwrap().unwrap();
        assert_eq!(saved.state, expected);
        assert!(saved.submission.is_none());
    }
    {
        let requests = f.model.requests.lock().unwrap();
        let wrong = requests
            .iter()
            .rfind(|(run, _, _)| run == &other.reviewer_run_id)
            .unwrap();
        assert!(wrong.1.iter().any(|m|m.content.iter().any(|b|matches!(b,ContentBlock::ToolResult{content,is_error:true,..} if serde_json::to_string(content).unwrap().contains("not_responder")))));
    }
    f.runtime
        .cancel(v.reviewer_run_id.parse().unwrap())
        .unwrap();
    let _ = f.runtime.wait(v.reviewer_run_id.parse().unwrap()).await;
    f.cleanup().await;
}
#[tokio::test]
async fn a_submission_without_normal_reviewer_termination_is_not_complete_but_never_blocks_a_close()
{
    let f = Fixture::new(Mode::Hold).await;
    let v = f.verify().await;
    f.model.entered.notified().await;
    let result = LaneVerificationSubmission {
        verdict: LaneVerificationVerdict::Approved,
        checks: vec![LaneCriterionCheck {
            criterion_index: 0,
            passed: true,
            evidence_refs: vec!["artifact.txt".into()],
        }],
        result_ref: "runtime-test-result".into(),
        result_digest: "a".repeat(64),
    };
    f.storage
        .handle()
        .submit_lane_verification(
            v.verification_id,
            v.reviewer_run_id.clone(),
            result,
            crate::run_store::review_time_ns(),
        )
        .unwrap();
    // Submitted but still running: attachable, recorded as submitted.
    let closed = f.close(&v).await.unwrap();
    assert_eq!(
        closed.review.unwrap().state,
        LaneVerificationState::Submitted
    );
    f.runtime
        .cancel(v.reviewer_run_id.parse().unwrap())
        .unwrap();
    let _ = f.runtime.wait(v.reviewer_run_id.parse().unwrap()).await;
    // Cancelled before a normal end: the submission is kept, but the review is
    // Incomplete, never Completed.
    let saved = f
        .storage
        .handle()
        .lane_verification(v.verification_id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, LaneVerificationState::Incomplete);
    assert!(saved.submission.is_some());
    assert_eq!(
        f.close(&v).await.unwrap().outcome,
        LaneCloseOutcome::AlreadyClosed
    );
    f.cleanup().await;
}

#[tokio::test]
async fn lane_input_report_and_brief_changes_do_not_discard_a_review_in_flight() {
    for change in ["input", "report", "brief"] {
        let mut f = Fixture::new(Mode::Hold).await;
        let v = f.verify().await;
        f.model.entered.notified().await;
        match change {
            "input" => {
                f.runtime
                    .send_message(f.lane.root_run_id, "new lane-specific request".into())
                    .unwrap();
                f.phase(f.lane.root_run_id, AgentRunPhase::Waiting).await;
            }
            "report" => f.report(),
            "brief" => {
                let lane = f.storage.handle().lane(&f.lane.lane_id).unwrap().unwrap();
                let mut brief = lane.brief;
                brief.constraints.push("new constraint".into());
                f.storage
                    .handle()
                    .revise_lane_brief(&lane.lane_id, lane.brief_revision, brief, 3)
                    .unwrap();
            }
            _ => unreachable!(),
        }
        *f.model.mode.lock().unwrap() = Mode::Approve;
        f.model.release.notify_one();
        f.runtime
            .wait(v.reviewer_run_id.parse().unwrap())
            .await
            .unwrap();
        let saved = f
            .storage
            .handle()
            .lane_verification(v.verification_id)
            .unwrap()
            .unwrap();
        // The review is a reference for an older observation: kept, not discarded.
        assert!(saved.submission.is_some());
        assert_eq!(saved.state, LaneVerificationState::Completed);
        let current = f
            .storage
            .handle()
            .lane_close_context(f.lane.lane_id.clone())
            .unwrap();
        let mut target = v.target.clone();
        target.ready_seq = current.latest_ready_seq.unwrap();
        target.request_revision = current.request_revision;
        let attempt = f
            .runtime
            .close_lane(f.lead, f.close_request(Some(&v), &target));
        match change {
            // The Ready is for the old brief.
            "brief" => assert_eq!(attempt.unwrap_err().code, "stale_brief"),
            // The Ready is a newer one; the review was of the older Ready.
            "report" => assert!(!attempt.unwrap().review.unwrap().targets_this_ready),
            _ => assert!(attempt.unwrap().review.unwrap().targets_this_ready),
        }
        f.cleanup().await;
    }
}
#[tokio::test]
async fn untargeted_lead_input_preserves_evidence_but_lane_input_reopens_current_close() {
    let mut f = Fixture::new(Mode::Approve).await;
    let v = f.verify().await;
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    let before = f
        .storage
        .handle()
        .lane_verification_target(f.lane.lane_id.clone())
        .unwrap();
    f.runtime
        .send_message(f.lead, "unassigned new request for lead".into())
        .unwrap();
    f.phase(f.lead, AgentRunPhase::Waiting).await;
    assert_eq!(
        f.storage
            .handle()
            .lane_verification_target(f.lane.lane_id.clone())
            .unwrap(),
        before
    );
    let request = f.close_request(Some(&v), &v.target);
    let closed = f.runtime.close_lane(f.lead, request.clone()).unwrap();
    let saved = f
        .storage
        .handle()
        .lane_verification(v.verification_id)
        .unwrap();
    f.runtime
        .send_message(f.lane.root_run_id, "new lane requirement".into())
        .unwrap();
    f.phase(f.lane.root_run_id, AgentRunPhase::Waiting).await;
    assert!(
        f.storage
            .handle()
            .current_lane_close(f.lane.lane_id.clone())
            .unwrap()
            .is_none()
    );
    // The old request is stale; it cannot close again by retry.
    assert_eq!(
        f.runtime.close_lane(f.lead, request).unwrap_err().code,
        "stale_request"
    );
    assert_eq!(
        f.storage
            .handle()
            .lane_verification(v.verification_id)
            .unwrap(),
        saved
    );
    assert_ne!(closed.close_id, "");
    f.cleanup().await;
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
/// Commits `artifact.txt` on `feature` in the fixture directory and reports that commit as
/// the lane's Ready artifact. Returns `(head, tree)`.
fn commit_fixture(f: &Fixture) -> (String, String) {
    let dir = f.dir.path();
    git(dir, &["init", "-q"]);
    git(dir, &["symbolic-ref", "HEAD", "refs/heads/feature"]);
    git(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ],
    );
    std::fs::write(dir.join(".gitignore"), "lanes.db*\n").unwrap();
    git(dir, &["add", "--", ".gitignore", "artifact.txt"]);
    let tree = git(dir, &["write-tree"]);
    let head = git(dir, &["commit-tree", &tree, "-m", "fixture"]);
    git(dir, &["update-ref", "refs/heads/feature", &head]);
    let lane = f.storage.handle().lane(&f.lane.lane_id).unwrap().unwrap();
    let mut brief = lane.brief;
    brief.workspace.branch = Some("feature".into());
    brief.workspace.worktree = Some(dir.to_string_lossy().into());
    f.storage
        .handle()
        .revise_lane_brief(&lane.lane_id, lane.brief_revision, brief, 3)
        .unwrap();
    f.storage
        .handle()
        .append_lane_report_with_delivery(
            lane.lane_id,
            1,
            event_bus::LaneReportInput {
                artifact_revision: Some(ArtifactRevision::CommitSha(head.clone())),
                failure_episode: None,
                status: event_bus::LaneStatus::Ready,
                summary: "committed".into(),
                artifact_refs: vec![event_bus::LaneArtifactRef::Path {
                    path: "artifact.txt".into(),
                }],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: event_bus::lane::LaneReportProducer::LaneAgent,
            },
            crate::run_store::review_time_ns(),
        )
        .unwrap();
    (head, tree)
}
async fn started_reviewer(f: &Fixture) -> LaneVerification {
    let v = f.verify().await;
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    v
}
fn differs(v: &LaneVerification) -> bool {
    v.caveats.iter().any(|c| c.contains("artifact differs"))
}
#[tokio::test]
async fn a_dirty_or_moved_checkout_is_noted_for_a_review_and_never_blocks_a_close() {
    let f = Fixture::new(Mode::Approve).await;
    let (head, tree) = commit_fixture(&f);
    let dir = f.dir.path();
    let clean = started_reviewer(&f).await;
    assert!(clean.caveats.is_empty(), "{:?}", clean.caveats);
    std::fs::write(dir.join("artifact.txt"), b"dirty").unwrap();
    let dirty = started_reviewer(&f).await;
    assert!(differs(&dirty), "{:?}", dirty.caveats);
    std::fs::write(dir.join("artifact.txt"), b"verified contents").unwrap();
    let new_head = git(
        dir,
        &["commit-tree", &tree, "-p", &head, "-m", "next fixture"],
    );
    git(dir, &["update-ref", "refs/heads/feature", &new_head]);
    let moved = started_reviewer(&f).await;
    assert!(differs(&moved), "{:?}", moved.caveats);
    let closed = f.close(&moved).await.unwrap();
    assert_eq!(closed.review.unwrap().caveats, moved.caveats);
    f.cleanup().await;
}
#[tokio::test]
async fn index_flags_that_hide_edits_from_status_are_noted_for_a_review() {
    for flag in ["assume-unchanged", "skip-worktree"] {
        let f = Fixture::new(Mode::Approve).await;
        commit_fixture(&f);
        let dir = f.dir.path();
        git(dir, &["update-index", &format!("--{flag}"), "artifact.txt"]);
        std::fs::write(dir.join("artifact.txt"), b"hidden edit").unwrap();
        assert!(
            git(dir, &["status", "--porcelain=v1"]).is_empty(),
            "{flag} must hide the edit from status, which is the bypass under test"
        );
        assert!(differs(&started_reviewer(&f).await));
        // A flagged file is noted even when its contents match the commit again.
        std::fs::write(dir.join("artifact.txt"), b"verified contents").unwrap();
        assert!(differs(&started_reviewer(&f).await));
        git(
            dir,
            &["update-index", &format!("--no-{flag}"), "artifact.txt"],
        );
        let clean = started_reviewer(&f).await;
        assert!(clean.caveats.is_empty(), "{:?}", clean.caveats);
        f.close(&clean).await.unwrap();
        f.cleanup().await;
    }
}
#[tokio::test]
async fn a_brief_and_ready_update_between_the_lane_and_target_reads_is_rejected() {
    let f = Fixture::new(Mode::Approve).await;
    let handle = f.storage.handle();
    let lane = handle.lane(&f.lane.lane_id).unwrap().unwrap();
    let guessed_next_seq = lane.latest_report_seq + 1;
    let (lane_id, revision) = (lane.lane_id.clone(), lane.brief_revision);
    let mut revised = lane.brief.clone();
    revised.objective = "a different deliverable".into();
    let updater = handle.clone();
    let digest = format!("{:x}", Sha256::digest(b"verified contents"));
    AFTER_LANE_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            updater
                .revise_lane_brief(&lane_id, revision, revised, 5)
                .unwrap();
            updater
                .append_lane_report_with_delivery(
                    lane_id,
                    1,
                    event_bus::LaneReportInput {
                        artifact_revision: Some(ArtifactRevision::Sha256(digest)),
                        failure_episode: None,
                        status: event_bus::LaneStatus::Ready,
                        summary: "ready for the revised brief".into(),
                        artifact_refs: vec![event_bus::LaneArtifactRef::Path {
                            path: "artifact.txt".into(),
                        }],
                        needs_human: false,
                        question_refs: vec![],
                        reason_code: None,
                        producer: event_bus::lane::LaneReportProducer::LaneAgent,
                    },
                    crate::run_store::review_time_ns(),
                )
                .unwrap();
        }));
    });
    let error = f
        .runtime
        .verify_lane(f.lead, &f.lane.lane_id, guessed_next_seq)
        .await
        .unwrap_err();
    assert_eq!(error.code, "stale_ready");
    // Without the revision check this call would have matched the new Ready and
    // started a Reviewer on the old brief.
    let target = handle
        .lane_verification_target(f.lane.lane_id.clone())
        .unwrap();
    assert_eq!(target.ready_seq, guessed_next_seq);
    assert!(target.brief_revision > revision);
    f.cleanup().await;
}
#[tokio::test]
async fn a_lane_refreshes_pr_facts_on_verify_and_close_never_fetches() {
    let f = Fixture::new(Mode::Approve).await;
    require_pr(&f);
    let (service, clock, source, key) = install_pr(&f);
    source.push_ok(
        &key,
        crate::pull_requests::FetchedPullRequest {
            requested: key.clone(),
            canonical: key.clone(),
            url: "https://github.com/owner/repo/pull/2".into(),
            display: Default::default(),
            facts: facts(),
            fetched_at_ns: crate::pull_requests::WallClock::now_ns(&*clock),
        },
    );
    let v = f.verify().await;
    assert!(v.pr_evidence.is_some());
    let fetches_by_verify = source.calls().len();
    assert!(fetches_by_verify >= 1, "verify refreshed PR facts");
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    f.close(&v).await.unwrap();
    assert_eq!(
        source.calls().len(),
        fetches_by_verify,
        "close reads the accessor's snapshot and never fetches"
    );
    service.shutdown();
    f.cleanup().await;
}

#[tokio::test(start_paused = true)]
async fn verify_still_starts_with_a_caveat_when_pr_refresh_times_out() {
    let f = Fixture::new(Mode::Approve).await;
    require_pr(&f);
    let (service, _, source, key) = install_pr(&f);
    let gate = source.push_gate(&key);
    let ready_seq = f
        .storage
        .handle()
        .lane(&f.lane.lane_id)
        .unwrap()
        .unwrap()
        .latest_report_seq;
    let verify = f.runtime.verify_lane(f.lead, &f.lane.lane_id, ready_seq);
    let expire = async {
        gate.arrived().await;
        let fetches_at_timeout = source.calls().len();
        tokio::time::advance(std::time::Duration::from_secs(
            config::PullRequestsConfig::default().review_refresh_timeout_seconds,
        ))
        .await;
        fetches_at_timeout
    };
    let (result, fetches_at_timeout) = tokio::join!(verify, expire);
    let v = result.unwrap();
    assert!(v.pr_evidence.is_none());
    assert!(
        v.caveats
            .iter()
            .any(|c| c.contains("PR facts were not available")),
        "{:?}",
        v.caveats
    );
    f.runtime
        .wait(v.reviewer_run_id.parse().unwrap())
        .await
        .unwrap();
    assert!(fetches_at_timeout >= 1, "the gated review fetch started");
    assert_eq!(
        source.calls().len(),
        fetches_at_timeout,
        "timeout must not start another fetch"
    );
    service.shutdown();
    drop(gate);
    f.cleanup().await;
}

/// The Ready item of the lane as the strict attention read derives it.
fn ready_item(
    f: &Fixture,
) -> (
    event_bus::lane::LaneReadyState,
    Vec<event_bus::lane::LaneAttentionAction>,
) {
    let page = f
        .storage
        .handle()
        .lane_attention(
            event_bus::lane::LaneAttentionFilter {
                lead_thread_id: "lead".into(),
                project_id: None,
            },
            None,
            20,
        )
        .unwrap();
    page.items
        .into_iter()
        .find_map(|item| match item.kind {
            event_bus::lane::LaneAttentionKind::ReadyUnclosed { readiness, .. } => {
                Some((readiness, item.available_actions))
            }
            _ => None,
        })
        .expect("the lane is Ready and not closed")
}

// Given: a Ready lane whose Reviewer is running
// When: the Reviewer is stopped, and then the lead verifies again
// Then: the attention offers no Verify while it runs, Verify again once it was stopped (a
//   Reviewer is never resumed), and no Verify while the second review runs
#[tokio::test]
async fn a_stopped_review_is_offered_again_and_never_resumed() {
    use event_bus::lane::{LaneAttentionAction::Verify, LaneReadyState};
    let f = Fixture::new(Mode::Hold).await;
    assert_eq!(ready_item(&f).0, LaneReadyState::Unreviewed);
    let v = f.verify().await;
    f.model.entered.notified().await;
    let (state, actions) = ready_item(&f);
    assert_eq!(state, LaneReadyState::ReviewInProgress);
    assert!(!actions.contains(&Verify));

    let reviewer: RunId = v.reviewer_run_id.parse().unwrap();
    f.runtime.cancel(reviewer).unwrap();
    let _ = f.runtime.wait(reviewer).await;
    let (state, actions) = ready_item(&f);
    assert_eq!(state, LaneReadyState::ReviewIncomplete);
    assert!(actions.contains(&Verify));
    let record = f
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(reviewer)
        .unwrap()
        .expect("the Reviewer's context was saved");
    let descriptor: crate::restore::RunRestoreDescriptor =
        serde_json::from_str(&record.config_json).unwrap();
    assert!(
        descriptor
            .non_restorable_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("learning_purpose")),
        "{:?}",
        descriptor.non_restorable_reason
    );

    let second = f.verify().await;
    f.model.entered.notified().await;
    assert_ne!(second.verification_id, v.verification_id);
    let (state, actions) = ready_item(&f);
    assert_eq!(state, LaneReadyState::ReviewInProgress);
    assert!(!actions.contains(&Verify));
    f.runtime
        .cancel(second.reviewer_run_id.parse().unwrap())
        .unwrap();
    let _ = f
        .runtime
        .wait(second.reviewer_run_id.parse().unwrap())
        .await;
    f.cleanup().await;
}

/// A Ready for the lane that pins `artifact.txt`'s contents, with the references given.
fn append_ready_with(f: &Fixture, refs: Vec<event_bus::LaneArtifactRef>) {
    f.storage
        .handle()
        .append_lane_report_with_delivery(
            f.lane.lane_id.clone(),
            1,
            event_bus::LaneReportInput {
                artifact_revision: Some(ArtifactRevision::Sha256(format!(
                    "{:x}",
                    Sha256::digest(b"verified contents")
                ))),
                failure_episode: None,
                status: event_bus::LaneStatus::Ready,
                summary: "ready".into(),
                artifact_refs: refs,
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: event_bus::lane::LaneReportProducer::LaneAgent,
            },
            crate::run_store::review_time_ns(),
        )
        .unwrap();
}

/// Rewrites the stored references of report `seq` as another build would have written them. The
/// immutability trigger is dropped and restored in one transaction, never left off.
fn rewrite_refs_in_place(f: &Fixture, seq: u64, refs: &str) {
    let mut conn = rusqlite::Connection::open(f.dir.path().join("lanes.db")).unwrap();
    let tx = conn.transaction().unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name='lane_reports_immutable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER lane_reports_immutable")
        .unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE lane_reports SET artifact_refs_json=?2 WHERE report_seq=?1",
            rusqlite::params![seq, refs],
        )
        .unwrap(),
        1
    );
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
}

fn changed(v: &LaneVerification) -> bool {
    v.caveats.iter().any(|c| c.contains("artifact differs"))
}
fn unobserved(v: &LaneVerification) -> bool {
    v.caveats
        .iter()
        .any(|c| c.contains("could not be observed"))
}

// Given: a Ready pinning a SHA-256, whose one reference an earlier build stored as a string
// When: a review starts with the file as pinned, and again after it was edited
// Then: the string is the file's path, exactly as a path reference is: no caveat, then "differs"
#[tokio::test]
async fn an_earlier_builds_string_reference_is_checked_as_the_path_it_names() {
    let f = Fixture::new(Mode::Approve).await;
    append_ready_with(
        &f,
        vec![event_bus::LaneArtifactRef::Path {
            path: "artifact.txt".into(),
        }],
    );
    rewrite_refs_in_place(&f, 2, r#"["artifact.txt"]"#);
    let intact = f.verify().await;
    assert!(
        !changed(&intact) && !unobserved(&intact),
        "{:?}",
        intact.caveats
    );
    std::fs::write(f.dir.path().join("artifact.txt"), b"edited since the Ready").unwrap();
    let edited = f.verify().await;
    assert!(changed(&edited), "{:?}", edited.caveats);
    f.cleanup().await;
}

// Given: a Ready pinning a SHA-256 whose one reference is a URL, an artifact or a pull request
// When: a review starts, with a file the SHA-256 matches in the lane's directory
// Then: no file is looked for: the review starts with the caveat that the artifact could not be
//       observed, never a path made of the reference
#[tokio::test]
async fn a_reference_that_is_not_a_file_is_never_taken_for_one() {
    use event_bus::LaneArtifactRef;
    let f = Fixture::new(Mode::Approve).await;
    for reference in [
        LaneArtifactRef::Url {
            url: "https://example.test/artifact.txt".into(),
        },
        LaneArtifactRef::Artifact {
            id: format!("artifact-{}", "a".repeat(32)),
        },
        LaneArtifactRef::PullRequest {
            repo: "owner/repo".into(),
            number: 1,
        },
    ] {
        append_ready_with(&f, vec![reference.clone()]);
        let v = f.verify().await;
        assert!(unobserved(&v), "{reference:?}: {:?}", v.caveats);
        assert!(!changed(&v), "{reference:?}: {:?}", v.caveats);
    }
    f.cleanup().await;
}

// Given: the Ready a review would be about no longer decodes
// When: the review is requested for it
// Then: it is refused as a failure to read that report; no other report stands in for it
#[tokio::test]
async fn a_review_of_a_ready_that_cannot_be_decoded_is_refused_and_no_other_report_stands_in() {
    let f = Fixture::new(Mode::Approve).await;
    rewrite_refs_in_place(
        &f,
        1,
        r#"[{"kind":"pull_request","repo":"o/n","number":"7"}]"#,
    );
    let error = f
        .runtime
        .verify_lane(f.lead, &f.lane.lane_id, 1)
        .await
        .unwrap_err();
    assert_ne!(error.code, "stale_ready", "{error:?}");
    assert!(
        f.storage
            .handle()
            .lane_report(&f.lane.lane_id, 1)
            .unwrap_err()
            .is_data_decode_error()
    );
    f.cleanup().await;
}
