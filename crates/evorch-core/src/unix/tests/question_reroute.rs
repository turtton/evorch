//! A lane question rerouted from its lead to the user, seen from the socket:
//! only the lead's stream ends, and the cursor it ends on cannot bring the old
//! question back.
use super::*;
use workbench_protocol::{
    events::{
        EventCursor, EventEnvelope, ResyncReason, SnapshotItem, SubscriptionStarted, UiEvent,
    },
    namespaces::{ProjectionEvent, QuestionsEvent},
    views::QuestionTarget,
};

const LEAD: &str = "lead-thread";
const REQUESTER: &str = "lane-thread";

/// A lane thread asking its lead a question, in the project the core serves.
fn seed(dir: &Path) {
    use storage::{lane_delivery::*, lanes::*};
    let root = std::fs::canonicalize(dir).unwrap();
    let store = storage::Storage::open(storage::StorageConfig {
        db_path: root.join("evorch-events.db"),
        ..Default::default()
    })
    .unwrap();
    let handle = store.handle();
    for (thread, run) in [(LEAD, "run-1"), (REQUESTER, "run-2")] {
        handle
            .upsert_threads_host(&[storage::threads::ThreadUpsert {
                thread_id: thread.into(),
                project_root: Some(root.to_string_lossy().into_owned()),
                title: Some(thread.into()),
                root_run_id: Some(run.into()),
                ..Default::default()
            }])
            .unwrap();
        handle
            .upsert_run_context(&storage::RunContextRecord {
                run_id: run.into(),
                role: "worker".into(),
                name: format!("chat:Worker:{thread}"),
                parent_run_id: None,
                config_json: "{}".into(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "done".into(),
                restorable: false,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
    }
    handle
        .create_lane(NewLane {
            lane_id: "lane".into(),
            thread_id: REQUESTER.into(),
            origin_thread_id: LEAD.into(),
            origin_run_id: "run-1".into(),
            creation_key: "key".into(),
            brief: LaneBrief {
                verification_requirements: Default::default(),
                objective: "test".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["routing is visible".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: LanePolicy::Attached,
            },
            start_seed: "{}".into(),
            project_id: None,
            project_root: Some(root.to_string_lossy().into_owned()),
            title: None,
            at_ns: 1,
        })
        .unwrap();
    handle
        .block_lane_start("lane", LANE_START_OPERATOR_STOP, 1)
        .unwrap();
    handle
        .create_lane_question(
            "lane".into(),
            event_bus::UserQuestion {
                id: "q-lane".into(),
                run_id: "run-2".into(),
                root_run_id: "run-2".into(),
                root_name: "lane".into(),
                recipient_run_ids: vec![],
                title: "decide?".into(),
                options: vec![],
                blocking: true,
                answer: None,
                answer_origin: None,
                responder: None,
                routing_revision: 0,
                management_revision: None,
                cancelled: false,
            },
            QuestionRequester {
                run_id: "run-2".into(),
                root_run_id: "run-2".into(),
                thread_id: REQUESTER.into(),
            },
            LaneDeliveryBinding::Bound,
            2,
        )
        .unwrap();
}

fn route_to_user(dir: &Path) {
    let db = rusqlite::Connection::open(dir.join("evorch-events.db")).unwrap();
    let payload: String = db
        .query_row(
            "SELECT payload FROM lane_question_routes WHERE question_id='q-lane'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut route: serde_json::Value = serde_json::from_str(&payload).unwrap();
    route["responder"] = serde_json::json!({"kind": "user"});
    db.execute(
        "UPDATE lane_question_routes SET payload=?1, responder_thread_id=NULL WHERE question_id='q-lane'",
        [route.to_string()],
    )
    .unwrap();
}

impl Peer {
    async fn subscribe_to(
        &mut self,
        id: &str,
        scope: SubscriptionScope,
        after: Option<EventCursor>,
    ) -> SubscriptionStarted {
        self.request(
            id,
            RequestBody::Control(Control::Subscribe(Subscribe { scope, after })),
        )
        .await;
        let ReplyResult::Success(ReplyPayload::SubscriptionStarted(started)) = self.reply(id).await
        else {
            panic!("subscription rejected");
        };
        started
    }
    async fn event(&mut self) -> EventEnvelope {
        loop {
            if let ServerFrame::Event(event) = self.frame().await {
                return *event;
            }
        }
    }
}

fn lead_of(started: &SubscriptionStarted) -> Vec<Option<String>> {
    started
        .initial_page
        .iter()
        .flat_map(|page| &page.items)
        .filter_map(|item| match item {
            SnapshotItem::Question(q) => Some(match &q.target {
                QuestionTarget::Lead { lead_thread, .. } => Some(lead_thread.as_str().to_owned()),
                QuestionTarget::User => None,
            }),
            _ => None,
        })
        .collect()
}

fn thread(name: &str) -> SubscriptionScope {
    SubscriptionScope::Thread {
        thread: ThreadId::new(name).unwrap(),
    }
}

#[tokio::test]
async fn a_question_rerouted_away_from_its_lead_ends_only_the_lead_stream_and_its_cursor_cannot_resume()
 {
    let mut f = Fixture::seeded(seed).await;
    let epoch = f.backend.projection.instance_epoch();
    let mut lead = f.connect("lead").await;
    let mut everyone = f.connect("everyone").await;
    let started = lead.peer.subscribe_to("lead-1", thread(LEAD), None).await;
    assert_eq!(
        lead_of(&started),
        [Some(LEAD.to_owned())],
        "the lead sees the question routed to it"
    );
    let all = everyone
        .peer
        .subscribe_to("all-1", SubscriptionScope::All, None)
        .await;
    assert_eq!(started.high_water.core_epoch, epoch);

    route_to_user(f.dir.path());
    f.backend.projection.refresh().unwrap();
    assert_eq!(f.backend.projection.instance_epoch(), epoch, "no new epoch");

    // On the wire the lead's stream ends with CursorTooOld at the same epoch
    // and a later sequence than anything it was told before.
    let terminal = lead.peer.event().await;
    assert_eq!(terminal.subscription_id, started.subscription_id);
    assert_eq!(
        terminal.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld
        })
    );
    assert_eq!(terminal.cursor.core_epoch, started.high_water.core_epoch);
    assert!(terminal.cursor.sequence > started.high_water.sequence);

    // Everyone else is told of the question's new target and is not ended.
    loop {
        let event = everyone.peer.event().await;
        assert_eq!(event.subscription_id, all.subscription_id);
        match event.event {
            UiEvent::Questions(QuestionsEvent::QuestionChanged { question }) => {
                assert_eq!(question.target, QuestionTarget::User);
                break;
            }
            UiEvent::Projection(ended) => panic!("All must not end: {ended:?}"),
            _ => {}
        }
    }

    // Resuming from the terminal's cursor gives a snapshot without the old
    // question, then the same terminal again, which the client resubscribes on.
    let resumed = lead
        .peer
        .subscribe_to("lead-2", thread(LEAD), Some(terminal.cursor))
        .await;
    assert!(resumed.snapshot_id.is_some(), "no replay from that cursor");
    assert_eq!(lead_of(&resumed), Vec::<Option<String>>::new());
    let again = lead.peer.event().await;
    assert_eq!(again.subscription_id, resumed.subscription_id);
    assert_eq!(
        again.event,
        UiEvent::Projection(ProjectionEvent::ResyncRequired {
            reason: ResyncReason::CursorTooOld
        })
    );
    assert_eq!(again.cursor.core_epoch, epoch);
    assert!(again.cursor.sequence > terminal.cursor.sequence);

    // A new subscription from scratch sees no question at all.
    let fresh = lead.peer.subscribe_to("lead-3", thread(LEAD), None).await;
    assert_eq!(lead_of(&fresh), Vec::<Option<String>>::new());
    for conn in [lead, everyone] {
        drop(conn.peer);
        conn.stop.send(true).unwrap();
        conn.server.await.unwrap().unwrap();
    }
    f.host.shutdown().await.unwrap();
}
