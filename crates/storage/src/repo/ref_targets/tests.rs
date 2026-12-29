use rusqlite::{Transaction, TransactionBehavior, params};

use crate::pull_requests::{LinkPullRequest, PullRequestKey};
use crate::ref_targets::{RefTargetFacts, RefTargetKey, RefTargetMiss};
use crate::repo::pull_requests::{self, active_link_for_key, active_link_for_key_sql};
use crate::{Database, StorageError};

fn database(threads: &[&str]) -> Database {
    let db = Database::open_in_memory().unwrap();
    for thread in threads {
        db.conn
            .execute(
                "INSERT INTO threads (thread_id, created_at_ns, updated_at_ns, source) \
                 VALUES (?1, 1, 1, 'host')",
                [thread],
            )
            .unwrap();
    }
    db
}

fn key(number: u64) -> PullRequestKey {
    PullRequestKey::github("owner/repo", number).unwrap()
}

fn link(db: &Database, thread: &str, number: u64) {
    pull_requests::link(
        &db.conn,
        &LinkPullRequest {
            thread_id: thread.into(),
            key: key(number),
            expected_revision: 0,
            at_ns: 1,
        },
    )
    .unwrap();
}

fn artifact(db: &Database, id: &str, thread: &str) {
    db.conn
        .execute(
            "INSERT INTO artifact_refs (artifact_id, sha256, thread_id, run_id, recorded_at_ns) \
             VALUES (?1, 'sha', ?2, 'run', 1)",
            params![id, thread],
        )
        .unwrap();
}

fn file(id: &str) -> RefTargetKey {
    RefTargetKey::Artifact {
        artifact_id: id.into(),
    }
}

fn pull(number: u64) -> RefTargetKey {
    RefTargetKey::PullRequest { key: key(number) }
}

fn miss(
    db: &Database,
    owner: &str,
    target: &RefTargetKey,
) -> Result<Option<RefTargetMiss>, StorageError> {
    Ok(db.ref_target(owner, target)?.err())
}

fn check_every_outcome(db: &Database) -> Result<(), StorageError> {
    for target in [file("gone"), pull(9)] {
        assert_eq!(
            miss(db, "deleted", &target)?,
            Some(RefTargetMiss::OwnerGone)
        );
    }
    let cases = [
        ("absent", file("mine"), RefTargetMiss::OwnerGone),
        ("owner", file("unknown"), RefTargetMiss::NotIndexed),
        ("owner", file("theirs"), RefTargetMiss::NotIndexed),
        ("owner", pull(8), RefTargetMiss::NotLinked),
    ];
    for (owner, target, expected) in cases {
        assert_eq!(miss(db, owner, &target)?, Some(expected), "{target:?}");
    }
    let Ok(RefTargetFacts::Artifact { owner, indexed }) = db.ref_target("owner", &file("mine"))?
    else {
        panic!("the owner's artifact");
    };
    assert_eq!(
        (owner.thread_id.as_str(), indexed.artifact_id.as_str()),
        ("owner", "mine")
    );
    let Ok(RefTargetFacts::PullRequest { link }) = db.ref_target("owner", &pull(7))? else {
        panic!("the owner's link");
    };
    assert_eq!((link.thread_id.as_str(), link.key.number), ("owner", 7));
    Ok(())
}

#[test]
fn the_active_link_for_a_key_is_only_the_owners_and_is_found_through_its_index() {
    let db = database(&["owner", "other"]);
    link(&db, "owner", 7);
    link(&db, "other", 8);
    let found = |thread: &str, number: u64| {
        active_link_for_key(&db.conn, thread, &key(number))
            .unwrap()
            .map(|link| (link.thread_id, link.key.number))
    };
    assert_eq!(found("owner", 7), Some(("owner".into(), 7)));
    assert_eq!(found("owner", 8), None, "another thread's link");
    assert_eq!(found("owner", 9), None);
    pull_requests::unlink(&db.conn, "owner", 1, None, 2).unwrap();
    assert_eq!(found("owner", 7), None, "an ended link");

    let plan = db
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", active_link_for_key_sql()))
        .unwrap()
        .query_map(
            params!["owner", "github", "github.com", "owner/repo", 7],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|step| step.contains("idx_thread_pull_requests_active_key")),
        "{plan:?}"
    );
}

#[test]
fn a_target_is_the_owners_or_a_named_miss_inside_a_snapshot_or_a_write_transaction() {
    let db = database(&["owner", "other", "deleted"]);
    link(&db, "owner", 7);
    link(&db, "other", 8);
    link(&db, "deleted", 9);
    artifact(&db, "mine", "owner");
    artifact(&db, "theirs", "other");
    artifact(&db, "gone", "deleted");
    db.conn
        .execute(
            "INSERT INTO thread_tombstones (thread_id, family_key, deleted_at_ns) \
             VALUES ('deleted', 'f', 1)",
            [],
        )
        .unwrap();

    check_every_outcome(&db).unwrap();
    db.read_snapshot(check_every_outcome).unwrap();
    // A second BEGIN would fail here, so the check begins no transaction of its own.
    let write = Transaction::new_unchecked(&db.conn, TransactionBehavior::Immediate).unwrap();
    check_every_outcome(&db).unwrap();
    write.rollback().unwrap();

    pull_requests::unlink(&db.conn, "owner", 1, None, 2).unwrap();
    assert_eq!(
        miss(&db, "owner", &pull(7)).unwrap(),
        Some(RefTargetMiss::NotLinked)
    );

    db.conn
        .execute(
            "UPDATE artifact_refs SET recorded_at_ns = 'x' WHERE artifact_id = 'mine'",
            [],
        )
        .unwrap();
    let error = db.ref_target("owner", &file("mine")).unwrap_err();
    assert!(error.is_data_decode_error(), "{error:?}");
}
