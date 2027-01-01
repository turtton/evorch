//! Acceptance tests of the cloud environment use records (S5, S6 and S8 of U3b-4a-ii).

use super::destroy::{corrupt, refused_with};
use super::*;
use crate::cloud_ledger::{
    EnvUse, EnvUseRead, EnvUseRefusal, HoldKind, NewEnvUse, SavedHold, UseBasis,
};
use crate::repo::cloud_ledger::destroy::ownership;
use crate::repo::cloud_ledger::uses::{all_env_uses, observed, record_env_use};

const FULL: i64 = 2;
const NORMAL: i64 = 1;

fn hold(kind: HoldKind, call_id: Option<&str>) -> SavedHold {
    SavedHold {
        kind,
        call_id: call_id.map(str::to_owned),
        since_ns: 7,
    }
}

fn new_use(lane: u32, at_ns: i64, basis: UseBasis, at_epoch: Epoch) -> NewEnvUse {
    NewEnvUse {
        thread_id: thread(lane),
        incarnation: 1,
        last_used_at_ns: at_ns,
        basis,
        hold: None,
        epoch: at_epoch,
    }
}

fn save(
    db: &Database,
    lane: u32,
    at_ns: i64,
    basis: UseBasis,
    held: Option<SavedHold>,
) -> Result<EnvUse, EnvUseRefusal> {
    let new = NewEnvUse {
        hold: held,
        ..new_use(lane, at_ns, basis, epoch(db))
    };
    record_env_use(&db.conn, &new).unwrap()
}

fn stored(db: &Database) -> Vec<EnvUseRead> {
    all_env_uses(&db.conn).unwrap()
}

fn synchronous(db: &Database) -> i64 {
    db.conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap()
}

/// Makes every update of `table` on this connection fail until the trigger is dropped.
fn fail_updates(conn: &Connection, table: &str) {
    conn.execute_batch(&format!(
        "CREATE TEMP TRIGGER injected_update_{table} BEFORE UPDATE ON {table} \
         BEGIN SELECT RAISE(ABORT,'injected'); END"
    ))
    .unwrap();
}

// S5
// Given: incarnations without a use record
// When: uses and holds are saved one after another
// Then: one row is inserted and then updated: the time never moves back, a use basis stays,
// the hold is replaced, and every write commits with synchronous=FULL
#[test]
fn a_use_record_is_inserted_once_and_merged_afterwards() {
    use UseBasis::{Restore, Use};
    let (_f, db) = ready(2);
    assert_eq!(synchronous(&db), NORMAL);
    observed::take();

    // A missing row without a hold is written durably too.
    let mut expected = EnvUse {
        thread_id: thread(1),
        incarnation: 1,
        provider: ProviderTag::Fly,
        env_name: "env-1".into(),
        last_used_at_ns: 100,
        basis: Restore,
        hold: None,
        epoch: epoch(&db),
    };
    assert_eq!(save(&db, 1, 100, Restore, None), Ok(expected.clone()));
    assert_eq!(observed::take(), [FULL]);
    assert_eq!(synchronous(&db), NORMAL);

    let unfinished = Some(hold(HoldKind::Unfinished, Some("call-1")));
    let missing = Some(hold(HoldKind::GateMissing, None));
    // (time, basis, hold) to save, and the stored time and basis afterwards
    for (at_ns, basis, held, stored_at, stored_basis) in [
        (90, Restore, unfinished, 100, Restore),
        (200, Use, missing, 200, Use),
        (150, Restore, None, 200, Use),
        (300, Restore, None, 300, Use),
    ] {
        expected.last_used_at_ns = stored_at;
        expected.basis = stored_basis;
        expected.hold = held.clone();
        assert_eq!(save(&db, 1, at_ns, basis, held), Ok(expected.clone()));
        assert_eq!(stored(&db), [EnvUseRead::Readable(expected.clone())]);
        assert_eq!(observed::take(), [FULL]);
        assert_eq!(synchronous(&db), NORMAL);
    }

    // A later epoch is taken over; the identity stays.
    expected.epoch = restore(&db, 20).mark.epoch;
    assert_eq!(save(&db, 1, 1, Use, None), Ok(expected.clone()));
    assert_eq!(observed::take(), [FULL]);
    assert_eq!(synchronous(&db), NORMAL);

    // Every kind of hold is stored and read as itself.
    for kind in [
        HoldKind::Unfinished,
        HoldKind::Unsettled,
        HoldKind::Unstated,
        HoldKind::GateUnreadable,
        HoldKind::GateMissing,
        HoldKind::Contradictory,
    ] {
        let held = Some(hold(kind, Some("call-2")));
        let saved = save(&db, 2, 1, Use, held.clone()).unwrap();
        assert_eq!(saved.hold, held);
        assert!(stored(&db).contains(&EnvUseRead::Readable(saved)));
        // The first kind inserts the second row, the others update it.
        assert_eq!(observed::take(), [FULL], "{kind:?}");
        assert_eq!(synchronous(&db), NORMAL, "{kind:?}");
    }
    assert_eq!(count(&db.conn, "cloud_env_uses"), 2);
}

// S5
// Given: a use record and a second incarnation without one
// When: rows are written by SQL in ways the writer never does
// Then: each is refused and the stored row stays
#[test]
fn a_use_record_is_never_replaced_removed_or_renamed() {
    let (_f, db) = ready(2);
    save(&db, 1, 100, UseBasis::Use, None).unwrap();
    let kept = table(&db.conn, "cloud_env_uses");
    let at = epoch(&db).0;
    let row = |target: &str, values: &str| {
        format!(
            "INSERT INTO cloud_env_uses(thread_id,incarnation,provider,env_name,\
             last_used_at_ns,basis,hold_kind,hold_call_id,hold_since_ns,epoch) \
             VALUES ({target},{values})"
        )
    };
    let first = "'thread-1',1,'fly','env-1'";
    let second = "'thread-2',1,'fly','env-2'";
    let plain = format!("1,'use',NULL,NULL,NULL,{at}");
    let insert = row(first, &plain);
    for sql in [
        insert.clone(),
        insert.replacen("INSERT", "INSERT OR REPLACE", 1),
        format!("{insert} ON CONFLICT DO UPDATE SET last_used_at_ns=1"),
        // not the incarnation's name
        row("'thread-2',1,'fly','env-9'", &plain),
        // an old epoch
        row(second, "1,'use',NULL,NULL,NULL,999"),
    ] {
        refused_with(&db.conn, &sql, "cloud environment use refused");
    }
    refused_with(&db.conn, "DELETE FROM cloud_env_uses", "are kept");
    for assignment in [
        "thread_id='thread-2'",
        "incarnation=2",
        "provider='local'",
        "env_name='env-2'",
        "epoch=999",
    ] {
        let sql = format!("UPDATE cloud_env_uses SET {assignment}");
        refused_with(&db.conn, &sql, "cloud environment use refused");
    }
    let too_long = "c".repeat(257);
    for values in [
        format!("'bad','use',NULL,NULL,NULL,{at}"),
        format!("1,'other',NULL,NULL,NULL,{at}"),
        format!("1,'use','other',NULL,1,{at}"),
        format!("1,'use','unsettled',NULL,NULL,{at}"),
        format!("1,'use',NULL,NULL,1,{at}"),
        format!("1,'use',NULL,'call',NULL,{at}"),
        format!("1,'use','unfinished',NULL,1,{at}"),
        format!("1,'use','unsettled','',1,{at}"),
        format!("1,'use','unsettled','{too_long}',1,{at}"),
        format!("1,'use','unsettled',NULL,'bad',{at}"),
    ] {
        refused_with(&db.conn, &row(second, &values), "CHECK constraint failed");
    }
    assert_eq!(table(&db.conn, "cloud_env_uses"), kept);

    // A restore makes the old epoch of the row stale for a plain update.
    restore(&db, 20);
    refused_with(
        &db.conn,
        "UPDATE cloud_env_uses SET last_used_at_ns=1",
        "cloud environment use refused",
    );
    db.conn
        .execute(
            &row(second, &format!("1,'use',NULL,NULL,NULL,{}", at + 1)),
            [],
        )
        .unwrap();
}

// S5
// Given: a use record whose updates fail
// When: a later use is saved
// Then: the error is returned, the row stays and the connection is back to NORMAL
#[test]
fn a_failed_use_write_leaves_the_row_and_the_durability_setting() {
    let (_f, db) = ready(1);
    save(&db, 1, 100, UseBasis::Use, None).unwrap();
    let kept = table(&db.conn, "cloud_env_uses");
    fail_updates(&db.conn, "cloud_env_uses");

    let later = new_use(1, 200, UseBasis::Use, epoch(&db));
    let error = record_env_use(&db.conn, &later).unwrap_err();

    assert!(error.to_string().contains("injected"), "{error}");
    assert_eq!(table(&db.conn, "cloud_env_uses"), kept);
    assert_eq!(synchronous(&db), NORMAL);
}

// S5
// Given: requests the ledger does not allow a use record for
// When: they are saved
// Then: each is refused with its reason and nothing is written
#[test]
fn a_use_write_names_why_it_is_refused() {
    let f = Fixture::new();
    let db = f.db();
    cloud_lane(&db, 1);
    let unrestored = new_use(1, 1, UseBasis::Use, Epoch(1));
    assert_eq!(
        record_env_use(&db.conn, &unrestored).unwrap(),
        Err(EnvUseRefusal::NoRestore)
    );

    let (_f, db) = ready(2);
    let now = epoch(&db);
    corrupt(
        &db.conn,
        "cloud_incarnations",
        "UPDATE cloud_incarnations SET env_name='Bad' WHERE thread_id='thread-2'",
    );
    for (new, refusal) in [
        (
            new_use(1, 1, UseBasis::Use, Epoch(now.0 + 1)),
            EnvUseRefusal::StaleEpoch,
        ),
        (
            new_use(9, 1, UseBasis::Use, now),
            EnvUseRefusal::NoIncarnation,
        ),
        (
            new_use(2, 1, UseBasis::Use, now),
            EnvUseRefusal::IncarnationUnreadable,
        ),
    ] {
        assert_eq!(record_env_use(&db.conn, &new).unwrap(), Err(refusal));
    }
    for held in [
        hold(HoldKind::Unfinished, None),
        hold(HoldKind::Unsettled, Some("")),
        hold(HoldKind::Unsettled, Some(&"c".repeat(257))),
    ] {
        let new = NewEnvUse {
            hold: Some(held),
            ..new_use(1, 1, UseBasis::Use, now)
        };
        assert!(matches!(
            record_env_use(&db.conn, &new),
            Err(StorageError::OutOfRange(_))
        ));
    }
    assert_eq!(count(&db.conn, "cloud_env_uses"), 0);
    assert_eq!(synchronous(&db), NORMAL);
}

// S5
// Given: a use saved through the storage handle
// When: the storage is reopened
// Then: the record is read back as it was returned
#[test]
fn a_use_record_is_kept_across_a_reopen() {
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
    let at_epoch = handle.begin_cloud_restore(10).unwrap().unwrap().mark.epoch;
    handle
        .record_first_cloud_incarnation("thread-1".into(), "env-1".into(), at_epoch, 100)
        .unwrap()
        .unwrap();
    let new = NewEnvUse {
        hold: Some(hold(HoldKind::Unfinished, Some("call-1"))),
        ..new_use(1, 500, UseBasis::Use, at_epoch)
    };
    let saved = handle.record_cloud_env_use(new).unwrap().unwrap();
    storage.close();

    let storage = Storage::open(f.config.clone()).unwrap();
    let read = storage.handle().cloud_env_uses().unwrap();
    storage.close();

    assert_eq!(read, [EnvUseRead::Readable(saved)]);
}

// S6
// Given: a use record with one broken or foreign column beside a healthy one
// When: a use of the broken one is saved and the records are read
// Then: it is refused without overwriting the row, each row is decoded on its own and the
// broken one keeps every column that names it
#[test]
fn an_unreadable_use_record_is_not_overwritten_and_keeps_what_decodes() {
    let fly = Some(ProviderTag::Fly);
    let env = || Some("env-1".to_owned());
    // (assignment, the provider and name that still decode)
    let cases = [
        ("provider='future'", None, env()),
        ("env_name='Bad'", fly, None),
        ("last_used_at_ns='bad'", fly, env()),
        ("basis='other'", fly, env()),
        ("hold_kind='other', hold_since_ns=1", fly, env()),
        ("hold_kind='unsettled'", fly, env()),
        ("hold_since_ns=1", fly, env()),
        ("hold_call_id='call'", fly, env()),
        ("hold_kind='unfinished', hold_since_ns=1", fly, env()),
        (
            "hold_kind='unsettled', hold_call_id=x'00', hold_since_ns=1",
            fly,
            env(),
        ),
        ("hold_kind='unsettled', hold_since_ns='bad'", fly, env()),
        ("epoch=0", fly, env()),
    ];
    for (assignment, provider, env_name) in cases {
        let (_f, db) = ready(2);
        save(&db, 1, 100, UseBasis::Use, None).unwrap();
        let healthy = save(&db, 2, 100, UseBasis::Use, None).unwrap();
        corrupt(
            &db.conn,
            "cloud_env_uses",
            &format!("UPDATE cloud_env_uses SET {assignment} WHERE thread_id='thread-1'"),
        );
        let kept = table(&db.conn, "cloud_env_uses");

        let refused = save(&db, 1, 200, UseBasis::Use, None);

        assert_eq!(refused, Err(EnvUseRefusal::Unreadable), "{assignment}");
        assert_eq!(table(&db.conn, "cloud_env_uses"), kept, "{assignment}");
        let unreadable = EnvUseRead::Unreadable {
            thread_id: Some(thread(1)),
            incarnation: Some(1),
            provider,
            env_name,
        };
        assert_eq!(
            stored(&db),
            [unreadable, EnvUseRead::Readable(healthy)],
            "{assignment}"
        );
    }

    // A broken key is reported without that column.
    for (assignment, thread_id, incarnation) in [
        ("thread_id=' '", None, Some(1)),
        ("incarnation=0", Some(thread(1)), None),
    ] {
        let (_f, db) = ready(1);
        save(&db, 1, 100, UseBasis::Use, None).unwrap();
        corrupt(
            &db.conn,
            "cloud_env_uses",
            &format!("UPDATE cloud_env_uses SET {assignment}"),
        );
        assert_eq!(
            stored(&db),
            [EnvUseRead::Unreadable {
                thread_id,
                incarnation,
                provider: fly,
                env_name: env(),
            }],
            "{assignment}"
        );
    }
}

// S6
// Given: a readable use record that names another environment than its incarnation
// When: a use of the incarnation is saved
// Then: it is refused and the row stays
#[test]
fn a_use_record_of_another_environment_is_not_overwritten() {
    for assignment in ["env_name='env-9'", "provider='local'"] {
        let (_f, db) = ready(1);
        save(&db, 1, 100, UseBasis::Use, None).unwrap();
        corrupt(
            &db.conn,
            "cloud_env_uses",
            &format!("UPDATE cloud_env_uses SET {assignment}"),
        );
        let kept = table(&db.conn, "cloud_env_uses");

        let refused = save(&db, 1, 200, UseBasis::Use, None);

        assert_eq!(refused, Err(EnvUseRefusal::Unreadable), "{assignment}");
        assert_eq!(table(&db.conn, "cloud_env_uses"), kept, "{assignment}");
        assert!(matches!(stored(&db).as_slice(), [EnvUseRead::Readable(_)]));
    }
}

// S8
// Given: use records, one whose name differs from every other row and one without a readable
// name
// When: the ledger names are read
// Then: the use table is indexed like every other table that names an environment
#[test]
fn the_names_of_use_records_are_indexed() {
    let (_f, db) = ready(2);
    save(&db, 1, 100, UseBasis::Use, None).unwrap();
    save(&db, 2, 100, UseBasis::Use, None).unwrap();
    for (lane, assignment) in [(1, "env_name='only-in-uses'"), (2, "provider=x'00'")] {
        corrupt(
            &db.conn,
            "cloud_env_uses",
            &format!("UPDATE cloud_env_uses SET {assignment} WHERE thread_id='thread-{lane}'"),
        );
    }

    let names = ownership(&db.conn).unwrap().names;

    assert!(
        names
            .named
            .contains(&("fly".to_owned(), "only-in-uses".to_owned()))
    );
    assert_eq!(names.unnamed, [("cloud_env_uses", Some(thread(2)))]);
}
