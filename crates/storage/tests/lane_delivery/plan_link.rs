//! The plan leaf of a lane follows the lane as the ledger holds it. Every state is computed
//! from the ledger inside the writer transaction that writes the leaf, so these tests drive
//! the ledger (reports, closes, management, start) and then ask the writer to sync.
use super::*;
use event_bus::{PlanTaskStatus, lane::LaneCloseKind};
use storage::conversation_plan::{
    LANE_CANCELLED_REASON, LANE_OPENING_RELATION, PlanLinkBind, PlanLinkKind, PlanLinkOutcome,
    PlanLinkSource, PlanLinkTarget, PlanOperation, PlanRejection, PlanUpdate, TaskRef,
    lane_link_source_id, lane_plan_status,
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
    let cancelled = |lane: &LaneRecord| LaneReport {
        producer: LaneReportProducer::Harness,
        reason_code: Some(LANE_CANCELLED_REASON.into()),
        ..reported(S::Failed, lane)
    };
    let crashed = |lane: &LaneRecord| LaneReport {
        producer: LaneReportProducer::Harness,
        reason_code: Some("runtime_failed".into()),
        ..reported(S::Failed, lane)
    };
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
            "cancelled root",
            plain(&started, Some(&cancelled(&started)), None),
        ),
        (
            "cancelled root of the summary policy",
            plain(&summary, Some(&cancelled(&summary)), None),
        ),
        (
            "a crashed root is a failure, not a cancel",
            plain(&started, Some(&crashed(&started)), None),
        ),
        (
            "a cancel of an older brief is not current",
            plain(
                &started,
                Some(&{
                    let mut report = cancelled(&started);
                    report.brief_revision += 1;
                    report
                }),
                None,
            ),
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
        P::Interrupted,
        P::Blocked,
        P::InProgress,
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

fn harness_report(f: &Fixture, reason: &str) {
    let lane = lane_record(f);
    let mut input = report(LaneStatus::Failed);
    input.producer = LaneReportProducer::Harness;
    input.reason_code = Some(reason.into());
    input.failure_episode = Some(format!("harness:run-1:{}:{reason}", lane.generation));
    f.h()
        .append_lane_report("lane-1", lane.management_revision, input, 6)
        .unwrap();
}

#[test]
fn a_cancelled_root_interrupts_the_leaf_but_a_crash_only_blocks_it_and_a_later_report_wins() {
    let f = Fixture::new();
    started(&f);
    bind_after_start(&f);
    let task = first_task(&f);
    harness_report(&f, "runtime_failed");
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Blocked));
    harness_report(&f, LANE_CANCELLED_REASON);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::Interrupted));
    assert!(link_active(&f));
    // An older incarnation's cancel is older than what the lane said since.
    say(&f, LaneStatus::Working);
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
    // And a cancel of a brief the lead has replaced is not current.
    harness_report(&f, LANE_CANCELLED_REASON);
    let mut brief = lane_record(&f).brief;
    brief.objective = "something else now".into();
    f.h().revise_lane_brief("lane-1", 1, brief, 50).unwrap();
    assert_eq!(sync(&f, &task).0, Some(PlanTaskStatus::InProgress));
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
