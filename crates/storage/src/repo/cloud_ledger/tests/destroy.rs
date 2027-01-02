//! Acceptance tests of the cloud destroy and end records and of the incarnation state
//! (S2 to S7 and S9 to S18 of U3b-3a).

use std::collections::BTreeSet;

use super::*;
use crate::cloud_ledger::{
    BindingPresence, CloudIncarnationState as State, CloudOwnership, DestroyOrigin,
    DestroyOutcomeRead, DestroyOutcomeRefusal, DestroyOutcomeTag, DestroyRead, DestroyRecord,
    DestroyRefusal, DestroyTarget, EndCause, EnvEnd, EnvEndRead, EnvEndRefusal,
    IncarnationStateEntry, NewCloudDestroy, NewEnvEnd, ThreadCloudIncarnations, WakeAbsentRefusal,
};
use crate::repo::cloud_environments::NewCloudBinding;
use crate::repo::cloud_ledger::destroy::{
    ownership, read_destroy, record_destroy, record_destroy_outcome, record_env_end,
    record_wake_absent,
};
use crate::repo::cloud_ledger::state::{incarnation_state, thread_incarnations};

mod indexed;
mod recovery;

const NEW_TABLES: [&str; 3] = [
    "cloud_destroy_ops",
    "cloud_destroy_outcomes",
    "cloud_env_ends",
];

const UNCONFIRMED: [DestroyOutcomeTag; 4] = [
    DestroyOutcomeTag::NotFound,
    DestroyOutcomeTag::NotConfirmed,
    DestroyOutcomeTag::Unknown,
    DestroyOutcomeTag::NotSent,
];

fn snapshot(conn: &Connection) -> Vec<Vec<Vec<Value>>> {
    let mut all = everything(conn);
    all.extend(NEW_TABLES.map(|name| table(conn, name)));
    all
}

fn lane_target(lane: u32) -> DestroyTarget {
    DestroyTarget::Lane {
        thread_id: thread(lane),
        incarnation: 1,
    }
}

fn orphan(provider: ProviderTag, name: &str) -> DestroyTarget {
    DestroyTarget::Orphan {
        provider,
        env_name: name.into(),
    }
}

fn by_human() -> DestroyOrigin {
    DestroyOrigin::Human(human())
}

fn destroy_of(target: DestroyTarget, origin: DestroyOrigin, at_epoch: Epoch) -> NewCloudDestroy {
    NewCloudDestroy {
        target,
        origin,
        epoch: at_epoch,
        at_ns: 500,
    }
}

fn destroy(
    db: &Database,
    target: DestroyTarget,
    origin: DestroyOrigin,
) -> Result<DestroyRecord, DestroyRefusal> {
    record_destroy(&db.conn, &destroy_of(target, origin, epoch(db))).unwrap()
}

fn answer(
    db: &Database,
    op_id: u64,
    tag: DestroyOutcomeTag,
) -> Result<DestroyOutcomeTag, DestroyOutcomeRefusal> {
    record_destroy_outcome(&db.conn, op_id, tag, 600).unwrap()
}

fn new_end(lane: u32, cause: EndCause, at_epoch: Epoch) -> NewEnvEnd {
    NewEnvEnd {
        thread_id: thread(lane),
        incarnation: 1,
        cause,
        epoch: at_epoch,
        at_ns: 700,
    }
}

fn end(db: &Database, lane: u32, cause: EndCause) -> Result<EnvEnd, EnvEndRefusal> {
    record_env_end(&db.conn, &new_end(lane, cause, epoch(db))).unwrap()
}

fn wake_absent(db: &Database, start: &StartRecord) -> Result<EnvEnd, WakeAbsentRefusal> {
    record_wake_absent(&db.conn, &key(start), epoch(db), 800).unwrap()
}

fn close_of(db: &Database, lane: u32) {
    close(db, &format!("lane-{lane}"), 0, 50);
}

fn listing(db: &Database, lane: u32) -> ThreadCloudIncarnations {
    thread_incarnations(&db.conn, &thread(lane)).unwrap()
}

/// The state of incarnation 1 of a lane, which both readers must agree on.
fn state(db: &Database, lane: u32) -> State {
    let one = incarnation_state(&db.conn, &thread(lane), 1).unwrap();
    let listed: Vec<_> = listing(db, lane)
        .incarnations
        .into_iter()
        .map(|entry| entry.state)
        .collect();
    assert_eq!(listed, [one], "lane {lane}");
    one
}

fn owned(db: &Database) -> CloudOwnership {
    ownership(&db.conn).unwrap()
}

/// Changes stored rows into ones no build can write.
pub(super) fn corrupt(conn: &Connection, table: &str, sql: &str) {
    let triggers: Vec<(String, String)> = conn
        .prepare(
            "SELECT name, sql FROM sqlite_master \
             WHERE type='trigger' AND tbl_name=?1 AND sql LIKE '%BEFORE UPDATE%'",
        )
        .unwrap()
        .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for (name, _) in &triggers {
        conn.execute_batch(&format!("DROP TRIGGER {name}")).unwrap();
    }
    conn.execute_batch(&format!(
        "PRAGMA ignore_check_constraints=ON; {sql}; PRAGMA ignore_check_constraints=OFF;"
    ))
    .unwrap();
    for (_, definition) in &triggers {
        conn.execute_batch(definition).unwrap();
    }
}

/// A destroy row written past the admission checks.
fn plant_destroy(db: &Database, values: &str) {
    plant(&db.conn, "cloud_destroy_ops", &destroy_insert(values));
}

/// Every column a v126 destroy row has; `host_cause` stays NULL.
const DESTROY_INSERT_COLUMNS: &str = "op_id, form, provider, env_name, thread_id, \
    incarnation, origin, surface, client_id, epoch, recorded_at_ns";

fn destroy_insert(values: &str) -> String {
    format!("INSERT INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}) VALUES ({values})")
}

pub(super) fn refused_with(conn: &Connection, sql: &str, expected: &str) {
    let error = conn
        .execute(sql, [])
        .expect_err(&format!("accepted: {sql}"))
        .to_string();
    assert!(error.contains(expected), "{sql}: {error}");
}

// S2
// Given: a row in each new table
// When: they are updated, deleted or replaced by SQL
// Then: every attempt is refused and the rows stay
#[test]
fn destroy_and_end_rows_are_never_changed_removed_or_replaced() {
    let (_f, db) = ready(1);
    close_of(&db, 1);
    let record = destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    answer(&db, record.op_id, DestroyOutcomeTag::Unknown).unwrap();
    end(&db, 1, EndCause::Absent).unwrap();
    let kept = snapshot(&db.conn);
    let op = record.op_id;
    let at = record.epoch.0;

    for sql in [
        "DELETE FROM cloud_destroy_ops",
        "DELETE FROM cloud_destroy_outcomes",
        "DELETE FROM cloud_env_ends",
    ] {
        refused_with(&db.conn, sql, "are kept");
    }
    for sql in [
        "UPDATE cloud_destroy_ops SET recorded_at_ns=1",
        "UPDATE OR REPLACE cloud_destroy_ops SET env_name='other'",
        "UPDATE cloud_destroy_outcomes SET outcome='confirmed'",
        "UPDATE OR REPLACE cloud_destroy_outcomes SET outcome='confirmed'",
        "UPDATE cloud_env_ends SET cause='not_found'",
        "UPDATE OR REPLACE cloud_env_ends SET at_ns=1",
    ] {
        refused_with(&db.conn, sql, "are immutable");
    }
    let same_op = format!("{op},'lane','fly','env-1','thread-1',1,'human','cli','c',{at},1");
    // A new ID that collides only on the partial index of the host's own destroys.
    let same_name = format!(
        "{},'lane','fly','env-1','thread-1',1,'lane_close',NULL,NULL,{at},1",
        op ^ 1
    );
    for (sql, expected) in [
        (
            format!(
                "INSERT OR REPLACE INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}) \
                 VALUES ({same_op})"
            ),
            "cloud destroy refused",
        ),
        (
            format!(
                "INSERT OR REPLACE INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}) \
                 VALUES ({same_name})"
            ),
            "cloud destroy refused",
        ),
        (
            format!("INSERT OR REPLACE INTO cloud_destroy_outcomes VALUES ({op},'confirmed',1)"),
            "cloud destroy outcome refused",
        ),
        (
            format!(
                "INSERT OR REPLACE INTO cloud_env_ends VALUES \
                 ('fly','env-1','thread-1',1,'not_found',{at},1)"
            ),
            "cloud environment end refused",
        ),
    ] {
        refused_with(&db.conn, &sql, expected);
    }
    assert_eq!(snapshot(&db.conn), kept);
}

// S2
// Given: inserts that pass the admission trigger and differ in one column
// When: a column does not belong to the form or the origin, or has no allowed value
// Then: the CHECK constraints refuse each
#[test]
fn the_columns_of_a_destroy_match_its_form_and_origin() {
    let (_f, db) = ready(2);
    close_of(&db, 1);
    let at = epoch(&db).0;
    let orphan_row = |thread_id: &str, incarnation: &str| {
        destroy_insert(&format!(
            "1,'orphan','fly','free',{thread_id},{incarnation},'human','cli','c',{at},1"
        ))
    };
    let close_row = |surface: &str, client: &str| {
        destroy_insert(&format!(
            "2,'lane','fly','env-1','thread-1',1,'lane_close',{surface},{client},{at},1"
        ))
    };
    let human_row = |surface: &str, client: &str| {
        destroy_insert(&format!(
            "3,'lane','fly','env-2','thread-2',1,'human',{surface},{client},{at},1"
        ))
    };
    for sql in [
        orphan_row("'thread-1'", "NULL"),
        orphan_row("NULL", "1"),
        close_row("'cli'", "NULL"),
        close_row("NULL", "'c'"),
        human_row("NULL", "'c'"),
        human_row("'cli'", "NULL"),
        human_row("'phone'", "'c'"),
        human_row("'cli'", "''"),
        destroy_insert(&format!(
            "0,'orphan','fly','free',NULL,NULL,'human','cli','c',{at},1"
        )),
        destroy_insert(&format!(
            "5,'orphan','fly','Bad',NULL,NULL,'human','cli','c',{at},1"
        )),
    ] {
        refused_with(&db.conn, &sql, "CHECK constraint failed");
    }
    // Only a human destroys an orphan: the trigger finds no close and the CHECK would refuse.
    let automatic_orphan = destroy_insert(&format!(
        "4,'orphan','fly','free',NULL,NULL,'lane_close',NULL,NULL,{at},1"
    ));
    refused_with(&db.conn, &automatic_orphan, "cloud destroy refused");
    let first = destroy(&db, lane_target(2), by_human()).unwrap();
    for sql in [
        format!(
            "INSERT INTO cloud_destroy_outcomes VALUES ({},'gone',1)",
            first.op_id
        ),
        format!("INSERT INTO cloud_env_ends VALUES ('fly','env-1','thread-1',1,'gone',{at},1)"),
    ] {
        refused_with(&db.conn, &sql, "CHECK constraint failed");
    }
    // The same templates with matching columns are accepted.
    for sql in [
        orphan_row("NULL", "NULL"),
        close_row("NULL", "NULL"),
        human_row("'cli'", "'c'"),
    ] {
        db.conn.execute(&sql, []).unwrap();
    }
    // Without the trigger the CHECK still refuses an orphan the host would destroy.
    db.conn
        .execute_batch("DROP TRIGGER cloud_destroy_ops_admit")
        .unwrap();
    refused_with(&db.conn, &automatic_orphan, "CHECK constraint failed");
}

// S3
// Given: a closed lane whose own destroy is recorded
// When: it is recorded again, by the API and by SQL, and a human records two
// Then: the host's stays one row and each human destroy is a new one
#[test]
fn the_hosts_destroy_is_recorded_once_and_a_humans_every_time() {
    let (_f, db) = ready(1);
    close_of(&db, 1);
    let first = destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    assert_eq!(first.provider, ProviderTag::Fly);
    assert_eq!(first.env_name, "env-1");
    assert_eq!(
        destroy(&db, lane_target(1), DestroyOrigin::LaneClose),
        Err(DestroyRefusal::AlreadyRecorded(first.clone()))
    );
    let insert = destroy_insert(&format!(
        "{},'lane','fly','env-1','thread-1',1,'lane_close',NULL,NULL,{},1",
        first.op_id ^ 1,
        first.epoch.0
    ));
    refused_with(&db.conn, &insert, "cloud destroy refused");
    let one = destroy(&db, lane_target(1), by_human()).unwrap();
    let two = destroy(&db, lane_target(1), by_human()).unwrap();
    assert_ne!(one.op_id, two.op_id);
    assert_eq!(count(&db.conn, "cloud_destroy_ops"), 3);

    // The index refuses the second one even without the trigger.
    db.conn
        .execute_batch("DROP TRIGGER cloud_destroy_ops_admit")
        .unwrap();
    refused_with(&db.conn, &insert, "UNIQUE constraint failed");
}

// S3, CA-3
// Given: the host's destroy of an environment in a row that names it but cannot be read
// When: it is recorded again, and another environment's is recorded
// Then: the first is refused as unreadable without a new row and the second succeeds
#[test]
fn an_unreadable_destroy_of_the_host_refuses_only_its_own_environment() {
    let (_f, db) = ready(2);
    close_of(&db, 1);
    close_of(&db, 2);
    destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    corrupt(
        &db.conn,
        "cloud_destroy_ops",
        "UPDATE cloud_destroy_ops SET recorded_at_ns='bad'",
    );
    let kept = snapshot(&db.conn);
    assert_eq!(
        destroy(&db, lane_target(1), DestroyOrigin::LaneClose),
        Err(DestroyRefusal::Unreadable)
    );
    assert_eq!(snapshot(&db.conn), kept);
    destroy(&db, lane_target(2), DestroyOrigin::LaneClose).unwrap();
}

// S4
// Given: requests that name what the ledger does not allow to be destroyed
// When: a destroy is recorded, by the API and by SQL
// Then: each is refused with its reason and nothing is written
#[test]
fn a_destroy_names_why_it_is_refused() {
    let f = Fixture::new();
    let db = f.db();
    (1..=3).for_each(|lane| cloud_lane(&db, lane));
    for target in [lane_target(1), orphan(ProviderTag::Fly, "free")] {
        let request = destroy_of(target, by_human(), Epoch(1));
        assert_eq!(
            record_destroy(&db.conn, &request).unwrap(),
            Err(DestroyRefusal::NoRestore)
        );
    }
    restore(&db, 10);
    let now = restore(&db, 20).mark.epoch;
    incarnate(&db, 1, now);
    plant(
        &db.conn,
        "cloud_incarnations",
        &format!(
            "INSERT INTO cloud_incarnations VALUES ('thread-2',1,'other','env-2',{},1)",
            now.0
        ),
    );
    db.conn
        .execute(
            "INSERT INTO cloud_environments(thread_id,lane_id,provider,project_key,bound_at_ns) \
             VALUES ('thread-8','lane-8','other','p',1)",
            [],
        )
        .unwrap();
    let stale = destroy_of(lane_target(1), by_human(), Epoch(1));
    assert_eq!(
        record_destroy(&db.conn, &stale).unwrap(),
        Err(DestroyRefusal::StaleEpoch)
    );
    let later_incarnation = DestroyTarget::Lane {
        thread_id: thread(1),
        incarnation: 2,
    };
    for (target, origin, refusal) in [
        (
            lane_target(1),
            DestroyOrigin::LaneClose,
            DestroyRefusal::NotRequested,
        ),
        (
            orphan(ProviderTag::Fly, "free"),
            DestroyOrigin::LaneClose,
            DestroyRefusal::NotRequested,
        ),
        (lane_target(9), by_human(), DestroyRefusal::NoBinding),
        (
            lane_target(8),
            by_human(),
            DestroyRefusal::BindingUnreadable,
        ),
        (later_incarnation, by_human(), DestroyRefusal::NoIncarnation),
        (lane_target(3), by_human(), DestroyRefusal::NoIncarnation),
        (
            lane_target(2),
            by_human(),
            DestroyRefusal::IncarnationUnreadable,
        ),
        (
            orphan(ProviderTag::Fly, "env-1"),
            by_human(),
            DestroyRefusal::NameInLedger,
        ),
    ] {
        assert_eq!(destroy(&db, target, origin), Err(refusal));
    }
    let too_long = "e".repeat(64);
    for name in ["", "1env", "Env", "env_1", &too_long] {
        assert_eq!(
            destroy(&db, orphan(ProviderTag::Fly, name), by_human()),
            Err(DestroyRefusal::InvalidName),
            "{name}"
        );
    }
    for client_id in [String::new(), "c".repeat(257)] {
        let origin = DestroyOrigin::Human(WaiverProvenance {
            surface: WaiverSurface::Cli,
            client_id,
        });
        assert!(matches!(
            record_destroy(&db.conn, &destroy_of(lane_target(1), origin, now)),
            Err(StorageError::OutOfRange(_))
        ));
    }
    let at = now.0;
    for values in [
        // no close requested
        format!("1,'lane','fly','env-1','thread-1',1,'lane_close',NULL,NULL,{at},1"),
        // the name is not the incarnation's
        format!("2,'lane','fly','env-9','thread-1',1,'human','cli','c',{at},1"),
        // the provider is not the incarnation's
        format!("3,'lane','local','env-1','thread-1',1,'human','cli','c',{at},1"),
        // a name a lane has
        format!("4,'orphan','fly','env-1',NULL,NULL,'human','cli','c',{at},1"),
        // an old epoch
        "5,'orphan','fly','free',NULL,NULL,'human','cli','c',1,1".into(),
    ] {
        refused_with(&db.conn, &destroy_insert(&values), "cloud destroy refused");
    }
    assert_eq!(count(&db.conn, "cloud_destroy_ops"), 0);
    // The same name at another provider is an orphan.
    destroy(&db, orphan(ProviderTag::Local, "env-1"), by_human()).unwrap();
}

// S5
// Given: recorded destroys
// When: outcomes are recorded again, differently, for no destroy or for an unreadable one
// Then: the first answer stays and each refusal is typed
#[test]
fn a_destroy_has_one_outcome() {
    let (_f, db) = ready(2);
    let one = destroy(&db, lane_target(1), by_human()).unwrap().op_id;
    let not_confirmed = DestroyOutcomeTag::NotConfirmed;
    assert_eq!(answer(&db, one, not_confirmed), Ok(not_confirmed));
    let kept = snapshot(&db.conn);
    assert_eq!(answer(&db, one, not_confirmed), Ok(not_confirmed));
    assert_eq!(
        answer(&db, one, DestroyOutcomeTag::Confirmed),
        Err(DestroyOutcomeRefusal::Conflict(not_confirmed))
    );
    for missing in [one ^ 1, u64::MAX] {
        assert_eq!(
            answer(&db, missing, DestroyOutcomeTag::Confirmed),
            Err(DestroyOutcomeRefusal::NotFound)
        );
    }
    refused_with(
        &db.conn,
        &format!(
            "INSERT INTO cloud_destroy_outcomes VALUES ({},'unknown',1)",
            one ^ 1
        ),
        "cloud destroy outcome refused",
    );
    assert_eq!(snapshot(&db.conn), kept);

    corrupt(
        &db.conn,
        "cloud_destroy_outcomes",
        "UPDATE cloud_destroy_outcomes SET at_ns='bad'",
    );
    assert_eq!(
        answer(&db, one, not_confirmed),
        Err(DestroyOutcomeRefusal::Unreadable)
    );
    let two = destroy(&db, lane_target(2), by_human()).unwrap().op_id;
    corrupt(
        &db.conn,
        "cloud_destroy_ops",
        &format!("UPDATE cloud_destroy_ops SET recorded_at_ns='bad' WHERE op_id={two}"),
    );
    assert_eq!(
        answer(&db, two, DestroyOutcomeTag::Confirmed),
        Err(DestroyOutcomeRefusal::Unreadable)
    );
    assert_eq!(count(&db.conn, "cloud_destroy_outcomes"), 1);
}

// S6, R5
// Given: a destroy with one broken column beside a healthy one
// When: the records are read
// Then: the broken row keeps every other column and the healthy row is unchanged
#[test]
fn an_unreadable_destroy_keeps_each_column_that_decodes() {
    let env = || Some("env-1".to_owned());
    let owner = || Some(thread(1));
    let fly = Some(ProviderTag::Fly);
    let cases = [
        ("provider='future'", true, owner(), None, env()),
        ("env_name='Bad'", true, owner(), fly, None),
        ("thread_id=' '", true, None, fly, env()),
        ("op_id=-1", false, owner(), fly, env()),
        ("recorded_at_ns='bad'", true, owner(), fly, env()),
        ("form='other'", true, owner(), fly, env()),
        ("origin='agent'", true, owner(), fly, env()),
        ("surface='phone'", true, owner(), fly, env()),
        ("epoch=0", true, owner(), fly, env()),
    ];
    for (assignment, has_op_id, thread_id, provider, env_name) in cases {
        let (_f, db) = ready(2);
        let broken = destroy(&db, lane_target(1), by_human()).unwrap();
        let healthy = destroy(&db, lane_target(2), by_human()).unwrap();
        corrupt(
            &db.conn,
            "cloud_destroy_ops",
            &format!(
                "UPDATE cloud_destroy_ops SET {assignment} WHERE op_id={}",
                broken.op_id
            ),
        );
        let reads = owned(&db).destroys;
        assert_eq!(reads.len(), 2, "{assignment}");
        assert!(
            reads.contains(&DestroyRead::Readable(healthy)),
            "{assignment}"
        );
        let expected = DestroyRead::Unreadable {
            op_id: has_op_id.then_some(broken.op_id),
            thread_id,
            provider,
            env_name,
        };
        assert!(reads.contains(&expected), "{assignment}: {reads:?}");
    }
}

// S6, R5
// Given: broken outcome and end rows beside healthy ones
// When: the records are read
// Then: each broken row is reported on its own with the columns that decode
#[test]
fn an_unreadable_outcome_or_end_is_reported_on_its_own() {
    let (_f, db) = ready(2);
    let one = destroy(&db, lane_target(1), by_human()).unwrap().op_id;
    let two = destroy(&db, lane_target(2), by_human()).unwrap().op_id;
    answer(&db, one, DestroyOutcomeTag::Confirmed).unwrap();
    answer(&db, two, DestroyOutcomeTag::Confirmed).unwrap();
    end(&db, 1, EndCause::Absent).unwrap();
    let healthy = end(&db, 2, EndCause::NotFound).unwrap();
    corrupt(
        &db.conn,
        "cloud_destroy_outcomes",
        &format!("UPDATE cloud_destroy_outcomes SET outcome='gone' WHERE op_id={one}"),
    );
    corrupt(
        &db.conn,
        "cloud_env_ends",
        "UPDATE cloud_env_ends SET cause='other' WHERE env_name='env-1'",
    );

    let records = owned(&db);
    assert_eq!(records.destroy_outcomes.len(), 2);
    for expected in [
        DestroyOutcomeRead::Unreadable { op_id: Some(one) },
        DestroyOutcomeRead::Readable {
            op_id: two,
            outcome: DestroyOutcomeTag::Confirmed,
            at_ns: 600,
        },
    ] {
        assert!(records.destroy_outcomes.contains(&expected), "{expected:?}");
    }
    assert_eq!(
        records.ends,
        [
            EnvEndRead::Unreadable {
                thread_id: Some(thread(1)),
                provider: Some(ProviderTag::Fly),
                env_name: Some("env-1".into()),
            },
            EnvEndRead::Readable(healthy),
        ]
    );
    // An unreadable confirmation proves nothing.
    assert_eq!(state(&db, 1), State::DestroyRecorded);
    assert_eq!(state(&db, 2), State::DestroyConfirmed);
}

// S7
// Given: destroys of both origins and both forms, outcomes and ends written through the writer
// When: the storage is closed and reopened
// Then: every record and its provenance is still there
#[test]
fn destroy_and_end_records_are_kept_across_a_reopen() {
    let (f, db) = ready(3);
    close_of(&db, 1);
    let at = epoch(&db);
    let wake = start(&db, 3, StartKindTag::Wake);
    drop(db);

    let storage = Storage::open(f.config.clone()).unwrap();
    let handle = storage.handle();
    let record = |target, origin| {
        handle
            .record_cloud_destroy(destroy_of(target, origin, at))
            .unwrap()
            .unwrap()
    };
    let automatic = record(lane_target(1), DestroyOrigin::LaneClose);
    let manual = record(orphan(ProviderTag::Local, "stray"), by_human());
    assert_eq!(
        handle
            .record_cloud_destroy_outcome(automatic.op_id, DestroyOutcomeTag::Confirmed, 600)
            .unwrap(),
        Ok(DestroyOutcomeTag::Confirmed)
    );
    let listed = handle
        .record_cloud_env_end(new_end(2, EndCause::Absent, at))
        .unwrap()
        .unwrap();
    let woken = handle
        .record_cloud_wake_absent(key(&wake), at, 800)
        .unwrap()
        .unwrap();
    let before = handle.cloud_ownership().unwrap();
    let bindings = handle.cloud_bindings().unwrap();
    storage.close();

    let storage = Storage::open(f.config.clone()).unwrap();
    let handle = storage.handle();
    let after = handle.cloud_ownership().unwrap();
    assert_eq!(after, before);
    assert_eq!(handle.cloud_bindings().unwrap(), bindings);
    assert_eq!(bindings.len(), 3);
    assert_eq!(
        handle.cloud_binding(thread(1)).unwrap().as_ref(),
        bindings.first()
    );
    assert_eq!(handle.cloud_binding(thread(9)).unwrap(), None);
    storage.close();

    let mut destroys = [automatic.clone(), manual];
    destroys.sort_by_key(|record| record.op_id);
    assert_eq!(after.destroys, destroys.map(DestroyRead::Readable));
    assert_eq!(
        after.destroy_outcomes,
        [DestroyOutcomeRead::Readable {
            op_id: automatic.op_id,
            outcome: DestroyOutcomeTag::Confirmed,
            at_ns: 600,
        }]
    );
    assert_eq!(after.ends, [listed, woken].map(EnvEndRead::Readable));
}

// S9
// Given: a lane with an incarnation
// When: its end is recorded, again, for other keys and epochs, and by SQL
// Then: the first record stays the only one
#[test]
fn an_incarnation_ends_once() {
    let f = Fixture::new();
    let db = f.db();
    cloud_lane(&db, 1);
    cloud_lane(&db, 2);
    let early = new_end(1, EndCause::Absent, Epoch(1));
    assert_eq!(
        record_env_end(&db.conn, &early).unwrap(),
        Err(EnvEndRefusal::NoRestore)
    );
    let first_epoch = restore(&db, 10).mark.epoch;
    incarnate(&db, 1, first_epoch);
    let first = end(&db, 1, EndCause::Absent).unwrap();
    assert_eq!(
        (first.provider, first.env_name.as_str(), first.cause),
        (ProviderTag::Fly, "env-1", EndCause::Absent)
    );
    assert_eq!(end(&db, 1, EndCause::NotFound), Ok(first.clone()));
    assert_eq!(
        end(&db, 2, EndCause::Absent),
        Err(EnvEndRefusal::NoIncarnation)
    );
    let now = restore(&db, 20).mark.epoch;
    let stale = new_end(1, EndCause::Absent, first_epoch);
    assert_eq!(
        record_env_end(&db.conn, &stale).unwrap(),
        Err(EnvEndRefusal::StaleEpoch)
    );
    plant(
        &db.conn,
        "cloud_incarnations",
        &format!(
            "INSERT INTO cloud_incarnations VALUES ('thread-2',1,'other','env-2',{},1)",
            now.0
        ),
    );
    assert_eq!(
        end(&db, 2, EndCause::Absent),
        Err(EnvEndRefusal::IncarnationUnreadable)
    );
    for sql in [
        format!(
            "INSERT OR REPLACE INTO cloud_env_ends VALUES \
             ('fly','env-1','thread-1',1,'not_found',{},1)",
            now.0
        ),
        // Not the name of the incarnation.
        format!(
            "INSERT INTO cloud_env_ends VALUES ('fly','env-9','thread-1',1,'absent',{},1)",
            now.0
        ),
    ] {
        refused_with(&db.conn, &sql, "cloud environment end refused");
    }
    assert_eq!(count(&db.conn, "cloud_env_ends"), 1);
    drop(db);
    let db = f.db();
    assert_eq!(owned(&db).ends, [EnvEndRead::Readable(first)]);

    corrupt(
        &db.conn,
        "cloud_env_ends",
        "UPDATE cloud_env_ends SET thread_id=' '",
    );
    assert_eq!(
        end(&db, 1, EndCause::Absent),
        Err(EnvEndRefusal::Unreadable)
    );
}

// S10, CA-3
// Given: healthy rows, the host's destroy that cannot be read and rows without a name
// When: the records are read and destroys recorded
// Then: every row is decoded on its own, the index names what it can and only the broken
// environment is refused
#[test]
fn ownership_reports_every_row_and_indexes_the_names() {
    let (_f, db) = ready(2);
    close_of(&db, 1);
    close_of(&db, 2);
    let at = epoch(&db).0;
    let broken = destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    corrupt(
        &db.conn,
        "cloud_destroy_ops",
        "UPDATE cloud_destroy_ops SET recorded_at_ns='bad'",
    );
    plant_destroy(
        &db,
        &format!("101,'lane','fly',X'00','thread-4',1,'human','cli','c',{at},1"),
    );
    plant_destroy(
        &db,
        &format!("102,'orphan','future','later',NULL,NULL,'human','cli','c',{at},1"),
    );
    plant(
        &db.conn,
        "cloud_env_ends",
        &format!("INSERT INTO cloud_env_ends VALUES ('fly',X'00',X'00',1,'absent',{at},1)"),
    );

    let records = owned(&db);
    assert_eq!(records.destroys.len(), 3);
    for expected in [
        DestroyRead::Unreadable {
            op_id: Some(broken.op_id),
            thread_id: Some(thread(1)),
            provider: Some(ProviderTag::Fly),
            env_name: Some("env-1".into()),
        },
        DestroyRead::Unreadable {
            op_id: Some(101),
            thread_id: Some(thread(4)),
            provider: Some(ProviderTag::Fly),
            env_name: None,
        },
        DestroyRead::Unreadable {
            op_id: Some(102),
            thread_id: None,
            provider: None,
            env_name: Some("later".into()),
        },
    ] {
        assert!(records.destroys.contains(&expected), "{expected:?}");
    }
    assert_eq!(
        records.ends,
        [EnvEndRead::Unreadable {
            thread_id: None,
            provider: Some(ProviderTag::Fly),
            env_name: None,
        }]
    );
    let named = [("fly", "env-1"), ("fly", "env-2"), ("future", "later")]
        .map(|(provider, name)| (provider.to_owned(), name.to_owned()));
    assert_eq!(records.names.named, BTreeSet::from(named));
    assert_eq!(
        records.names.unnamed,
        [
            ("cloud_destroy_ops", Some(thread(4))),
            ("cloud_env_ends", None),
        ]
    );
    assert_eq!(
        destroy(&db, lane_target(1), DestroyOrigin::LaneClose),
        Err(DestroyRefusal::Unreadable)
    );
    destroy(&db, lane_target(2), DestroyOrigin::LaneClose).unwrap();
}

// S11, R1
// Given: a lane for each origin and outcome of its destroy
// When: the state is read before the close, after it, and after the destroy
// Then: only a `confirmed` outcome of that destroy confirms it
#[test]
fn the_state_follows_the_close_the_destroy_and_its_confirmation() {
    let outcomes = [None, Some(DestroyOutcomeTag::Confirmed)]
        .into_iter()
        .chain(UNCONFIRMED.map(Some));
    for tag in outcomes {
        for origin in [DestroyOrigin::LaneClose, by_human()] {
            let (_f, db) = ready(1);
            assert_eq!(state(&db, 1), State::Live);
            close_of(&db, 1);
            assert_eq!(state(&db, 1), State::Closing);
            let record = destroy(&db, lane_target(1), origin.clone()).unwrap();
            if let Some(tag) = tag {
                answer(&db, record.op_id, tag).unwrap();
            }
            let expected = if tag == Some(DestroyOutcomeTag::Confirmed) {
                State::DestroyConfirmed
            } else {
                State::DestroyRecorded
            };
            assert_eq!(state(&db, 1), expected, "{tag:?} {origin:?}");
        }
    }
}

// S11, CA-1
// Given: destroys that are not of the incarnation asked about, some confirmed
// When: its state is read
// Then: none of them records or confirms its destroy
#[test]
fn only_a_destroy_of_the_incarnation_counts() {
    let (_f, db) = ready(2);
    for (thread_id, incarnation) in [(thread(1), 2), (thread(9), 1)] {
        assert_eq!(
            incarnation_state(&db.conn, &thread_id, incarnation).unwrap(),
            State::Unknown
        );
    }
    let at = epoch(&db).0;
    // Readable rows of the same name: an orphan's, and another incarnation's.
    plant_destroy(
        &db,
        &format!("101,'orphan','fly','env-1',NULL,NULL,'human','cli','c',{at},1"),
    );
    plant_destroy(
        &db,
        &format!("102,'lane','fly','env-1','thread-1',2,'human','cli','c',{at},1"),
    );
    for op_id in [101, 102] {
        answer(&db, op_id, DestroyOutcomeTag::Confirmed).unwrap();
    }
    assert_eq!(state(&db, 1), State::Live);

    // The confirmation of another operation does not confirm this one.
    let one = destroy(&db, lane_target(1), by_human()).unwrap();
    let two = destroy(&db, lane_target(2), by_human()).unwrap();
    answer(&db, one.op_id, DestroyOutcomeTag::NotConfirmed).unwrap();
    answer(&db, two.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    assert_eq!(state(&db, 1), State::DestroyRecorded);
    assert_eq!(state(&db, 2), State::DestroyConfirmed);
}

/// The state of lane 1 as a storage that has just opened the database reads it.
fn reopened(f: &Fixture) -> State {
    let storage = Storage::open(f.config.clone()).unwrap();
    let handle = storage.handle();
    let one = handle.cloud_incarnation_state(thread(1), 1).unwrap();
    let all = handle.cloud_thread_incarnations(thread(1)).unwrap();
    storage.close();
    assert_eq!(
        all,
        ThreadCloudIncarnations {
            binding: BindingPresence::Bound,
            incarnations: vec![IncarnationStateEntry {
                incarnation: Some(1),
                env: Some((ProviderTag::Fly, "env-1".into())),
                state: one,
            }],
            unattributed_rows: false,
        }
    );
    one
}

// S12
// Given: a file database taken through each state
// When: it is reopened in each
// Then: the state is the one before the reopen
#[test]
fn each_state_is_the_same_after_a_reopen() {
    let (f, db) = ready(1);
    assert_eq!(reopened(&f), State::Live);
    close_of(&db, 1);
    assert_eq!(reopened(&f), State::Closing);
    let record = destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    assert_eq!(reopened(&f), State::DestroyRecorded);
    answer(&db, record.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    assert_eq!(reopened(&f), State::DestroyConfirmed);
}

// S13, R5
// Given: broken incarnation, binding and destroy rows of some lanes, a healthy lane and two
// lanes whose destroy is recorded or confirmed
// When: states are read, before and after a destroy that names neither an environment nor
// a thread
// Then: each broken row touches only what it can be attributed to, the last one every lane
// without evidence of its own, and an SQL failure is an error
#[test]
fn a_broken_row_makes_unknown_only_what_it_can_belong_to() {
    let (_f, db) = ready(7);
    let recorded = destroy(&db, lane_target(6), by_human()).unwrap();
    let confirmed = destroy(&db, lane_target(7), by_human()).unwrap();
    answer(&db, confirmed.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    let at = recorded.epoch.0;
    corrupt(
        &db.conn,
        "cloud_incarnations",
        "UPDATE cloud_incarnations SET created_at_ns='bad' WHERE thread_id='thread-1'",
    );
    corrupt(
        &db.conn,
        "cloud_environments",
        "UPDATE cloud_environments SET provider='other' WHERE thread_id='thread-3'",
    );
    // A name that cannot be read, of lane 4.
    plant_destroy(
        &db,
        &format!("101,'lane','fly',X'00','thread-4',1,'human','cli','c',{at},1"),
    );
    // A provider that cannot be read: of lane 5, and of no thread under lane 2's name.
    plant_destroy(
        &db,
        &format!("102,'lane','future','env-5','thread-5',1,'human','cli','c',{at},1"),
    );
    plant_destroy(
        &db,
        &format!("103,'orphan','future','env-2',NULL,NULL,'human','cli','c',{at},1"),
    );

    for (lane, expected) in [
        (1, State::Unknown),
        (2, State::Live),
        (3, State::Unknown),
        (4, State::Unknown),
        (5, State::Unknown),
        (6, State::DestroyRecorded),
        (7, State::DestroyConfirmed),
    ] {
        assert_eq!(state(&db, lane), expected, "lane {lane}");
    }
    assert_eq!(
        listing(&db, 1),
        ThreadCloudIncarnations {
            binding: BindingPresence::Bound,
            incarnations: vec![IncarnationStateEntry {
                incarnation: Some(1),
                env: Some((ProviderTag::Fly, "env-1".into())),
                state: State::Unknown,
            }],
            unattributed_rows: false,
        }
    );
    assert_eq!(listing(&db, 3).binding, BindingPresence::Unreadable);

    // A thread without a binding, and a row of no thread.
    plant(
        &db.conn,
        "cloud_incarnations",
        &format!("INSERT INTO cloud_incarnations VALUES ('thread-9',1,'fly','env-9',{at},1)"),
    );
    assert_eq!(listing(&db, 9).binding, BindingPresence::Absent);
    assert_eq!(state(&db, 9), State::Unknown);
    plant(
        &db.conn,
        "cloud_incarnations",
        &format!("INSERT INTO cloud_incarnations VALUES (X'00',1,'fly','lost',{at},1)"),
    );
    assert!(listing(&db, 2).unattributed_rows);
    assert_eq!(state(&db, 2), State::Live);

    // Neither a name nor a thread: nothing tells which environment it was.
    plant_destroy(
        &db,
        &format!("104,'orphan','fly',X'00',NULL,NULL,'human','cli','c',{at},1"),
    );
    for (lane, expected) in [
        (2, State::Unknown),
        (6, State::DestroyRecorded),
        (7, State::DestroyConfirmed),
    ] {
        assert_eq!(state(&db, lane), expected, "lane {lane}");
    }

    db.conn
        .execute_batch("DROP TABLE cloud_destroy_ops")
        .unwrap();
    assert!(incarnation_state(&db.conn, &thread(2), 1).is_err());
    assert!(thread_incarnations(&db.conn, &thread(2)).is_err());
    assert!(ownership(&db.conn).is_err());
}

// S14
// Given: a lane
// When: every allowed write is applied in turn
// Then: its state never goes back
#[test]
fn allowed_writes_never_move_a_state_back() {
    fn rank(state: State) -> u8 {
        match state {
            State::Live => 0,
            State::Closing => 1,
            State::DestroyRecorded => 2,
            State::DestroyConfirmed => 3,
            State::Unknown => panic!("unknown after a readable write"),
        }
    }
    let (_f, db) = ready(1);
    let mut seen = vec![rank(state(&db, 1))];
    let mut observe = |db: &Database| seen.push(rank(state(db, 1)));
    let wake = start(&db, 1, StartKindTag::Wake);
    observe(&db);
    outcome(&db, &wake, StartOutcomeTag::Unknown).unwrap();
    observe(&db);
    restore(&db, 20);
    observe(&db);
    wake_absent(&db, &start(&db, 1, StartKindTag::Wake)).unwrap();
    observe(&db);
    close_of(&db, 1);
    observe(&db);
    let automatic = destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    observe(&db);
    answer(&db, automatic.op_id, DestroyOutcomeTag::NotConfirmed).unwrap();
    observe(&db);
    let manual = destroy(&db, lane_target(1), by_human()).unwrap();
    observe(&db);
    answer(&db, manual.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    observe(&db);
    destroy(&db, lane_target(1), by_human()).unwrap();
    observe(&db);
    end(&db, 1, EndCause::Absent).unwrap();
    observe(&db);
    restore(&db, 30);
    observe(&db);
    assert!(seen.is_sorted(), "{seen:?}");
    assert_eq!((seen.first(), seen.last()), (Some(&0), Some(&3)));
}

// S15, R3
// Given: a recorded wake
// When: it found no environment, is recorded again, and the database is reopened
// Then: the no-effect outcome and the end are both there, and the retry wrote nothing
#[test]
fn an_absent_wake_records_the_outcome_and_the_end_together() {
    let (f, db) = ready(1);
    let wake = start(&db, 1, StartKindTag::Wake);
    outcome(&db, &wake, StartOutcomeTag::Unknown).unwrap();
    let first = wake_absent(&db, &wake).unwrap();
    assert_eq!(
        (first.env_name.as_str(), first.cause, first.at_ns),
        ("env-1", EndCause::NotFound, 800)
    );
    let kept = snapshot(&db.conn);
    assert_eq!(wake_absent(&db, &wake), Ok(first.clone()));
    assert_eq!(snapshot(&db.conn), kept);
    drop(db);

    let db = f.db();
    assert_eq!(owned(&db).ends, [EnvEndRead::Readable(first)]);
    let restored = restore(&db, 20);
    assert_eq!(
        state_of(&restored, wake.op_id),
        StartState::Resolved(StartOutcomeTag::NoOp)
    );
}

// S15, R3
// Given: a wake whose end record cannot be inserted
// When: it found no environment, and is recorded again once the insert works
// Then: the first attempt leaves neither record and the second both
#[test]
fn a_failed_end_leaves_no_outcome() {
    let (_f, db) = ready(1);
    let wake = start(&db, 1, StartKindTag::Wake);
    db.conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_end BEFORE INSERT ON cloud_env_ends
             BEGIN SELECT RAISE(ABORT,'injected'); END;",
        )
        .unwrap();
    let kept = snapshot(&db.conn);
    let error = record_wake_absent(&db.conn, &key(&wake), epoch(&db), 800)
        .unwrap_err()
        .to_string();
    assert!(error.contains("injected"), "{error}");
    assert_eq!(snapshot(&db.conn), kept);

    db.conn.execute_batch("DROP TRIGGER fail_end").unwrap();
    wake_absent(&db, &wake).unwrap();
    assert_eq!(count(&db.conn, "cloud_start_outcomes"), 1);
    assert_eq!(count(&db.conn, "cloud_env_ends"), 1);
}

// S15, R3
// Given: starts and records that an absent wake cannot be recorded for
// When: it is recorded
// Then: each is refused with its reason and neither record is written
#[test]
fn an_absent_wake_names_why_it_is_refused() {
    let (_f, db) = ready(3);
    let effect = start(&db, 1, StartKindTag::Wake);
    outcome(&db, &effect, StartOutcomeTag::Effect).unwrap();
    let create = start(&db, 2, StartKindTag::Create);
    let wake = start(&db, 3, StartKindTag::Wake);
    plant(
        &db.conn,
        "cloud_env_ends",
        &format!(
            "INSERT INTO cloud_env_ends VALUES ('fly','env-3','thread-3',1,'other',{},1)",
            wake.epoch.0
        ),
    );
    let kept = snapshot(&db.conn);
    for (start, refusal) in [
        (
            &effect,
            WakeAbsentRefusal::Conflict(StartOutcomeTag::Effect),
        ),
        (&create, WakeAbsentRefusal::NotWake),
        (&wake, WakeAbsentRefusal::Unreadable),
    ] {
        assert_eq!(wake_absent(&db, start), Err(refusal));
    }
    let other_lane = StartKey {
        thread_id: thread(2),
        ..key(&wake)
    };
    assert_eq!(
        record_wake_absent(&db.conn, &other_lane, wake.epoch, 800).unwrap(),
        Err(WakeAbsentRefusal::NotFound)
    );
    assert_eq!(snapshot(&db.conn), kept);

    let now = restore(&db, 20).mark.epoch;
    assert_eq!(
        record_wake_absent(&db.conn, &key(&wake), wake.epoch, 800).unwrap(),
        Err(WakeAbsentRefusal::StaleEpoch)
    );
    corrupt(
        &db.conn,
        "cloud_start_ops",
        "UPDATE cloud_start_ops SET kind='other' WHERE thread_id='thread-3'",
    );
    assert_eq!(
        record_wake_absent(&db.conn, &key(&wake), now, 800).unwrap(),
        Err(WakeAbsentRefusal::Unreadable)
    );
    assert_eq!(count(&db.conn, "cloud_start_outcomes"), 1);
    assert_eq!(count(&db.conn, "cloud_env_ends"), 1);
}

// D-18 (a)
// Given: an end record of a lane that names another environment, by name or by provider
// When: the end of the incarnation is recorded, plainly and for an absent wake
// Then: both are refused and nothing is written
#[test]
fn an_end_of_another_environment_is_refused() {
    for change in ["env_name='other'", "provider='local'"] {
        let (_f, db) = ready(1);
        let wake = start(&db, 1, StartKindTag::Wake);
        end(&db, 1, EndCause::Absent).unwrap();
        corrupt(
            &db.conn,
            "cloud_env_ends",
            &format!("UPDATE cloud_env_ends SET {change}"),
        );
        let kept = snapshot(&db.conn);

        assert_eq!(
            end(&db, 1, EndCause::Absent),
            Err(EnvEndRefusal::Unreadable),
            "{change}"
        );
        assert_eq!(
            wake_absent(&db, &wake),
            Err(WakeAbsentRefusal::Unreadable),
            "{change}"
        );
        assert_eq!(snapshot(&db.conn), kept, "{change}");
        assert_eq!(count(&db.conn, "cloud_start_outcomes"), 0, "{change}");
    }
}

// D-18 (b)
// Given: a confirmed destroy outcome whose time cannot be read
// When: the outcomes and the state are read
// Then: the outcome is unreadable and the destroy stays unconfirmed
#[test]
fn a_confirmed_outcome_with_a_broken_time_confirms_nothing() {
    let (_f, db) = ready(1);
    let record = destroy(&db, lane_target(1), by_human()).unwrap();
    answer(&db, record.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    assert_eq!(state(&db, 1), State::DestroyConfirmed);

    corrupt(
        &db.conn,
        "cloud_destroy_outcomes",
        "UPDATE cloud_destroy_outcomes SET at_ns='bad'",
    );
    assert_eq!(
        owned(&db).destroy_outcomes,
        [DestroyOutcomeRead::Unreadable {
            op_id: Some(record.op_id)
        }]
    );
    assert_eq!(state(&db, 1), State::DestroyRecorded);
}

// S16, R5
// Given: two lanes whose environments have one name at different providers
// When: one of them and a row of an unknown provider record a destroy and an end
// Then: the other lane's state and records are untouched
#[test]
fn a_name_at_another_provider_is_another_environment() {
    let f = Fixture::new();
    let db = f.db();
    cloud_lane(&db, 1);
    let local = NewCloudBinding {
        provider: ProviderTag::Local,
        project_key: PROJECT.into(),
    };
    crate::repo::lanes::create_bound(&db.conn, &new_lane(2, LanePolicy::Attached), Some(&local))
        .unwrap();
    let at = restore(&db, 10).mark.epoch;
    for lane in [1, 2] {
        record_first_incarnation(&db.conn, &thread(lane), "shared", at, 100)
            .unwrap()
            .unwrap();
    }
    close_of(&db, 2);
    let other = destroy(&db, lane_target(2), DestroyOrigin::LaneClose).unwrap();
    answer(&db, other.op_id, DestroyOutcomeTag::Confirmed).unwrap();
    end(&db, 2, EndCause::Absent).unwrap();
    plant_destroy(
        &db,
        &format!(
            "101,'orphan','future','shared',NULL,NULL,'human','cli','c',{},1",
            at.0
        ),
    );

    assert_eq!(state(&db, 1), State::Live);
    assert_eq!(state(&db, 2), State::DestroyConfirmed);
    close_of(&db, 1);
    assert_eq!(state(&db, 1), State::Closing);
    let own = destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    let ended = end(&db, 1, EndCause::Absent).unwrap();
    assert_eq!(
        (own.provider, ended.provider),
        (ProviderTag::Fly, ProviderTag::Fly)
    );
    let named = ["fly", "future", "local"].map(|provider| (provider.to_owned(), "shared".into()));
    assert_eq!(owned(&db).names.named, BTreeSet::from(named));
}

// S17, R1
// Given: each result that does not verify an absence, an end of either cause and an absent
// wake, with and without a destroy of the lane
// When: the state is read
// Then: a recorded destroy stays recorded, the others stay as they were and none confirms
#[test]
fn nothing_short_of_a_verified_absence_confirms_a_destroy() {
    for tag in UNCONFIRMED {
        let (_f, db) = ready(1);
        let record = destroy(&db, lane_target(1), by_human()).unwrap();
        answer(&db, record.op_id, tag).unwrap();
        end(&db, 1, EndCause::Absent).unwrap();
        assert_eq!(state(&db, 1), State::DestroyRecorded, "{tag:?}");
    }
    for closed in [false, true] {
        let expected = if closed { State::Closing } else { State::Live };
        let (_f, db) = ready(2);
        let wake = start(&db, 2, StartKindTag::Wake);
        if closed {
            close_of(&db, 1);
            close_of(&db, 2);
        }
        end(&db, 1, EndCause::Absent).unwrap();
        wake_absent(&db, &wake).unwrap();
        assert_eq!(state(&db, 1), expected);
        assert_eq!(state(&db, 2), expected);
    }
}

// S18, CA-1
// Given: a confirmed orphan destroy of a name no lane had
// When: a lane later records that name as its first incarnation
// Then: the old destroy neither records nor confirms a destroy of it
#[test]
fn an_earlier_orphan_destroy_says_nothing_about_a_later_incarnation() {
    let f = Fixture::new();
    let db = f.db();
    cloud_lane(&db, 1);
    let at = restore(&db, 10).mark.epoch;
    let stray = destroy(&db, orphan(ProviderTag::Fly, "env-1"), by_human()).unwrap();
    answer(&db, stray.op_id, DestroyOutcomeTag::Confirmed).unwrap();

    incarnate(&db, 1, at);
    assert_eq!(state(&db, 1), State::Live);
    close_of(&db, 1);
    assert_eq!(state(&db, 1), State::Closing);
    destroy(&db, lane_target(1), DestroyOrigin::LaneClose).unwrap();
    assert_eq!(state(&db, 1), State::DestroyRecorded);
}

// U3b-4a-ii S2
// Given: two bound lanes
// When: the host records the idle destroy and the close's destroy of each, in either order
// Then: the idle destroy needs no close, and the second of the host's two is already recorded
#[test]
fn the_hosts_idle_and_close_destroys_of_an_environment_are_one_record() {
    let (_f, db) = ready(2);
    assert_eq!(
        destroy(&db, lane_target(1), DestroyOrigin::LaneClose),
        Err(DestroyRefusal::NotRequested)
    );
    let idle = destroy(&db, lane_target(1), DestroyOrigin::Idle).unwrap();
    assert_eq!(idle.origin, DestroyOrigin::Idle);
    assert_eq!(owned(&db).destroys, [DestroyRead::Readable(idle.clone())]);
    let stored: (String, String) = db
        .conn
        .query_row(
            "SELECT origin, host_cause FROM cloud_destroy_ops",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(stored, ("lane_close".into(), "idle".into()));
    close_of(&db, 1);
    for origin in [DestroyOrigin::LaneClose, DestroyOrigin::Idle] {
        assert_eq!(
            destroy(&db, lane_target(1), origin),
            Err(DestroyRefusal::AlreadyRecorded(idle.clone()))
        );
    }

    close_of(&db, 2);
    let closed = destroy(&db, lane_target(2), DestroyOrigin::LaneClose).unwrap();
    assert_eq!(
        destroy(&db, lane_target(2), DestroyOrigin::Idle),
        Err(DestroyRefusal::AlreadyRecorded(closed))
    );
    assert_eq!(count(&db.conn, "cloud_destroy_ops"), 2);
}

/// An insert of every column a destroy row has.
fn cause_insert(values: &str) -> String {
    format!("INSERT INTO cloud_destroy_ops({DESTROY_INSERT_COLUMNS}, host_cause) VALUES ({values})")
}

// U3b-4a-ii S2
// Given: a bound lane
// When: an idle destroy is asked for an orphan, at an old epoch or for an unbound thread, and
// rows with a cause that no build writes are inserted
// Then: each is refused and nothing is written, and a stored cause cannot be changed
#[test]
fn an_idle_destroy_is_refused_where_it_does_not_apply() {
    let (_f, db) = ready(1);
    let at = epoch(&db).0;
    let now = Epoch(at);
    for (target, at_epoch, refusal) in [
        (
            orphan(ProviderTag::Fly, "free"),
            now,
            DestroyRefusal::InvalidOrigin,
        ),
        (lane_target(1), Epoch(at + 1), DestroyRefusal::StaleEpoch),
        (lane_target(9), now, DestroyRefusal::NoBinding),
    ] {
        let idle = destroy_of(target, DestroyOrigin::Idle, at_epoch);
        assert_eq!(record_destroy(&db.conn, &idle).unwrap(), Err(refusal));
    }
    let lane = "'lane','fly','env-1','thread-1',1";
    let tail = format!("NULL,NULL,{at},1");
    for values in [
        format!("1,{lane},'lane_close',{tail},'other'"),
        format!("1,{lane},'lane_close',{tail},'IDLE'"),
        format!("1,{lane},'lane_close',{tail},x'69646c65'"),
        format!("1,{lane},'lane_close',{tail},7"),
        format!("1,{lane},'human','cli','c',{at},1,'idle'"),
        format!("1,'orphan','fly','free',NULL,NULL,'human','cli','c',{at},1,'idle'"),
        format!("1,'orphan','fly','free',NULL,NULL,'lane_close',{tail},'idle'"),
    ] {
        refused_with(&db.conn, &cause_insert(&values), "cloud destroy refused");
    }
    assert_eq!(count(&db.conn, "cloud_destroy_ops"), 0);

    // The same template with the one cause a build writes is accepted, once.
    let first = format!("1,{lane},'lane_close',{tail},'idle'");
    db.conn.execute(&cause_insert(&first), []).unwrap();
    let second = format!("2,{lane},'lane_close',{tail},'idle'");
    refused_with(&db.conn, &cause_insert(&second), "cloud destroy refused");
    for sql in [
        "UPDATE cloud_destroy_ops SET host_cause=NULL",
        "UPDATE OR REPLACE cloud_destroy_ops SET host_cause=NULL",
    ] {
        refused_with(&db.conn, sql, "are immutable");
    }
}

// U3b-4a-ii S3
// Given: rows with every combination of form, origin, provenance and cause, including values
// no build writes
// When: the records are read
// Then: only the combinations a build writes are readable, each as its origin, and every
// other row keeps the columns that name it
#[test]
fn a_destroy_origin_decodes_only_from_the_combinations_a_build_writes() {
    #[derive(Clone, Copy, Debug)]
    enum Expected {
        LaneClose,
        Idle,
        Human,
        Unreadable,
    }
    use Expected::{Human, Idle, LaneClose, Unreadable};
    let (_f, db) = ready(1);
    // (is a lane row, origin, surface, client_id, host_cause, expected)
    let cases = [
        (true, "'lane_close'", "NULL", "NULL", "NULL", LaneClose),
        (true, "'lane_close'", "NULL", "NULL", "'idle'", Idle),
        (false, "'lane_close'", "NULL", "NULL", "NULL", Unreadable),
        (false, "'lane_close'", "NULL", "NULL", "'idle'", Unreadable),
        (true, "'lane_close'", "'cli'", "NULL", "NULL", Unreadable),
        (true, "'lane_close'", "NULL", "'c'", "NULL", Unreadable),
        (true, "'lane_close'", "'cli'", "'c'", "'idle'", Unreadable),
        (true, "'human'", "'cli'", "'c'", "NULL", Human),
        (false, "'human'", "'cli'", "'c'", "NULL", Human),
        (true, "'human'", "'phone'", "'c'", "NULL", Unreadable),
        (true, "'human'", "'cli'", "''", "NULL", Unreadable),
        (true, "'human'", "NULL", "'c'", "NULL", Unreadable),
        (true, "'human'", "'cli'", "'c'", "'idle'", Unreadable),
        (false, "'human'", "'cli'", "'c'", "'idle'", Unreadable),
        (true, "'human'", "'cli'", "'c'", "'other'", Unreadable),
        (true, "'human'", "'cli'", "'c'", "x'00'", Unreadable),
        (
            true,
            "'lane_close'",
            "NULL",
            "NULL",
            "x'69646c65'",
            Unreadable,
        ),
        (
            true,
            "'lane_close'",
            "NULL",
            "NULL",
            "CAST(x'ff' AS TEXT)",
            Unreadable,
        ),
        (true, "'lane_close'", "NULL", "NULL", "'IDLE'", Unreadable),
        (true, "'lane_close'", "NULL", "NULL", "'other'", Unreadable),
        (true, "'lane_close'", "NULL", "NULL", "''", Unreadable),
    ];
    let inserts: String = (1..)
        .zip(&cases)
        .map(|(op, (lane, origin, surface, client, cause, _))| {
            let target = if *lane {
                format!("'lane','fly','env-{op}','thread-1',1")
            } else {
                format!("'orphan','fly','env-{op}',NULL,NULL")
            };
            cause_insert(&format!(
                "{op},{target},{origin},{surface},{client},1,1,{cause}"
            )) + ";"
        })
        .collect();
    plant(&db.conn, "cloud_destroy_ops", &inserts);

    let reads = owned(&db).destroys;
    assert_eq!(reads.len(), cases.len());
    for (op, case) in (1..).zip(cases) {
        let (lane, .., expected) = case;
        let read = reads
            .iter()
            .find(|read| match read {
                DestroyRead::Readable(record) => record.op_id == op,
                DestroyRead::Unreadable { op_id, .. } => *op_id == Some(op),
            })
            .unwrap();
        match (expected, read) {
            (LaneClose, DestroyRead::Readable(record)) => {
                assert_eq!(record.origin, DestroyOrigin::LaneClose, "{case:?}");
            }
            (Idle, DestroyRead::Readable(record)) => {
                assert_eq!(record.origin, DestroyOrigin::Idle, "{case:?}");
            }
            (Human, DestroyRead::Readable(record)) => {
                assert!(matches!(record.origin, DestroyOrigin::Human(_)), "{case:?}");
            }
            (Unreadable, DestroyRead::Unreadable { .. }) => assert_eq!(
                read,
                &DestroyRead::Unreadable {
                    op_id: Some(op),
                    thread_id: lane.then(|| thread(1)),
                    provider: Some(ProviderTag::Fly),
                    env_name: Some(format!("env-{op}")),
                },
                "{case:?}"
            ),
            _ => panic!("{case:?}: {read:?}"),
        }
    }

    // TEXT affinity stores an inserted integer as text, so the decoder is fed one directly.
    let projected = |cause: &str| {
        db.conn
            .query_row(
                &format!(
                    "SELECT 1,'lane','fly','env-1','thread-1',1,'lane_close',\
                     NULL,NULL,1,1,{cause}"
                ),
                [],
                read_destroy,
            )
            .unwrap()
    };
    assert!(matches!(
        projected("'idle'"),
        DestroyRead::Readable(record) if record.origin == DestroyOrigin::Idle
    ));
    assert_eq!(
        projected("7"),
        DestroyRead::Unreadable {
            op_id: Some(1),
            thread_id: Some(thread(1)),
            provider: Some(ProviderTag::Fly),
            env_name: Some("env-1".into()),
        }
    );
}

// U3b-4a-ii S4
// Given: two live lanes
// When: an idle destroy is recorded for each and one is confirmed
// Then: both readers report it like any destroy of the incarnation
#[test]
fn an_idle_destroy_moves_the_state_like_any_destroy_of_the_incarnation() {
    let (_f, db) = ready(2);
    assert_eq!(state(&db, 1), State::Live);
    let one = destroy(&db, lane_target(1), DestroyOrigin::Idle)
        .unwrap()
        .op_id;
    assert_eq!(state(&db, 1), State::DestroyRecorded);
    assert_eq!(state(&db, 2), State::Live);
    answer(&db, one, DestroyOutcomeTag::Confirmed).unwrap();
    assert_eq!(state(&db, 1), State::DestroyConfirmed);

    let two = destroy(&db, lane_target(2), DestroyOrigin::Idle)
        .unwrap()
        .op_id;
    answer(&db, two, DestroyOutcomeTag::NotConfirmed).unwrap();
    assert_eq!(state(&db, 2), State::DestroyRecorded);
}
