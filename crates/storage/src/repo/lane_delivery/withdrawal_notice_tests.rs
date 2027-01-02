//! ADR 0044 §5: what the lead of a lane is told of the instructions a claim withdraws.
use event_bus::lane::WithdrawalCause;

use super::*;
use crate::lane_instructions::*;
use crate::lanes::{LaneBrief, LanePolicy, NewLane};

struct Fixture {
    _dir: tempfile::TempDir,
    db: crate::Database,
    claims: std::cell::Cell<i64>,
}

impl Fixture {
    /// A started lane of "lead", whose thread "thread" is the destination of the claims.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Database::open(&crate::StorageConfig {
            db_path: dir.path().join("withdrawal.db"),
            ..Default::default()
        })
        .unwrap();
        let f = Self {
            _dir: dir,
            db,
            claims: std::cell::Cell::new(0),
        };
        f.execute("INSERT INTO threads(thread_id,root_run_id,chat_role,project_id,source,created_at_ns,updated_at_ns) VALUES ('lead','lead-root','Orchestrator','project','host',1,1);
            INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns) VALUES ('lead-root','Orchestrator','chat:Orchestrator:lead','{}','[]','Done',1,1);");
        crate::repo::lanes::create(
            f.c(),
            &NewLane {
                lane_id: "lane".into(),
                thread_id: "thread".into(),
                origin_thread_id: "lead".into(),
                origin_run_id: "lead-root".into(),
                creation_key: "open".into(),
                brief: LaneBrief {
                    verification_requirements: Default::default(),
                    objective: "work".into(),
                    inputs: vec![],
                    deliverables: vec![],
                    acceptance_criteria: vec!["test".into()],
                    constraints: vec![],
                    workspace: Default::default(),
                    report_policy: LanePolicy::Attached,
                },
                start_seed: "seed".into(),
                project_id: Some("project".into()),
                project_root: None,
                title: None,
                at_ns: 1,
            },
        )
        .unwrap();
        crate::repo::lanes::start_run(f.c(), "lane", 0, "lane-root", 2).unwrap();
        bind_destination(f.c(), "thread", 0, owner(), LaneDestinationAction::Bind).unwrap();
        f
    }
    fn c(&self) -> &Connection {
        &self.db.conn
    }
    fn execute(&self, sql: &str) {
        self.c().execute_batch(sql).unwrap();
    }
    fn supplement(&self, operation: &str) -> String {
        crate::repo::lane_instructions::apply(
            self.c(),
            &LaneInstructionRequest {
                operation_id: operation.into(),
                lane_id: "lane".into(),
                expected_management_revision: 1,
                expected_brief_revision: 1,
                action: LaneInstructionAction::Supplement {
                    message: operation.into(),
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
    /// A supplement whose notice this build cannot read.
    fn unreadable(&self, operation: &str) -> String {
        let id = self.supplement(operation);
        self.set(&id, "payload='not json'");
        id
    }
    fn set(&self, id: &str, assignment: &str) {
        self.execute(&format!(
            "UPDATE lane_notifications SET {assignment} WHERE notification_id='{id}'"
        ));
    }
    fn claim(&self) -> Result<LaneClaimResult<LaneNotification>, StorageError> {
        let now = self.claims.get() + 1_000;
        self.claims.set(now);
        claim(
            self.c(),
            LaneClaimRequest {
                destination_thread_id: "thread".into(),
                expected_destination_epoch: 1,
                owner: owner(),
                token: format!("claim-{now}"),
                now_ns: now,
                lease_until_ns: now + 100,
                allow_non_waking: false,
            },
        )
    }
    fn delivered(&self) -> Vec<String> {
        match self.claim().unwrap() {
            LaneClaimResult::Claimed(claim) => claim
                .notifications
                .into_iter()
                .map(|notice| notice.notification_id)
                .collect(),
            LaneClaimResult::Empty => vec![],
            other => panic!("unexpected claim: {other:?}"),
        }
    }
    /// The semantic key and notice of each withdrawal notice, in row order.
    fn told(&self) -> Vec<(String, LaneNotification)> {
        self.c()
            .prepare("SELECT semantic_key,payload FROM lane_notifications WHERE event_kind='instructions_withdrawn' ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|row| {
                let (key, payload) = row.unwrap();
                (key, parse(&payload).unwrap())
            })
            .collect()
    }
    fn keys(&self) -> Vec<String> {
        self.told().into_iter().map(|(key, _)| key).collect()
    }
    /// The (notice, reason) of each withdrawal record.
    fn records(&self) -> Vec<(String, Option<String>)> {
        self.c()
            .prepare(
                "SELECT notice,reason FROM lane_instruction_withdrawals ORDER BY withdrawal_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
    fn state(&self, id: &str) -> String {
        self.c()
            .query_row(
                "SELECT state FROM lane_notifications WHERE notification_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }
}

fn owner() -> LaneDeliveryOwner {
    LaneDeliveryOwner {
        root_run_id: "lane-root".into(),
        generation: 1,
    }
}

fn told(count: u64, revision: u64) -> LaneNotificationKind {
    LaneNotificationKind::InstructionsWithdrawn {
        withdrawn_instructions: count,
        cause: WithdrawalCause::UpdateEarlierManagement,
        change_revision: revision,
    }
}

// Given: unreadable queued instructions of a lane, claimed at one management revision
// When: its thread claims them in two turns, and again after the first notice was reclaimed
// Then: each withdrawal is told apart, keyed by the first instruction it withdrew
fn told_apart() {
    let f = Fixture::new();
    f.unreadable("s1");
    f.unreadable("s2");
    assert!(f.delivered().is_empty());
    f.unreadable("s3");
    assert!(f.delivered().is_empty());

    assert_eq!(
        f.keys(),
        [
            "update_earlier_management:1:s1",
            "update_earlier_management:1:s3"
        ]
    );
    let counts: Vec<_> = f.told().into_iter().map(|(_, n)| n.kind).collect();
    assert_eq!(counts, [told(2, 1), told(1, 1)]);

    f.execute("DELETE FROM lane_notifications WHERE semantic_key='update_earlier_management:1:s1'");
    f.unreadable("s4");
    assert!(f.delivered().is_empty());
    assert_eq!(
        f.keys(),
        [
            "update_earlier_management:1:s3",
            "update_earlier_management:1:s4"
        ]
    );
    assert!(f.records().is_empty());
}

// Given: an unreadable instruction before a sound one
// When: the claim fails after the withdrawal, and is retried
// Then: the failed claim leaves no notice or record, and the retry tells it once
fn a_failed_claim_tells_nothing() {
    let f = Fixture::new();
    let first = f.unreadable("s1");
    let second = f.supplement("s2");
    f.execute("CREATE TRIGGER fail_claim BEFORE UPDATE OF claim_epoch ON lane_delivery_destinations BEGIN SELECT RAISE(ABORT,'injected'); END;");

    assert!(f.claim().is_err());
    assert_eq!(f.state(&first), "pending");
    assert!(f.told().is_empty());
    assert!(f.records().is_empty());

    f.execute("DROP TRIGGER fail_claim");
    assert_eq!(f.delivered(), [second]);
    assert_eq!(f.keys(), ["update_earlier_management:1:s1"]);
    assert!(f.records().is_empty());
}

// Given: an unreadable instruction before a sound one, and a notice that cannot be written
// When: the lane's thread claims
// Then: a record is kept and the next instruction is delivered
fn a_notice_that_cannot_be_written_is_recorded() {
    let f = Fixture::new();
    f.unreadable("s1");
    let second = f.supplement("s2");
    f.execute("CREATE TRIGGER fail_notice BEFORE INSERT ON lane_notifications WHEN NEW.event_kind='instructions_withdrawn' BEGIN SELECT RAISE(ABORT,'injected'); END;");

    assert_eq!(f.delivered(), [second]);

    assert!(f.told().is_empty());
    assert_eq!(
        f.records(),
        [(
            "unreachable".into(),
            Some("the notice could not be written".into())
        )]
    );
}

// Given: one unreadable instruction, and a lane column that does not decode
// When: the lane's thread claims
// Then: it is withdrawn either way; without the revision nothing can be written, and without
//       the lead a record is kept
fn the_record_and_the_destination_are_read_apart() {
    for (damage, notices, records) in [
        (None, 1, vec![]),
        (Some("management_revision='two'"), 0, vec![]),
        (
            Some("lead_thread_id=X'01'"),
            0,
            vec![(
                "unreachable".to_owned(),
                Some("the notice could not be written".to_owned()),
            )],
        ),
    ] {
        let f = Fixture::new();
        let first = f.unreadable("s1");
        if let Some(damage) = damage {
            f.execute(&format!("UPDATE lanes SET {damage} WHERE lane_id='lane'"));
        }

        assert!(f.delivered().is_empty(), "{damage:?}");

        assert_eq!(f.state(&first), "obsolete", "{damage:?}");
        assert_eq!(f.told().len(), notices, "{damage:?}");
        assert_eq!(f.records(), records, "{damage:?}");
    }
}

// Given: an instruction that cannot be read, one of an earlier revision, one whose receipt ID
//        another notice holds, and an unreadable one of a lane with no lead
// When: the lane's thread claims
// Then: each is told with the one cause and three data fields, the leadless one is recorded,
//       and only the unreadable one stays listed, as withdrawn
fn each_reason_is_told_with_one_cause() {
    for (case, revision) in [("unreadable", 1), ("stale", 2), ("taken", 1)] {
        let f = Fixture::new();
        let first = f.supplement("s1");
        match case {
            "unreadable" => f.set(&first, "payload='not json'"),
            "stale" => {
                f.execute("UPDATE lanes SET management_revision=2 WHERE lane_id='lane'");
            }
            _ => {
                enqueue(
                    f.c(),
                    LaneNotification {
                        notification_id: String::new(),
                        lane_id: "lane".into(),
                        management_revision: 1,
                        source_thread_id: "thread".into(),
                        destination_thread_id: "lead".into(),
                        kind: LaneNotificationKind::Closed {
                            close_id: "close".into(),
                        },
                        report_seq: None,
                        created_at_ns: 2,
                    },
                )
                .unwrap();
                f.execute(&format!(
                    "UPDATE lane_notifications SET receipt_prompt_id='lane-notification:{first}' WHERE event_kind='closed'"
                ));
            }
        }

        assert!(f.delivered().is_empty(), "{case}");

        let [(_, notice)] = <[_; 1]>::try_from(f.told()).unwrap();
        assert_eq!(notice.kind, told(1, revision), "{case}");
        let kind = serde_json::to_value(&notice.kind).unwrap();
        let fields: Vec<&String> = kind
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| *key != "kind")
            .collect();
        assert_eq!(fields.len(), 3, "{case}: {fields:?}");
        let listed: Vec<_> = record_issues(f.c(), "thread")
            .unwrap()
            .into_iter()
            .filter(|row| row.instruction_seq == Some(1))
            .map(|row| (row.problem, row.state))
            .collect();
        let expected = match case {
            "unreadable" => vec![(LaneNoticeProblem::Unreadable, LaneNoticeState::Withdrawn)],
            _ => vec![],
        };
        assert_eq!(listed, expected, "{case}");
    }

    let f = Fixture::new();
    f.unreadable("s1");
    f.execute("UPDATE lanes SET policy='detached',lead_thread_id=NULL WHERE lane_id='lane'");
    assert!(f.delivered().is_empty());
    assert!(f.told().is_empty());
    assert_eq!(
        f.records(),
        [("unreachable".into(), Some("the lane has no lead".into()))]
    );
}

#[test]
fn each_withdrawal_at_delivery_tells_the_lead_apart() {
    told_apart();
    a_failed_claim_tells_nothing();
    a_notice_that_cannot_be_written_is_recorded();
    the_record_and_the_destination_are_read_apart();
    each_reason_is_told_with_one_cause();
}
