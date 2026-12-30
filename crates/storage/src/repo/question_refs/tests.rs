//! Creation with references and replacement, on a real database behind the single writer.
use event_bus::{
    AnswerOrigin, LaneBrief, LanePolicy, LaneReportProducer, LaneStatus, QuestionPrompt,
    UserQuestion,
};
use rusqlite::{Connection, Transaction, TransactionBehavior, params, types::Value};

use crate::conversation_plan::{PlanOperation, PlanUpdate};
use crate::handoffs::{HandoffReceipt, HandoffState};
use crate::lane_delivery::{
    LaneDeliveryBinding, LaneQuestionCreated, QuestionCapacity, QuestionRequester,
};
use crate::lane_management::{LaneManagementAction, LaneManagementActor, LaneManagementRequest};
use crate::lanes::{LaneReportInput, NewLane};
use crate::pull_requests::{LinkPullRequest, PullRequestKey};
use crate::question_refs::{
    AskExtras, AskRef, CreatedGroup, QuestionRefOrigin, QuestionRefRejection, QuestionRefTarget,
    SupersedeRejection,
};
use crate::ref_targets::{RefTargetFacts, RefTargetKey, RefTargetMiss};
use crate::threads::ThreadUpsert;
use crate::{Database, GroupAnswerItem, Storage, StorageConfig, StorageError, StorageHandle};

const ARTIFACT: &str = "artifact-0123456789abcdef0123456789abcdef";

struct Fixture {
    _dir: tempfile::TempDir,
    config: StorageConfig,
    storage: Storage,
}

/// The conversation `lead` (run `lead-root`) with a lane it manages (`lane-1`, thread
/// `thread-1`, run `run-1`), and an unrelated conversation `other` (run `other-root`).
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("refs.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let fixture = Self {
            _dir: dir,
            config,
            storage,
        };
        fixture.thread("lead", "lead-root");
        fixture.thread("other", "other-root");
        fixture.lane(1, "lead", LanePolicy::Attached);
        fixture
    }

    fn h(&self) -> StorageHandle {
        self.storage.handle()
    }

    fn db(&self) -> Database {
        Database::open(&self.config).unwrap()
    }

    fn sql(&self) -> Connection {
        let conn = Connection::open(&self.config.db_path).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn
    }

    fn thread(&self, thread: &str, run: &str) {
        self.h()
            .upsert_threads_host(&[ThreadUpsert {
                thread_id: thread.into(),
                root_run_id: Some(run.into()),
                ..Default::default()
            }])
            .unwrap();
        self.bind_run(thread, run);
    }

    /// The run→thread binding a saved run context records.
    fn bind_run(&self, thread: &str, run: &str) {
        self.sql()
            .execute(
                "INSERT OR IGNORE INTO thread_runs(run_id,thread_id,root_run_id,depth) VALUES (?1,?2,?1,0)",
                [run, thread],
            )
            .unwrap();
    }

    fn lane(&self, n: u32, lead: &str, policy: LanePolicy) {
        self.h()
            .create_lane(NewLane {
                lane_id: format!("lane-{n}"),
                thread_id: format!("thread-{n}"),
                origin_thread_id: lead.into(),
                origin_run_id: format!("{lead}-root"),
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
            })
            .unwrap();
        self.thread(&format!("thread-{n}"), &format!("run-{n}"));
    }

    fn detach(&self, n: u32) {
        self.h()
            .apply_lane_management_transition(
                LaneManagementRequest {
                    operation_id: format!("detach-{n}"),
                    lane_id: format!("lane-{n}"),
                    expected_management_revision: 1,
                    action: LaneManagementAction::Detach,
                },
                LaneManagementActor::User,
                None,
                2,
            )
            .unwrap();
    }

    fn report(&self, n: u32) -> u64 {
        self.h()
            .append_lane_report(
                &format!("lane-{n}"),
                1,
                LaneReportInput {
                    status: LaneStatus::Working,
                    summary: "progress".into(),
                    artifact_refs: vec![],
                    needs_human: false,
                    question_refs: vec![],
                    reason_code: None,
                    producer: LaneReportProducer::LaneAgent,
                    artifact_revision: None,
                    failure_episode: None,
                },
                2,
            )
            .unwrap();
        self.db()
            .lane(&format!("lane-{n}"))
            .unwrap()
            .unwrap()
            .latest_report_seq
    }

    fn task(&self, thread: &str) -> String {
        self.h()
            .update_conversation_plan(PlanUpdate {
                thread_id: thread.into(),
                expected_revision: 0,
                source_run_id: None,
                operations: vec![PlanOperation::Add {
                    client_ref: "task".into(),
                    parent: None,
                    position: None,
                    title: "ship it".into(),
                    description: None,
                    weight: None,
                    status: None,
                }],
            })
            .unwrap()
            .created[0]
            .1
            .clone()
    }

    fn artifact(&self, id: &str, thread: &str) {
        self.sql()
            .execute(
                "INSERT INTO artifact_refs(artifact_id,sha256,thread_id,run_id,recorded_at_ns) VALUES (?1,'sha',?2,'run',1)",
                [id, thread],
            )
            .unwrap();
    }

    fn pull(&self, thread: &str, number: u64) {
        self.h()
            .link_pull_request(LinkPullRequest {
                thread_id: thread.into(),
                key: key(number),
                expected_revision: 0,
                at_ns: 1,
            })
            .unwrap();
    }

    fn ask(&self, questions: &[UserQuestion]) {
        self.h().create_user_questions(questions.to_vec()).unwrap();
    }

    fn create(
        &self,
        thread: &str,
        questions: &[UserQuestion],
        refs: Vec<AskRef>,
        supersedes: Option<&str>,
    ) -> Result<CreatedGroup, StorageError> {
        self.h().create_user_question_group(
            questions.to_vec(),
            Some(AskExtras {
                asking_thread: thread.into(),
                caller_run: questions[0].run_id.clone(),
                refs: refs
                    .into_iter()
                    .map(|named| (named, QuestionRefOrigin::Lead))
                    .collect(),
                supersedes: supersedes.map(Into::into),
                wake: None,
            }),
        )
    }

    fn answer(&self, questions: &[UserQuestion]) -> Result<(), StorageError> {
        self.h()
            .answer_user_question_group(
                &questions[0].group_id,
                &questions
                    .iter()
                    .map(|question| GroupAnswerItem {
                        question_id: question.id.clone(),
                        answer: "yes".into(),
                        expected_routing_revision: None,
                    })
                    .collect::<Vec<_>>(),
                &AnswerOrigin::Host {
                    channel: Default::default(),
                },
                &[],
            )
            .map(drop)
    }

    /// Every row of every table, to show that a refused call changed nothing.
    fn dump(&self) -> Vec<String> {
        let conn = self.sql();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'memory_fts%' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut rows = Vec::new();
        for table in tables {
            let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = statement.column_count();
            let mut found = statement.query([]).unwrap();
            while let Some(row) = found.next().unwrap() {
                let values: Vec<Value> = (0..columns).map(|i| row.get(i).unwrap()).collect();
                rows.push(format!("{table}: {values:?}"));
            }
        }
        rows.sort();
        rows
    }

    fn count(&self, table: &str) -> i64 {
        self.sql()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

fn key(number: u64) -> PullRequestKey {
    PullRequestKey::github("owner/repo", number).unwrap()
}

/// One `ask_user` call of `count` questions by `run`.
fn group(run: &str, nonce: &str, count: usize) -> Vec<UserQuestion> {
    UserQuestion::new_group(
        nonce,
        run,
        run,
        &format!("chat:Orchestrator:{run}"),
        "choose scope",
        7,
        (0..count)
            .map(|i| QuestionPrompt {
                heading: format!("scope {i}"),
                body: format!("choose scope {i}"),
                options: vec![],
                blocking: false,
            })
            .collect(),
    )
}

fn rejected(result: Result<CreatedGroup, StorageError>) -> SupersedeRejection {
    match result {
        Err(StorageError::Supersede(reason)) => reason,
        other => panic!("expected a refused replacement, got {other:?}"),
    }
}

mod wake;

#[test]
fn a_replacement_closes_the_old_group_and_stores_the_new_one_with_its_refs() {
    let f = Fixture::new();
    f.artifact(ARTIFACT, "lead");
    f.pull("lead", 7);
    let task = f.task("lead");
    let seq = f.report(1);
    let old = group("lead-root", "old", 2);
    f.ask(&old);

    let new = group("lead-root", "new", 3);
    let created = f
        .create(
            "lead",
            &new,
            vec![
                AskRef::LaneReport {
                    lane_id: "lane-1".into(),
                    seq,
                },
                AskRef::Artifact {
                    id: ARTIFACT.into(),
                },
                AskRef::PullRequest { key: key(7) },
                AskRef::PlanTask {
                    task_id: task.clone(),
                },
                AskRef::Run {
                    run_id: "run-1".into(),
                },
            ],
            Some(&old[0].group_id),
        )
        .unwrap();

    assert_eq!(created.questions.len(), 3);
    assert_eq!(
        created
            .replaced
            .iter()
            .map(|question| (question.id.clone(), question.cancelled))
            .collect::<Vec<_>>(),
        old.iter()
            .map(|question| (question.id.clone(), true))
            .collect::<Vec<_>>()
    );
    let db = f.db();
    let stored = db.question_group_refs(&new[0].group_id).unwrap();
    assert_eq!((stored.skipped, stored.beyond), (0, false));
    assert_eq!(
        stored
            .refs
            .iter()
            .map(|entry| (entry.position, entry.origin, entry.target.clone()))
            .collect::<Vec<_>>(),
        [
            QuestionRefTarget::LaneReport {
                lane_id: "lane-1".into(),
                seq
            },
            QuestionRefTarget::Artifact {
                id: ARTIFACT.into(),
                owner_thread: "lead".into()
            },
            QuestionRefTarget::PullRequest {
                repo: "owner/repo".into(),
                number: 7,
                link_id: 1
            },
            QuestionRefTarget::PlanTask { task_id: task },
            QuestionRefTarget::Run {
                run_id: "run-1".into()
            },
        ]
        .into_iter()
        .zip(0..)
        .map(|(target, position)| (position, QuestionRefOrigin::Lead, target))
        .collect::<Vec<_>>()
    );
    let rows = db.question_supersessions_lenient("lead").unwrap();
    assert_eq!(rows.skipped, 0);
    assert_eq!(rows.value.len(), 1);
    assert_eq!(
        (
            rows.value[0].old_group.as_str(),
            rows.value[0].new_group.as_str(),
            rows.value[0].replaced_created_at_ns
        ),
        (old[0].group_id.as_str(), new[0].group_id.as_str(), 7)
    );
    assert!(
        db.question_supersessions_lenient("other")
            .unwrap()
            .value
            .is_empty()
    );
}

#[test]
fn every_lookup_is_a_search() {
    let db = Database::open_in_memory().unwrap();
    let live = crate::repo::lanes::LIVE;
    for (table, sql) in [
        ("user_question_refs", super::GROUP_REFS_SQL.to_owned()),
        ("user_question_wake", super::WAKE_SUMMARY_SQL.to_owned()),
        // The plan names the alias of `reminders`.
        ("r", crate::repo::reminders::get_sql()),
        (
            "user_question_supersessions",
            super::SUPERSESSIONS_SQL.to_owned(),
        ),
        (
            "lanes",
            format!("SELECT * FROM lanes WHERE thread_id = ?1 AND {live}"),
        ),
        (
            "artifact_refs",
            crate::repo::ref_targets::ARTIFACT_OWNER_SQL.to_owned(),
        ),
        (
            "conversation_plan_nodes",
            crate::repo::conversation_plan::PLAN_NODE_SQL.to_owned(),
        ),
        (
            "lane_handoff_questions",
            crate::repo::user_questions::TRANSFER_SQL.to_owned(),
        ),
        (
            "user_questions",
            crate::repo::user_questions::SUPERSEDE_MEMBERS_SQL.to_owned(),
        ),
    ] {
        let mut statement = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let parameters = vec![Value::Text("x".into()); statement.parameter_count()];
        let plan: Vec<String> = statement
            .query_map(rusqlite::params_from_iter(parameters), |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.starts_with(&format!("SEARCH {table}"))),
            "{table}: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|step| step.starts_with(&format!("SCAN {table}"))),
            "{table}: {plan:?}"
        );
    }
}

#[test]
fn each_target_is_found_or_missed_by_name_inside_a_transaction_and_a_snapshot() {
    let f = Fixture::new();
    f.lane(2, "lead", LanePolicy::Attached);
    f.lane(3, "other", LanePolicy::Attached);
    let seq = f.report(1);
    f.report(2);
    f.report(3);
    f.detach(2);
    let task = f.task("lead");
    let foreign = f.task("other");

    let report = |lane: &str, seq: u64| RefTargetKey::LaneReport {
        lane_id: lane.into(),
        seq,
    };
    let task_key = |task_id: &str| RefTargetKey::PlanTask {
        task_id: task_id.into(),
    };
    let run = |run_id: &str| RefTargetKey::Run {
        run_id: run_id.into(),
    };
    let check = |conn: &Connection| {
        let find = |target: &RefTargetKey| crate::repo::ref_targets::check(conn, "lead", target);
        let Ok(RefTargetFacts::LaneReport {
            lane_thread_id,
            report: found,
        }) = find(&report("lane-1", seq))?
        else {
            panic!("the managed lane's report");
        };
        assert_eq!(
            (lane_thread_id.as_str(), found.report_seq),
            ("thread-1", seq)
        );
        let Ok(RefTargetFacts::PlanTask { title, status }) = find(&task_key(&task))? else {
            panic!("the conversation's task");
        };
        assert_eq!((title.as_str(), status.is_some()), ("ship it", true));
        for (run_id, thread) in [("lead-root", "lead"), ("run-1", "thread-1")] {
            assert_eq!(
                find(&run(run_id))?,
                Ok(RefTargetFacts::Run {
                    thread_id: thread.into()
                })
            );
        }
        for (target, miss) in [
            (report("lane-2", 1), RefTargetMiss::OutOfScope),
            (report("lane-3", 1), RefTargetMiss::OutOfScope),
            (run("run-2"), RefTargetMiss::OutOfScope),
            (run("other-root"), RefTargetMiss::OutOfScope),
            (report("lane-1", seq + 1), RefTargetMiss::Absent),
            (report("lane-9", 1), RefTargetMiss::Absent),
            (task_key(&foreign), RefTargetMiss::Absent),
            (task_key("unknown"), RefTargetMiss::Absent),
            (run("unknown"), RefTargetMiss::Absent),
        ] {
            assert_eq!(find(&target)?.err(), Some(miss), "{target:?}");
        }
        Ok::<_, StorageError>(())
    };
    let db = f.db();
    check(&db.conn).unwrap();
    db.read_snapshot(|db| check(&db.conn)).unwrap();
    let write = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate).unwrap();
    check(&db.conn).unwrap();
    write.rollback().unwrap();

    // Reports are immutable, so the damaged one is appended beside the healthy one.
    f.sql()
        .execute_batch(
            "CREATE TEMP TABLE damaged AS SELECT * FROM lane_reports WHERE lane_id='lane-1';
             UPDATE damaged SET report_seq = report_seq + 1, summary = x'ff00';
             INSERT INTO lane_reports SELECT * FROM damaged;",
        )
        .unwrap();
    let error = db
        .ref_target("lead", &report("lane-1", seq + 1))
        .unwrap_err();
    assert!(error.is_data_decode_error(), "{error:?}");
}

#[test]
fn a_refused_ref_stores_nothing_and_names_only_its_position_and_kind() {
    let f = Fixture::new();
    f.artifact(ARTIFACT, "other");
    let before = f.dump();
    let result = f.create(
        "lead",
        &group("lead-root", "new", 1),
        vec![
            AskRef::Run {
                run_id: "lead-root".into(),
            },
            AskRef::Artifact {
                id: ARTIFACT.into(),
            },
        ],
        None,
    );
    let error = result.unwrap_err();
    assert!(
        matches!(
            error,
            StorageError::QuestionRef {
                index: 1,
                kind: "artifact",
                reason: QuestionRefRejection::OutOfScopeOrMissing,
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "question ref 2 (artifact) is out of scope or missing"
    );
    assert_eq!(f.dump(), before);
}

#[test]
fn a_group_is_replaced_only_by_its_own_conversation_and_while_pending() {
    let f = Fixture::new();
    let replace = |thread: &str, run: &str, old: &str| {
        let before = f.dump();
        let result = rejected(f.create(thread, &group(run, "next", 1), vec![], Some(old)));
        assert_eq!(f.dump(), before, "{thread}/{run}");
        result
    };

    // (a) A run that inherited the group within the same thread may replace it.
    let inherited = group("lead-root", "inherited", 2);
    f.ask(&inherited);
    f.bind_run("lead", "lead-next");
    let ids: Vec<_> = inherited.iter().map(|q| q.id.clone()).collect();
    f.h()
        .bind_user_questions("lead-root", "lead-next", &ids)
        .unwrap();
    f.create(
        "lead",
        &group("lead-next", "successor", 1),
        vec![],
        Some(&inherited[0].group_id),
    )
    .unwrap();
    // (g) It cannot be replaced twice.
    assert_eq!(
        replace("lead", "lead-root", &inherited[0].group_id),
        SupersedeRejection::Closed
    );

    // (d) Another thread's answered group reads as absent, not answered.
    let foreign = group("other-root", "foreign", 1);
    f.ask(&foreign);
    f.answer(&foreign).unwrap();
    assert_eq!(
        replace("lead", "lead-root", &foreign[0].group_id),
        SupersedeRejection::NotFound
    );
    assert_eq!(
        replace("lead", "lead-root", "qgroup-unknown"),
        SupersedeRejection::NotFound
    );

    // (f) Answered, wholly or partly.
    let answered = group("lead-root", "answered", 2);
    f.ask(&answered);
    f.answer(&answered).unwrap();
    assert_eq!(
        replace("lead", "lead-root", &answered[0].group_id),
        SupersedeRejection::Answered
    );
    let partly = group("lead-root", "partly", 2);
    f.ask(&partly);
    f.sql()
        .execute(
            "UPDATE user_questions SET answered=1, payload=json_set(payload,'$.answer','yes') WHERE id=?1",
            [&partly[1].id],
        )
        .unwrap();
    assert_eq!(
        replace("lead", "lead-root", &partly[0].group_id),
        SupersedeRejection::Answered
    );

    // (e) Rows that disagree with their payload read as absent.
    for (nonce, forge) in [
        ("rowrun", "run_id='other-root'"),
        ("rowroot", "root_run_id='other-root'"),
        (
            "payloadid",
            "payload=json_set(payload,'$.id','question-payloadid-4')",
        ),
        ("slot", "id='question-slot-4'"),
    ] {
        let forged = group("lead-root", nonce, 1);
        f.ask(&forged);
        f.sql()
            .execute(
                &format!("UPDATE user_questions SET {forge} WHERE id=?1"),
                [&forged[0].id],
            )
            .unwrap();
        assert_eq!(
            replace("lead", "lead-root", &forged[0].group_id),
            SupersedeRejection::NotFound,
            "{nonce}"
        );
    }

    // (i) A group with a missing member.
    let torn = group("lead-root", "torn", 2);
    f.ask(&torn);
    f.sql()
        .execute("DELETE FROM user_questions WHERE id=?1", [&torn[1].id])
        .unwrap();
    assert_eq!(
        replace("lead", "lead-root", &torn[0].group_id),
        SupersedeRejection::NotFound
    );
}

#[test]
fn a_transferred_group_is_replaced_by_neither_side() {
    let f = Fixture::new();
    let transferred = group("lead-root", "transfer", 1);
    f.ask(&transferred);
    let target_thread = event_bus::escalation_thread_id("target-run");
    f.thread(&target_thread, "target-run");
    f.h()
        .reserve_handoff(HandoffReceipt {
            source_run_id: "lead-root".into(),
            source_incarnation: "incarnation".into(),
            target_run_id: "target-run".into(),
            lane_id: "lane-target".into(),
            request_json: "request".into(),
            state: HandoffState::Preparing,
            goal_json: None,
        })
        .unwrap();
    f.h()
        .prepare_handoff_questions("lead-root".into(), "incarnation".into())
        .unwrap();
    let check = || {
        for (thread, run) in [
            ("lead", "lead-root"),
            (target_thread.as_str(), "target-run"),
        ] {
            let before = f.dump();
            assert_eq!(
                rejected(f.create(
                    thread,
                    &group(run, "next", 1),
                    vec![],
                    Some(&transferred[0].group_id),
                )),
                SupersedeRejection::NotFound,
                "{thread}"
            );
            assert_eq!(f.dump(), before);
        }
    };
    // (b) Prepared, then (c) committed.
    check();
    let advance = |from, to| {
        f.h()
            .advance_handoff("lead-root".into(), "incarnation".into(), from, to, None)
            .unwrap();
    };
    advance(HandoffState::Preparing, HandoffState::Prepared);
    advance(HandoffState::Prepared, HandoffState::Committed);
    check();
}

#[test]
fn a_lane_routed_group_is_never_replaced() {
    let f = Fixture::new();
    let routed = group("run-1", "routed", 1);
    let requester = QuestionRequester {
        run_id: "run-1".into(),
        root_run_id: "run-1".into(),
        thread_id: "thread-1".into(),
    };
    f.h()
        .create_lane_questions(
            "lane-1".into(),
            routed.clone(),
            requester.clone(),
            LaneDeliveryBinding::Unbound,
            2,
        )
        .unwrap();
    let before = f.dump();
    assert_eq!(
        rejected(f.create(
            "thread-1",
            &group("run-1", "next", 1),
            vec![],
            Some(&routed[0].group_id),
        )),
        SupersedeRejection::LaneRouted
    );
    let refused = f.h().create_lane_question_group(
        "lane-1".into(),
        group("run-1", "lane-next", 1),
        requester,
        LaneDeliveryBinding::Unbound,
        3,
        Some(AskExtras {
            asking_thread: "thread-1".into(),
            caller_run: "run-1".into(),
            refs: vec![],
            supersedes: Some(routed[0].group_id.clone()),
            wake: None,
        }),
    );
    assert!(matches!(
        refused,
        Err(StorageError::Supersede(SupersedeRejection::LaneRouted))
    ));
    assert_eq!(f.dump(), before);
}

#[test]
fn a_replacement_frees_the_old_groups_capacity_and_rolls_back_as_one() {
    let f = Fixture::new();
    let fill = |from: usize, count: usize| {
        for i in from..from + count {
            f.ask(&group("lead-root", &format!("fill{i}"), 1));
        }
    };
    let old = group("lead-root", "old", 3);
    f.ask(&old);
    fill(0, 29);
    // 32 pending: replacing three by three fits.
    f.create(
        "lead",
        &group("lead-root", "new", 3),
        vec![],
        Some(&old[0].group_id),
    )
    .unwrap();

    // 31 pending: replacing one by three does not.
    let single = group("lead-root", "fill0", 1);
    f.sql()
        .execute("DELETE FROM user_questions WHERE id=?1", [&single[0].id])
        .unwrap();
    let before = f.dump();
    let small = group("lead-root", "fill1", 1);
    let refused = f.create(
        "lead",
        &group("lead-root", "larger", 3),
        vec![],
        Some(&small[0].group_id),
    );
    assert!(
        matches!(
            refused,
            Err(StorageError::QuestionCapacity(QuestionCapacity::Requester))
        ),
        "{refused:?}"
    );
    assert_eq!(f.dump(), before);

    // The new group reuses a third group's IDs, so it fails after the old one is closed.
    let third = group("lead-root", "fill2", 1);
    let target = group("lead-root", "fill3", 1);
    let failed = f.create(
        "lead",
        &third,
        vec![AskRef::Run {
            run_id: "lead-root".into(),
        }],
        Some(&target[0].group_id),
    );
    assert!(failed.is_err());
    assert_eq!(f.dump(), before);
    assert_eq!(
        (
            f.count("user_question_refs"),
            f.count("user_question_supersessions")
        ),
        (0, 1)
    );
}

#[test]
fn a_lane_group_over_capacity_stores_only_its_diagnostic() {
    let f = Fixture::new();
    for i in 0..32 {
        f.ask(&group("run-1", &format!("fill{i}"), 1));
    }
    let requester = QuestionRequester {
        run_id: "run-1".into(),
        root_run_id: "run-1".into(),
        thread_id: "thread-1".into(),
    };
    let created = f
        .h()
        .create_lane_question_group(
            "lane-1".into(),
            group("run-1", "over", 1),
            requester,
            LaneDeliveryBinding::Unbound,
            3,
            Some(AskExtras {
                asking_thread: "thread-1".into(),
                caller_run: "run-1".into(),
                refs: vec![(
                    AskRef::Run {
                        run_id: "run-1".into(),
                    },
                    QuestionRefOrigin::Lead,
                )],
                supersedes: None,
                wake: None,
            }),
        )
        .unwrap();
    assert!(matches!(created, LaneQuestionCreated::CapacityBlocked(_)));
    assert_eq!(f.count("user_question_refs"), 0);
    assert_eq!(f.count("user_questions"), 32);
}

#[test]
fn an_answer_and_a_replacement_cannot_both_commit() {
    let f = Fixture::new();
    let first = group("lead-root", "first", 1);
    f.ask(&first);
    f.answer(&first).unwrap();
    assert_eq!(
        rejected(f.create(
            "lead",
            &group("lead-root", "late", 1),
            vec![],
            Some(&first[0].group_id)
        )),
        SupersedeRejection::Answered
    );

    let second = group("lead-root", "second", 1);
    f.ask(&second);
    f.create(
        "lead",
        &group("lead-root", "replacement", 1),
        vec![],
        Some(&second[0].group_id),
    )
    .unwrap();
    assert!(matches!(
        f.answer(&second),
        Err(StorageError::QuestionCancelled)
    ));
}

#[test]
fn an_unreadable_ref_fails_alone_and_reads_stop_at_the_cap() {
    let f = Fixture::new();
    let asked = group("lead-root", "asked", 1);
    f.ask(&asked);
    let insert = |position: u32, target: &str, origin: &str| {
        f.sql()
            .execute(
                "INSERT OR REPLACE INTO user_question_refs(first_question_id,position,kind,target,origin) VALUES (?1,?2,'run',?3,?4)",
                params![asked[0].id, position, target, origin],
            )
            .unwrap();
    };
    let healthy = r#"{"run_id":"lead-root"}"#;
    let read = || {
        let found = f.db().question_group_refs(&asked[0].group_id).unwrap();
        (
            found.refs.iter().map(|r| r.position).collect::<Vec<_>>(),
            found.skipped,
            found.beyond,
        )
    };

    insert(0, healthy, "lead");
    insert(1, r#"{"run_id":1}"#, "lead");
    insert(2, healthy, "lead");
    assert_eq!(read(), (vec![0, 2], 1, false));
    insert(1, healthy, "someone");
    assert_eq!(read(), (vec![0, 2], 1, false));

    for position in 0..18 {
        insert(position, healthy, "lead");
    }
    insert(1, r#"{"run_id":1}"#, "lead");
    let capped = (std::iter::once(0).chain(2..16).collect::<Vec<_>>(), 1, true);
    assert_eq!(read(), capped);
    // The seventeenth row and later are never decoded.
    insert(16, r#"{"run_id":1}"#, "lead");
    assert_eq!(read(), capped);

    f.sql()
        .execute(
            "UPDATE lanes SET updated_at_ns = 'x' WHERE lane_id='lane-1'",
            [],
        )
        .unwrap();
    let error = f.db().ref_in_scope("lead", "thread-1").unwrap_err();
    assert!(error.is_data_decode_error(), "{error:?}");
    f.sql()
        .execute_batch("ALTER TABLE lanes RENAME TO lanes_gone")
        .unwrap();
    let error = f.db().ref_in_scope("lead", "thread-1").unwrap_err();
    assert!(!error.is_data_decode_error(), "{error:?}");
}
