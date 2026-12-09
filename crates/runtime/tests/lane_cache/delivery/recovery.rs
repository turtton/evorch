//! Failure/suppression/Resume is not a provider-cache reset boundary.
use super::*;
pub(super) struct FailingHost {
    pub(super) inner: Arc<Host>,
    pub(super) fail: AtomicBool,
    pub(super) attempts: AtomicUsize,
}
impl LaneDeliveryHost for FailingHost {
    fn resolve(
        &self,
        thread: &str,
    ) -> Result<LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack> {
        self.inner.resolve(thread)
    }
    fn now_ns(&self) -> i64 {
        self.inner.now_ns()
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), storage::lane_delivery::LaneDeliveryNack> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            Err(storage::lane_delivery::LaneDeliveryNack::RestoreFailed)
        } else {
            self.inner.restore_root(runtime, target)
        }
    }
}
#[tokio::test]
async fn restore_failure_suppression_and_resume_reuse_the_sent_wire_prefix() {
    let mut f = Fixture::new().await;
    f.finish().await;
    let host = Arc::new(FailingHost {
        inner: f.host.clone(),
        fail: AtomicBool::new(true),
        attempts: AtomicUsize::new(0),
    });
    if let Some(task) = f.h.runtime.bind_lane_delivery_host(host.clone()) {
        task.abort();
    }
    f.report(0, event_bus::LaneStatus::Ready, 7);
    f.report(1, event_bus::LaneStatus::Ready, 8);
    let sent = f.requests();
    for _ in 0..6 {
        assert_eq!(
            f.h.runtime
                .drive_lane_deliveries("cache-delivery-lead")
                .await
                .unwrap(),
            LaneDeliveryOutcome::Nacked(storage::lane_delivery::LaneDeliveryNack::RestoreFailed)
        );
    }
    assert_eq!(host.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        f.requests(),
        sent,
        "failed/suppressed restores send nothing and rewrite no provider input"
    );
    let conn = rusqlite::Connection::open(&f.config.db_path).unwrap();
    let (id, attempts): (String, u32) = conn
        .query_row(
            "SELECT episode_id,attempts FROM lane_recovery_episodes WHERE state='suppressed'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(attempts, 3);
    host.fail.store(false, Ordering::SeqCst);
    f.h.mock.enqueue(vec![text_response("one recovered batch")]);
    f.h.runtime
        .resume_lane_deliveries("cache-delivery-lead", f.lead)
        .unwrap();
    // Explicit Resume schedules the real driver. Its provider event is the
    // completion signal; we do not race a second manual driver against it.
    f.delivered_request().await;
    assert_eq!(
        f.store
            .handle()
            .lane_recovery_episode(id)
            .unwrap()
            .unwrap()
            .state,
        storage::lane_delivery::LaneRecoveryState::Resolved
    );
    assert_eq!(host.attempts.load(Ordering::SeqCst), 4);
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries("cache-delivery-lead")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Empty
    );
    assert_eq!(f.requests().len(), sent.len() + 1);
    f.followup("ordinary turn after recovery suppression and Resume")
        .await;
    f.verify(0);
    let requests = f.requests();
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    f.h.runtime.cancel(f.lead).unwrap();
    f.h.runtime.wait(f.lead).await.unwrap();
}

#[tokio::test]
async fn a_chat_resume_required_report_reaches_the_lead_as_append_only_input() {
    let mut f = Fixture::new().await;
    f.finish().await;
    let report = f
        .store
        .handle()
        .append_lane_report_with_delivery(
            f.lanes[0].clone(),
            1,
            event_bus::LaneReportInput {
                status: event_bus::LaneStatus::Failed,
                summary: "A human operator must open this lane's chat and choose Resume to continue the saved wait. Resuming notification delivery alone does not continue the chat.".into(),
                artifact_refs: vec![],
                artifact_revision: None,
                failure_episode: Some("lr-chat-resume".into()),
                needs_human: true,
                question_refs: vec![],
                reason_code: Some(storage::lane_delivery::CHAT_RESUME_REQUIRED.into()),
                producer: event_bus::LaneReportProducer::Harness,
            },
            100,
        )
        .unwrap()
        .report;
    f.h.runtime.record_lane_report_progress(&report).unwrap();
    f.h.mock
        .enqueue(vec![text_response("chat resume guidance received")]);
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries("cache-delivery-lead")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.delivered_request().await;
    f.followup("ordinary turn after the chat resume guidance")
        .await;
    let requests = f.requests();
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    f.verify(0);
    f.h.runtime.cancel(f.lead).unwrap();
    f.h.runtime.wait(f.lead).await.unwrap();
}

/// Resolves the lead's thread and one lane's thread; the lane's wake is the runtime's own
/// default, so the refusal under test is the real one.
struct PairHost {
    targets: Vec<(String, LaneDeliveryTarget)>,
}
impl LaneDeliveryHost for PairHost {
    fn resolve(
        &self,
        thread: &str,
    ) -> Result<LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack> {
        self.targets
            .iter()
            .find(|(id, _)| id == thread)
            .map(|(_, target)| target.clone())
            .ok_or(storage::lane_delivery::LaneDeliveryNack::UnknownThread)
    }
    fn now_ns(&self) -> i64 {
        100
    }
}

/// A lane root cold after a restart with an `Activated` claim on its current execution:
/// the lead's `lane_send` is refused once, nothing is sent to the lane root, and the one
/// notice that tells the lead what a human must do is an appended input of the lead's
/// own request chain, whose next ordinary turn reuses every sent prefix.
#[tokio::test]
async fn a_refused_activated_claim_wake_sends_nothing_and_notifies_the_lead_by_one_appended_input()
{
    activated_claim_refusal_reaches_the_lead_by_one_appended_input(false).await;
}

/// The same for a stall nudge that comes first on an interrupted root (#1646): after a
/// restart there is no in-memory run and the saved record is a checkpoint, the state in
/// which the nudge's own precheck used to fail before any wake. Nothing is sent to the lane
/// root, no `restore_failed` report is made, and the lead is told once.
#[tokio::test]
async fn a_nudge_on_an_interrupted_activated_claim_root_notifies_the_lead_by_one_appended_input() {
    activated_claim_refusal_reaches_the_lead_by_one_appended_input(true).await;
}

async fn activated_claim_refusal_reaches_the_lead_by_one_appended_input(nudge: bool) {
    use runtime::lane_instructions::{LaneInstructionAction, LaneInstructionRequest};
    let mut f = Fixture::new().await;
    let lane = f.store.handle().lane(&f.lanes[0]).unwrap().unwrap();
    let lane_root: RunId = lane.root_run_id.as_deref().unwrap().parse().unwrap();
    let pair = Arc::new(PairHost {
        targets: vec![
            ("cache-delivery-lead".into(), f.host.target.clone()),
            (
                lane.thread_id.clone(),
                LaneDeliveryTarget {
                    root_run_id: lane_root,
                    generation: lane.generation,
                    authority: chat_authority(),
                },
            ),
        ],
    });
    if let Some(task) = f.h.runtime.bind_lane_delivery_host(pair.clone()) {
        task.abort();
    }
    f.store
        .handle()
        .bind_lane_delivery_destination(
            lane.thread_id.clone(),
            0,
            storage::lane_delivery::LaneDeliveryOwner {
                root_run_id: lane_root.to_string(),
                generation: lane.generation,
            },
            storage::lane_delivery::LaneDestinationAction::Bind,
        )
        .unwrap();
    if !nudge {
        f.h.runtime
            .send_lane_instruction(
                f.lead,
                LaneInstructionRequest {
                    operation_id: "activated-send".into(),
                    lane_id: lane.lane_id.clone(),
                    expected_management_revision: lane.management_revision,
                    expected_brief_revision: 1,
                    action: LaneInstructionAction::Supplement {
                        message: "carry on".into(),
                    },
                },
            )
            .unwrap();
    }
    // The lane root is cold; its resumable intent is the one an activation left behind.
    f.h.runtime.cancel(lane_root).unwrap();
    f.h.runtime.wait(lane_root).await.unwrap();
    let conn = rusqlite::Connection::open(&f.config.db_path).unwrap();
    let (incarnation, revision): (String, i64) = conn
        .query_row(
            "SELECT incarnation,revision FROM resume_intents WHERE run_id=?1",
            [lane_root.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE resume_intents SET payload=json_set(payload,'$.active',json('true'),'$.stop_reason',json('null'),'$.tool_intent',json('[]'),'$.initial_input',json('{{\"id\":\"initial\",\"text\":\"continue\",\"trusted_user\":true,\"model_preference_update\":\"keep\"}}'),'$.wait',json('{{\"kind\":\"admission_queued\"}}')) WHERE run_id='{lane_root}';
         INSERT INTO recovery_manifests VALUES('activated-manifest',2,1,0,1,0,'[]');
         INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('activated-claim','activated-manifest','activated');
         INSERT INTO recovery_claim_members VALUES('activated-claim','{lane_root}','earlier-old',{revision},'{incarnation}');"
    ));
    f.finish().await;
    if nudge {
        // The lane is still working, so a silent lane is a stall the nudge is for.
        f.report(0, event_bus::LaneStatus::Working, 1);
        // A process restart: no in-memory run of either root, and the lane root's saved
        // record is a checkpoint (neither `Done` nor the operator's `Stopped`).
        f.sql(&format!(
            "UPDATE run_contexts SET terminal_phase='Checkpoint' WHERE run_id='{lane_root}'"
        ));
        restart_runtime(&mut f.h, &f.config, &f.store);
        assert!(f.h.runtime.inspect_agent(lane_root).is_err());
        let phase: String = conn
            .query_row(
                "SELECT terminal_phase FROM run_contexts WHERE run_id=?1",
                [lane_root.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase, "Checkpoint");
        if let Some(task) = f.h.runtime.bind_lane_delivery_host(pair.clone()) {
            task.abort();
        }
        let owner = storage::lane_delivery::LaneDeliveryOwner {
            root_run_id: lane_root.to_string(),
            generation: lane.generation,
        };
        let observation = storage::lane_control::ObserveLaneStall {
            lane_id: lane.lane_id.clone(),
            management_revision: lane.management_revision,
            owner,
            progress_anchor: f
                .store
                .handle()
                .lane_progress_anchor(lane.lane_id.clone())
                .unwrap(),
            classification: event_bus::lane::LaneStallClassification::NoReport,
            at_ns: 100,
        };
        let episode = f
            .store
            .handle()
            .observe_lane_stall(observation.clone())
            .unwrap();
        f.store
            .handle()
            .request_lane_nudge(observation, episode.episode_id, episode.revision)
            .unwrap();
    }
    let lane_requests = |f: &Fixture| {
        f.h.mock
            .recorded_requests()
            .iter()
            .filter(|r| {
                let has = |name: &str| {
                    r.body["tools"]
                        .as_array()
                        .is_some_and(|tools| tools.iter().any(|t| t["function"]["name"] == name))
                };
                has("lane_report") && !has("lane_open")
            })
            .count()
    };
    let all_requests = f.h.mock.recorded_requests().len();
    let sent_to_lane = lane_requests(&f);
    assert!(
        sent_to_lane > 0,
        "the lane root answered its own start before"
    );

    // The wake of the lane root is refused, once, however often it is driven.
    for _ in 0..3 {
        assert_eq!(
            f.h.runtime
                .drive_lane_deliveries(&lane.thread_id)
                .await
                .unwrap(),
            LaneDeliveryOutcome::Nacked(
                storage::lane_delivery::LaneDeliveryNack::ActivatedClaimRequiresChatResume
            )
        );
    }
    assert_eq!(
        f.h.mock.recorded_requests().len(),
        all_requests,
        "the refusal sends no provider request, to the lane root or anyone"
    );
    assert_eq!(lane_requests(&f), sent_to_lane);
    let attempts: i64 = conn
        .query_row(
            "SELECT sum(attempts) FROM lane_recovery_episodes WHERE last_failure_class='activated_claim_requires_chat_resume'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(attempts, 1);
    let reports_of = |reason: &str| -> i64 {
        conn.query_row(
            "SELECT count(*) FROM lane_reports WHERE reason_code=?1",
            [reason],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(reports_of("activated_claim_requires_chat_resume"), 1);
    assert_eq!(
        reports_of("restore_failed"),
        0,
        "no unguided failure report comes before or beside the guided one"
    );

    // The lead is told once, as one appended input of its own chain.
    let before_notice = f.requests().len();
    f.h.mock
        .enqueue(vec![text_response("activated claim notice received")]);
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries("cache-delivery-lead")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Delivered {
            notifications: 1 + usize::from(nudge)
        }
    );
    f.delivered_request().await;
    assert_eq!(f.requests().len(), before_notice + 1);
    assert_eq!(
        f.h.runtime
            .drive_lane_deliveries("cache-delivery-lead")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Empty
    );
    f.followup("ordinary turn after the activated claim notice")
        .await;
    let requests = f.requests();
    assert_eq!(requests.len(), before_notice + 2);
    for pair in requests.windows(2) {
        assert_append_only(CacheProtocol::OpenAi, &pair[0], &pair[1]).unwrap();
    }
    let notice_text = |request: &Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| {
                m["content"]
                    .to_string()
                    .contains(&format!("Run `{lane_root}`"))
            })
            .count()
    };
    assert_eq!(notice_text(&requests[before_notice]), 1);
    assert_eq!(
        notice_text(requests.last().unwrap()),
        1,
        "the next turn repeats no notice"
    );
    assert!(
        requests[before_notice].to_string().contains("Resume"),
        "the notice names the operation"
    );
    f.verify(0);
    assert_eq!(lane_requests(&f), sent_to_lane);
    f.h.runtime.cancel(f.lead).unwrap();
    f.h.runtime.wait(f.lead).await.unwrap();
}
