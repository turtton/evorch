use super::*;
use crate::recovery::restart::clean_stop::{
    ColdBoot, ColdBootIdentity, ExcludedMember, Inventory, SealCommit, verify_seal,
};
use std::time::{Duration, Instant};
mod exclusion_report;
mod replay_revocation;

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
fn clean_seal_writer_arbitrates_deadline_abandon_and_lost_ack() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };
    for outcome in ["queued", "precommit", "post_cas", "abandoned", "lost_ack"] {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::StorageConfig {
            db_path: dir.path().join("test.db"),
            ..Default::default()
        };
        let db = Database::open(&config).unwrap();
        let tx = committed(&db, "deadline", 1);
        let now = Instant::now();
        let deadline = now + Duration::from_secs(75);
        let expired = Arc::new(AtomicBool::new(false));
        let samples = AtomicUsize::new(0);
        let mut permit = SealCommit::new(deadline);
        permit.clock = Some(Arc::new({
            let expired = expired.clone();
            move || {
                let before = samples.fetch_add(1, Ordering::Relaxed);
                if expired.load(Ordering::Acquire) || (outcome == "post_cas" && before == 2) {
                    deadline
                } else {
                    now
                }
            }
        }));
        let writer = crate::Storage::open(config).unwrap();
        let handle = writer.handle();
        let (queued, in_queue) = mpsc::channel();
        let (run, release_queue) = mpsc::channel();
        let (stage, stage_reached) = mpsc::channel();
        let (release_stage, proceed) = mpsc::channel();
        if outcome != "queued" {
            handle.pause_next_graph_write(stage, proceed).unwrap();
        }
        if outcome == "lost_ack" {
            handle.inject_restart_write_fault(true).unwrap();
        }
        handle.pause_writer_for_test(queued, release_queue).unwrap();
        in_queue.recv().unwrap();
        let (barrier, final_ack) = handle.enqueue_clean_seal_test(
            "deadline".into(),
            tx.revision,
            tx.manifest_digest.clone().unwrap(),
            permit.clone(),
        );
        if outcome == "queued" {
            expired.store(true, Ordering::Release);
        }
        run.send(()).unwrap();
        barrier.recv().unwrap().unwrap();
        if outcome != "queued" {
            assert!(!stage_reached.recv().unwrap(), "at pre-commit");
            if outcome == "precommit" {
                expired.store(true, Ordering::Release);
            } else if outcome == "abandoned" {
                assert!(permit.abandon());
            }
            release_stage.send(()).unwrap();
        }
        if outcome == "lost_ack" {
            assert!(
                stage_reached.recv().unwrap(),
                "after FULL commit, before ACK"
            );
            expired.store(true, Ordering::Release);
            assert!(!permit.abandon());
            release_stage.send(()).unwrap();
        }
        assert!(final_ack.recv().unwrap().is_err(), "{outcome}");
        let after = header(&db, "deadline");
        let readback = db.restart_transaction("deadline").unwrap().unwrap();
        assert_eq!(readback.manifest_digest, tx.manifest_digest);
        let authority = after.authority.unwrap();
        if outcome == "lost_ack" {
            assert!(permit.committed());
            assert_eq!(
                (after.phase, after.revision),
                (RestartPhase::Sealed, tx.revision + 1)
            );
            assert_eq!(authority.seal_revision, Some(after.revision));
            let verified = verify_seal(&db.conn, "deadline", &authority.db_identity).unwrap();
            assert_eq!(verified.revision, after.revision);
            assert_eq!(verified.digest, authority.seal_digest.unwrap());
        } else {
            assert!(!permit.committed());
            assert_eq!(
                (after.phase, after.revision),
                (RestartPhase::Committed, tx.revision)
            );
            assert!(authority.seal_digest.is_none());
        }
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
fn a_late_index_completion_does_not_disqualify_the_clean_stop_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::StorageConfig {
        db_path: dir.path().join("test.db"),
        ..Default::default()
    };
    let db = Database::open(&config).unwrap();
    let tx = committed(&db, "clean", 1);
    let writer = crate::Storage::open(config).unwrap();
    let handle = writer.handle();
    let write_seal = |commit| {
        handle.mutate_restart(
            "clean".into(),
            Some(tx.revision),
            RestartMutation::SealCleanStop {
                capture_digest: tx.manifest_digest.clone().unwrap(),
                commit,
            },
        )
    };

    let permit = authority();
    handle.barrier_for_clean_stop(&permit).unwrap();
    handle.flush_usage_now().unwrap();
    assert!(matches!(
        write_seal(permit),
        Err(StorageError::Serialization(reason)) if reason.contains("same-writer Barrier ACK")
    ));

    let permit = authority();
    handle.barrier_for_clean_stop(&permit).unwrap();
    // FIFO ordering puts the stopped index owner's still-in-flight completion
    // after the acknowledged Barrier and before the seal.
    handle.enqueue_index_completion_for_test();
    assert_eq!(write_seal(permit).unwrap().phase, RestartPhase::Sealed);
    assert_eq!(handle.barrier(), Err(StorageError::WriterClosed));
}

#[test]
fn clean_seal_truncates_wal_before_readback_and_vacuum_preview() {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::StorageConfig {
        db_path: dir.path().join("test.db"),
        ..Default::default()
    };
    let db = Database::open(&config).unwrap();
    let tx = committed(&db, "clean", 1);
    drop(db);

    let writer = crate::Storage::open(config.clone()).unwrap();
    let handle = writer.handle();
    // An idle read-only connection outlives the writer, so SQLite's implicit
    // last-connection cleanup cannot stand in for explicit truncation.
    let reader = Database::open_for_inspection(&config.db_path).unwrap();
    let permit = authority();
    handle.barrier_for_clean_stop(&permit).unwrap();
    let sealed = handle
        .mutate_restart(
            "clean".into(),
            Some(tx.revision),
            RestartMutation::SealCleanStop {
                capture_digest: tx.manifest_digest.unwrap(),
                commit: permit,
            },
        )
        .unwrap();
    assert_eq!(sealed.phase, RestartPhase::Sealed);
    assert!(
        handle.barrier().is_err(),
        "seal must end command processing"
    );
    assert_eq!(crate::db::file_sizes(&config.db_path).unwrap().wal, 0);
    assert_eq!(reader.restart_transaction("clean").unwrap(), Some(sealed));
    writer.close();
    drop(reader);

    let preview =
        crate::maintenance::vacuum_database(&config.db_path, &Default::default()).unwrap();
    assert!(preview.preview);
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
fn cold_seal_rejection_matches_candidate_exclusion_and_is_persisted() {
    let general = "cold boot has no inherited proof";
    let cases = [
        (
            "phase='preparing'",
            "clean stop seal not established (phase=preparing)",
        ),
        (
            "phase='capturing'",
            "clean stop seal not established (phase=capturing)",
        ),
        (
            "phase='committed'",
            "clean stop seal not established (phase=committed)",
        ),
        (
            "format_version=format_version-1",
            "clean stop seal format_version mismatch",
        ),
        (
            "db_identity='other-db'",
            "clean stop seal db_identity mismatch",
        ),
        (
            "config_identity='other-config'",
            "clean stop seal config_identity mismatch",
        ),
        (
            "handoff_version=handoff_version-1",
            "clean stop seal handoff_version mismatch",
        ),
        (
            "snapshot_version=snapshot_version-1",
            "clean stop seal snapshot_version mismatch",
        ),
        (
            "storage_version=storage_version-1",
            "clean stop seal storage_version mismatch",
        ),
        (
            "seal_revision=revision-1",
            "clean stop seal seal_revision mismatch",
        ),
        ("seal_digest=NULL", "clean stop seal seal_digest missing"),
        ("adopted_epoch=17", "clean stop seal already consumed"),
        (
            "adopted_build='other-build'",
            "clean stop seal already consumed",
        ),
        (
            "ticket_nonce_hash='other-nonce'",
            "clean stop seal already consumed",
        ),
        (
            "metadata_json='not JSON'",
            "clean stop seal could not be verified",
        ),
        ("storage_version=NULL", general),
        ("db_identity=x'FF'", general),
        ("phase='adopted'", general),
        ("phase='invalidated'", general),
        ("purpose='planned_exec'", general),
    ];
    for (change, expected) in cases {
        let db = Database::open_in_memory().unwrap();
        let (good, bad) = two_clean_seals(&db);
        db.conn
            .execute(
                &format!("UPDATE restart_transactions SET {change} WHERE restart_id='bad'"),
                [],
            )
            .unwrap();
        let boot = boot(&db, "config", 2);
        let candidates = db.clean_stop_seals(&boot).unwrap();
        assert_eq!(
            candidates.iter().map(|seal| seal.id()).collect::<Vec<_>>(),
            ["good"],
            "{change}"
        );
        let (id, revision) = db
            .cold_restart_candidates()
            .unwrap()
            .into_iter()
            .find(|(id, _)| id == "bad")
            .unwrap();
        assert_eq!(revision, bad.revision);
        let rejection = db
            .cold_seal_rejection(&id, revision, boot.identity())
            .unwrap();
        if change == "metadata_json='not JSON'" {
            // A payload the diagnostic cannot read does not block another seal's adoption.
            assert_eq!(
                adopt_good_seal(&db, &good).unwrap().phase,
                RestartPhase::Adopted
            );
        }
        crate::recovery::write(
            &db.conn,
            Write::RestartColdQuarantine {
                id,
                expected_revision: revision,
                rejection,
            },
        )
        .unwrap();
        let (phase, reason): (String, String) = db
            .conn
            .query_row(
                "SELECT phase,failure_reason FROM restart_transactions WHERE restart_id='bad'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            reason.split(": sealed=").next().unwrap(),
            expected,
            "{change}"
        );
        assert_eq!(
            phase,
            if change == "phase='preparing'" {
                "aborted"
            } else {
                "invalidated"
            }
        );
        assert!(
            db.restart_transaction("good")
                .unwrap()
                .unwrap()
                .failure_reason
                .is_none(),
            "{change}"
        );
    }
}

#[test]
fn ambiguous_cold_seal_set_records_reason_for_each_genuine_seal() {
    let db = Database::open_in_memory().unwrap();
    two_clean_seals(&db);
    let boot = boot(&db, "config", 2);
    let candidates: Vec<_> = db
        .clean_stop_seals(&boot)
        .unwrap()
        .into_iter()
        .map(|seal| (seal.id().to_owned(), seal.revision()))
        .collect();
    assert_eq!(
        candidates
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["bad", "good"]
    );
    for (id, _) in &candidates {
        assert!(
            db.restart_transaction(id)
                .unwrap()
                .unwrap()
                .failure_reason
                .is_none()
        );
    }
    crate::recovery::write(
        &db.conn,
        Write::AmbiguousCleanStopQuarantine {
            boot,
            candidates: candidates.clone(),
        },
    )
    .unwrap();
    for (id, revision) in candidates {
        let tx = db.restart_transaction(&id).unwrap().unwrap();
        assert_eq!(
            (tx.phase, tx.revision),
            (RestartPhase::Invalidated, revision + 1)
        );
        assert_eq!(
            tx.failure_reason.as_deref(),
            Some("clean stop seal multiple eligible seals")
        );
    }
}

#[test]
fn stale_cold_seal_rejection_cannot_modify_the_new_revision() {
    let db = Database::open_in_memory().unwrap();
    let tx = seal_with(&db, &committed(&db, "seal", 1), authority(), true).unwrap();
    let boot = boot(&db, "other-config", 2);
    let rejection = db
        .cold_seal_rejection("seal", tx.revision, boot.identity())
        .unwrap();
    assert!(rejection.is_some());
    db.conn
        .execute(
            "UPDATE restart_transactions SET revision=revision+1 WHERE restart_id='seal'",
            [],
        )
        .unwrap();
    let before = db.restart_transaction("seal").unwrap().unwrap();
    assert!(
        crate::recovery::write(
            &db.conn,
            Write::RestartColdQuarantine {
                id: "seal".into(),
                expected_revision: tx.revision,
                rejection,
            },
        )
        .is_err()
    );
    assert_eq!(db.restart_transaction("seal").unwrap().unwrap(), before);
}

#[test]
fn corrupted_seal_does_not_count_as_an_ambiguous_candidate() {
    for (case, sql) in [
        (
            "digest mismatch",
            "UPDATE restart_transactions SET seal_digest='corrupt' WHERE restart_id='bad'",
        ),
        (
            "negative member count",
            "UPDATE recovery_manifests SET member_count=-1 WHERE manifest_id='component/bad-run'",
        ),
        (
            "incorrect column type",
            "UPDATE recovery_manifests SET member_count=x'FF' WHERE manifest_id='component/bad-run'",
        ),
        (
            "invalid UTF-8",
            "UPDATE restart_transactions SET metadata_json=CAST(x'FF' AS TEXT) WHERE restart_id='bad'",
        ),
        (
            "invalid JSON",
            "UPDATE restart_transactions SET metadata_json='{' WHERE restart_id='bad'",
        ),
        (
            "missing manifest",
            "UPDATE restart_components SET manifest_id='missing' WHERE restart_id='bad'",
        ),
        (
            "negative revision",
            "UPDATE restart_transactions SET revision=-1,seal_revision=-1 WHERE restart_id='bad'",
        ),
    ] {
        let db = Database::open_in_memory().unwrap();
        let (good, bad) = two_clean_seals(&db);
        if case == "negative revision" {
            // Fault injection only: normal writes cannot violate the revision CHECK.
            db.conn
                .pragma_update(None, "ignore_check_constraints", true)
                .unwrap();
        }
        assert_eq!(db.conn.execute(sql, []).unwrap(), 1, "{case}");
        if case == "negative revision" {
            db.conn
                .pragma_update(None, "ignore_check_constraints", false)
                .unwrap();
        }
        assert!(
            crate::recovery::write(
                &db.conn,
                Write::AmbiguousCleanStopQuarantine {
                    boot: boot(&db, "config", 2),
                    candidates: vec![("bad".into(), bad.revision), ("good".into(), good.revision)],
                }
            )
            .is_err(),
            "{case}: must not quarantine as an ambiguous pair"
        );
        let adopted = adopt_good_seal(&db, &good).unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(adopted.phase, RestartPhase::Adopted, "{case}");
        assert!(
            db.conn
                .query_row(
                    "SELECT phase='sealed' AND adopted_epoch IS NULL FROM restart_transactions WHERE restart_id='bad'",
                    [],
                    |row| row.get::<_, bool>(0)
                )
                .unwrap(),
            "{case}: the scan must not consume or rewrite the damaged row"
        );
    }
}

#[test]
fn sqlite_execution_error_prevents_adoption_of_another_clean_seal() {
    let db = Database::open_in_memory().unwrap();
    let (good, _) = two_clean_seals(&db);
    db.conn
        .execute(
            "ALTER TABLE recovery_manifests RENAME TO unavailable_manifests",
            [],
        )
        .unwrap();
    assert!(matches!(
        adopt_good_seal(&db, &good),
        Err(StorageError::Sqlite(rusqlite::Error::SqliteFailure(..)))
    ));
    assert_eq!(header(&db, "good").phase, RestartPhase::Sealed);
}

fn two_clean_seals(db: &Database) -> (RestartTransaction, RestartTransaction) {
    let good = seal_with(db, &committed(db, "good", 1), authority(), true).unwrap();
    seed(db, "bad-run");
    let bad = apply(
        db,
        &create_clean(db, "bad", 1),
        RestartMutation::BeginCleanCapture {
            expected: vec![expected("bad-run")],
            inventory: Inventory {
                members: vec!["bad-run".into()],
                ..inventory()
            },
        },
    );
    let bad = apply(
        db,
        &bad,
        RestartMutation::SaveComponent(component("bad-run")),
    );
    let bad = apply(db, &bad, RestartMutation::Commit);
    (good, seal_with(db, &bad, authority(), true).unwrap())
}

fn adopt_good_seal(
    db: &Database,
    good: &RestartTransaction,
) -> Result<RestartTransaction, StorageError> {
    let authority = format::restart_header(&db.conn, "good")?
        .unwrap()
        .authority
        .unwrap();
    write(
        db,
        "good",
        Some(good.revision),
        RestartMutation::AdoptCleanStop {
            seal_digest: authority.seal_digest.unwrap(),
            boot: boot(db, "config", 2),
        },
        false,
    )
}

#[test]
fn cold_tool_boundary_requires_its_adopted_seal_and_consumes_once_without_planned_ready() {
    let db = Database::open_in_memory().unwrap();
    let id = "cold-boundary";
    let run = "run";
    let incarnation = "old";
    seed(&db, run);
    let tx = apply(
        &db,
        &create_clean(&db, id, 1),
        RestartMutation::BeginCleanCapture {
            expected: vec![expected(run)],
            inventory: Inventory {
                members: vec![run.into()],
                ..inventory()
            },
        },
    );
    let old_catalog = vec![json!({"name":"read","schema":1}), json!({"name":"shell"})];
    let mut new_catalog = old_catalog.clone();
    new_catalog[0]["schema"] = json!(2);
    let snapshot = |catalog: Vec<serde_json::Value>| tools::ToolSnapshot {
        effective: catalog.clone(),
        builtins: catalog,
        stable_context: "unchanged".into(),
    };
    let old = snapshot(old_catalog);
    let tx = apply(
        &db,
        &tx,
        RestartMutation::CaptureTools {
            run_id: run.into(),
            incarnation: incarnation.into(),
            snapshot: old.clone(),
        },
    );
    let tx = apply(&db, &tx, RestartMutation::SaveComponent(component(run)));
    let tx = apply(&db, &tx, RestartMutation::Commit);
    let sealed = seal_with(&db, &tx, authority(), true).unwrap();
    let digest = header(&db, id).authority.unwrap().seal_digest.unwrap();
    let successor = boot(&db, "config", 2);
    let consume = |boot, seal_digest, incarnation: &str| RestartMutation::ConsumeColdTools {
        run_id: run.into(),
        incarnation: incarnation.into(),
        boot,
        seal_revision: sealed.revision,
        seal_digest,
    };
    assert!(
        write(
            &db,
            id,
            Some(sealed.revision),
            consume(successor.clone(), digest.clone(), incarnation),
            false
        )
        .is_err()
    );
    let tx = apply(
        &db,
        &sealed,
        RestartMutation::AdoptCleanStop {
            seal_digest: digest.clone(),
            boot: successor.clone(),
        },
    );
    let evidence = tools::RestartToolsEvidence::compare(
        run.into(),
        incarnation.into(),
        tx.metadata.old_build.clone(),
        tx.adopted_build.clone().unwrap(),
        old,
        snapshot(new_catalog),
    )
    .unwrap();
    let tx = apply(&db, &tx, RestartMutation::Tools(Box::new(evidence)));
    for wrong in [
        RestartMutation::ConsumeTools {
            run_id: run.into(),
            incarnation: incarnation.into(),
        },
        consume(boot(&db, "config", 3), digest.clone(), incarnation),
        consume(successor.clone(), "other seal".into(), incarnation),
        consume(successor.clone(), digest.clone(), "other incarnation"),
    ] {
        assert!(write(&db, id, Some(tx.revision), wrong, false).is_err());
    }
    assert!(
        !db.restart_tools_evidence(id, run, incarnation)
            .unwrap()
            .unwrap()
            .1
    );
    let tx = apply(
        &db,
        &tx,
        consume(successor.clone(), digest.clone(), incarnation),
    );
    assert_eq!(tx.ready_at_ms, None);
    assert!(
        db.restart_tools_evidence(id, run, incarnation)
            .unwrap()
            .unwrap()
            .1
    );
    assert!(
        write(
            &db,
            id,
            Some(tx.revision),
            consume(successor, digest, incarnation),
            false
        )
        .is_err()
    );
}

#[test]
fn clean_seal_requires_and_binds_old_provider_tools() {
    for damage in ["missing", "before_seal", "after_seal"] {
        let db = Database::open_in_memory().unwrap();
        seed(&db, "provider-run");
        db.conn.execute(
            "UPDATE resume_intents SET payload=json_set(payload,'$.provider_input',json('{}')) WHERE run_id='provider-run'",
            [],
        ).unwrap();
        let intent_revision = db
            .conn
            .query_row(
                "SELECT revision FROM resume_intents WHERE run_id='provider-run'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let tx = create_clean(&db, "capture-with-tools", 1);
        let tx = apply(
            &db,
            &tx,
            RestartMutation::BeginCleanCapture {
                expected: vec![RestartExpectedMember {
                    intent_revision,
                    ..expected("provider-run")
                }],
                inventory: Inventory {
                    members: vec!["provider-run".into()],
                    ..inventory()
                },
            },
        );
        let mut manifest = component("provider-run");
        manifest.members[0].intent_revision = intent_revision;
        let tx = apply(&db, &tx, RestartMutation::SaveComponent(manifest));
        let tx = if damage != "missing" {
            apply(
                &db,
                &tx,
                RestartMutation::CaptureTools {
                    run_id: "provider-run".into(),
                    incarnation: "old".into(),
                    snapshot: tools::ToolSnapshot {
                        effective: vec![json!({"name":"fixture-tool"})],
                        builtins: metadata("capture-with-tools")
                            .old_builtin_tool_names
                            .iter()
                            .map(|name| json!({"name":name}))
                            .collect(),
                        stable_context: "source context".into(),
                    },
                },
            )
        } else {
            tx
        };
        let change_tools = || {
            db.conn.execute(
                "UPDATE restart_run_tools SET old_snapshot_json=json_set(old_snapshot_json,'$.stable_context','changed')",
                [],
            ).unwrap();
        };
        let tx = apply(&db, &tx, RestartMutation::Commit);
        if damage == "before_seal" {
            change_tools();
        }
        let sealed = seal_with(&db, &tx, authority(), true);
        if damage != "after_seal" {
            assert!(sealed.is_err());
            assert_eq!(
                header(&db, "capture-with-tools").phase,
                RestartPhase::Committed
            );
            continue;
        }
        let sealed = sealed.unwrap();
        let seal_digest = header(&db, "capture-with-tools")
            .authority
            .unwrap()
            .seal_digest
            .unwrap();
        change_tools();
        assert!(
            write(
                &db,
                "capture-with-tools",
                Some(sealed.revision),
                RestartMutation::AdoptCleanStop {
                    seal_digest,
                    boot: boot(&db, "config", 2),
                },
                false
            )
            .is_err()
        );
        assert_eq!(
            header(&db, "capture-with-tools").phase,
            RestartPhase::Sealed
        );
    }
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

#[test]
fn exclusion_diagnostics_use_only_the_selected_or_unique_unprocessed_cut() {
    let db = Database::open_in_memory().unwrap();
    let mut snapshot = crate::repo::run_messages::fixtures::record("child");
    snapshot.parent_run_id = Some("parent".into());
    snapshot.terminal_phase = "Checkpoint".into();
    crate::repo::run_messages::fixtures::insert(&db.conn, &snapshot, 17);
    seed(&db, "child");

    let capture = |id, reason: &str| {
        let tx = create_clean(&db, id, 1);
        let tx = apply(
            &db,
            &tx,
            RestartMutation::BeginCleanCapture {
                expected: vec![],
                inventory: Inventory {
                    members: vec!["root".into(), "child".into()],
                    edges: vec![RecoveryEdge {
                        from: "root".into(),
                        to: "child".into(),
                        kind: "parent".into(),
                    }],
                    excluded: ["root", "child"]
                        .into_iter()
                        .map(|id| ExcludedMember {
                            run_id: id.into(),
                            root_run_id: "root".into(),
                            thread_id: None,
                            lane_id: None,
                            component_id: "excluded".into(),
                            reason: reason.into(),
                        })
                        .collect(),
                },
            },
        );
        apply(&db, &tx, RestartMutation::Commit)
    };
    let old = capture("already-processed", "old reason");
    apply(&db, &old, RestartMutation::QuarantineCold);
    let current = capture("actual-cut", "current reason");
    let boot = boot(&db, "config", 2);
    let one = db.cold_excluded_children(&boot, None).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].snapshot.parent, "parent");
    assert_eq!(one[0].snapshot.snapshot_revision, 17);
    assert_eq!(one[0].member.root_run_id, "root");
    assert_eq!(one[0].member.reason, "current reason");
    assert_eq!(one[0].incarnation, "old");
    seal_with(&db, &current, authority(), true).unwrap();
    let selected = db.read_clean_stop_seal("actual-cut", version()).unwrap();
    let competing = capture("other-unprocessed-cut", "ambiguous reason");
    assert!(db.cold_excluded_children(&boot, None).unwrap().is_empty());
    let selected_only = db.cold_excluded_children(&boot, Some(&selected)).unwrap();
    assert_eq!(selected_only.len(), 1);
    assert_eq!(selected_only[0].member.reason, "current reason");
    apply(&db, &competing, RestartMutation::QuarantineCold);
    // An inconsistent exclusion does not masquerade as an old valid cut. The
    // diagnostic read cannot change either restart's phase or revision.
    db.conn.execute("UPDATE restart_excluded_members SET reason='corrupt' WHERE restart_id='actual-cut' AND run_id='child'", []).unwrap();
    let before = db.restart_headers().unwrap();
    assert!(db.cold_excluded_children(&boot, None).is_err());
    assert!(db.cold_excluded_children(&boot, Some(&selected)).is_err());
    assert_eq!(db.restart_headers().unwrap(), before);
}
