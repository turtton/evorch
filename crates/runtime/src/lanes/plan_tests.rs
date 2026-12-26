//! The plan leaf of a lane, through the runtime and a real ledger: it is made with the
//! lane's durable intent, follows what the lead can see, and ends with the lead's management.
use super::*;
use crate::conversation_plan::lane_link::{LanePlanRequest, PLAN_LINK_REFUSED};
use crate::lane_close::LaneCloseRequest;
use crate::lane_management::{LaneHumanContext, LaneManagementContext, LaneManagementRequest};
use event_bus::lane::{LaneReportInput, LaneReportProducer, LaneStatus};
use event_bus::{AgentRunPhase, PlanTaskStatus};
use storage::conversation_plan::{PlanOperation, PlanUpdate, TaskRef};

const CANARY: &str = "LEADPLANCANARY-5d21";

impl Fixture {
    fn mailbox(&self, run: RunId) -> Arc<crate::mailbox::RunMailbox> {
        self.runtime.shared.runs.lock().unwrap()[&run]
            .mailbox
            .clone()
    }

    fn open_planned(
        &self,
        lead: RunId,
        key: &str,
        brief: LaneBrief,
        task_id: Option<&str>,
    ) -> Result<LaneOpened, LaneError> {
        let mailbox = self.mailbox(lead);
        self.runtime.open_lane_planned(
            lead,
            key,
            brief,
            Some(&LanePlanRequest {
                task_id: task_id.map(str::to_owned),
                mailbox: &mailbox,
            }),
        )
    }

    /// Reads events until the run's terminal state, so a later wait sees only what follows.
    async fn terminal(&mut self, run: RunId) {
        loop {
            if let event_bus::EventKind::Lifecycle(
                event_bus::LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to: AgentRunPhase::Error | AgentRunPhase::Done | AgentRunPhase::Stopped,
                    ..
                },
            ) = self.events.recv().await.unwrap().kind
                && run_id == run.to_string()
            {
                return;
            }
        }
    }

    fn plan(&self, thread: &str) -> storage::conversation_plan::PlanTreePage {
        self.runtime
            .conversation_plan_tree(thread, None, None)
            .unwrap()
    }

    fn leaf_of(&self, thread: &str, task: &str) -> Option<PlanTaskStatus> {
        self.runtime
            .conversation_plan_task(thread, task)
            .unwrap()
            .node
            .status
    }

    fn revision(&self, thread: &str) -> u64 {
        self.runtime
            .conversation_plan_summary(thread)
            .unwrap()
            .revision
    }

    fn say(&self, lane: &LaneOpened, status: LaneStatus) {
        self.try_say(lane, status).unwrap();
    }

    fn try_say(
        &self,
        lane: &LaneOpened,
        status: LaneStatus,
    ) -> Result<storage::lanes::LaneReportAppended, LaneError> {
        self.runtime.append_lane_agent_report(
            lane.root_run_id,
            LaneReportInput {
                artifact_revision: None,
                failure_episode: (status == LaneStatus::Failed).then(|| "episode-1".into()),
                status,
                summary: "REPORTBODY-never-copied".into(),
                artifact_refs: vec![],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: LaneReportProducer::LaneAgent,
            },
        )
    }

    fn close(&self, lead: RunId, lane: &LaneOpened) {
        let context = self
            .storage
            .handle()
            .lane_close_context(lane.lane_id.clone())
            .unwrap();
        self.runtime
            .close_lane(
                lead,
                LaneCloseRequest {
                    lane_id: lane.lane_id.clone(),
                    ready_seq: context.latest_ready_seq.expect("a current Ready"),
                    expected_management_revision: context.management_revision,
                    expected_request_revision: context.request_revision,
                    note: "accepted".into(),
                    verification_id: None,
                },
            )
            .unwrap();
    }

    fn add_leaf_in_progress(&self, thread: &str, title: &str) -> String {
        let task = self.add_leaf(thread, title);
        self.storage
            .handle()
            .update_conversation_plan(PlanUpdate {
                thread_id: thread.into(),
                expected_revision: self.revision(thread),
                source_run_id: None,
                operations: vec![PlanOperation::Update {
                    task: TaskRef::Id(task.clone()),
                    title: None,
                    description: None,
                    result: None,
                    blocker: None,
                    weight: None,
                    status: Some(PlanTaskStatus::InProgress),
                }],
            })
            .unwrap();
        task
    }

    fn add_leaf(&self, thread: &str, title: &str) -> String {
        let applied = self
            .storage
            .handle()
            .update_conversation_plan(PlanUpdate {
                thread_id: thread.into(),
                expected_revision: self.revision(thread),
                source_run_id: None,
                operations: vec![PlanOperation::Add {
                    client_ref: "leaf".into(),
                    parent: None,
                    position: None,
                    title: title.into(),
                    description: None,
                    weight: None,
                    status: None,
                }],
            })
            .unwrap();
        applied.created[0].1.clone()
    }
}

fn detached_brief() -> LaneBrief {
    let mut brief = brief();
    brief.report_policy = LanePolicy::Detached;
    brief
}

#[tokio::test]
async fn an_opened_lane_gets_a_leaf_that_follows_it_to_the_close() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "call", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;

    let page = f.plan("lead");
    assert_eq!(page.nodes.len(), 1);
    assert_eq!(page.nodes[0].title, "an independent deliverable");
    let task = page.nodes[0].task_id.clone();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::InProgress));

    f.say(&lane, LaneStatus::Waiting);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Blocked));
    f.say(&lane, LaneStatus::Working);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::InProgress));
    f.say(&lane, LaneStatus::Ready);
    // The lead has yet to collect and close the work: blocked on the lead.
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Blocked));
    f.close(lead, &lane);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Completed));

    // No report text reaches the plan.
    let read = f
        .runtime
        .conversation_plan_task("lead", &task)
        .unwrap()
        .node;
    assert!(read.result.is_empty() && read.blocker.is_empty() && read.description.is_empty());
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_long_objective_is_cut_to_the_title_limit() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let mut long = brief();
    long.objective = format!("{}\n{}", "é".repeat(200), "tail");
    let lane = f.open_planned(lead, "long", long, None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let title = f.plan("lead").nodes[0].title.clone();
    assert!(title.len() <= 256 && !title.contains('\n') && title.starts_with("éé"));
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_named_leaf_is_taken_and_a_bad_one_refuses_before_anything_exists() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let mine = f.add_leaf("lead", "my own leaf");
    let lane = f.open_planned(lead, "named", brief(), Some(&mine)).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    assert_eq!(f.plan("lead").nodes.len(), 1, "no second leaf is made");
    assert_eq!(f.leaf_of("lead", &mine), Some(PlanTaskStatus::InProgress));

    // Taken, unknown and foreign leaves are refused alike, and nothing is started.
    let before = (f.revision("lead"), f.runtime.list_agents().len());
    for (key, bad) in [
        ("taken", mine.as_str()),
        ("unknown", "no-such-task"),
        ("foreign", "someone-elses-plan:1"),
    ] {
        let error = f.open_planned(lead, key, brief(), Some(bad)).unwrap_err();
        assert_eq!(error.code, PLAN_LINK_REFUSED);
        assert!(!error.message.contains(bad), "{}", error.message);
        assert!(
            f.storage
                .handle()
                .lane_by_creation_key("lead", key)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!((f.revision("lead"), f.runtime.list_agents().len()), before);
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_retry_finds_the_same_lane_and_leaf() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "again", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let before = (f.revision("lead"), f.runtime.list_agents().len());
    let retry = f.open_planned(lead, "again", brief(), None).unwrap();
    assert_eq!(retry.lane_id, lane.lane_id);
    assert!(!retry.created);
    assert_eq!(f.plan("lead").nodes.len(), 1);
    assert_eq!((f.revision("lead"), f.runtime.list_agents().len()), before);
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

fn rows(f: &Fixture, sql: &str) -> u64 {
    rusqlite::Connection::open(f._dir.path().join("lanes.db"))
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

#[tokio::test]
async fn a_stop_around_the_creation_commit_leaves_the_lane_and_its_leaf_together_or_not_at_all() {
    use storage::plan_write_gate::{PlanWriteGate, PlanWritePoint, PlanWriteResolution};
    for (point, explicit) in [
        (PlanWritePoint::BeforeCommit, false),
        (PlanWritePoint::AfterCommit, false),
        (PlanWritePoint::BeforeCommit, true),
        (PlanWritePoint::AfterCommit, true),
    ] {
        let mut f = Fixture::new();
        let lead = f.lead().await;
        // A leaf the call names starts out `in_progress`, so that taking it is a plan change.
        let named = explicit.then(|| f.add_leaf_in_progress("lead", "mine"));
        let named = named.as_deref();
        let gate = PlanWriteGate::new();
        f.storage
            .handle()
            .install_plan_write_gate(gate.clone())
            .unwrap();
        gate.arm(point);
        let agents = f.runtime.list_agents().len();
        let tokio = tokio::runtime::Handle::current();
        let attempt = std::thread::scope(|scope| {
            let attempt = scope.spawn(|| {
                let _entered = tokio.enter();
                f.open_planned(lead, "fault", brief(), named)
            });
            assert_eq!(gate.wait_reached(), point);
            // The writer holds the lead's plan gate, and nothing else of the runtime.
            assert!(f.runtime.shared.runs.try_lock().is_ok());
            assert!(
                f.runtime
                    .shared
                    .plan_authority
                    .get("lead")
                    .try_lock()
                    .is_err()
            );
            gate.resolve(PlanWriteResolution::Stop);
            attempt.join().unwrap()
        });
        assert!(attempt.is_err(), "the caller never learns the result");
        assert_eq!(f.runtime.list_agents().len(), agents, "nothing started");
        let committed = point == PlanWritePoint::AfterCommit;
        assert_eq!(rows(&f, "SELECT COUNT(*) FROM lanes"), u64::from(committed));
        assert_eq!(
            rows(&f, "SELECT COUNT(*) FROM conversation_plan_links"),
            u64::from(committed)
        );
        assert_eq!(
            f.plan("lead").nodes.len(),
            usize::from(committed || explicit),
            "a made leaf exists only when the whole call committed"
        );

        // No further turn and no new tool call: the startup recovery starts what is durable,
        // and the same call again finds the same lane and the same leaf.
        let recovered = f.runtime.recover_unstarted_lanes().unwrap();
        assert_eq!(recovered.len(), usize::from(committed));
        let lane = f.open_planned(lead, "fault", brief(), named).unwrap();
        assert_eq!(lane.created, !committed);
        f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
        assert_eq!(f.plan("lead").nodes.len(), 1);
        let leaf = f.plan("lead").nodes[0].task_id.clone();
        assert_eq!(f.leaf_of("lead", &leaf), Some(PlanTaskStatus::InProgress));
        assert_eq!(rows(&f, "SELECT COUNT(*) FROM lanes"), 1);
        assert_eq!(rows(&f, "SELECT COUNT(*) FROM conversation_plan_links"), 1);
        let settled = f.revision("lead");
        assert_eq!(
            f.open_planned(lead, "fault", brief(), named)
                .unwrap()
                .lane_id,
            lane.lane_id
        );
        assert_eq!(f.revision("lead"), settled);
        f.cancel(lead).await;
        f.cancel(lane.root_run_id).await;
    }
}

#[tokio::test]
async fn a_detached_lane_has_no_leaf_and_a_named_leaf_stops_the_open_before_it_starts() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let mine = f.add_leaf("lead", "my own leaf");
    let before = (f.revision("lead"), f.runtime.list_agents().len());
    let error = f
        .open_planned(lead, "detached-named", detached_brief(), Some(&mine))
        .unwrap_err();
    assert_eq!(error.code, PLAN_LINK_REFUSED);
    assert!(
        f.storage
            .handle()
            .lane_by_creation_key("lead", "detached-named")
            .unwrap()
            .is_none()
    );
    assert_eq!((f.revision("lead"), f.runtime.list_agents().len()), before);

    let lane = f
        .open_planned(lead, "detached", detached_brief(), None)
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    f.runtime.sync_lane_plan(&lane.lane_id);
    assert_eq!(
        f.revision("lead"),
        before.0,
        "no leaf, no link, no revision"
    );
    assert!(
        f.storage
            .handle()
            .active_conversation_plan_links(storage::conversation_plan::PlanLinkKind::Lane)
            .unwrap()
            .is_empty()
    );
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_detach_ends_the_tracking_and_what_the_lane_does_after_never_moves_the_leaf() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "to-detach", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    f.runtime
        .detach_lane(
            LaneManagementContext::User(LaneHumanContext),
            LaneManagementRequest {
                operation_id: "detach".into(),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: 1,
                action: storage::lane_management::LaneManagementAction::Detach,
            },
        )
        .unwrap();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Interrupted));
    let settled = f.revision("lead");
    // A detached lane's own reports are no longer the lead's business, and nothing moves the leaf.
    assert!(f.try_say(&lane, LaneStatus::Ready).is_err());
    f.runtime.sync_lane_plan(&lane.lane_id);
    assert_eq!(f.revision("lead"), settled);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Interrupted));
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_manual_change_ends_the_tracking_and_a_late_notice_cannot_bring_it_back() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "manual", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    f.storage
        .handle()
        .update_conversation_plan(PlanUpdate {
            thread_id: "lead".into(),
            expected_revision: f.revision("lead"),
            source_run_id: Some(lead.to_string()),
            operations: vec![PlanOperation::Update {
                task: TaskRef::Id(task.clone()),
                title: None,
                description: None,
                result: None,
                blocker: None,
                weight: None,
                status: Some(PlanTaskStatus::Pending),
            }],
        })
        .unwrap();
    let settled = f.revision("lead");
    f.say(&lane, LaneStatus::Ready);
    f.runtime.sync_lane_plan(&lane.lane_id);
    assert_eq!(f.revision("lead"), settled);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Pending));
    // The same creation key finds the lane and does not bring the leaf back.
    f.open_planned(lead, "manual", brief(), None).unwrap();
    assert_eq!(f.revision("lead"), settled);
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_restarted_runtime_follows_a_lane_it_knows_only_from_the_ledger() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "restart", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    // A fresh runtime over the same ledger has tracked nothing in memory.
    let config = storage::StorageConfig {
        db_path: f._dir.path().join("lanes.db"),
        ..Default::default()
    };
    let bus = Arc::new(EventBus::new(4096));
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&config, f.storage.handle()).unwrap());
    f.storage
        .handle()
        .append_lane_report(
            &lane.lane_id,
            1,
            LaneReportInput {
                artifact_revision: None,
                failure_episode: None,
                status: LaneStatus::Waiting,
                summary: "committed before the restart was noticed".into(),
                artifact_refs: vec![],
                needs_human: false,
                question_refs: vec![],
                reason_code: None,
                producer: LaneReportProducer::LaneAgent,
            },
            9,
        )
        .unwrap();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::InProgress));
    restarted.sync_lane_plan(&lane.lane_id);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Blocked));
    let settled = f.revision("lead");
    restarted.sync_lane_plan(&lane.lane_id);
    assert_eq!(
        f.revision("lead"),
        settled,
        "the same state again is no news"
    );
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_lanes_own_delegation_without_a_leaf_changes_no_plan_and_the_lead_plan_stays_hidden() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let secret = f.add_leaf("lead", CANARY);
    let lane = f.open_planned(lead, "layers", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let lead_leaf = f
        .plan("lead")
        .nodes
        .into_iter()
        .find(|node| node.task_id != secret)
        .unwrap()
        .task_id;
    let settled = f.revision("lead");

    // The lane delegates without naming a leaf: neither its own plan nor the lead's moves.
    let lane_settled = f.revision(&lane.thread_id);
    f.runtime
        .send_message(
            lane.root_run_id,
            r#"tool delegate {"target":{"role":"worker"},"prompt":"inner work"}"#.into(),
        )
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let child = f
        .runtime
        .list_agents()
        .into_iter()
        .find(|row| row.parent_run_id == Some(lane.root_run_id))
        .map(|row| row.run_id)
        .expect("the lane delegated");
    f.runtime.wait(child).await.unwrap();
    assert_eq!(f.revision("lead"), settled);
    assert_eq!(f.revision(&lane.thread_id), lane_settled);
    assert!(f.plan(&lane.thread_id).nodes.is_empty());

    // A forged plan edit from the lane names the lead's thread and plan, and changes neither.
    f.runtime
        .send_message(
            lane.root_run_id,
            format!(
                r#"tool plan_update {{"thread_id":"lead","plan_id":"x","expected_revision":{settled},"operations":[{{"op":"update","task":"{secret}","status":"completed"}}]}}"#
            ),
        )
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    assert_eq!(f.revision("lead"), settled);
    assert_eq!(f.leaf_of("lead", &secret), Some(PlanTaskStatus::Pending));

    // Only the lane's public state moves the lead's leaf.
    f.say(&lane, LaneStatus::Ready);
    assert_eq!(f.leaf_of("lead", &lead_leaf), Some(PlanTaskStatus::Blocked));
    assert_eq!(f.leaf_of("lead", &secret), Some(PlanTaskStatus::Pending));

    // The canary never reached anything the lane was given or saw.
    {
        let requests = f.model.requests.lock().unwrap();
        for (run, messages, _) in requests
            .iter()
            .filter(|(run, _, _)| run != &lead.to_string())
        {
            let text = serde_json::to_string(messages).unwrap();
            assert!(!text.contains(CANARY), "the lead's plan reached {run}");
        }
    }
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_stop_of_a_started_lane_interrupts_its_leaf_until_the_user_resumes_it() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "stop", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::InProgress));

    f.runtime
        .stop(lane.root_run_id, crate::StopScope::SelfOnly)
        .unwrap();
    f.runtime.wait(lane.root_run_id).await.unwrap();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Interrupted));
    let settled = f.revision("lead");
    f.runtime.sync_lane_plan(&lane.lane_id);
    assert_eq!(f.revision("lead"), settled, "the same state is no news");

    f.runtime
        .explicitly_resume_lane_delivery(lane.root_run_id)
        .unwrap();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::InProgress));
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_cancel_of_a_started_lane_interrupts_its_leaf_and_a_resume_of_the_same_run_goes_back_to_the_facts()
 {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "cancel", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    let before = f.revision("lead");
    let old_incarnation = f
        .runtime
        .execution_snapshot(lane.root_run_id)
        .unwrap()
        .publication()
        .incarnation();
    f.cancel(lane.root_run_id).await;
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Interrupted));
    assert_eq!(
        f.revision("lead"),
        before + 1,
        "the leaf goes to interrupted once, not through the failure"
    );
    assert!(
        f.plan("lead")
            .nodes
            .iter()
            .all(|node| node.title != "REPORTBODY")
    );
    // The lead is told what it was told before: a harness failure report, not a new kind.
    let report = f
        .storage
        .handle()
        .lane_reports(&lane.lane_id, 0, 10)
        .unwrap()
        .reports;
    let last = report.last().unwrap();
    assert_eq!(
        (last.status, last.producer, last.reason_code.as_deref()),
        (
            LaneStatus::Failed,
            LaneReportProducer::Harness,
            Some("runtime_failed")
        )
    );
    assert_eq!(
        last.summary,
        "Runtime execution or recovery failed; inspect the run diagnostic."
    );

    // A process that starts afterwards reads the same state.
    let config = storage::StorageConfig {
        db_path: f._dir.path().join("lanes.db"),
        ..Default::default()
    };
    let bus = Arc::new(EventBus::new(4096));
    let restarted = AgentRuntime::new(
        bus.clone(),
        Arc::new(tools::ToolExecutor::new(bus)),
        f.model.clone(),
    )
    .with_run_store(crate::RunStore::open(&config, f.storage.handle()).unwrap());
    let settled = f.revision("lead");
    restarted.sync_lane_plan(&lane.lane_id);
    assert_eq!(f.revision("lead"), settled);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Interrupted));
    f.terminal(lane.root_run_id).await;

    // The same lane, the same run ID, a new execution: the cancel of the old one stops
    // counting, and with no new report the lane's current report (the failure) decides.
    f.runtime
        .resume_chat(lane.root_run_id, RunConfig::default())
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    assert_ne!(
        f.runtime
            .execution_snapshot(lane.root_run_id)
            .unwrap()
            .publication()
            .incarnation(),
        old_incarnation,
        "the resumed root is a new execution"
    );
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Blocked));
    f.say(&lane, LaneStatus::Working);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::InProgress));
    // The old execution's late final state, replayed now, cannot take it back.
    f.runtime.sync_lane_plan_of_root(lane.root_run_id);
    f.runtime.sync_lane_plan(&lane.lane_id);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::InProgress));
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_failure_blocks_the_leaf_and_only_the_current_root_can_move_it() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "failure", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    f.runtime
        .record_lane_harness_failure(
            lane.root_run_id,
            "crash",
            "runtime_failed",
            true,
            None,
            None,
        )
        .unwrap();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Blocked));
    // A run that is not the lane's root writes nothing.
    f.runtime
        .record_lane_harness_failure(lead, "not-a-lane", "runtime_failed", true, None, None)
        .unwrap();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Blocked));
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_detach_of_a_closed_lane_interrupts_even_its_completed_leaf() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "closed", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    f.say(&lane, LaneStatus::Ready);
    f.close(lead, &lane);
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Completed));
    f.runtime
        .detach_lane(
            LaneManagementContext::User(LaneHumanContext),
            LaneManagementRequest {
                operation_id: "detach-closed".into(),
                lane_id: lane.lane_id.clone(),
                expected_management_revision: 1,
                action: storage::lane_management::LaneManagementAction::Detach,
            },
        )
        .unwrap();
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Interrupted));
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}

#[tokio::test]
async fn a_full_plan_never_stops_a_lane_and_the_lane_is_untracked() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let operations = (0..storage::conversation_plan::PLAN_MAX_NODES)
        .map(|n| PlanOperation::Add {
            client_ref: format!("n{n}"),
            parent: None,
            position: None,
            title: format!("task {n}"),
            description: None,
            weight: None,
            status: None,
        })
        .collect::<Vec<_>>();
    for chunk in operations.chunks(storage::conversation_plan::PLAN_MAX_OPERATIONS) {
        f.storage
            .handle()
            .update_conversation_plan(PlanUpdate {
                thread_id: "lead".into(),
                expected_revision: f.revision("lead"),
                source_run_id: None,
                operations: chunk.to_vec(),
            })
            .unwrap();
    }
    let settled = f.revision("lead");
    let lane = f.open_planned(lead, "full", brief(), None).unwrap();
    assert!(lane.created);
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    assert_eq!(f.revision("lead"), settled);
    assert_eq!(
        rows(&f, "SELECT COUNT(*) FROM conversation_plan_nodes"),
        storage::conversation_plan::PLAN_MAX_NODES as u64
    );
    assert_eq!(rows(&f, "SELECT COUNT(*) FROM conversation_plan_links"), 0);
    // An untracked lane is a lane like any other: its reports and its cancel change no plan.
    f.say(&lane, LaneStatus::Ready);
    f.cancel(lane.root_run_id).await;
    assert_eq!(f.revision("lead"), settled);
    f.cancel(lead).await;
}

#[tokio::test]
async fn the_leaf_id_a_lane_was_opened_with_never_reaches_the_lane_or_another_lead() {
    use crate::lane_management::LaneAttachGuard;
    use storage::lane_management::LaneManagementAction;
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let mine = f.add_leaf("lead", "mine");
    let lane = f
        .open_planned(lead, "canary", brief(), Some(&mine))
        .unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let other = f
        .runtime
        .delegate_chat(
            "other",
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
    f.phase(other, AgentRunPhase::Waiting).await;
    let sql = rusqlite::Connection::open(f._dir.path().join("lanes.db")).unwrap();
    sql.execute(
        "UPDATE threads SET project_id='same-project' WHERE thread_id IN ('lead','other',?1)",
        [&lane.thread_id],
    )
    .unwrap();
    let request = |operation_id: &str, revision: u64, action| LaneManagementRequest {
        operation_id: operation_id.into(),
        lane_id: lane.lane_id.clone(),
        expected_management_revision: revision,
        action,
    };
    let mut seen = Vec::new();
    for outcome in [
        f.runtime
            .detach_lane(
                LaneManagementContext::User(LaneHumanContext),
                request("detach", 1, LaneManagementAction::Detach),
            )
            .unwrap(),
        f.runtime
            .reattach_lane(
                LaneHumanContext,
                request(
                    "reattach",
                    2,
                    LaneManagementAction::Reattach {
                        lead_thread_id: "other".into(),
                        expected_lead_root_run_id: other.to_string(),
                    },
                ),
                LaneAttachGuard {
                    pinned: false,
                    archived: false,
                },
            )
            .unwrap(),
    ] {
        seen.push(serde_json::to_string(&outcome).unwrap());
    }
    // The new lead dispatches the management tool for real, and replays it.
    let call = format!(
        r#"tool lane_set_policy {{"operation_id":"policy","lane_id":"{}","expected_management_revision":3,"policy":"attached"}}"#,
        lane.lane_id
    );
    f.runtime.send_message(other, call).unwrap();
    f.phase(other, AgentRunPhase::Waiting).await;
    let replay = f
        .runtime
        .set_lane_policy(
            LaneManagementContext::Run(other),
            request(
                "policy",
                3,
                LaneManagementAction::SetPolicy {
                    policy: storage::lane_management::ManagedLanePolicy::Attached,
                },
            ),
        )
        .unwrap();
    seen.push(serde_json::to_string(&replay).unwrap());
    // What the other lead's model was sent, including the result of that tool call.
    for (run, messages, tools) in f.model.requests.lock().unwrap().iter() {
        if run != &lead.to_string() {
            seen.push(serde_json::to_string(&(messages, tools)).unwrap());
        }
    }
    // What the ledger holds about the lane, its receipts and every saved conversation of the
    // other lead and of the lane.
    for query in [
        "SELECT COALESCE(group_concat(request_json || actor_json || result_json), '') FROM lane_management_receipts",
        "SELECT COALESCE(group_concat(brief_json || start_seed || COALESCE(lead_thread_id, '')), '') FROM lanes",
    ] {
        let text: String = sql.query_row(query, [], |row| row.get(0)).unwrap();
        seen.push(text);
    }
    for run in [other, lane.root_run_id] {
        let record = f
            .runtime
            .shared
            .run_store
            .get()
            .unwrap()
            .restore_record(run)
            .unwrap()
            .unwrap();
        seen.push(record.messages_json + &record.config_json);
    }
    assert!(seen.iter().any(|text| text.contains("lane_set_policy")));
    for text in &seen {
        assert!(!text.contains(&mine), "the leaf ID leaked: {text}");
    }
    // The old lead's tracking ended with the detach, and the new lead has no leaf for it.
    assert_eq!(f.leaf_of("lead", &mine), Some(PlanTaskStatus::Interrupted));
    assert_eq!(f.plan("other").nodes.len(), 0);
    assert_eq!(
        f.runtime
            .conversation_plan_summary("other")
            .unwrap()
            .revision,
        0
    );
    f.cancel(lead).await;
    f.cancel(other).await;
    f.cancel(lane.root_run_id).await;
}

fn lane_ids(read: &storage::conversation_plan::PlanTreeWithLinks) -> Vec<(String, String)> {
    let mut lanes: Vec<_> = read
        .links
        .value
        .iter()
        .filter_map(|link| match &link.link {
            storage::conversation_plan::CurrentPlanLink::Lane { lane_id } => {
                Some((link.task_id.clone(), lane_id.clone()))
            }
            storage::conversation_plan::CurrentPlanLink::Delegate { .. } => None,
        })
        .collect();
    lanes.sort();
    lanes
}

fn complete(f: &Fixture, thread: &str, tasks: &[String]) {
    f.storage
        .handle()
        .update_conversation_plan(PlanUpdate {
            thread_id: thread.into(),
            expected_revision: f.revision(thread),
            source_run_id: None,
            operations: tasks
                .iter()
                .map(|task| PlanOperation::Update {
                    task: TaskRef::Id(task.clone()),
                    title: None,
                    description: None,
                    result: None,
                    blocker: None,
                    weight: None,
                    status: Some(PlanTaskStatus::Completed),
                })
                .collect(),
        })
        .unwrap();
}

#[tokio::test]
async fn each_plan_reports_its_own_counts_and_links_and_never_another_threads() {
    use storage::conversation_plan::{
        CurrentPlanLink, PlanLinkBind, PlanLinkKind, PlanLinkSource, PlanLinkTarget,
    };
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lead_done = [
        f.add_leaf("lead", "done one"),
        f.add_leaf("lead", "done two"),
    ];
    complete(&f, "lead", &lead_done);
    let mut lanes = Vec::new();
    for n in 0..4 {
        let lane = f
            .open_planned(lead, &format!("lane-{n}"), brief(), None)
            .unwrap();
        f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
        lanes.push(lane);
    }
    // The lane threads have plans of their own, with counts that differ from the lead's.
    let (x, y) = (lanes[0].thread_id.clone(), lanes[1].thread_id.clone());
    let x_tasks: Vec<_> = (0..3).map(|n| f.add_leaf(&x, &format!("x{n}"))).collect();
    complete(&f, &x, &x_tasks[..1]);
    f.storage
        .handle()
        .bind_conversation_plan_link(PlanLinkBind {
            thread_id: x.clone(),
            source: PlanLinkSource {
                kind: PlanLinkKind::Delegate,
                source_id: "run-of-x".into(),
                parent_run_id: None,
                generation: 0,
            },
            target: PlanLinkTarget::Existing {
                task_id: x_tasks[2].clone(),
            },
            initial_status: PlanTaskStatus::Pending,
            stamp: 0,
        })
        .unwrap();
    let y_tasks: Vec<_> = (0..5).map(|n| f.add_leaf(&y, &format!("y{n}"))).collect();
    complete(&f, &y, &y_tasks[..4]);

    let counts = |read: &storage::conversation_plan::PlanSummaryWithLinks| {
        let lane_links = read
            .links
            .value
            .iter()
            .filter(|l| matches!(l.link, CurrentPlanLink::Lane { .. }))
            .count();
        (
            read.summary.progress.leaf_count,
            read.summary.progress.leaf_counts.completed,
            lane_links,
            read.links.value.len() - lane_links,
        )
    };
    let read = |thread: &str| {
        f.runtime
            .conversation_plan_summary_with_links(thread)
            .unwrap()
    };
    assert_eq!(counts(&read("lead")), (6, 2, 4, 0));
    assert_eq!(counts(&read(&x)), (3, 1, 0, 1));
    assert_eq!(counts(&read(&y)), (5, 4, 0, 0));
    let x_links = read(&x).links.value;
    assert_eq!(x_links[0].task_id, x_tasks[2]);
    assert_eq!(
        x_links[0].link,
        CurrentPlanLink::Delegate {
            run_id: "run-of-x".into()
        }
    );

    let tree = f
        .runtime
        .conversation_plan_tree_with_links("lead", None, None)
        .unwrap();
    let mut expected: Vec<_> = tree
        .page
        .nodes
        .iter()
        .filter(|node| !lead_done.contains(&node.task_id))
        .map(|node| node.task_id.clone())
        .zip(lanes.iter().map(|lane| lane.lane_id.clone()))
        .collect();
    expected.sort();
    assert_eq!(lane_ids(&tree), expected);
    assert_eq!(expected.len(), 4);
    for lane in &lanes {
        f.cancel(lane.root_run_id).await;
    }
    f.cancel(lead).await;
}

#[tokio::test]
async fn a_detached_lane_leaves_the_read_at_once_and_a_reattach_does_not_bring_it_back() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "to-detach", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let links = |f: &Fixture| {
        f.runtime
            .conversation_plan_summary_with_links("lead")
            .unwrap()
            .links
    };
    assert_eq!(links(&f).value.len(), 1);
    let request = |operation_id: &str, revision: u64, action| LaneManagementRequest {
        operation_id: operation_id.into(),
        lane_id: lane.lane_id.clone(),
        expected_management_revision: revision,
        action,
    };
    f.runtime
        .detach_lane(
            LaneManagementContext::User(LaneHumanContext),
            request(
                "detach",
                1,
                storage::lane_management::LaneManagementAction::Detach,
            ),
        )
        .unwrap();
    assert_eq!(links(&f).value, vec![]);

    rusqlite::Connection::open(f._dir.path().join("lanes.db"))
        .unwrap()
        .execute(
            "UPDATE threads SET project_id='same-project' WHERE thread_id IN ('lead', ?1)",
            [&lane.thread_id],
        )
        .unwrap();
    f.runtime
        .reattach_lane(
            LaneHumanContext,
            request(
                "reattach",
                2,
                storage::lane_management::LaneManagementAction::Reattach {
                    lead_thread_id: "lead".into(),
                    expected_lead_root_run_id: lead.to_string(),
                },
            ),
            crate::lane_management::LaneAttachGuard {
                pinned: false,
                archived: false,
            },
        )
        .unwrap();
    assert_eq!(links(&f).value, vec![]);
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
}
