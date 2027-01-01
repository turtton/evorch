//! PR-A acceptance tests of the cloud lane records (A3 to A11 and A17).

mod destroy;
mod uses;

use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, types::Value,
};

use super::*;
use crate::lanes::LanePolicy;
use crate::repo::cloud_environments::tests::{
    Fixture, close, close_request, cloud, count, new_lane,
};
use crate::{Database, Storage, StorageConfig};

const PROJECT: &str = "/work/project";

const RECORD_TABLES: [&str; 5] = [
    "cloud_restores",
    "cloud_incarnations",
    "cloud_start_ops",
    "cloud_start_outcomes",
    "cloud_waivers",
];

fn thread(lane: u32) -> String {
    format!("thread-{lane}")
}

/// A lane bound to a Fly environment.
fn cloud_lane(db: &Database, lane: u32) {
    crate::repo::lanes::create_bound(
        &db.conn,
        &new_lane(lane, LanePolicy::Attached),
        Some(&cloud()),
    )
    .unwrap();
}

fn restore(db: &Database, at_ns: i64) -> CloudRestore {
    begin_restore(&db.conn, at_ns).unwrap().unwrap()
}

fn epoch(db: &Database) -> Epoch {
    latest_epoch(&db.conn).unwrap().unwrap()
}

fn incarnate(db: &Database, lane: u32, at_epoch: Epoch) {
    record_first_incarnation(
        &db.conn,
        &thread(lane),
        &format!("env-{lane}"),
        at_epoch,
        100,
    )
    .unwrap()
    .unwrap();
}

/// A fixture with `lanes` bound lanes, one restore and their first incarnations.
fn ready(lanes: u32) -> (Fixture, Database) {
    let f = Fixture::new();
    let db = f.db();
    (1..=lanes).for_each(|lane| cloud_lane(&db, lane));
    let at_epoch = restore(&db, 10).mark.epoch;
    (1..=lanes).for_each(|lane| incarnate(&db, lane, at_epoch));
    (f, db)
}

fn new_start(lane: u32, kind: StartKindTag, at_epoch: Epoch) -> NewCloudStart {
    NewCloudStart {
        thread_id: thread(lane),
        incarnation: 1,
        kind,
        epoch: at_epoch,
        at_ns: 200,
    }
}

fn start(db: &Database, lane: u32, kind: StartKindTag) -> StartRecord {
    record_start(&db.conn, &new_start(lane, kind, epoch(db)))
        .unwrap()
        .unwrap()
}

fn key(start: &StartRecord) -> StartKey {
    StartKey {
        thread_id: start.thread_id.clone(),
        incarnation: start.incarnation,
        op_id: start.op_id,
    }
}

fn outcome(
    db: &Database,
    start: &StartRecord,
    tag: StartOutcomeTag,
) -> Result<StartState, OutcomeRefusal> {
    record_outcome(&db.conn, &key(start), tag, 300).unwrap()
}

fn target(start: &StartRecord) -> WaiverTarget {
    WaiverTarget::Start {
        thread_id: start.thread_id.clone(),
        incarnation: start.incarnation,
        op_id: start.op_id,
        kind: start.kind,
    }
}

fn human() -> WaiverProvenance {
    WaiverProvenance {
        surface: WaiverSurface::Desktop,
        client_id: "client-1".into(),
    }
}

fn waive(db: &Database, target: &WaiverTarget) -> Result<WaiverRecord, WaiverRefusal> {
    record_waiver(&db.conn, target, &human(), 400).unwrap()
}

fn by_op(mut starts: Vec<StartRecord>) -> Vec<StartRead> {
    starts.sort_by_key(|start| start.op_id);
    starts.into_iter().map(StartRead::Readable).collect()
}

fn state_of(restore: &CloudRestore, op_id: u64) -> StartState {
    let readable_epoch = restore
        .ledger
        .starts
        .iter()
        .find_map(|read| match read {
            StartRead::Readable(start) if start.op_id == op_id => Some(Some(start.epoch)),
            StartRead::Unreadable { op_id: other, .. } if *other == op_id => Some(None),
            _ => None,
        })
        .expect("a start with this ID");
    start_state(
        op_id,
        readable_epoch,
        &restore.ledger.outcomes,
        restore.mark.epoch,
    )
}

fn table(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn everything(conn: &Connection) -> Vec<Vec<Vec<Value>>> {
    RECORD_TABLES.map(|name| table(conn, name)).to_vec()
}

fn refused(conn: &Connection, sql: &str) {
    assert!(conn.execute(sql, []).is_err(), "accepted: {sql}");
}

/// Runs `sql` with the admission trigger of `name` and the CHECK constraints off, to plant a
/// row no build can write.
fn plant(conn: &Connection, name: &str, sql: &str) {
    let trigger = format!("{name}_admit");
    let definition: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1",
            [&trigger],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    if definition.is_some() {
        conn.execute_batch(&format!("DROP TRIGGER {trigger}"))
            .unwrap();
    }
    conn.execute_batch("PRAGMA ignore_check_constraints=ON")
        .unwrap();
    conn.execute_batch(sql).unwrap();
    conn.execute_batch("PRAGMA ignore_check_constraints=OFF")
        .unwrap();
    if let Some(definition) = definition {
        conn.execute_batch(&definition).unwrap();
    }
}

// A3
// Given: a file database with a start in each state and a waiver of the unknown one
// When: the storage is closed, reopened and restored again
// Then: every row and the provenance are still there, and the states are derived from them
#[test]
fn every_record_is_kept_across_a_reopen() {
    let f = Fixture::new();
    let storage = Storage::open(f.config.clone()).unwrap();
    let handle = storage.handle();
    handle
        .bind_cloud_for_test(
            "thread-1".into(),
            "lane-1".into(),
            ProviderTag::Fly,
            PROJECT.into(),
            1,
        )
        .unwrap();
    let first = handle.begin_cloud_restore(10).unwrap().unwrap();
    let first_mark = RestoreMark {
        epoch: Epoch(1),
        at_ns: 10,
    };
    assert_eq!(first.mark, first_mark);
    let incarnation = handle
        .record_first_cloud_incarnation("thread-1".into(), "env-1".into(), Epoch(1), 100)
        .unwrap()
        .unwrap();
    let record = |kind| {
        handle
            .record_cloud_start(new_start(1, kind, Epoch(1)))
            .unwrap()
            .unwrap()
    };
    let unknown = record(StartKindTag::Create);
    let effect = record(StartKindTag::Fork);
    let noop = record(StartKindTag::Wake);
    let silent = record(StartKindTag::Wake);
    let answered = [
        (&unknown, StartOutcomeTag::Unknown, StartState::Unknown),
        (
            &effect,
            StartOutcomeTag::Effect,
            StartState::Resolved(StartOutcomeTag::Effect),
        ),
        (
            &noop,
            StartOutcomeTag::NoOp,
            StartState::Resolved(StartOutcomeTag::NoOp),
        ),
    ];
    for (start, tag, state) in answered {
        assert_eq!(
            handle
                .record_cloud_start_outcome(key(start), tag, 300)
                .unwrap(),
            Ok(state)
        );
    }
    let waiver = handle
        .record_cloud_waiver(target(&unknown), human(), 400)
        .unwrap()
        .unwrap();
    storage.close();

    let storage = Storage::open(f.config.clone()).unwrap();
    let again = storage.handle().begin_cloud_restore(20).unwrap().unwrap();
    let after_first = storage
        .handle()
        .first_cloud_restore_after(Epoch(1))
        .unwrap();
    storage.close();

    assert_eq!(after_first, Ok(Some(again.mark)));
    assert_eq!(again.mark.epoch, Epoch(2));
    let ledger = &again.ledger;
    assert!(matches!(
        ledger.bindings.as_slice(),
        [CloudBindingRead::Bound(binding)]
            if binding.thread_id == "thread-1" && binding.project_key == PROJECT
    ));
    assert_eq!(
        ledger.incarnations,
        [IncarnationRead::Readable(incarnation)]
    );
    assert_eq!(
        ledger.starts,
        by_op(vec![
            unknown.clone(),
            effect.clone(),
            noop.clone(),
            silent.clone()
        ])
    );
    let mut outcomes = answered.map(|(start, outcome, _)| OutcomeRecord {
        op_id: start.op_id,
        outcome,
        at_ns: 300,
    });
    outcomes.sort_by_key(|record| record.op_id);
    assert_eq!(ledger.outcomes, outcomes.map(OutcomeRead::Readable));
    assert_eq!(ledger.waivers, [WaiverRead::Readable(waiver)]);
    assert_eq!(ledger.unreadable_restores, []);
    for (start, state) in [
        (&silent, StartState::Unknown),
        (&unknown, StartState::Unknown),
        (&effect, StartState::Resolved(StartOutcomeTag::Effect)),
        (&noop, StartState::Resolved(StartOutcomeTag::NoOp)),
    ] {
        assert_eq!(state_of(&again, start.op_id), state);
    }
}

// A4 (a), (b), (e)
// Given: a lane with a recorded start and a lane without an incarnation
// When: both are closed
// Then: the start stays; no start or incarnation is recorded afterwards, by the API or by SQL
#[test]
fn a_close_fences_starts_and_incarnations() {
    let (_f, db) = ready(1);
    cloud_lane(&db, 2);
    let before = start(&db, 1, StartKindTag::Create);
    close(&db, "lane-1", 0, 50);
    close(&db, "lane-2", 0, 50);
    assert_eq!(count(&db.conn, "cloud_start_ops"), 1);
    assert_eq!(
        count(
            &db.conn,
            "cloud_environments WHERE destroy_requested_at_ns=50"
        ),
        2
    );

    let now = epoch(&db);
    assert_eq!(
        record_start(&db.conn, &new_start(1, StartKindTag::Wake, now)).unwrap(),
        Err(StartRefusal::Fenced)
    );
    assert_eq!(
        record_first_incarnation(&db.conn, "thread-2", "env-2", now, 100).unwrap(),
        Err(IncarnationRefusal::Fenced)
    );

    let kept = everything(&db.conn);
    let insert_start = db.conn.execute(
        "INSERT INTO cloud_start_ops SELECT op_id + 1, thread_id, incarnation, kind, provider, \
         env_name, project_key, epoch, recorded_at_ns FROM cloud_start_ops WHERE op_id=?1",
        [before.op_id],
    );
    let insert_incarnation = db.conn.execute(
        "INSERT INTO cloud_incarnations VALUES ('thread-2',1,'fly','env-2',?1,1)",
        [now.0],
    );
    for attempt in [insert_start, insert_incarnation] {
        let error = attempt.unwrap_err().to_string();
        assert!(error.contains("refused"), "{error}");
    }
    assert_eq!(everything(&db.conn), kept);
}

// A4 (c)
// Given: a closed lane that input has reopened
// When: a start is recorded
// Then: it is still fenced
#[test]
fn a_reopened_lane_stays_fenced() {
    let (_f, db) = ready(1);
    close(&db, "lane-1", 0, 50);
    crate::repo::lane_control::input_progress(&db.conn, "lane-1", true, true, 60).unwrap();
    assert_eq!(
        count(&db.conn, "lanes WHERE current_close_id IS NOT NULL"),
        0
    );
    assert_eq!(
        record_start(&db.conn, &new_start(1, StartKindTag::Wake, epoch(&db))).unwrap(),
        Err(StartRefusal::Fenced)
    );
}

/// A second connection that fails at once instead of waiting for the write lock.
fn impatient(f: &Fixture) -> Database {
    let db = f.db();
    db.conn.execute_batch("PRAGMA busy_timeout=0").unwrap();
    db
}

fn assert_busy<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    let error = result.expect_err("the write lock is held").to_string();
    assert!(error.contains("locked"), "{error}");
}

// A4 (d)
// Given: two connections, one holding the write transaction of a start it has checked
// When: the other closes the lane
// Then: the close cannot commit before the start, and both records stand afterwards
#[test]
fn a_close_cannot_slip_between_the_fence_check_and_the_start() {
    let (f, db) = ready(1);
    let closer = impatient(&f);
    let now = epoch(&db);
    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate).unwrap();
    record_start_in(&tx, &new_start(1, StartKindTag::Create, now))
        .unwrap()
        .unwrap();
    assert_busy(
        crate::repo::lane_control::close_lane(&closer.conn, close_request("lane-1", 0, 50))
            .map(|(result, _)| result),
    );
    tx.commit().unwrap();
    close(&closer, "lane-1", 0, 50);
    assert_eq!(count(&db.conn, "cloud_start_ops"), 1);
    assert_eq!(
        count(
            &db.conn,
            "cloud_environments WHERE destroy_requested_at_ns=50"
        ),
        1
    );
}

// A4 (d), the other order
// Given: two connections, one holding an uncommitted close
// When: the other records a start
// Then: it cannot read past the close and is fenced once the close commits
#[test]
fn a_start_cannot_pass_an_uncommitted_close() {
    let (f, db) = ready(1);
    let starter = impatient(&f);
    let request = new_start(1, StartKindTag::Create, epoch(&db));
    let tx = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate).unwrap();
    crate::repo::lane_control::close_lane_in(
        &tx,
        close_request("lane-1", 0, 50),
        crate::repo::lane_control::CloseArchive::Explicit,
        &mut Vec::new(),
    )
    .unwrap();
    assert_busy(record_start(&starter.conn, &request));
    tx.commit().unwrap();
    assert_eq!(
        record_start(&starter.conn, &request).unwrap(),
        Err(StartRefusal::Fenced)
    );
    assert_eq!(count(&db.conn, "cloud_start_ops"), 0);
}

// Given: lanes in each state that refuses a new record
// When: an incarnation or a start is recorded
// Then: each is refused with its reason and nothing is written
#[test]
fn starts_and_incarnations_name_why_they_are_refused() {
    let f = Fixture::new();
    let db = f.db();
    cloud_lane(&db, 1);
    cloud_lane(&db, 2);
    let request = new_start(1, StartKindTag::Create, Epoch(1));
    let incarnation = |at: Epoch, thread: &str, name: &str| {
        record_first_incarnation(&db.conn, thread, name, at, 100).unwrap()
    };
    let started = |request: &NewCloudStart| record_start(&db.conn, request).unwrap();

    assert_eq!(started(&request), Err(StartRefusal::NoRestore));
    assert_eq!(
        incarnation(Epoch(1), "thread-1", "env-1"),
        Err(IncarnationRefusal::NoRestore)
    );
    restore(&db, 10);
    let now = restore(&db, 20).mark.epoch;
    assert_eq!(started(&request), Err(StartRefusal::StaleEpoch));
    assert_eq!(
        incarnation(Epoch(1), "thread-1", "env-1"),
        Err(IncarnationRefusal::StaleEpoch)
    );
    assert_eq!(
        started(&new_start(9, StartKindTag::Create, now)),
        Err(StartRefusal::NoBinding)
    );
    assert_eq!(
        incarnation(now, "thread-9", "env-9"),
        Err(IncarnationRefusal::NoBinding)
    );
    db.conn
        .execute(
            "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns) \
             VALUES ('thread-8','lane-8','other','p',1)",
            [],
        )
        .unwrap();
    assert_eq!(
        started(&new_start(8, StartKindTag::Create, now)),
        Err(StartRefusal::BindingUnreadable)
    );
    assert_eq!(
        incarnation(now, "thread-8", "env-8"),
        Err(IncarnationRefusal::BindingUnreadable)
    );
    assert_eq!(
        started(&new_start(1, StartKindTag::Create, now)),
        Err(StartRefusal::NoIncarnation)
    );
    let too_long = "e".repeat(64);
    for name in ["", "1env", "-env", "Env", "env_1", "envé", &too_long] {
        assert_eq!(
            incarnation(now, "thread-1", name),
            Err(IncarnationRefusal::InvalidName),
            "{name}"
        );
    }
    assert_eq!(count(&db.conn, "cloud_incarnations"), 0);

    let longest = "e".repeat(63);
    let first = incarnation(now, "thread-1", &longest).unwrap();
    let later = restore(&db, 30).mark.epoch;
    // A retry returns the stored incarnation, with its first epoch and time.
    assert_eq!(incarnation(later, "thread-1", &longest), Ok(first.clone()));
    assert_eq!(
        incarnation(later, "thread-1", "env-other"),
        Err(IncarnationRefusal::Conflict(first))
    );
    assert_eq!(
        incarnation(later, "thread-2", &longest),
        Err(IncarnationRefusal::NameTaken)
    );
    assert_eq!(count(&db.conn, "cloud_incarnations"), 1);

    // A later incarnation, which no API of this unit records, makes the first one stale.
    db.conn
        .execute(
            "INSERT INTO cloud_incarnations VALUES ('thread-1',2,'fly','env-next',?1,1)",
            [later.0],
        )
        .unwrap();
    assert_eq!(
        started(&new_start(1, StartKindTag::Create, later)),
        Err(StartRefusal::NotCurrentIncarnation)
    );
    plant(
        &db.conn,
        "cloud_incarnations",
        &format!(
            "INSERT INTO cloud_incarnations VALUES ('thread-2',1,'other','env-2',{},1)",
            later.0
        ),
    );
    assert_eq!(
        started(&new_start(2, StartKindTag::Create, later)),
        Err(StartRefusal::IncarnationUnreadable)
    );
    assert_eq!(
        incarnation(later, "thread-2", "env-2"),
        Err(IncarnationRefusal::Unreadable)
    );
    assert_eq!(count(&db.conn, "cloud_start_ops"), 0);
}

// A5
// Given: a start of one epoch and two later restores
// When: the first restore after its epoch is asked for
// Then: the answer stays the second restore, and the old epoch records nothing new
#[test]
fn the_first_restore_after_an_epoch_does_not_move() {
    let (_f, db) = ready(1);
    let first = epoch(&db);
    let started = start(&db, 1, StartKindTag::Create);
    assert_eq!(first_restore_after(&db.conn, first).unwrap(), Ok(None));
    let second = restore(&db, 20);
    assert_eq!(state_of(&second, started.op_id), StartState::Unknown);
    let third = restore(&db, 30).mark;
    assert_eq!(
        first_restore_after(&db.conn, first).unwrap(),
        Ok(Some(second.mark))
    );
    assert_eq!(
        first_restore_after(&db.conn, third.epoch).unwrap(),
        Ok(None)
    );
    assert_eq!(
        record_start(&db.conn, &new_start(1, StartKindTag::Wake, first)).unwrap(),
        Err(StartRefusal::StaleEpoch)
    );
    let error = db
        .conn
        .execute(
            "INSERT INTO cloud_start_ops VALUES (1,'thread-1',1,'wake','fly','env-1',?1,?2,1)",
            params![PROJECT, first.0],
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("cloud start refused"), "{error}");
}

// A5
// Given: three restores of which the second has a time that is not a number
// When: the first restore after an earlier epoch is asked for
// Then: the unreadable one is named and the third does not stand in for it
#[test]
fn an_unreadable_restore_time_is_not_replaced_by_a_later_one() {
    let f = Fixture::new();
    let db = f.db();
    restore(&db, 10);
    db.conn
        .execute("INSERT INTO cloud_restores VALUES (2,'bad')", [])
        .unwrap();
    let third = restore(&db, 30);
    assert_eq!(third.ledger.unreadable_restores, [Epoch(2)]);
    assert_eq!(
        first_restore_after(&db.conn, Epoch(1)).unwrap(),
        Err(RestoreTimeUnreadable { epoch: Epoch(2) })
    );
    assert_eq!(
        first_restore_after(&db.conn, Epoch(2)).unwrap(),
        Ok(Some(third.mark))
    );
}

/// A row in every record table: a resolved start, an unknown one that is waived.
fn one_of_each() -> (Fixture, Database, StartRecord, StartRecord) {
    let (f, db) = ready(1);
    cloud_lane(&db, 2);
    let resolved = start(&db, 1, StartKindTag::Create);
    let open = start(&db, 1, StartKindTag::Wake);
    outcome(&db, &open, StartOutcomeTag::Unknown).unwrap();
    waive(&db, &target(&open)).unwrap();
    outcome(&db, &resolved, StartOutcomeTag::Effect).unwrap();
    (f, db, resolved, open)
}

fn columns(conn: &Connection, name: &str) -> Vec<String> {
    conn.prepare(&format!("PRAGMA table_info({name})"))
        .unwrap()
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// A6
// Given: a row in each of the five tables
// When: SQL tries to change, replace or delete them, by column or by a rowid alias
// Then: each attempt is refused and every row stays as it was
#[test]
fn no_record_can_be_changed_replaced_or_deleted() {
    let (_f, db, resolved, _) = one_of_each();
    let conn = &db.conn;
    let kept = everything(conn);
    for name in RECORD_TABLES {
        assert!(!table(conn, name).is_empty(), "{name}");
        for column in columns(conn, name) {
            refused(conn, &format!("UPDATE {name} SET {column}={column}"));
            refused(
                conn,
                &format!("UPDATE OR REPLACE {name} SET {column}={column}"),
            );
            refused(conn, &format!("UPDATE OR REPLACE {name} SET {column}=1"));
        }
        for alias in ["rowid", "_rowid_", "oid"] {
            refused(conn, &format!("UPDATE {name} SET {alias}=1"));
        }
        let copy = format!("SELECT * FROM {name} WHERE true LIMIT 1");
        refused(conn, &format!("INSERT INTO {name} {copy}"));
        refused(conn, &format!("INSERT OR REPLACE INTO {name} {copy}"));
        refused(conn, &format!("REPLACE INTO {name} {copy}"));
        let key = match name {
            "cloud_restores" => "epoch",
            "cloud_incarnations" => "thread_id, incarnation",
            "cloud_start_ops" => "op_id",
            "cloud_start_outcomes" => "op_id, outcome",
            _ => "waiver_id",
        };
        let last = columns(conn, name).pop().unwrap();
        refused(
            conn,
            &format!("INSERT INTO {name} {copy} ON CONFLICT DO NOTHING"),
        );
        refused(
            conn,
            &format!("INSERT INTO {name} {copy} ON CONFLICT({key}) DO UPDATE SET {last}=1"),
        );
        refused(conn, &format!("DELETE FROM {name}"));
    }
    // A name is not taken from its lane by another one under REPLACE.
    refused(
        conn,
        "INSERT OR REPLACE INTO cloud_incarnations \
         SELECT 'thread-2', 1, provider, env_name, epoch, 1 FROM cloud_incarnations",
    );
    // Nothing is appended once a start is resolved.
    for later in ["unknown", "noop", "effect"] {
        refused(
            conn,
            &format!(
                "INSERT INTO cloud_start_outcomes VALUES ({},'{later}',1)",
                resolved.op_id
            ),
        );
    }
    assert_eq!(everything(conn), kept);
}

type Template = Vec<(&'static str, String)>;

fn template(columns: &[(&'static str, &str)]) -> Template {
    columns
        .iter()
        .map(|(column, value)| (*column, (*value).to_owned()))
        .collect()
}

fn changed(row: &Template, changes: &[(&str, &str)]) -> Template {
    let mut row = row.clone();
    for (column, value) in changes {
        row.iter_mut()
            .filter(|(other, _)| other == column)
            .for_each(|(_, slot)| *slot = (*value).to_owned());
    }
    row
}

fn insert(name: &str, row: &Template) -> String {
    let columns: Vec<&str> = row.iter().map(|(column, _)| *column).collect();
    let values: Vec<&str> = row.iter().map(|(_, value)| value.as_str()).collect();
    format!(
        "INSERT INTO {name}({}) VALUES ({})",
        columns.join(","),
        values.join(",")
    )
}

// A6
// Given: an acceptable row for each table
// When: one of its ID or epoch columns is out of range or not an integer, or a waiver's form
// and identity disagree
// Then: the insert is refused, with and without the admission triggers
#[test]
fn every_id_and_epoch_column_is_constrained() {
    let (_f, db, _, open) = one_of_each();
    let conn = &db.conn;
    let now = epoch(&db).0.to_string();
    let next = (epoch(&db).0 + 1).to_string();
    let op = open.op_id.to_string();
    let waiver = template(&[
        ("waiver_id", "88"),
        ("op_id", &op),
        ("form", "'start'"),
        ("thread_id", "'thread-1'"),
        ("incarnation", "1"),
        ("kind", "'wake'"),
        ("actor", "'human'"),
        ("surface", "'web'"),
        ("client_id", "'c'"),
        ("at_ns", "1"),
    ]);
    let templates = [
        (
            "cloud_restores",
            template(&[("epoch", &next), ("at_ns", "1")]),
        ),
        (
            "cloud_incarnations",
            template(&[
                ("thread_id", "'thread-2'"),
                ("incarnation", "1"),
                ("provider", "'fly'"),
                ("env_name", "'env-9'"),
                ("epoch", &now),
                ("created_at_ns", "1"),
            ]),
        ),
        (
            "cloud_start_ops",
            template(&[
                ("op_id", "77"),
                ("thread_id", "'thread-1'"),
                ("incarnation", "1"),
                ("kind", "'wake'"),
                ("provider", "'fly'"),
                ("env_name", "'env-1'"),
                ("project_key", "'/work/project'"),
                ("epoch", &now),
                ("recorded_at_ns", "1"),
            ]),
        ),
        (
            "cloud_start_outcomes",
            template(&[("op_id", &op), ("outcome", "'noop'"), ("at_ns", "1")]),
        ),
        ("cloud_waivers", waiver.clone()),
    ];
    // Each template is acceptable, so a refusal below comes from the value that was changed.
    for (name, row) in &templates {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).unwrap();
        tx.execute(&insert(name, row), []).unwrap();
        tx.rollback().unwrap();
    }

    let mut bad = Vec::new();
    for (name, row) in &templates {
        for (column, _) in row {
            if !["epoch", "op_id", "waiver_id", "incarnation"].contains(column) {
                continue;
            }
            let mut values = vec!["0", "-1", "'x'", "1.5"];
            if *column == "incarnation" {
                values.push("4294967296");
            }
            for value in values {
                bad.push(insert(name, &changed(row, &[(column, value)])));
            }
        }
    }
    for changes in [
        &[("incarnation", "NULL")][..],
        &[("form", "'row'"), ("thread_id", "NULL"), ("kind", "NULL")],
    ] {
        bad.push(insert("cloud_waivers", &changed(&waiver, changes)));
    }
    let kept = everything(conn);
    for sql in &bad {
        refused(conn, sql);
    }
    assert_eq!(everything(conn), kept);

    // The constraints themselves refuse them, not only the triggers.
    for name in RECORD_TABLES {
        conn.execute_batch(&format!("DROP TRIGGER {name}_admit"))
            .unwrap();
    }
    for sql in &bad {
        let error = conn.execute(sql, []).expect_err(sql).to_string();
        assert!(error.contains("CHECK constraint failed"), "{sql}: {error}");
    }
    assert_eq!(everything(conn), kept);
}

// A7 (a)
// Given: starts in each state
// When: a waiver names anything but the unknown one in full, or names it twice
// Then: each is refused; the exact target is recorded once with its provenance
#[test]
fn a_waiver_names_one_unknown_start_in_full() {
    let (_f, db) = ready(2);
    let open = start(&db, 1, StartKindTag::Create);
    let running = start(&db, 1, StartKindTag::Wake);
    let effect = start(&db, 1, StartKindTag::Fork);
    let noop = start(&db, 2, StartKindTag::Create);
    outcome(&db, &open, StartOutcomeTag::Unknown).unwrap();
    outcome(&db, &effect, StartOutcomeTag::Effect).unwrap();
    outcome(&db, &noop, StartOutcomeTag::NoOp).unwrap();

    let named = |thread_id: &str, incarnation, op_id, kind| WaiverTarget::Start {
        thread_id: thread_id.into(),
        incarnation,
        op_id,
        kind,
    };
    let create = StartKindTag::Create;
    for wrong in [
        named("thread-2", 1, open.op_id, create),
        named("thread-1", 2, open.op_id, create),
        named("thread-1", 1, open.op_id ^ 1, create),
        named("thread-1", 1, open.op_id, StartKindTag::Wake),
        named("thread-1", 1, u64::MAX, create),
        WaiverTarget::Row { op_id: open.op_id },
    ] {
        assert_eq!(
            waive(&db, &wrong),
            Err(WaiverRefusal::NotFound),
            "{wrong:?}"
        );
    }
    assert_eq!(
        waive(&db, &target(&running)),
        Err(WaiverRefusal::NotWaivable)
    );
    for resolved in [&effect, &noop] {
        assert_eq!(waive(&db, &target(resolved)), Err(WaiverRefusal::NotFound));
    }
    assert_eq!(count(&db.conn, "cloud_waivers"), 0);

    let by = WaiverProvenance {
        surface: WaiverSurface::Cli,
        client_id: "é".repeat(256),
    };
    let record = record_waiver(&db.conn, &target(&open), &by, 400)
        .unwrap()
        .unwrap();
    assert_eq!((&record.target, &record.by), (&target(&open), &by));
    assert!(record.waiver_id > 0 && record.at_ns == 400);
    assert_eq!(
        waive(&db, &target(&open)),
        Err(WaiverRefusal::AlreadyWaived(record.clone()))
    );
    // A start of an earlier epoch with no outcome is unknown.
    restore(&db, 20);
    assert!(waive(&db, &target(&running)).is_ok());
    assert_eq!(
        waive(&db, &target(&open)),
        Err(WaiverRefusal::AlreadyWaived(record))
    );
}

// A7 (b), (c)
// Given: waivers of unknown starts that name another incarnation or kind, or cannot be read
// When: the current target is waived
// Then: it is recorded beside them
#[test]
fn an_old_or_unreadable_waiver_does_not_block_a_new_one() {
    let (f, db) = ready(1);
    let other = start(&db, 1, StartKindTag::Create);
    let late = start(&db, 1, StartKindTag::Wake);
    outcome(&db, &other, StartOutcomeTag::Unknown).unwrap();
    outcome(&db, &late, StartOutcomeTag::Unknown).unwrap();
    let insert = |id: &str, op: &str, incarnation: u32, kind: &str, at: &str| {
        format!(
            "INSERT INTO cloud_waivers VALUES ({id},{op},'start','thread-1',{incarnation},\
             '{kind}','human','web','c',{at})"
        )
    };
    let op = other.op_id.to_string();
    db.conn
        .execute(&insert("1", &op, 2, "create", "1"), [])
        .unwrap();
    db.conn
        .execute(&insert("2", &op, 1, "wake", "2"), [])
        .unwrap();
    let op = late.op_id.to_string();
    db.conn
        .execute(&insert("3", &op, 1, "wake", "'bad'"), [])
        .unwrap();
    for damaged in [
        insert("0", &op, 1, "wake", "3"),
        insert("4", "-1", 1, "wake", "4"),
    ] {
        plant(&db.conn, "cloud_waivers", &damaged);
    }

    let of_other = waive(&db, &target(&other)).unwrap();
    let of_late = waive(&db, &target(&late)).unwrap();
    drop(db);
    let waivers = restore(&f.db(), 20).ledger.waivers;
    assert_eq!(waivers.len(), 7);
    let unreadable: Vec<_> = waivers
        .iter()
        .filter_map(|read| match read {
            WaiverRead::Unreadable { waiver_id, op_id } => Some((*waiver_id, *op_id)),
            WaiverRead::Readable(_) => None,
        })
        .collect();
    // In the order of their times, a text time sorting last.
    assert_eq!(
        unreadable,
        [
            (None, Some(late.op_id)),
            (Some(4), None),
            (Some(3), Some(late.op_id)),
        ]
    );
    for record in [of_other, of_late] {
        assert!(waivers.contains(&WaiverRead::Readable(record)));
    }
}

// A7 (d)
// Given: a start whose record cannot be read
// When: it is waived in either form
// Then: only the row form is accepted
#[test]
fn an_unreadable_start_is_waived_by_its_row_only() {
    let (_f, db) = ready(1);
    let op_id = 5;
    db.conn
        .execute(
            "INSERT INTO cloud_start_ops VALUES (?1,'thread-1',1,'hibernate','fly','env-1',?2,?3,1)",
            params![op_id, PROJECT, epoch(&db).0],
        )
        .unwrap();
    let as_start = WaiverTarget::Start {
        thread_id: "thread-1".into(),
        incarnation: 1,
        op_id,
        kind: StartKindTag::Wake,
    };
    assert_eq!(waive(&db, &as_start), Err(WaiverRefusal::NotFound));
    let row = WaiverTarget::Row { op_id };
    let record = waive(&db, &row).unwrap();
    assert_eq!(record.target, row);
    assert_eq!(
        waive(&db, &row),
        Err(WaiverRefusal::AlreadyWaived(record.clone()))
    );
    assert_eq!(
        restore(&db, 20).ledger.waivers,
        [WaiverRead::Readable(record)]
    );
}

// A8
// Given: an unknown start
// When: a waiver row names anything but a human on a local surface with a client
// Then: the constraints refuse it, and a row that got past them waives nothing on restore
#[test]
fn only_a_named_human_can_be_recorded_as_waiving() {
    let (_f, db, _, open) = one_of_each();
    let conn = &db.conn;
    let long = "c".repeat(257);
    for (actor, surface, client) in [
        ("agent", "desktop", "c"),
        ("none", "desktop", "c"),
        ("human", "none", "c"),
        ("human", "federation", "c"),
        ("human", "desktop", ""),
        ("human", "desktop", long.as_str()),
    ] {
        let error = conn
            .execute(
                "INSERT INTO cloud_waivers VALUES (9,?1,'row',NULL,NULL,NULL,?2,?3,?4,1)",
                params![open.op_id, actor, surface, client],
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("CHECK constraint failed"), "{error}");
    }
    for client_id in [String::new(), long.clone()] {
        let by = WaiverProvenance {
            surface: WaiverSurface::Desktop,
            client_id,
        };
        assert!(matches!(
            record_waiver(conn, &target(&open), &by, 1),
            Err(StorageError::OutOfRange(_))
        ));
    }
    assert_eq!(count(conn, "cloud_waivers"), 1);

    let planted = [
        ("agent", "desktop", "c"),
        ("human", "federation", "c"),
        ("human", "desktop", ""),
        ("human", "desktop", long.as_str()),
    ];
    for (waiver_id, (actor, surface, client)) in (1..).zip(planted) {
        plant(
            conn,
            "cloud_waivers",
            &format!(
                "INSERT INTO cloud_waivers VALUES \
                 ({waiver_id},{},'row',NULL,NULL,NULL,'{actor}','{surface}','{client}',1)",
                open.op_id
            ),
        );
    }
    let unreadable: Vec<_> = restore(&db, 20)
        .ledger
        .waivers
        .into_iter()
        .filter_map(|read| match read {
            WaiverRead::Unreadable { waiver_id, .. } => waiver_id,
            WaiverRead::Readable(_) => None,
        })
        .collect();
    assert_eq!(unreadable, [1, 2, 3, 4]);
}

// Given: a recorded start
// When: outcomes are reported repeatedly, in conflict, or for a key that names no start
// Then: a resolved answer is final, repeats write nothing and a wrong key is not found
#[test]
fn an_outcome_is_appended_once_and_stays() {
    let (_f, db) = ready(1);
    let started = start(&db, 1, StartKindTag::Create);
    for wrong in [
        StartKey {
            thread_id: "thread-2".into(),
            ..key(&started)
        },
        StartKey {
            incarnation: 2,
            ..key(&started)
        },
        StartKey {
            op_id: started.op_id ^ 1,
            ..key(&started)
        },
        StartKey {
            op_id: u64::MAX,
            ..key(&started)
        },
    ] {
        assert_eq!(
            record_outcome(&db.conn, &wrong, StartOutcomeTag::Effect, 1).unwrap(),
            Err(OutcomeRefusal::NotFound)
        );
    }
    let effect = StartState::Resolved(StartOutcomeTag::Effect);
    let conflict = Err(OutcomeRefusal::Conflict(StartOutcomeTag::Effect));
    for (tag, expected, rows) in [
        (StartOutcomeTag::Unknown, Ok(StartState::Unknown), 1),
        (StartOutcomeTag::Unknown, Ok(StartState::Unknown), 1),
        (StartOutcomeTag::Effect, Ok(effect), 2),
        (StartOutcomeTag::Effect, Ok(effect), 2),
        (StartOutcomeTag::NoOp, conflict.clone(), 2),
        (StartOutcomeTag::Unknown, conflict.clone(), 2),
    ] {
        assert_eq!(outcome(&db, &started, tag), expected, "{tag:?}");
        assert_eq!(count(&db.conn, "cloud_start_outcomes"), rows, "{tag:?}");
    }
}

// A9
// Given: good rows among rows of every table that this build cannot read
// When: the ledger is restored
// Then: each row is reported on its own, the good ones keep their state, and a broken final
// result neither resolves its start nor is written over
#[test]
fn an_unreadable_row_does_not_stop_the_restore() {
    let (_f, db) = ready(2);
    let conn = &db.conn;
    let now = epoch(&db).0.to_string();
    let good = start(&db, 1, StartKindTag::Create);
    let done = start(&db, 2, StartKindTag::Create);
    outcome(&db, &done, StartOutcomeTag::Effect).unwrap();
    let x = start(&db, 1, StartKindTag::Wake);
    let y = start(&db, 2, StartKindTag::Wake);
    conn.execute(
        "INSERT INTO cloud_start_outcomes VALUES (?1,'effect','bad')",
        [x.op_id],
    )
    .unwrap();

    let start_row = |op: u32, thread: &str, incarnation: &str, kind: &str, epoch: &str| {
        format!(
            "INSERT INTO cloud_start_ops VALUES ({op},{thread},{incarnation},'{kind}','fly',\
             'env-1','{PROJECT}',{epoch},1)"
        )
    };
    // Resolved, then unreadable: its kind is of no known build.
    plant(
        conn,
        "cloud_start_ops",
        &start_row(1, "'thread-1'", "1", "hibernate", &now),
    );
    conn.execute("INSERT INTO cloud_start_outcomes VALUES (1,'noop',1)", [])
        .unwrap();
    for sql in [
        start_row(2, "x'00'", "1", "create", &now),
        start_row(3, "'thread-1'", "0", "create", &now),
        start_row(4, "'thread-1'", "1", "create", "'x'"),
    ] {
        plant(conn, "cloud_start_ops", &sql);
    }
    plant(
        conn,
        "cloud_start_outcomes",
        "INSERT INTO cloud_start_outcomes VALUES ('x','effect',1)",
    );
    for sql in [
        "INSERT INTO cloud_waivers VALUES ('x',2,'row',NULL,NULL,NULL,'human','web','c',1)",
        "INSERT INTO cloud_waivers VALUES (20,'x','row',NULL,NULL,NULL,'human','web','c',2)",
        "INSERT INTO cloud_waivers VALUES (21,2,'start','thread-1',0,'create','human','web','c',3)",
    ] {
        plant(conn, "cloud_waivers", sql);
    }
    for sql in [
        format!("INSERT INTO cloud_incarnations VALUES ('thread-8',0,'fly','env-8',{now},1)"),
        "INSERT INTO cloud_incarnations VALUES ('thread-9',1,'fly','env-9','x',1)".to_owned(),
    ] {
        plant(conn, "cloud_incarnations", &sql);
    }
    conn.execute(
        "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns) \
         VALUES ('thread-8','lane-8','other','p',1)",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO cloud_restores VALUES (2,'bad')", [])
        .unwrap();

    let restored = restore(&db, 30);
    assert_eq!(restored.mark.epoch, Epoch(3));
    let ledger = &restored.ledger;
    assert_eq!(ledger.unreadable_restores, [Epoch(2)]);
    assert_eq!(ledger.bindings.len(), 3);
    assert_eq!(
        ledger
            .bindings
            .iter()
            .filter(|read| matches!(read, CloudBindingRead::Unreadable { .. }))
            .count(),
        1
    );
    let unreadable = |thread: &str| IncarnationRead::Unreadable {
        thread_id: Some(thread.into()),
    };
    assert_eq!(ledger.incarnations.len(), 4);
    assert!(ledger.incarnations.contains(&unreadable("thread-8")));
    assert!(ledger.incarnations.contains(&unreadable("thread-9")));
    let planted = |op_id, thread: Option<&str>| StartRead::Unreadable {
        op_id,
        thread_id: thread.map(Into::into),
        env: Some((ProviderTag::Fly, "env-1".into())),
        project_key: Some(PROJECT.into()),
    };
    // The planted IDs are small; the random ones sort after them.
    assert_eq!(
        ledger.starts[..4],
        [
            planted(1, Some("thread-1")),
            planted(2, None),
            planted(3, Some("thread-1")),
            planted(4, Some("thread-1")),
        ]
    );
    assert_eq!(
        ledger.starts[4..],
        by_op(vec![good.clone(), done.clone(), x.clone(), y.clone()])
    );
    let broken: Vec<_> = ledger
        .outcomes
        .iter()
        .filter_map(|read| match read {
            OutcomeRead::Unreadable { op_id } => Some(*op_id),
            OutcomeRead::Readable(_) => None,
        })
        .collect();
    assert_eq!(broken.len(), 2);
    assert!(broken.contains(&None) && broken.contains(&Some(x.op_id)));
    let waiver = |waiver_id, op_id| WaiverRead::Unreadable { waiver_id, op_id };
    assert_eq!(
        ledger.waivers,
        [
            waiver(None, Some(2)),
            waiver(Some(20), None),
            waiver(Some(21), Some(2)),
        ]
    );
    assert_eq!(
        state_of(&restored, 1),
        StartState::Resolved(StartOutcomeTag::NoOp)
    );
    assert_eq!(state_of(&restored, 2), StartState::Unknown);
    assert_eq!(state_of(&restored, good.op_id), StartState::Unknown);
    assert_eq!(state_of(&restored, x.op_id), StartState::Unknown);
    assert_eq!(
        state_of(&restored, done.op_id),
        StartState::Resolved(StartOutcomeTag::Effect)
    );

    let kept = table(conn, "cloud_start_outcomes");
    for tag in [
        StartOutcomeTag::Effect,
        StartOutcomeTag::NoOp,
        StartOutcomeTag::Unknown,
    ] {
        assert_eq!(outcome(&db, &x, tag), Err(OutcomeRefusal::Unreadable));
    }
    assert_eq!(table(conn, "cloud_start_outcomes"), kept);
    assert_eq!(
        outcome(&db, &y, StartOutcomeTag::Effect),
        Ok(StartState::Resolved(StartOutcomeTag::Effect))
    );
    let unreadable_start = StartKey {
        thread_id: "thread-1".into(),
        incarnation: 1,
        op_id: 1,
    };
    assert_eq!(
        record_outcome(conn, &unreadable_start, StartOutcomeTag::NoOp, 1).unwrap(),
        Err(OutcomeRefusal::Unreadable)
    );

    // An SQL failure is not a row failure: the whole restore fails.
    conn.execute_batch("DROP TABLE cloud_waivers").unwrap();
    assert!(begin_restore(conn, 40).is_err());
}

// A10
// Given: two starts this build cannot read
// When: the database is vacuumed and reopened
// Then: each keeps its own operation ID
#[test]
fn the_id_of_an_unreadable_start_is_stable() {
    let (f, db) = ready(1);
    let ids = [
        start(&db, 1, StartKindTag::Create),
        start(&db, 1, StartKindTag::Wake),
    ]
    .map(|start| start.op_id);
    assert_ne!(ids[0], ids[1]);
    // Damage the stored kind, which the immutability trigger otherwise forbids.
    db.conn
        .execute_batch(
            "DROP TRIGGER cloud_start_ops_immutable;
             UPDATE cloud_start_ops SET kind='hibernate';",
        )
        .unwrap();
    let unreadable = |db: &Database, at_ns| {
        restore(db, at_ns)
            .ledger
            .starts
            .into_iter()
            .map(|read| match read {
                StartRead::Unreadable { op_id, .. } => op_id,
                StartRead::Readable(start) => panic!("readable: {start:?}"),
            })
            .collect::<Vec<_>>()
    };
    let mut expected = ids.to_vec();
    expected.sort_unstable();
    assert_eq!(unreadable(&db, 20), expected);
    db.conn.execute_batch("VACUUM").unwrap();
    drop(db);
    assert_eq!(unreadable(&f.db(), 30), expected);
}

// A11
// Given: a restore that fails at its insert, or while reading afterwards
// When: it returns
// Then: no epoch is left behind
#[test]
fn a_failed_restore_leaves_no_epoch() {
    let (_f, db) = ready(1);
    let conn = &db.conn;
    conn.execute_batch(
        "CREATE TEMP TRIGGER fail_restore AFTER INSERT ON cloud_restores
         BEGIN SELECT RAISE(ABORT,'injected'); END;",
    )
    .unwrap();
    let error = begin_restore(conn, 20).unwrap_err().to_string();
    assert!(error.contains("injected"), "{error}");
    assert_eq!(count(conn, "cloud_restores"), 1);
    conn.execute_batch("DROP TRIGGER fail_restore; DROP TABLE cloud_start_outcomes")
        .unwrap();
    assert!(begin_restore(conn, 30).is_err());
    assert_eq!(count(conn, "cloud_restores"), 1);
}

// A11
// Given: an operation ID or a restore epoch that no build can have written
// When: the ledger is restored
// Then: nothing is restored, the table is named and no epoch is added
#[test]
fn an_impossible_operation_id_or_epoch_refuses_the_restore() {
    for bad in ["0", "-1", "'x'"] {
        for (name, sql) in [
            (
                "cloud_start_ops",
                format!(
                    "INSERT INTO cloud_start_ops VALUES ({bad},'thread-1',1,'create','fly',\
                     'env-1','{PROJECT}',1,1)"
                ),
            ),
            (
                "cloud_restores",
                format!("INSERT INTO cloud_restores VALUES ({bad},1)"),
            ),
        ] {
            let (_f, db) = ready(1);
            plant(&db.conn, name, &sql);
            let restores = count(&db.conn, "cloud_restores");
            assert_eq!(
                begin_restore(&db.conn, 20).unwrap(),
                Err(LedgerCorrupt { table: name }),
                "{bad}"
            );
            assert_eq!(count(&db.conn, "cloud_restores"), restores, "{name} {bad}");
        }
    }
}

// A17
// Given: a database copied before a start was recorded
// When: the copy is restored, records its own start of the same lane and kind, and the lost
// start is waived
// Then: the two starts have different IDs and the new one is not waived
#[test]
fn an_id_lost_with_its_commit_is_not_handed_out_again() {
    let (f, db) = ready(1);
    db.conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let copy = f.config.db_path.with_file_name("prefix.db");
    std::fs::copy(&f.config.db_path, &copy).unwrap();
    let lost = start(&db, 1, StartKindTag::Create);
    drop(db);

    let db = Database::open(&StorageConfig {
        db_path: copy,
        ..f.config.clone()
    })
    .unwrap();
    assert_eq!(count(&db.conn, "cloud_start_ops"), 0);
    restore(&db, 20);
    let new = start(&db, 1, StartKindTag::Create);
    outcome(&db, &new, StartOutcomeTag::Unknown).unwrap();
    assert_ne!(new.op_id, lost.op_id);
    for stale in [target(&lost), WaiverTarget::Row { op_id: lost.op_id }] {
        assert_eq!(waive(&db, &stale), Err(WaiverRefusal::NotFound));
    }
    assert_eq!(count(&db.conn, "cloud_waivers"), 0);
}

// Given: a source that draws zero, a taken ID and a free one, or fails
// When: an ID is drawn
// Then: zero and the taken one are drawn again and a failure is returned
#[test]
fn an_id_is_positive_and_unused() {
    let (_f, db) = ready(1);
    let taken = start(&db, 1, StartKindTag::Create).op_id;
    let query = "SELECT 1 FROM cloud_start_ops WHERE op_id=?1";
    // The lowest bit of a draw is dropped.
    let mut draws = [0, 1, taken << 1, u64::MAX].into_iter();
    let id = unused_id(&db.conn, query, || Ok(draws.next().unwrap())).unwrap();
    assert_eq!(id, i64::MAX.unsigned_abs());
    assert_eq!(draws.next(), None);
    let failed = unused_id(&db.conn, query, || {
        Err(StorageError::Io("no source".into()))
    });
    assert!(matches!(failed, Err(StorageError::Io(_))));
}
