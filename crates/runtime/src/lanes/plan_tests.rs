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
async fn a_retry_finds_the_same_lane_and_leaf_even_after_a_crash_between_the_writes() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "again", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let retry = f.open_planned(lead, "again", brief(), None).unwrap();
    assert_eq!(retry.lane_id, lane.lane_id);
    assert_eq!(f.plan("lead").nodes.len(), 1);

    // The intent is durable but nothing else is: the first attempt stopped before the leaf.
    let run = f.runtime.shared.run_ids.next();
    f.storage
        .handle()
        .create_lane(NewLane {
            lane_id: "crash-lane".into(),
            thread_id: "crash-thread".into(),
            origin_thread_id: "lead".into(),
            origin_run_id: lead.to_string(),
            creation_key: "crash".into(),
            brief: brief(),
            start_seed: serde_json::to_string(&StartSeed {
                run_id: run,
                project_root: None,
                plan: None,
            })
            .unwrap(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
    assert_eq!(f.plan("lead").nodes.len(), 1);
    let healed = f.open_planned(lead, "crash", brief(), None).unwrap();
    assert_eq!(healed.lane_id, "crash-lane");
    f.phase(healed.root_run_id, AgentRunPhase::Waiting).await;
    assert_eq!(f.plan("lead").nodes.len(), 2);
    // And again: the same leaf.
    f.open_planned(lead, "crash", brief(), None).unwrap();
    assert_eq!(f.plan("lead").nodes.len(), 2);
    f.cancel(lead).await;
    f.cancel(lane.root_run_id).await;
    f.cancel(healed.root_run_id).await;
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
async fn a_lanes_own_delegation_changes_only_the_lanes_plan_and_the_lead_plan_stays_hidden() {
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

    // The lane delegates; its own plan gets the leaf, the lead's plan does not move.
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
    assert_eq!(f.plan(&lane.thread_id).nodes.len(), 1);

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
async fn a_cancel_of_a_started_lane_interrupts_its_leaf_and_a_failure_only_blocks_it() {
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let lane = f.open_planned(lead, "cancel", brief(), None).unwrap();
    f.phase(lane.root_run_id, AgentRunPhase::Waiting).await;
    let task = f.plan("lead").nodes[0].task_id.clone();
    f.cancel(lane.root_run_id).await;
    assert_eq!(f.leaf_of("lead", &task), Some(PlanTaskStatus::Interrupted));
    assert!(
        f.plan("lead")
            .nodes
            .iter()
            .all(|node| node.title != "REPORTBODY"),
        "no report text reaches the plan"
    );

    // A root that is not the lane's current one cannot move its leaf.
    let other = f.open_planned(lead, "failure", brief(), None).unwrap();
    f.phase(other.root_run_id, AgentRunPhase::Waiting).await;
    let other_task = f
        .plan("lead")
        .nodes
        .into_iter()
        .find(|node| node.task_id != task)
        .unwrap()
        .task_id;
    f.runtime
        .record_lane_harness_failure(
            lane.root_run_id,
            "late-old-root",
            storage::conversation_plan::LANE_CANCELLED_REASON,
        )
        .unwrap();
    assert_eq!(
        f.leaf_of("lead", &other_task),
        Some(PlanTaskStatus::InProgress)
    );
    f.runtime
        .record_lane_harness_failure(other.root_run_id, "crash", "runtime_failed")
        .unwrap();
    assert_eq!(
        f.leaf_of("lead", &other_task),
        Some(PlanTaskStatus::Blocked)
    );
    f.cancel(lead).await;
    f.cancel(other.root_run_id).await;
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

fn seeded_intent(f: &Fixture, lead: RunId, key: &str, plan: Option<super::PlanIntent>) -> String {
    let run = f.runtime.shared.run_ids.next();
    let lane = f
        .storage
        .handle()
        .create_lane(NewLane {
            lane_id: format!("seeded-{key}"),
            thread_id: format!("seeded-thread-{key}"),
            origin_thread_id: "lead".into(),
            origin_run_id: lead.to_string(),
            creation_key: key.into(),
            brief: brief(),
            start_seed: serde_json::to_string(&StartSeed {
                run_id: run,
                project_root: None,
                plan,
            })
            .unwrap(),
            project_id: None,
            project_root: None,
            title: None,
            at_ns: 1,
        })
        .unwrap();
    lane.lane.lane_id
}

#[tokio::test]
async fn a_lane_recovered_from_its_intent_gets_the_leaf_the_call_asked_for_at_the_leads_next_turn()
{
    let mut f = Fixture::new();
    let lead = f.lead().await;
    let mine = f.add_leaf("lead", "my own leaf");
    let named = seeded_intent(
        &f,
        lead,
        "named",
        Some(super::PlanIntent {
            task_id: Some(mine.clone()),
        }),
    );
    let auto = seeded_intent(&f, lead, "auto", Some(super::PlanIntent { task_id: None }));
    // An intent from before plan intents were stored has no leaf to make.
    let old = seeded_intent(&f, lead, "old", None);
    let settled = f.revision("lead");

    f.runtime
        .send_message(lead, "a later turn of the lead".into())
        .unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;

    let nodes = f.plan("lead").nodes;
    assert_eq!(
        nodes.len(),
        2,
        "the named leaf and one made for the other intent"
    );
    assert_eq!(f.leaf_of("lead", &mine), Some(PlanTaskStatus::Pending));
    assert!(
        nodes
            .iter()
            .any(|node| node.title == "an independent deliverable")
    );
    let links = f.storage.handle().conversation_plan_links("lead").unwrap();
    let followed = |lane: &str| {
        links
            .iter()
            .any(|link| link.source_id == format!("{lane}:1"))
    };
    assert!(followed(&named) && followed(&auto) && !followed(&old));
    // Healed once: another turn changes nothing.
    let healed = f.revision("lead");
    assert!(healed > settled);
    f.runtime.send_message(lead, "and another".into()).unwrap();
    f.phase(lead, AgentRunPhase::Waiting).await;
    assert_eq!(f.revision("lead"), healed);
    f.cancel(lead).await;
}
