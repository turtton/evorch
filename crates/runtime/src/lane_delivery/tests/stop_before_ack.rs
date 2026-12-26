//! #953: a Stop (operator or shutdown) that commits after the receiver accepted a
//! batch but before its ACK fences the claim, so the ACK fails with `stale_claim`.
//! The notice must then stay pending (never lost) and be claimed again on the next
//! resume, either in the same process or after a cold restart, where the receipt
//! repair ACKs it without presenting it a second time.
use super::*;

const NOTICE_PREFIX: &str = "[Agent-authored lane notifications";

fn notice_states(f: &Fixture) -> Vec<String> {
    let conn = rusqlite::Connection::open(&f.config.db_path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT state FROM lane_notifications WHERE destination_thread_id='delivery-lead' \
             ORDER BY notification_id",
        )
        .unwrap();
    statement
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn presentations(messages: &[Message]) -> usize {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|b| matches!(b, ContentBlock::Text { text } if text.starts_with(NOTICE_PREFIX)))
        .count()
}

/// How often the lead's durable history holds the notice block.
fn presented_in_history(f: &Fixture, lead: RunId) -> usize {
    let record = f
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(lead)
        .unwrap()
        .unwrap();
    presentations(&serde_json::from_str::<Vec<Message>>(&record.messages_json).unwrap())
}

/// No provider request may carry the notice twice.
fn assert_never_duplicated_in_requests(f: &Fixture) {
    for request in f.model.requests.lock().unwrap().iter() {
        assert!(presentations(request) <= 1, "notice presented twice");
    }
}

fn pending_destination(f: &Fixture) -> bool {
    f.storage
        .handle()
        .pending_lane_delivery_destinations(String::new())
        .unwrap()
        .iter()
        .any(|thread| thread == "delivery-lead")
}

fn destination_stopped(f: &Fixture) -> bool {
    f.storage
        .handle()
        .lane_delivery_destination("delivery-lead".into())
        .unwrap()
        .unwrap()
        .stopped
}

/// A new process over the same database: no live run, flight, lease or
/// operator-stop memory survives; only durable state does.
fn restart(f: &mut Fixture, host: Arc<Host>) {
    let bus = Arc::new(EventBus::new(16384));
    f.events = bus.subscribe();
    f.runtime = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&f.config, f.storage.handle()).unwrap());
    *f.runtime.shared.lanes.delivery.host.lock().unwrap() = Some(host);
}

fn assert_stopped_drive(outcome: LaneDeliveryOutcome) {
    assert!(
        matches!(
            outcome,
            LaneDeliveryOutcome::Stopped | LaneDeliveryOutcome::Nacked(LaneDeliveryNack::Stopped)
        ),
        "{outcome:?}"
    );
}

/// How often a group line is in the lead's durable history.
fn group_lines_in_history(f: &Fixture, lead: RunId) -> usize {
    let record = f
        .runtime
        .shared
        .run_store
        .get()
        .unwrap()
        .restore_record(lead)
        .unwrap()
        .unwrap();
    serde_json::from_str::<Vec<Message>>(&record.messages_json)
        .unwrap()
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::Text { text } if text.starts_with(NOTICE_PREFIX) => Some(text),
            _ => None,
        })
        .flat_map(|text| text.lines())
        .filter(|line| line.starts_with(r#"{"question_group":"#))
        .count()
}

#[derive(Clone, Copy)]
enum Source {
    ReadyReport,
    QuestionGroup,
}

#[tokio::test]
async fn stop_between_receipt_and_ack_keeps_notice_pending_until_explicit_resume_reclaims_it() {
    integration::MANUAL_SOURCES
        .scope((), stop_between_receipt_and_ack(false, Source::ReadyReport))
        .await;
}

#[tokio::test]
async fn shutdown_stop_between_receipt_and_ack_keeps_notice_pending_across_cold_restart() {
    integration::MANUAL_SOURCES
        .scope((), stop_between_receipt_and_ack(true, Source::ReadyReport))
        .await;
}

#[tokio::test]
async fn a_question_group_accepted_before_a_stop_is_presented_once() {
    integration::MANUAL_SOURCES
        .scope(
            (),
            stop_between_receipt_and_ack(false, Source::QuestionGroup),
        )
        .await;
}

#[tokio::test]
async fn a_question_group_accepted_before_a_shutdown_is_presented_once_after_a_cold_restart() {
    integration::MANUAL_SOURCES
        .scope(
            (),
            stop_between_receipt_and_ack(true, Source::QuestionGroup),
        )
        .await;
}

/// `cold`: the shutdown Stop path, then a new process whose user continue is the
/// resume. Otherwise an operator Stop and a continue in the same process.
async fn stop_between_receipt_and_ack(cold: bool, source: Source) {
    // Manual sources: only the drives below claim, so the barrier owns the
    // receipt → Stop → ACK order and no scheduled drive can ACK in between.
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "stop-before-ack").await;
    match source {
        Source::ReadyReport => f.report(&lane, Some(1), LaneStatus::Ready),
        Source::QuestionGroup => {
            f.ask_group(&lane, 0, 2);
        }
    }
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let drive = AFTER_RECEIPT_BARRIER.scope(
        gate.clone(),
        f.runtime.drive_lane_deliveries("delivery-lead"),
    );
    let stop = async {
        // The receiver accepted the batch; its ACK has not been attempted yet.
        gate.wait().await;
        assert_eq!(f.receipts(), 1);
        assert_eq!(notice_states(&f), ["pending"]);
        if cold {
            for run in [lead, lane.root_run_id] {
                f.runtime
                    .stop_for_shutdown(run, crate::StopScope::Subtree)
                    .unwrap();
            }
            f.runtime.wait(lane.root_run_id).await.unwrap();
        } else {
            f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
        }
        f.runtime.wait(lead).await.unwrap();
        gate.wait().await;
    };
    let (outcome, ()) = tokio::join!(drive, stop);
    // The committed Stop superseded the claim: ACK failed with stale_claim.
    assert_eq!(
        outcome.unwrap(),
        LaneDeliveryOutcome::Nacked(LaneDeliveryNack::BindingConflict)
    );
    f.phase(lead, AgentRunPhase::Stopped).await;
    // Not lost: still pending with its single receipt, behind the durable Stop.
    assert_eq!(notice_states(&f), ["pending"]);
    assert_eq!(f.receipts(), 1);
    assert!(destination_stopped(&f));
    assert!(pending_destination(&f));
    if cold {
        restart(&mut f, host.clone());
        // The startup scan still sees the destination but cannot pass the Stop.
        f.runtime.drive_pending_lane_deliveries().await.unwrap();
    }
    assert_stopped_drive(f.drive().await);
    assert_eq!(notice_states(&f), ["pending"]);
    assert_eq!(f.receipts(), 1);
    f.runtime
        .resume_chat(lead, host.target.authority.clone())
        .unwrap();
    assert!(!destination_stopped(&f));
    // Resume itself does not ACK; the next claim on the destination does.
    assert_eq!(notice_states(&f), ["pending"]);
    f.phase(lead, AgentRunPhase::Waiting).await;
    // The claim's receipt repair ACKs the already received notice: no new receipt,
    // no second presentation.
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(notice_states(&f), ["acked"]);
    assert_eq!(f.receipts(), 1);
    assert!(!pending_destination(&f));
    assert_eq!(presented_in_history(&f, lead), 1);
    assert_eq!(
        group_lines_in_history(&f, lead),
        match source {
            Source::ReadyReport => 0,
            Source::QuestionGroup => 1,
        }
    );
    assert_never_duplicated_in_requests(&f);
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(lead).await.unwrap();
}

#[tokio::test]
async fn acked_notice_is_not_redelivered_after_shutdown_and_cold_resume() {
    integration::MANUAL_SOURCES
        .scope((), acked_notice_after_shutdown())
        .await;
}

async fn acked_notice_after_shutdown() {
    let mut f = Fixture::new();
    let (lead, host) = f.lead().await;
    let lane = f.lane(lead, "acked-before-stop").await;
    f.report(&lane, Some(1), LaneStatus::Ready);
    assert_eq!(
        f.drive().await,
        LaneDeliveryOutcome::Delivered { notifications: 1 }
    );
    f.phase(lead, AgentRunPhase::Waiting).await;
    assert_eq!(notice_states(&f), ["acked"]);
    assert_eq!(f.receipts(), 1);
    for run in [lead, lane.root_run_id] {
        f.runtime
            .stop_for_shutdown(run, crate::StopScope::Subtree)
            .unwrap();
        f.runtime.wait(run).await.unwrap();
    }
    restart(&mut f, host.clone());
    assert!(!pending_destination(&f));
    f.runtime.drive_pending_lane_deliveries().await.unwrap();
    f.runtime
        .resume_chat(lead, host.target.authority.clone())
        .unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    assert_eq!(f.drive().await, LaneDeliveryOutcome::Empty);
    assert_eq!(notice_states(&f), ["acked"]);
    assert_eq!(f.receipts(), 1);
    assert_eq!(presented_in_history(&f, lead), 1);
    assert_never_duplicated_in_requests(&f);
    f.runtime.stop(lead, crate::StopScope::SelfOnly).unwrap();
    f.runtime.wait(lead).await.unwrap();
}
