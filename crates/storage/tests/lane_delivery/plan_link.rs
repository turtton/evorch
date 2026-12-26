//! The plan leaf of a lane follows the lane as the ledger holds it. Every state is computed
//! from the ledger inside the writer transaction that writes the leaf, so these tests drive
//! the ledger (reports, closes, management, start) and then ask the writer to sync.
use super::*;
use event_bus::{PlanTaskStatus, lane::LaneCloseKind};
use storage::conversation_plan::{
    LANE_OPENING_RELATION, PlanLinkBind, PlanLinkKind, PlanLinkOutcome, PlanLinkSource,
    PlanLinkTarget, PlanOperation, PlanRejection, PlanUpdate, TaskRef, lane_link_source_id,
    lane_plan_status, lane_plan_terminal,
};
use storage::lane_management::*;

const OWNER: &str = "lead";

fn source() -> String {
    lane_link_source_id("lane-1", LANE_OPENING_RELATION)
}

fn bind(f: &Fixture) -> String {
    let applied = f
        .h()
        .bind_conversation_plan_link(PlanLinkBind {
            thread_id: OWNER.into(),
            source: PlanLinkSource {
                kind: PlanLinkKind::Lane,
                source_id: source(),
                parent_run_id: Some("lead-root".into()),
                generation: LANE_OPENING_RELATION,
            },
            target: PlanLinkTarget::Create {
                title: "the lane".into(),
            },
            initial_status: PlanTaskStatus::Pending,
            stamp: 0,
        })
        .unwrap();
    match applied.link.unwrap() {
        PlanLinkOutcome::Bound { task_id, .. } => task_id,
        other => panic!("{other:?}"),
    }
}

fn leaf(f: &Fixture, task: &str) -> Option<PlanTaskStatus> {
    f.h()
        .conversation_plan_task(OWNER, task)
        .unwrap()
        .node
        .status
}

fn revision(f: &Fixture) -> u64 {
    f.h().conversation_plan_summary(OWNER).unwrap().revision
}

/// Syncs and returns the leaf's state and whether the sync changed the plan.
fn sync(f: &Fixture, task: &str) -> (Option<PlanTaskStatus>, bool) {
    let applied = f.h().sync_lane_plan_link(&source()).unwrap();
    (leaf(f, task), applied.changed)
}

fn link_active(f: &Fixture) -> bool {
    f.h()
        .conversation_plan_links(OWNER)
        .unwrap()
        .iter()
        .any(|link| link.source_id == source() && link.active)
}

fn manage(f: &Fixture, revision: u64, action: LaneManagementAction) {
    f.h()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: format!("plan-manage-{revision}"),
                lane_id: "lane-1".into(),
                expected_management_revision: revision,
                action,
            },
            LaneManagementActor::User,
            Some(LaneAttachGuard {
                pinned: false,
                archived: false,
            }),
            40,
        )
        .unwrap();
}

/// Reports for the lane's current management and brief revision.
fn say(f: &Fixture, status: LaneStatus) {
    let lane = f.db().lane("lane-1").unwrap().unwrap();
    let mut input = report(status);
    if status == LaneStatus::Failed {
        input.failure_episode = Some(format!("episode-{}", lane.latest_report_seq));
    }
    f.h()
        .append_lane_report("lane-1", lane.management_revision, input, 5)
        .unwrap();
}

fn lane_record(f: &Fixture) -> LaneRecord {
    f.db().lane("lane-1").unwrap().unwrap()
}

#[test]
fn the_state_table_follows_the_leads_view_of_the_ledger() {
    use LaneStatus as S;
    use PlanTaskStatus as P;
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let unstarted = lane_record(&f);
    let mut started = unstarted.clone();
    started.generation = 1;
    started.root_run_id = Some("run-1".into());
    let mut blocked_start = unstarted.clone();
    blocked_start.start_blocked_reason = Some(LANE_START_OPERATOR_STOP.into());
    let mut summary = started.clone();
    summary.policy = LanePolicy::Summary;
    let reported = |status: S, lane: &LaneRecord| LaneReport {
        artifact_revision: None,
        failure_episode: None,
        lane_id: lane.lane_id.clone(),
        report_seq: 1,
        status,
        summary: "never copied".into(),
        artifact_refs: vec![],
        needs_human: false,
        question_refs: vec![],
        reason_code: None,
        producer: LaneReportProducer::LaneAgent,
        management_revision: lane.management_revision,
        brief_revision: lane.brief_revision,
        created_at_ns: 1,
    };
    let stale = |lane: &LaneRecord| {
        let mut report = reported(S::Ready, lane);
        report.brief_revision += 1;
        report
    };
    fn plain(
        lane: &LaneRecord,
        report: Option<&LaneReport>,
        close: Option<LaneCloseKind>,
    ) -> PlanTaskStatus {
        lane_plan_status(lane, report, close, false)
    }
    let cases: Vec<(&str, PlanTaskStatus)> = vec![
        ("unstarted", plain(&unstarted, None, None)),
        (
            "operator stop or cancel before the start",
            plain(&blocked_start, None, None),
        ),
        ("started, no report", plain(&started, None, None)),
        (
            "working",
            plain(&started, Some(&reported(S::Working, &started)), None),
        ),
        (
            "waiting",
            plain(&started, Some(&reported(S::Waiting, &started)), None),
        ),
        (
            "blocked",
            plain(&started, Some(&reported(S::Blocked, &started)), None),
        ),
        (
            "ready waits for the lead",
            plain(&started, Some(&reported(S::Ready, &started)), None),
        ),
        (
            "failed",
            plain(&started, Some(&reported(S::Failed, &started)), None),
        ),
        (
            "a report of an older brief is not current",
            plain(&started, Some(&stale(&started)), None),
        ),
        (
            "lead closed",
            plain(
                &started,
                Some(&reported(S::Ready, &started)),
                Some(LaneCloseKind::LeadClosed),
            ),
        ),
        (
            "human closed",
            plain(&started, None, Some(LaneCloseKind::HumanClosed)),
        ),
        (
            "discarded",
            plain(
                &started,
                Some(&reported(S::Ready, &started)),
                Some(LaneCloseKind::Discarded),
            ),
        ),
        (
            "summary: waiting is not shown",
            plain(&summary, Some(&reported(S::Waiting, &summary)), None),
        ),
        (
            "summary: blocked is not shown",
            plain(&summary, Some(&reported(S::Blocked, &summary)), None),
        ),
        (
            "summary: ready is the closing report",
            plain(&summary, Some(&reported(S::Ready, &summary)), None),
        ),
        (
            "summary: failed is the closing report",
            plain(&summary, Some(&reported(S::Failed, &summary)), None),
        ),
        (
            "stopped, no explicit resume since",
            lane_plan_status(&started, Some(&reported(S::Working, &started)), None, true),
        ),
        (
            "a close stands over a stop",
            lane_plan_status(&started, None, Some(LaneCloseKind::LeadClosed), true),
        ),
        (
            "the root ended by a confirmed cancel",
            lane_plan_status(&started, Some(&reported(S::Failed, &started)), None, true),
        ),
        (
            "a close stands over a cancel",
            lane_plan_status(&started, None, Some(LaneCloseKind::HumanClosed), true),
        ),
        (
            "human closed before the start",
            plain(&unstarted, None, Some(LaneCloseKind::HumanClosed)),
        ),
        (
            "discarded before the start",
            plain(&unstarted, None, Some(LaneCloseKind::Discarded)),
        ),
        (
            "closed after a stopped start",
            plain(&blocked_start, None, Some(LaneCloseKind::HumanClosed)),
        ),
    ];
    let expected = [
        P::Pending,
        P::Interrupted,
        P::InProgress,
        P::InProgress,
        P::Blocked,
        P::Blocked,
        P::Blocked,
        P::Blocked,
        P::InProgress,
        P::Completed,
        P::Completed,
        P::Interrupted,
        P::InProgress,
        P::InProgress,
        P::Blocked,
        P::Blocked,
        P::Interrupted,
        P::Completed,
        P::Interrupted,
        P::Completed,
        P::Completed,
        P::Interrupted,
        P::Completed,
    ];
    for ((name, actual), expected) in cases.into_iter().zip(expected) {
        assert_eq!(actual, expected, "{name}");
    }
}

#[test]
fn the_leaf_follows_start_reports_close_and_a_later_report_that_reopens_the_lane() {
    let f = Fixture::new();
    started_without_start(&f);
    let task = bind(&f);
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Pending));
    // Created, not started: the bind's own state stands and a sync changes nothing.
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Pending), false));

    f.h().start_lane_run("lane-1", 0, "run-1", 2).unwrap();
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::InProgress), true));
    let settled = revision(&f);
    // The same state again: no revision, no event.
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::InProgress), false));
    assert_eq!(revision(&f), settled);

    say(&f, LaneStatus::Waiting);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));
    say(&f, LaneStatus::Working);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    say(&f, LaneStatus::Ready);
    // Ready is the lead's to collect: blocked until it closes.
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));

    let closed = f.h().close_lane(close_now(&f)).unwrap();
    assert_eq!(closed.outcome, LaneCloseOutcome::Closed);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Completed));
    // A close that already stands is not news.
    let again = f.h().close_lane(close_now(&f)).unwrap();
    assert_eq!(again.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Completed), false));

    // A later report clears the close: the lane is the lead's to follow again. The leaf was
    // completed by the runtime, not by the model, so the link still holds it.
    say(&f, LaneStatus::Working);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    say(&f, LaneStatus::Failed);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));
}

#[test]
fn a_brief_revision_after_a_close_reopens_the_leaf_from_the_current_facts() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    say(&f, LaneStatus::Ready);
    f.h().close_lane(close_now(&f)).unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Completed));
    let mut brief = lane_record(&f).brief;
    brief.objective = "something else now".into();
    f.h().revise_lane_brief("lane-1", 1, brief, 50).unwrap();
    // The close is gone and the Ready belongs to the old brief: started, nothing current.
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
}

#[test]
fn a_discard_and_a_human_close_follow_their_own_meaning() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    f.h()
        .close_lane(human_close(&f, LaneCloseKind::Discarded))
        .unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Interrupted));
    assert!(link_active(&f), "a discard is not the end of the tracking");
    say(&f, LaneStatus::Working);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    f.h()
        .close_lane(human_close(&f, LaneCloseKind::HumanClosed))
        .unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Completed));
}

#[test]
fn a_stopped_start_is_interrupted_and_a_resumed_one_goes_back_to_pending() {
    let f = Fixture::new();
    started_without_start(&f);
    let task = bind(&f);
    f.h()
        .block_lane_start("lane-1", LANE_START_OPERATOR_STOP, 3)
        .unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Interrupted));
    f.h().resume_lane_start("lane-1", 4).unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Pending));
    f.h()
        .block_lane_start("lane-1", "cancelled: operator stop", 5)
        .unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Interrupted));
}

#[test]
fn the_summary_policy_shows_the_closing_report_only() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    manage(
        &f,
        1,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );
    say(&f, LaneStatus::Waiting);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    say(&f, LaneStatus::Blocked);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::InProgress), false));
    say(&f, LaneStatus::Ready);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));
    // The same link survives a policy change: it is the same lead.
    manage(
        &f,
        2,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Attached,
        },
    );
    assert!(link_active(&f));
}

#[test]
fn a_detach_ends_the_tracking_and_a_reattach_does_not_bring_it_back() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    manage(&f, 1, LaneManagementAction::Detach);
    // Detached and reattached to the same lead before anyone synced: still a new relation.
    f.sql()
        .execute_batch(
            "UPDATE threads SET project_id='same-project' WHERE thread_id IN ('thread-1','lead');",
        )
        .unwrap();
    let mut lead_root = snapshot().record;
    lead_root.run_id = "lead-root".into();
    lead_root.name = "chat:Orchestrator:lead".into();
    f.h().upsert_run_context(&lead_root).unwrap();
    manage(
        &f,
        2,
        LaneManagementAction::Reattach {
            lead_thread_id: "lead".into(),
            expected_lead_root_run_id: "lead-root".into(),
        },
    );
    let applied = f.h().sync_lane_plan_link(&source()).unwrap();
    assert!(applied.changed);
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Interrupted));
    assert!(!link_active(&f));
    // Released stays released: later facts of the lane never move the leaf again.
    say(&f, LaneStatus::Working);
    let settled = revision(&f);
    let applied = f.h().sync_lane_plan_link(&source()).unwrap();
    assert_eq!(applied.link, Some(PlanLinkOutcome::Released));
    assert!(!applied.changed);
    assert_eq!(revision(&f), settled);
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Interrupted));
}

#[test]
fn a_close_then_detach_ends_the_tracking_even_of_finished_work_and_a_reattach_does_not_revive_it() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    say(&f, LaneStatus::Ready);
    f.h().close_lane(close_now(&f)).unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Completed));
    manage(&f, 1, LaneManagementAction::Detach);
    let applied = f.h().sync_lane_plan_link(&source()).unwrap();
    assert!(applied.changed, "the leaf and the link end in one revision");
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Interrupted));
    assert!(!link_active(&f));
    let settled = revision(&f);

    f.sql()
        .execute_batch(
            "UPDATE threads SET project_id='same-project' WHERE thread_id IN ('thread-1','lead');",
        )
        .unwrap();
    let mut lead_root = snapshot().record;
    lead_root.run_id = "lead-root".into();
    lead_root.name = "chat:Orchestrator:lead".into();
    f.h().upsert_run_context(&lead_root).unwrap();
    manage(
        &f,
        2,
        LaneManagementAction::Reattach {
            lead_thread_id: "lead".into(),
            expected_lead_root_run_id: "lead-root".into(),
        },
    );
    let applied = f.h().sync_lane_plan_link(&source()).unwrap();
    assert_eq!(applied.link, Some(PlanLinkOutcome::Released));
    assert_eq!(
        (revision(&f), leaf(&f, &task)),
        (settled, Some(PlanTaskStatus::Interrupted))
    );
    assert!(!link_active(&f));
}

#[test]
fn a_move_to_another_lead_ends_the_old_leads_tracking() {
    let g = Fixture::new();
    started(&g);
    bind_after_start(&g);
    let task = first_task(&g);
    manage(&g, 1, LaneManagementAction::Detach);
    g.sql()
        .execute_batch(
            "UPDATE threads SET project_id='same-project' WHERE thread_id='thread-1';
             INSERT INTO threads(thread_id,project_id,root_run_id,chat_role,archived,created_at_ns,updated_at_ns,source)
             VALUES ('next-lead','same-project','next-root','Orchestrator',0,1,1,'runtime');",
        )
        .unwrap();
    let mut next = snapshot().record;
    next.run_id = "next-root".into();
    next.name = "chat:Orchestrator:next-lead".into();
    g.h().upsert_run_context(&next).unwrap();
    manage(
        &g,
        2,
        LaneManagementAction::Reattach {
            lead_thread_id: "next-lead".into(),
            expected_lead_root_run_id: "next-root".into(),
        },
    );
    let _ = g.h().sync_lane_plan_link(&source()).unwrap();
    assert_eq!(leaf(&g, &task), Some(PlanTaskStatus::Interrupted));
    assert!(!link_active(&g));
}

#[test]
fn a_manual_change_ends_the_tracking_and_a_late_sync_cannot_bring_it_back() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    // Same value: the link stays.
    let current = revision(&f);
    f.h()
        .update_conversation_plan(PlanUpdate {
            thread_id: OWNER.into(),
            expected_revision: current,
            source_run_id: Some("lead-root".into()),
            operations: vec![set(&task, PlanTaskStatus::InProgress)],
        })
        .unwrap();
    assert!(link_active(&f));
    // Another value: the model took the leaf back.
    let current = revision(&f);
    f.h()
        .update_conversation_plan(PlanUpdate {
            thread_id: OWNER.into(),
            expected_revision: current,
            source_run_id: Some("lead-root".into()),
            operations: vec![set(&task, PlanTaskStatus::Pending)],
        })
        .unwrap();
    assert!(!link_active(&f));
    say(&f, LaneStatus::Ready);
    let settled = revision(&f);
    let applied = f.h().sync_lane_plan_link(&source()).unwrap();
    assert_eq!(applied.link, Some(PlanLinkOutcome::Released));
    assert_eq!(revision(&f), settled);
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Pending));
    // The same creation key's bind cannot make it again either.
    let applied = f
        .h()
        .bind_conversation_plan_link(PlanLinkBind {
            thread_id: OWNER.into(),
            source: PlanLinkSource {
                kind: PlanLinkKind::Lane,
                source_id: source(),
                parent_run_id: None,
                generation: LANE_OPENING_RELATION,
            },
            target: PlanLinkTarget::Create {
                title: "again".into(),
            },
            initial_status: PlanTaskStatus::Pending,
            stamp: 0,
        })
        .unwrap();
    assert_eq!(applied.link, Some(PlanLinkOutcome::Released));
    assert_eq!(revision(&f), settled);
}

#[test]
fn a_leaf_check_refuses_what_a_bind_could_not_take() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    let refused = |result: Result<(), StorageError>| match result {
        Err(StorageError::ConversationPlan(reason)) => reason,
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        refused(f.h().check_conversation_plan_link_target(OWNER, &task)),
        PlanRejection::LinkTargetTaken(_)
    ));
    assert!(matches!(
        refused(f.h().check_conversation_plan_link_target(OWNER, "nope")),
        PlanRejection::UnknownTask(_) | PlanRejection::ForeignTask(_)
    ));
    let current = revision(&f);
    let applied = f
        .h()
        .update_conversation_plan(PlanUpdate {
            thread_id: OWNER.into(),
            expected_revision: current,
            source_run_id: None,
            operations: vec![PlanOperation::Add {
                client_ref: "free".into(),
                parent: None,
                position: None,
                title: "free leaf".into(),
                description: None,
                weight: None,
                status: None,
            }],
        })
        .unwrap();
    let free = applied.created[0].1.clone();
    f.h()
        .check_conversation_plan_link_target(OWNER, &free)
        .unwrap();
    assert_eq!(revision(&f), current + 1, "the check changed nothing");
}

fn set(task: &str, status: PlanTaskStatus) -> PlanOperation {
    PlanOperation::Update {
        task: TaskRef::Id(task.to_owned()),
        title: None,
        description: None,
        result: None,
        blocker: None,
        weight: None,
        status: Some(status),
    }
}

/// The lead exists and the lane is created, but not started.
fn started_without_start(f: &Fixture) {
    lead_thread(f);
    f.lane(1, LanePolicy::Attached);
}

/// A leaf bound to a lane that has started already.
fn bind_after_start(f: &Fixture) {
    let _ = bind(f);
}

fn first_task(f: &Fixture) -> String {
    f.h()
        .conversation_plan_tree(OWNER, None, None)
        .unwrap()
        .nodes[0]
        .task_id
        .clone()
}

fn destination(f: &Fixture, root: &str, generation: u64, action: LaneDestinationAction) {
    let epoch = f
        .h()
        .lane_delivery_destination("thread-1".into())
        .unwrap()
        .map_or(0, |destination| destination.epoch);
    f.h()
        .bind_lane_delivery_destination(
            "thread-1".into(),
            epoch,
            LaneDeliveryOwner {
                root_run_id: root.into(),
                generation,
            },
            action,
        )
        .unwrap();
}

#[test]
fn a_stop_of_the_current_root_interrupts_the_leaf_until_an_explicit_resume() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    say(&f, LaneStatus::Working);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    let generation = lane_record(&f).generation;

    // A Stop recorded for another root, or another generation, is an older incarnation's.
    destination(&f, "older-root", generation, LaneDestinationAction::Stop);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::InProgress), false));
    destination(&f, "run-1", generation + 1, LaneDestinationAction::Stop);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::InProgress), false));

    destination(&f, "run-1", generation, LaneDestinationAction::Stop);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Interrupted), true));
    assert!(link_active(&f), "a stop is not the end of the tracking");
    // A bind that does not clear the Stop does not clear the leaf either.
    destination(&f, "run-1", generation, LaneDestinationAction::Bind);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Interrupted), false));

    destination(
        &f,
        "run-1",
        generation,
        LaneDestinationAction::ExplicitUserResume,
    );
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::InProgress), true));
    // The resumed state is the lane's current facts, not an older one.
    say(&f, LaneStatus::Waiting);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));
}

#[test]
fn a_close_stands_over_a_stop() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    say(&f, LaneStatus::Ready);
    f.h().close_lane(close_now(&f)).unwrap();
    destination(
        &f,
        "run-1",
        lane_record(&f).generation,
        LaneDestinationAction::Stop,
    );
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Completed));
}

fn intent(f: &Fixture, incarnation: &str, payload: &str) {
    f.sql()
        .execute(
            "INSERT OR REPLACE INTO resume_intents(run_id, incarnation, payload) VALUES ('run-1', ?1, ?2)",
            [incarnation, payload],
        )
        .unwrap();
}

#[test]
fn a_confirmed_cancel_of_the_current_execution_interrupts_the_leaf_and_a_new_execution_ends_it() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    say(&f, LaneStatus::Failed);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));

    let running = r#"{"active":true,"stop_reason":null}"#;
    let accepted = r#"{"active":true,"stop_reason":"cancelled"}"#;
    let cancelled = r#"{"active":false,"stop_reason":"cancelled"}"#;
    let crashed = r#"{"active":false,"stop_reason":"terminal"}"#;
    intent(&f, "inc-1", running);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Blocked), false));
    intent(&f, "inc-1", accepted);
    assert_eq!(
        sync(&f, &task),
        (Some(PlanTaskStatus::Blocked), false),
        "a cancel that was only accepted changes nothing"
    );
    intent(&f, "inc-1", crashed);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Blocked), false));
    intent(&f, "inc-1", cancelled);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Interrupted), true));
    assert!(link_active(&f), "a cancel does not end the tracking");
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Interrupted), false));

    // The same root run resumed: a new execution writes a new intent. The cancel of the old
    // one does not count any more, and the lane's current facts say what the leaf is.
    intent(&f, "inc-2", running);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::Blocked), true));
    say(&f, LaneStatus::Working);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    // A late write of the old execution's final state is not the new one's.
    intent(&f, "inc-2", running);
    assert_eq!(sync(&f, &task), (Some(PlanTaskStatus::InProgress), false));
}

#[test]
fn a_close_of_a_lane_that_never_started_completes_or_interrupts_the_leaf() {
    for (kind, expected) in [
        (LaneCloseKind::HumanClosed, PlanTaskStatus::Completed),
        (LaneCloseKind::Discarded, PlanTaskStatus::Interrupted),
    ] {
        let f = Fixture::new();
        started_without_start(&f);
        let task = bind(&f);
        f.h().close_lane(human_close(&f, kind)).unwrap();
        assert_eq!(sync(&f, &task).0, Some(expected), "{kind:?}");
    }
}

fn new_lane(n: u32, policy: LanePolicy) -> NewLane {
    NewLane {
        lane_id: format!("lane-{n}"),
        thread_id: format!("thread-{n}"),
        origin_thread_id: OWNER.into(),
        origin_run_id: "lead-root".into(),
        creation_key: format!("open-{n}"),
        brief: LaneBrief {
            verification_requirements: Default::default(),
            objective: "implement".into(),
            inputs: vec![],
            deliverables: vec![],
            acceptance_criteria: vec!["verified".into()],
            constraints: vec![],
            workspace: Default::default(),
            report_policy: policy,
        },
        start_seed: "seed".into(),
        project_id: None,
        project_root: None,
        title: None,
        at_ns: 1,
    }
}

fn link_request(task_id: Option<&str>) -> storage::conversation_plan::LaneLinkRequest {
    storage::conversation_plan::LaneLinkRequest {
        task_id: task_id.map(str::to_owned),
        title: "the lane".into(),
        fallback_title: "lane lane-1".into(),
        parent_run_id: Some("lead-root".into()),
    }
}

fn plan_events(f: &Fixture) -> u64 {
    f.count("conversation_plan_history")
}

fn fill_plan(f: &Fixture) {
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
        let current = revision(f);
        f.h()
            .update_conversation_plan(PlanUpdate {
                thread_id: OWNER.into(),
                expected_revision: current,
                source_run_id: None,
                operations: chunk.to_vec(),
            })
            .unwrap();
    }
}

#[test]
fn a_lane_and_its_leaf_are_created_in_one_transaction_and_a_retry_changes_nothing() {
    let f = Fixture::new();
    lead_thread(&f);
    let linked = f
        .h()
        .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
        .unwrap();
    assert!(linked.creation.created && linked.link_error.is_none());
    let applied = linked.applied.unwrap();
    assert!(applied.changed);
    let Some(PlanLinkOutcome::Bound {
        task_id, created, ..
    }) = applied.link
    else {
        panic!("a new lane gets a new leaf");
    };
    assert!(created);
    assert_eq!(leaf(&f, &task_id), Some(PlanTaskStatus::Pending));
    assert!(link_active(&f));
    assert_eq!((revision(&f), plan_events(&f)), (1, 1));

    let again = f
        .h()
        .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
        .unwrap();
    assert!(!again.creation.created);
    assert!(matches!(
        again.applied.unwrap().link,
        Some(PlanLinkOutcome::AlreadyBound { .. })
    ));
    assert_eq!((revision(&f), plan_events(&f), f.count("lanes")), (1, 1, 1));
}

#[test]
fn a_named_leaf_that_cannot_be_taken_leaves_no_lane_and_no_plan_change() {
    let f = Fixture::new();
    lead_thread(&f);
    for bad in ["no-such-task", "other-plan:t1"] {
        let error = f
            .h()
            .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(Some(bad)))
            .unwrap_err();
        assert!(
            matches!(error, StorageError::ConversationPlan(_)),
            "{error:?}"
        );
        assert_eq!(f.count("lanes"), 0, "{bad}");
        assert_eq!(f.count("threads WHERE thread_id = 'thread-1'"), 0, "{bad}");
        assert_eq!((revision(&f), f.count("conversation_plan_links")), (0, 0));
    }
    // A taken leaf: another source already follows it.
    let mut owned = new_lane(2, LanePolicy::Attached);
    owned.creation_key = "first".into();
    let first = f
        .h()
        .create_lane_with_plan_link(owned, link_request(None))
        .unwrap();
    let Some(PlanLinkOutcome::Bound { task_id, .. }) = first.applied.unwrap().link else {
        panic!("bound");
    };
    let before = (revision(&f), plan_events(&f), f.count("lanes"));
    let error = f
        .h()
        .create_lane_with_plan_link(
            new_lane(3, LanePolicy::Attached),
            link_request(Some(&task_id)),
        )
        .unwrap_err();
    assert!(matches!(error, StorageError::ConversationPlan(_)));
    assert_eq!((revision(&f), plan_events(&f), f.count("lanes")), before);
    // A detached lane has no lead to follow it.
    let error = f
        .h()
        .create_lane_with_plan_link(
            new_lane(4, LanePolicy::Detached),
            link_request(Some(&task_id)),
        )
        .unwrap_err();
    assert!(matches!(error, StorageError::ConversationPlan(_)));
    assert_eq!(f.count("lanes"), before.2);
}

#[test]
fn a_leaf_that_cannot_be_made_does_not_stop_the_lane_and_a_detached_lane_gets_none() {
    let f = Fixture::new();
    lead_thread(&f);
    fill_plan(&f);
    let before = (revision(&f), plan_events(&f));
    let linked = f
        .h()
        .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
        .unwrap();
    assert!(linked.creation.created);
    assert!(matches!(
        linked.link_error,
        Some(StorageError::ConversationPlan(_))
    ));
    assert!(linked.applied.is_none());
    assert_eq!(f.count("lanes"), 1);
    assert_eq!((revision(&f), plan_events(&f)), before);
    assert!(!link_active(&f));

    let detached = f
        .h()
        .create_lane_with_plan_link(new_lane(2, LanePolicy::Detached), link_request(None))
        .unwrap();
    assert!(
        detached.creation.created && detached.applied.is_none() && detached.link_error.is_none()
    );
    assert_eq!((revision(&f), plan_events(&f)), before);
}

#[test]
fn a_retry_never_brings_back_a_link_the_model_released_or_a_detach_ended() {
    let f = Fixture::new();
    lead_thread(&f);
    let linked = f
        .h()
        .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
        .unwrap();
    let Some(PlanLinkOutcome::Bound { task_id, .. }) = linked.applied.unwrap().link else {
        panic!("bound");
    };
    let current = revision(&f);
    f.h()
        .update_conversation_plan(PlanUpdate {
            thread_id: OWNER.into(),
            expected_revision: current,
            source_run_id: None,
            operations: vec![set(&task_id, PlanTaskStatus::Completed)],
        })
        .unwrap();
    assert!(!link_active(&f));
    let settled = (revision(&f), plan_events(&f));
    let again = f
        .h()
        .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
        .unwrap();
    assert!(!again.creation.created);
    assert_eq!(again.applied.unwrap().link, Some(PlanLinkOutcome::Released));
    assert_eq!((revision(&f), plan_events(&f)), settled);

    // A lane that was never followed (the plan was full) and then detached is not followed by
    // a retry either.
    let g = Fixture::new();
    lead_thread(&g);
    fill_plan(&g);
    let _ = g
        .h()
        .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
        .unwrap();
    g.h()
        .update_conversation_plan(PlanUpdate {
            thread_id: OWNER.into(),
            expected_revision: revision(&g),
            source_run_id: None,
            operations: vec![PlanOperation::Remove {
                task: TaskRef::Id(first_task(&g)),
            }],
        })
        .unwrap();
    manage(&g, 1, LaneManagementAction::Detach);
    let settled = (revision(&g), plan_events(&g));
    let again = g
        .h()
        .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
        .unwrap();
    assert!(!again.creation.created && again.applied.is_none() && again.link_error.is_none());
    assert_eq!((revision(&g), plan_events(&g)), settled);
}

#[test]
fn a_stop_before_the_commit_leaves_no_lane_and_no_leaf_and_a_stop_after_it_leaves_both() {
    use storage::plan_write_gate::{PlanWriteGate, PlanWritePoint, PlanWriteResolution};
    for point in [PlanWritePoint::BeforeCommit, PlanWritePoint::AfterCommit] {
        let f = Fixture::new();
        lead_thread(&f);
        let gate = PlanWriteGate::new();
        let handle = f.h();
        handle.install_plan_write_gate(gate.clone()).unwrap();
        gate.arm(point);
        let writer = {
            let handle = handle.clone();
            std::thread::spawn(move || {
                handle.create_lane_with_plan_link(
                    new_lane(1, LanePolicy::Attached),
                    link_request(None),
                )
            })
        };
        assert_eq!(gate.wait_reached(), point);
        let whole = (1, 1, 1, 1);
        let seen = (
            f.count("lanes"),
            f.count("threads WHERE thread_id = 'thread-1'"),
            f.count("conversation_plan_links"),
            plan_events(&f),
        );
        if point == PlanWritePoint::BeforeCommit {
            assert_eq!(seen, (0, 0, 0, 0), "nothing is visible before the commit");
        } else {
            assert_eq!(seen, whole, "everything is there once committed");
        }
        gate.resolve(PlanWriteResolution::Stop);
        assert!(writer.join().unwrap().is_err());

        // No turn, no resend of anything but the same call: it finds or makes the one lane
        // and the one leaf.
        let again = f
            .h()
            .create_lane_with_plan_link(new_lane(1, LanePolicy::Attached), link_request(None))
            .unwrap();
        assert_eq!(
            again.creation.created,
            point == PlanWritePoint::BeforeCommit
        );
        assert!(matches!(
            again.applied.unwrap().link,
            Some(PlanLinkOutcome::Bound { .. } | PlanLinkOutcome::AlreadyBound { .. })
        ));
        assert_eq!(
            (
                f.count("lanes"),
                f.count("conversation_plan_links"),
                plan_events(&f),
                revision(&f)
            ),
            (1, 1, 1, 1)
        );
    }
}

/// The reminder reads whether a lane's work ended from `lane_plan_terminal`; the leaf it reads
/// it for comes from `lane_plan_status`. Over every combination of their shared inputs, an end
/// is never shown as a leaf that is still running or already done, and the states the lead is
/// only to collect or answer (`ready`, `waiting`, `blocked`) are never an end.
#[test]
fn the_terminal_reading_of_a_lane_never_disagrees_with_the_state_table() {
    use LaneStatus as S;
    use PlanTaskStatus as P;
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let unstarted = lane_record(&f);
    let mut started = unstarted.clone();
    started.generation = 1;
    started.root_run_id = Some("run-1".into());
    let mut blocked_start = unstarted.clone();
    blocked_start.start_blocked_reason = Some(LANE_START_OPERATOR_STOP.into());
    let mut summary = started.clone();
    summary.policy = LanePolicy::Summary;
    let lanes = [&unstarted, &blocked_start, &started, &summary];
    let reported = |status: S, lane: &LaneRecord, stale: bool| LaneReport {
        artifact_revision: None,
        failure_episode: None,
        lane_id: lane.lane_id.clone(),
        report_seq: 1,
        status,
        summary: "never copied".into(),
        artifact_refs: vec![],
        needs_human: false,
        question_refs: vec![],
        reason_code: None,
        producer: LaneReportProducer::LaneAgent,
        management_revision: lane.management_revision,
        brief_revision: lane.brief_revision + u64::from(stale),
        created_at_ns: 1,
    };
    let closes = [
        None,
        Some(LaneCloseKind::LeadClosed),
        Some(LaneCloseKind::HumanClosed),
        Some(LaneCloseKind::Discarded),
    ];
    let mut terminal_cases = 0;
    for lane in lanes {
        let mut reports = vec![None];
        for status in [S::Working, S::Waiting, S::Blocked, S::Ready, S::Failed] {
            for stale in [false, true] {
                reports.push(Some(reported(status, lane, stale)));
            }
        }
        for report in &reports {
            for close in closes {
                for root_ended in [false, true] {
                    let leaf = lane_plan_status(lane, report.as_ref(), close, root_ended);
                    let terminal = lane_plan_terminal(lane, report.as_ref(), close, root_ended);
                    let label = format!("{lane:?} {report:?} {close:?} {root_ended}");
                    if terminal {
                        terminal_cases += 1;
                        assert!(matches!(leaf, P::Blocked | P::Interrupted), "{label}");
                    }
                    if matches!(leaf, P::Pending | P::InProgress | P::Completed) {
                        assert!(!terminal, "{label}");
                    }
                    let current = report.as_ref().is_some_and(|report| {
                        report.brief_revision == lane.brief_revision
                            && report.management_revision == lane.management_revision
                    });
                    // Without a close, an unstopped started lane ends only by a current failure.
                    if lane.is_started() && close.is_none() && !root_ended {
                        let failed =
                            current && report.as_ref().is_some_and(|r| r.status == S::Failed);
                        assert_eq!(terminal, failed, "{label}");
                    }
                    if let Some(report) = report
                        && lane.is_started()
                        && close.is_none()
                        && !root_ended
                        && matches!(report.status, S::Waiting | S::Blocked | S::Ready)
                    {
                        assert!(!terminal, "{label}");
                    }
                }
            }
        }
    }
    assert!(terminal_cases > 0);
}

/// What the reminder reads of a lane-followed leaf: an end of the work only for a current
/// failure, never for a report the lead is to collect or answer, and never for a lane that the
/// owner no longer manages under the link's relation.
#[test]
fn the_reminder_reads_a_lane_leaf_as_ended_only_for_a_current_failure() {
    use storage::conversation_plan::PlanLeafFollow;
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    let follow = |f: &Fixture| {
        let read = f
            .h()
            .conversation_plan_reminder_read(OWNER, true)
            .unwrap()
            .open_leaves
            .unwrap();
        assert_eq!(read.len(), 1, "{read:?}");
        assert_eq!(read[0].task_id, task);
        read[0].follow.clone()
    };
    let terminal = |f: &Fixture| matches!(follow(f), PlanLeafFollow::Lane { terminal: true });
    assert!(!terminal(&f), "started, no report");
    for status in [LaneStatus::Waiting, LaneStatus::Blocked, LaneStatus::Ready] {
        say(&f, status);
        assert!(
            !terminal(&f),
            "{status:?} is for the lead to answer or collect"
        );
    }
    say(&f, LaneStatus::Failed);
    assert!(terminal(&f));
    // The leaf the sync shows (blocked) is the same for `ready`; only the reading differs.
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));
    assert!(terminal(&f));
    say(&f, LaneStatus::Working);
    assert!(!terminal(&f));
    // A lane the lead no longer manages is never read as ended: its link is ended by the sync.
    say(&f, LaneStatus::Failed);
    manage(&f, 1, LaneManagementAction::Detach);
    assert!(!terminal(&f), "detached");
}

/// A refusal's notice reads as a current failure until a human continues the chat; then the
/// started lane is in progress again for the leaf and for the reminder, with no report written.
#[test]
fn a_used_up_resume_notice_is_no_failure_for_the_leaf_and_the_reminder() {
    use storage::conversation_plan::PlanLeafFollow;
    let f = Fixture::new();
    let owner = started(&f);
    let mut record = snapshot().record;
    record.run_id = "run-1".into();
    f.h().upsert_run_context(&record).unwrap();
    bind_after_start(&f);
    let task = first_task(&f);
    let terminal = |f: &Fixture| {
        let read = f
            .h()
            .conversation_plan_reminder_read(OWNER, true)
            .unwrap()
            .open_leaves
            .unwrap();
        matches!(read[0].follow, PlanLeafFollow::Lane { terminal: true })
    };
    let notice = activated_notice(&f, &owner);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));
    assert!(terminal(&f));
    continue_chat(&f, &owner);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    assert!(!terminal(&f));
    assert_eq!(lane_record(&f).latest_report_seq, notice.report_seq);
}

#[path = "plan_link_read.rs"]
mod plan_link_read;
