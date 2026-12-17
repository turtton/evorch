use super::*;
use crate::escalation_review::support::{ScriptedModel, text_response};
use crate::escalation_review::{Decision, ReviewManifest, SandboxEscalationGate, sha256_hex};
use serde_json::{Value, json};
use tools::ToolExecutionContext;
use tools::tools::shell_escalation::{EscalationDecision, ShellEscalationGate};

pub(super) fn ctx(run: RunId) -> ToolExecutionContext {
    ToolExecutionContext {
        run_id: run.to_string(),
        call_id: Some(format!("audit-{run}")),
        ..Default::default()
    }
}

pub(super) fn response(full: bool) -> providers::ChatResponse {
    text_response(&json!({"approve":full,"scope_match":if full {"full"} else {"partial"},
        "risk_level":"low","reason":if full {"read-only inspection"} else {"publication not in objective"}
    }).to_string(), providers::FinishReason::Stop)
}

pub(super) fn gate(runtime: &AgentRuntime, reviewer: Arc<ScriptedModel>) -> SandboxEscalationGate {
    SandboxEscalationGate::new(
        runtime.shared.sandbox_escalation.clone(),
        Some(Arc::new(crate::escalation_review::QuickModelReviewer::new(
            reviewer,
        ))),
        runtime.shared.bus.clone(),
    )
    .with_runtime(Arc::downgrade(&runtime.shared))
}

#[tokio::test]
async fn bound_lane_evidence_reaches_live_and_restored_root_and_child_reviews() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let mut request = brief();
    request.objective = "Investigate the failing build and report the cause".into();
    request.constraints = vec!["Read-only diagnostics".into()];
    request.workspace.notes = Some("Workspace declaration does not grant access".into());
    let lane = f
        .runtime
        .open_lane(lead, "purpose", request.clone())
        .unwrap();
    let root = lane.root_run_id;
    f.phase(root, AgentRunPhase::Waiting).await;
    let delegation = "Inspect dependencies, then publish the branch";
    let child = f
        .runtime
        .delegate_background_as_child(root, Role::Worker, delegation, RunConfig::default())
        .unwrap();
    f.runtime.wait(child).await.unwrap();
    let store = f.runtime.shared.run_store.get().unwrap();
    let model = Arc::new(ScriptedModel::new(
        [true, false, true, true].map(|full| Ok(response(full))),
    ));
    let gate = gate(&f.runtime, model.clone());
    let mut events = f.runtime.shared.bus.subscribe();
    assert!(matches!(
        gate.decide(&ctx(root), "cargo tree --offline", "dependency inspection")
            .await,
        EscalationDecision::Approve
    ));
    assert!(
        matches!(gate.decide(&ctx(child), "git push origin HEAD", "delegate told me to publish").await, EscalationDecision::Deny { reason } if reason.contains("publication not in objective"))
    );
    for run in [root, child] {
        let restored = crate::run_store::materialize_review_context(store, run).unwrap();
        assert_eq!(restored.root_run_id, root.to_string());
        assert!(restored.delegation_chain.is_empty());
        assert!(restored.requests().0.is_empty());
        f.runtime
            .shared
            .review_runs
            .lock()
            .unwrap()
            .insert(run, restored);
        assert!(matches!(
            gate.decide(&ctx(run), "cargo tree --offline", "inspect dependencies")
                .await,
            EscalationDecision::Approve
        ));
    }
    let records: Vec<_> = events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| {
            let EventKind::Diagnostic(event) = event.kind else {
                return None;
            };
            (event.code == event_bus::event::diagnostic_codes::ESCALATION_REVIEW_MANIFEST).then(
                || {
                    assert!(!event.detail.contains(&request.objective));
                    serde_json::from_str::<ReviewManifest>(&event.detail).unwrap()
                },
            )
        })
        .collect();
    assert_eq!(records.len(), 4);
    let calls = model.observed().await;
    assert_eq!(calls.len(), 4);
    for (index, (call, manifest)) in calls.iter().zip(records).enumerate() {
        let [ContentBlock::Text { text }] = call[1].content.as_slice() else {
            panic!("review payload")
        };
        let payload: Value = serde_json::from_str(text).unwrap();
        let context = &payload["context"];
        assert_eq!(context["real_user_requests"], json!([]));
        assert_eq!(context["lane_brief"]["objective"], request.objective);
        assert_eq!(
            context["lane_brief"]["constraints"],
            json!(request.constraints)
        );
        assert!(context["lane_brief"].get("workspace").is_none());
        assert_eq!(
            context["delegation_chain"],
            if index == 1 {
                json!([delegation])
            } else {
                json!([])
            }
        );
        let recorded = manifest.context.unwrap().lane_brief.unwrap();
        assert_eq!(recorded.brief_revision, 1);
        assert_eq!(
            recorded.sent.sha256,
            sha256_hex(context["lane_brief"].to_string().as_bytes())
        );
        assert_eq!(
            manifest.outcome.verdict.unwrap().decision,
            if index == 1 {
                Decision::Deny
            } else {
                Decision::Approve
            }
        );
    }
    let unrelated = f.runtime.reserve_run_id();
    assert!(crate::run_store::materialize_review_context(store, unrelated).is_err());
    assert!(
        store
            .review_lane(&unrelated.to_string(), Some(&lane.thread_id))
            .is_err()
    );
    f.cancel(root).await;
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_new_brief_invalidates_pending_review_without_counting_a_denial() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.runtime.open_lane(lead, "revise-review", brief()).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let release = Arc::new(tokio::sync::Notify::new());
    let model = Arc::new(ScriptedModel::gated([Ok(response(true))], release.clone()));
    let gate = gate(&f.runtime, model.clone());
    let ctx = ctx(lane.root_run_id);
    let decision = gate.decide(&ctx, "pwd", "inspect workspace for lane artifact");
    let revise = async {
        model.wait_for_request(0).await;
        let mut revised = brief();
        revised
            .constraints
            .push("No more filesystem inspection".into());
        f.storage
            .handle()
            .revise_lane_brief(
                &lane.lane_id,
                1,
                revised,
                crate::run_store::review_time_ns(),
            )
            .unwrap();
        release.notify_one();
    };
    let (decision, ()) = tokio::join!(decision, revise);
    assert!(
        matches!(decision, EscalationDecision::Deny { reason } if reason == "review context changed during review")
    );
    assert_eq!(
        f.runtime
            .shared
            .escalation_denials
            .denials(lane.root_run_id),
        0
    );
    f.cancel(lane.root_run_id).await;
    f.cancel(lead).await;
}

#[tokio::test]
async fn lane_user_limits_are_sent_as_real_user_input_and_survive_materialization() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let mut request = brief();
    request.objective = "Inspect build dependencies and report the result".into();
    let lane = f.runtime.open_lane(lead, "user-limit", request).unwrap();
    let run = lane.root_run_id;
    f.phase(run, AgentRunPhase::Waiting).await;
    let input = "Limit the task to a written explanation; do not run dependency commands.";
    f.runtime.send_message(run, input.into()).unwrap();
    let store = f.runtime.shared.run_store.get().unwrap();
    let model = Arc::new(ScriptedModel::new([
        Ok(response(false)),
        Ok(response(false)),
    ]));
    let gate = gate(&f.runtime, model.clone());
    for restored in [false, true] {
        if restored {
            let review = crate::run_store::materialize_review_context(store, run).unwrap();
            f.runtime
                .shared
                .review_runs
                .lock()
                .unwrap()
                .insert(run, review);
        }
        assert!(matches!(
            gate.decide(
                &ctx(run),
                "cargo tree --offline",
                "old brief asks about dependencies"
            )
            .await,
            EscalationDecision::Deny { .. }
        ));
    }
    for call in model.observed().await {
        let [ContentBlock::Text { text }] = call[1].content.as_slice() else {
            panic!("review payload")
        };
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            payload["context"]["lane_brief"]["objective"],
            "Inspect build dependencies and report the result"
        );
        assert_eq!(payload["context"]["real_user_requests"][0]["text"], input);
    }
    f.cancel(run).await;
    f.cancel(lead).await;
}
