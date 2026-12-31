//! The transcript rows of delivered lane notices (#2098): one per notice after the batch is
//! adopted, with the notice's own lines, while the batch the model reads stays as it is composed
//! from the stored records. Every wait is a lifecycle event, a model gate or an explicit drive.
use super::typed_refs::root_reports;
use super::unreadable_report::{MISMATCH, damage_report_in_place};
use super::*;
use crate::escalation_review::support::SingleQuestion as _;
use crate::lane_close::HumanLaneCloseRequest;
use crate::lane_instructions::{LaneInstructionAction, LaneInstructionRequest};
use crate::lane_management::LaneHumanContext;
use crate::runtime::questions::single_tests::{SingleLaneAnswer, SingleLaneQuestion};
use event_bus::lane::{LaneNotification, LaneNotificationKind};
use event_bus::{EventReceiver, MessageEvent, PresentedInput, PresentedInputKind};
use serde_json::json;
use storage::lane_delivery::LANE_REPORT_DECODE_MARK;

/// Resolves the lead and the given lane roots, so that a lane can be driven too.
struct Threads {
    lead: Arc<Host>,
    lanes: Vec<(String, RunId)>,
}
impl LaneDeliveryHost for Threads {
    fn resolve(&self, thread: &str) -> Result<LaneDeliveryTarget, LaneDeliveryNack> {
        match self.lanes.iter().find(|(lane, _)| lane == thread) {
            Some((_, root)) => Ok(LaneDeliveryTarget {
                root_run_id: *root,
                ..self.lead.target.clone()
            }),
            None => self.lead.resolve(thread),
        }
    }
    fn restore_root(
        &self,
        runtime: &AgentRuntime,
        target: &LaneDeliveryTarget,
    ) -> Result<(), LaneDeliveryNack> {
        self.lead.restore_root(runtime, target)
    }
    fn now_ns(&self) -> i64 {
        self.lead.now_ns()
    }
}

/// Takes the delivery host away, so that nothing is delivered until a test drives it.
pub(super) fn unbind(f: &Fixture) -> Option<Arc<dyn LaneDeliveryHost>> {
    f.runtime.shared.lanes.delivery.host.lock().unwrap().take()
}
pub(super) fn bind(f: &Fixture, host: Option<Arc<dyn LaneDeliveryHost>>) {
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = host;
}

/// The rows published for `run` since the last call.
fn rows(events: &mut EventReceiver, run: RunId) -> Vec<(PresentedInput, String)> {
    events
        .drain_pending_snapshot()
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::Message(MessageEvent::InputPresented {
                run_id,
                source,
                text,
            }) if run_id == run.to_string() => Some((source, text)),
            _ => None,
        })
        .collect()
}

/// The newest batch of the newest model request that holds one.
pub(super) fn batch(f: &Fixture) -> String {
    let requests = f.model.requests.lock().unwrap();
    requests
        .iter()
        .rev()
        .find_map(|request| {
            request
                .iter()
                .rev()
                .flat_map(|m| &m.content)
                .find_map(|block| match block {
                    ContentBlock::Text { text } if text.starts_with(LANE_NOTICE_HEADER) => {
                        Some(text.clone())
                    }
                    _ => None,
                })
        })
        .expect("a request holds the batch")
}

/// Drives `thread` and returns once `root` has taken the batch and waits again.
pub(super) async fn deliver(f: &mut Fixture, thread: &str, root: RunId, count: usize) {
    let _ = f.events.drain_pending_snapshot();
    assert_eq!(
        f.runtime.drive_lane_deliveries(thread).await.unwrap(),
        LaneDeliveryOutcome::Delivered {
            notifications: count
        }
    );
    f.phase(root, AgentRunPhase::Waiting).await;
}

pub(super) fn inbox(f: &Fixture, thread: &str) -> Vec<LaneNotification> {
    f.storage
        .handle()
        .lane_inbox(thread.into(), String::new())
        .unwrap()
}

/// The row every notice gets, apart from its topic and summary.
fn row(notice: &LaneNotification, topic: &str, summary: &str) -> PresentedInput {
    PresentedInput {
        topic: Some(topic.into()),
        summary: Some(summary.into()),
        sender_thread_id: Some(notice.source_thread_id.clone()),
        lane_id: Some(notice.lane_id.clone()),
        item_id: Some(notice.notification_id.clone()),
        ..crate::agent_loop::presented_inputs::source(PresentedInputKind::LaneNotification)
    }
}

pub(super) fn instruct(
    f: &Fixture,
    lead: RunId,
    lane: &crate::lanes::LaneOpened,
    operation: &str,
    action: LaneInstructionAction,
) {
    let record = f.storage.handle().lane(&lane.lane_id).unwrap().unwrap();
    f.runtime
        .send_lane_instruction(
            lead,
            LaneInstructionRequest {
                operation_id: operation.into(),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: record.management_revision,
                expected_brief_revision: record.brief_revision,
                action,
            },
        )
        .unwrap();
}

// Given: twelve reports, of which the first can no longer be decoded and not all the others fit
//        the page
// When: the lead receives the batch
// Then: the batch is the reference lines and the details that fit, as composed from the stored
//       records; each notice is one row with its own lines, and a report that is not in the
//       batch is named by its number alone
#[tokio::test]
async fn a_batch_is_unchanged_and_each_notice_gets_its_own_lines() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "page").await;
    let bound = unbind(&f);
    for revision in 1..=12 {
        f.report(&lane, Some(revision), LaneStatus::Ready);
    }
    damage_report_in_place(&f, &lane.lane_id, 1, MISMATCH);
    bind(&f, bound);
    let notices = inbox(&f, "delivery-lead");
    assert_eq!(notices.len(), 12);
    let mut published = f.runtime.event_bus().subscribe();
    deliver(&mut f, "delivery-lead", lead, 12).await;

    let body = batch(&f);
    let references: Vec<String> = notices
        .iter()
        .map(|notice| {
            let mut line = serde_json::to_string(notice).unwrap();
            if notice.report_seq == Some(1) {
                line.pop();
                line = format!("{line}{LANE_REPORT_DECODE_MARK}}}");
            }
            format!("{line}\n")
        })
        .collect();
    let details: Vec<Option<String>> = notices
        .iter()
        .map(|notice| {
            let seq = notice.report_seq.unwrap();
            let report = f.storage.handle().lane_report(&lane.lane_id, seq).ok()??;
            let line =
                serde_json::to_string(&json!({"notification":notice,"report":report})).unwrap();
            body.contains(&format!("{line}\n"))
                .then(|| format!("{line}\n"))
        })
        .collect();
    assert_eq!(
        body,
        format!(
            "{LANE_NOTICE_HEADER}{}{}",
            references.concat(),
            details.iter().flatten().cloned().collect::<String>()
        )
    );
    assert!(body.contains(r#""report_err":"decode""#));
    let dropped = details.iter().filter(|detail| detail.is_none()).count();
    assert!(dropped >= 2, "the page holds every detail");
    assert!(dropped < 12, "the page holds no detail");

    let long = format!("ready: {}", "artifact details".repeat(60));
    let long = &long[..200];
    let expected: Vec<_> = notices
        .iter()
        .zip(references)
        .zip(details)
        .map(|((notice, reference), detail)| {
            let seq = notice.report_seq.unwrap();
            let summary = match &detail {
                Some(_) => long.to_owned(),
                None => format!("report #{seq}"),
            };
            (
                row(notice, "ready", &summary),
                format!("{reference}{}", detail.unwrap_or_default()),
            )
        })
        .collect();
    assert_eq!(rows(&mut published, lead), expected);
}

// Given: a milestone with a large report, and the longest answer a user can give to a question
//        the lead handed over, which together do not fit one page
// When: the lead receives them
// Then: the milestone is named by its report number, with no status, and the answer's row holds
//       the answer
#[tokio::test]
async fn a_milestone_whose_detail_does_not_fit_tells_no_status() {
    // With these eight references the report is within its whole-report limit, and its detail
    // still does not fit beside the answer.
    const SUMMARY_BYTES: usize = 1024;
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "full").await;
    let bound = unbind(&f);
    f.question(&lane, 0);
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
    f.storage
        .handle()
        .append_lane_report_with_delivery(
            lane.lane_id.clone(),
            1,
            event_bus::LaneReportInput {
                status: LaneStatus::Working,
                summary: "s".repeat(SUMMARY_BYTES),
                artifact_refs: vec![
                    event_bus::LaneArtifactRef::Path {
                        path: "p".repeat(240),
                    };
                    8
                ],
                artifact_revision: None,
                failure_episode: None,
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: event_bus::LaneReportProducer::LaneAgent,
            },
            100,
        )
        .unwrap();
    let answer = "a".repeat(storage::MAX_USER_ANSWER_BYTES);
    f.runtime
        .answer_user_question(&Fixture::question_id(&lane, 0), &answer)
        .unwrap();
    bind(&f, bound);
    let notices = inbox(&f, "delivery-lead");
    assert_eq!(notices.len(), 2);
    let mut published = f.runtime.event_bus().subscribe();
    deliver(&mut f, "delivery-lead", lead, 2).await;

    assert!(!batch(&f).contains(&"s".repeat(SUMMARY_BYTES)));
    let shown = rows(&mut published, lead);
    assert_eq!(shown.len(), 2);
    for (notice, (source, text)) in notices.iter().zip(&shown) {
        let reference = format!("{}\n", serde_json::to_string(notice).unwrap());
        if notice.kind == LaneNotificationKind::Milestone {
            assert_eq!(source, &row(notice, "milestone", "report #1"));
            assert_eq!(text, &reference);
        } else {
            let id = Fixture::question_id(&lane, 0);
            assert_eq!(
                source,
                &row(notice, "user_answered", &format!("user answered {id}"))
            );
            assert!(text.starts_with(&reference) && text.contains(&format!("{answer}\n")));
        }
    }
}

// Given: a supplement and a brief revision a lead sent to its lane
// When: the lane root receives them, one instruction to a batch
// Then: each batch carries its instruction whole, and its row shows those lines, the lead as
//       sender and the first line of the message or of the new objective
#[tokio::test]
async fn a_leads_instructions_are_presented_with_their_first_lines() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "instructed").await;
    let bound = unbind(&f);
    instruct(
        &f,
        lead,
        &lane,
        "supplement",
        LaneInstructionAction::Supplement {
            message: "also check Safari\nsecond line".into(),
        },
    );
    instruct(
        &f,
        lead,
        &lane,
        "revision",
        LaneInstructionAction::ReviseBrief {
            brief: event_bus::LaneBrief {
                verification_requirements: Default::default(),
                objective: "one card each\nchecked on screen".into(),
                inputs: vec![],
                deliverables: vec!["artifact".into()],
                acceptance_criteria: vec!["review".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: event_bus::LanePolicy::Attached,
            },
        },
    );
    drop(bound);
    let notices = inbox(&f, &lane.thread_id);
    assert_eq!(notices.len(), 2);
    bind(
        &f,
        Some(Arc::new(Threads {
            lead: host,
            lanes: vec![(lane.thread_id.clone(), lane.root_run_id)],
        })),
    );
    let mut published = f.runtime.event_bus().subscribe();
    for (seq, topic, summary) in [
        (1, "supplement", "also check Safari"),
        (2, "brief_revision", "one card each"),
    ] {
        let notice = notices
            .iter()
            .find(|notice| {
                notice.kind
                    == LaneNotificationKind::Instruction {
                        instruction_seq: seq,
                    }
            })
            .unwrap();
        assert_eq!(notice.source_thread_id, "delivery-lead");
        deliver(&mut f, &lane.thread_id, lane.root_run_id, 1).await;
        let record = f
            .storage
            .handle()
            .lane_instruction(&lane.lane_id, seq)
            .unwrap()
            .unwrap();
        let text = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(notice).unwrap(),
            serde_json::to_string(&json!({"notification":notice})).unwrap(),
            record.body
        );
        assert_eq!(batch(&f), format!("{LANE_NOTICE_HEADER}{text}"));
        assert_eq!(
            rows(&mut published, lane.root_run_id),
            [(row(notice, topic, summary), text)]
        );
    }
}

/// One `lane_report` call of the lane root, delivered to the lead: the one row of its notice.
async fn report_row(
    f: &mut Fixture,
    lead: RunId,
    lane: &crate::lanes::LaneOpened,
    id: &str,
    input: serde_json::Value,
) -> (LaneNotification, PresentedInput) {
    let bound = unbind(f);
    root_reports(f, lane, id, input).await;
    bind(f, bound);
    let seq = f
        .storage
        .handle()
        .lane(&lane.lane_id)
        .unwrap()
        .unwrap()
        .latest_report_seq;
    let notice = inbox(f, "delivery-lead")
        .into_iter()
        .find(|notice| notice.report_seq == Some(seq))
        .unwrap_or_else(|| panic!("{id} made a notice"));
    let mut published = f.runtime.event_bus().subscribe();
    deliver(f, "delivery-lead", lead, 1).await;
    let mut shown = rows(&mut published, lead);
    assert_eq!(shown.len(), 1, "{id}: {shown:?}");
    let (source, text) = shown.remove(0);
    assert_eq!(batch(f), format!("{LANE_NOTICE_HEADER}{text}"), "{id}");
    (notice, source)
}

// Given: an attached lane whose root reports work, waiting, a blocker, a failure and readiness
//        with its own tool, and is then closed by a person
// When: the lead receives each notice
// Then: each is one row from the lane, with its topic and the report's actual status
#[tokio::test]
async fn a_lanes_reports_and_close_are_one_row_each() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "flow").await;
    let ready = json!({"status": "ready", "summary": "all done\nsecond line",
        "artifact_revision": {"kind": "commit_sha", "value": format!("{:040x}", 1)},
        "artifact_refs": [{"kind": "path", "path": "out/report.html"}]});
    for (id, input, topic, summary) in [
        (
            "working",
            json!({"status": "working", "summary": "reading"}),
            "milestone",
            "working: reading",
        ),
        (
            "waiting",
            json!({"status": "waiting", "summary": "for review", "needs_human": true}),
            "milestone",
            "waiting: for review",
        ),
        (
            "blocked",
            json!({"status": "blocked", "summary": "no access", "needs_human": true}),
            "milestone",
            "blocked: no access",
        ),
        (
            "failed",
            json!({"status": "failed", "summary": "build broke"}),
            "failed",
            "failed: build broke",
        ),
        ("ready", ready, "ready", "ready: all done"),
    ] {
        let (notice, source) = report_row(&mut f, lead, &lane, id, input).await;
        assert_eq!(notice.source_thread_id, lane.thread_id);
        assert_eq!(source, row(&notice, topic, summary), "{id}");
    }

    let handle = f.storage.handle();
    let context = handle.lane_close_context(lane.lane_id.clone()).unwrap();
    let record = handle.lane(&lane.lane_id).unwrap().unwrap();
    let bound = unbind(&f);
    f.runtime
        .close_lane_from_host(
            LaneHumanContext,
            HumanLaneCloseRequest {
                lane_id: lane.lane_id.clone(),
                ready_seq: Some(record.latest_report_seq),
                expected_management_revision: record.management_revision,
                expected_request_revision: context.request_revision,
                discard: false,
                note: "checked".into(),
                surface: "test".into(),
                client_id: None,
            },
        )
        .unwrap();
    bind(&f, bound);
    let notice = inbox(&f, "delivery-lead")
        .into_iter()
        .find(|notice| matches!(notice.kind, LaneNotificationKind::Closed { .. }))
        .expect("a person's close tells the lead");
    let LaneNotificationKind::Closed { close_id } = &notice.kind else {
        unreachable!()
    };
    let mut published = f.runtime.event_bus().subscribe();
    deliver(&mut f, "delivery-lead", lead, 1).await;
    let shown: Vec<_> = rows(&mut published, lead)
        .into_iter()
        .map(|(source, _)| source)
        .collect();
    assert_eq!(
        shown,
        [row(&notice, "closed", &format!("close {close_id}"))]
    );
}

// Given: a lane's two question groups, one small and one too large to be shown in full
// When: the lead receives their notices
// Then: each row is its reference and group line, summarized by count and title
#[tokio::test]
async fn question_groups_are_summarized_from_their_line() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let small = f.lane(lead, "small").await;
    let large = f.lane(lead, "large").await;
    let bound = unbind(&f);
    f.ask_group(&small, 0, 2);
    let run = large.root_run_id.to_string();
    f.storage
        .handle()
        .create_lane_questions(
            large.lane_id.clone(),
            event_bus::UserQuestion::new_group(
                "largegroup",
                &run,
                &run,
                "lane",
                "a large decision",
                0,
                (0..5)
                    .map(|i| event_bus::QuestionPrompt {
                        heading: format!("part {i}"),
                        body: "b".repeat(2048),
                        options: vec!["o".repeat(256); 3],
                        blocking: true,
                    })
                    .collect(),
            ),
            event_bus::lane::QuestionRequester {
                run_id: run.clone(),
                root_run_id: run,
                thread_id: large.thread_id.clone(),
            },
            LaneDeliveryBinding::Bound,
            100,
        )
        .unwrap();
    bind(&f, bound);
    let notices = inbox(&f, "delivery-lead");
    let mut published = f.runtime.event_bus().subscribe();
    deliver(&mut f, "delivery-lead", lead, 2).await;

    let shown = rows(&mut published, lead);
    assert_eq!(
        batch(&f),
        format!(
            "{LANE_NOTICE_HEADER}{}",
            shown
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<String>()
        )
    );
    for (notice, (source, text)) in notices.iter().zip(&shown) {
        let (summary, truncated) = if notice.lane_id == small.lane_id {
            ("2 questions: scope", false)
        } else {
            ("5 questions: a large decision", true)
        };
        assert_eq!(source, &row(notice, "question", summary));
        assert_eq!(text.contains(r#""truncated":"#), truncated, "{text}");
        assert_eq!(text.lines().count(), 2, "{text}");
    }
    assert_eq!(shown.len(), 2);
}

// Given: a question notice without a group line, with an empty title, or with the line older
//        builds wrote; an instruction whose body does not parse; and a hand-over
// Then: the summary comes from the structured fields that are there, else the notice's own ID
#[test]
fn a_summary_falls_back_to_the_notices_id_and_never_shows_delivery_text() {
    use crate::lane_delivery::presented::{Shown, notice_source};
    let notice = |kind| LaneNotification {
        notification_id: "ln-1".into(),
        lane_id: "lane-1".into(),
        management_revision: 1,
        source_thread_id: "thread-1".into(),
        destination_thread_id: "delivery-lead".into(),
        kind,
        report_seq: None,
        created_at_ns: 1,
    };
    let question = notice(LaneNotificationKind::Question {
        question_id: "uq-1".into(),
        routing_revision: 1,
    });
    let older = serde_json::to_string(&json!({"notification":question})).unwrap();
    let untitled = json!({"question_group":{"title":"",
        "questions":[{"question_id":"uq-1","heading":"which scope?"}]}})
    .to_string();
    for (group, summary) in [
        (None, "question uq-1"),
        (Some(older.as_str()), "question uq-1"),
        (Some("not json"), "question uq-1"),
        (Some(untitled.as_str()), "1 question: which scope?"),
    ] {
        let shown = Shown {
            group,
            ..Default::default()
        };
        assert_eq!(
            notice_source(&question, &shown),
            row(&question, "question", summary),
            "{group:?}"
        );
    }

    let instruction = notice(LaneNotificationKind::Instruction { instruction_seq: 4 });
    let shown = Shown {
        instruction: Some(storage::lane_instructions::LaneInstructionRecord {
            lane_id: "lane-1".into(),
            instruction_seq: 4,
            kind: storage::lane_instructions::LaneInstructionKind::Supplement,
            body: "not json".into(),
            lead_thread_id: "thread-1".into(),
            accepted_management_revision: 1,
            brief_revision_before: 1,
            brief_revision_after: 1,
            notification_id: "ln-1".into(),
            created_at_ns: 1,
        }),
        ..Default::default()
    };
    assert_eq!(
        notice_source(&instruction, &shown),
        row(&instruction, "supplement", "supplement #4")
    );

    let handover = notice(LaneNotificationKind::Handover {
        report_seq: 2,
        status: LaneStatus::Blocked,
        needs_human: true,
        summary: "no access\nsecond line".into(),
    });
    assert_eq!(
        notice_source(&handover, &Shown::default()),
        row(&handover, "handover", "blocked: no access")
    );
}

// Given: a lane root that asked its lead a question
// When: the lead answers and the lane root receives the delivery
// Then: the answer notice is one row and the answer itself another
#[tokio::test]
async fn a_lead_answer_adds_the_notice_row_beside_the_answer_row() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "asking").await;
    drop(unbind(&f));
    f.question(&lane, 0);
    let question = f
        .runtime
        .user_question(&Fixture::question_id(&lane, 0))
        .unwrap()
        .unwrap();
    f.runtime
        .resolve_lane_question(
            lead,
            SingleLaneAnswer {
                question_id: question.id.clone(),
                management_revision: question.management_revision.unwrap(),
                routing_revision: question.routing_revision,
                operation_id: "answer".into(),
                answer: Some("narrow scope".into()),
            },
        )
        .unwrap();
    let notices = inbox(&f, &lane.thread_id);
    assert_eq!(notices.len(), 1);
    bind(
        &f,
        Some(Arc::new(Threads {
            lead: host,
            lanes: vec![(lane.thread_id.clone(), lane.root_run_id)],
        })),
    );
    let mut published = f.runtime.event_bus().subscribe();
    deliver(&mut f, &lane.thread_id, lane.root_run_id, 1).await;

    let shown = rows(&mut published, lane.root_run_id);
    let kinds: Vec<_> = shown.iter().map(|(source, _)| source.kind).collect();
    assert_eq!(
        kinds,
        [
            PresentedInputKind::LaneNotification,
            PresentedInputKind::LaneAnswer
        ]
    );
    assert_eq!(
        shown[0].0,
        row(&notices[0], "answer", &format!("answer {}", question.id))
    );
    assert_eq!(batch(&f), format!("{LANE_NOTICE_HEADER}{}", shown[0].1));
    assert_eq!(shown[1].0.summary.as_deref(), Some("narrow scope"));
}

// Given: a report notice whose receipt cannot be committed, then cannot be acknowledged
// When: the lead's delivery is driven again and again
// Then: nothing is shown until the batch is adopted, and it is shown once
#[tokio::test]
async fn nothing_is_presented_for_a_batch_that_is_not_adopted() {
    let mut f = Fixture::new();
    let (lead, _) = f.lead().await;
    let lane = f.lane(lead, "retry").await;
    let bound = unbind(&f);
    f.report(&lane, Some(1), LaneStatus::Ready);
    bind(&f, bound);
    let mut published = f.runtime.event_bus().subscribe();
    f.sql("CREATE TRIGGER fail_lane_receipt BEFORE INSERT ON host_input_receipts WHEN json_extract(NEW.provenance_json,'$.kind')='lane_notification' BEGIN SELECT RAISE(ABORT,'injected'); END;");
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::StorageFailed)
    );
    assert_eq!(rows(&mut published, lead), []);
    f.sql("DROP TRIGGER fail_lane_receipt; CREATE TRIGGER fail_lane_ack BEFORE UPDATE OF state ON lane_notifications WHEN NEW.state='acked' BEGIN SELECT RAISE(ABORT,'injected'); END;");
    let _ = f.events.drain_pending_snapshot();
    assert!(
        f.runtime
            .drive_lane_deliveries("delivery-lead")
            .await
            .is_err()
    );
    f.phase(lead, AgentRunPhase::Waiting).await;
    assert_eq!(rows(&mut published, lead).len(), 1);
    assert_eq!(super::setup_required::pending(&f, "delivery-lead"), 1);
    f.sql("DROP TRIGGER fail_lane_ack;");
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    assert_eq!(super::setup_required::pending(&f, "delivery-lead"), 0);
    assert_eq!(rows(&mut published, lead), []);
}

/// The committed rows of the lead's run, read through the history index.
fn rows_of(config: &storage::StorageConfig, run: RunId) -> Vec<serde_json::Value> {
    use storage::history::read::{Availability, Direction};
    let db = storage::Database::open_read_only(&config.db_path).unwrap();
    let snapshot = db
        .history_snapshot("delivery-lead", Some(&run.to_string()))
        .unwrap()
        .unwrap();
    let Availability::Indexed(prepared) = snapshot
        .prepare(snapshot.latest, Direction::Forward)
        .unwrap()
    else {
        panic!("the run is indexed");
    };
    let page = prepared
        .page(Direction::Forward, None, 100, usize::MAX)
        .unwrap();
    assert!(page.next.is_none() && !page.oversized);
    page.items
        .iter()
        .map(|item| serde_json::to_value(item).unwrap())
        .collect()
}

// Given: a lead in the middle of a turn, with a running child that replies to it
// When: the lead's `wait` takes one reply and the next is injected after another tool call
// Then: the waited reply is only its tool row; the other is one row after that turn's tool row
//       and the answer the turn stopped with, and the rows read the same after the storage is
//       opened again
#[tokio::test]
async fn a_waited_reply_is_no_row_and_an_injected_one_follows_its_tool_row() {
    let mut f = Fixture::new();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let recorder = tokio::spawn(recorder::storage_bridge::run_until_shutdown(
        f.runtime.event_bus(),
        recorder::storage_bridge::StorageBridge::new(f.storage.handle(), "presented"),
        std::time::Duration::from_secs(1),
        async {
            let _ = stopped.await;
        },
    ));
    // The recorder subscribes on its first poll, ahead of every run.
    tokio::task::yield_now().await;
    let (lead, _) = f.lead().await;
    f.model.block_next.store(true, Ordering::SeqCst);
    let child = f
        .runtime
        .delegate_background_as_child(lead, Role::Worker, "child", RunConfig::default())
        .unwrap();
    f.model.blocked.notified().await;
    let asked = f
        .runtime
        .send_agent_message(
            lead,
            child,
            event_bus::AgentMessageKind::Send,
            "report",
            None,
        )
        .unwrap();

    for (turn, tool, reply) in [
        (1, "wait", "waited reply"),
        (2, "user_answers", "injected reply"),
    ] {
        let (release, held) = tokio::sync::oneshot::channel();
        *f.model.hold_next.lock().unwrap() = Some(held);
        f.model.next_tools.lock().unwrap().insert(
            lead.to_string(),
            ContentBlock::ToolUse {
                id: format!("call-{turn}"),
                name: tool.into(),
                input: json!({}),
            },
        );
        let _ = f.events.drain_pending_snapshot();
        f.runtime
            .send_message(lead, format!("turn {turn}"))
            .unwrap();
        f.model.blocked.notified().await;
        f.runtime
            .send_agent_message(
                child,
                lead,
                event_bus::AgentMessageKind::Reply,
                reply,
                Some(asked.clone()),
            )
            .unwrap();
        release.send(()).unwrap();
        f.phase(lead, AgentRunPhase::Waiting).await;
    }
    // The drain takes everything already published.
    stop.send(()).unwrap();
    recorder.await.unwrap();

    let before = rows_of(&f.config, lead);
    let inputs: Vec<_> = before
        .iter()
        .enumerate()
        .filter(|(_, row)| !row["agent_input"].is_null())
        .collect();
    let [(at, injected)] = inputs[..] else {
        panic!("one row for the injected reply: {before:#?}");
    };
    assert_eq!(injected["agent_input"]["kind"], "reply");
    assert_eq!(injected["agent_input"]["summary"], "injected reply");
    assert_eq!(injected["agent_input"]["sender_run_id"], child.to_string());
    // A child's message is input for when the lead's turn stops, after that turn's last answer.
    assert_eq!(before[at - 1]["role"], "assistant", "{before:#?}");
    assert_eq!(
        before[at - 2]["tool"]["tool_name"],
        "user_answers",
        "{before:#?}"
    );

    f.runtime.cancel(child).unwrap();
    f.runtime.cancel(lead).unwrap();
    f.runtime.wait(child).await.unwrap();
    f.runtime.wait(lead).await.unwrap();
    // A core restart: every writer is gone before the storage is opened again.
    let Fixture {
        runtime,
        storage,
        config,
        _dir,
        ..
    } = f;
    drop(runtime);
    drop(storage);
    let _reopened = storage::Storage::open(config.clone()).unwrap();
    assert_eq!(rows_of(&config, lead), before);
}
