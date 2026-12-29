use super::apply_up_to;
use crate::pull_requests::PullRequestKey;
use crate::repo::pull_requests::snapshots;
use rusqlite::Connection;
use rusqlite::types::Value;

type Object = (String, String, String, Option<String>);

const ADDED: [&str; 3] = ["diff_changed_files", "diff_additions", "diff_deletions"];

fn objects(db: &Connection) -> Vec<Object> {
    db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn row_counts(db: &Connection, objects: &[Object]) -> Vec<(String, i64)> {
    objects
        .iter()
        .filter(|(kind, ..)| kind == "table")
        .map(|(_, name, ..)| {
            let count = db
                .query_row(&format!("SELECT count(*) FROM \"{name}\""), [], |row| {
                    row.get(0)
                })
                .unwrap();
            (name.clone(), count)
        })
        .collect()
}

/// Every column of the one snapshot row, by name.
fn snapshot_row(db: &Connection) -> Vec<(String, Value)> {
    let mut statement = db.prepare("SELECT * FROM pull_request_snapshots").unwrap();
    let names: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    statement
        .query_row([], |row| {
            names
                .iter()
                .enumerate()
                .map(|(index, name)| Ok((name.clone(), row.get(index)?)))
                .collect()
        })
        .unwrap()
}

// Given: a v128 database with a fetched pull request
// When: v129 is applied, undone and applied again
// Then: only three empty columns are added to the snapshot; everything that was stored stays as
// it was and reads with no totals, and applying it again after the undo gives the same schema
// and rows
#[test]
fn the_diff_totals_columns_are_additive_and_removable() {
    let db = Connection::open_in_memory().unwrap();
    apply_up_to(&db, 128).unwrap();
    db.execute_batch(
        "INSERT INTO pull_request_snapshots(provider,host,repository,number,state,base_branch,
            head_branch,head_sha,review_decision,fetched_at_ns,success_seq,fetch_seq,title)
         VALUES ('github','github.com','turtton/evorch',7,'open','main','feat',
            'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','none',5,1,1,'A title');",
    )
    .unwrap();
    let before = objects(&db);
    let counts = row_counts(&db, &before);
    let row = snapshot_row(&db);

    apply_up_to(&db, 129).unwrap();
    let upgraded = objects(&db);
    let upgraded_row = snapshot_row(&db);
    assert_eq!(upgraded.len(), before.len());
    assert_eq!(row_counts(&db, &upgraded), counts);
    assert_eq!(upgraded_row[..row.len()], row[..]);
    assert_eq!(
        upgraded_row[row.len()..],
        ADDED.map(|name| (name.to_owned(), Value::Null))
    );
    let key = PullRequestKey::github("turtton/evorch", 7).unwrap();
    let old = snapshots::get(&db, &key).unwrap().unwrap();
    assert!(old.facts.is_some());
    assert_eq!(old.display.diff_totals, None, "an old row is not damaged");

    db.execute_batch(include_str!("../../undo/undo_v129.sql"))
        .unwrap();
    db.pragma_update(None, "user_version", 128).unwrap();
    assert_eq!(snapshot_row(&db), row);
    apply_up_to(&db, 129).unwrap();
    assert_eq!(objects(&db), upgraded);
    assert_eq!(row_counts(&db, &upgraded), counts);
    assert_eq!(snapshot_row(&db), upgraded_row);
}
