use rusqlite::{Connection, types::Value};

use super::*;
use crate::repo::cloud_environments::tests::Fixture;
use crate::{Database, Storage};

fn record_id(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn dispatch(n: u32) -> NewCloudDispatch {
    NewCloudDispatch {
        record_id: record_id(n),
        run_id: "run".into(),
        interruption: "interruption".into(),
        call_id: format!("call-{n}"),
        parent_call_id: None,
        tool: "read".into(),
        env_id: "env".into(),
        incarnation: 1,
        at_ns: i64::from(n),
    }
}

fn readable(new: &NewCloudDispatch) -> CloudDispatchRead {
    let new = new.clone();
    CloudDispatchRead::Readable(CloudDispatch {
        record_id: new.record_id,
        run_id: new.run_id,
        interruption: new.interruption,
        call_id: new.call_id,
        parent_call_id: new.parent_call_id,
        tool: new.tool,
        env_id: new.env_id,
        incarnation: new.incarnation,
        recorded_at_ns: new.at_ns,
    })
}

fn record(db: &Database, new: &NewCloudDispatch) -> Result<(), DispatchRefusal> {
    record_dispatch(&db.conn, new).unwrap()
}

fn read(db: &Database, run_id: &str) -> Vec<CloudDispatchRead> {
    dispatches_of_run(&db.conn, run_id).unwrap()
}

fn dump(conn: &Connection) -> Vec<Vec<Value>> {
    conn.prepare("SELECT * FROM cloud_dispatches ORDER BY record_id")
        .unwrap()
        .query_map([], |row| (0..9).map(|index| row.get(index)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// Given: a storage whose writer records two calls of one run and one of another
// When: the writer answers Ok
// Then: a separate connection and the reader of the run see exactly the recorded values
#[test]
fn a_recorded_dispatch_reads_back_after_ok() {
    let f = Fixture::new();
    let storage = Storage::open(f.config.clone()).unwrap();
    let handle = storage.handle();
    let first = dispatch(1);
    let child = NewCloudDispatch {
        parent_call_id: Some("call-1".into()),
        ..dispatch(2)
    };
    let other = NewCloudDispatch {
        run_id: "other".into(),
        ..dispatch(3)
    };
    for new in [&first, &child, &other] {
        handle.record_cloud_dispatch(new.clone()).unwrap().unwrap();
    }

    let separate = Connection::open(&f.config.db_path).unwrap();
    assert_eq!(dump(&separate).len(), 3);
    assert_eq!(
        handle.cloud_dispatches_of_run("run".into()).unwrap(),
        [readable(&first), readable(&child)]
    );
}

// Given: a recorded call
// When: its record ID, or its call of the same run and interruption, is recorded again
// Then: the record is refused as a duplicate and no row is added; the same call ID of another
// interruption is another call
#[test]
fn a_second_record_of_a_key_is_refused() {
    let f = Fixture::new();
    let db = f.db();
    let first = dispatch(1);
    record(&db, &first).unwrap();

    let same_record = NewCloudDispatch {
        record_id: first.record_id.clone(),
        ..dispatch(2)
    };
    let same_call = NewCloudDispatch {
        call_id: first.call_id.clone(),
        ..dispatch(3)
    };
    assert_eq!(record(&db, &same_record), Err(DispatchRefusal::Duplicate));
    assert_eq!(record(&db, &same_call), Err(DispatchRefusal::Duplicate));
    assert_eq!(read(&db, "run"), [readable(&first)]);

    let next_interruption = NewCloudDispatch {
        interruption: "later".into(),
        ..same_call
    };
    record(&db, &next_interruption).unwrap();
    assert_eq!(read(&db, "run").len(), 2);
}

// Given: a recorded call
// When: SQL tries to change, remove or replace it through either key
// Then: every statement is refused and the row stays as it was
#[test]
fn a_record_is_never_changed_removed_or_replaced() {
    let f = Fixture::new();
    let db = f.db();
    let first = dispatch(1);
    record(&db, &first).unwrap();
    let before = dump(&db.conn);

    let replace = |record: &str, call: &str| {
        format!(
            "INSERT OR REPLACE INTO cloud_dispatches VALUES
             ('{record}','run','interruption','{call}',NULL,'write','env',2,9)"
        )
    };
    for sql in [
        "UPDATE cloud_dispatches SET tool='write'".to_owned(),
        "DELETE FROM cloud_dispatches".to_owned(),
        replace(&first.record_id, "another-call"),
        replace(&record_id(2), &first.call_id),
    ] {
        let error = db.conn.execute_batch(&sql).unwrap_err().to_string();
        assert!(error.contains("cloud dispatch records"), "{sql}: {error}");
        assert_eq!(dump(&db.conn), before, "{sql}");
    }
}

// Given: values at their bounds, then a database without the table, so that any SQL on it
// fails
// When: they and values out of bounds are recorded
// Then: the bounds are accepted, and each value beyond them is refused by the name of its
// field, before any SQL
#[test]
fn a_value_out_of_bounds_is_refused_before_the_sql() {
    let f = Fixture::new();
    let db = f.db();
    let longest = NewCloudDispatch {
        run_id: "r".repeat(256),
        interruption: "i".repeat(256),
        call_id: "c".repeat(256),
        parent_call_id: Some("p".repeat(256)),
        tool: "t".repeat(256),
        env_id: "e".repeat(1024),
        incarnation: i64::MAX as u64,
        ..dispatch(1)
    };
    record(&db, &longest).unwrap();
    assert_eq!(read(&db, &longest.run_id), [readable(&longest)]);
    db.conn
        .execute_batch("DROP TABLE cloud_dispatches")
        .unwrap();

    type Change = fn(&mut NewCloudDispatch);
    let refused: [(&str, Change); 11] = [
        ("record_id", |new| new.record_id = "not-a-uuid".into()),
        ("record_id", |new| {
            new.record_id = "ABCDEF00-0000-4000-8000-000000000001".into();
        }),
        ("run_id", |new| new.run_id = String::new()),
        ("run_id", |new| new.run_id = "\0run".into()),
        ("interruption", |new| new.interruption = "i".repeat(257)),
        ("call_id", |new| new.call_id = "c".repeat(257)),
        ("tool", |new| new.tool = String::new()),
        ("parent_call_id", |new| {
            new.parent_call_id = Some(String::new());
        }),
        ("env_id", |new| new.env_id = String::new()),
        ("env_id", |new| new.env_id = "e".repeat(1025)),
        ("incarnation", |new| new.incarnation = i64::MAX as u64 + 1),
    ];
    for (field, change) in refused {
        let mut new = dispatch(2);
        change(&mut new);
        assert_eq!(record(&db, &new), Err(DispatchRefusal::Invalid(field)));
    }
    // A value in bounds reaches the SQL, which fails without the table.
    assert!(record_dispatch(&db.conn, &dispatch(2)).is_err());
    assert!(dispatches_of_run(&db.conn, "run").is_err());
}

// Given: a run with good rows between rows that no build writes
// When: the run is read
// Then: every good row is returned, and each bad row is reported, named only by a record ID
// of the right shape
#[test]
fn an_unreadable_row_does_not_stop_the_others() {
    let f = Fixture::new();
    let db = f.db();
    let first = dispatch(1);
    let last = dispatch(100);
    record(&db, &first).unwrap();
    record(&db, &last).unwrap();

    // parent_call_id, tool, env_id, incarnation and recorded_at_ns as SQL values.
    let good = ["NULL", "'read'", "'env'", "1", "2"];
    let mut expected = Vec::new();
    for (index, (column, value)) in [
        (0, "X'00'"),
        (0, "''"),
        (1, "X'72656164'"),
        (1, "CAST(X'ff' AS TEXT)"),
        (2, "''"),
        (3, "-1"),
        (3, "'one'"),
        (4, "'later'"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = record_id(10 + u32::try_from(index).unwrap());
        let mut values = good;
        values[column] = value;
        insert_unchecked(&db.conn, &format!("'{id}'"), index, values);
        expected.push(CloudDispatchRead::Unreadable {
            record_id: Some(id),
        });
    }
    for (index, id) in ["'not-a-uuid'", "X'01'"].into_iter().enumerate() {
        insert_unchecked(&db.conn, id, 20 + index, good);
        expected.push(CloudDispatchRead::Unreadable { record_id: None });
    }

    let (readable_rows, unreadable): (Vec<_>, Vec<_>) = read(&db, "run")
        .into_iter()
        .partition(|row| matches!(row, CloudDispatchRead::Readable(_)));
    assert_eq!(readable_rows, [readable(&first), readable(&last)]);
    assert_eq!(unreadable.len(), expected.len());
    for row in expected {
        assert!(unreadable.contains(&row), "{row:?}");
    }
}

fn insert_unchecked(conn: &Connection, record_id: &str, call: usize, values: [&str; 5]) {
    let [parent, tool, env_id, incarnation, at_ns] = values;
    conn.execute_batch(&format!(
        "PRAGMA ignore_check_constraints=ON;
         INSERT INTO cloud_dispatches VALUES ({record_id},'run','interruption','bad-{call}',
           {parent},{tool},{env_id},{incarnation},{at_ns});
         PRAGMA ignore_check_constraints=OFF;"
    ))
    .unwrap();
}
