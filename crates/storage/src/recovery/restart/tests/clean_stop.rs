use super::*;
use crate::recovery::restart::clean_stop::{
    ColdBoot, ColdBootIdentity, ExcludedMember, Inventory, SealCommit,
};
use std::time::{Duration, Instant};

fn write(
    db: &Database,
    id: &str,
    rev: Option<u64>,
    mutation: RestartMutation,
    barrier: bool,
) -> Result<RestartTransaction, StorageError> {
    match crate::recovery::write_after_barrier(
        &db.conn,
        Write::Restart {
            id: id.into(),
            expected_revision: rev,
            mutation,
        },
        barrier,
    )? {
        Written::Restart(tx) => Ok(*tx),
        _ => unreachable!(),
    }
}

fn version() -> u32 {
    *crate::supported_schema_versions().unwrap().end()
}

fn create_clean(db: &Database, id: &str, epoch: u64) -> RestartTransaction {
    let mut m = metadata(id);
    m.purpose = RestartPurpose::CleanStop;
    m.storage_version = version();
    m.old_epoch = epoch;
    write(db, id, None, RestartMutation::Create(Box::new(m)), false).unwrap()
}

fn inventory() -> Inventory {
    Inventory {
        members: vec![],
        edges: vec![],
        excluded: vec![],
    }
}

fn apply(db: &Database, tx: &RestartTransaction, m: RestartMutation) -> RestartTransaction {
    write(db, &tx.metadata.restart_id, Some(tx.revision), m, false).unwrap()
}

fn committed(db: &Database, id: &str, epoch: u64) -> RestartTransaction {
    let tx = create_clean(db, id, epoch);
    let tx = apply(
        db,
        &tx,
        RestartMutation::BeginCleanCapture {
            expected: vec![],
            inventory: inventory(),
        },
    );
    apply(db, &tx, RestartMutation::Commit)
}

fn boot(db: &Database, config: &str, epoch: u64) -> ColdBoot {
    ColdBoot::fixture(ColdBootIdentity {
        db_identity: db.retention_identity().unwrap(),
        config_identity: config.into(),
        epoch,
        build: "running-ELF".into(),
        handoff_version: 1,
        snapshot_version: 1,
        storage_version: version(),
    })
}

fn seal_with(
    db: &Database,
    tx: &RestartTransaction,
    commit: SealCommit,
    barrier: bool,
) -> Result<RestartTransaction, StorageError> {
    write(
        db,
        &tx.metadata.restart_id,
        Some(tx.revision),
        RestartMutation::SealCleanStop {
            capture_digest: tx.manifest_digest.clone().unwrap(),
            commit,
        },
        barrier,
    )
}

fn authority() -> SealCommit {
    let now = Instant::now();
    let mut permit = SealCommit::new(now + Duration::from_secs(75));
    permit.clock = Some(std::sync::Arc::new(move || now));
    permit
}

fn header(db: &Database, id: &str) -> RestartHeader {
    db.restart_headers()
        .unwrap()
        .into_iter()
        .find(|h| h.restart_id == id)
        .unwrap()
}

#[test]
fn clean_seal_ack_loss_and_once_only_epoch_consumption() {
    let db = Database::open_in_memory().unwrap();
    let tx = committed(&db, "clean", 5);
    assert!(tx.metadata.planned_target().is_none());
    let rev = Some(tx.revision);
    assert!(
        write(
            &db,
            "clean",
            rev,
            RestartMutation::Arm {
                nonce_hash: "planned-only".into()
            },
            false
        )
        .is_err()
    );
    assert!(
        write(
            &db,
            "clean",
            rev,
            RestartMutation::AdoptCleanStop {
                seal_digest: "not sealed".into(),
                boot: boot(&db, "config", 2)
            },
            false
        )
        .is_err()
    );
    assert!(seal_with(&db, &tx, authority(), false).is_err());
    crate::recovery::RESTART_WRITE_FAULT.with(|f| f.set(Some(false)));
    assert!(seal_with(&db, &tx, authority(), true).is_err());
    assert_eq!(header(&db, "clean").phase, RestartPhase::Committed);
    crate::recovery::RESTART_WRITE_FAULT.with(|f| f.set(Some(true)));
    let permit = authority();
    assert!(seal_with(&db, &tx, permit.clone(), true).is_err());
    assert!(!permit.abandon(), "commit won before the ACK was lost");
    let sealed = header(&db, "clean");
    assert_eq!(sealed.phase, RestartPhase::Sealed);
    assert_eq!(sealed.revision, tx.revision + 1);
    let authority = sealed.authority.unwrap();
    assert_eq!(authority.seal_revision, Some(sealed.revision));
    let digest = authority.seal_digest.unwrap();
    let adopt = |boot| RestartMutation::AdoptCleanStop {
        seal_digest: digest.clone(),
        boot,
    };
    let other_db = Database::open_in_memory().unwrap();
    for wrong_boot in [
        boot(&db, "different", 2),
        boot(&other_db, "config", 2),
        boot(&db, "config", 5),
    ] {
        assert!(
            write(
                &db,
                "clean",
                Some(sealed.revision),
                adopt(wrong_boot),
                false
            )
            .is_err()
        );
    }
    crate::recovery::RESTART_WRITE_FAULT.with(|f| f.set(Some(true)));
    assert!(
        write(
            &db,
            "clean",
            Some(sealed.revision),
            adopt(boot(&db, "config", 2)),
            false
        )
        .is_err()
    );
    let adopted = header(&db, "clean");
    assert_eq!(adopted.phase, RestartPhase::Adopted);
    let authority = adopted.authority.unwrap();
    assert_eq!(authority.adopted_epoch, Some(2));
    assert_eq!(authority.adopted_build.as_deref(), Some("running-ELF"));
    assert_eq!(authority.seal_digest, Some(digest.clone()));
    assert!(
        write(
            &db,
            "clean",
            Some(adopted.revision),
            adopt(boot(&db, "config", 3)),
            false
        )
        .is_err()
    );
}

#[test]
fn clean_seal_deadline_is_checked_at_dequeue_and_after_sql_before_commit() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let db = Database::open_in_memory().unwrap();
    let tx = committed(&db, "deadline", 1);
    let clock = Instant::now();
    let deadline = clock + Duration::from_secs(75);
    for (expire_at, checks) in [(0, 1), (1, 2)] {
        let seen = Arc::new(AtomicUsize::new(0));
        let mut permit = SealCommit::new(deadline);
        permit.clock = Some(Arc::new({
            let seen = seen.clone();
            move || {
                if seen.fetch_add(1, Ordering::Relaxed) >= expire_at {
                    deadline
                } else {
                    clock
                }
            }
        }));
        assert!(seal_with(&db, &tx, permit, true).is_err());
        assert_eq!(seen.load(Ordering::Relaxed), checks);
        let after = header(&db, "deadline");
        assert_eq!(
            (after.phase, after.revision),
            (RestartPhase::Committed, tx.revision)
        );
        assert!(after.authority.unwrap().seal_digest.is_none());
    }
}

#[test]
fn writer_barrier_busy_does_not_authorize_the_seal() {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::StorageConfig {
        db_path: dir.path().join("test.db"),
        ..Default::default()
    };
    let mut db = Database::open(&config).unwrap();
    let tx = committed(&db, "reader", 1);
    let writer = crate::Storage::open(config.clone()).unwrap();
    let handle = writer.handle();
    handle.barrier().unwrap();
    let read = db.conn.transaction().unwrap();
    let count = |conn: &Connection| {
        conn.query_row("SELECT count(*) FROM restart_transactions", [], |row| {
            row.get::<_, usize>(0)
        })
        .unwrap()
    };
    assert_eq!(count(&read), 1);
    let mut other = metadata("after-reader");
    other.purpose = RestartPurpose::CleanStop;
    other.storage_version = version();
    handle
        .mutate_restart(
            "after-reader".into(),
            None,
            RestartMutation::Create(Box::new(other)),
        )
        .unwrap();
    assert_eq!(
        count(&read),
        1,
        "reader pins the snapshot before the last WAL write"
    );
    let permit = authority();
    let write_seal = |commit| {
        handle.mutate_restart(
            "reader".into(),
            Some(tx.revision),
            RestartMutation::SealCleanStop {
                capture_digest: tx.manifest_digest.clone().unwrap(),
                commit,
            },
        )
    };
    assert!(
        matches!(handle.barrier_for_clean_stop(&permit), Err(StorageError::Io(ref message)) if message.contains("incomplete"))
    );
    assert!(write_seal(permit).is_err());
    read.rollback().unwrap();
    assert_eq!(header(&db, "reader").phase, RestartPhase::Committed);
    let permit = authority();
    handle.barrier_for_clean_stop(&permit).unwrap();
    assert!(
        write_seal(authority()).is_err(),
        "ACK cannot qualify another attempt"
    );
    handle.barrier_for_clean_stop(&permit).unwrap();
    assert_eq!(write_seal(permit).unwrap().phase, RestartPhase::Sealed);
    assert!(
        handle.barrier().is_err(),
        "sealed writer cannot write again"
    );
}

#[test]
fn clean_create_preserves_prior_retry_pending_without_recapturing_it() {
    let db = Database::open_in_memory().unwrap();
    seed(&db, "run");
    let old = create(&db);
    let old = step(
        &db,
        old,
        RestartMutation::BeginCapture(vec![expected("run")]),
    );
    let old = step(&db, old, RestartMutation::SaveComponent(component("run")));
    let old = step(&db, old, RestartMutation::Commit);
    let old = step(
        &db,
        old,
        RestartMutation::Arm {
            nonce_hash: "nonce".into(),
        },
    );
    let old = step(&db, old, adopt());
    assert_eq!(old.retry_pending(), 1);
    assert!(
        write(
            &db,
            "next",
            None,
            RestartMutation::Create(Box::new(metadata("next"))),
            false
        )
        .is_err()
    );
    let next = create_clean(&db, "next", 1);
    assert!(
        write(
            &db,
            "next",
            Some(next.revision),
            RestartMutation::BeginCleanCapture {
                expected: vec![expected("run")],
                inventory: Inventory {
                    members: vec!["run".into()],
                    ..inventory()
                },
            },
            false
        )
        .is_err()
    );
    assert_eq!(db.restart_transaction("restart").unwrap(), Some(old));
}

#[test]
fn ambiguous_clean_seals_are_quarantined_together() {
    let db = Database::open_in_memory().unwrap();
    let mut candidates = Vec::new();
    for id in ["one", "two"] {
        let t = committed(&db, id, 1);
        let sealed = seal_with(&db, &t, authority(), true).unwrap();
        candidates.push((id.into(), sealed.revision));
    }
    let step = |candidates| {
        crate::recovery::write(
            &db.conn,
            Write::AmbiguousCleanStopQuarantine {
                boot: boot(&db, "config", 2),
                candidates,
            },
        )
    };
    assert!(step(candidates[..1].to_vec()).is_err());
    crate::recovery::RESTART_WRITE_FAULT.with(|f| f.set(Some(false)));
    assert!(step(candidates.clone()).is_err());
    assert!(
        db.restart_headers()
            .unwrap()
            .iter()
            .all(|h| h.phase == RestartPhase::Sealed)
    );
    step(candidates).unwrap();
    assert!(
        db.restart_headers()
            .unwrap()
            .iter()
            .all(|h| h.phase == RestartPhase::Invalidated)
    );
}

#[test]
fn clean_inventory_excludes_entire_components_and_rejects_dangling_edges() {
    let db = Database::open_in_memory().unwrap();
    seed(&db, "healthy");
    let tx = create_clean(&db, "selection", 1);
    let excluded = ExcludedMember {
        run_id: "unsupported".into(),
        root_run_id: "unsupported".into(),
        thread_id: None,
        lane_id: None,
        component_id: "excluded".into(),
        reason: "unsupported".into(),
    };
    let mut inventory = Inventory {
        members: vec!["unsupported".into(), "healthy".into()],
        edges: vec![],
        excluded: vec![excluded],
    };
    for endpoint in ["unknown", "unsupported"] {
        inventory.edges = vec![RecoveryEdge {
            from: "healthy".into(),
            to: endpoint.into(),
            kind: "wait".into(),
        }];
        assert!(
            write(
                &db,
                "selection",
                Some(tx.revision),
                RestartMutation::BeginCleanCapture {
                    expected: vec![expected("healthy")],
                    inventory: inventory.clone(),
                },
                false
            )
            .is_err()
        );
    }
    inventory.edges.clear();
    let tx = apply(
        &db,
        &tx,
        RestartMutation::BeginCleanCapture {
            expected: vec![expected("healthy")],
            inventory,
        },
    );
    let tx = apply(
        &db,
        &tx,
        RestartMutation::SaveComponent(component("healthy")),
    );
    let tx = apply(&db, &tx, RestartMutation::Commit);
    assert_eq!(
        db.restart_excluded_run_ids().unwrap(),
        BTreeSet::from(["healthy".into(), "unsupported".into()])
    );
    db.conn
        .execute("UPDATE restart_excluded_members SET reason='changed'", [])
        .unwrap();
    assert!(seal_with(&db, &tx, authority(), true).is_err());
    assert_eq!(header(&db, "selection").phase, RestartPhase::Committed);
}
