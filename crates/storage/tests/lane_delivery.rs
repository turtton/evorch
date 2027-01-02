//! Contract tests use injected integer clocks and completed single-writer calls.
//! SQL connections below are fixture/fault injection only, never parallel writers.
use event_bus::{
    AnswerOrigin, UserQuestion,
    lane::{LaneNotification, LaneNotificationKind},
};
use rusqlite::Connection;
use std::collections::BTreeMap;
#[path = "support/single_question.rs"]
mod single_question;
use single_question::{
    ForwardLaneQuestion, LaneQuestionAction, LaneQuestionMutation, SingleQuestion,
};
use storage::{
    Database, RunContextRecord, Storage, StorageConfig, StorageError, StorageHandle,
    lane_delivery::*, lanes::*, thread_index::*,
};
#[path = "lane_delivery/atomic_guard.rs"]
mod atomic_guard;
#[path = "lane_delivery/control.rs"]
mod control;
#[path = "lane_delivery/legacy_notice.rs"]
mod legacy_notice;
#[path = "lane_delivery/recovery.rs"]
mod recovery;
#[path = "lane_delivery/rollback.rs"]
mod rollback;
#[path = "lane_delivery/unreadable_neighbours.rs"]
mod unreadable_neighbours;
#[path = "lane_delivery/waking_batch.rs"]
mod waking_batch;
#[path = "lane_delivery/withdrawn_notice.rs"]
mod withdrawn_notice;

struct Fixture {
    _dir: tempfile::TempDir,
    config: StorageConfig,
    storage: Storage,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("lane.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        Self {
            _dir: dir,
            config,
            storage,
        }
    }
    fn reopen(self) -> Self {
        let Self {
            _dir,
            config,
            storage,
        } = self;
        storage.close();
        let storage = Storage::open(config.clone()).unwrap();
        Self {
            _dir,
            config,
            storage,
        }
    }
    fn migrate_previous_outbox(self) -> Self {
        let Self {
            _dir,
            config,
            storage,
        } = self;
        storage.close();
        let conn = Connection::open(&config.db_path).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn.execute_batch(concat!(
            include_str!("../undo/undo_v138.sql"),
            include_str!("../undo/undo_v135.sql"),
            include_str!("../undo/undo_v134.sql"),
            include_str!("../undo/undo_v133.sql"),
            include_str!("../undo/undo_v132.sql"),
            include_str!("../undo/undo_v131.sql"),
            include_str!("../undo/undo_v130.sql"),
            include_str!("../undo/undo_v129.sql"),
            include_str!("../undo/undo_v128.sql"),
            include_str!("../undo/undo_v127.sql"),
            include_str!("../undo/undo_v126.sql"),
            include_str!("../undo/undo_v125.sql"),
            include_str!("../undo/undo_v124.sql"),
            include_str!("../undo/undo_v123.sql"),
            include_str!("../undo/undo_v122.sql"),
            include_str!("../undo/undo_v121.sql"),
            include_str!("../undo/undo_v120.sql"),
            include_str!("../undo/undo_v119.sql"),
            include_str!("../undo/undo_v118.sql"),
            include_str!("../undo/undo_v117.sql"),
            include_str!("../undo/undo_v116.sql"),
            include_str!("../undo/undo_v115.sql"),
            include_str!("../undo/undo_v114.sql"),
            include_str!("../undo/undo_v113.sql"),
            include_str!("../undo/undo_v112.sql"),
            include_str!("../undo/undo_v111.sql"),
            include_str!("../undo/undo_v110.sql"),
            include_str!("../undo/undo_v109.sql"),
            include_str!("../undo/undo_v108.sql"),
            include_str!("../undo/undo_v107.sql"),
            include_str!("../undo/undo_v106.sql"),
            include_str!("../undo/undo_v105.sql"),
            include_str!("../undo/undo_v104.sql"),
            include_str!("../undo/undo_v103.sql"),
            include_str!("../undo/undo_v102.sql"),
            include_str!("../undo/undo_v101.sql"),
            include_str!("../undo/undo_v100.sql"),
            include_str!("../undo/undo_v99.sql")
        ))
        .unwrap();
        conn.execute_batch(include_str!("../undo/undo_v98.sql"))
            .unwrap();
        conn.pragma_update(None, "user_version", 97).unwrap();
        drop(conn);
        let storage = Storage::open(config.clone()).unwrap();
        Self {
            _dir,
            config,
            storage,
        }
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
    fn lane(&self, n: u32, policy: LanePolicy) {
        self.h()
            .create_lane(NewLane {
                lane_id: format!("lane-{n}"),
                thread_id: format!("thread-{n}"),
                origin_thread_id: "lead".into(),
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
            })
            .unwrap();
    }
    fn create(&self, n: u32, q: u32, binding: LaneDeliveryBinding) -> LaneQuestionCreated {
        let question = question(n, q);
        self.h()
            .create_lane_question(
                format!("lane-{n}"),
                question.clone(),
                QuestionRequester {
                    run_id: question.run_id,
                    root_run_id: question.root_run_id,
                    thread_id: format!("thread-{n}"),
                },
                binding,
                2,
            )
            .unwrap()
    }
    fn count(&self, table: &str) -> u64 {
        self.sql()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }
    /// A [`Database`] that writes nothing.
    fn reader(&self) -> Database {
        Database::open_read_only(&self.config.db_path).unwrap()
    }
    /// Every column of every row of `table`. Values are kept as SQLite holds them, so that a
    /// column that does not decode still compares.
    fn rows(&self, table: &str) -> Table {
        let sql = self.sql();
        let mut statement = sql
            .prepare(&format!("SELECT rowid,* FROM {table}"))
            .unwrap();
        let names: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut rows = statement.query([]).unwrap();
        let mut all = Table::new();
        while let Some(row) = rows.next().unwrap() {
            let columns = (1..names.len())
                .map(|i| (names[i].clone(), format!("{:?}", row.get_ref(i).unwrap())))
                .collect();
            all.insert(row.get(0).unwrap(), columns);
        }
        all
    }
    fn notices(&self) -> Table {
        self.rows("lane_notifications")
    }
    fn rowid(&self, notification_id: &str) -> i64 {
        self.sql()
            .query_row(
                "SELECT rowid FROM lane_notifications WHERE notification_id=?1",
                [notification_id],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn state_of(&self, rowid: i64) -> String {
        self.sql()
            .query_row(
                "SELECT state FROM lane_notifications WHERE rowid=?1",
                [rowid],
                |r| r.get(0),
            )
            .unwrap()
    }
    /// The notice is `obsolete` now and every other column is as `before` holds it.
    fn assert_only_retired(&self, before: &Table, rowid: i64) {
        assert_eq!(self.state_of(rowid), "obsolete", "row {rowid}");
        let (mut was, mut now) = (before[&rowid].clone(), self.notices()[&rowid].clone());
        was.remove("state");
        now.remove("state");
        assert_eq!(now, was, "row {rowid}");
    }
    /// No column of the notice changed.
    fn assert_unchanged(&self, before: &Table, rowid: i64) {
        assert_eq!(self.notices()[&rowid], before[&rowid], "row {rowid}");
    }
}
type Table = BTreeMap<i64, BTreeMap<String, String>>;
/// The claim of lane `n`'s own thread by its run `run-n`.
fn thread_request(n: u32, epoch: u64, now: i64) -> LaneClaimRequest {
    LaneClaimRequest {
        destination_thread_id: format!("thread-{n}"),
        expected_destination_epoch: epoch,
        owner: LaneDeliveryOwner {
            root_run_id: format!("run-{n}"),
            generation: 1,
        },
        token: format!("lane-{n}-claim-{now}"),
        ..request(now)
    }
}
fn ids(claim: &LaneDeliveryClaim) -> Vec<&str> {
    claim
        .notifications
        .iter()
        .map(|n| n.notification_id.as_str())
        .collect()
}
/// A person's change of lane `n` to the Summary policy, which restamps its pending notices.
fn summarize(f: &Fixture, n: u32) {
    use storage::lane_management::*;
    f.h()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: format!("summarize-{n}"),
                lane_id: format!("lane-{n}"),
                expected_management_revision: 1,
                action: LaneManagementAction::SetPolicy {
                    policy: ManagedLanePolicy::Summary,
                },
            },
            LaneManagementActor::User,
            None,
            40,
        )
        .unwrap();
}
/// The lease token of `thread`'s destination.
fn lease_of(f: &Fixture, thread: &str) -> Option<String> {
    f.sql()
        .query_row(
            "SELECT lease_token FROM lane_delivery_destinations WHERE thread_id=?1",
            [thread],
            |r| r.get(0),
        )
        .unwrap()
}
/// A notice no product path makes yet, or not on its own.
fn enqueue(f: &Fixture, n: u32, source: &str, destination: &str, kind: LaneNotificationKind) {
    f.h()
        .enqueue_lane_notice_for_test(LaneNotification {
            notification_id: String::new(),
            lane_id: format!("lane-{n}"),
            management_revision: 1,
            source_thread_id: source.into(),
            destination_thread_id: destination.into(),
            kind,
            report_seq: None,
            created_at_ns: 5,
        })
        .unwrap();
}
/// Fault injection: sets columns of one stored notice.
fn damage(f: &Fixture, id: &str, assignment: &str) {
    let changed = f
        .sql()
        .execute(
            &format!("UPDATE lane_notifications SET {assignment} WHERE notification_id=?1"),
            [id],
        )
        .unwrap();
    assert_eq!(changed, 1, "{assignment}");
}
/// Fault injection: rewrites the payload as the writer would have encoded the changed notice,
/// so that only the changed field differs.
fn rewrite(f: &Fixture, id: &str, change: impl FnOnce(&mut LaneNotification)) {
    let payload: String = f
        .sql()
        .query_row(
            "SELECT payload FROM lane_notifications WHERE notification_id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    let mut notice: LaneNotification = serde_json::from_str(&payload).unwrap();
    change(&mut notice);
    let changed = f
        .sql()
        .execute(
            "UPDATE lane_notifications SET payload=?2 WHERE notification_id=?1",
            rusqlite::params![id, serde_json::to_string(&notice).unwrap()],
        )
        .unwrap();
    assert_eq!(changed, 1);
}
/// Fault injection: no public call writes a tombstone alone (retention confirms and reclaims a
/// whole thread family), so the row is inserted as the other lane tests do.
fn tombstone(f: &Fixture, thread: &str) {
    f.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES (?1,?1,50)",
            [thread],
        )
        .unwrap();
}
/// The problems the lane list names to `thread`.
fn issues(f: &Fixture, thread: &str) -> Vec<LaneRecordIssueRow> {
    let db = f.reader();
    db.read_snapshot(|db| db.lane_record_issues(thread))
        .unwrap()
}
fn question(n: u32, q: u32) -> UserQuestion {
    UserQuestion::new_single(
        &format!("{n:03}x{q:03}"),
        &format!("run-{n}"),
        &format!("run-{n}"),
        &format!("chat:Orchestrator:thread-{n}"),
        "choose scope",
        vec![],
        true,
    )
}
/// One `ask_user` call of `count` questions, made by run `n`.
fn group(n: u32, nonce: &str, count: u32) -> Vec<UserQuestion> {
    UserQuestion::new_group(
        nonce,
        &format!("run-{n}"),
        &format!("run-{n}"),
        &format!("chat:Orchestrator:thread-{n}"),
        "choose scope",
        0,
        (0..count)
            .map(|i| event_bus::QuestionPrompt {
                heading: format!("scope {i}"),
                body: format!("choose scope {i}"),
                options: vec![],
                blocking: true,
            })
            .collect(),
    )
}
/// Fixture only: the rows an earlier build wrote, one per member. The row naming the first
/// member is copied under each sibling's ID, semantic key and question ID.
fn legacy_rows(f: &Fixture, group: &[UserQuestion]) {
    for (index, member) in group.iter().enumerate().skip(1) {
        let changed = f
            .sql()
            .execute(
                "INSERT INTO lane_notifications(notification_id,lane_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload)
                 SELECT ?1,lane_id,management_revision,event_kind,json_array(?2,json_extract(payload,'$.kind.routing_revision')),source_thread_id,destination_thread_id,json_set(payload,'$.notification_id',?1,'$.kind.question_id',?2)
                 FROM lane_notifications WHERE event_kind='question' AND json_extract(payload,'$.kind.question_id')=?3",
                rusqlite::params![
                    format!("ln-legacy-{index}-{}", member.group_id),
                    member.id,
                    group[0].id
                ],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
}
/// Fixture only: a stored record no creation limit allows, too large to present.
fn oversize_headings(f: &Fixture, group_id: &str) {
    let changed = f
        .sql()
        .execute(
            "UPDATE user_questions SET payload=json_set(payload,'$.heading',?1) WHERE json_extract(payload,'$.group_id')=?2",
            rusqlite::params!["h".repeat(3000), group_id],
        )
        .unwrap();
    assert!(changed > 0);
}
fn report(status: LaneStatus) -> LaneReportInput {
    LaneReportInput {
        status,
        summary: "result".into(),
        artifact_refs: vec![],
        needs_human: false,
        question_refs: vec![],
        reason_code: None,
        producer: LaneReportProducer::LaneAgent,
        artifact_revision: Some(ArtifactRevision::CommitSha("a".repeat(40))),
        failure_episode: None,
    }
}
fn owner() -> LaneDeliveryOwner {
    LaneDeliveryOwner {
        root_run_id: "lead-root".into(),
        generation: 1,
    }
}
fn request(now: i64) -> LaneClaimRequest {
    LaneClaimRequest {
        destination_thread_id: "lead".into(),
        expected_destination_epoch: 0,
        owner: owner(),
        token: format!("claim-{now}"),
        now_ns: now,
        lease_until_ns: now + 100,
        allow_non_waking: true,
    }
}
fn claim(h: &StorageHandle, now: i64) -> LaneDeliveryClaim {
    match h.claim_lane_deliveries(request(now)).unwrap() {
        LaneClaimResult::Claimed(value) => value,
        other => panic!("expected claim: {other:?}"),
    }
}
fn snapshot() -> SnapshotWrite {
    SnapshotWrite {
        record: RunContextRecord {
            run_id: "lead-root".into(),
            role: "Orchestrator".into(),
            name: "chat:Orchestrator:lead".into(),
            parent_run_id: None,
            config_json: "{}".into(),
            messages_json:
                r#"[{"role":"user","content":[{"type":"text","text":"notification reference"}]}]"#
                    .into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: true,
            updated_at_ns: 10,
            host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: None,
        binding: None,
        status: ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 1,
            checkpoint_count: 0,
            messages: vec![MessageProvenance {
                raw_index: 0,
                ordinal: 0,
                blocks: vec![BlockProvenance {
                    block_index: 0,
                    origin: BlockOrigin::Native,
                    excluded_reason: None,
                }],
            }],
        },
    }
}
fn user_receipt() -> storage::HostInputReceipt {
    storage::HostInputReceipt {
        prompt_id: "input-1".into(),
        run_id: "run-1".into(),
        root_run_id: "run-1".into(),
        text: "private user instructions".into(),
        status: storage::HostInputStatus::Accepted,
        reason: None,
        accepted_at_ns: 3,
        status_at_ns: 3,
        evidence_id: None,
        provenance: storage::HostInputProvenance::User,
    }
}

fn mutation(q: u32, action: LaneQuestionAction) -> LaneQuestionMutation {
    LaneQuestionMutation {
        lane_id: "lane-1".into(),
        question_id: question(1, q).id,
        lead_thread_id: "lead".into(),
        expected_management_revision: 1,
        expected_routing_revision: 1,
        operation_id: format!("op-{q}"),
        action,
        at_ns: 3,
    }
}
#[test]
fn unbound_and_legacy_questions_stay_user_routed_without_retroactive_reports() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let old = question(1, 0);
    f.h().create_user_question(&old).unwrap();
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 1)
        .unwrap();
    assert_eq!(f.h().lane_question_routing(old.id.clone()).unwrap(), None);
    assert!(
        f.db()
            .user_question(&old.id)
            .unwrap()
            .unwrap()
            .is_user_visible()
    );
    let LaneQuestionCreated::Created(q) = f.create(1, 1, LaneDeliveryBinding::Unbound) else {
        panic!()
    };
    assert!(q.is_user_visible());
    assert_eq!(q.responder, Some(QuestionResponder::User));
    assert_eq!(f.count("lane_notifications"), 0);
}
#[test]
fn question_route_and_outbox_roll_back_together() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    // Fail at the group's notice, after both questions and routes are written.
    f.sql().execute_batch("CREATE TRIGGER fail_group_notice BEFORE INSERT ON lane_notifications WHEN (SELECT COUNT(*) FROM lane_question_routes) = 2 BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    let batch = group(1, "rb", 2);
    let q = batch[0].clone();
    let error = f
        .h()
        .create_lane_questions(
            "lane-1".into(),
            batch,
            QuestionRequester {
                run_id: q.run_id,
                root_run_id: q.root_run_id,
                thread_id: "thread-1".into(),
            },
            LaneDeliveryBinding::Bound,
            2,
        )
        .unwrap_err();
    assert!(matches!(error, StorageError::Sqlite(_)));
    for table in [
        "user_questions",
        "lane_question_routes",
        "lane_notifications",
        "lane_delivery_keys",
    ] {
        assert_eq!(f.count(table), 0, "{table}");
    }
}

#[test]
fn concurrent_question_batches_do_not_split_or_exceed_the_inherited_quota() {
    let f = Fixture::new();
    let inherited = question(2, 0);
    f.h().create_user_question(&inherited).unwrap();
    f.h()
        .bind_user_questions("run-2", "run-1", &[inherited.id])
        .unwrap();
    for n in 0..29 {
        f.h().create_user_question(&question(1, n)).unwrap();
    }

    let barrier = std::sync::Barrier::new(2);
    let submit = |nonce: &str| {
        let h = f.h();
        barrier.wait();
        h.create_user_questions(group(1, nonce, 2))
    };
    let (left, right) = std::thread::scope(|threads| {
        let left = threads.spawn(|| submit("left"));
        let right = threads.spawn(|| submit("right"));
        (left.join().unwrap(), right.join().unwrap())
    });
    let winner = match (left, right) {
        (Ok(()), Err(StorageError::QuestionCapacity(QuestionCapacity::Requester))) => "left",
        (Err(StorageError::QuestionCapacity(QuestionCapacity::Requester)), Ok(())) => "right",
        other => panic!("one full batch must win: {other:?}"),
    };
    let stored = Database::open(&f.config)
        .unwrap()
        .user_questions_for_run("run-1")
        .unwrap();
    assert_eq!(stored.len(), 32);
    assert_eq!(stored[30].id, UserQuestion::id_for(winner, 0));
    assert_eq!(stored[31].id, UserQuestion::id_for(winner, 1));
}
#[test]
fn report_semantics_deduplicate_summary_and_sequence_but_not_revision_or_episode() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let first = f
        .h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Ready), 2)
        .unwrap();
    let mut second = report(LaneStatus::Ready);
    second.summary = "different words".into();
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, second.clone(), 3)
        .unwrap();
    assert_eq!(f.count("lane_notifications"), 1);
    assert_eq!(first.report.artifact_revision, second.artifact_revision);
    second.artifact_revision = Some(ArtifactRevision::CommitSha("b".repeat(40)));
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, second, 4)
        .unwrap();
    let mut failed = report(LaneStatus::Failed);
    assert!(
        f.h()
            .append_lane_report_with_delivery("lane-1".into(), 1, failed.clone(), 5)
            .is_err()
    );
    assert_eq!(f.count("lane_reports"), 3);
    failed.failure_episode = Some("episode-1".into());
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, failed.clone(), 6)
        .unwrap();
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, failed.clone(), 7)
        .unwrap();
    failed.failure_episode = Some("episode-2".into());
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, failed, 8)
        .unwrap();
    assert_eq!(f.count("lane_notifications"), 4);
}
#[test]
fn route_cas_invalidates_old_notice_and_republishes_projection_without_new_id() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    let claim = claim(&f.h(), 3);
    let request = mutation(0, LaneQuestionAction::RouteToUser);
    let q = f.h().mutate_lane_question(request.clone()).unwrap();
    assert_eq!(q.id, question(1, 0).id);
    assert_eq!(q.routing_revision, 2);
    assert!(q.is_user_visible());
    assert_eq!(f.h().mutate_lane_question(request).unwrap(), q);
    let late = LaneQuestionMutation {
        operation_id: "late-op".into(),
        ..mutation(
            0,
            LaneQuestionAction::Answer {
                text: "late".into(),
                origin: AnswerOrigin::LaneLead {
                    run_id: "lead-root".into(),
                    thread_id: "lead".into(),
                },
            },
        )
    };
    assert!(matches!(
        f.h().mutate_lane_question(late),
        Err(StorageError::StaleRevision {
            kind: "routing",
            ..
        })
    ));
    assert!(
        f.h()
            .accept_lane_delivery(claim.clone(), snapshot(), 4)
            .is_err()
    );
    f.h()
        .nack_lane_delivery(claim, LaneDeliveryNack::StorageFailed, 4)
        .unwrap();
    assert_eq!(f.count("user_question_links"), 0);
}
#[test]
fn snapshot_receipt_rollback_and_crash_ack_repair_are_idempotent() {
    let mut f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    f = f.migrate_previous_outbox();
    let old = claim(&f.h(), 10);
    assert!(matches!(
        f.h().ack_lane_delivery(old.clone(), 11),
        Err(StorageError::LaneDeliveryConflict("receipt_required"))
    ));
    f.sql().execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON host_input_receipts BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(
        f.h()
            .accept_lane_delivery(old.clone(), snapshot(), 12)
            .is_err()
    );
    assert_eq!(f.count("run_contexts"), 0);
    f.sql().execute_batch("DROP TRIGGER fail_receipt;").unwrap();
    assert!(
        f.h()
            .accept_lane_delivery(old.clone(), snapshot(), 13)
            .unwrap()
            .is_some()
    );
    assert!(
        f.h()
            .accept_lane_delivery(old.clone(), snapshot(), 14)
            .unwrap()
            .is_none()
    );
    let receipts = f
        .db()
        .host_input_receipts(&[format!(
            "lane-notification:{}",
            old.notifications[0].notification_id
        )])
        .unwrap();
    assert!(matches!(
        receipts[0].provenance,
        storage::HostInputProvenance::LaneNotification { .. }
    ));
    assert_eq!(receipts[0].evidence_id, None);
    // Restore/compaction may no longer retain a notification in host_inputs_json.
    // Its non-user receipt still prevents re-append and must not become Unknown.
    let mut compacted = snapshot().record;
    compacted.messages_json = "[]".into();
    f.h()
        .upsert_run_context_with_receipts(
            &compacted,
            &storage::HostInputWrite {
                reconcile_reason: Some("restore".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        f.h()
            .accept_lane_delivery(old.clone(), snapshot(), 15)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        f.db()
            .run_context("lead-root")
            .unwrap()
            .unwrap()
            .messages_json,
        "[]"
    );
    // An expired claimant is repaired from receipts without re-waking/re-appending.
    f = f.migrate_previous_outbox();
    assert!(matches!(
        f.h().claim_lane_deliveries(request(110)).unwrap(),
        LaneClaimResult::Empty
    ));
    f.h().ack_lane_delivery(old.clone(), 112).unwrap();
    f.h().ack_lane_delivery(old, 113).unwrap();
    assert_eq!(f.count("host_input_receipts"), 1);
    assert_eq!(
        f.db()
            .run_context("lead-root")
            .unwrap()
            .unwrap()
            .messages_json,
        "[]"
    );
    assert!(
        f.h()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn guard_survives_retries_unknown_revision_and_new_question_ids() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let mut state = LaneWakeGuard::default();
    for n in 0..20 {
        state = f
            .h()
            .update_lane_wake_guard(
                "lane-1".into(),
                state.revision,
                LaneGuardSignal::WakeBatch {
                    batch_id: format!("wake-{n}"),
                },
            )
            .unwrap();
    }
    assert!(state.suppressed);
    assert_eq!(state.no_progress_batches, 20);
    state = f
        .h()
        .update_lane_wake_guard(
            "lane-1".into(),
            state.revision,
            LaneGuardSignal::WakeBatch {
                batch_id: "wake-19".into(),
            },
        )
        .unwrap();
    assert_eq!(state.no_progress_batches, 20);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    state = f
        .h()
        .update_lane_wake_guard(
            "lane-1".into(),
            state.revision,
            LaneGuardSignal::TerminalArtifact {
                revision: None,
                failure_episode: Some("ep".into()),
            },
        )
        .unwrap();
    assert!(state.suppressed);
    assert!(matches!(
        f.h().claim_lane_deliveries(request(5)).unwrap(),
        LaneClaimResult::Empty
    ));
    state = f
        .h()
        .update_lane_wake_guard(
            "lane-1".into(),
            state.revision,
            LaneGuardSignal::TerminalArtifact {
                revision: Some(ArtifactRevision::CommitSha("a".repeat(40))),
                failure_episode: Some("ep".into()),
            },
        )
        .unwrap();
    assert!(!state.suppressed);
    assert!(matches!(
        f.h()
            .update_lane_wake_guard("lane-1".into(), 0, LaneGuardSignal::RealUserInput),
        Err(StorageError::StaleRevision {
            kind: "wake_guard",
            ..
        })
    ));
}

#[test]
fn tombstoned_destinations_are_invisible_and_cannot_be_claimed_or_recreated() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    let old = claim(&f.h(), 10);
    f.sql().execute("INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('lead','family',11)",[]).unwrap();
    assert!(matches!(
        f.h().claim_lane_deliveries(request(111)),
        Err(StorageError::Tombstoned { .. })
    ));
    assert!(f.h().accept_lane_delivery(old, snapshot(), 12).is_err());
    assert!(
        f.h()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .is_empty()
    );
    // Database-level fences also stop writes outside the facade during recovery.
    assert!(
        f.sql()
            .execute(
                "INSERT INTO lane_delivery_destinations(thread_id) VALUES ('lead')",
                []
            )
            .is_err()
    );
}
#[test]
fn management_changes_expire_question_cursor_and_delivery_authority() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    for n in 0..21 {
        f.create(1, n, LaneDeliveryBinding::Bound);
    }
    let page = f.h().lane_questions("lead".into(), None).unwrap();
    assert!(page.has_more);
    f.h()
        .apply_lane_management_transition(
            storage::lane_management::LaneManagementRequest {
                operation_id: format!("transition:{}", 5),
                lane_id: ("lane-1").to_string(),
                expected_management_revision: 1,
                action: storage::lane_management::LaneManagementAction::Detach,
            },
            storage::lane_management::LaneManagementActor::User,
            None,
            5,
        )
        .unwrap();
    assert!(matches!(
        f.h().lane_questions("lead".into(), page.next_cursor),
        Err(StorageError::LaneDeliveryConflict("stale_cursor"))
    ));
    assert!(matches!(
        f.h()
            .mutate_lane_question(mutation(0, LaneQuestionAction::RouteToUser)),
        Err(StorageError::StaleRevision {
            kind: "management",
            ..
        })
    ));
    assert!(
        f.h()
            .pending_lane_delivery_destinations(String::new())
            .unwrap()
            .is_empty()
    );
}
#[test]
fn intervention_uses_actual_input_receipt_but_outbox_never_copies_its_text() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Summary);
    f.h().start_lane_run("lane-1", 0, "run-1", 2).unwrap();
    let receipt = user_receipt();
    f.h()
        .accept_lane_user_input("lane-1".into(), receipt.clone())
        .unwrap();
    f.h()
        .accept_lane_user_input("lane-1".into(), receipt.clone())
        .unwrap();
    assert_eq!(f.count("host_input_receipts"), 1);
    assert_eq!(f.count("lane_notifications"), 1);
    let notices = f.h().lane_inbox("lead".into(), String::new()).unwrap();
    assert!(
        !serde_json::to_string(&notices)
            .unwrap()
            .contains(&receipt.text)
    );
    let mut req = request(5);
    req.allow_non_waking = false;
    assert!(matches!(
        f.h().claim_lane_deliveries(req).unwrap(),
        LaneClaimResult::Empty
    ));
    f.lane(2, LanePolicy::Detached);
    f.h().start_lane_run("lane-2", 0, "run-2", 2).unwrap();
    let mut detached = receipt;
    detached.prompt_id = "input-2".into();
    detached.run_id = "run-2".into();
    detached.root_run_id = "run-2".into();
    f.h()
        .accept_lane_user_input("lane-2".into(), detached)
        .unwrap();
    assert_eq!(f.count("lane_notifications"), 1);
}
#[test]
fn v46_upgrade_does_not_route_existing_questions_or_backfill_terminal_reports() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.h().create_user_question(&question(1, 0)).unwrap();
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Ready), 2)
        .unwrap();
    let Fixture {
        _dir,
        config,
        storage,
    } = f;
    drop(storage);
    let conn = Connection::open(&config.db_path).unwrap();
    conn.execute_batch(concat!(
        include_str!("../undo/undo_v138.sql"),
        include_str!("../undo/undo_v135.sql"),
        include_str!("../undo/undo_v134.sql"),
        include_str!("../undo/undo_v133.sql"),
        include_str!("../undo/undo_v132.sql"),
        include_str!("../undo/undo_v131.sql"),
        include_str!("../undo/undo_v130.sql"),
        include_str!("../undo/undo_v129.sql"),
        include_str!("../undo/undo_v128.sql"),
        include_str!("../undo/undo_v127.sql"),
        include_str!("../undo/undo_v126.sql"),
        include_str!("../undo/undo_v125.sql"),
        include_str!("../undo/undo_v124.sql"),
        include_str!("../undo/undo_v123.sql"),
        include_str!("../undo/undo_v122.sql"),
        include_str!("../undo/undo_v121.sql"),
        include_str!("../undo/undo_v120.sql"),
        include_str!("../undo/undo_v119.sql"),
        include_str!("../undo/undo_v118.sql"),
        include_str!("../undo/undo_v117.sql"),
        include_str!("../undo/undo_v116.sql"),
        include_str!("../undo/undo_v115.sql"),
        include_str!("../undo/undo_v114.sql"),
        include_str!("../undo/undo_v113.sql"),
        include_str!("../undo/undo_v112.sql"),
        include_str!("../undo/undo_v111.sql"),
        include_str!("../undo/undo_v110.sql"),
        include_str!("../undo/undo_v109.sql"),
        include_str!("../undo/undo_v108.sql"),
        include_str!("../undo/undo_v107.sql"),
        include_str!("../undo/undo_v106.sql"),
        include_str!("../undo/undo_v105.sql"),
        include_str!("../undo/undo_v104.sql"),
        include_str!("../undo/undo_v103.sql"),
        include_str!("../undo/undo_v102.sql"),
        include_str!("../undo/undo_v101.sql"),
        include_str!("../undo/undo_v100.sql"),
        include_str!("../undo/undo_v99.sql"),
        include_str!("../undo/undo_v98.sql"),
        include_str!("../src/migrations/v5.sql"),
        include_str!("../undo/undo_v96.sql"),
        include_str!("../undo/undo_v95.sql"),
        include_str!("../undo/undo_v94.sql"),
        include_str!("../undo/undo_v93.sql"),
        include_str!("../undo/undo_v92.sql"),
        include_str!("../undo/undo_v91.sql"),
        include_str!("../undo/undo_v89.sql"),
        include_str!("../undo/undo_v88.sql"),
        include_str!("../undo/undo_v87.sql"),
        include_str!("../undo/undo_v86.sql"),
        include_str!("../undo/undo_v85.sql"),
        include_str!("../undo/undo_v84.sql"),
        include_str!("../undo/undo_v83.sql"),
        include_str!("../undo/undo_v82.sql"),
        include_str!("../undo/undo_v81.sql"),
        include_str!("../undo/undo_v80.sql"),
        include_str!("../undo/undo_v79.sql"),
        include_str!("../undo/undo_v78.sql"),
        include_str!("../undo/undo_v77.sql"),
        include_str!("../undo/undo_v76.sql"),
        include_str!("../undo/undo_v75.sql"),
        include_str!("../undo/undo_v74.sql"),
        include_str!("../undo/undo_v73.sql"),
        include_str!("../undo/undo_v72.sql"),
        include_str!("../undo/undo_v71.sql"),
        include_str!("../undo/undo_v70.sql"),
        include_str!("../undo/undo_v69.sql"),
        include_str!("../undo/undo_v68.sql"),
        include_str!("../undo/undo_v67.sql"),
        include_str!("../undo/undo_v66.sql"),
        include_str!("../undo/undo_v65.sql"),
        include_str!("../undo/undo_v64.sql"),
        include_str!("../undo/undo_v63.sql"),
        include_str!("../undo/undo_v62.sql"),
        include_str!("../undo/undo_v61.sql"),
        include_str!("../undo/undo_v60.sql"),
        include_str!("../undo/undo_v59.sql"),
        include_str!("../undo/undo_v58.sql"),
        include_str!("../undo/undo_v57.sql"),
        include_str!("../undo/undo_v56.sql"),
        include_str!("../undo/undo_v55.sql"),
        include_str!("../undo/undo_v54.sql"),
        include_str!("../undo/undo_v53.sql"),
        include_str!("../undo/undo_v52.sql"),
        include_str!("../undo/undo_v51.sql"),
        include_str!("../undo/undo_v50.sql"),
        include_str!("../undo/undo_v49.sql"),
        include_str!("../undo/undo_v48.sql"),
        include_str!("../undo/undo_v47.sql")
    ))
    .unwrap();
    conn.pragma_update(None, "user_version", 46).unwrap();
    drop(conn);
    let storage = Storage::open(config.clone()).unwrap();
    let h = storage.handle();
    assert_eq!(h.lane_question_routing(question(1, 0).id).unwrap(), None);
    assert!(
        h.lane_inbox("lead".into(), String::new())
            .unwrap()
            .is_empty()
    );
    let database = Database::open(&config).unwrap();
    assert!(
        database
            .user_question(&question(1, 0).id)
            .unwrap()
            .unwrap()
            .is_user_visible()
    );
}

#[test]
fn owner_rebind_does_not_clear_stop_but_explicit_resume_does() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    let epoch = f
        .h()
        .bind_lane_delivery_destination("lead".into(), 0, owner(), LaneDestinationAction::Stop)
        .unwrap();
    let mut next = owner();
    next.generation += 1;
    let epoch = f
        .h()
        .bind_lane_delivery_destination(
            "lead".into(),
            epoch,
            next.clone(),
            LaneDestinationAction::Bind,
        )
        .unwrap();
    let mut req = request(10);
    req.owner = next.clone();
    req.expected_destination_epoch = epoch;
    assert!(matches!(
        f.h().claim_lane_deliveries(req.clone()).unwrap(),
        LaneClaimResult::Stopped
    ));
    let epoch = f
        .h()
        .bind_lane_delivery_destination(
            "lead".into(),
            epoch,
            next,
            LaneDestinationAction::ExplicitUserResume,
        )
        .unwrap();
    req.expected_destination_epoch = epoch;
    assert!(matches!(
        f.h().claim_lane_deliveries(req).unwrap(),
        LaneClaimResult::Claimed(_)
    ));
}
#[test]
fn milestones_coalesce_only_before_claim_and_keep_claimed_references_immutable() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    for at in 2..5 {
        f.h()
            .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Working), at)
            .unwrap();
    }
    assert_eq!(f.count("lane_notifications"), 1);
    let first = claim(&f.h(), 10);
    assert_eq!(first.notifications[0].report_seq, Some(3));
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Working), 11)
        .unwrap();
    assert_eq!(f.count("lane_notifications"), 2);
    f.h()
        .accept_lane_delivery(first.clone(), snapshot(), 12)
        .unwrap();
    f.h().ack_lane_delivery(first, 13).unwrap();
    let second = claim(&f.h(), 14);
    assert_eq!(second.notifications[0].report_seq, Some(4));
}

#[test]
fn lead_answer_is_atomic_and_delivered_to_lane_by_the_same_outbox() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    let req = mutation(
        0,
        LaneQuestionAction::Answer {
            text: "proceed".into(),
            origin: AnswerOrigin::LaneLead {
                run_id: "lead-root".into(),
                thread_id: "lead".into(),
            },
        },
    );
    let q = f.h().mutate_lane_question(req.clone()).unwrap();
    assert_eq!(q.run_id, "run-1");
    assert_eq!(q.answer.as_deref(), Some("proceed"));
    assert_eq!(f.h().mutate_lane_question(req).unwrap(), q);
    assert_eq!(f.count("review_evidence"), 0);
    let notices = f.h().lane_inbox("thread-1".into(), String::new()).unwrap();
    assert_eq!(notices.len(), 1);
    assert!(matches!(
        notices[0].kind,
        LaneNotificationKind::Answer { .. }
    ));
    let mut req = request(5);
    req.destination_thread_id = "thread-1".into();
    req.owner.root_run_id = "run-1".into();
    assert!(matches!(
        f.h().claim_lane_deliveries(req).unwrap(),
        LaneClaimResult::Claimed(_)
    ));
}
// Given: routes with no operation, a lead's answer and a hand-over to the user
// When: the forwarding of each question is read, also after the user answered and after the
//       recorded operation is damaged
// Then: only a readable `route_to_user` operation is a forwarding
#[test]
fn only_a_recorded_route_to_user_operation_is_a_forwarding() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    f.create(1, 1, LaneDeliveryBinding::Bound);
    let answered = question(1, 0).id;
    let forwarded = question(1, 1).id;
    let read = |id: &str| f.h().lane_question_forwarding(id.into()).unwrap();
    assert_eq!(read(&forwarded), None);
    assert_eq!(read("question-unknown-0"), None);

    f.h()
        .mutate_lane_question(mutation(
            0,
            LaneQuestionAction::Answer {
                text: "proceed".into(),
                origin: AnswerOrigin::LaneLead {
                    run_id: "lead-root".into(),
                    thread_id: "lead".into(),
                },
            },
        ))
        .unwrap();
    assert_eq!(read(&answered), None);

    f.h()
        .mutate_lane_question(mutation(1, LaneQuestionAction::RouteToUser))
        .unwrap();
    let expected = Some(LaneQuestionForwarding {
        lead_thread_id: "lead".into(),
        management_revision: 1,
        routing_revision_before: 1,
    });
    assert_eq!(read(&forwarded), expected);
    f.h()
        .answer_user_question(
            &forwarded,
            "scope",
            &AnswerOrigin::Host {
                channel: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(read(&forwarded), expected);

    f.sql()
        .execute(
            "UPDATE lane_question_routes SET operation_json='not json' WHERE question_id=?1",
            [&forwarded],
        )
        .unwrap();
    assert_eq!(read(&forwarded), None);
}
#[test]
fn lead_inbox_exceeds_32_without_inheritance_and_pages_all_40() {
    let f = Fixture::new();
    for n in 1..=10 {
        f.lane(n, LanePolicy::Attached);
        for q in 0..4 {
            f.create(n, q, LaneDeliveryBinding::Bound);
        }
    }
    for n in 0..32 {
        let mut q = question(100, n);
        q.run_id = "lead-root".into();
        q.root_run_id = "lead-root".into();
        f.h().create_user_question(&q).unwrap();
    }
    let mut ids = std::collections::HashSet::new();
    let mut cursor = None;
    loop {
        let page = f.h().lane_questions("lead".into(), cursor).unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= LANE_DELIVERY_PAGE_BYTES);
        for q in &page.questions {
            assert!(ids.insert(q.id.clone()));
        }
        if !page.has_more {
            break;
        }
        cursor = page.next_cursor;
    }
    assert_eq!(ids.len(), 40);
    assert_eq!(f.count("user_question_links"), 0);
}
#[test]
fn capacity_boundaries_are_typed_and_diagnostic_is_bounded() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    for q in 0..31 {
        f.create(1, q, LaneDeliveryBinding::Bound);
    }
    let blocked = f
        .h()
        .create_lane_questions(
            "lane-1".into(),
            group(1, "cap", 2),
            QuestionRequester {
                run_id: "run-1".into(),
                root_run_id: "run-1".into(),
                thread_id: "thread-1".into(),
            },
            LaneDeliveryBinding::Bound,
            2,
        )
        .unwrap();
    let LaneQuestionCreated::CapacityBlocked(blocked) = blocked else {
        panic!("two questions must not fit in the one remaining slot");
    };
    assert_eq!(blocked.attempts, 1);
    for table in [
        "user_questions",
        "lane_question_routes",
        "lane_notifications",
    ] {
        assert_eq!(f.count(table), 31, "{table}");
    }
    f.create(1, 31, LaneDeliveryBinding::Bound);
    assert!(matches!(
        f.h().create_user_question(&question(1, 33)),
        Err(StorageError::QuestionCapacity(QuestionCapacity::Requester))
    ));
    for _ in 0..4 {
        assert!(matches!(
            f.create(1, 33, LaneDeliveryBinding::Bound),
            LaneQuestionCreated::CapacityBlocked(_)
        ));
    }
    assert_eq!(f.count("user_questions"), 32);
    assert_eq!(
        f.h()
            .lane_question_capacity_diagnostic("lane-1".into())
            .unwrap()
            .unwrap()
            .attempts,
        5
    );
    // There is no workbench-wide cap: other requesters are unaffected by a full one,
    // however many unanswered questions exist overall.
    for n in 2..=33 {
        for q in 0..32 {
            f.h().create_user_question(&question(n, q)).unwrap();
        }
    }
    assert_eq!(f.count("user_questions"), 33 * 32);
    f.lane(34, LanePolicy::Attached);
    assert!(matches!(
        f.create(34, 0, LaneDeliveryBinding::Bound),
        LaneQuestionCreated::Created(_)
    ));
    // Answering one frees exactly one slot of a full (non-lane) requester.
    f.h()
        .answer_user_question(
            &question(2, 0).id,
            "A",
            &event_bus::AnswerOrigin::Host {
                channel: Default::default(),
            },
        )
        .unwrap();
    f.h().create_user_question(&question(2, 32)).unwrap();
    assert!(matches!(
        f.h().create_user_question(&question(2, 33)),
        Err(StorageError::QuestionCapacity(QuestionCapacity::Requester))
    ));
}
#[test]
fn lease_expiry_nack_and_owner_epochs_fence_old_claimants() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    let old = claim(&f.h(), 10);
    assert!(matches!(
        f.h().claim_lane_deliveries(request(11)).unwrap(),
        LaneClaimResult::Busy
    ));
    let new = claim(&f.h(), 110);
    assert!(new.claim_epoch > old.claim_epoch);
    assert!(
        f.h()
            .nack_lane_delivery(old, LaneDeliveryNack::Stopped, 111)
            .is_err()
    );
    f.h()
        .nack_lane_delivery(new, LaneDeliveryNack::Stopped, 111)
        .unwrap();
    let newer = claim(&f.h(), 112);
    let epoch = f
        .h()
        .bind_lane_delivery_destination("lead".into(), 0, owner(), LaneDestinationAction::Stop)
        .unwrap();
    assert!(f.h().accept_lane_delivery(newer, snapshot(), 113).is_err());
    let mut req = request(114);
    req.expected_destination_epoch = epoch;
    assert!(matches!(
        f.h().claim_lane_deliveries(req.clone()).unwrap(),
        LaneClaimResult::Stopped
    ));
    f.h()
        .update_lane_wake_guard("lane-1".into(), 0, LaneGuardSignal::RealUserInput)
        .unwrap();
    assert!(matches!(
        f.h().claim_lane_deliveries(req).unwrap(),
        LaneClaimResult::Stopped
    ));
}

#[test]
fn an_old_summary_lane_user_addressed_pending_question_is_reported_to_its_current_lead() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Summary);
    // Rows as an older build wrote them: no group in the payload, and a Summary lane's
    // question was addressed to the user, so the route names no lead.
    let sql = f.sql();
    for (id, answered, cancelled) in [
        ("question-old-pending-0", 0, 0),
        ("question-old-answered-0", 1, 0),
        ("question-old-cancelled-0", 0, 1),
    ] {
        let payload = serde_json::json!({
            "id": id, "run_id": "run-1", "root_run_id": "run-1",
            "root_name": "chat:Orchestrator:thread-1", "recipient_run_ids": [],
            "title": "old question", "options": [], "blocking": true,
            "answer": if answered == 1 { serde_json::json!("done") } else { serde_json::Value::Null },
            "answer_origin": null, "cancelled": cancelled == 1,
        });
        sql.execute(
            "INSERT INTO user_questions(id,run_id,root_run_id,root_name,payload,answered,cancelled) VALUES (?1,'run-1','run-1','chat:Orchestrator:thread-1',?2,?3,?4)",
            rusqlite::params![id, payload.to_string(), answered, cancelled],
        )
        .unwrap();
        sql.execute(
            "INSERT INTO lane_question_routes(question_id,lane_id,requester_run_id,requester_root_run_id,requester_thread_id,responder_thread_id,management_revision,routing_revision,payload) VALUES (?1,'lane-1','run-1','run-1','thread-1',NULL,1,1,'{}')",
            [id],
        )
        .unwrap();
    }
    drop(sql);
    f.create(1, 0, LaneDeliveryBinding::Bound);

    let page = f.h().lane_questions("lead".into(), None).unwrap();
    // The new Summary question reaches the lead; of the old rows, only the pending one
    // is reported, and the answered and cancelled ones are not counted as stuck.
    assert_eq!(page.questions.len(), 1);
    assert_eq!(page.unreadable_pending.len(), 1);
    assert_eq!(page.unreadable_pending[0].lane_id, "lane-1");
    assert_eq!(page.unreadable_pending[0].count, 1);
}

#[test]
fn a_damaged_member_hides_its_group_from_the_lead_and_the_page_still_continues() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let create = |batch: Vec<UserQuestion>| {
        let q = batch[0].clone();
        f.h()
            .create_lane_questions(
                "lane-1".into(),
                batch,
                QuestionRequester {
                    run_id: q.run_id,
                    root_run_id: q.root_run_id,
                    thread_id: "thread-1".into(),
                },
                LaneDeliveryBinding::Bound,
                2,
            )
            .unwrap();
    };
    create(group(1, "aaa", 3));
    create(group(1, "bbb", 2));
    // One member of the first group can no longer be read.
    f.sql()
        .execute(
            r#"UPDATE user_questions SET payload = '{"id":"question-aaa-1"}' WHERE id = 'question-aaa-1'"#,
            [],
        )
        .unwrap();

    let page = f.h().lane_questions("lead".into(), None).unwrap();

    // The damaged group is hidden as a whole; the other group is listed whole.
    let ids: Vec<_> = page.questions.iter().map(|q| q.id.as_str()).collect();
    assert_eq!(ids, ["question-bbb-0", "question-bbb-1"]);
    assert!(!page.has_more);
}

#[test]
fn unreadable_rows_at_the_front_of_a_scan_do_not_end_the_listing() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    for q in 0..22 {
        f.create(1, q, LaneDeliveryBinding::Bound);
    }
    let mut damaged = Vec::new();
    for q in 0..21 {
        let id = question(1, q).id;
        f.sql()
            .execute(
                "UPDATE user_questions SET payload = '{\"group_id\":\"qgroup-x\"}' WHERE id = ?1",
                [&id],
            )
            .unwrap();
        damaged.push(id);
    }

    let first = f.h().lane_questions("lead".into(), None).unwrap();

    assert!(first.questions.is_empty());
    assert!(first.has_more, "a 22nd row follows the damaged ones");
    let next = f
        .h()
        .lane_questions("lead".into(), first.next_cursor)
        .unwrap();
    assert_eq!(next.questions.len(), 1);
    assert_eq!(next.questions[0].id, question(1, 21).id);
    assert!(!next.has_more);
}

#[test]
fn tombstoned_source_lane_is_hidden_from_a_live_lead_question_page() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.create(1, 0, LaneDeliveryBinding::Bound);
    assert_eq!(
        f.h()
            .lane_questions("lead".into(), None)
            .unwrap()
            .questions
            .len(),
        1
    );
    f.sql().execute("INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('thread-1','family',11)",[]).unwrap();
    let page = f.h().lane_questions("lead".into(), None).unwrap();
    assert!(page.questions.is_empty());
    assert!(!page.has_more);
    assert!(
        f.h()
            .lane_inbox("lead".into(), String::new())
            .unwrap()
            .is_empty()
    );
}
#[test]
fn an_escaped_question_over_page_budget_rolls_back_before_acceptance() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    let mut q = question(1, 0);
    q.group_title = "x".to_owned() + &"\u{0001}".repeat(4095);
    q.root_name = "x".to_owned() + &"\u{0001}".repeat(1023);
    q.options = vec!["x".to_owned() + &"\u{0001}".repeat(255); 3];
    let error = f
        .h()
        .create_lane_question(
            "lane-1".into(),
            q.clone(),
            QuestionRequester {
                run_id: q.run_id.clone(),
                root_run_id: q.root_run_id.clone(),
                thread_id: "thread-1".into(),
            },
            LaneDeliveryBinding::Bound,
            2,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        StorageError::LaneDeliveryConflict("question_exceeds_page_bytes")
    ));
    // Reject at the atomic source boundary rather than accept a question that
    // can strand the listing. No hidden blocking question or notice survives.
    assert!(f.db().user_question(&q.id).unwrap().is_none());
    assert!(f.h().lane_question_routing(q.id).unwrap().is_none());
    assert_eq!(f.count("lane_question_routes"), 0);
    assert_eq!(f.count("user_question_links"), 0);
    assert_eq!(f.count("lane_notifications"), 0);
    assert!(
        f.h()
            .lane_questions("lead".into(), None)
            .unwrap()
            .questions
            .is_empty()
    );
    f.create(1, 1, LaneDeliveryBinding::Bound);
    assert_eq!(
        f.h()
            .lane_questions("lead".into(), None)
            .unwrap()
            .questions
            .len(),
        1
    );
}

#[test]
fn missing_canonical_route_cannot_hide_a_legacy_root_behind_a_stale_lead_projection() {
    let f = Fixture::new();
    let mut q = question(1, 0);
    q.responder = Some(QuestionResponder::Lead {
        thread_id: "lead".into(),
    });
    q.routing_revision = 12;
    q.management_revision = Some(7);
    f.h().create_user_question(&q).unwrap();
    let restored = f.db().user_question(&q.id).unwrap().unwrap();
    assert!(restored.is_user_visible());
    assert_eq!(restored.responder, None);
    assert_eq!(restored.routing_revision, 0);
    assert_eq!(restored.management_revision, None);
}

#[test]
fn different_claims_of_one_recovery_target_do_not_multiply_failed_reports() {
    let f = Fixture::new();
    f.lane(1, LanePolicy::Attached);
    f.h().start_lane_run("lane-1", 0, "run-1", 2).unwrap();
    f.h()
        .append_lane_report_with_delivery("lane-1".into(), 1, report(LaneStatus::Working), 3)
        .unwrap();
    let mut failed = report(LaneStatus::Failed);
    failed.failure_episode = Some("recovery:saved-root-1:snapshot-1".into());
    failed.producer = LaneReportProducer::Harness;
    failed.reason_code = Some("restore_failed".into());
    // Tokens fence the attempted delivery; they must not create Report identity.
    for at in [10, 20, 30] {
        let batch = claim(&f.h(), at);
        f.h()
            .append_lane_report_with_delivery("lane-1".into(), 1, failed.clone(), at)
            .unwrap();
        f.h()
            .nack_lane_delivery(batch, LaneDeliveryNack::RestoreFailed, at + 1)
            .unwrap();
    }
    assert_eq!(
        f.count("lane_reports"),
        2,
        "one Working and one Failed, not a Failed per claim"
    );
    assert_eq!(
        f.sql()
            .query_row(
                "SELECT COUNT(*) FROM lane_notifications WHERE event_kind='failed'",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
        1
    );
}

#[path = "lane_delivery/recovery_episodes.rs"]
mod recovery_episodes;

#[path = "lane_delivery/notice_consumption.rs"]
mod notice_consumption;

/// The notice of an activated-claim refusal for `thread-1`'s root, written as a failed wake
/// writes it. The root's run context must exist.
fn activated_notice(f: &Fixture, owner: &LaneDeliveryOwner) -> event_bus::LaneReport {
    let epoch = f
        .h()
        .lane_delivery_destination("thread-1".into())
        .unwrap()
        .unwrap()
        .epoch;
    let mut attempt = f
        .h()
        .prepare_lane_destination_recovery("thread-1".into(), epoch, owner.clone(), "notice".into())
        .unwrap();
    let lane = f.h().lane("lane-1").unwrap().unwrap();
    attempt.report_target = Some(storage::lane_delivery::LaneRecoveryReportTarget {
        lane_id: lane.lane_id,
        management_revision: lane.management_revision,
        generation: lane.generation,
        report_seq: lane.latest_report_seq,
    });
    f.h()
        .record_lane_destination_recovery_failure_of(
            attempt,
            5,
            storage::lane_delivery::LaneRecoveryFailureKind::ActivatedClaimRequiresChatResume,
        )
        .unwrap()
        .report
        .unwrap()
        .report
}

/// A human's explicit continuation of `thread-1`'s chat.
fn continue_chat(f: &Fixture, owner: &LaneDeliveryOwner) {
    let epoch = f
        .h()
        .lane_delivery_destination("thread-1".into())
        .unwrap()
        .unwrap()
        .epoch;
    f.h()
        .bind_lane_delivery_destination(
            "thread-1".into(),
            epoch,
            owner.clone(),
            LaneDestinationAction::ExplicitChatContinuation,
        )
        .unwrap();
}
