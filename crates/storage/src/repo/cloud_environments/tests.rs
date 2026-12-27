use rusqlite::{Connection, Transaction, TransactionBehavior, types::Value};

use super::*;
use crate::conversation_plan::{
    LaneLinkRequest, LaneLinked, PLAN_MAX_NODES, PLAN_MAX_OPERATIONS, PlanOperation, PlanUpdate,
};
use crate::lane_control::{
    CloseLane, LaneCloseKind, LaneCloseOutcome, LaneCloseResult, LaneCloser,
};
use crate::lanes::{LaneBrief, LanePolicy, NewLane};
use crate::repo::event::EventAccounting;
use crate::{Database, Storage, StorageConfig};

const LEAD: &str = "lead";

/// A file database with the lead thread the lanes are opened from.
pub(crate) struct Fixture {
    _dir: tempfile::TempDir,
    pub(crate) config: StorageConfig,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("cloud.db"),
            ..Default::default()
        };
        let fixture = Self { _dir: dir, config };
        fixture.through_writer(|storage| {
            storage
                .handle()
                .upsert_threads_host(&[crate::threads::ThreadUpsert {
                    thread_id: LEAD.into(),
                    root_run_id: Some("lead-root".into()),
                    chat_role: Some("Orchestrator".into()),
                    ..Default::default()
                }])
                .unwrap();
        });
        fixture
    }

    /// Opens a new connection, so a test sees what an earlier one left behind.
    pub(crate) fn db(&self) -> Database {
        Database::open(&self.config).unwrap()
    }

    fn through_writer(&self, work: impl FnOnce(&Storage)) {
        let storage = Storage::open(self.config.clone()).unwrap();
        work(&storage);
        storage.close();
    }

    fn fill_plan(&self) {
        self.through_writer(|storage| {
            let handle = storage.handle();
            let operations = (0..PLAN_MAX_NODES)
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
            for chunk in operations.chunks(PLAN_MAX_OPERATIONS) {
                let expected_revision = handle.conversation_plan_summary(LEAD).unwrap().revision;
                handle
                    .update_conversation_plan(PlanUpdate {
                        thread_id: LEAD.into(),
                        expected_revision,
                        source_run_id: None,
                        operations: chunk.to_vec(),
                    })
                    .unwrap();
            }
        });
    }
}

pub(crate) fn new_lane(n: u32, policy: LanePolicy) -> NewLane {
    NewLane {
        lane_id: format!("lane-{n}"),
        thread_id: format!("thread-{n}"),
        origin_thread_id: LEAD.into(),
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
        at_ns: 7,
    }
}

/// The same creation request as `new_lane(n, ..)` with the IDs and time of a later attempt.
pub(super) fn retry_of(n: u32, policy: LanePolicy) -> NewLane {
    NewLane {
        lane_id: format!("lane-{n}-retry"),
        thread_id: format!("thread-{n}-retry"),
        at_ns: 999,
        ..new_lane(n, policy)
    }
}

pub(crate) fn cloud() -> NewCloudBinding {
    NewCloudBinding {
        provider: ProviderTag::Fly,
        project_key: "/work/project".into(),
    }
}

/// The plan-linked creation with the limits the writer uses.
pub(super) fn linked(
    db: &Database,
    config: &StorageConfig,
    new: &NewLane,
    task_id: Option<&str>,
    binding: Option<&NewCloudBinding>,
) -> Result<LaneLinked, StorageError> {
    let request = LaneLinkRequest {
        task_id: task_id.map(str::to_owned),
        title: "the lane".into(),
        fallback_title: "lane lane-1".into(),
        parent_run_id: Some("lead-root".into()),
    };
    crate::repo::conversation_plan::create_lane_linked(
        &db.conn,
        new,
        &request,
        binding,
        &config.hard_limits,
        &mut EventAccounting::default(),
    )
    .map(|(linked, ..)| linked)
}

#[derive(Debug, Clone, Copy)]
enum Path {
    Plain,
    PlanLinked,
}

const PATHS: [Path; 2] = [Path::Plain, Path::PlanLinked];

/// Opens a lane along `path` and returns the lane the call resolved to.
fn open(
    path: Path,
    fixture: &Fixture,
    db: &Database,
    new: &NewLane,
    binding: Option<&NewCloudBinding>,
) -> Result<LaneCreation, StorageError> {
    match path {
        Path::Plain => crate::repo::lanes::create_bound(&db.conn, new, binding),
        Path::PlanLinked => {
            linked(db, &fixture.config, new, None, binding).map(|linked| linked.creation)
        }
    }
}

pub(crate) fn count(conn: &Connection, from: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {from}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

/// Lanes, the thread row of lane 1, plan links, plan events and ledger rows.
pub(super) fn creation_counts(conn: &Connection) -> [i64; 5] {
    [
        "lanes",
        "threads WHERE thread_id = 'thread-1'",
        "conversation_plan_links",
        "conversation_plan_history",
        "cloud_environments",
    ]
    .map(|from| count(conn, from))
}

fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut statement = conn.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Everything a refused creation must leave alone.
fn snapshot(conn: &Connection) -> Vec<Vec<Vec<Value>>> {
    [
        "SELECT * FROM lanes ORDER BY lane_id",
        "SELECT * FROM threads ORDER BY thread_id",
        "SELECT * FROM cloud_environments ORDER BY thread_id",
        "SELECT * FROM conversation_plans ORDER BY plan_id",
        "SELECT * FROM conversation_plan_links ORDER BY source_id",
        "SELECT * FROM conversation_plan_history ORDER BY 1, 2, 3",
    ]
    .map(|sql| rows(conn, sql))
    .to_vec()
}

fn bound(conn: &Connection, thread_id: &str) -> CloudBinding {
    match binding_for_thread(conn, thread_id).unwrap() {
        Some(CloudBindingRead::Bound(binding)) => binding,
        other => panic!("{thread_id}: expected a readable binding, got {other:?}"),
    }
}

fn expect_key_reused<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(
        matches!(
            result,
            Err(StorageError::LaneConflict(
                LaneConflictReason::CreationKeyReused
            ))
        ),
        "{result:?}"
    );
}

fn insert_row(conn: &Connection, thread_id: &str, lane_id: &str, provider: &str) {
    conn.execute(
        "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns) \
         VALUES (?1,?2,?3,?4,1)",
        params![thread_id, lane_id, provider, cloud().project_key],
    )
    .unwrap();
}

// Given: a lane opened with a cloud binding
// When: the database is reopened
// Then: the lane and its binding are both there
#[test]
fn a_lane_and_its_binding_are_both_kept_across_a_reopen() {
    let f = Fixture::new();
    let db = f.db();
    let created = crate::repo::lanes::create_bound(
        &db.conn,
        &new_lane(1, LanePolicy::Attached),
        Some(&cloud()),
    )
    .unwrap();
    assert!(created.created);
    drop(db);

    let db = f.db();
    assert_eq!(creation_counts(&db.conn), [1, 1, 0, 0, 1]);
    assert_eq!(
        bound(&db.conn, "thread-1"),
        CloudBinding {
            thread_id: "thread-1".into(),
            lane_id: "lane-1".into(),
            provider: ProviderTag::Fly,
            project_key: cloud().project_key,
            bound_at_ns: 7,
            destroy: None,
        }
    );
}

// Given: a ledger that refuses the insert
// When: a lane with a binding is opened along either path
// Then: neither the lane, its thread, a leaf nor a binding is written
#[test]
fn a_failed_binding_insert_leaves_no_lane() {
    for path in PATHS {
        let f = Fixture::new();
        let db = f.db();
        db.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_binding BEFORE INSERT ON cloud_environments \
                 BEGIN SELECT RAISE(ABORT,'injected'); END;",
            )
            .unwrap();
        let error = open(
            path,
            &f,
            &db,
            &new_lane(1, LanePolicy::Attached),
            Some(&cloud()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected"), "{path:?}: {error}");
        drop(db);
        assert_eq!(creation_counts(&f.db().conn), [0; 5], "{path:?}");
    }
}

// Given: a plan-linked creation naming a leaf that does not exist
// When: it fails
// Then: the whole call is rolled back
#[test]
fn a_named_leaf_that_cannot_be_taken_leaves_no_lane_and_no_binding() {
    let f = Fixture::new();
    let db = f.db();
    let error = linked(
        &db,
        &f.config,
        &new_lane(1, LanePolicy::Attached),
        Some("task-missing"),
        Some(&cloud()),
    )
    .unwrap_err();
    assert!(
        matches!(error, StorageError::ConversationPlan(_)),
        "{error}"
    );
    drop(db);
    assert_eq!(creation_counts(&f.db().conn), [0; 5]);
}

// Given: a detached lane, which follows no plan leaf
// When: it is opened through the plan-linked path, which commits early
// Then: the lane and the binding are both written
#[test]
fn a_detached_lane_of_the_plan_linked_path_keeps_its_binding() {
    let f = Fixture::new();
    let db = f.db();
    let result = linked(
        &db,
        &f.config,
        &new_lane(1, LanePolicy::Detached),
        None,
        Some(&cloud()),
    )
    .unwrap();
    assert!(result.creation.created && result.applied.is_none());
    drop(db);
    let db = f.db();
    assert_eq!(creation_counts(&db.conn), [1, 1, 0, 0, 1]);
    assert_eq!(bound(&db.conn, "thread-1").lane_id, "lane-1");
}

// Given: a lane and binding written in an open transaction
// When: the transaction is dropped without a commit
// Then: neither is there after a reopen
#[test]
fn an_uncommitted_creation_leaves_neither_lane_nor_binding() {
    let f = Fixture::new();
    let db = f.db();
    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate).unwrap();
    let creation = crate::repo::lanes::create_in(&tx, &new_lane(1, LanePolicy::Attached)).unwrap();
    bind_in(&tx, &creation, Some(&cloud())).unwrap();
    assert_eq!(creation_counts(&tx), [1, 1, 0, 0, 1]);
    drop(tx);
    drop(db);
    assert_eq!(creation_counts(&f.db().conn), [0; 5]);
}

// Given: a full plan
// When: a cloud lane that names no leaf is opened
// Then: only the leaf's savepoint is rolled back; the lane and its binding are committed
#[test]
fn a_leaf_that_cannot_be_made_keeps_the_lane_and_its_binding() {
    let f = Fixture::new();
    f.fill_plan();
    let db = f.db();
    let plan = |conn: &Connection| snapshot(conn).split_off(3);
    let before = plan(&db.conn);
    let result = linked(
        &db,
        &f.config,
        &new_lane(1, LanePolicy::Attached),
        None,
        Some(&cloud()),
    )
    .unwrap();
    assert!(result.creation.created && result.applied.is_none());
    assert!(matches!(
        result.link_error,
        Some(StorageError::ConversationPlan(_))
    ));
    drop(db);

    let db = f.db();
    assert_eq!(plan(&db.conn), before);
    assert_eq!(count(&db.conn, "lanes"), 1);
    assert_eq!(count(&db.conn, "conversation_plan_links"), 0);
    let stored = bound(&db.conn, "thread-1");
    let again = linked(
        &db,
        &f.config,
        &retry_of(1, LanePolicy::Attached),
        None,
        Some(&cloud()),
    )
    .unwrap();
    assert!(!again.creation.created);
    assert_eq!(count(&db.conn, "cloud_environments"), 1);
    assert_eq!(bound(&db.conn, "thread-1"), stored);
}

// Given: a cloud lane and a local lane of earlier calls
// When: their creation keys are used again
// Then: only a request for the same target finds the lane; no retry writes anything
#[test]
fn a_retry_is_accepted_only_for_the_same_target() {
    let other_provider = NewCloudBinding {
        provider: ProviderTag::Local,
        ..cloud()
    };
    let other_project = NewCloudBinding {
        project_key: "/work/other".into(),
        ..cloud()
    };
    for path in PATHS {
        let f = Fixture::new();
        let db = f.db();
        let binding = cloud();
        let targets = [(1, Some(&binding)), (2, None)];
        for (n, target) in targets {
            let created = open(path, &f, &db, &new_lane(n, LanePolicy::Attached), target).unwrap();
            assert!(created.created);
        }
        assert_eq!(count(&db.conn, "cloud_environments"), 1);

        let before = snapshot(&db.conn);
        for (n, target) in targets {
            let again = open(path, &f, &db, &retry_of(n, LanePolicy::Attached), target).unwrap();
            assert!(!again.created, "{path:?}");
            assert_eq!(again.lane.thread_id, format!("thread-{n}"));
        }
        assert_eq!(snapshot(&db.conn), before, "{path:?}");

        for (n, target) in [
            (1, None),
            (1, Some(&other_provider)),
            (1, Some(&other_project)),
            (2, Some(&binding)),
        ] {
            let retry = retry_of(n, LanePolicy::Attached);
            expect_key_reused(open(path, &f, &db, &retry, target));
        }
        assert_eq!(snapshot(&db.conn), before, "{path:?}");
    }
}

// Given: a local lane whose thread has a row this build cannot read
// When: its creation key is used again, for a local or a cloud lane
// Then: both are refused and nothing changes
#[test]
fn an_unreadable_row_refuses_a_retry_in_both_directions() {
    for path in PATHS {
        let f = Fixture::new();
        let db = f.db();
        open(path, &f, &db, &new_lane(1, LanePolicy::Attached), None).unwrap();
        insert_row(&db.conn, "thread-1", "lane-1", "unknown");
        let before = snapshot(&db.conn);
        for target in [None, Some(cloud())] {
            let retry = retry_of(1, LanePolicy::Attached);
            expect_key_reused(open(path, &f, &db, &retry, target.as_ref()));
        }
        assert_eq!(snapshot(&db.conn), before, "{path:?}");
    }
}

// Given: a readable row for the lane's thread that names another lane
// When: the creation key is used again for the row's target
// Then: it is refused
#[test]
fn a_row_of_another_lane_refuses_a_retry() {
    for path in PATHS {
        let f = Fixture::new();
        let db = f.db();
        open(path, &f, &db, &new_lane(1, LanePolicy::Attached), None).unwrap();
        insert_row(&db.conn, "thread-1", "lane-x", "fly");
        let before = snapshot(&db.conn);
        let retry = retry_of(1, LanePolicy::Attached);
        expect_key_reused(open(path, &f, &db, &retry, Some(&cloud())));
        assert_eq!(snapshot(&db.conn), before, "{path:?}");
    }
}

// Given: a project key that is empty or too long
// When: a cloud lane is opened with it
// Then: nothing of the lane is written
#[test]
fn an_invalid_project_key_opens_no_lane() {
    let f = Fixture::new();
    let db = f.db();
    for project_key in [String::new(), "p".repeat(PROJECT_KEY_MAX_BYTES + 1)] {
        let binding = NewCloudBinding {
            project_key,
            ..cloud()
        };
        for path in PATHS {
            let new = new_lane(1, LanePolicy::Attached);
            let error = open(path, &f, &db, &new, Some(&binding)).unwrap_err();
            assert!(matches!(error, StorageError::LaneInvalid(_)), "{error}");
        }
    }
    assert_eq!(creation_counts(&db.conn), [0; 5]);
}

// Given: a lane of the same creation request that stands before a peer's open
// When: the peer's open reaches it
// Then: it is refused as a conflict, whether the stored row is readable or not
#[test]
fn a_federated_open_never_adopts_a_cloud_lane() {
    use crate::federation::{FederatedOpen, OpContext};
    use crate::repo::federation::{open_lane, proxy_thread_id, register_peer};

    let request = |instance: String| FederatedOpen {
        context: OpContext {
            peer_id: "peer".into(),
            expected_instance: instance,
            op_id: "open-1".into(),
            request_hash: "hash".into(),
            at_ns: 7,
        },
        local_lane_id: "local-1".into(),
        lane: NewLane {
            origin_thread_id: proxy_thread_id("peer"),
            creation_key: "open-1".into(),
            ..new_lane(1, LanePolicy::Attached)
        },
    };

    let f = Fixture::new();
    let db = f.db();
    let instance = register_peer(&db.conn, "peer", 1).unwrap().instance_id;
    let opened = open_lane(&db.conn, &request(instance)).unwrap();
    assert!(opened.outcome.applied);
    assert_eq!(count(&db.conn, "cloud_environments"), 0);

    for readable in [true, false] {
        let f = Fixture::new();
        let db = f.db();
        let open = request(register_peer(&db.conn, "peer", 1).unwrap().instance_id);
        let binding = cloud();
        crate::repo::lanes::create_bound(&db.conn, &open.lane, readable.then_some(&binding))
            .unwrap();
        if !readable {
            insert_row(&db.conn, "thread-1", "lane-1", "unknown");
        }
        let before = snapshot(&db.conn);

        let refused = open_lane(&db.conn, &open).unwrap();

        assert!(!refused.outcome.applied, "readable={readable}");
        assert_eq!(refused.outcome.code, "lane_conflict");
        assert_eq!(count(&db.conn, "federation_ops"), 0);
        assert_eq!(count(&db.conn, "federation_lanes"), 0);
        assert_eq!(snapshot(&db.conn), before);
    }
}

pub(crate) fn close_request(
    lane_id: &str,
    expected_request_revision: u64,
    at_ns: i64,
) -> CloseLane {
    CloseLane {
        closer: LaneCloser::Human {
            surface: "test".into(),
            client_id: None,
        },
        kind: LaneCloseKind::Discarded,
        lane_id: lane_id.into(),
        ready_seq: None,
        expected_management_revision: 1,
        expected_request_revision,
        note: "done".into(),
        verification_id: None,
        at_ns,
    }
}

pub(crate) fn close(db: &Database, lane_id: &str, revision: u64, at_ns: i64) -> LaneCloseResult {
    let request = close_request(lane_id, revision, at_ns);
    crate::repo::lane_control::close_lane(&db.conn, request)
        .unwrap()
        .0
}

fn cloud_lane(f: &Fixture) -> Database {
    let db = f.db();
    crate::repo::lanes::create_bound(&db.conn, &new_lane(1, LanePolicy::Attached), Some(&cloud()))
        .unwrap();
    db
}

// Given: a cloud lane
// When: its close is rolled back, and then committed
// Then: the destroy request exists exactly when the close does
#[test]
fn the_destroy_request_commits_with_the_close() {
    let f = Fixture::new();
    let db = cloud_lane(&f);
    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate).unwrap();
    crate::repo::lane_control::close_lane_in(
        &tx,
        close_request("lane-1", 0, 50),
        crate::repo::lane_control::CloseArchive::Explicit,
        &mut Vec::new(),
    )
    .unwrap();
    assert!(bound(&tx, "thread-1").destroy.is_some());
    drop(tx);
    drop(db);

    let db = f.db();
    assert_eq!(count(&db.conn, "lane_closes"), 0);
    assert_eq!(bound(&db.conn, "thread-1").destroy, None);
    let result = close(&db, "lane-1", 0, 50);
    drop(db);

    assert_eq!(
        bound(&f.db().conn, "thread-1").destroy,
        Some(DestroyRequest {
            requested_at_ns: 50,
            close_id: result.close_id,
        })
    );
}

// Given: a closed cloud lane
// When: the close is retried, input clears it and the lane is closed again
// Then: the first destroy request stays
#[test]
fn input_and_later_closes_keep_the_first_destroy_request() {
    let f = Fixture::new();
    let db = cloud_lane(&f);
    let first = close(&db, "lane-1", 0, 50);
    let recorded = bound(&db.conn, "thread-1");

    let repeated = close(&db, "lane-1", 0, 60);
    assert_eq!(repeated.outcome, LaneCloseOutcome::AlreadyClosed);
    assert_eq!(bound(&db.conn, "thread-1"), recorded);

    crate::repo::lane_control::input_progress(&db.conn, "lane-1", true, true, 60).unwrap();
    let standing = "lanes WHERE current_close_id IS NOT NULL";
    assert_eq!(count(&db.conn, standing), 0);
    assert_eq!(bound(&db.conn, "thread-1"), recorded);

    let second = close(&db, "lane-1", 1, 70);
    assert_eq!(second.outcome, LaneCloseOutcome::Closed);
    assert_ne!(second.close_id, first.close_id);
    assert_eq!(bound(&db.conn, "thread-1"), recorded);
    assert_eq!(recorded.destroy.unwrap().close_id, first.close_id);
}

// Given: a local lane
// When: it is closed
// Then: the close succeeds and the ledger stays empty
#[test]
fn closing_a_local_lane_writes_nothing_to_the_ledger() {
    let f = Fixture::new();
    let db = f.db();
    crate::repo::lanes::create(&db.conn, &new_lane(1, LanePolicy::Attached)).unwrap();
    assert_eq!(
        close(&db, "lane-1", 0, 50).outcome,
        LaneCloseOutcome::Closed
    );
    assert_eq!(count(&db.conn, "cloud_environments"), 0);
}

// Given: a ledger row with a committed destroy request
// When: SQL tries to change, clear, replace or delete it
// Then: a trigger refuses each and the row stays as it was
#[test]
fn a_ledger_row_cannot_be_rewritten_replaced_or_deleted() {
    let f = Fixture::new();
    let db = cloud_lane(&f);
    close(&db, "lane-1", 0, 50);
    // REPLACE must be refused with the pragma the product runs with.
    let recursive: i64 = db
        .conn
        .query_row("PRAGMA recursive_triggers", [], |row| row.get(0))
        .unwrap();
    assert_eq!(recursive, 0);
    let ledger = |conn: &Connection| rows(conn, "SELECT * FROM cloud_environments");
    let before = ledger(&db.conn);

    let immutable = "cloud binding is immutable";
    let kept_request = "a destroy request is never cleared or replaced";
    let replaced = "cloud environment records are never replaced";
    let cases = [
        ("UPDATE cloud_environments SET thread_id='other'", immutable),
        ("UPDATE cloud_environments SET lane_id='other'", immutable),
        ("UPDATE cloud_environments SET provider='local'", immutable),
        (
            "UPDATE cloud_environments SET project_key='other'",
            immutable,
        ),
        ("UPDATE cloud_environments SET bound_at_ns=0", immutable),
        (
            "UPDATE OR REPLACE cloud_environments SET thread_id='other'",
            immutable,
        ),
        (
            "UPDATE cloud_environments SET destroy_requested_at_ns=NULL, destroy_reason=NULL, \
             destroy_close_id=NULL",
            kept_request,
        ),
        (
            "UPDATE cloud_environments SET destroy_close_id='other'",
            kept_request,
        ),
        (
            "INSERT OR REPLACE INTO cloud_environments(thread_id,lane_id,provider,project_key,\
             bound_at_ns) VALUES ('thread-1','lane-x','fly','p',1)",
            replaced,
        ),
        (
            "INSERT OR REPLACE INTO cloud_environments(thread_id,lane_id,provider,project_key,\
             bound_at_ns) VALUES ('thread-x','lane-1','fly','p',1)",
            replaced,
        ),
        (
            "DELETE FROM cloud_environments",
            "cloud environment records are kept",
        ),
    ];
    for (sql, refusal) in cases {
        let error = db.conn.execute(sql, []).unwrap_err();
        assert!(error.to_string().contains(refusal), "{sql}: {error}");
        assert_eq!(ledger(&db.conn), before, "{sql}");
    }
}

// Given: one good row among rows with an unknown provider or reason, mistyped values,
// half a destroy request and an ID that must not be named
// When: the ledger is read
// Then: each bad row is unreadable on its own and a thread without a row is local
#[test]
fn an_unreadable_row_does_not_stop_the_others() {
    let db = Database::open_in_memory().unwrap();
    insert_row(&db.conn, "good", "lane-good", "local");
    insert_row(&db.conn, "provider", "lane-provider", "other-cloud");
    insert_row(&db.conn, "bad\nname", "lane-name", "other-cloud");
    db.conn
        .execute_batch(
            "INSERT INTO cloud_environments VALUES ('reason','l1','fly','p',1,2,'idle','c');
             INSERT INTO cloud_environments VALUES ('blob','l2','fly',x'00',1,NULL,NULL,NULL);
             INSERT INTO cloud_environments VALUES ('text-time','l3','fly','p','soon',NULL,NULL,NULL);
             INSERT INTO cloud_environments VALUES ('time-only','l4','fly','p',1,2,NULL,NULL);
             INSERT INTO cloud_environments VALUES ('reason-only','l5','fly','p',1,NULL,'lane_closed',NULL);
             INSERT INTO cloud_environments VALUES ('no-close','l6','fly','p',1,2,'lane_closed',NULL);",
        )
        .unwrap();
    let unreadable = [
        "blob",
        "no-close",
        "provider",
        "reason",
        "reason-only",
        "text-time",
        "time-only",
    ];

    let mut readable = Vec::new();
    let mut named = Vec::new();
    let mut unnamed = 0;
    for row in all_bindings(&db.conn).unwrap() {
        match row {
            CloudBindingRead::Bound(binding) => readable.push(binding.thread_id),
            CloudBindingRead::Unreadable {
                thread_id: Some(id),
            } => named.push(id),
            CloudBindingRead::Unreadable { thread_id: None } => unnamed += 1,
        }
    }
    named.sort();

    assert_eq!(readable, ["good"]);
    assert_eq!(named, unreadable);
    assert_eq!(unnamed, 1);
    for thread_id in unreadable {
        assert_eq!(
            binding_for_thread(&db.conn, thread_id).unwrap(),
            Some(CloudBindingRead::Unreadable {
                thread_id: Some(thread_id.into())
            })
        );
    }
    assert_eq!(bound(&db.conn, "good").provider, ProviderTag::Local);
    assert_eq!(binding_for_thread(&db.conn, "local-thread").unwrap(), None);
}

// Given: a database whose ledger cannot be queried
// When: it is read
// Then: the SQL failure is an error, not an unreadable or local answer
#[test]
fn an_sql_failure_is_returned() {
    let conn = Connection::open_in_memory().unwrap();
    assert!(binding_for_thread(&conn, "thread-1").is_err());
    assert!(all_bindings(&conn).is_err());
}

// Given: the writer's public lane operations
// When: lanes are opened, opened with a leaf, opened by a peer and closed
// Then: the ledger stays empty
#[test]
fn product_operations_bind_nothing() {
    use crate::federation::{FederatedOpen, OpContext};

    let f = Fixture::new();
    f.through_writer(|storage| {
        let handle = storage.handle();
        handle
            .create_lane(new_lane(1, LanePolicy::Attached))
            .unwrap();
        handle
            .create_lane_with_plan_link(
                new_lane(2, LanePolicy::Attached),
                LaneLinkRequest {
                    task_id: None,
                    title: "the lane".into(),
                    fallback_title: "lane lane-2".into(),
                    parent_run_id: Some("lead-root".into()),
                },
            )
            .unwrap();
        let expected_instance = handle
            .federation_register_peer("peer".into(), 1)
            .unwrap()
            .instance_id;
        let proxy = crate::repo::federation::proxy_thread_id("peer");
        let opened = handle
            .federation_open_lane(FederatedOpen {
                context: OpContext {
                    peer_id: "peer".into(),
                    expected_instance,
                    op_id: "open-3".into(),
                    request_hash: "hash".into(),
                    at_ns: 7,
                },
                local_lane_id: "local-3".into(),
                lane: NewLane {
                    origin_thread_id: proxy,
                    ..new_lane(3, LanePolicy::Attached)
                },
            })
            .unwrap();
        assert!(opened.outcome.applied);
        handle
            .close_lane_with_reminders(close_request("lane-1", 0, 50))
            .unwrap();
    });
    let db = f.db();
    assert_eq!(count(&db.conn, "lanes"), 3);
    assert_eq!(count(&db.conn, "lane_closes"), 1);
    assert_eq!(count(&db.conn, "cloud_environments"), 0);
}
