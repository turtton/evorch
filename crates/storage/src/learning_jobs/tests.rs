use super::*;
mod attempts;
mod cold_scan;
mod files;
mod operations;
use crate::{Database, Storage, StorageConfig};
use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(86_400);

fn origin(kind: LearningOriginKind, instance: &str) -> LearningOrigin {
    LearningOrigin {
        kind,
        instance: instance.into(),
        pid: 4242,
        start_ticks: Some(77),
        boot_id: Some("boot".into()),
        pid_ns: Some("pid:[1]".into()),
        config_identity: (kind == LearningOriginKind::Core).then(|| "cfg".into()),
    }
}

fn job(task: &str, root: &str, goal: bool, owner: &LearningOrigin) -> NewLearningJob {
    NewLearningJob {
        task_id: task.into(),
        roots: vec![root.into()],
        goal,
        boundary: false,
        daily_limit: 10,
        origin: owner.clone(),
        project: "project".into(),
        source_run_id: root.into(),
        prompt: format!("prompt for {task}"),
        evidence_json: format!("{{\"task\":\"{task}\"}}"),
        progress: Vec::new(),
    }
}

fn open(dir: &tempfile::TempDir, name: &str) -> (Storage, StorageConfig) {
    let config = StorageConfig {
        db_path: dir.path().join(name),
        ..Default::default()
    };
    (Storage::open(config.clone()).unwrap(), config)
}

fn day(n: u32) -> SystemTime {
    SystemTime::UNIX_EPOCH + DAY * n + Duration::from_secs(60)
}

#[test]
fn admission_stores_claim_roots_job_and_evidence_together_and_spends_the_quota_once() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "admit.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Core, "a");
    let mut first = job("t1", "run-1", false, &owner);
    first.daily_limit = 1;
    assert_eq!(
        writer.admit_learning_job(first.clone(), day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    let db = Database::open(&config).unwrap();
    let stored = db.learning_job("t1").unwrap().unwrap();
    assert_eq!(stored.state, LearningJobState::Pending);
    assert_eq!(stored.origin, owner);
    assert_eq!(
        stored.admitted_at_ns,
        crate::system_time_to_ns(day(5)).unwrap()
    );
    let evidence = db.learning_job_evidence("t1").unwrap().unwrap();
    assert_eq!(evidence.prompt, first.prompt);
    assert_eq!(evidence.evidence_json, first.evidence_json);
    let claimed: u32 = db
        .conn
        .query_row(
            "SELECT count(*) FROM learning_claims WHERE utc_day=5",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(claimed, 1);

    // A repeat of the task or of its root, and a spent quota, admit nothing.
    assert_eq!(
        writer.admit_learning_job(first, day(5)).unwrap(),
        LearningAdmission::Duplicate
    );
    let mut same_root = job("t2", "run-1", false, &owner);
    same_root.daily_limit = 1;
    assert_eq!(
        writer.admit_learning_job(same_root, day(5)).unwrap(),
        LearningAdmission::Duplicate
    );
    let mut over = job("t3", "run-3", false, &owner);
    over.daily_limit = 1;
    assert_eq!(
        writer.admit_learning_job(over.clone(), day(5)).unwrap(),
        LearningAdmission::QuotaExhausted
    );
    assert!(db.learning_job("t3").unwrap().is_none());
    // The quota is per UTC day, and the refused attempt kept no claim.
    assert_eq!(
        writer.admit_learning_job(over, day(6)).unwrap(),
        LearningAdmission::Admitted
    );
    // Starting and finishing never spend another slot.
    assert!(start_learning_job(&writer, &config, "t1", "a", day(5)).unwrap());
    assert!(finish_learning_job(&writer, &config, "t1", "a", true, day(5)).unwrap());
    let claimed: u32 = db
        .conn
        .query_row(
            "SELECT count(*) FROM learning_claims WHERE utc_day=5",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(claimed, 1);
}

#[test]
fn a_failure_while_storing_the_job_leaves_no_claim_behind() {
    let db = Database::open_in_memory().unwrap();
    db.conn
        .execute_batch(
            "CREATE TRIGGER refuse_evidence BEFORE INSERT ON learning_job_evidence
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
    let owner = origin(LearningOriginKind::Gui, "g");
    let result = write(
        &db.conn,
        Write::Admit(Box::new(job("t1", "run-1", false, &owner)), 5, None),
    );
    assert!(result.is_err());
    for table in ["learning_claims", "learning_claim_roots", "learning_jobs"] {
        let rows: u32 = db
            .conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "{table} must roll back with the admission");
    }
}

#[test]
fn a_job_starts_once_for_its_owner_and_ending_it_deletes_the_evidence_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "cas.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Core, "a");
    writer
        .admit_learning_job(job("t1", "run-1", false, &owner), day(1))
        .unwrap();
    assert!(!start_learning_job(&writer, &config, "t1", "stranger", day(1)).unwrap());
    assert!(!finish_learning_job(&writer, &config, "t1", "a", true, day(1)).unwrap());
    assert!(start_learning_job(&writer, &config, "t1", "a", day(1)).unwrap());
    assert!(!start_learning_job(&writer, &config, "t1", "a", day(1)).unwrap());
    let db = Database::open(&config).unwrap();
    assert!(db.learning_job_evidence("t1").unwrap().is_some());
    assert!(!finish_learning_job(&writer, &config, "t1", "stranger", true, day(1)).unwrap());
    assert!(finish_learning_job(&writer, &config, "t1", "a", false, day(2)).unwrap());
    let ended = db.learning_job("t1").unwrap().unwrap();
    assert_eq!(ended.state, LearningJobState::Failed);
    assert_eq!(
        ended.finished_at_ns,
        Some(crate::system_time_to_ns(day(2)).unwrap())
    );
    assert!(db.learning_job_evidence("t1").unwrap().is_none());
    // An ended job is never started or ended again.
    assert!(!start_learning_job(&writer, &config, "t1", "a", day(2)).unwrap());
    assert!(!abandon_learning_job(&writer, &config, "t1", "a", "late", day(2)).unwrap());
    assert!(
        db.conn
            .execute(
                "UPDATE learning_jobs SET state='Pending' WHERE task_id='t1'",
                []
            )
            .is_err(),
        "the schema itself refuses to move an ended job"
    );
}

#[test]
fn evidence_cannot_change_or_disappear_while_its_job_is_live() {
    let db = Database::open_in_memory().unwrap();
    let owner = origin(LearningOriginKind::Core, "a");
    write(
        &db.conn,
        Write::Admit(Box::new(job("t1", "run-1", false, &owner)), 5, None),
    )
    .unwrap();
    assert!(
        db.conn
            .execute("UPDATE learning_job_evidence SET prompt='changed'", [])
            .is_err()
    );
    assert!(
        db.conn
            .execute("DELETE FROM learning_job_evidence", [])
            .is_err()
    );
    write(
        &db.conn,
        Write::Attempt(
            Box::new(LearningAttemptWrite {
                key: db.learning_job("t1").unwrap().unwrap().key(),
                change: LearningAttemptChange::Start,
            }),
            6,
        ),
    )
    .unwrap();
    assert!(
        db.conn
            .execute("DELETE FROM learning_job_evidence", [])
            .is_err()
    );
    assert!(
        db.conn
            .execute(
                "UPDATE learning_jobs SET origin_instance='b' WHERE task_id='t1'",
                []
            )
            .is_err(),
        "a started job keeps its origin"
    );
    assert!(db.learning_job_evidence("t1").unwrap().is_some());
}

#[test]
fn tampered_evidence_is_reported_instead_of_being_replayed() {
    let db = Database::open_in_memory().unwrap();
    let owner = origin(LearningOriginKind::Core, "a");
    write(
        &db.conn,
        Write::Admit(Box::new(job("t1", "run-1", false, &owner)), 5, None),
    )
    .unwrap();
    db.conn
        .execute_batch(
            "DROP TRIGGER learning_job_evidence_immutable;
             UPDATE learning_job_evidence SET evidence_json='{\"forged\":true}';",
        )
        .unwrap();
    assert!(db.learning_job_evidence("t1").is_err());
}

#[test]
fn abandoning_ends_only_the_job_of_the_named_instance_and_removes_its_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "abandon.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Gui, "g");
    for (task, root) in [("pending", "run-1"), ("started", "run-2")] {
        writer
            .admit_learning_job(job(task, root, false, &owner), day(1))
            .unwrap();
    }
    start_learning_job(&writer, &config, "started", "g", day(1)).unwrap();
    for task in ["pending", "started"] {
        assert!(!abandon_learning_job(&writer, &config, task, "other", "dead", day(2)).unwrap());
        assert!(abandon_learning_job(&writer, &config, task, "g", "origin died", day(2)).unwrap());
    }
    let db = Database::open(&config).unwrap();
    for task in ["pending", "started"] {
        let job = db.learning_job(task).unwrap().unwrap();
        assert_eq!(job.state, LearningJobState::Abandoned);
        assert_eq!(job.reason.as_deref(), Some("origin_died"));
        assert!(db.learning_job_evidence(task).unwrap().is_none());
    }
    assert!(
        db.learning_jobs(&[LearningJobState::Pending, LearningJobState::Started])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn only_one_of_several_racing_cores_adopts_a_pending_job() {
    let dir = tempfile::tempdir().unwrap();
    let (first, config) = open(&dir, "adopt.db");
    let dead = origin(LearningOriginKind::Core, "dead");
    first
        .handle()
        .admit_learning_job(job("t1", "run-1", false, &dead), day(1))
        .unwrap();
    let revision = Database::open(&config)
        .unwrap()
        .learning_job("t1")
        .unwrap()
        .unwrap()
        .revision;
    let stores: Vec<_> = (0..4)
        .map(|_| Storage::open(config.clone()).unwrap())
        .collect();
    let barrier = Arc::new(Barrier::new(stores.len()));
    let winners: Vec<usize> = std::thread::scope(|scope| {
        let joins: Vec<_> = stores
            .iter()
            .enumerate()
            .map(|(index, store)| {
                let writer = store.handle();
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let to = origin(LearningOriginKind::Core, &format!("successor-{index}"));
                    writer
                        .adopt_learning_job("t1", "dead", revision, to)
                        .unwrap()
                        .then_some(index)
                })
            })
            .collect();
        joins
            .into_iter()
            .filter_map(|j| j.join().unwrap())
            .collect()
    });
    assert_eq!(winners.len(), 1);
    let adopted = Database::open(&config)
        .unwrap()
        .learning_job("t1")
        .unwrap()
        .unwrap();
    assert_eq!(adopted.origin.instance, format!("successor-{}", winners[0]));
    assert_eq!(adopted.state, LearningJobState::Pending);
}

#[test]
fn a_gui_job_or_a_started_job_cannot_be_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "no-adopt.db");
    let writer = storage.handle();
    let gui = origin(LearningOriginKind::Gui, "g");
    let core = origin(LearningOriginKind::Core, "c");
    writer
        .admit_learning_job(job("gui", "run-1", false, &gui), day(1))
        .unwrap();
    writer
        .admit_learning_job(job("core", "run-2", false, &core), day(1))
        .unwrap();
    start_learning_job(&writer, &config, "core", "c", day(1)).unwrap();
    let db = Database::open(&config).unwrap();
    for (task, from) in [("gui", "g"), ("core", "c")] {
        let revision = db.learning_job(task).unwrap().unwrap().revision;
        let to = origin(LearningOriginKind::Core, "thief");
        assert!(!writer.adopt_learning_job(task, from, revision, to).unwrap());
    }
}

#[test]
fn concurrent_writers_admit_one_job_per_task() {
    let dir = tempfile::tempdir().unwrap();
    let (first, config) = open(&dir, "race.db");
    let stores: Vec<_> = std::iter::once(first)
        .chain((0..3).map(|_| Storage::open(config.clone()).unwrap()))
        .collect();
    let barrier = Arc::new(Barrier::new(stores.len()));
    let admitted: usize = std::thread::scope(|scope| {
        let joins: Vec<_> = stores
            .iter()
            .enumerate()
            .map(|(index, store)| {
                let writer = store.handle();
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    let owner = origin(LearningOriginKind::Core, &format!("p{index}"));
                    usize::from(
                        writer
                            .admit_learning_job(job("same", "run-1", false, &owner), day(1))
                            .unwrap()
                            == LearningAdmission::Admitted,
                    )
                })
            })
            .collect();
        joins.into_iter().map(|j| j.join().unwrap()).sum()
    });
    assert_eq!(admitted, 1);
    let jobs = Database::open(&config)
        .unwrap()
        .learning_jobs(&LearningJobState::ALL)
        .unwrap();
    assert_eq!(jobs.len(), 1);
}

// Test adapters retain the old queue tests' owner checks while all writes now use CAS keys.
fn start_learning_job(
    writer: &crate::StorageHandle,
    config: &StorageConfig,
    task: &str,
    owner: &str,
    at: SystemTime,
) -> Result<bool, StorageError> {
    let mut key = Database::open(config)?.learning_job(task)?.unwrap().key();
    key.owner = owner.into();
    writer.write_learning_attempt(
        LearningAttemptWrite {
            key,
            change: LearningAttemptChange::Start,
        },
        at,
    )
}
fn finish_learning_job(
    writer: &crate::StorageHandle,
    config: &StorageConfig,
    task: &str,
    owner: &str,
    ok: bool,
    at: SystemTime,
) -> Result<bool, StorageError> {
    let db = Database::open(config)?;
    let mut key = db.learning_job(task)?.unwrap().key();
    key.owner = owner.into();
    if key.state != LearningJobState::Started || !ok {
        return writer.write_learning_attempt(
            LearningAttemptWrite {
                key,
                change: LearningAttemptChange::Fail(LearningEndReason::PipelineFailed),
            },
            at,
        );
    }
    if !writer.write_learning_attempt(
        LearningAttemptWrite {
            key,
            change: LearningAttemptChange::BindRun {
                run: "extraction".into(),
                review: false,
            },
        },
        at,
    )? {
        return Ok(false);
    }
    let key = db.learning_job(task)?.unwrap().key();
    writer.write_learning_attempt(
        LearningAttemptWrite {
            key,
            change: LearningAttemptChange::ExtractionReady(vec![]),
        },
        at,
    )?;
    let key = db.learning_job(task)?.unwrap().key();
    writer.write_learning_attempt(
        LearningAttemptWrite {
            key,
            change: LearningAttemptChange::Publish,
        },
        at,
    )
}
fn abandon_learning_job(
    writer: &crate::StorageHandle,
    config: &StorageConfig,
    task: &str,
    owner: &str,
    _reason: &str,
    at: SystemTime,
) -> Result<bool, StorageError> {
    let mut key = Database::open(config)?.learning_job(task)?.unwrap().key();
    key.owner = owner.into();
    writer.write_learning_attempt(
        LearningAttemptWrite {
            key,
            change: LearningAttemptChange::Abandon(LearningEndReason::OriginDied),
        },
        at,
    )
}

fn boundary_job(task: &str, root: &str, owner: &LearningOrigin) -> NewLearningJob {
    let mut job = job(task, root, false, owner);
    job.boundary = true;
    job
}

#[test]
fn a_boundary_claims_no_root_but_spends_the_shared_quota() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, _config) = open(&dir, "boundary-claims.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Core, "a");
    // Given: boundary passes over two roots, a goal and a done after them (the goal and
    // the done exclude each other on one root, as before, so they use different ones)
    for (task, expected) in [
        ("b1", LearningAdmission::Admitted),
        ("b2", LearningAdmission::Admitted),
        ("b1", LearningAdmission::Duplicate),
    ] {
        let mut pass = boundary_job(task, "run-1", &owner);
        pass.daily_limit = 6;
        assert_eq!(writer.admit_learning_job(pass, day(5)).unwrap(), expected);
    }
    let mut other_root = boundary_job("b4", "run-3", &owner);
    other_root.daily_limit = 6;
    assert_eq!(
        writer.admit_learning_job(other_root, day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    // Then: neither is blocked by the boundary claims of their root
    let mut goal = job("g1", "run-1", true, &owner);
    goal.daily_limit = 6;
    assert_eq!(
        writer.admit_learning_job(goal, day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    let mut done = job("d1", "run-3", false, &owner);
    done.daily_limit = 6;
    assert_eq!(
        writer.admit_learning_job(done, day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    // And: the quota is shared, so a boundary can use the last slot of the day
    let mut last = boundary_job("b3", "run-2", &owner);
    last.daily_limit = 6;
    assert_eq!(
        writer.admit_learning_job(last, day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    let mut late_goal = job("g2", "run-9", true, &owner);
    late_goal.daily_limit = 6;
    assert_eq!(
        writer.admit_learning_job(late_goal, day(5)).unwrap(),
        LearningAdmission::QuotaExhausted
    );
}

#[test]
fn admission_stores_progress_with_the_job_and_a_stale_cas_stores_nothing() {
    use crate::learning_progress::{ProgressRun, ProgressWrite};
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "admit-progress.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Core, "a");
    let progress = |expected| ProgressWrite {
        root: "run-1".into(),
        expected_revision: expected,
        runs: vec![ProgressRun {
            run_id: "run-1".into(),
            snapshot_revision: 1,
            hashes: vec![[7; 32]],
            accepted: vec![true],
        }],
    };
    let mut first = boundary_job("b1", "run-1", &owner);
    first.progress = vec![progress(Some(None))];
    assert_eq!(
        writer.admit_learning_job(first, day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    let db = Database::open(&config).unwrap();
    assert!(db.learning_progress_exists("run-1").unwrap());

    // A writer that read no progress cannot admit over the first one's.
    let mut stale = boundary_job("b2", "run-1", &owner);
    stale.progress = vec![progress(Some(None))];
    assert_eq!(
        writer.admit_learning_job(stale, day(5)).unwrap(),
        LearningAdmission::ProgressConflict
    );
    assert!(db.learning_job("b2").unwrap().is_none());
    let claimed: u32 = db
        .conn
        .query_row(
            "SELECT count(*) FROM learning_claims WHERE utc_day=5",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        claimed, 1,
        "a refused admission leaves no claim or quota use"
    );

    // A baseline records progress for another root without a job, claim or quota.
    let mut baseline = progress(Some(None));
    baseline.root = "run-2".into();
    baseline.runs[0].run_id = "run-2".into();
    assert!(
        writer
            .record_learning_baseline(vec![baseline.clone()])
            .unwrap()
    );
    assert!(!writer.record_learning_baseline(vec![baseline]).unwrap());
    assert!(db.learning_progress_exists("run-2").unwrap());
    let claimed: u32 = db
        .conn
        .query_row("SELECT count(*) FROM learning_claims", [], |r| r.get(0))
        .unwrap();
    assert_eq!(claimed, 1);
}

#[test]
fn a_done_claim_ends_its_root_for_boundaries_while_boundaries_leave_done_and_goals_open() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "done-boundary.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Core, "a");
    // Done, then a boundary over the same root: refused as a repeat, with no quota used.
    assert_eq!(
        writer
            .admit_learning_job(job("d1", "run-1", false, &owner), day(5))
            .unwrap(),
        LearningAdmission::Admitted
    );
    assert!(
        Database::open(&config)
            .unwrap()
            .learning_root_done_claimed("run-1")
            .unwrap()
    );
    assert_eq!(
        writer
            .admit_learning_job(boundary_job("b1", "run-1", &owner), day(5))
            .unwrap(),
        LearningAdmission::Duplicate
    );
    // A boundary, then Done and a goal over another root: neither is closed by it.
    assert_eq!(
        writer
            .admit_learning_job(boundary_job("b2", "run-2", &owner), day(5))
            .unwrap(),
        LearningAdmission::Admitted
    );
    assert!(
        !Database::open(&config)
            .unwrap()
            .learning_root_done_claimed("run-2")
            .unwrap()
    );
    assert_eq!(
        writer
            .admit_learning_job(job("g2", "run-2", true, &owner), day(5))
            .unwrap(),
        LearningAdmission::Admitted
    );
    assert_eq!(
        writer
            .admit_learning_job(job("d2", "run-3", false, &owner), day(5))
            .unwrap(),
        LearningAdmission::Admitted
    );
    let claimed: u32 = Database::open(&config)
        .unwrap()
        .conn
        .query_row("SELECT count(*) FROM learning_claims", [], |r| r.get(0))
        .unwrap();
    assert_eq!(claimed, 4, "the refused boundary used no quota");
}

fn progress_of(
    root: &str,
    expected: Option<Option<u64>>,
    hash: u8,
) -> crate::learning_progress::ProgressWrite {
    use crate::learning_progress::{ProgressRun, ProgressWrite};
    ProgressWrite {
        root: root.into(),
        expected_revision: expected,
        runs: vec![ProgressRun {
            run_id: root.into(),
            snapshot_revision: 1,
            hashes: vec![[hash; 32]],
            accepted: vec![true],
        }],
    }
}

fn stored_revision(config: &StorageConfig, root: &str) -> Option<u64> {
    Database::open(config)
        .unwrap()
        .conn
        .query_row(
            "SELECT revision FROM learning_progress WHERE source_root=?1",
            [root],
            |r| r.get(0),
        )
        .ok()
}

#[test]
fn an_idle_and_a_close_that_read_the_same_progress_race_and_exactly_one_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "boundary-race.db");
    let owner = origin(LearningOriginKind::Core, "a");
    let barrier = Arc::new(Barrier::new(2));
    let racers: Vec<_> = [("idle", 1_u8), ("close", 2_u8)]
        .into_iter()
        .map(|(task, hash)| {
            let writer = storage.handle();
            let barrier = Arc::clone(&barrier);
            let owner = owner.clone();
            std::thread::spawn(move || {
                let mut pass = boundary_job(task, "run-1", &owner);
                pass.progress = vec![progress_of("run-1", Some(None), hash)];
                pass.daily_limit = 1;
                barrier.wait();
                (task, hash, writer.admit_learning_job(pass, day(5)).unwrap())
            })
        })
        .collect();
    let outcomes: Vec<_> = racers.into_iter().map(|r| r.join().unwrap()).collect();
    let admitted: Vec<_> = outcomes
        .iter()
        .filter(|(_, _, outcome)| *outcome == LearningAdmission::Admitted)
        .collect();
    assert_eq!(admitted.len(), 1, "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .filter(|(_, _, outcome)| *outcome != LearningAdmission::Admitted)
            .all(|(_, _, outcome)| matches!(
                outcome,
                LearningAdmission::ProgressConflict | LearningAdmission::QuotaExhausted
            )),
        "{outcomes:?}"
    );
    let db = Database::open(&config).unwrap();
    let claims: u32 = db
        .conn
        .query_row("SELECT count(*) FROM learning_claims", [], |r| r.get(0))
        .unwrap();
    let jobs: u32 = db
        .conn
        .query_row("SELECT count(*) FROM learning_jobs", [], |r| r.get(0))
        .unwrap();
    assert_eq!((claims, jobs), (1, 1), "one claim, one job, one quota use");
    // The progress is the winner's alone.
    let (winner, hash, _) = admitted[0];
    let stored: Vec<u8> = db
        .conn
        .query_row(
            "SELECT msg_sha256 FROM learning_progress_messages WHERE source_root='run-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, vec![*hash; 32], "{winner}");
}

#[test]
fn progress_is_neither_early_nor_rolled_back_across_a_failed_job_and_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "boundary-restart.db");
    let owner = origin(LearningOriginKind::Core, "a");
    let writer = storage.handle();

    // A refused or skipped pass writes nothing: a stale read stores no progress.
    let mut early = boundary_job("early", "run-1", &owner);
    early.progress = vec![progress_of("run-1", Some(Some(9)), 1)];
    assert_eq!(
        writer.admit_learning_job(early, day(5)).unwrap(),
        LearningAdmission::ProgressConflict
    );
    assert_eq!(stored_revision(&config, "run-1"), None);

    // Admission writes it with the job; the job then fails and the progress stays.
    let mut first = boundary_job("first", "run-1", &owner);
    first.progress = vec![progress_of("run-1", Some(None), 1)];
    assert_eq!(
        writer.admit_learning_job(first, day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    let revision = stored_revision(&config, "run-1").expect("written with the admission");
    assert!(abandon_learning_job(&writer, &config, "first", "a", "interrupted", day(5)).unwrap());
    assert_eq!(stored_revision(&config, "run-1"), Some(revision));

    // A restart: the progress is read back as it was, and only a writer that read it wins.
    drop(storage);
    let (storage, config) = {
        let config = config.clone();
        (Storage::open(config.clone()).unwrap(), config)
    };
    let writer = storage.handle();
    assert_eq!(stored_revision(&config, "run-1"), Some(revision));
    let mut stale = boundary_job("stale", "run-1", &owner);
    stale.progress = vec![progress_of("run-1", Some(None), 2)];
    assert_eq!(
        writer.admit_learning_job(stale, day(5)).unwrap(),
        LearningAdmission::ProgressConflict
    );
    let mut next = boundary_job("next", "run-1", &owner);
    next.progress = vec![progress_of("run-1", Some(Some(revision)), 2)];
    assert_eq!(
        writer.admit_learning_job(next, day(5)).unwrap(),
        LearningAdmission::Admitted
    );
    assert!(stored_revision(&config, "run-1").unwrap() > revision);
}

/// A boundary job that also stores progress, so that "nothing remains" covers the claim, the
/// job, its evidence and the progress together.
fn fenced_job(owner: &LearningOrigin) -> NewLearningJob {
    let mut pass = boundary_job("t1", "run-1", owner);
    pass.progress = vec![progress_of("run-1", Some(None), 1)];
    pass
}

fn nothing_remains(config: &StorageConfig) {
    let db = Database::open(config).unwrap();
    assert!(db.learning_job("t1").unwrap().is_none());
    assert!(db.learning_job_evidence("t1").unwrap().is_none());
    assert_eq!(db.learning_claims_on_day(5).unwrap(), 0);
    assert_eq!(stored_revision(config, "run-1"), None);
}

#[test]
fn a_cancel_that_is_visible_to_the_writer_stores_nothing_and_spends_no_quota() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "fence.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Core, "a");
    let fence = AdmissionFence::new();
    fence.cancel();
    assert_eq!(
        writer
            .admit_learning_job_fenced(fenced_job(&owner), day(5), Some(fence.clone()))
            .unwrap(),
        LearningAdmission::Cancelled
    );
    nothing_remains(&config);
    // The same request is admitted on a fresh fence: the cancel left no trace.
    assert_eq!(
        writer
            .admit_learning_job_fenced(fenced_job(&owner), day(5), Some(AdmissionFence::new()))
            .unwrap(),
        LearningAdmission::Admitted
    );
    assert_eq!(
        Database::open(&config)
            .unwrap()
            .learning_claims_on_day(5)
            .unwrap(),
        1
    );
}

// Given: a writer that has made every write of an admission and waits just before the commit
// When: a cancel arrives on another thread at that moment
// Then: the cancel does not return before the commit; the admission is whole (job, claim,
//       evidence and progress), and the cancel it ordered after cannot admit anything later
#[test]
fn a_cancel_during_the_commit_waits_for_it_and_never_splits_the_admission() {
    let dir = tempfile::tempdir().unwrap();
    let (storage, config) = open(&dir, "fence-commit.db");
    let writer = storage.handle();
    let owner = origin(LearningOriginKind::Core, "a");
    let fence = AdmissionFence::new();
    let barrier = Arc::new(Barrier::new(2));
    fence.hold_before_commit(barrier.clone());

    let admitting = {
        let (writer, fence) = (writer.clone(), fence.clone());
        let job = fenced_job(&owner);
        std::thread::spawn(move || {
            writer
                .admit_learning_job_fenced(job, day(5), Some(fence))
                .unwrap()
        })
    };
    barrier.wait();
    // The writer is inside its transaction with everything written but not committed.
    let cancelling = {
        let (fence, config) = (fence.clone(), config.clone());
        std::thread::spawn(move || {
            fence.cancel();
            // Returning from cancel means the commit finished: a reader now sees the job.
            let db = Database::open(&config).unwrap();
            (
                db.learning_job("t1").unwrap().is_some(),
                db.learning_claims_on_day(5).unwrap(),
                stored_revision(&config, "run-1").is_some(),
            )
        })
    };
    barrier.wait();
    assert_eq!(admitting.join().unwrap(), LearningAdmission::Admitted);
    assert_eq!(
        cancelling.join().unwrap(),
        (true, 1, true),
        "cancel returned only after the whole admission was committed"
    );
    assert!(fence.is_cancelled());
    // Having cancelled, nothing further is admitted under this fence.
    let mut again = fenced_job(&owner);
    again.task_id = "t2".into();
    again.progress = Vec::new();
    assert_eq!(
        writer
            .admit_learning_job_fenced(again, day(5), Some(fence))
            .unwrap(),
        LearningAdmission::Cancelled
    );
    assert_eq!(
        Database::open(&config)
            .unwrap()
            .learning_claims_on_day(5)
            .unwrap(),
        1
    );
}
