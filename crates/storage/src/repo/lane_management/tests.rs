use super::*;
use crate::lane_delivery::*;
use crate::lanes::*;
use event_bus::UserQuestion;

struct Fixture {
    _dir: tempfile::TempDir,
    db: crate::Database,
}
impl Fixture {
    fn new(policy: LanePolicy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Database::open(&crate::StorageConfig {
            db_path: dir.path().join("management.db"),
            ..Default::default()
        })
        .unwrap();
        let f = Self { _dir: dir, db };
        f.root("lead", "lead-root", "project");
        f.root("target", "target-root", "project");
        crate::repo::lanes::create(
            f.c(),
            &NewLane {
                lane_id: "lane".into(),
                thread_id: "thread".into(),
                origin_thread_id: "lead".into(),
                origin_run_id: "lead-root".into(),
                creation_key: "open".into(),
                brief: LaneBrief {
                    objective: "work".into(),
                    inputs: vec![],
                    deliverables: vec!["artifact".into()],
                    acceptance_criteria: vec!["test".into()],
                    constraints: vec![],
                    workspace: LaneWorkspaceDeclaration {
                        branch: None,
                        worktree: None,
                        notes: None,
                    },
                    report_policy: policy,
                    verification_requirements: Default::default(),
                },
                start_seed: "seed".into(),
                project_id: Some("project".into()),
                project_root: None,
                title: None,
                at_ns: 1,
            },
        )
        .unwrap();
        f
    }
    fn c(&self) -> &Connection {
        &self.db.conn
    }
    fn root(&self, thread: &str, run: &str, project: &str) {
        self.c().execute("INSERT INTO threads(thread_id,root_run_id,chat_role,project_id,source,created_at_ns,updated_at_ns) VALUES (?1,?2,'Orchestrator',?3,'host',1,1)",params![thread,run,project]).unwrap();
        self.c().execute("INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns) VALUES (?1,'Orchestrator',?2,'{}','[]','Done',1,1)",params![run,format!("chat:Orchestrator:{thread}")]).unwrap();
    }
    fn request(
        &self,
        id: &str,
        revision: u64,
        action: LaneManagementAction,
    ) -> LaneManagementRequest {
        LaneManagementRequest {
            operation_id: id.into(),
            lane_id: "lane".into(),
            expected_management_revision: revision,
            action,
        }
    }
    fn apply(&self, id: &str, revision: u64, action: LaneManagementAction) -> LaneManagementResult {
        apply(
            self.c(),
            &self.request(id, revision, action),
            &LaneManagementActor::User,
            Some(LaneAttachGuard {
                pinned: false,
                archived: false,
            }),
            10,
        )
        .unwrap()
    }
    fn question(&self) -> UserQuestion {
        let q = UserQuestion::new_single(
            "q",
            "run",
            "run",
            "chat:Orchestrator:thread",
            "choose",
            vec![],
            true,
        );
        crate::repo::lane_delivery::create_questions(
            self.c(),
            "lane",
            vec![q],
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
        crate::repo::user_questions::get(self.c(), "question-q-0")
            .unwrap()
            .unwrap()
    }
    fn notice(&self, kind: LaneNotificationKind, destination: &str) -> String {
        crate::repo::lane_delivery::enqueue(
            self.c(),
            LaneNotification {
                notification_id: String::new(),
                lane_id: "lane".into(),
                management_revision: 1,
                source_thread_id: "thread".into(),
                destination_thread_id: destination.into(),
                kind,
                report_seq: None,
                created_at_ns: 2,
            },
        )
        .unwrap()
    }
    /// Starts the lane and sends it one supplement of its lead, so that the instruction has its
    /// ledger entry; the notice's ID.
    fn instruction(&self) -> String {
        use crate::lane_instructions::*;
        crate::repo::lanes::start_run(self.c(), "lane", 0, "lane-root", 2).unwrap();
        crate::repo::lane_instructions::apply(
            self.c(),
            &LaneInstructionRequest {
                operation_id: "supplement".into(),
                lane_id: "lane".into(),
                expected_management_revision: 1,
                expected_brief_revision: 1,
                action: LaneInstructionAction::Supplement {
                    message: "keep going".into(),
                },
            },
            &LaneInstructionActor {
                thread_id: "lead".into(),
                root_run_id: "lead-root".into(),
            },
            3,
        )
        .unwrap()
        .notification_id
        .unwrap()
    }
    /// A withdrawal told to "lead" by the change that made `revision`.
    fn withdrawal_notice(revision: u64) -> LaneNotification {
        LaneNotification {
            notification_id: String::new(),
            lane_id: "lane".into(),
            management_revision: revision,
            source_thread_id: "thread".into(),
            destination_thread_id: "lead".into(),
            kind: LaneNotificationKind::InstructionsWithdrawn {
                withdrawn_instructions: 1,
                cause: WithdrawalCause::ManagementChange,
                change_revision: revision,
            },
            report_seq: None,
            created_at_ns: 2,
        }
    }
    fn control_state(&self) {
        use event_bus::lane::{
            LaneNudgeState, LaneProgressAnchor, LaneStallClassification, LaneStallEpisode,
        };
        let notification_id = self.notice(
            LaneNotificationKind::Nudge {
                episode_id: "episode".into(),
            },
            "thread",
        );
        let e = LaneStallEpisode {
            episode_id: "episode".into(),
            lane_id: "lane".into(),
            management_revision: 1,
            revision: 1,
            classification: LaneStallClassification::SilentDone,
            progress_anchor: LaneProgressAnchor { epoch: 0 },
            first_detected_at_ns: 2,
            resolved_at_ns: None,
            nudge_state: LaneNudgeState::Pending,
            notification_id: Some(notification_id),
        };
        self.c().execute("INSERT INTO lane_stall_episodes(episode_id,lane_id,management_revision,progress_epoch,payload) VALUES ('episode','lane',1,0,?1)", [json(&e).unwrap()]).unwrap();
        self.c().execute_batch("INSERT INTO lane_delivery_destinations(thread_id,claim_epoch,lease_token,lease_until_ns) VALUES ('lead',3,'lease',100); UPDATE threads SET pinned=1,archived=1,pin_revision=7,archive_revision=8 WHERE thread_id='thread';
            UPDATE lanes SET current_close_id='previous-close' WHERE lane_id='lane';
            INSERT INTO lane_list_snapshots(snapshot_id,filter_hash,lead_thread_id,as_of_revision) VALUES (1,'filter','lead',1);
            INSERT INTO lane_list_snapshot_rows(snapshot_id,position,lane_id) VALUES (1,0,'lane');").unwrap();
    }
    fn dump(&self) -> String {
        let l = lane(self.c(), "lane").unwrap();
        let mut values = vec![
            json(&l).unwrap(),
            topology_revision(self.c()).unwrap().to_string(),
        ];
        for sql in [
            "SELECT payload FROM lane_question_routes ORDER BY question_id",
            "SELECT payload||state||coalesce(claim_epoch,0) FROM lane_notifications ORDER BY notification_id",
            "SELECT payload FROM lane_stall_episodes ORDER BY episode_id",
            "SELECT json_array(thread_id,epoch,stopped,owner_json,claim_epoch,lease_token,lease_until_ns) FROM lane_delivery_destinations ORDER BY thread_id",
            "SELECT result_json FROM lane_management_receipts ORDER BY operation_id",
            "SELECT coalesce(current_close_id,'')||management_projection_revision FROM lanes",
            "SELECT json_array(pinned,archived,pin_revision,archive_revision) FROM threads ORDER BY thread_id",
            "SELECT json_array(snapshot_id,filter_hash,lead_thread_id,as_of_revision) FROM lane_list_snapshots ORDER BY snapshot_id",
            "SELECT json_array(snapshot_id,position,lane_id) FROM lane_list_snapshot_rows ORDER BY snapshot_id,position",
        ] {
            let mut s = self.c().prepare(sql).unwrap();
            values.extend(
                s.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap(),
            );
        }
        values.join("\n")
    }
}
// Given: a pending instruction and answer to the lane, one of them unreadable or not matching
//        its row
// When: a person changes the policy, or detaches the lane
// Then: both are refused as unreadable records and nothing changes
#[test]
fn a_policy_change_or_detach_refuses_a_lane_notice_it_cannot_carry() {
    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    let answer = f.notice(
        LaneNotificationKind::Answer {
            question_id: "question-q-0".into(),
            routing_revision: 1,
        },
        "thread",
    );
    let instruction = f.instruction();
    // Received: a change of management carries it, so it has to be readable.
    f.receipt(
        &instruction,
        &Fixture::good_provenance(&instruction, "thread"),
    );
    let rowid = |id: &str| -> i64 {
        f.c()
            .query_row(
                "SELECT rowid FROM lane_notifications WHERE notification_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    };
    let (answer, instruction) = (rowid(&answer), rowid(&instruction));
    let not_json = "payload='not json'";
    let added = "payload=json_set(payload,'$.added',1)";
    let revision = "management_revision=7";
    for (row, damage) in [
        (instruction, not_json),
        (instruction, added),
        (instruction, revision),
        (answer, not_json),
        (answer, added),
        (answer, revision),
        (answer, "notification_id=X'01'"),
    ] {
        let kept: (String, String, u64) = f
            .c()
            .query_row(
                "SELECT notification_id,payload,management_revision FROM lane_notifications WHERE rowid=?1",
                [row],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        f.c()
            .execute(
                &format!("UPDATE lane_notifications SET {damage} WHERE rowid=?1"),
                [row],
            )
            .unwrap();
        for action in [
            LaneManagementAction::SetPolicy {
                policy: ManagedLanePolicy::Summary,
            },
            LaneManagementAction::Detach,
        ] {
            let before = f.dump();
            let refused = apply(
                f.c(),
                &f.request("change", 1, action),
                &LaneManagementActor::User,
                None,
                10,
            );
            assert!(
                matches!(
                    refused,
                    Err(StorageError::LaneManagement(
                        LaneManagementError::LaneRecordsUnreadable
                    ))
                ),
                "{damage}: {refused:?}"
            );
            assert_eq!(f.dump(), before, "{damage}");
        }
        f.c()
            .execute(
                "UPDATE lane_notifications SET notification_id=?2,payload=?3,management_revision=?4 WHERE rowid=?1",
                params![row, kept.0, kept.1, kept.2],
            )
            .unwrap();
    }
    // With the rows as written, the same change goes through.
    f.apply("detach", 1, LaneManagementAction::Detach);
}

// Given: a pending Ready of the lead whose payload does not decode
// When: the lane is detached
// Then: the notice is retired without being read
#[test]
fn a_detach_retires_a_damaged_lead_notice_without_reading_it() {
    let f = Fixture::new(LanePolicy::Attached);
    let ready = f.notice(
        LaneNotificationKind::Ready {
            revision: None,
            request_revision: 0,
        },
        "lead",
    );
    f.c()
        .execute(
            "UPDATE lane_notifications SET payload=X'00' WHERE notification_id=?1",
            [&ready],
        )
        .unwrap();
    f.apply("detach", 1, LaneManagementAction::Detach);
    let row: (String, Vec<u8>) = f
        .c()
        .query_row(
            "SELECT state,payload FROM lane_notifications WHERE notification_id=?1",
            [&ready],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, ("obsolete".to_owned(), vec![0]));
}

fn rollback(step: u8) {
    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    f.notice(
        LaneNotificationKind::Ready {
            revision: None,
            request_revision: 0,
        },
        "lead",
    );
    f.control_state();
    let before = f.dump();
    let r = f.request("detach", 1, LaneManagementAction::Detach);
    let mut seen = vec![];
    let result = apply_inner(
        f.c(),
        &r,
        &LaneManagementActor::User,
        None,
        None,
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
    assert!(result.is_err());
    assert_eq!(seen, (1..=step).collect::<Vec<_>>());
    assert_eq!(f.dump(), before);
    let result = apply(f.c(), &r, &LaneManagementActor::User, None, 10).unwrap();
    assert_eq!(result.lane.management_revision, 2);
    assert_eq!(result.lane.detached_since_management_revision, Some(2));
}
#[test]
fn rollback_step_1_receipt() {
    rollback(1)
}
#[test]
fn rollback_step_2_validation() {
    rollback(2)
}
#[test]
fn rollback_step_3_management() {
    rollback(3)
}
#[test]
fn rollback_step_4_routing() {
    rollback(4)
}
#[test]
fn rollback_step_5_notifications() {
    rollback(5)
}
#[test]
fn rollback_step_6_close_invalidation() {
    rollback(6)
}
#[test]
fn rollback_step_7_topology_projection() {
    rollback(7)
}
#[test]
fn rollback_step_8_result_before_commit() {
    rollback(8)
}
#[test]
fn actual_commit_failure_rolls_back_all_effects() {
    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    f.control_state();
    let before = f.dump();
    f.c().commit_hook(Some(|| true)).unwrap();
    assert!(
        apply(
            f.c(),
            &f.request("detach", 1, LaneManagementAction::Detach),
            &LaneManagementActor::User,
            None,
            10
        )
        .is_err()
    );
    f.c().commit_hook(None::<fn() -> bool>).unwrap();
    assert_eq!(f.dump(), before);
    assert_eq!(
        f.apply("detach", 1, LaneManagementAction::Detach)
            .lane
            .management_revision,
        2
    );
}
#[test]
fn receipt_replay_after_commit_and_later_transition_returns_original_snapshot() {
    let f = Fixture::new(LanePolicy::Attached);
    let first = f.apply("detach", 1, LaneManagementAction::Detach);
    f.apply(
        "attach",
        2,
        LaneManagementAction::Reattach {
            lead_thread_id: "target".into(),
            expected_lead_root_run_id: "target-root".into(),
        },
    );
    let mut replay = f.apply("detach", 1, LaneManagementAction::Detach);
    assert!(replay.replayed);
    replay.replayed = false;
    assert_eq!(replay, first);
    let request = f.request("detach", 3, LaneManagementAction::Detach);
    assert_eq!(
        apply(f.c(), &request, &LaneManagementActor::User, None, 11).unwrap_err(),
        err(LaneManagementError::OperationIdConflict)
    );
    let old = f.request("detach", 1, LaneManagementAction::Detach);
    assert_eq!(
        apply(
            f.c(),
            &old,
            &LaneManagementActor::Lead {
                thread_id: "lead".into(),
                root_run_id: "lead-root".into()
            },
            None,
            11
        )
        .unwrap_err(),
        err(LaneManagementError::OperationIdConflict)
    );
}
#[test]
fn actor_and_attach_target_fences() {
    let f = Fixture::new(LanePolicy::Attached);
    let r = f.request(
        "policy",
        1,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );
    for (thread, run) in [
        ("thread", "run"),
        ("lead", "child"),
        ("target", "target-root"),
    ] {
        assert_eq!(
            apply(
                f.c(),
                &r,
                &LaneManagementActor::Lead {
                    thread_id: thread.into(),
                    root_run_id: run.into()
                },
                None,
                2
            )
            .unwrap_err(),
            err(LaneManagementError::NotCurrentLead)
        );
    }
    let lead = LaneManagementActor::Lead {
        thread_id: "lead".into(),
        root_run_id: "lead-root".into(),
    };
    assert!(apply(f.c(), &r, &lead, None, 2).is_ok());
    f.apply("detach", 2, LaneManagementAction::Detach);
    let r = f.request(
        "attach",
        3,
        LaneManagementAction::Reattach {
            lead_thread_id: "target".into(),
            expected_lead_root_run_id: "target-root".into(),
        },
    );
    assert_eq!(
        apply(f.c(), &r, &lead, None, 3).unwrap_err(),
        err(LaneManagementError::HumanActionRequired)
    );
    for (guard, error) in [
        (None, LaneManagementError::StaleFamilyRevision),
        (
            Some(LaneAttachGuard {
                pinned: true,
                archived: false,
            }),
            LaneManagementError::LanePinned,
        ),
        (
            Some(LaneAttachGuard {
                pinned: false,
                archived: true,
            }),
            LaneManagementError::LaneArchived,
        ),
    ] {
        assert_eq!(
            apply(f.c(), &r, &LaneManagementActor::User, guard, 3).unwrap_err(),
            err(error)
        );
    }
    let guard = Some(LaneAttachGuard {
        pinned: false,
        archived: false,
    });
    for sql in [
        "UPDATE threads SET project_id='other' WHERE thread_id='target'",
        "UPDATE threads SET project_id=NULL WHERE thread_id IN ('thread','target')",
        "UPDATE threads SET chat_role='Worker' WHERE thread_id='target'",
        "UPDATE threads SET root_run_id='new-root' WHERE thread_id='target'",
        "UPDATE run_contexts SET parent_run_id='lead-root' WHERE run_id='target-root'",
    ] {
        f.c().execute_batch(sql).unwrap();
        assert_eq!(
            apply(f.c(), &r, &LaneManagementActor::User, guard, 3).unwrap_err(),
            err(LaneManagementError::InvalidAttachTarget)
        );
        f.c().execute_batch("UPDATE threads SET project_id='project' WHERE thread_id='thread';UPDATE threads SET project_id='project',chat_role='Orchestrator',root_run_id='target-root' WHERE thread_id='target';UPDATE run_contexts SET parent_run_id=NULL WHERE run_id='target-root'").unwrap();
    }
    for (column, error) in [
        ("pinned", LaneManagementError::LanePinned),
        ("archived", LaneManagementError::LaneArchived),
    ] {
        f.c()
            .execute_batch(&format!(
                "UPDATE threads SET {column}=1 WHERE thread_id='thread'"
            ))
            .unwrap();
        assert_eq!(
            apply(f.c(), &r, &LaneManagementActor::User, guard, 3).unwrap_err(),
            err(error)
        );
        f.c()
            .execute_batch(&format!(
                "UPDATE threads SET {column}=0 WHERE thread_id='thread'"
            ))
            .unwrap();
    }
    let attached = apply(f.c(), &r, &LaneManagementActor::User, guard, 3).unwrap();
    assert_eq!(attached.lane.policy, LanePolicy::Summary);
    assert_eq!(attached.lane.lead_thread_id.as_deref(), Some("target"));
}
#[test]
fn operation_id_bounds_and_revision_race() {
    let f = Fixture::new(LanePolicy::Attached);
    for id in ["".into(), "x".repeat(257), "bad\n".into()] {
        assert_eq!(
            apply(
                f.c(),
                &f.request(&id, 1, LaneManagementAction::Detach),
                &LaneManagementActor::User,
                None,
                2
            )
            .unwrap_err(),
            err(LaneManagementError::InvalidInput)
        );
    }
    f.apply(
        &"x".repeat(256),
        1,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );
    assert_eq!(
        apply(
            f.c(),
            &f.request("loser", 1, LaneManagementAction::Detach),
            &LaneManagementActor::User,
            None,
            2
        )
        .unwrap_err(),
        err(LaneManagementError::StaleManagementRevision)
    );
}
#[test]
fn membership_epoch_topology_projection_are_independent_of_reports_and_policy() {
    let f = Fixture::new(LanePolicy::Detached);
    assert_eq!(
        lane(f.c(), "lane")
            .unwrap()
            .detached_since_management_revision,
        Some(1)
    );
    let a = f.apply(
        "attach",
        1,
        LaneManagementAction::Reattach {
            lead_thread_id: "target".into(),
            expected_lead_root_run_id: "target-root".into(),
        },
    );
    assert_eq!(a.family_topology_revision, 1);
    assert_eq!(a.lane.detached_since_management_revision, None);
    let a = f.apply(
        "policy",
        2,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Attached,
        },
    );
    assert_eq!(a.family_topology_revision, 1);
    assert!(a.projection_pending);
    assert!(ack_projection(f.c(), "lane", 2).is_err());
    ack_projection(f.c(), "lane", 3).unwrap();
    assert!(pending_projections(f.c(), 20).unwrap().is_empty());
    let d = f.apply("detach", 3, LaneManagementAction::Detach);
    assert_eq!(d.family_topology_revision, 2);
    assert_eq!(d.lane.detached_since_management_revision, Some(4));
    assert_eq!(pending_projections(f.c(), 20).unwrap(), vec![d.lane]);
}
#[test]
fn a_lane_moved_to_another_lead_and_detached_there_is_found_again_from_that_lead() {
    let f = Fixture::new(LanePolicy::Attached);
    let found = |lead: &str| -> Vec<String> {
        crate::repo::lanes::detached_lanes_for(f.c(), lead)
            .unwrap()
            .into_iter()
            .map(|lane| lane.lane_id)
            .collect()
    };
    assert!(found("lead").is_empty(), "a managed lane is not detached");

    // Created by "lead", detached, handed to "target", then detached there.
    f.apply("detach-1", 1, LaneManagementAction::Detach);
    assert_eq!(found("lead"), ["lane"]);
    assert!(found("target").is_empty(), "target never managed it");
    f.apply(
        "reattach",
        2,
        LaneManagementAction::Reattach {
            lead_thread_id: "target".into(),
            expected_lead_root_run_id: "target-root".into(),
        },
    );
    assert!(found("lead").is_empty() && found("target").is_empty());
    f.apply("detach-2", 3, LaneManagementAction::Detach);
    assert_eq!(found("target"), ["lane"], "the last lead finds it again");
    assert_eq!(
        found("lead"),
        ["lane"],
        "and so does the thread it came from"
    );
    assert!(found("stranger").is_empty());

    // It can be attached to the last lead again.
    let back = f.apply(
        "reattach-2",
        4,
        LaneManagementAction::Reattach {
            lead_thread_id: "target".into(),
            expected_lead_root_run_id: "target-root".into(),
        },
    );
    assert_eq!(back.lane.lead_thread_id.as_deref(), Some("target"));
    assert!(found("target").is_empty());
}
#[test]
fn policy_routing_preserves_requester_and_keeps_pending_lead_questions_until_detach() {
    let f = Fixture::new(LanePolicy::Attached);
    let before = f.question();
    f.apply(
        "summary",
        1,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );
    let q = crate::repo::user_questions::get(f.c(), "question-q-0")
        .unwrap()
        .unwrap();
    assert_eq!(q.id, before.id);
    assert_eq!(q.run_id, before.run_id);
    assert_eq!(q.root_run_id, before.root_run_id);
    assert_eq!(q.group_title, before.group_title);
    // Summary is lead-managed like Attached: the pending question stays the lead's.
    assert_eq!(q.routing_revision, before.routing_revision);
    assert_eq!(
        q.responder,
        Some(QuestionResponder::Lead {
            thread_id: "lead".into()
        })
    );
    assert_eq!(q.management_revision, Some(2));
    f.apply(
        "attached",
        2,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Attached,
        },
    );
    let q = crate::repo::user_questions::get(f.c(), "question-q-0")
        .unwrap()
        .unwrap();
    assert_eq!(
        q.responder,
        Some(QuestionResponder::Lead {
            thread_id: "lead".into()
        })
    );
    assert_eq!(q.routing_revision, before.routing_revision);
    assert_eq!(q.management_revision, Some(3));
    f.apply("detach", 3, LaneManagementAction::Detach);
    let detached = crate::repo::user_questions::get(f.c(), "question-q-0")
        .unwrap()
        .unwrap();
    assert_eq!(detached.run_id, before.run_id);
    // Only leaving lead management hands the question to the user.
    assert_eq!(detached.responder, Some(QuestionResponder::User));
    assert_eq!(detached.routing_revision, before.routing_revision + 1);
}
#[test]
fn policy_restamps_important_notices_detach_keeps_only_accepted_answer() {
    let f = Fixture::new(LanePolicy::Attached);
    f.question();
    let kinds = vec![
        LaneNotificationKind::Ready {
            revision: None,
            request_revision: 0,
        },
        LaneNotificationKind::Failed {
            episode: "failure".into(),
            revision: None,
        },
        LaneNotificationKind::Closed {
            close_id: "close".into(),
        },
        LaneNotificationKind::Intervention {
            input_id: "input".into(),
        },
    ];
    let mut ids = vec![];
    for kind in kinds {
        ids.push(f.notice(kind, "lead"));
    }
    f.notice(LaneNotificationKind::Milestone, "lead");
    let answer = f.notice(
        LaneNotificationKind::Answer {
            question_id: "question-q-0".into(),
            routing_revision: 2,
        },
        "thread",
    );
    let nudge = f.notice(
        LaneNotificationKind::Nudge {
            episode_id: "ep".into(),
        },
        "thread",
    );
    f.apply(
        "summary",
        1,
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
    );
    let lead = crate::repo::lane_delivery::inbox(f.c(), "lead", "").unwrap();
    // The four important notices and the still-pending question notice; the milestone
    // is Attached-only.
    assert_eq!(lead.len(), 5);
    assert!(lead.iter().all(|n| n.management_revision == 2));
    assert!(
        ids.iter()
            .all(|id| lead.iter().any(|n| &n.notification_id == id))
    );
    let lane = crate::repo::lane_delivery::inbox(f.c(), "thread", "").unwrap();
    assert_eq!(lane.len(), 2);
    assert!(lane.iter().all(|n| n.management_revision == 2));
    f.apply("detach", 2, LaneManagementAction::Detach);
    assert!(
        crate::repo::lane_delivery::inbox(f.c(), "lead", "")
            .unwrap()
            .is_empty()
    );
    let lane = crate::repo::lane_delivery::inbox(f.c(), "thread", "").unwrap();
    assert_eq!(lane.len(), 1);
    assert_eq!(lane[0].notification_id, answer);
    assert_ne!(answer, nudge);
    assert_eq!(lane[0].management_revision, 3);
    f.apply(
        "attach",
        3,
        LaneManagementAction::Reattach {
            lead_thread_id: "target".into(),
            expected_lead_root_run_id: "target-root".into(),
        },
    );
    assert!(
        crate::repo::lane_delivery::inbox(f.c(), "target", "")
            .unwrap()
            .is_empty()
    );
}
// Given: a lead with a withdrawal notice it has not received, or received without its ACK
// When: a person changes the policy again and a second withdrawal is told
// Then: the first keeps its ID, key and change revision; unreceived, both are claimed, and
//       received, the first is acknowledged and only the second is claimed
#[test]
fn a_policy_change_restamps_a_withdrawal_notice_without_renaming_it() {
    for received in [false, true] {
        let f = Fixture::new(LanePolicy::Attached);
        let set = |policy| LaneManagementAction::SetPolicy { policy };
        f.apply("summary", 1, set(ManagedLanePolicy::Summary));
        let first =
            crate::repo::lane_delivery::enqueue(f.c(), Fixture::withdrawal_notice(2)).unwrap();
        if received {
            f.receipt(&first, &Fixture::good_provenance(&first, "lead"));
        }
        f.apply("attached", 2, set(ManagedLanePolicy::Attached));
        let second =
            crate::repo::lane_delivery::enqueue(f.c(), Fixture::withdrawal_notice(3)).unwrap();
        assert_ne!(first, second);
        let LaneClaimResult::<LaneNotification>::Claimed(claim) =
            crate::repo::lane_delivery::claim(
                f.c(),
                LaneClaimRequest {
                    destination_thread_id: "lead".into(),
                    expected_destination_epoch: 0,
                    owner: LaneDeliveryOwner {
                        root_run_id: "lead-root".into(),
                        generation: 1,
                    },
                    token: "claim".into(),
                    now_ns: 20,
                    lease_until_ns: 100,
                    allow_non_waking: true,
                },
            )
            .unwrap()
        else {
            panic!("expected claim");
        };
        let mut claimed: Vec<_> = claim
            .notifications
            .iter()
            .map(|n| n.notification_id.clone())
            .collect();
        claimed.sort();
        let mut expected = if received {
            vec![second.clone()]
        } else {
            vec![first.clone(), second.clone()]
        };
        expected.sort();
        assert_eq!(claimed, expected, "received: {received}");
        assert_eq!(f.state(&first), if received { "acked" } else { "pending" });
        let (key, payload): (String, String) = f
            .c()
            .query_row(
                "SELECT semantic_key,payload FROM lane_notifications WHERE notification_id=?1",
                [&first],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(key, "management_change:2");
        let restamped: LaneNotification = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            restamped,
            LaneNotification {
                notification_id: first.clone(),
                management_revision: 3,
                ..Fixture::withdrawal_notice(2)
            }
        );
        assert_eq!(
            crate::repo::lane_delivery::enqueue(f.c(), Fixture::withdrawal_notice(3)).unwrap(),
            second
        );
        let rows: u64 = f
            .c()
            .query_row("SELECT COUNT(*) FROM lane_notifications", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }
}
#[test]
fn report_cas_rejects_both_old_and_current_detached_revision() {
    let f = Fixture::new(LanePolicy::Attached);
    let report = LaneReportInput {
        status: LaneStatus::Working,
        summary: "working".into(),
        artifact_refs: vec![],
        needs_human: false,
        question_refs: vec![],
        reason_code: None,
        producer: LaneReportProducer::LaneAgent,
        artifact_revision: None,
        failure_episode: None,
    };
    crate::repo::lane_delivery::append_report(f.c(), "lane", 1, report.clone(), 2).unwrap();
    f.apply("detach", 1, LaneManagementAction::Detach);
    for revision in [1, 2] {
        assert!(
            crate::repo::lane_delivery::append_report(f.c(), "lane", revision, report.clone(), 3)
                .is_err()
        );
    }
    assert_eq!(lane(f.c(), "lane").unwrap().latest_report_seq, 1);
    assert_eq!(
        crate::repo::lane_control::current_close(f.c(), "lane").unwrap(),
        None
    );
}
// Given: a lane opened from "lead", then detached and reattached to "target"
// When: the threads each lead opened are listed at every step
// Then: the lane stays listed under its origin and never moves to the lead that manages it now
#[test]
fn a_lane_stays_with_the_thread_that_opened_it_across_detach_and_reattach() {
    let f = Fixture::new(LanePolicy::Attached);
    let opened =
        |origin: &str| crate::repo::lanes::live_thread_ids_opened_from(f.c(), origin).unwrap();
    assert_eq!(opened("lead"), ["thread"]);
    assert!(opened("target").is_empty());

    f.apply("detach", 1, LaneManagementAction::Detach);
    assert_eq!(
        opened("lead"),
        ["thread"],
        "a detached lane is still its origin's"
    );

    f.apply(
        "reattach",
        2,
        LaneManagementAction::Reattach {
            lead_thread_id: "target".into(),
            expected_lead_root_run_id: "target-root".into(),
        },
    );
    assert_eq!(opened("lead"), ["thread"]);
    assert!(opened("target").is_empty(), "the new lead did not open it");
}
#[path = "move_tests.rs"]
mod move_tests;

impl Fixture {
    /// A further supplement of the lead of the lane [`Self::instruction`] started.
    fn queue(&self, operation: &str) -> String {
        use crate::lane_instructions::*;
        let lane = lane(self.c(), "lane").unwrap();
        crate::repo::lane_instructions::apply(
            self.c(),
            &LaneInstructionRequest {
                operation_id: operation.into(),
                lane_id: "lane".into(),
                expected_management_revision: lane.management_revision,
                expected_brief_revision: lane.brief_revision,
                action: LaneInstructionAction::Supplement {
                    message: operation.into(),
                },
            },
            &LaneInstructionActor {
                thread_id: "lead".into(),
                root_run_id: "lead-root".into(),
            },
            4,
        )
        .unwrap()
        .notification_id
        .unwrap()
    }
    /// A second lane of the same lead, whose thread is `thread2`.
    fn other_lane(&self) {
        let mut brief = lane(self.c(), "lane").unwrap().brief;
        brief.objective = "other work".into();
        crate::repo::lanes::create(
            self.c(),
            &NewLane {
                lane_id: "other".into(),
                thread_id: "thread2".into(),
                origin_thread_id: "lead".into(),
                origin_run_id: "lead-root".into(),
                creation_key: "open-other".into(),
                brief,
                start_seed: "seed".into(),
                project_id: Some("project".into()),
                project_root: None,
                title: None,
                at_ns: 1,
            },
        )
        .unwrap();
    }
    fn execute(&self, sql: &str) {
        self.c().execute_batch(sql).unwrap();
    }
    /// The withdrawal notices `destination` has, in row order.
    pub(super) fn withdrawals_told(&self, destination: &str) -> Vec<LaneNotification> {
        self.c()
            .prepare("SELECT payload FROM lane_notifications WHERE destination_thread_id=?1 AND event_kind='instructions_withdrawn' ORDER BY rowid")
            .unwrap()
            .query_map([destination], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|p| parse(&p.unwrap()).unwrap())
            .collect()
    }
    /// Every withdrawal record as (lane, count, cause, change revision, notice, reason).
    fn records(&self) -> Vec<(String, u64, String, u64, String, Option<String>)> {
        self.c()
            .prepare("SELECT lane_id,withdrawn_instructions,cause,change_revision,notice,reason FROM lane_instruction_withdrawals ORDER BY withdrawal_id")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
    /// Every column of the notice `id`, as SQLite holds it.
    fn columns(&self, id: &str) -> Vec<String> {
        self.c()
            .query_row(
                "SELECT * FROM lane_notifications WHERE notification_id=?1",
                [id],
                |r| {
                    (0..r.as_ref().column_count())
                        .map(|i| Ok(format!("{:?}", r.get_ref(i)?)))
                        .collect()
                },
            )
            .unwrap()
    }
    fn revision_of(&self, id: &str) -> u64 {
        self.c()
            .query_row(
                "SELECT management_revision FROM lane_notifications WHERE notification_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }
}

const SUMMARY: LaneManagementAction = LaneManagementAction::SetPolicy {
    policy: ManagedLanePolicy::Summary,
};

fn told(count: u64, revision: u64) -> LaneNotificationKind {
    LaneNotificationKind::InstructionsWithdrawn {
        withdrawn_instructions: count,
        cause: WithdrawalCause::ManagementChange,
        change_revision: revision,
    }
}

// Given: a lane with a received instruction and a queued one
// When: a person changes the policy, and the operation is replayed
// Then: the queued one is withdrawn and the same lead is told once of one; the received one is
//       carried to the new revision, and the replay says the same and queues nothing
#[test]
fn a_persons_policy_change_withdraws_queued_instructions_and_tells_the_same_lead() {
    let f = Fixture::new(LanePolicy::Attached);
    let received = f.instruction();
    f.receipt(&received, &Fixture::good_provenance(&received, "thread"));
    let queued = f.queue("second");

    let result = f.apply("summary", 1, SUMMARY);

    assert_eq!(result.withdrawn_instructions, Some(1));
    assert!(result.local_withdrawal_notice);
    assert_eq!(f.state(&queued), "obsolete");
    assert_eq!(
        (f.state(&received), f.revision_of(&received)),
        ("pending".into(), 2)
    );
    let [notice] = <[_; 1]>::try_from(f.withdrawals_told("lead")).unwrap();
    assert_eq!(notice.kind, told(1, 2));
    assert_eq!((notice.management_revision, notice.report_seq), (2, None));
    assert_eq!(notice.source_thread_id, "thread");

    let replay = f.apply("summary", 1, SUMMARY);
    assert!(replay.replayed);
    assert_eq!(replay.withdrawn_instructions, Some(1));
    assert!(!replay.local_withdrawal_notice);
    assert_eq!(f.withdrawals_told("lead").len(), 1);
    assert!(f.records().is_empty());
}

// Given: queued instructions whose notices name a plain row, an unknown kind and another
//        destination, a received one, and one the tombstone fence keeps
// When: a person changes the policy
// Then: every queued ledger row that can be updated is withdrawn, whatever its columns
#[test]
fn a_management_change_withdraws_every_queued_ledger_row_whatever_its_columns() {
    let f = Fixture::new(LanePolicy::Attached);
    let plain = f.instruction();
    let unknown = f.queue("unknown");
    let astray = f.queue("astray");
    let received = f.queue("received");
    let fenced = f.queue("fenced");
    f.receipt(&received, &Fixture::good_provenance(&received, "thread"));
    f.execute(&format!(
        "UPDATE lane_notifications SET event_kind='future_kind' WHERE notification_id='{unknown}';
         UPDATE lane_notifications SET destination_thread_id='lead' WHERE notification_id='{astray}';
         UPDATE lane_notifications SET destination_thread_id='gone' WHERE notification_id='{fenced}';
         INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('gone','gone',5);"
    ));

    let result = f.apply("summary", 1, SUMMARY);

    assert_eq!(result.withdrawn_instructions, Some(3));
    for id in [&plain, &unknown, &astray] {
        assert_eq!(f.state(id), "obsolete", "{id}");
    }
    assert_eq!(
        (f.state(&received), f.revision_of(&received)),
        ("pending".into(), 2)
    );
    assert_eq!(
        (f.state(&fenced), f.revision_of(&fenced)),
        ("pending".into(), 1)
    );
    let [notice] = <[_; 1]>::try_from(f.withdrawals_told("lead")).unwrap();
    assert_eq!(notice.kind, told(3, 2));
}

// Given: a queued instruction of one lane whose notice's lane column names another lane
// When: each lane's policy is changed
// Then: only the change of its ledger lane withdraws it, and a deleted lane that the column
//       names keeps the row and its claim untouched
#[test]
fn a_ledger_row_is_withdrawn_only_by_a_change_of_its_own_lane() {
    let f = Fixture::new(LanePolicy::Attached);
    f.other_lane();
    let plain = f.instruction();
    let astray = f.queue("astray");
    f.execute(&format!(
        "UPDATE lane_notifications SET lane_id='other' WHERE notification_id='{astray}';"
    ));

    let mut request = f.request("other-summary", 1, SUMMARY);
    request.lane_id = "other".into();
    let other = apply(f.c(), &request, &LaneManagementActor::User, None, 10).unwrap();
    assert_eq!(other.withdrawn_instructions, None);
    assert_eq!(
        (f.state(&astray), f.revision_of(&astray)),
        ("pending".into(), 1)
    );

    let own = f.apply("summary", 1, SUMMARY);
    assert_eq!(own.withdrawn_instructions, Some(2));
    assert_eq!(f.state(&plain), "obsolete");
    assert_eq!(f.state(&astray), "obsolete");
    let [notice] = <[_; 1]>::try_from(f.withdrawals_told("lead")).unwrap();
    assert_eq!(notice.kind, told(2, 2));

    // The same destination has a sound answer, which the change carries.
    let f = Fixture::new(LanePolicy::Attached);
    f.other_lane();
    f.question();
    let answer = f.notice(
        LaneNotificationKind::Answer {
            question_id: "question-q-0".into(),
            routing_revision: 1,
        },
        "thread",
    );
    let fenced = f.instruction();
    f.execute(&format!(
        "UPDATE lane_notifications SET lane_id='other', claim_epoch=5 WHERE notification_id='{fenced}';
         INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('thread2','thread2',5);"
    ));
    let before = f.columns(&fenced);

    let result = f.apply("summary", 1, SUMMARY);

    assert_eq!(result.withdrawn_instructions, None);
    assert_eq!(
        (f.state(&answer), f.revision_of(&answer)),
        ("pending".into(), 2)
    );
    assert_eq!(f.columns(&fenced), before);
}

// Given: a lane with a queued instruction
// When: its own lead changes the policy
// Then: the result counts the withdrawal and the lead is sent no notice
#[test]
fn a_leads_own_policy_change_counts_the_withdrawal_and_queues_nothing() {
    let f = Fixture::new(LanePolicy::Attached);
    let queued = f.instruction();
    let lead = LaneManagementActor::Lead {
        thread_id: "lead".into(),
        root_run_id: "lead-root".into(),
    };

    let result = apply(f.c(), &f.request("summary", 1, SUMMARY), &lead, None, 10).unwrap();

    assert_eq!(result.withdrawn_instructions, Some(1));
    assert!(!result.local_withdrawal_notice);
    assert_eq!(f.state(&queued), "obsolete");
    assert!(f.withdrawals_told("lead").is_empty());
    assert!(f.records().is_empty());
}

// Given: a lane with no queued instruction
// When: a person changes the policy
// Then: the result serializes with the fields it had before
#[test]
fn a_change_that_withdraws_nothing_keeps_the_result_as_before() {
    let f = Fixture::new(LanePolicy::Attached);

    let result = f.apply("summary", 1, SUMMARY);

    assert_eq!(result.withdrawn_instructions, None);
    let value = serde_json::to_value(&result).unwrap();
    let mut fields: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "changed",
            "family_topology_revision",
            "lane",
            "operation_id",
            "projection_pending",
            "replayed",
        ]
    );
}

// Given: a lane with a queued instruction
// When: a person detaches it
// Then: it is withdrawn and, with no lead to tell, a record is kept
#[test]
fn a_detach_withdraws_and_keeps_a_record_when_no_lead_is_left() {
    let f = Fixture::new(LanePolicy::Attached);
    let queued = f.instruction();

    let result = f.apply("detach", 1, LaneManagementAction::Detach);

    assert_eq!(result.withdrawn_instructions, Some(1));
    assert!(!result.local_withdrawal_notice);
    assert_eq!(f.state(&queued), "obsolete");
    assert_eq!(
        f.records(),
        [(
            "lane".into(),
            1,
            "management_change".into(),
            2,
            "unreachable".into(),
            Some("the lane has no lead".into())
        )]
    );
}

// Given: a queued instruction this build cannot read, match or place at the lane's revision
// When: a person changes the policy, or detaches the lane
// Then: the change succeeds and withdraws it
#[test]
fn a_policy_change_or_detach_withdraws_an_unreceived_instruction_it_cannot_read() {
    for damage in [
        "payload='not json'",
        "payload=json_set(payload,'$.added',1)",
        "management_revision=7",
    ] {
        for action in [SUMMARY, LaneManagementAction::Detach] {
            let f = Fixture::new(LanePolicy::Attached);
            let queued = f.instruction();
            f.execute(&format!(
                "UPDATE lane_notifications SET {damage} WHERE notification_id='{queued}';"
            ));

            let result = f.apply("change", 1, action);

            assert_eq!(result.withdrawn_instructions, Some(1), "{damage}");
            assert_eq!(f.state(&queued), "obsolete", "{damage}");
        }
    }
}

// Given: a queued instruction, and a lead that was deleted or a notice that cannot be written
// When: a person changes the policy
// Then: the change succeeds, withdraws it and keeps a record of why the lead was not told
#[test]
fn a_withdrawal_whose_lead_cannot_be_told_is_recorded() {
    for (fault, reason) in [
        (
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('lead','lead',5);",
            "the lead's thread was deleted",
        ),
        (
            "CREATE TRIGGER fail_withdrawal BEFORE INSERT ON lane_notifications WHEN NEW.event_kind='instructions_withdrawn' BEGIN SELECT RAISE(ABORT,'injected'); END;",
            "the notice could not be written",
        ),
    ] {
        let f = Fixture::new(LanePolicy::Attached);
        let queued = f.instruction();
        f.execute(fault);

        let result = f.apply("summary", 1, SUMMARY);

        assert_eq!(result.withdrawn_instructions, Some(1), "{reason}");
        assert!(!result.local_withdrawal_notice, "{reason}");
        assert_eq!(f.state(&queued), "obsolete", "{reason}");
        assert!(f.withdrawals_told("lead").is_empty(), "{reason}");
        assert_eq!(
            f.records(),
            [(
                "lane".into(),
                1,
                "management_change".into(),
                2,
                "unreachable".into(),
                Some(reason.into())
            )]
        );
    }
}
