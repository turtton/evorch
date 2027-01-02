//! ADR 0044 §5: the records of withdrawals whose lead has not been, or could not be, told.
use rusqlite::{Connection, params};

use super::*;
use crate::lanes::{LaneBrief, LanePolicy, NewLane};

struct Fixture {
    _dir: tempfile::TempDir,
    db: crate::Database,
}

impl Fixture {
    fn new(lanes: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Database::open(&crate::StorageConfig {
            db_path: dir.path().join("records.db"),
            ..Default::default()
        })
        .unwrap();
        let f = Self { _dir: dir, db };
        for id in lanes {
            crate::repo::lanes::create(
                f.c(),
                &NewLane {
                    lane_id: (*id).into(),
                    thread_id: format!("thread-{id}"),
                    origin_thread_id: "lead".into(),
                    origin_run_id: "lead-root".into(),
                    creation_key: format!("open-{id}"),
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
                    project_id: None,
                    project_root: None,
                    title: None,
                    at_ns: 1,
                },
            )
            .unwrap();
        }
        f
    }
    fn c(&self) -> &Connection {
        &self.db.conn
    }
    fn execute(&self, sql: &str) {
        self.c().execute_batch(sql).unwrap();
    }
    /// A record as an update collects it.
    fn collected(&self, lane: &str) {
        self.c()
            .execute(
                "INSERT INTO lane_instruction_withdrawals(lane_id,withdrawn_instructions,cause,change_revision,notice,recorded_at_ns) VALUES (?1,2,'update_closed_lane',1,'not_yet',7)",
                params![lane],
            )
            .unwrap();
    }
    fn count(&self, sql: &str) -> u64 {
        self.c()
            .query_row(&format!("SELECT COUNT(*) FROM {sql}"), [], |r| r.get(0))
            .unwrap()
    }
    fn record(&self, lane: &str) -> (String, Option<String>) {
        self.c()
            .query_row(
                "SELECT notice,reason FROM lane_instruction_withdrawals WHERE lane_id=?1",
                [lane],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }
    fn lead(&self, lane: &str, thread: &str) {
        self.execute(&format!(
            "UPDATE lanes SET lead_thread_id='{thread}' WHERE lane_id='{lane}'"
        ));
    }
}

fn unreachable(reason: &str) -> (String, Option<String>) {
    ("unreachable".into(), Some(reason.into()))
}

// Given: collected records of lanes led here, on another core, by nobody, with a lead column
//        that does not decode and one record that does not
// When: delivery starts, twice
// Then: each is told or says why not, once; the damaged record is left and listed unreadable
#[test]
fn pending_records_are_told_once_and_failures_stay_visible() {
    let lanes = ["local", "linked", "ended", "leadless", "damaged", "garbled"];
    let f = Fixture::new(&lanes);
    f.execute("INSERT INTO federation_peers(peer_id,proxy_thread_id,registered_at_ns) VALUES ('peer-linked','fed-proxy-linked',1),('peer-ended','fed-proxy-ended',1);
        INSERT INTO federation_lanes(remote_lane_id,peer_id,local_lane_id,state,terminal_seq) VALUES ('linked','peer-linked','far-1','active',NULL),('ended','peer-ended','far-2','ended',1);
        UPDATE lanes SET policy='detached',lead_thread_id=NULL WHERE lane_id='leadless';
        UPDATE lanes SET lead_thread_id=X'01' WHERE lane_id='damaged';");
    f.lead("linked", "fed-proxy-linked");
    f.lead("ended", "fed-proxy-ended");
    for lane in lanes {
        f.collected(lane);
    }
    f.execute(
        "PRAGMA ignore_check_constraints=ON;
        UPDATE lane_instruction_withdrawals SET change_revision='x' WHERE lane_id='garbled';
        PRAGMA ignore_check_constraints=OFF;",
    );

    assert_eq!(send_pending(f.c(), 0, 64, 9).unwrap(), None);

    assert_eq!(f.record("local"), ("sent".into(), None));
    assert_eq!(f.record("linked"), ("sent".into(), None));
    assert_eq!(
        f.record("ended"),
        unreachable("the link to the lead's core has ended")
    );
    assert_eq!(f.record("leadless"), unreachable("the lane has no lead"));
    assert_eq!(
        f.record("damaged"),
        unreachable("the notice could not be written")
    );
    assert_eq!(f.record("garbled").0, "not_yet");
    assert_eq!(
        records(f.c(), "thread-garbled").unwrap(),
        [LaneWithdrawalRow::Unreadable {
            lane_id: Some("garbled".into())
        }]
    );
    let told = "lane_notifications WHERE event_kind='instructions_withdrawn'";
    assert_eq!(f.count(told), 1);
    assert_eq!(
        f.count("federation_journal WHERE kind='instructions_withdrawn'"),
        1
    );

    assert_eq!(send_pending(f.c(), 0, 64, 10).unwrap(), None);
    assert_eq!(f.count(told), 1);
    assert_eq!(f.count("federation_journal"), 1);
}

// Given: a record of a lane
// When: the threads of the lane, its lead and another list their records
// Then: the lane and its lead see it while it exists, and no one once the lane is deleted
#[test]
fn records_are_listed_to_the_lane_and_its_lead_while_they_exist() {
    let f = Fixture::new(&["lane"]);
    f.collected("lane");
    let listed = vec![LaneWithdrawalRow::Record {
        lane_id: Some("lane".into()),
        withdrawn_instructions: 2,
        cause: WithdrawalCause::UpdateClosedLane,
        change_revision: 1,
        recorded_at_ns: 7,
        notice: LaneWithdrawalRowNotice::NotYet,
    }];

    assert_eq!(records(f.c(), "thread-lane").unwrap(), listed);
    assert_eq!(records(f.c(), "lead").unwrap(), listed);
    assert!(records(f.c(), "someone").unwrap().is_empty());

    f.execute("INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) VALUES ('thread-lane','family',5)");
    assert!(records(f.c(), "thread-lane").unwrap().is_empty());
    assert!(records(f.c(), "lead").unwrap().is_empty());
}

// Given: a notice whose outbox row cannot be inserted, and the failures a write can raise
// When: it is written
// Then: nothing of it stays, and only a failure of the data lets the caller go on
#[test]
fn a_failed_notice_leaves_no_partial_write_and_is_sorted() {
    let f = Fixture::new(&["lane"]);
    f.execute("CREATE TRIGGER fail_notice BEFORE INSERT ON lane_notifications BEGIN SELECT RAISE(ABORT,'injected'); END;");
    let withdrawal = Withdrawal {
        lane_id: "lane",
        lane_thread_id: "thread-lane",
        management_revision: 1,
        count: 1,
        cause: WithdrawalCause::ManagementChange,
        change_revision: 1,
        at_ns: 1,
    };

    assert!(!notify(f.c(), &withdrawal, "lead", None).unwrap());
    assert_eq!(f.count("lane_delivery_keys"), 0);
    assert_eq!(f.count("lane_notifications"), 0);

    let sqlite = |code| {
        StorageError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        ))
    };
    for data in [
        StorageError::Serialization("x".into()),
        StorageError::SecretDetected {
            entity: "lane_notification",
            field: "payload",
            rule: crate::error::SecretRule::KnownCredentialValue,
        },
        StorageError::Tombstoned {
            run_id: None,
            thread_id: None,
        },
        sqlite(rusqlite::ffi::SQLITE_CONSTRAINT),
    ] {
        assert!(matches!(withdrawal_failure(&data), Failure::Data), "{data}");
    }
    for database in [
        sqlite(rusqlite::ffi::SQLITE_BUSY),
        sqlite(rusqlite::ffi::SQLITE_IOERR),
        sqlite(rusqlite::ffi::SQLITE_FULL),
        StorageError::WriterClosed,
    ] {
        assert!(
            matches!(withdrawal_failure(&database), Failure::Database),
            "{database}"
        );
    }
}

#[test]
fn a_corrupt_remote_peer_row_records_an_unwritten_management_withdrawal() {
    let f = Fixture::new(&["lane"]);
    f.execute(
        "INSERT INTO threads(thread_id,root_run_id,chat_role,source,created_at_ns,updated_at_ns)
            VALUES ('lead','lead-root','Orchestrator','host',1,1);
         INSERT INTO run_contexts(run_id,role,name,config_json,checkpoints_json,terminal_phase,restorable,updated_at_ns)
            VALUES ('lead-root','Orchestrator','chat:Orchestrator:lead','{}','[]','Done',1,1);",
    );
    crate::repo::lanes::start_run(f.c(), "lane", 0, "lane-root", 2).unwrap();
    crate::repo::lane_instructions::apply(
        f.c(),
        &crate::lane_instructions::LaneInstructionRequest {
            operation_id: "instruction".into(),
            lane_id: "lane".into(),
            expected_management_revision: 1,
            expected_brief_revision: 1,
            action: crate::lane_instructions::LaneInstructionAction::Supplement {
                message: "continue".into(),
            },
        },
        &crate::lane_instructions::LaneInstructionActor {
            thread_id: "lead".into(),
            root_run_id: "lead-root".into(),
        },
        2,
    )
    .unwrap();
    f.execute(
        "INSERT INTO federation_peers(peer_id,proxy_thread_id,registered_at_ns)
            VALUES ('remote-peer','fed-proxy-remote',1);
         UPDATE lanes SET lead_thread_id='fed-proxy-remote' WHERE lane_id='lane';
         UPDATE federation_peers SET peer_id=X'01' WHERE proxy_thread_id='fed-proxy-remote';",
    );

    let change = crate::repo::lane_management::apply(
        f.c(),
        &crate::lane_management::LaneManagementRequest {
            operation_id: "change".into(),
            lane_id: "lane".into(),
            expected_management_revision: 1,
            action: crate::lane_management::LaneManagementAction::SetPolicy {
                policy: crate::lane_management::ManagedLanePolicy::Summary,
            },
        },
        &crate::lane_management::LaneManagementActor::User,
        Some(crate::lane_management::LaneAttachGuard {
            pinned: false,
            archived: false,
        }),
        9,
    )
    .unwrap();

    assert!(change.changed);
    assert_eq!(change.withdrawn_instructions, Some(1));
    assert!(!change.local_withdrawal_notice);
    assert_eq!(
        f.record("lane"),
        unreachable("the notice could not be written")
    );
}
