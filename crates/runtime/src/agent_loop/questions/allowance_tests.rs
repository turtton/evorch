//! Which answers give the non-human recovery allowance back (ADR 0048): the user's direct answer,
//! new to the history, and no other.

use std::sync::Arc;

use event_bus::{AnswerOrigin, LaneBrief, LanePolicy, UserQuestion};

use super::*;
use crate::agent_loop::delegate_cleanup_tests::store_fixture;
use crate::lane_delivery::{LaneDeliveryHost, LaneDeliveryTarget};
use crate::runtime::questions::routing::{LaneAnswerRequest, LaneDecision};
use crate::{Role as RunRole, RunConfig, RunId, RunInterrupt};

/// A host that delivers nothing: it only makes a lane root's question a lane question.
struct NoThreads;

impl LaneDeliveryHost for NoThreads {
    fn resolve(
        &self,
        _: &str,
    ) -> Result<LaneDeliveryTarget, storage::lane_delivery::LaneDeliveryNack> {
        Err(storage::lane_delivery::LaneDeliveryNack::UnknownThread)
    }

    fn now_ns(&self) -> i64 {
        100
    }
}

struct Fixture {
    runtime: crate::AgentRuntime,
    state: LoopState,
    _storage: storage::Storage,
    dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let config = storage::StorageConfig {
        db_path: dir.path().join("allowance.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let store = crate::RunStore::open(&config, storage.handle()).unwrap();
    let (_cancel, cancel_rx) = tokio::sync::watch::channel(RunInterrupt::None);
    let (runtime, state) = store_fixture(cancel_rx, store);
    Fixture {
        runtime,
        state,
        _storage: storage,
        dir,
    }
}

impl Fixture {
    fn ask(&self, run: RunId) -> UserQuestion {
        self.runtime
            .request_user_question(run, "scope?".into(), vec![], false)
            .unwrap()
    }

    fn answer_from_host(&self, question: &UserQuestion) {
        let current = self.runtime.user_question(&question.id).unwrap().unwrap();
        self.runtime
            .answer_user_question_group_from_host(
                &current.group_id,
                &[storage::GroupAnswerItem {
                    question_id: current.id.clone(),
                    answer: "HOST-ANSWER".into(),
                    expected_routing_revision: current
                        .responder
                        .is_some()
                        .then_some(current.routing_revision),
                }],
            )
            .unwrap();
    }

    /// Points the loop at `run`, with a used allowance, and takes its answers.
    fn flush_as(&mut self, run: RunId) -> bool {
        self.state.task.run_id = run;
        self.state.sdk_unattended_boundary = true;
        self.state.flush_user_answers().unwrap()
    }

    /// A lane of a live lead, and its root.
    async fn lane_root(&self) -> (RunId, RunId) {
        self.runtime.bind_lane_delivery_host(Arc::new(NoThreads));
        let lead = self
            .runtime
            .delegate_chat(
                "lead-thread",
                RunRole::Orchestrator,
                "coordinate".into(),
                RunConfig {
                    interactive: true,
                    keep_alive: true,
                    conversation: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut events = self.runtime.shared.bus.subscribe();
        let lane = self
            .runtime
            .open_lane(
                lead,
                "lane",
                LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "lane".into(),
                    inputs: vec![],
                    deliverables: vec!["artifact".into()],
                    acceptance_criteria: vec!["review".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
            )
            .unwrap();
        // The ledger names the root once its context is saved, which the lane's event announces.
        loop {
            let event = events.recv().await.unwrap();
            if matches!(
                &event.kind,
                event_bus::EventKind::Ledger(event_bus::LedgerEvent::LaneCreated { lane_id, .. })
                    if *lane_id == lane.lane_id
            ) {
                break;
            }
        }
        (lead, lane.root_run_id)
    }
}

// Given: a run with a used allowance and the user's direct answer to its question
// When: the answer is taken into the history, and then read again from the history
// Then: the new answer gives the allowance back; the one already there does not
#[tokio::test]
async fn a_new_direct_answer_of_the_user_gives_the_allowance_back() {
    let mut fixture = fixture();
    let run = fixture.state.task.run_id;
    let question = fixture.ask(run);
    fixture.answer_from_host(&question);

    assert!(fixture.flush_as(run));
    assert!(!fixture.state.sdk_unattended_boundary);

    // A restored run knows the answer only from its history.
    fixture.state.answered_questions.clear();
    assert!(!fixture.flush_as(run));
    assert!(fixture.state.sdk_unattended_boundary);
}

// Given: answers that are not the user's own: a parent agent's, a lane lead's and one of unknown
//        origin
// When: each is judged
// Then: none gives the allowance back
#[tokio::test]
async fn an_answer_that_is_not_the_users_gives_nothing_back() {
    let mut fixture = fixture();
    let run = fixture.state.task.run_id;
    let question = fixture.ask(run);
    for origin in [
        None,
        Some(AnswerOrigin::ParentAgent {
            answered_by_run_id: "run-1".into(),
        }),
        Some(AnswerOrigin::LaneLead {
            run_id: "run-1".into(),
            thread_id: "lead".into(),
        }),
    ] {
        let mut answered = question.clone();
        answered.answer = Some("A".into());
        answered.answer_origin = origin.clone();
        fixture.state.sdk_unattended_boundary = true;
        let runtime = fixture.runtime.clone();
        fixture
            .state
            .restore_allowance_for_answer(&runtime, &answered);
        assert!(fixture.state.sdk_unattended_boundary, "{origin:?}");
    }
}

// Given: a lane root's question that its lead handed to the user, who answered it
// When: the lane root takes the answer
// Then: the allowance stays used
#[tokio::test]
async fn an_answer_the_lead_routed_to_the_user_gives_nothing_back() {
    let mut fixture = fixture();
    let (lead, root) = fixture.lane_root().await;
    let question = fixture.ask(root);
    let routed = fixture
        .runtime
        .resolve_lane_question_group(
            lead,
            LaneAnswerRequest {
                group_id: question.group_id.clone(),
                management_revision: question.management_revision.unwrap(),
                routing_revision: question.routing_revision,
                operation_id: "route".into(),
                decision: LaneDecision::RouteToUser { note: None },
            },
        )
        .unwrap();
    fixture.answer_from_host(&routed[0]);

    assert!(fixture.flush_as(root), "the answer is taken");
    assert!(fixture.state.sdk_unattended_boundary);
}

// Given: a direct answer whose question's route cannot be read
// When: it is judged
// Then: the allowance stays used
#[tokio::test]
async fn an_unreadable_route_gives_nothing_back() {
    let mut fixture = fixture();
    let (_lead, root) = fixture.lane_root().await;
    let run = fixture.state.task.run_id;
    let question = fixture.ask(run);
    fixture.answer_from_host(&question);
    let answered = fixture
        .runtime
        .user_question(&question.id)
        .unwrap()
        .unwrap();
    // A route row of this question that cannot be parsed, on the lane that exists.
    let lane_question = fixture.ask(root);
    let database = rusqlite::Connection::open(fixture.dir.path().join("allowance.db")).unwrap();
    database
        .execute(
            "INSERT INTO lane_question_routes(question_id,lane_id,requester_run_id,requester_root_run_id,requester_thread_id,responder_thread_id,management_revision,routing_revision,payload) SELECT ?1,lane_id,requester_run_id,requester_root_run_id,requester_thread_id,NULL,management_revision,routing_revision,'{' FROM lane_question_routes WHERE question_id=?2",
            rusqlite::params![question.id, lane_question.id],
        )
        .unwrap();
    fixture.state.sdk_unattended_boundary = true;
    let runtime = fixture.runtime.clone();

    fixture
        .state
        .restore_allowance_for_answer(&runtime, &answered);

    assert!(fixture.state.sdk_unattended_boundary);
}
