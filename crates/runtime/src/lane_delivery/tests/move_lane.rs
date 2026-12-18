//! A person moves a managed lane to another lead: who is asked, what the new lead is told,
//! and what a lead that is done is never woken by.
use super::*;
use crate::lane_management::*;
use event_bus::lane::QuestionResponder;

const SOURCE: &str = "move-source";

fn move_request(
    lane: &crate::lanes::LaneOpened,
    revision: u64,
    target: RunId,
    confirmed: Option<&str>,
) -> LaneManagementRequest {
    LaneManagementRequest {
        operation_id: format!("move-{revision}-{}", confirmed.is_some()),
        lane_id: lane.lane_id.clone(),
        expected_management_revision: revision,
        action: LaneManagementAction::Move {
            lead_thread_id: "delivery-lead".into(),
            expected_lead_root_run_id: target.to_string(),
            confirmed_live_lead: confirmed.map(Into::into),
        },
    }
}

impl Fixture {
    /// A second root Orchestrator, on a thread the delivery host does not serve: the lead a lane
    /// is moved away from.
    async fn source_lead(&mut self) -> RunId {
        let source = self
            .runtime
            .delegate_chat(
                SOURCE,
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
        self.phase(source, AgentRunPhase::Waiting).await;
        source
    }
    fn same_project(&self) {
        self.sql("UPDATE threads SET project_id='known-project'");
    }
    fn lead_of(&self, lane: &crate::lanes::LaneOpened) -> Option<String> {
        self.storage
            .handle()
            .lane(&lane.lane_id)
            .unwrap()
            .unwrap()
            .lead_thread_id
    }
}

// Given: a lane led by a lead that is stopped
// When: a person moves it to a running lead
// Then: it moves at once, without a confirmation; the new lead is told of it once, and the old
//       lead, the move's own notice and the new lead's restore count stay silent
#[tokio::test]
async fn a_stopped_lead_is_moved_away_from_without_a_confirmation_and_the_new_lead_is_told_once() {
    let mut f = Fixture::new();
    let source = f.source_lead().await;
    let (target, host) = f.lead().await;
    let lane = f.lane(source, "stopped-source").await;
    f.report(&lane, Some(1), LaneStatus::Working);
    f.same_project();
    f.runtime.cancel(source).unwrap();
    f.runtime.wait(source).await.unwrap();
    assert_eq!(
        f.runtime.lane_lead_execution(SOURCE).unwrap(),
        LeadExecution::Stopped
    );

    let outcome = f
        .runtime
        .move_lane(LaneHumanContext, move_request(&lane, 1, target, None))
        .unwrap();
    assert!(outcome.operation.changed && !outcome.refresh_pending);
    assert_eq!(f.lead_of(&lane).as_deref(), Some("delivery-lead"));

    assert!(matches!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    ));
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    let db = storage::Database::open(&f.config).unwrap();
    let messages: Vec<Message> = serde_json::from_str(
        &db.run_context(&target.to_string())
            .unwrap()
            .unwrap()
            .messages_json,
    )
    .unwrap();
    let presentations: Vec<_> = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text } if text.starts_with(LANE_NOTICE_HEADER) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(presentations.len(), 1);
    let text = presentations[0];
    assert_eq!(text.matches(LANE_HANDOVER_HEADER).count(), 1);
    assert_eq!(text.matches("\"kind\":\"handover\"").count(), 1);
    let handover = text
        .lines()
        .find(|line| line.contains("\"kind\":\"handover\""))
        .unwrap();
    let notice: event_bus::lane::LaneNotification = serde_json::from_str(handover).unwrap();
    // The ID is in the input once: a hand-over is its own reference line, never a detail line.
    assert_eq!(text.matches(&notice.notification_id).count(), 1);
    assert_eq!(notice.report_seq, None);
    assert!(handover.len() < 1024);
    // The old lead is told nothing.
    assert!(
        f.storage
            .handle()
            .lane_inbox(SOURCE.into(), String::new())
            .unwrap()
            .iter()
            .all(|n| n.management_revision < 2)
    );
    f.runtime.cancel(target).unwrap();
    f.runtime.wait(target).await.unwrap();
}

// Given: a lane led by a lead that is running or waiting
// When: it is moved without, and then with, the confirmation naming that lead
// Then: the first is refused as needing confirmation and changes nothing; the second moves it
#[tokio::test]
async fn a_live_lead_is_moved_away_from_only_with_its_confirmation() {
    let mut f = Fixture::new();
    let source = f.source_lead().await;
    let (target, _) = f.lead().await;
    let lane = f.lane(source, "live-source").await;
    f.same_project();
    assert_eq!(
        f.runtime.lane_lead_execution(SOURCE).unwrap(),
        LeadExecution::Live
    );
    let before = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
    for confirmed in [None, Some("delivery-lead")] {
        let error = f
            .runtime
            .move_lane(LaneHumanContext, move_request(&lane, 1, target, confirmed))
            .unwrap_err();
        assert_eq!(
            error.code,
            if confirmed.is_none() {
                "lead_live_confirmation_required"
            } else {
                "stale_management_revision"
            }
        );
        assert_eq!(
            f.storage.handle().lane(&lane.lane_id).unwrap().unwrap(),
            before
        );
    }
    f.runtime
        .move_lane(
            LaneHumanContext,
            move_request(&lane, 1, target, Some(SOURCE)),
        )
        .unwrap();
    assert_eq!(f.lead_of(&lane).as_deref(), Some("delivery-lead"));
    shutdown_all(&f, &[source, target, lane.root_run_id]).await;
}

async fn shutdown_all(f: &Fixture, runs: &[RunId]) {
    for run in runs {
        f.runtime.cancel(*run).unwrap();
        f.runtime.wait(*run).await.unwrap();
    }
}

// Given: the phases a lead can be in, a remote lead and a thread that is not there
// When: the lead's execution is read
// Then: running or waiting is live, an end of any kind is stopped, a proxy is remote, and what
//       is not there is stopped
#[tokio::test]
async fn the_execution_of_a_lead_is_live_stopped_or_remote() {
    let mut f = Fixture::new();
    let (waiting, _) = f.lead().await;
    assert_eq!(
        f.runtime.lane_lead_execution("delivery-lead").unwrap(),
        LeadExecution::Live
    );
    f.finish(waiting).await;
    assert_eq!(
        f.runtime.lane_lead_execution("delivery-lead").unwrap(),
        LeadExecution::Stopped,
        "done"
    );
    assert_eq!(
        f.runtime.lane_lead_execution("fed-proxy-peer").unwrap(),
        LeadExecution::Remote
    );
    assert_eq!(
        f.runtime.lane_lead_execution("no-such-thread").unwrap(),
        LeadExecution::Stopped
    );

    let mut f = Fixture::new();
    let (failed, _) = f.lead().await;
    f.model.fail_next.store(true, Ordering::SeqCst);
    f.runtime.send_message(failed, "fail".into()).unwrap();
    f.runtime.wait(failed).await.unwrap();
    assert_eq!(
        f.runtime.lane_lead_execution("delivery-lead").unwrap(),
        LeadExecution::Stopped,
        "error"
    );

    let mut f = Fixture::new();
    let (stopped, _) = f.lead().await;
    f.runtime.cancel(stopped).unwrap();
    f.runtime.wait(stopped).await.unwrap();
    assert_eq!(
        f.runtime.lane_lead_execution("delivery-lead").unwrap(),
        LeadExecution::Stopped,
        "stopped"
    );
}

// Given: a run that claims to be a lane's lead
// When: it asks to move a lane or to reattach one
// Then: it is refused before storage, whoever it says it is
#[tokio::test]
async fn no_run_moves_or_reattaches_a_lane() {
    let mut f = Fixture::new();
    let source = f.source_lead().await;
    let (target, _) = f.lead().await;
    let lane = f.lane(source, "no-agent").await;
    f.same_project();
    let before = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
    let reattach = LaneManagementRequest {
        operation_id: "agent-attach".into(),
        lane_id: lane.lane_id.clone(),
        expected_management_revision: 1,
        action: LaneManagementAction::Reattach {
            lead_thread_id: "delivery-lead".into(),
            expected_lead_root_run_id: target.to_string(),
        },
    };
    for request in [move_request(&lane, 1, target, Some(SOURCE)), reattach] {
        let error = f
            .runtime
            .manage_lane_inner(LaneManagementContext::Run(source), request, None)
            .unwrap_err();
        assert_eq!(error.code, "human_action_required");
    }
    assert_eq!(
        f.storage.handle().lane(&lane.lane_id).unwrap().unwrap(),
        before
    );
    shutdown_all(&f, &[source, target, lane.root_run_id]).await;
}

// Given: a lane's lead question and a stopped old lead
// When: the lane moves
// Then: the question is the new lead's, one routing revision on, and a lane that is moved
//       does not need the old lead to be live to be handed over
#[tokio::test]
async fn a_moved_lanes_pending_question_is_the_new_leads() {
    let mut f = Fixture::new();
    let source = f.source_lead().await;
    let (target, _) = f.lead().await;
    let lane = f.lane(source, "question-source").await;
    f.same_project();
    let q = f
        .runtime
        .request_user_question(lane.root_run_id, "scope?".into(), vec![], true)
        .unwrap();
    assert_eq!(
        q.responder,
        Some(QuestionResponder::Lead {
            thread_id: SOURCE.into()
        })
    );
    f.runtime
        .move_lane(
            LaneHumanContext,
            move_request(&lane, 1, target, Some(SOURCE)),
        )
        .unwrap();
    let moved = f.runtime.user_question(&q.id).unwrap().unwrap();
    assert_eq!(
        moved.responder,
        Some(QuestionResponder::Lead {
            thread_id: "delivery-lead".into()
        })
    );
    assert_eq!(moved.routing_revision, q.routing_revision + 1);
    shutdown_all(&f, &[source, target, lane.root_run_id]).await;
}

// Given: a lead that is done and a lane that moves to it with a report
// When: its deliveries are driven
// Then: the hand-over alone does not restore it, and stays pending for a lead that is running
#[tokio::test]
async fn a_hand_over_alone_does_not_wake_a_lead_that_is_done() {
    let mut f = Fixture::new();
    let source = f.source_lead().await;
    let (target, host) = f.lead().await;
    let lane = f.lane(source, "done-target").await;
    f.report(&lane, Some(1), LaneStatus::Working);
    f.same_project();
    f.finish(target).await;
    f.runtime
        .move_lane(
            LaneHumanContext,
            move_request(&lane, 1, target, Some(SOURCE)),
        )
        .unwrap();
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    let pending = f
        .storage
        .handle()
        .lane_inbox("delivery-lead".into(), String::new())
        .unwrap();
    assert!(pending.iter().any(|n| matches!(
        n.kind,
        event_bus::lane::LaneNotificationKind::Handover { .. }
    )));
    shutdown_all(&f, &[source, lane.root_run_id]).await;
}

async fn hand_over_recovery(fail_ack: bool) {
    let mut f = Fixture::new();
    let source = f.source_lead().await;
    let (target, host) = f.lead().await;
    let lane = f.lane(source, "recover-hand-over").await;
    f.report(&lane, Some(1), LaneStatus::Working);
    f.same_project();
    f.runtime
        .move_lane(
            LaneHumanContext,
            move_request(&lane, 1, target, Some(SOURCE)),
        )
        .unwrap();
    if fail_ack {
        f.sql("CREATE TRIGGER fail_recovery_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected'); END;");
        assert!(
            f.runtime
                .drive_lane_deliveries("delivery-lead")
                .await
                .is_err()
        );
        f.sql("DROP TRIGGER fail_recovery_ack");
    } else {
        assert_eq!(
            f.drive().await,
            LaneDeliveryOutcome::Delivered { notifications: 1 }
        );
    }
    // A hand-over starts no turn of its own: the lead's next turn, here one a person asks for,
    // is the first to carry it, and the provider rejects that one before it is sent.
    let before = f.model.requests.lock().unwrap().len();
    f.model.fail_next.store(true, Ordering::SeqCst);
    f.runtime.send_message(target, "go on".into()).unwrap();
    f.runtime.wait(target).await.unwrap();
    assert_eq!(
        f.runtime.inspect_agent(target).unwrap().phase,
        AgentRunPhase::Error
    );
    assert_eq!(f.model.requests.lock().unwrap().len(), before);
    // A hand-over leaves no presentation of its own for a restore to start the lead from.
    assert!(f.credits(target).lane_presentations.is_empty());
    let storage = storage::Storage::open(f.config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let mut resumed = bus.subscribe();
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, storage.handle()).unwrap());
    *restarted.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    restarted.drive_pending_lane_deliveries().await.unwrap();
    assert_eq!(
        host.restores.load(Ordering::SeqCst),
        0,
        "a hand-over is not a reason to restore a lead"
    );
    // A person's resume continues the saved conversation, which holds the hand-over once.
    restarted
        .resume_chat(target, host.target.authority.clone())
        .unwrap();
    restarted.wait_admission(target).await.unwrap();
    // The conversation waits for its next input again once the turn that carried it is over.
    loop {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id, to, reason, ..
        }) = resumed.recv().await.unwrap().kind
            && run_id == target.to_string()
        {
            assert_ne!(to, AgentRunPhase::Error, "{reason:?}");
            if to == AgentRunPhase::Waiting {
                break;
            }
        }
    }
    assert_eq!(f.model.requests.lock().unwrap().len(), before + 1);
    let saved = storage::Database::open(&f.config)
        .unwrap()
        .run_context(&target.to_string())
        .unwrap()
        .unwrap()
        .messages_json;
    assert_eq!(saved.matches("\\\"kind\\\":\\\"handover\\\"").count(), 1);
    assert_eq!(f.receipts(), 1);
    restarted.cancel(target).unwrap();
    restarted.wait(target).await.unwrap();
}

// Given: a hand-over received by a lead whose provider then rejected the turn
// When: the core restarts, and later a person resumes the lead
// Then: the restart restores nothing; the resume continues once, from a conversation that holds
//       the hand-over once
#[tokio::test]
async fn an_acknowledged_hand_over_is_not_a_reason_to_restore_and_is_in_the_conversation_once() {
    hand_over_recovery(false).await;
}

#[tokio::test]
async fn a_received_unacknowledged_hand_over_is_not_a_reason_to_restore_either() {
    hand_over_recovery(true).await;
}
