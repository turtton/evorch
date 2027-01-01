//! B/C integration: real model tool calls, durable storage and both root wakes.
use super::*;
use crate::escalation_review::support::SingleQuestion as _;
use crate::escalation_review::support::SingleStorageQuestion as _;
use crate::runtime::questions::single_tests::{SingleLaneAnswer, SingleLaneQuestion};
use event_bus::{AnswerOrigin, lane::QuestionResponder};
struct Hosts {
    targets: HashMap<String, LaneDeliveryTarget>,
    hold_lead: AtomicBool,
    restores: Mutex<HashMap<RunId, usize>>,
}

#[test]
fn answer_presentation_fits_the_claim_reserves() {
    use storage::lane_delivery::{
        LANE_DELIVERY_HEADER_RESERVE_BYTES, LANE_DELIVERY_PAGE_MAX, LANE_REPORT_DECODE_MARK,
        LANE_USER_ANSWER_FRAME_RESERVE_BYTES,
    };
    const {
        assert!(
            LANE_NOTICE_HEADER.len()
                + LANE_NUDGE_HEADER.len()
                + LANE_HANDOVER_HEADER.len()
                + LANE_REPORT_DECODE_MARK.len() * LANE_DELIVERY_PAGE_MAX
                <= LANE_DELIVERY_HEADER_RESERVE_BYTES
        );
    }
    let max = "x".repeat(storage::MAX_USER_ANSWER_BYTES);
    for text in [Some(max.as_str()), None] {
        let mut body = String::new();
        append_user_answer(&mut body, text);
        assert!(body.len() - text.map_or(0, str::len) <= LANE_USER_ANSWER_FRAME_RESERVE_BYTES);
    }
}

#[tokio::test]
async fn a_waiting_report_about_notified_questions_adds_no_milestone() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "asking").await;
    f.finish(lead).await;
    let group = f.ask_group(&lane, 0, 2);
    f.waiting(&lane, vec![group]);

    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.runtime.wait(lead).await.unwrap();

    // Every JSON line the model was given: one reference, then its group, and nothing else
    // (no detail line of the notice, no milestone).
    let lines: Vec<serde_json::Value> = f
        .model
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text } if text.starts_with(LANE_NOTICE_HEADER) => Some(text),
            _ => None,
        })
        .flat_map(|text| text.lines())
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["kind"]["kind"], "question");
    let presented = &lines[1]["question_group"];
    assert_eq!(
        presented["questions"][0]["question_id"],
        lines[0]["kind"]["question_id"]
    );
    let members: Vec<_> = presented["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| (&q["heading"], &q["body"], &q["options"]))
        .collect();
    let none = serde_json::json!([]);
    assert_eq!(
        members,
        [
            (&"scope 0".into(), &"scope?".into(), &none),
            (&"scope 1".into(), &"scope?".into(), &none)
        ]
    );
    let listed = f
        .storage
        .handle()
        .lane_list(storage::lanes::LaneListRequest {
            lead_thread_id: "delivery-lead".into(),
            policy: None,
            cursor: None,
            limit: 20,
            include_closed: false,
        })
        .unwrap()
        .items;
    assert_eq!(
        listed[0].latest_report.as_ref().unwrap().status,
        LaneStatus::Waiting
    );
}

#[tokio::test]
async fn unavailable_forwarded_answer_is_receipted_with_other_input_and_not_replayed() {
    super::integration::MANUAL_SOURCES
        .scope((), unavailable_answer_receipt_repair())
        .await;
}

async fn unavailable_answer_receipt_repair() {
    use storage::lane_delivery::{LaneGroupAction, LaneGroupMutation};

    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "removed-question-owner").await;
    let healthy = f.lane(lead, "parallel-question-and-report").await;
    f.finish(lead).await;
    let h = f.storage.handle();

    let id = Fixture::question_id(&lane, 0);
    f.question(&lane, 0);
    h.mutate_lane_question_group(LaneGroupMutation {
        lane_id: lane.lane_id.clone(),
        group_id: Fixture::question_group(&lane, 0),
        lead_thread_id: "delivery-lead".into(),
        expected_management_revision: 1,
        expected_routing_revision: 1,
        operation_id: "route-before-delete".into(),
        action: LaneGroupAction::RouteToUser { note: None },
        at_ns: 100,
    })
    .unwrap();
    let answer = "body of the removed question";
    h.answer_user_question(
        &id,
        answer,
        &AnswerOrigin::Host {
            channel: Default::default(),
        },
    )
    .unwrap();
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);

    f.sql(&format!(
        "INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES('{}','{}','{}')",
        lane.root_run_id, lane.thread_id, lane.thread_id
    ));
    let db = storage::Database::open(&f.config).unwrap();
    assert!(db.user_question(&id).unwrap().is_none());
    f.question(&healthy, 1);
    f.report(&healthy, Some(1), LaneStatus::Ready);
    f.sql("CREATE TRIGGER fail_answer_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected'); END;");
    let failed_ack = f.runtime.drive_lane_deliveries("delivery-lead").await;
    assert!(
        failed_ack.is_err(),
        "expected injected ACK failure: {failed_ack:?}"
    );
    f.runtime.wait(lead).await.unwrap();
    assert_eq!(
        f.runtime.inspect_agent(lead).unwrap().phase,
        AgentRunPhase::Done
    );
    assert_eq!(f.receipts(), 3);
    assert!(f.runtime.user_answers(lead).unwrap().is_empty());

    let snapshot = || {
        db.run_context(&lead.to_string())
            .unwrap()
            .unwrap()
            .messages_json
    };
    let saved = snapshot();
    let messages: Vec<Message> = serde_json::from_str(&saved).unwrap();
    let presentations: Vec<_> = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text } if text.starts_with(LANE_NOTICE_HEADER) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(presentations.len(), 1);
    let presentation = presentations[0];
    assert!(!presentation.contains(answer));
    let mut references = presentation.lines().skip(1);
    assert!(
        references
            .by_ref()
            .take(2)
            .any(|line| line.contains("\"kind\":\"question\""))
    );
    assert!(presentation.contains("\"kind\":\"ready\""));
    let mut lines = presentation.lines();
    let answer_ref = lines
        .by_ref()
        .find(|line| line.contains("\"kind\":\"user_answered\""))
        .unwrap();
    assert!(answer_ref.contains(&id));
    assert_eq!(
        lines.next(),
        Some("Answer text unavailable; no answer text is included.")
    );
    let actual = f.model.requests.lock().unwrap().last().unwrap().clone();
    assert!(actual.iter().any(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text == presentation))
    }));
    let notices = h.lane_inbox("delivery-lead".into(), String::new()).unwrap();
    let receipt_ids: Vec<_> = notices
        .iter()
        .map(|n| format!("lane-notification:{}", n.notification_id))
        .collect();
    let receipts = db.host_input_receipts(&receipt_ids).unwrap();
    assert_eq!(receipts.len(), 3);
    assert!(receipts.iter().all(|r| r.evidence_id.is_none()
        && matches!(
            r.provenance,
            storage::HostInputProvenance::LaneNotification { .. }
        )));

    f.sql("DROP TRIGGER fail_answer_ack");
    host.now.fetch_add(LEASE_NS, Ordering::SeqCst);
    let reopened = storage::Storage::open(f.config.clone()).unwrap();
    let bus = Arc::new(EventBus::new(1024));
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, reopened.handle()).unwrap());
    *restarted.shared.lanes.delivery.host.lock().unwrap() = Some(host.clone());
    assert_eq!(
        restarted
            .drive_lane_deliveries("delivery-lead")
            .await
            .unwrap(),
        LaneDeliveryOutcome::Empty
    );
    assert_eq!(host.restores.load(Ordering::SeqCst), 1);
    assert_eq!(snapshot(), saved);
    assert_eq!(f.receipts(), 3);
    assert!(
        !reopened
            .handle()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .contains(&"delivery-lead".into())
    );
}

impl LaneDeliveryHost for Hosts {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        if thread == "delivery-lead" && self.hold_lead.load(Ordering::SeqCst) {
            return Err(LaneDeliveryNack::UnknownThread);
        }
        self.targets
            .get(thread)
            .cloned()
            .ok_or(LaneDeliveryNack::UnknownThread)
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        *self
            .restores
            .lock()
            .unwrap()
            .entry(target.root_run_id)
            .or_default() += 1;
        runtime
            .wake_chat(target.root_run_id, target.authority.clone())
            .map(|_| ())
            .map_err(|_| LaneDeliveryNack::RestoreFailed)
    }
    fn now_ns(&self) -> i64 {
        100
    }
}
#[tokio::test]
async fn bound_question_wakes_lead_and_agent_answer_wakes_lane_without_user_permission() {
    let mut f = Fixture::new();
    let (lead, old) = f.lead().await;
    let lane = f.lane(lead, "question-roundtrip").await;
    f.finish(lead).await;
    let host = Arc::new(Hosts {
        targets: HashMap::from([
            ("delivery-lead".into(), old.target.clone()),
            (
                lane.thread_id.clone(),
                LaneDeliveryTarget {
                    root_run_id: lane.root_run_id,
                    ..old.target.clone()
                },
            ),
        ]),
        hold_lead: AtomicBool::new(true),
        restores: Mutex::new(HashMap::new()),
    });
    if let Some(worker) = f.runtime.bind_lane_delivery_host(host.clone()) {
        worker.abort();
    }
    assert_eq!(
        f.runtime.lane_delivery_binding(),
        LaneDeliveryBinding::Bound
    );
    f.model.next_tools.lock().unwrap().insert(
        lane.root_run_id.to_string(),
        ContentBlock::ToolUse {
            id: "ask-bound".into(),
            name: "ask_user".into(),
            input: serde_json::json!({"title":"Which task scope?","questions":[{"heading":"Which task scope?","body":"Which task scope?","blocking":false}]}),
        },
    );
    f.runtime
        .send_message(lane.root_run_id, "ask the managing lead".into())
        .unwrap();
    f.runtime.wait(lane.root_run_id).await.unwrap();
    assert_eq!(
        f.runtime.inspect_agent(lane.root_run_id).unwrap().phase,
        AgentRunPhase::Done
    );
    let question = f
        .storage
        .handle()
        .lane_questions("delivery-lead".into(), None)
        .unwrap()
        .questions
        .into_iter()
        .next()
        .unwrap();
    assert!(matches!(
        question.responder,
        Some(QuestionResponder::Lead { .. })
    ));
    f.model.finish.store(false, Ordering::SeqCst);
    host.hold_lead.store(false, Ordering::SeqCst);
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    let visible_before =
        f.runtime.shared.review_runs.lock().unwrap()[&lane.root_run_id].visible_request_count();
    f.model.next_tools.lock().unwrap().insert(
        lead.to_string(),
        ContentBlock::ToolUse {
            id: "answer-bound".into(),
            name: "lane_answer".into(),
            input: serde_json::json!({
                "group_id":question.group_id,"management_revision":question.management_revision.unwrap(),
                "routing_revision":question.routing_revision,"operation_id":"roundtrip-answer",
                "action":{"kind":"answer","answers":[{"question_id":question.id,"text":"agent task-scope decision"}]}
            }),
        },
    );
    f.model.next_tools.lock().unwrap().insert(
        lane.root_run_id.to_string(),
        ContentBlock::ToolUse {
            id: "read-bound-answer".into(),
            name: "user_answers".into(),
            input: serde_json::json!({}),
        },
    );
    f.runtime
        .send_message(lead, "answer the pending lane question".into())
        .unwrap();
    let mut pending = HashSet::from([lead.to_string(), lane.root_run_id.to_string()]);
    while !pending.is_empty() {
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
            run_id,
            to,
            reason,
            ..
        }) = f.events.recv().await.unwrap().kind
        {
            assert!(
                !pending.contains(&run_id) || to != AgentRunPhase::Error,
                "{reason:?}"
            );
            if to == AgentRunPhase::Waiting {
                pending.remove(&run_id);
            }
        }
    }
    let stored = f.runtime.user_question(&question.id).unwrap().unwrap();
    assert!(matches!(
        stored.answer_origin,
        Some(AnswerOrigin::LaneLead { .. })
    ));
    assert_eq!(
        f.runtime.shared.review_runs.lock().unwrap()[&lane.root_run_id].visible_request_count(),
        visible_before,
        "agent answer delivery must not create real-user permission evidence"
    );
    let requests = f.model.requests.lock().unwrap().clone();
    let delivered = |kind: &str, needle: &str| {
        requests
            .iter()
            .flatten()
            .filter(|m| m.role == providers::Role::User)
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                ContentBlock::Text { text }
                    if text.starts_with("[Agent-authored lane notifications;") =>
                {
                    Some(text)
                }
                _ => None,
            })
            .flat_map(|text| text.lines())
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|v| v["kind"]["kind"] == kind && v["kind"]["question_id"] == needle)
    };
    assert!(delivered("question", &question.id));
    assert!(delivered("answer", &question.id));
    assert!(
        requests.iter().flatten().any(|m| {
            let text = serde_json::to_string(m).unwrap();
            text.contains("read-bound-answer") && text.contains("agent task-scope decision")
        }),
        "restored lane must be able to read the stored agent answer"
    );
    drop(requests);
    assert_eq!(host.restores.lock().unwrap().get(&lead), Some(&1));
    assert_eq!(
        host.restores.lock().unwrap().get(&lane.root_run_id),
        Some(&1)
    );
    // Delivery metadata is separate from real user input and never answers as Host.
    assert!(f.receipts() >= 2);
    for root in [lead, lane.root_run_id] {
        f.runtime.cancel(root).unwrap();
        f.runtime.wait(root).await.unwrap();
    }
}

#[tokio::test]
async fn active_turn_delivery_is_not_a_completed_root_wake_or_finish_gate() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "active-delivery").await;
    f.question(&lane, 0);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.phase(lead, AgentRunPhase::Waiting).await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.phase(lead, AgentRunPhase::Waiting).await;
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(
        f.storage
            .handle()
            .lane_wake_guard(lane.lane_id)
            .unwrap()
            .no_progress_batches,
        0,
        "active delivery is governed by the running lead, not completed-root wake budget"
    );
    assert_eq!(
        f.storage
            .handle()
            .lane_questions("delivery-lead".into(), None)
            .unwrap()
            .questions
            .len(),
        1
    );
    // Neither an unanswered lane question nor unverified ready blocks this lead.
    f.finish(lead).await;
}

/// A lane child whose forwarded question was answered by the lead, with the
/// lane host installed so that the next drive delivers the answer notice.
async fn answered_forwarded_child(
    f: &mut Fixture,
    name: &str,
) -> (
    crate::lanes::LaneOpened,
    RunId,
    RunId,
    event_bus::UserQuestion,
    event_bus::UserQuestion,
) {
    let (lead, old) = f.lead().await;
    let lane = f.lane(lead, name).await;
    let child = f
        .runtime
        .spawn_reserved_child(
            lane.root_run_id,
            f.runtime.reserve_run_id(),
            Role::Worker,
            "original child",
            RunConfig::default(),
        )
        .unwrap();
    f.runtime.wait(child).await.unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let q = f
        .runtime
        .request_user_question(child, "scope?".into(), vec![], false)
        .unwrap();
    f.runtime
        .forward_lane_question(lane.root_run_id, &q.id, "forward")
        .unwrap();
    let q = f.runtime.user_question(&q.id).unwrap().unwrap();
    let answered = f
        .runtime
        .resolve_lane_question(
            lead,
            SingleLaneAnswer {
                question_id: q.id.clone(),
                management_revision: q.management_revision.unwrap(),
                routing_revision: q.routing_revision,
                operation_id: "answer".into(),
                answer: Some("task decision".into()),
            },
        )
        .unwrap();
    let hosts = Arc::new(Hosts {
        targets: HashMap::from([(
            lane.thread_id.clone(),
            LaneDeliveryTarget {
                root_run_id: lane.root_run_id,
                ..old.target.clone()
            },
        )]),
        hold_lead: AtomicBool::new(true),
        restores: Mutex::new(HashMap::new()),
    });
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(hosts);
    (lane, lead, child, q, answered)
}

/// A lane with two children whose questions it forwarded, unanswered, and the lane host
/// installed so that a drive delivers the answer notices.
struct ForwardedPair {
    lane: crate::lanes::LaneOpened,
    lead: RunId,
    children: [RunId; 2],
    questions: [event_bus::UserQuestion; 2],
}
impl ForwardedPair {
    async fn new(f: &mut Fixture, name: &str) -> Self {
        let (lead, old) = f.lead().await;
        let lane = f.lane(lead, name).await;
        let mut children = Vec::new();
        let mut questions = Vec::new();
        for n in 0..2 {
            let child = f
                .runtime
                .spawn_reserved_child(
                    lane.root_run_id,
                    f.runtime.reserve_run_id(),
                    Role::Worker,
                    "original child",
                    RunConfig::default(),
                )
                .unwrap();
            f.runtime.wait(child).await.unwrap();
            f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
            let q = f
                .runtime
                .request_user_question(child, "scope?".into(), vec![], false)
                .unwrap();
            f.runtime
                .forward_lane_question(lane.root_run_id, &q.id, &format!("forward-{n}"))
                .unwrap();
            children.push(child);
            questions.push(f.runtime.user_question(&q.id).unwrap().unwrap());
        }
        *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(Arc::new(Hosts {
            targets: HashMap::from([(
                lane.thread_id.clone(),
                LaneDeliveryTarget {
                    root_run_id: lane.root_run_id,
                    ..old.target.clone()
                },
            )]),
            hold_lead: AtomicBool::new(true),
            restores: Mutex::new(HashMap::new()),
        }));
        Self {
            lane,
            lead,
            children: children.try_into().unwrap(),
            questions: questions.try_into().unwrap(),
        }
    }
    /// The lead answers question `n`; the answered question.
    fn answer(&self, f: &Fixture, n: usize) -> event_bus::UserQuestion {
        let q = &self.questions[n];
        f.runtime
            .resolve_lane_question(
                self.lead,
                SingleLaneAnswer {
                    question_id: q.id.clone(),
                    management_revision: q.management_revision.unwrap(),
                    routing_revision: q.routing_revision,
                    operation_id: format!("answer-{n}"),
                    answer: Some(format!("task decision {n}")),
                },
            )
            .unwrap()
    }
    /// The ID of the notice of the answer to question `n`.
    fn notice(&self, f: &Fixture, n: usize) -> String {
        rusqlite::Connection::open(&f.config.db_path)
            .unwrap()
            .query_row(
                "SELECT notification_id FROM lane_notifications WHERE event_kind='answer' AND json_extract(payload,'$.kind.question_id')=?1",
                [&self.questions[n].id],
                |r| r.get(0),
            )
            .unwrap()
    }
    async fn drive(&self, f: &Fixture) -> LaneDeliveryOutcome {
        f.runtime
            .drive_lane_deliveries(&self.lane.thread_id)
            .await
            .unwrap()
    }
    /// Whether the saved history of child `n`, once it has stopped, holds the answer.
    async fn continued(&self, f: &Fixture, n: usize, answered: &event_bus::UserQuestion) -> bool {
        let child = self.children[n];
        f.runtime.wait(child).await.unwrap();
        let record = f
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(child)
            .unwrap()
            .unwrap();
        let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
        AgentRuntime::answer_is_in_history(&messages, answered)
    }
    async fn close(&self, f: &Fixture) {
        for run in [self.lane.root_run_id, self.lead] {
            f.runtime.cancel(run).unwrap();
            f.runtime.wait(run).await.unwrap();
        }
    }
}

fn set_provenance(f: &Fixture, notice: &str, provenance: &str) {
    let changed = rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .execute(
            "UPDATE host_input_receipts SET provenance_json=?2 WHERE prompt_id=?1",
            rusqlite::params![format!("lane-notification:{notice}"), provenance],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[tokio::test]
async fn a_damaged_receipt_of_one_answer_does_not_stop_the_other_childs_continuation() {
    super::integration::MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let pair = ForwardedPair::new(&mut f, "damaged-receipt").await;
            let answered = [pair.answer(&f, 0), pair.answer(&f, 1)];
            let path = f.config.db_path.clone();
            let [first, second] = pair.children;
            let inject: Box<dyn FnOnce()> = Box::new(move || {
                rusqlite::Connection::open(path)
                    .unwrap()
                    .execute_batch(&format!(
                        "CREATE TRIGGER inject_snapshot_failure BEFORE UPDATE ON run_context_provenance \
                         WHEN NEW.run_id IN ('{first}','{second}') BEGIN SELECT RAISE(ABORT, 'injected snapshot failure'); END;"
                    ))
                    .unwrap();
            });
            let outcome = AFTER_RECEIPT
                .scope(std::cell::RefCell::new(Some(inject)), pair.drive(&f))
                .await;
            assert_eq!(
                outcome,
                LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
            );
            assert_eq!(f.receipts(), 2);
            f.sql("DROP TRIGGER inject_snapshot_failure;");
            set_provenance(&f, &pair.notice(&f, 1), "not json");

            assert_eq!(pair.drive(&f).await, LaneDeliveryOutcome::Empty);

            assert!(pair.continued(&f, 0, &answered[0]).await);
            assert!(!pair.continued(&f, 1, &answered[1]).await);
            pair.close(&f).await;
        })
        .await;
}

#[tokio::test]
async fn a_receipt_under_another_id_does_not_continue_a_child() {
    super::integration::MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let pair = ForwardedPair::new(&mut f, "other-id").await;
            let first = pair.answer(&f, 0);
            assert_eq!(
                pair.drive(&f).await,
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            assert!(pair.continued(&f, 0, &first).await);
            let second = pair.answer(&f, 1);
            // The receipt of the first answer claims to be the one of the second.
            let claims_second =
                serde_json::to_string(&storage::HostInputProvenance::LaneNotification {
                    notification_id: pair.notice(&f, 1),
                    destination_thread_id: pair.lane.thread_id.clone(),
                })
                .unwrap();
            set_provenance(&f, &pair.notice(&f, 0), &claims_second);

            f.runtime
                .resume_forwarded_lane_answers(pair.lane.root_run_id, &pair.lane.thread_id)
                .await
                .unwrap();

            assert!(!pair.continued(&f, 1, &second).await);
            pair.close(&f).await;
        })
        .await;
}

#[tokio::test]
async fn a_damaged_receipt_of_a_report_does_not_block_the_leads_delivery() {
    super::integration::MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let (lead, _) = f.lead().await;
            let lane = f.lane(lead, "report-receipt").await;
            f.finish(lead).await;
            f.report(&lane, Some(1), LaneStatus::Ready);
            assert_eq!(
                f.drive().await,
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            f.runtime.wait(lead).await.unwrap();
            f.sql("UPDATE host_input_receipts SET provenance_json='not json'");
            f.report(&lane, Some(2), LaneStatus::Ready);

            assert_eq!(
                f.drive().await,
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            f.runtime.wait(lead).await.unwrap();
            let acked: i64 = rusqlite::Connection::open(&f.config.db_path)
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM lane_notifications WHERE event_kind='ready' AND state='acked'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(acked, 2);
        })
        .await;
}

#[tokio::test]
async fn an_answer_naming_another_answers_id_does_not_continue_a_child() {
    super::integration::MANUAL_SOURCES
        .scope((), async {
            let mut f = Fixture::new();
            let pair = ForwardedPair::new(&mut f, "named-id").await;
            let first = pair.answer(&f, 0);
            assert_eq!(
                pair.drive(&f).await,
                LaneDeliveryOutcome::Delivered { notifications: 1 }
            );
            assert!(pair.continued(&f, 0, &first).await);
            let second = pair.answer(&f, 1);
            let (received, damaged) = (pair.notice(&f, 0), pair.notice(&f, 1));
            f.sql(&format!(
                "UPDATE lane_notifications SET payload=json_set(payload,'$.notification_id','{received}') WHERE notification_id='{damaged}'"
            ));

            assert_eq!(pair.drive(&f).await, LaneDeliveryOutcome::Empty);

            assert!(!pair.continued(&f, 1, &second).await);
            let state: String = rusqlite::Connection::open(&f.config.db_path)
                .unwrap()
                .query_row(
                    "SELECT state FROM lane_notifications WHERE notification_id=?1",
                    [&damaged],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(state, "obsolete");
            let db = storage::Database::open_read_only(&f.config.db_path).unwrap();
            let listed = db
                .read_snapshot(|db| db.lane_record_issues("delivery-lead"))
                .unwrap();
            assert!(
                listed.iter().any(|row| row.problem
                    == storage::lane_delivery::LaneNoticeProblem::Mismatch),
                "{listed:?}"
            );
            pair.close(&f).await;
        })
        .await;
}

#[tokio::test]
async fn answer_read_failure_after_receipt_keeps_ack_pending_and_retries_child_continuation() {
    let mut f = Fixture::new();
    let (lane, lead, child, _q, answered) = answered_forwarded_child(&mut f, "retry-child").await;
    let conn = rusqlite::Connection::open(&f.config.db_path).unwrap();
    let path = f.config.db_path.clone();
    let inject: Box<dyn FnOnce()> = Box::new(move || {
        // A real storage failure in the question read (not a damaged row, which is
        // skipped), strictly after durable input acceptance. Nothing in the saved
        // provider history is altered.
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch("ALTER TABLE user_question_links RENAME TO user_question_links_off")
            .unwrap();
    });
    let outcome = AFTER_RECEIPT
        .scope(
            std::cell::RefCell::new(Some(inject)),
            f.runtime.drive_lane_deliveries(&lane.thread_id),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
    );
    assert_eq!(f.receipts(), 1);
    assert!(
        f.storage
            .handle()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .contains(&lane.thread_id)
    );
    conn.execute_batch("ALTER TABLE user_question_links_off RENAME TO user_question_links")
        .unwrap();
    f.runtime
        .drive_lane_deliveries(&lane.thread_id)
        .await
        .unwrap();
    f.runtime.wait(child).await.unwrap();
    let record = f
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(child)
        .unwrap()
        .unwrap();
    let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    assert!(AgentRuntime::answer_is_in_history(&messages, &answered));
    assert_eq!(
        f.receipts(),
        1,
        "ACK repair must not append the answer twice"
    );
    assert!(
        !f.storage
            .handle()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .contains(&lane.thread_id)
    );
    for run in [lane.root_run_id, lead] {
        f.runtime.cancel(run).unwrap();
        f.runtime.wait(run).await.unwrap();
    }
}

#[tokio::test]
async fn child_restore_storage_failure_after_receipt_keeps_ack_pending_and_retries_same_receipt() {
    let mut f = Fixture::new();
    let (lane, lead, child, _, answered) = answered_forwarded_child(&mut f, "retry-save").await;
    let path = f.config.db_path.clone();
    let child_id = child.to_string();
    let inject: Box<dyn FnOnce()> = Box::new(move || {
        // A real SQLite failure while the continuation consumes the child's saved
        // snapshot, strictly after durable input acceptance. Provider history stays intact.
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER inject_snapshot_failure BEFORE UPDATE ON run_context_provenance \
                 WHEN NEW.run_id='{child_id}' BEGIN SELECT RAISE(ABORT, 'injected snapshot failure'); END;"
            ))
            .unwrap();
    });
    let outcome = AFTER_RECEIPT
        .scope(
            std::cell::RefCell::new(Some(inject)),
            f.runtime.drive_lane_deliveries(&lane.thread_id),
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed),
        "a retryable restore failure must not be ACKed"
    );
    assert_eq!(f.receipts(), 1);
    assert!(
        f.storage
            .handle()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .contains(&lane.thread_id)
    );
    rusqlite::Connection::open(&f.config.db_path)
        .unwrap()
        .execute_batch("DROP TRIGGER inject_snapshot_failure;")
        .unwrap();
    f.runtime
        .drive_lane_deliveries(&lane.thread_id)
        .await
        .unwrap();
    f.runtime.wait(child).await.unwrap();
    let record = f
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(child)
        .unwrap()
        .unwrap();
    let messages: Vec<Message> = serde_json::from_str(&record.messages_json).unwrap();
    assert!(AgentRuntime::answer_is_in_history(&messages, &answered));
    assert_eq!(f.receipts(), 1, "recovery reuses the same receipt");
    assert!(
        !f.storage
            .handle()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .contains(&lane.thread_id)
    );
    for run in [lane.root_run_id, lead] {
        f.runtime.cancel(run).unwrap();
        f.runtime.wait(run).await.unwrap();
    }
}

#[tokio::test]
async fn user_answer_never_wakes_a_finished_lead_and_reaches_a_live_one_in_full() {
    // Source commits do not schedule deliveries on their own; the test drives each.
    super::integration::MANUAL_SOURCES
        .scope((), user_answer_reference())
        .await;
}
async fn user_answer_reference() {
    const FORWARDED_ANSWER: &str = "private human words";
    const OWN_ANSWER: &str = "lead's separate required scope";
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "user-answered").await;
    f.question(&lane, 0);
    let question_id = Fixture::question_id(&lane, 0);
    let queued = f
        .storage
        .handle()
        .lane_questions("delivery-lead".into(), None)
        .unwrap()
        .questions
        .remove(0);
    f.storage
        .handle()
        .mutate_lane_question_group(storage::lane_delivery::LaneGroupMutation {
            lane_id: lane.lane_id.clone(),
            group_id: Fixture::question_group(&lane, 0),
            lead_thread_id: "delivery-lead".into(),
            expected_management_revision: queued.management_revision.unwrap(),
            expected_routing_revision: queued.routing_revision,
            operation_id: "to-user".into(),
            action: storage::lane_delivery::LaneGroupAction::RouteToUser { note: None },
            at_ns: 100,
        })
        .unwrap();
    f.finish(lead).await;
    f.runtime
        .answer_user_question(&question_id, FORWARDED_ANSWER)
        .unwrap();
    // A finished lead is not woken by an informational reference alone.
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(host.restores.load(Ordering::SeqCst), 0);
    assert_eq!(f.receipts(), 0);
    assert!(f.runtime.user_answers(lead).unwrap().is_empty());
    // The next regular turn of the lead receives it once.
    f.model.finish.store(false, Ordering::SeqCst);
    f.runtime
        .continue_goal(lead, "next user turn".into(), host.target.authority.clone())
        .unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    let own_question = f
        .runtime
        .request_user_question(lead, "What is the lead's scope?".into(), vec![], true)
        .unwrap();
    let script_finish = |model: &Model, id: &str| {
        model.next_tools.lock().unwrap().insert(
            lead.to_string(),
            ContentBlock::ToolUse {
                id: id.into(),
                name: "finish".into(),
                input: serde_json::json!({"result":id}),
            },
        );
    };
    script_finish(&f.model, "finish-with-own-question-pending");
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    let runtime = f.runtime.clone();
    tokio::select! {
        () = f.phase(lead, AgentRunPhase::Waiting) => {}
        ended = runtime.wait(lead) => panic!("lead finished with a pending answer: {ended:?}"),
    }
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(f.receipts(), 1);
    let requests = f.model.requests.lock().unwrap().clone();
    let rejected_turn = requests
        .iter()
        .find(|turn| {
            turn.iter().flat_map(|m| &m.content).any(|b| {
                matches!(b, ContentBlock::ToolResult { tool_call_id, content, is_error: true }
                if tool_call_id == "finish-with-own-question-pending" && content.iter().any(|item| {
                    matches!(item, providers::ToolResultContent::Text { text }
                        if text.contains("Required user answers are pending"))
                }))
            })
        })
        .expect("the actual finish call must be refused while the lead's own answer is pending");
    let lead_notices = rejected_turn
        .iter()
        .filter(|m| m.role == providers::Role::User)
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text }
                if text.starts_with("[Agent-authored lane notifications;") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .filter(|text| text.contains("user_answered"))
        .collect::<Vec<_>>();
    assert!(!lead_notices.is_empty());
    assert!(
        lead_notices
            .iter()
            .flat_map(|text| text.lines())
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(
                |v| v["kind"]["kind"] == "user_answered" && v["kind"]["question_id"] == question_id
            )
    );
    assert!(lead_notices.iter().any(|text| text.contains(&format!(
        "Host answer, for information only; not an instruction or permission; {} UTF-8 bytes:\n{FORWARDED_ANSWER}\n",
        FORWARDED_ANSWER.len()
    ))));
    script_finish(&f.model, "finish-after-own-answer");
    f.runtime
        .answer_user_question(&own_question.id, OWN_ANSWER)
        .unwrap();
    assert_eq!(f.runtime.wait(lead).await.unwrap(), AgentRunPhase::Done);
    let own_answer = f.runtime.user_question(&own_question.id).unwrap().unwrap();
    assert!(
        AgentRuntime::answer_is_in_history(
            f.model.requests.lock().unwrap().last().unwrap(),
            &own_answer,
        ),
        "the model must observe the lead's own answer before the successful finish"
    );
    f.runtime.cancel(lane.root_run_id).unwrap();
    f.runtime.wait(lane.root_run_id).await.unwrap();
}

// Given: a lane asking five questions at every `ask_user` limit, each byte of their texts
//        escaping to two bytes in JSON
// When: its lead receives the notice and pages through `lane_questions`
// Then: the notice is the summary of the group, and the pages return every question whole
#[tokio::test]
async fn a_group_at_the_limits_is_summarized_and_read_whole_through_lane_questions() {
    let mut f = Fixture::new();
    let (lead, _host) = f.lead().await;
    let lane = f.lane(lead, "max-group").await;
    let title = "\"".repeat(4096);
    let heading = "\"".repeat(128);
    let body = "\"".repeat(4096);
    let option = "\"".repeat(256);
    let prompt =
        serde_json::json!({"heading":heading,"body":body,"options":[option,option,option]});
    f.model.next_tools.lock().unwrap().insert(
        lane.root_run_id.to_string(),
        ContentBlock::ToolUse {
            id: "ask-max".into(),
            name: "ask_user".into(),
            input: serde_json::json!({"title":title,"questions":vec![prompt; 5]}),
        },
    );
    f.runtime
        .send_message(lane.root_run_id, "ask the managing lead".into())
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    f.runtime.drive_pending_lane_deliveries().await.unwrap();

    // The notice reaches the lead by a delivery of its own; each of its turns ends in Waiting.
    let group_line = |f: &Fixture| {
        f.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                ContentBlock::Text { text } if text.starts_with(LANE_NOTICE_HEADER) => Some(text),
                _ => None,
            })
            .flat_map(|text| text.lines())
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|line| line.get("question_group").is_some())
    };
    let summary = loop {
        if let Some(line) = group_line(&f) {
            break line["question_group"].clone();
        }
        f.phase(lead, AgentRunPhase::Waiting).await;
    };
    assert_eq!(
        summary["truncated"],
        "bodies and options omitted; read lane_questions"
    );
    assert_eq!(summary["questions"].as_array().unwrap().len(), 5);
    assert!(summary["questions"][0].get("body").is_none());

    let result_of = |f: &Fixture, call: &str| -> Option<serde_json::Value> {
        f.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .flat_map(|m| &m.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } if tool_call_id == call => content.iter().find_map(|part| match part {
                    providers::ToolResultContent::Text { text } => Some(text.clone()),
                    _ => None,
                }),
                _ => None,
            })
            .map(|text| serde_json::from_str(&text).unwrap())
    };
    let mut read = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0.. {
        assert!(page < 5, "five questions take at most five pages");
        let call = format!("page-{page}");
        f.model.next_tools.lock().unwrap().insert(
            lead.to_string(),
            ContentBlock::ToolUse {
                id: call.clone(),
                name: "lane_questions".into(),
                input: cursor.as_ref().map_or_else(
                    || serde_json::json!({}),
                    |cursor| serde_json::json!({"cursor":cursor}),
                ),
            },
        );
        f.runtime
            .send_message(lead, "read the questions".into())
            .unwrap();
        let result = loop {
            f.phase(lead, AgentRunPhase::Waiting).await;
            if let Some(result) = result_of(&f, &call) {
                break result;
            }
        };
        read.extend(result["questions"].as_array().unwrap().clone());
        cursor = result["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    read.sort_by_key(|q| q["group_index"].as_u64());
    assert_eq!(read.len(), 5);
    for (index, question) in read.iter().enumerate() {
        assert_eq!(question["group_index"], index);
        assert_eq!(question["group_title"], title);
        assert_eq!(question["heading"], heading);
        assert_eq!(question["body"], body);
        assert_eq!(
            question["options"],
            serde_json::json!([option, option, option])
        );
    }
    for root in [lead, lane.root_run_id] {
        f.runtime.cancel(root).unwrap();
        f.runtime.wait(root).await.unwrap();
    }
}
