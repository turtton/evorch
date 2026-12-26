//! A waiting report that only points at questions the lead already has notices for queues no
//! milestone. The report is always stored; anything that cannot be proven notifies.
use super::*;
use management::manage;
use storage::lane_management::*;

fn requester(n: u32) -> QuestionRequester {
    QuestionRequester {
        run_id: format!("run-{n}"),
        root_run_id: format!("run-{n}"),
        thread_id: format!("thread-{n}"),
    }
}
/// One `ask_user` call of `count` questions of lane `n`, addressed to its lead.
fn ask(f: &Fixture, n: u32, nonce: &str, count: u32) -> Vec<UserQuestion> {
    let questions = group(n, nonce, count);
    f.h()
        .create_lane_questions(
            format!("lane-{n}"),
            questions.clone(),
            requester(n),
            LaneDeliveryBinding::Bound,
            2,
        )
        .unwrap();
    questions
}
/// The lead exists, lane 1 reports to it, and it has been asked two questions at once.
fn asked(policy: LanePolicy) -> (Fixture, Vec<UserQuestion>) {
    let f = Fixture::new();
    lead_thread(&f);
    f.lane(1, policy);
    let questions = ask(&f, 1, "w", 2);
    (f, questions)
}
fn group_ref() -> String {
    UserQuestion::group_id_for("w")
}
fn waiting(refs: &[String]) -> LaneReportInput {
    LaneReportInput {
        question_refs: refs.to_vec(),
        needs_human: true,
        artifact_revision: None,
        ..report(LaneStatus::Waiting)
    }
}
fn append(f: &Fixture, management_revision: u64, input: LaneReportInput) -> u64 {
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), management_revision, input, 5)
        .unwrap()
        .report
        .report_seq
}
fn milestones(f: &Fixture) -> u64 {
    f.sql()
        .query_row(
            "SELECT COUNT(*) FROM lane_notifications WHERE event_kind='milestone'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}
/// Fixture-only state change of one question's notice.
fn change_notice(f: &Fixture, question: &UserQuestion, set: &str) {
    let changed = f
        .sql()
        .execute(
            &format!(
                "UPDATE lane_notifications SET {set} WHERE event_kind='question' AND json_extract(payload,'$.kind.question_id')=?1"
            ),
            [&question.id],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn a_waiting_report_naming_notified_questions_is_stored_without_a_milestone() {
    let ids = |q: &[UserQuestion]| [vec![group_ref()], vec![q[0].id.clone()]];
    for case in 0..2 {
        let (f, questions) = asked(LanePolicy::Attached);
        let refs = ids(&questions)[case].clone();
        let reports = f.count("lane_reports");
        let notices = f.count("lane_notifications");

        append(&f, 1, waiting(&refs));

        assert_eq!(milestones(&f), 0, "{refs:?}");
        assert_eq!(f.count("lane_notifications"), notices);
        assert_eq!(f.count("lane_reports"), reports + 1);
        let listed = f
            .h()
            .lane_list(LaneListRequest {
                lead_thread_id: "lead".into(),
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
}

#[test]
fn every_named_question_must_still_be_the_leads() {
    let f = Fixture::new();
    lead_thread(&f);
    f.lane(1, LanePolicy::Attached);
    for q in 0..3 {
        f.create(1, q, LaneDeliveryBinding::Bound);
    }
    f.h()
        .mutate_lane_question(mutation(1, LaneQuestionAction::RouteToUser))
        .unwrap();
    let id = |q| question(1, q).id;

    append(&f, 1, waiting(&[id(0), id(2)]));
    assert_eq!(milestones(&f), 0);
    append(&f, 1, waiting(&[id(0), id(1)]));
    assert_eq!(milestones(&f), 1);
}

#[test]
fn an_acknowledged_notice_of_an_earlier_management_revision_does_not_cover() {
    for (case, expected) in [(0, 1), (1, 0), (2, 1)] {
        let (f, questions) = asked(LanePolicy::Attached);
        legacy_rows(&f, &questions);
        change_notice(&f, &questions[0], "state='acked'");
        // The policy round trip restamps the pending notice only.
        for (revision, policy) in [
            (1, ManagedLanePolicy::Summary),
            (2, ManagedLanePolicy::Attached),
        ] {
            manage(&f, revision, LaneManagementAction::SetPolicy { policy });
        }
        let refs = [
            questions[0].id.clone(),
            questions[1].id.clone(),
            group_ref(),
        ];

        append(&f, 3, waiting(std::slice::from_ref(&refs[case])));

        assert_eq!(milestones(&f), expected, "case {case}");
    }
}

#[test]
fn a_notice_acknowledged_at_the_current_revision_covers() {
    let (f, _) = asked(LanePolicy::Attached);
    let batch = claim(&f.h(), 10);
    f.h()
        .accept_lane_delivery(batch.clone(), snapshot(), 11)
        .unwrap();
    f.h().ack_lane_delivery(batch, 12).unwrap();

    append(&f, 1, waiting(&[group_ref()]));

    assert_eq!(milestones(&f), 0);
}

#[test]
fn a_question_that_left_the_lead_or_was_answered_notifies() {
    for answered in [false, true] {
        let f = Fixture::new();
        lead_thread(&f);
        f.lane(1, LanePolicy::Attached);
        f.create(1, 0, LaneDeliveryBinding::Bound);
        let action = if answered {
            LaneQuestionAction::Answer {
                text: "go".into(),
                origin: AnswerOrigin::LaneLead {
                    thread_id: "lead".into(),
                    run_id: "lead-root".into(),
                },
            }
        } else {
            LaneQuestionAction::RouteToUser
        };
        f.h().mutate_lane_question(mutation(0, action)).unwrap();

        append(&f, 1, waiting(&[question(1, 0).id]));

        assert_eq!(milestones(&f), 1, "answered: {answered}");
    }
}

#[test]
fn a_new_lead_after_a_reattach_is_notified() {
    let (f, _) = asked(LanePolicy::Attached);
    // A reattach requires the lane and its new lead to be threads of one project.
    let thread = |id: &str, root: Option<&str>| storage::threads::ThreadUpsert {
        thread_id: id.into(),
        root_run_id: root.map(Into::into),
        chat_role: Some("Orchestrator".into()),
        project_id: Some("project".into()),
        ..Default::default()
    };
    f.h()
        .upsert_threads_host(&[
            thread("thread-1", None),
            thread("lead2", Some("lead2-root")),
        ])
        .unwrap();
    let mut root = snapshot().record;
    root.run_id = "lead2-root".into();
    root.name = "chat:Orchestrator:lead2".into();
    f.h().upsert_run_context(&root).unwrap();
    manage(&f, 1, LaneManagementAction::Detach);
    f.h()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: "reattach".into(),
                lane_id: "lane-1".into(),
                expected_management_revision: 2,
                action: LaneManagementAction::Reattach {
                    lead_thread_id: "lead2".into(),
                    expected_lead_root_run_id: "lead2-root".into(),
                },
            },
            LaneManagementActor::User,
            Some(LaneAttachGuard {
                pinned: false,
                archived: false,
            }),
            41,
        )
        .unwrap();

    append(&f, 3, waiting(&[group_ref()]));

    assert_eq!(milestones(&f), 1);
}

#[test]
fn a_notice_that_no_longer_stands_for_the_question_does_not_cover() {
    for set in [
        "state='obsolete'",
        "payload=json_set(payload,'$.management_revision',9)",
    ] {
        let (f, questions) = asked(LanePolicy::Attached);
        change_notice(&f, &questions[0], set);

        append(&f, 1, waiting(&[questions[0].id.clone()]));

        assert_eq!(milestones(&f), 1, "{set}");
    }
}

#[test]
fn a_suppressed_report_leaves_the_pending_milestone_as_it_was() {
    let (f, _) = asked(LanePolicy::Attached);
    let seq = append(&f, 1, report(LaneStatus::Working));
    let outbox = |f: &Fixture| -> (Vec<(String, String, String)>, u64) {
        let conn = f.sql();
        let rows = conn
            .prepare("SELECT notification_id,state,payload FROM lane_notifications ORDER BY notification_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        (rows, f.count("lane_delivery_keys"))
    };
    let before = outbox(&f);

    append(&f, 1, waiting(&[group_ref()]));

    assert_eq!(outbox(&f), before);
    let reported: Vec<u64> = before
        .0
        .iter()
        .filter_map(|(.., payload)| {
            let notice: LaneNotification = serde_json::from_str(payload).unwrap();
            notice.report_seq
        })
        .collect();
    assert_eq!(reported, [seq]);
}

#[test]
fn a_report_that_says_more_than_its_notified_questions_still_notifies() {
    type Change = fn(&mut LaneReportInput);
    let cases: [(&str, Change); 7] = [
        ("no refs", |r| r.question_refs.clear()),
        ("artifact refs", |r| {
            r.artifact_refs = vec![LaneArtifactRef::Path { path: "out".into() }]
        }),
        ("revision", |r| {
            r.artifact_revision = Some(ArtifactRevision::CommitSha("b".repeat(40)))
        }),
        ("working", |r| r.status = LaneStatus::Working),
        ("blocked", |r| r.status = LaneStatus::Blocked),
        ("unknown ref", |r| {
            r.question_refs.push("qgroup-missing".into())
        }),
        ("another lane's question", |r| {
            r.question_refs.push(question(2, 0).id)
        }),
    ];
    for (name, change) in cases {
        let (f, _) = asked(LanePolicy::Attached);
        f.lane(2, LanePolicy::Attached);
        f.create(2, 0, LaneDeliveryBinding::Bound);
        let mut input = waiting(&[group_ref()]);
        change(&mut input);

        append(&f, 1, input);

        assert_eq!(milestones(&f), 1, "{name}");
    }
}

#[test]
fn a_summary_lane_queues_no_milestone_for_either_waiting_report() {
    let (f, _) = asked(LanePolicy::Summary);
    append(&f, 1, waiting(&[group_ref()]));
    append(&f, 1, waiting(&["qgroup-missing".into()]));
    assert_eq!(milestones(&f), 0);
}

/// Claims for the lead and acknowledges the batch: the kinds that were claimed.
fn claim_and_ack(f: &Fixture) -> Vec<&'static str> {
    let batch = claim(&f.h(), 10);
    let mut claimed: Vec<_> = batch
        .notifications
        .iter()
        .map(|n| match n.kind {
            LaneNotificationKind::Milestone => "milestone",
            LaneNotificationKind::Ready { .. } => "ready",
            LaneNotificationKind::Question { .. } => "question",
            _ => "other",
        })
        .collect();
    claimed.sort_unstable();
    f.h()
        .accept_lane_delivery(batch.clone(), snapshot(), 11)
        .unwrap();
    f.h().ack_lane_delivery(batch, 12).unwrap();
    claimed
}
fn notice_states(f: &Fixture) -> Vec<(String, String)> {
    f.sql()
        .prepare("SELECT event_kind,state FROM lane_notifications ORDER BY event_kind,state")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
fn pairs(states: &[(&str, &str)]) -> Vec<(String, String)> {
    states
        .iter()
        .map(|&(kind, state)| (kind.into(), state.into()))
        .collect()
}
/// Lane 1 has asked three questions; lane 2's report waits in the same outbox.
fn asked_beside_a_ready_lane() -> (Fixture, Vec<UserQuestion>) {
    let f = Fixture::new();
    lead_thread(&f);
    f.lane(1, LanePolicy::Attached);
    f.lane(2, LanePolicy::Attached);
    let questions = ask(&f, 1, "w", 3);
    f.h()
        .append_lane_report_with_delivery("lane-2".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    (f, questions)
}
const UNDECODABLE: &str = "payload=json_remove(payload,'$.kind.routing_revision')";

#[test]
fn the_groups_notice_covers_every_member() {
    let (f, questions) = asked_beside_a_ready_lane();
    let notices = f.count("lane_notifications");
    assert_eq!(notices, 2);

    append(&f, 1, waiting(&[questions[2].id.clone()]));
    append(&f, 1, waiting(&[group_ref()]));

    assert_eq!(f.count("lane_notifications"), notices);
}

#[test]
fn rows_written_per_member_cover_only_by_their_own_row() {
    let (f, questions) = asked(LanePolicy::Attached);
    legacy_rows(&f, &questions);
    append(&f, 1, waiting(&[questions[1].id.clone()]));
    append(&f, 1, waiting(&[group_ref()]));
    assert_eq!(milestones(&f), 0);

    // The first row was read, but it never presented the group: slot 1, whose own row
    // cannot cover it, is not covered by it either.
    let f = Fixture::new();
    lead_thread(&f);
    f.lane(1, LanePolicy::Attached);
    let questions = ask(&f, 1, "w", 3);
    legacy_rows(&f, &questions);
    change_notice(&f, &questions[0], "state='acked'");
    change_notice(&f, &questions[1], "state='obsolete'");

    append(&f, 1, waiting(&[questions[1].id.clone()]));

    assert_eq!(milestones(&f), 1);
}

#[test]
fn a_group_too_large_to_present_is_covered_only_by_its_named_member() {
    for (named, expected) in [(1, 1), (0, 0)] {
        let f = Fixture::new();
        lead_thread(&f);
        f.lane(1, LanePolicy::Attached);
        // Five such headings put even the summary over the limit.
        let questions = ask(&f, 1, "w", 5);
        oversize_headings(&f, &group_ref());

        append(&f, 1, waiting(&[questions[named].id.clone()]));

        assert_eq!(milestones(&f), expected, "slot {named}");
    }
}

#[test]
fn an_undeliverable_group_notice_covers_no_member() {
    for named in 0..3 {
        let (f, questions) = asked_beside_a_ready_lane();
        change_notice(&f, &questions[0], UNDECODABLE);
        let refs = [
            questions[0].id.clone(),
            questions[2].id.clone(),
            group_ref(),
        ];

        append(&f, 1, waiting(std::slice::from_ref(&refs[named])));

        assert_eq!(milestones(&f), 1, "case {named}");
        assert_eq!(claim_and_ack(&f), ["milestone", "ready"]);
        assert_eq!(
            notice_states(&f),
            pairs(&[
                ("milestone", "acked"),
                ("question", "obsolete"),
                ("ready", "acked")
            ])
        );
    }
}

#[test]
fn an_undeliverable_row_of_one_member_is_not_covered_by_the_read_first_row() {
    let (f, questions) = asked_beside_a_ready_lane();
    legacy_rows(&f, &questions);
    change_notice(&f, &questions[0], "state='acked'");
    change_notice(&f, &questions[1], UNDECODABLE);

    append(&f, 1, waiting(&[questions[1].id.clone()]));

    assert_eq!(milestones(&f), 1);
    assert_eq!(claim_and_ack(&f), ["milestone", "question", "ready"]);
    assert_eq!(
        notice_states(&f),
        pairs(&[
            ("milestone", "acked"),
            ("question", "acked"),
            ("question", "acked"),
            ("question", "obsolete"),
            ("ready", "acked")
        ])
    );
}

#[test]
fn an_undeliverable_pending_notice_does_not_cover() {
    let f = Fixture::new();
    lead_thread(&f);
    f.lane(1, LanePolicy::Attached);
    f.lane(2, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    f.h()
        .append_lane_report_with_delivery("lane-2".into(), 1, report(LaneStatus::Ready), 3)
        .unwrap();
    // As written by another build: the pending notice no longer decodes.
    let q = question(1, 0);
    change_notice(
        &f,
        &q,
        "payload=json_remove(payload,'$.kind.routing_revision')",
    );

    append(&f, 1, waiting(std::slice::from_ref(&q.id)));
    assert_eq!(milestones(&f), 1);

    // The claim sets the damaged notice aside and delivers the rest.
    let batch = claim(&f.h(), 10);
    let mut claimed: Vec<_> = batch
        .notifications
        .iter()
        .map(|n| match n.kind {
            LaneNotificationKind::Milestone => "milestone",
            LaneNotificationKind::Ready { .. } => "ready",
            _ => "other",
        })
        .collect();
    claimed.sort_unstable();
    assert_eq!(claimed, ["milestone", "ready"]);
    f.h()
        .accept_lane_delivery(batch.clone(), snapshot(), 11)
        .unwrap();
    f.h().ack_lane_delivery(batch, 12).unwrap();
    let states: Vec<(String, String)> = f
        .sql()
        .prepare("SELECT event_kind,state FROM lane_notifications ORDER BY event_kind")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        states,
        [
            ("milestone", "acked"),
            ("question", "obsolete"),
            ("ready", "acked")
        ]
        .map(|(kind, state)| (kind.into(), state.into()))
    );

    // An intact notice still covers: the earlier milestone is read, so another would be new.
    f.create(1, 1, LaneDeliveryBinding::Bound);
    append(&f, 1, waiting(&[question(1, 1).id]));
    assert_eq!(milestones(&f), 1);
}
