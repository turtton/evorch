//! A person moves a managed lane to another lead (Move), or gives a detached lane a lead
//! again (Reattach): the strict operations, which hand every record of the lane to the new
//! lead or change nothing at all.
use super::*;
use crate::question_refs::{AskExtras, AskRef, QuestionRefOrigin};
use event_bus::lane::{QuestionResponder, QuestionRouting};
use event_bus::{AnswerOrigin, QuestionPrompt, UserQuestion};

fn fence(live: bool) -> LaneMoveFence {
    LaneMoveFence {
        old_lead_thread_id: "lead".into(),
        old_lead_root_run_id: Some("lead-root".into()),
        lead_live: live,
    }
}
fn unreadable_error() -> StorageError {
    err(LaneManagementError::LaneRecordsUnreadable)
}

impl Fixture {
    fn move_request(
        &self,
        id: &str,
        revision: u64,
        target: &str,
        confirmed: Option<&str>,
    ) -> LaneManagementRequest {
        self.request(
            id,
            revision,
            LaneManagementAction::Move {
                lead_thread_id: target.into(),
                expected_lead_root_run_id: format!("{target}-root"),
                confirmed_live_lead: confirmed.map(Into::into),
            },
        )
    }
    fn try_move(
        &self,
        id: &str,
        revision: u64,
        target: &str,
        confirmed: Option<&str>,
        live: bool,
    ) -> Result<LaneManagementResult, StorageError> {
        apply_move(
            self.c(),
            &self.move_request(id, revision, target, confirmed),
            &LaneManagementActor::User,
            None,
            &fence(live),
            10,
        )
    }
    fn mv(&self, id: &str, revision: u64, target: &str) -> LaneManagementResult {
        self.try_move(id, revision, target, None, false).unwrap()
    }
    fn try_reattach(&self, id: &str, revision: u64) -> Result<LaneManagementResult, StorageError> {
        apply(
            self.c(),
            &self.request(
                id,
                revision,
                LaneManagementAction::Reattach {
                    lead_thread_id: "target".into(),
                    expected_lead_root_run_id: "target-root".into(),
                },
            ),
            &LaneManagementActor::User,
            Some(LaneAttachGuard {
                pinned: false,
                archived: false,
            }),
            10,
        )
    }
    /// Asserts that a refused strict operation changed nothing.
    fn refused(&self, expected: StorageError, run: impl FnOnce(&Self) -> StorageError) {
        let before = self.dump();
        assert_eq!(run(self), expected);
        assert_eq!(self.dump(), before, "a refused operation changed something");
    }
    fn report(&self, status: LaneStatus, summary: &str, needs_human: bool) {
        let revision = lane(self.c(), "lane").unwrap().management_revision;
        crate::repo::lane_delivery::append_report(
            self.c(),
            "lane",
            revision,
            LaneReportInput {
                status,
                summary: summary.into(),
                artifact_refs: vec![],
                needs_human,
                question_refs: vec![],
                reason_code: None,
                producer: LaneReportProducer::LaneAgent,
                artifact_revision: None,
                failure_episode: None,
            },
            3,
        )
        .unwrap();
    }
    pub(super) fn state(&self, id: &str) -> String {
        self.c()
            .query_row(
                "SELECT state FROM lane_notifications WHERE notification_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn notices(&self, destination: &str, kind: &str) -> Vec<LaneNotification> {
        let mut s = self
            .c()
            .prepare("SELECT payload FROM lane_notifications WHERE destination_thread_id=?1 AND event_kind=?2 AND state='pending' ORDER BY notification_id")
            .unwrap();
        s.query_map(params![destination, kind], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|p| parse(&p.unwrap()).unwrap())
            .collect()
    }
    fn route(&self, id: &str) -> QuestionRouting {
        crate::repo::lane_delivery::routing(self.c(), id)
            .unwrap()
            .unwrap()
    }
    /// A receipt the host committed for this notice, as the claim's ACK repair expects it.
    pub(super) fn receipt(&self, notification_id: &str, provenance: &str) {
        self.c()
            .execute(
                "INSERT INTO host_input_receipts(prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns,provenance_json) VALUES (?1,'lead-root','lead-root','x','delivered',1,1,?2)",
                params![format!("lane-notification:{notification_id}"), provenance],
            )
            .unwrap();
        self.c()
            .execute(
                "UPDATE lane_notifications SET receipt_prompt_id=?2 WHERE notification_id=?1",
                params![
                    notification_id,
                    format!("lane-notification:{notification_id}")
                ],
            )
            .unwrap();
    }
    pub(super) fn good_provenance(notification_id: &str, destination: &str) -> String {
        format!(
            r#"{{"kind":"lane_notification","notification_id":"{notification_id}","destination_thread_id":"{destination}"}}"#
        )
    }
}

// Given: a managed Attached lane led by "lead"
// When: a person moves it to "target"
// Then: the lead changes, the policy stays, the topology advances and the receipt replays
#[test]
fn a_move_changes_the_lead_and_keeps_the_policy() {
    for policy in [LanePolicy::Attached, LanePolicy::Summary] {
        let f = Fixture::new(policy);
        let moved = f.mv("move", 1, "target");
        assert_eq!(moved.lane.lead_thread_id.as_deref(), Some("target"));
        assert_eq!(moved.lane.policy, policy);
        assert_eq!(moved.lane.management_revision, 2);
        assert!(moved.changed && !moved.replayed);
        assert_eq!(moved.family_topology_revision, 1);
        let replay = f.mv("move", 1, "target");
        assert!(replay.replayed);
        assert_eq!(replay.lane, moved.lane);
    }
}

// Given: lanes detached from Attached, from Summary and with no remembered policy
// When: each is reattached
// Then: the policy it had comes back; an unknown one comes back as Summary
#[test]
fn a_reattach_restores_the_policy_the_lane_had_before_it_was_detached() {
    for (before, after) in [
        (LanePolicy::Attached, LanePolicy::Attached),
        (LanePolicy::Summary, LanePolicy::Summary),
    ] {
        let f = Fixture::new(before);
        f.apply("detach", 1, LaneManagementAction::Detach);
        assert_eq!(f.try_reattach("attach", 2).unwrap().lane.policy, after);
    }
    let f = Fixture::new(LanePolicy::Attached);
    f.apply("detach", 1, LaneManagementAction::Detach);
    f.c()
        .execute("UPDATE lanes SET detached_from_policy=NULL", [])
        .unwrap();
    assert_eq!(
        f.try_reattach("attach", 2).unwrap().lane.policy,
        LanePolicy::Summary
    );
    // A move does not clear what a later detach remembers.
    let f = Fixture::new(LanePolicy::Attached);
    f.mv("move", 1, "target");
    f.apply("detach", 2, LaneManagementAction::Detach);
    let remembered: Option<String> = f
        .c()
        .query_row("SELECT detached_from_policy FROM lanes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remembered.as_deref(), Some("attached"));
    assert!(
        f.c()
            .execute("UPDATE lanes SET detached_from_policy='detached'", [])
            .is_err()
    );
}

// Given: a lane with a question for its lead, one for the user, and a lead notice
// When: the lane moves to "target" and, separately, is detached and reattached
// Then: the lead's question is the new lead's (routing +1, one notice), the user's stays the
//       user's and can still be answered by a person, and the old lead cannot answer
#[test]
fn a_move_hands_the_leads_questions_to_the_new_lead_and_keeps_the_users() {
    let f = Fixture::new(LanePolicy::Attached);
    let lead_question = f.question();
    let user_question = {
        let q = UserQuestion::new_single(
            "u",
            "run",
            "run",
            "chat:Orchestrator:thread",
            "ask",
            vec![],
            true,
        );
        crate::repo::lane_delivery::create_questions(
            f.c(),
            "lane",
            vec![q],
            QuestionRequester {
                run_id: "run".into(),
                root_run_id: "run".into(),
                thread_id: "thread".into(),
            },
            LaneDeliveryBinding::Unbound,
            2,
            None,
        )
        .unwrap();
        crate::repo::user_questions::get(f.c(), "question-u-0")
            .unwrap()
            .unwrap()
    };
    assert_eq!(user_question.responder, Some(QuestionResponder::User));
    let old_notice = f.notices("lead", "question");
    assert_eq!(old_notice.len(), 1);
    f.mv("move", 1, "target");

    let moved = f.route("question-q-0");
    assert_eq!(
        moved.responder,
        QuestionResponder::Lead {
            thread_id: "target".into()
        }
    );
    assert_eq!(moved.routing_revision, 2);
    assert_eq!(moved.management_revision, 2);
    assert_eq!(f.state(&old_notice[0].notification_id), "obsolete");
    assert!(f.notices("lead", "question").is_empty());
    let notices = f.notices("target", "question");
    assert_eq!(notices.len(), 1);
    assert!(matches!(
        notices[0].kind,
        LaneNotificationKind::Question {
            routing_revision: 2,
            ..
        }
    ));
    let stored = crate::repo::user_questions::get(f.c(), "question-q-0")
        .unwrap()
        .unwrap();
    assert_eq!(stored.routing_revision, 2);
    assert_eq!(stored.run_id, lead_question.run_id);

    let user = f.route("question-u-0");
    assert_eq!(user.responder, QuestionResponder::User);
    assert_eq!(user.routing_revision, 1);
    assert_eq!(user.management_revision, 2);
    for (who, thread) in [("run-old", "lead"), ("run-new", "target")] {
        let result = crate::repo::user_questions::answer_group(
            f.c(),
            &lead_question.group_id,
            &[crate::repo::user_questions::GroupAnswerItem {
                question_id: "question-q-0".into(),
                answer: "go".into(),
                expected_routing_revision: Some(2),
            }],
            &AnswerOrigin::LaneLead {
                run_id: who.into(),
                thread_id: thread.into(),
            },
        );
        assert_eq!(result.is_ok(), thread == "target", "{thread}");
        if result.is_ok() {
            break;
        }
    }
    crate::repo::user_questions::answer_group(
        f.c(),
        &user_question.group_id,
        &[crate::repo::user_questions::GroupAnswerItem {
            question_id: "question-u-0".into(),
            answer: "yes".into(),
            expected_routing_revision: None,
        }],
        &AnswerOrigin::Host {
            channel: Default::default(),
        },
    )
    .unwrap();
}

// Given: a lane whose lead has a two-question group
// When: the lane moves to "target"
// Then: the new lead gets one notice naming the group's first member, the old lead none
#[test]
fn a_move_hands_a_group_to_the_new_lead_with_one_notice() {
    let f = Fixture::new(LanePolicy::Attached);
    let prompt = |n: &str| QuestionPrompt {
        heading: n.into(),
        body: n.into(),
        options: vec![],
        blocking: true,
    };
    crate::repo::lane_delivery::create_questions(
        f.c(),
        "lane",
        UserQuestion::new_group(
            "grp",
            "run",
            "run",
            "chat",
            "t",
            0,
            vec![prompt("a"), prompt("b")],
        ),
        QuestionRequester {
            run_id: "run".into(),
            root_run_id: "run".into(),
            thread_id: "thread".into(),
        },
        LaneDeliveryBinding::Bound,
        2,
        None,
    )
    .unwrap();

    f.mv("move", 1, "target");

    assert!(f.notices("lead", "question").is_empty());
    let notices = f.notices("target", "question");
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].kind,
        LaneNotificationKind::Question {
            question_id: "question-grp-0".into(),
            routing_revision: 2,
        }
    );
}

// Given: a question the move handed to the new lead with a notice of its own
// When: the lane reports waiting on it, then on a question nobody knows
// Then: only the second report queues a milestone for the new lead
#[test]
fn a_waiting_report_after_a_move_is_covered_by_the_new_leads_notice() {
    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    f.mv("move", 1, "target");
    assert_eq!(f.notices("target", "question").len(), 1);
    let waiting = |question_ref: &str| {
        crate::repo::lane_delivery::append_report(
            f.c(),
            "lane",
            2,
            LaneReportInput {
                status: LaneStatus::Waiting,
                summary: "asked".into(),
                artifact_refs: vec![],
                needs_human: true,
                question_refs: vec![question_ref.into()],
                reason_code: None,
                producer: LaneReportProducer::LaneAgent,
                artifact_revision: None,
                failure_episode: None,
            },
            11,
        )
        .unwrap();
    };
    waiting("question-q-0");
    assert!(f.notices("target", "milestone").is_empty());
    waiting("question-unknown-0");
    assert_eq!(f.notices("target", "milestone").len(), 1);
}

// Given: a question that fills the lead's page slot to the byte with the old lead's ID
// When: the lane moves to a lead with the same, or a longer, thread ID
// Then: the same length moves; one more byte is refused whole, with nothing changed, and the
// refs of its group change neither the limit nor the page the new lead reads
#[test]
fn a_question_that_no_longer_fits_the_new_leads_page_slot_refuses_the_whole_move() {
    let without = move_at_the_page_limit(None);
    let with = move_at_the_page_limit(Some(AskExtras {
        asking_thread: "thread".into(),
        caller_run: "run".into(),
        refs: vec![(
            AskRef::Run {
                run_id: "run".into(),
            },
            QuestionRefOrigin::Lead,
        )],
        supersedes: None,
        wake: None,
    }));
    assert_eq!(with, without);
    let woken = move_at_the_page_limit(Some(AskExtras {
        asking_thread: "thread".into(),
        caller_run: "run".into(),
        refs: vec![],
        supersedes: None,
        wake: Some(crate::question_refs::WakeAttachment {
            refs: vec![crate::question_refs::WakeRef::Reminder {
                id: "reminder".into(),
            }],
            total: 1,
            ..Default::default()
        }),
    }));
    assert_eq!(woken, without);
}

/// The page the new lead reads, as JSON.
fn move_at_the_page_limit(extras: Option<AskExtras>) -> String {
    let f = Fixture::new(LanePolicy::Attached);
    f.root("tgt1", "tgt1-root", "project");
    // What makes the `run` ref resolve to the asking lane's thread.
    f.c()
        .execute(
            "INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth) VALUES ('run','thread','run',0)",
            [],
        )
        .unwrap();
    let limit = LANE_QUESTIONS_PAGE_BYTES - 1024;
    let prompt = |body: &str| QuestionPrompt {
        heading: "h".into(),
        body: body.into(),
        options: vec!["\u{1}".repeat(256); 3],
        blocking: true,
    };
    let body = "\u{1}".repeat(2965);
    let size = |root_name: &str| {
        let mut q =
            UserQuestion::new_group("big", "run", "run", root_name, "t", 0, vec![prompt(&body)])
                .remove(0);
        q.responder = Some(QuestionResponder::Lead {
            thread_id: "lead".into(),
        });
        q.routing_revision = 1;
        q.management_revision = Some(1);
        crate::repo::lane_delivery::question_page_first_slot_bytes(&q).unwrap()
    };
    let pad = limit - size("x");
    assert!((1..1000).contains(&pad));
    let root_name = "x".repeat(1 + pad);
    assert_eq!(size(&root_name), limit);
    crate::repo::lane_delivery::create_questions(
        f.c(),
        "lane",
        UserQuestion::new_group("big", "run", "run", &root_name, "t", 0, vec![prompt(&body)]),
        QuestionRequester {
            run_id: "run".into(),
            root_run_id: "run".into(),
            thread_id: "thread".into(),
        },
        LaneDeliveryBinding::Bound,
        2,
        extras.as_ref(),
    )
    .unwrap();
    let refs: i64 = f
        .c()
        .query_row("SELECT count(*) FROM user_question_refs", [], |row| {
            row.get(0)
        })
        .unwrap();
    let stored = extras.as_ref().map_or(0, |extras| {
        extras.refs.len() + extras.wake.as_ref().map_or(0, |wake| wake.refs.len())
    });
    assert_eq!(refs, stored as i64);
    f.control_state();
    f.refused(err(LaneManagementError::QuestionExceedsPageBytes), |f| {
        f.try_move("too-long", 1, "target", None, false)
            .unwrap_err()
    });
    let moved = f.mv("same-length", 1, "tgt1");
    assert_eq!(moved.lane.lead_thread_id.as_deref(), Some("tgt1"));
    // The page the new lead reads lists it.
    let page = crate::repo::lane_delivery::questions(f.c(), "tgt1", None).unwrap();
    assert_eq!(page.questions.len(), 1);
    serde_json::to_string(&page.questions).unwrap()
}

// Given: records of the lane that cannot be read, proven or trusted
// When: a Move or a Reattach is attempted
// Then: it is refused as lane_records_unreadable, whole, and nothing changed
#[test]
fn damaged_question_records_refuse_move_and_reattach_whole() {
    type Damage = (&'static str, &'static str);
    let damages: [Damage; 6] = [
        (
            "route payload",
            "UPDATE lane_question_routes SET payload='not json'",
        ),
        (
            "question payload",
            "UPDATE user_questions SET payload='not json'",
        ),
        (
            "old format question",
            "UPDATE user_questions SET payload=json_remove(payload,'$.group_id')",
        ),
        (
            "route of another question",
            "UPDATE lane_question_routes SET payload=json_set(payload,'$.question_id','other')",
        ),
        (
            "route of another lane",
            "UPDATE lane_question_routes SET payload=json_set(payload,'$.lane_id','other')",
        ),
        (
            "question that names another row",
            "UPDATE user_questions SET payload=json_set(payload,'$.id','other')",
        ),
    ];
    for unbound in [false, true] {
        for (name, sql) in damages {
            let f = Fixture::new(LanePolicy::Attached);
            if unbound {
                // A question for the user is a route the operation updates too.
                let q = UserQuestion::new_single("q", "run", "run", "chat", "ask", vec![], true);
                crate::repo::lane_delivery::create_questions(
                    f.c(),
                    "lane",
                    vec![q],
                    QuestionRequester {
                        run_id: "run".into(),
                        root_run_id: "run".into(),
                        thread_id: "thread".into(),
                    },
                    LaneDeliveryBinding::Unbound,
                    2,
                    None,
                )
                .unwrap();
            } else {
                f.question();
            }
            f.c().execute_batch(sql).unwrap();
            f.refused(unreadable_error(), |f| {
                f.try_move("move", 1, "target", None, false).unwrap_err()
            });
            // The same damage refuses a reattach.
            let f = Fixture::new(LanePolicy::Attached);
            f.question();
            f.apply("detach", 1, LaneManagementAction::Detach);
            f.c().execute_batch(sql).unwrap();
            f.refused(unreadable_error(), |f| {
                f.try_reattach("attach", 2).unwrap_err()
            });
            let _ = name;
        }
    }
}

// Given: a two-question group of which one member is gone
// When: the lane is moved
// Then: the group refuses the move, whole
#[test]
fn an_incomplete_group_refuses_the_move() {
    let f = Fixture::new(LanePolicy::Attached);
    let prompt = |n: &str| QuestionPrompt {
        heading: n.into(),
        body: n.into(),
        options: vec![],
        blocking: true,
    };
    crate::repo::lane_delivery::create_questions(
        f.c(),
        "lane",
        UserQuestion::new_group(
            "grp",
            "run",
            "run",
            "chat",
            "t",
            0,
            vec![prompt("a"), prompt("b")],
        ),
        QuestionRequester {
            run_id: "run".into(),
            root_run_id: "run".into(),
            thread_id: "thread".into(),
        },
        LaneDeliveryBinding::Bound,
        2,
        None,
    )
    .unwrap();
    // A member that is gone leaves a group nothing may be done to part of.
    f.c()
        .execute_batch(
            "PRAGMA foreign_keys=OFF; DELETE FROM user_questions WHERE id='question-grp-1';",
        )
        .unwrap();
    f.refused(unreadable_error(), |f| {
        f.try_move("move", 1, "target", None, false).unwrap_err()
    });
}

// Given: pending notices of the old lead, some unreadable and none yet received
// When: the lane moves, and when it is detached
// Then: none is decoded: all become obsolete and the move (or detach) succeeds
#[test]
fn unreceived_notices_of_the_old_lead_are_retired_without_being_read() {
    for detach in [false, true] {
        let f = Fixture::new(LanePolicy::Attached);
        f.question();
        let ready = f.notice(
            LaneNotificationKind::Ready {
                revision: None,
                request_revision: 0,
            },
            "lead",
        );
        let legacy = f.notice(
            LaneNotificationKind::Failed {
                episode: "e".into(),
                revision: None,
            },
            "lead",
        );
        f.c()
            .execute(
                "UPDATE lane_notifications SET payload='{\"kind\":\"gone\"}' WHERE notification_id=?1",
                [&legacy],
            )
            .unwrap();
        if detach {
            f.apply("detach", 1, LaneManagementAction::Detach);
        } else {
            f.mv("move", 1, "target");
        }
        assert_eq!(f.state(&ready), "obsolete");
        assert_eq!(f.state(&legacy), "obsolete");
    }
}

// Given: notices of the old lead whose receipt is, or is not, provable
// When: the lane moves
// Then: a provable receipt settles the notice as acked and it is never shown again; an
//       unprovable one (wrong ID, not delivered, wrong destination, dead run, provenance that
//       is not JSON) refuses the move, whole. Detach keeps retiring both as obsolete
#[test]
fn a_received_notice_is_settled_and_an_unprovable_receipt_refuses_the_move() {
    let f = Fixture::new(LanePolicy::Attached);
    let ready = f.notice(
        LaneNotificationKind::Ready {
            revision: None,
            request_revision: 0,
        },
        "lead",
    );
    f.receipt(&ready, &Fixture::good_provenance(&ready, "lead"));
    f.mv("move", 1, "target");
    assert_eq!(f.state(&ready), "acked");
    // Back again: an acked notice does not come back to pending.
    f.root("lead2", "lead2-root", "project");
    f.mv_back();
    assert_eq!(f.state(&ready), "acked");

    type Spoil = (&'static str, &'static str);
    let spoils: [Spoil; 5] = [
        (
            "other prompt",
            "UPDATE lane_notifications SET receipt_prompt_id='lane-notification:other'",
        ),
        (
            "not delivered",
            "UPDATE host_input_receipts SET status='accepted'",
        ),
        (
            "wrong destination",
            "UPDATE host_input_receipts SET provenance_json=json_set(provenance_json,'$.destination_thread_id','elsewhere')",
        ),
        (
            "dead run",
            "INSERT INTO run_tombstones(run_id,thread_id,family_key) VALUES ('lead-root','lead','f')",
        ),
        (
            "not json",
            "UPDATE host_input_receipts SET provenance_json='not json'",
        ),
    ];
    for (name, sql) in spoils {
        for detach in [false, true] {
            let f = Fixture::new(LanePolicy::Attached);
            let ready = f.notice(
                LaneNotificationKind::Ready {
                    revision: None,
                    request_revision: 0,
                },
                "lead",
            );
            f.receipt(&ready, &Fixture::good_provenance(&ready, "lead"));
            if name == "other prompt" {
                f.c().execute("INSERT INTO host_input_receipts(prompt_id,run_id,root_run_id,text,status,accepted_at_ns,status_at_ns) VALUES ('lane-notification:other','lead-root','lead-root','x','delivered',1,1)", []).unwrap();
            }
            f.c().execute_batch(sql).unwrap();
            if detach {
                f.apply("detach", 1, LaneManagementAction::Detach);
                assert_eq!(f.state(&ready), "obsolete", "{name}");
            } else {
                f.refused(unreadable_error(), |f| {
                    f.try_move("move", 1, "target", None, false).unwrap_err()
                });
            }
        }
    }
}
impl Fixture {
    fn mv_back(&self) {
        let revision = lane(self.c(), "lane").unwrap().management_revision;
        let fence = LaneMoveFence {
            old_lead_thread_id: "target".into(),
            old_lead_root_run_id: Some("target-root".into()),
            lead_live: false,
        };
        apply_move(
            self.c(),
            &self.request(
                "back",
                revision,
                LaneManagementAction::Move {
                    lead_thread_id: "lead".into(),
                    expected_lead_root_run_id: "lead-root".into(),
                    confirmed_live_lead: None,
                },
            ),
            &LaneManagementActor::User,
            None,
            &fence,
            11,
        )
        .unwrap();
    }
}

// Given: notices addressed to the lane, with a receipt that is, or is not, provable
// When: the lane moves
// Then: they are restamped and stay pending (a provable receipt is repaired later); an
//       undecodable one, or one that names another row or lane, refuses the move
#[test]
fn notices_to_the_lane_are_restamped_and_damaged_ones_refuse_the_move() {
    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    let answer = f.notice(
        LaneNotificationKind::Answer {
            question_id: "question-q-0".into(),
            routing_revision: 1,
        },
        "thread",
    );
    f.receipt(&answer, &Fixture::good_provenance(&answer, "thread"));
    let instruction = f.instruction();
    f.receipt(
        &instruction,
        &Fixture::good_provenance(&instruction, "thread"),
    );
    f.mv("move", 1, "target");
    for id in [&answer, &instruction] {
        assert_eq!(f.state(id), "pending");
        let rev: u64 = f
            .c()
            .query_row(
                "SELECT management_revision FROM lane_notifications WHERE notification_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev, 2);
    }

    type Damage = (&'static str, &'static str);
    let damages: [Damage; 4] = [
        (
            "payload",
            "UPDATE lane_notifications SET payload='not json' WHERE event_kind='instruction'",
        ),
        (
            "notification id",
            "UPDATE lane_notifications SET payload=json_set(payload,'$.notification_id','ln-other') WHERE event_kind='instruction'",
        ),
        (
            "lane",
            "UPDATE lane_notifications SET payload=json_set(payload,'$.lane_id','other') WHERE event_kind='instruction'",
        ),
        (
            "destination",
            "UPDATE lane_notifications SET payload=json_set(payload,'$.destination_thread_id','elsewhere') WHERE event_kind='instruction'",
        ),
    ];
    for (name, sql) in damages {
        let f = Fixture::new(LanePolicy::Attached);
        let id = f.instruction();
        f.receipt(&id, &Fixture::good_provenance(&id, "thread"));
        f.c().execute_batch(sql).unwrap();
        f.refused(unreadable_error(), |f| {
            f.try_move("move", 1, "target", None, false).unwrap_err()
        });
        let _ = name;
    }
    // A restamped answer whose receipt is provable stays; an unprovable one refuses.
    let f = Fixture::new(LanePolicy::Attached);
    let answer = f.instruction();
    f.receipt(&answer, "not json");
    f.refused(unreadable_error(), |f| {
        f.try_move("move", 1, "target", None, false).unwrap_err()
    });
}

// Given: a lead that is running or waiting
// When: the move is not confirmed, confirmed for another lead, and confirmed for it
// Then: it needs confirmation, is stale, and moves; a stopped lead moves unconfirmed
#[test]
fn a_live_lead_must_be_confirmed_by_name() {
    let f = Fixture::new(LanePolicy::Attached);
    f.refused(
        err(LaneManagementError::LeadLiveConfirmationRequired),
        |f| f.try_move("a", 1, "target", None, true).unwrap_err(),
    );
    f.refused(err(LaneManagementError::StaleManagementRevision), |f| {
        f.try_move("b", 1, "target", Some("target"), true)
            .unwrap_err()
    });
    assert!(f.try_move("c", 1, "target", Some("lead"), true).is_ok());
    let f = Fixture::new(LanePolicy::Attached);
    assert!(f.try_move("d", 1, "target", None, false).is_ok());
}

// Given: a lane whose question cannot be handed over and a lead that is live
// When: the move is attempted unconfirmed
// Then: the damage is reported first, because no confirmation can make the move succeed
#[test]
fn a_move_that_cannot_succeed_is_not_asked_to_be_confirmed() {
    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    f.c()
        .execute_batch("UPDATE lane_question_routes SET payload='not json'")
        .unwrap();
    f.refused(unreadable_error(), |f| {
        f.try_move("a", 1, "target", None, true).unwrap_err()
    });
}

// Given: moves that must be refused, each with nothing changed
// When: each is attempted
// Then: it gets its own error
#[test]
fn a_move_is_refused_for_every_ineligible_request() {
    let f = Fixture::new(LanePolicy::Attached);
    f.root("other", "other-root", "elsewhere");
    f.c()
        .execute(
            "INSERT INTO threads(thread_id,root_run_id,chat_role,project_id,source,created_at_ns,updated_at_ns,lineage_kind,parent_thread_id) VALUES ('forked','forked-root','Orchestrator','project','host',1,1,'lane','lead')",
            [],
        )
        .ok();
    let lead_actor = LaneManagementActor::Lead {
        thread_id: "lead".into(),
        root_run_id: "lead-root".into(),
    };
    f.refused(err(LaneManagementError::HumanActionRequired), |f| {
        apply_move(
            f.c(),
            &f.move_request("m", 1, "target", None),
            &lead_actor,
            None,
            &fence(false),
            10,
        )
        .unwrap_err()
    });
    f.refused(err(LaneManagementError::InvalidInput), |f| {
        apply(
            f.c(),
            &f.move_request("m", 1, "target", None),
            &LaneManagementActor::User,
            None,
            10,
        )
        .unwrap_err()
    });
    f.refused(err(LaneManagementError::StaleManagementRevision), |f| {
        f.try_move("m", 7, "target", None, false).unwrap_err()
    });
    for (name, target) in [
        ("the current lead", "lead"),
        ("another project", "other"),
        ("the lane itself", "thread"),
        ("a thread that is not there", "ghost"),
        ("a lane fork", "forked"),
    ] {
        f.refused(err(LaneManagementError::InvalidAttachTarget), |f| {
            f.try_move("m", 1, target, None, false).unwrap_err()
        });
        let _ = name;
    }
    f.c()
        .execute_batch("UPDATE threads SET chat_role='Worker' WHERE thread_id='target'")
        .unwrap();
    f.refused(err(LaneManagementError::InvalidAttachTarget), |f| {
        f.try_move("m", 1, "target", None, false).unwrap_err()
    });
    f.c()
        .execute_batch("UPDATE threads SET chat_role='Orchestrator',root_run_id='replaced' WHERE thread_id='target'")
        .unwrap();
    f.refused(err(LaneManagementError::InvalidAttachTarget), |f| {
        f.try_move("m", 1, "target", None, false).unwrap_err()
    });
    f.c()
        .execute_batch("UPDATE threads SET root_run_id='target-root' WHERE thread_id='target'")
        .unwrap();
    // The old lead moved on to another root since the person looked.
    f.c()
        .execute_batch("UPDATE threads SET root_run_id='lead-new-root' WHERE thread_id='lead'")
        .unwrap();
    f.refused(err(LaneManagementError::StaleManagementRevision), |f| {
        f.try_move("m", 1, "target", None, false).unwrap_err()
    });
    // A detached lane has no lead to move away from; a remote lead cannot be moved here.
    f.c()
        .execute_batch("UPDATE threads SET root_run_id='lead-root' WHERE thread_id='lead'")
        .unwrap();
    f.c()
        .execute_batch("UPDATE lanes SET lead_thread_id='fed-proxy-p'")
        .unwrap();
    f.refused(err(LaneManagementError::FederatedLead), |f| {
        f.try_move("m", 1, "target", None, false).unwrap_err()
    });
    f.c()
        .execute_batch("UPDATE lanes SET lead_thread_id='lead'")
        .unwrap();
    f.apply("detach", 1, LaneManagementAction::Detach);
    f.refused(err(LaneManagementError::InvalidPolicyTransition), |f| {
        f.try_move("m", 2, "target", None, false).unwrap_err()
    });
    // A lane fork is not a destination for a reattach either.
    let r = f.request(
        "attach",
        2,
        LaneManagementAction::Reattach {
            lead_thread_id: "forked".into(),
            expected_lead_root_run_id: "forked-root".into(),
        },
    );
    assert_eq!(
        apply(
            f.c(),
            &r,
            &LaneManagementActor::User,
            Some(LaneAttachGuard {
                pinned: false,
                archived: false
            }),
            10
        )
        .unwrap_err(),
        err(LaneManagementError::InvalidAttachTarget)
    );
}

// Given: a lane pinned and archived through its old lead's family, with control state
// When: it moves
// Then: the topology advances, the inherited pin and archive are released, an open stall
//       episode is resolved and its nudge retired
#[test]
fn a_move_releases_inherited_state_and_resolves_the_old_leads_episode() {
    let f = Fixture::new(LanePolicy::Attached);
    f.control_state();
    let moved = f.mv("move", 1, "target");
    assert_eq!(moved.family_topology_revision, 1);
    let (pinned, archived): (bool, bool) = f
        .c()
        .query_row(
            "SELECT pinned,archived FROM threads WHERE thread_id='thread'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(!pinned && !archived);
    let episode: String = f
        .c()
        .query_row("SELECT payload FROM lane_stall_episodes", [], |r| r.get(0))
        .unwrap();
    let episode: event_bus::lane::LaneStallEpisode = parse(&episode).unwrap();
    assert!(episode.resolved_at_ns.is_some());
    assert_eq!(
        episode.nudge_state,
        event_bus::lane::LaneNudgeState::Obsolete
    );
    let nudge = episode.notification_id.unwrap();
    assert_eq!(f.state(&nudge), "obsolete");
}

// Given: an episode whose payload names another episode, or is not JSON
// When: the lane moves
// Then: it is refused as unreadable, not as a database error, and nothing else changes
#[test]
fn a_damaged_episode_refuses_the_move() {
    for sql in [
        "UPDATE lane_stall_episodes SET payload='{}'",
        "UPDATE lane_stall_episodes SET payload=json_set(payload,'$.episode_id','other')",
        "UPDATE lane_stall_episodes SET payload=json_set(payload,'$.lane_id','other')",
    ] {
        let f = Fixture::new(LanePolicy::Attached);
        f.control_state();
        f.c().execute_batch(sql).unwrap();
        f.refused(unreadable_error(), |f| {
            f.try_move("move", 1, "target", None, false).unwrap_err()
        });
    }
}

// Given: a Move at each durable step
// When: a failure is injected at that step
// Then: nothing is left behind and the move then succeeds
#[test]
fn a_move_rolls_back_at_every_step() {
    for step in 1..=8u8 {
        let f = Fixture::new(LanePolicy::Attached);
        f.question();
        f.report(LaneStatus::Working, "going", false);
        f.control_state();
        let before = f.dump();
        let r = f.move_request("move", 1, "target", None);
        let mut seen = vec![];
        let result = apply_inner(
            f.c(),
            &r,
            &LaneManagementActor::User,
            None,
            Some(&fence(false)),
            10,
            |at| {
                seen.push(at);
                if at == step {
                    Err(StorageError::Serialization("injected before commit".into()))
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_err(), "step {step}");
        assert_eq!(seen, (1..=step).collect::<Vec<_>>());
        assert_eq!(f.dump(), before, "step {step}");
        assert!(f.try_move("move", 1, "target", None, false).is_ok());
    }
}

// Given: a lane with no report, one with a consumed resume notice, and one with a report
// When: each moves
// Then: only the last gets a hand-over, once, with the values at the move
#[test]
fn a_handover_is_made_once_from_the_latest_report() {
    let f = Fixture::new(LanePolicy::Attached);
    f.mv("move", 1, "target");
    assert!(f.notices("target", "handover").is_empty());

    let f = Fixture::new(LanePolicy::Attached);
    f.report(LaneStatus::Working, "halfway", true);
    f.mv("move", 1, "target");
    let handovers = f.notices("target", "handover");
    assert_eq!(handovers.len(), 1);
    let LaneNotificationKind::Handover {
        report_seq,
        status,
        needs_human,
        summary,
    } = &handovers[0].kind
    else {
        panic!("not a hand-over")
    };
    assert_eq!(
        (*report_seq, *status, *needs_human, summary.as_str()),
        (1, LaneStatus::Working, true, "halfway")
    );
    assert_eq!(handovers[0].report_seq, None);
    // A later report does not rewrite it; a retry replays the same move.
    f.report(LaneStatus::Ready, "done", false);
    assert_eq!(f.notices("target", "handover").len(), 1);
    assert!(f.mv("move", 1, "target").replayed);
    assert_eq!(f.notices("target", "handover").len(), 1);
    // A restamp keeps it, and the next relation retires it.
    f.apply(
        "policy",
        f.lane_revision(),
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );
    assert_eq!(f.notices("target", "handover").len(), 1);
    f.apply("detach", f.lane_revision(), LaneManagementAction::Detach);
    assert!(f.notices("target", "handover").is_empty());
    // Reattached, the lane is announced again; so it is when it moves on.
    f.try_reattach("attach", f.lane_revision()).unwrap();
    let again = f.notices("target", "handover");
    assert_eq!(again.len(), 1);
    assert!(matches!(
        again[0].kind,
        LaneNotificationKind::Handover {
            report_seq: 2,
            status: LaneStatus::Ready,
            ..
        }
    ));
}
impl Fixture {
    fn lane_revision(&self) -> u64 {
        lane(self.c(), "lane").unwrap().management_revision
    }
}

// Given: a report of a consumed resume notice
// When: the lane moves
// Then: no hand-over is made and the move succeeds
#[test]
fn a_consumed_resume_notice_is_not_handed_over() {
    let f = Fixture::new(LanePolicy::Attached);
    crate::repo::lane_delivery::append_report(
        f.c(),
        "lane",
        1,
        LaneReportInput {
            status: LaneStatus::Failed,
            summary: "needs chat".into(),
            artifact_refs: vec![],
            needs_human: true,
            question_refs: vec![],
            reason_code: Some(ACTIVATED_CLAIM_REQUIRES_CHAT_RESUME.into()),
            producer: LaneReportProducer::Harness,
            artifact_revision: None,
            failure_episode: Some("episode".into()),
        },
        3,
    )
    .unwrap();
    f.c()
        .execute_batch(
            "INSERT INTO lane_delivery_destinations(thread_id) VALUES ('thread');
             INSERT INTO lane_recovery_episodes(episode_id,destination_thread_id,saved_root_run_id,stable_recovery_target,state,revision,failure_report_ref,notice_consumed) VALUES ('episode','thread','run','t','resolved',1,'lane:1',1);",
        )
        .unwrap();
    f.mv("move", f.lane_revision(), "target");
    assert!(f.notices("target", "handover").is_empty());
}

// Given: a latest report that cannot be read, or a reference to a report that is not there
// When: the lane moves or is reattached
// Then: it is refused as unreadable, whole; a database failure is a different error
#[test]
fn an_unreadable_latest_report_refuses_the_move_and_the_reattach() {
    for damage in [
        "UPDATE lanes SET latest_report_seq=latest_report_seq+1",
        "BAD",
    ] {
        let f = Fixture::new(LanePolicy::Attached);
        f.report(LaneStatus::Working, "going", false);
        if damage == "BAD" {
            // Reports are immutable: a bad row can only be inserted, as a later one.
            f.c()
                .execute_batch(
                    "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) SELECT lane_id,2,management_revision,brief_revision,'working','s','not json',0,'[]','lane_agent',4 FROM lane_reports WHERE report_seq=1;
                     UPDATE lanes SET latest_report_seq=2",
                )
                .unwrap();
        } else {
            f.c().execute_batch(damage).unwrap();
        }
        let revision = f.lane_revision();
        f.refused(unreadable_error(), |f| {
            f.try_move("move", revision, "target", None, false)
                .unwrap_err()
        });
        let f2 = Fixture::new(LanePolicy::Attached);
        f2.report(LaneStatus::Working, "going", false);
        f2.apply("detach", f2.lane_revision(), LaneManagementAction::Detach);
        if damage == "BAD" {
            f2.c()
                .execute_batch(
                    "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) SELECT lane_id,2,management_revision,brief_revision,'working','s','not json',0,'[]','lane_agent',4 FROM lane_reports WHERE report_seq=1;
                     UPDATE lanes SET latest_report_seq=2",
                )
                .unwrap();
        } else {
            f2.c().execute_batch(damage).unwrap();
        }
        let revision = f2.lane_revision();
        f2.refused(unreadable_error(), |f| {
            f.try_reattach("attach", revision).unwrap_err()
        });
    }
}

// Given: a report summary of escaped characters, and the widest ID, revision and time
// When: it is bounded
// Then: the payload is within the outbox limit at every restamp, however the summary escapes
#[test]
fn a_handover_summary_is_cut_to_fit_the_outbox_at_the_widest_restamp() {
    let f = Fixture::new(LanePolicy::Attached);
    f.report(LaneStatus::Working, &"\"".repeat(1024), true);
    f.mv("move", 1, "target");
    let id = f.notices("target", "handover")[0].notification_id.clone();
    let len = |f: &Fixture| -> usize {
        f.c()
            .query_row(
                "SELECT length(CAST(payload AS BLOB)) FROM lane_notifications WHERE notification_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert!(len(&f) <= 4096);
    assert_eq!(id.len(), 67);
    // The restamp that adds digits to the revision stays within the limit.
    for n in 0..12 {
        f.apply(
            &format!("policy-{n}"),
            f.lane_revision(),
            LaneManagementAction::SetPolicy {
                policy: if n % 2 == 0 {
                    ManagedLanePolicy::Summary
                } else {
                    ManagedLanePolicy::Attached
                },
            },
        );
        assert!(len(&f) <= 4096, "restamp {n}");
    }
    // The restamp that carries the revision from 999 to 1000 adds the last digit.
    f.c()
        .execute("UPDATE lanes SET management_revision=999", [])
        .unwrap();
    f.apply(
        "policy-1000",
        999,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );
    assert_eq!(f.lane_revision(), 1000);
    assert!(len(&f) <= 4096, "restamp at 1000");
    assert_eq!(f.notices("target", "handover")[0].management_revision, 1000);
    let summary = effects::bounded_handover_summary(&"é\u{1}\"".repeat(400), 300);
    assert!(summary.ends_with('…'));
    assert!(serde_json::to_string(&summary).unwrap().len() - 2 <= 300 + "…".len());
    assert_eq!(effects::bounded_handover_summary("short", 300), "short");
    let raw = effects::bounded_handover_summary(&"a".repeat(2000), 4000);
    assert_eq!(raw.len(), 512 + "…".len());
}

// Given: a lane moved from A to B and then detached by B
// When: the lanes that A, B and a stranger can find again are listed
// Then: B finds it, A does too (its origin), and the relation epoch counted every move
#[test]
fn a_moved_lane_is_found_from_its_last_lead_and_counts_the_move() {
    let f = Fixture::new(LanePolicy::Attached);
    let found = |lead: &str| -> Vec<String> {
        crate::repo::lanes::detached_lanes_for(f.c(), lead)
            .unwrap()
            .into_iter()
            .map(|lane| lane.lane_id)
            .collect()
    };
    assert_eq!(
        crate::repo::lanes::relation_epoch(f.c(), "lane").unwrap(),
        1
    );
    f.mv("move", 1, "target");
    assert_eq!(
        crate::repo::lanes::relation_epoch(f.c(), "lane").unwrap(),
        2
    );
    f.apply("detach", 2, LaneManagementAction::Detach);
    assert_eq!(found("target"), ["lane"]);
    assert_eq!(found("lead"), ["lane"]);
    assert!(found("stranger").is_empty());
    assert_eq!(
        crate::repo::lanes::relation_epoch(f.c(), "lane").unwrap(),
        3
    );
}

// Given: a lane led by "lead" whose thread is a fork of a lane
// When: the checks of a lead and of a destination run
// Then: a lane fork is never a root Orchestrator
#[test]
fn a_lane_lineage_thread_is_not_a_root() {
    let f = Fixture::new(LanePolicy::Attached);
    assert!(root(f.c(), "target", "target-root").unwrap());
    f.c()
        .execute_batch("UPDATE threads SET lineage_kind='lane' WHERE thread_id='target'")
        .unwrap();
    assert!(!root(f.c(), "target", "target-root").unwrap());
}

// Given: a lead with a withdrawal notice it has not received, or received without its ACK
// When: a person moves the lane to another lead
// Then: the notice is retired as the others are, and the new lead is not given it
#[test]
fn a_move_retires_a_withdrawal_notice() {
    for (received, state) in [(false, "obsolete"), (true, "acked")] {
        let f = Fixture::new(LanePolicy::Attached);
        let id = crate::repo::lane_delivery::enqueue(f.c(), Fixture::withdrawal_notice(1)).unwrap();
        if received {
            f.receipt(&id, &Fixture::good_provenance(&id, "lead"));
        }
        f.mv("move", 1, "target");
        assert_eq!(f.state(&id), state);
        assert!(
            f.notices("target", crate::lane_delivery::INSTRUCTIONS_WITHDRAWN)
                .is_empty()
        );
    }
}

// Given: a lane with a queued instruction
// When: a person moves it
// Then: the instruction is withdrawn and the new lead, not the old one, is told
#[test]
fn a_move_withdraws_the_old_leads_instructions_and_tells_the_new_lead() {
    let f = Fixture::new(LanePolicy::Attached);
    let queued = f.instruction();

    let moved = f.mv("move", 1, "target");

    assert_eq!(moved.withdrawn_instructions, Some(1));
    assert!(moved.local_withdrawal_notice);
    assert_eq!(f.state(&queued), "obsolete");
    assert!(f.withdrawals_told("lead").is_empty());
    let [notice] = <[_; 1]>::try_from(f.withdrawals_told("target")).unwrap();
    assert_eq!(
        notice.kind,
        LaneNotificationKind::InstructionsWithdrawn {
            withdrawn_instructions: 1,
            cause: WithdrawalCause::ManagementChange,
            change_revision: 2,
        }
    );
}

// Given: a queued instruction this build cannot read, alone and beside an unreadable pending
//        answer
// When: a person moves the lane
// Then: alone it is withdrawn with the move; the answer, which the move would carry, refuses
//       the whole move
#[test]
fn a_move_withdraws_damaged_queued_rows_but_refuses_what_it_carries() {
    let damage = "UPDATE lane_notifications SET payload='not json' WHERE event_kind='instruction'";
    let f = Fixture::new(LanePolicy::Attached);
    let queued = f.instruction();
    f.c().execute_batch(damage).unwrap();
    assert_eq!(f.mv("move", 1, "target").withdrawn_instructions, Some(1));
    assert_eq!(f.state(&queued), "obsolete");

    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    f.notice(
        LaneNotificationKind::Answer {
            question_id: "question-q-0".into(),
            routing_revision: 1,
        },
        "thread",
    );
    f.instruction();
    f.c().execute_batch(damage).unwrap();
    f.c()
        .execute_batch("UPDATE lane_notifications SET payload='not json' WHERE event_kind='answer'")
        .unwrap();
    f.refused(unreadable_error(), |f| {
        f.try_move("move", 1, "target", None, false).unwrap_err()
    });
}
