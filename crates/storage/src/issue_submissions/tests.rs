use super::*;
use crate::{
    Storage, StorageConfig, StorageHandle,
    improvement::{
        ImprovementSeverity, ImprovementSource, ImprovementWritePolicy, NewImprovementCandidate,
    },
};
use std::{
    sync::{Arc, Barrier},
    time::Duration,
};

fn fixture() -> (tempfile::TempDir, Storage, StorageConfig) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = StorageConfig {
        db_path: temp.path().join("issue-ledger.db"),
        ..StorageConfig::default()
    };
    let writer = Storage::open(cfg.clone()).unwrap();
    (temp, writer, cfg)
}

fn seed(writer: &StorageHandle, project: &str, id: &str, key: &str, cap: u32) {
    writer
        .record_improvement_candidate(
            project,
            NewImprovementCandidate {
                id: id.into(),
                source: ImprovementSource::Diagnostic,
                code: "NoProgress".into(),
                severity: ImprovementSeverity::Warning,
                title: "Candidate".into(),
                evidence: "{}".into(),
                dedup_key: key.into(),
                run_id: None,
            },
            ImprovementWritePolicy {
                duplicate_cooldown: Duration::ZERO,
                daily_limit: 100,
                run_error_daily_limit: 100,
                max_candidates: cap,
            },
        )
        .unwrap();
}

fn draft(
    db: &Database,
    project: &str,
    id: &str,
    reference: &str,
    mode: DraftMode,
    repo: &str,
) -> DraftRecord {
    let obs = db.improvement_observation(project, id).unwrap().unwrap();
    DraftRecord {
        draft_ref: reference.into(),
        scope: IssueScope {
            principal_method: "local".into(),
            principal_subject: "1".into(),
            project: project.into(),
        },
        producer: "self_improvement".into(),
        problem_key: "one-registered-problem".into(),
        digest: "quoted".into(),
        snapshot: DraftSnapshot {
            binding: DraftBinding::Candidate(CandidateBinding::from_observation(&obs)),
            mode,
            repository: repo.into(),
            title: "Title".into(),
            body: format!("Observations: {}\n", obs.occurrences),
        },
    }
}

fn request(draft: &DraftRecord, id: &str, epoch: &str) -> ClaimRequest {
    ClaimRequest {
        scope: draft.scope.clone(),
        draft_ref: draft.draft_ref.clone(),
        digest: draft.digest.clone(),
        attempt: Attempt {
            id: id.into(),
            epoch: epoch.into(),
        },
        setup: None,
    }
}

fn finish_request(draft: &DraftRecord, id: &str, epoch: &str, finish: Finish) -> FinishRequest {
    FinishRequest {
        producer: draft.producer.clone(),
        problem_key: draft.problem_key.clone(),
        attempt: request(draft, id, epoch).attempt,
        result: finish,
    }
}

#[test]
fn issue_submission_aggregates_retained_rows_and_rechecks_latest_dismissal() {
    let (_temp, storage, cfg) = fixture();
    let w = storage.handle();
    seed(&w, "a", "a-first", "same", 100);
    seed(&w, "a", "a-folded", "same", 100);
    w.set_improvement_status("a-first", ImprovementStatus::Reviewed)
        .unwrap();
    seed(&w, "a", "a-new", "same", 100);
    seed(&w, "b", "b-first", "same", 100);
    let db = Database::open_read_only(&cfg.db_path).unwrap();
    assert!(
        db.improvement_observation("b", "a-first")
            .unwrap()
            .is_none()
    );
    let observed = db.improvement_observation("a", "a-first").unwrap().unwrap();
    assert_eq!(
        (observed.occurrences, observed.latest_id.as_str()),
        (3, "a-new")
    );
    let a = draft(
        &db,
        "a",
        "a-first",
        "draft-a",
        DraftMode::Confirm,
        "owner/repo",
    );
    assert_eq!(
        w.save_issue_draft(a.clone(), "core-1".into()).unwrap(),
        SaveDraft::Saved(DraftState::Ready)
    );
    w.set_improvement_status("a-new", ImprovementStatus::Dismissed)
        .unwrap();
    assert_eq!(
        w.claim_issue(request(&a, "attempt-a", "core-1")).unwrap(),
        Claim::Refused(DraftState::Stale)
    );
    assert_eq!(
        db.improvement_candidate("a-first").unwrap().unwrap().status,
        ImprovementStatus::Reviewed
    );
    assert_eq!(
        db.improvement_candidate("a-new").unwrap().unwrap().status,
        ImprovementStatus::Dismissed
    );
}

#[test]
fn issue_submission_claim_is_global_and_survives_eviction_and_repo_change() {
    let (_temp, storage, cfg) = fixture();
    let w = storage.handle();
    seed(&w, "a", "a-first", "same", 100);
    seed(&w, "a", "a-folded", "same", 100);
    seed(&w, "b", "b-first", "same", 100);
    let db = Database::open_read_only(&cfg.db_path).unwrap();
    let a = draft(
        &db,
        "a",
        "a-first",
        "draft-a",
        DraftMode::Confirm,
        "owner/repo",
    );
    let b = draft(
        &db,
        "b",
        "b-first",
        "draft-b",
        DraftMode::Auto,
        "owner/repo",
    );
    for draft in [&a, &b] {
        assert_eq!(
            w.save_issue_draft(draft.clone(), "core".into()).unwrap(),
            SaveDraft::Saved(DraftState::Ready)
        );
    }
    let mut wrong_scope = request(&a, "wrong", "core");
    wrong_scope.scope.project = "b".into();
    assert_eq!(w.claim_issue(wrong_scope).unwrap(), Claim::NotFound);
    assert!(matches!(
        db.issue_submission(&b.scope, &a.draft_ref, "core").unwrap(),
        Lookup::NotFound
    ));
    let barrier = Arc::new(Barrier::new(2));
    let (a_claim, b_claim) = std::thread::scope(|threads| {
        let try_claim = |request| {
            let (barrier, writer) = (barrier.clone(), w.clone());
            move || {
                barrier.wait();
                writer.claim_issue(request).unwrap()
            }
        };
        let x = threads.spawn(try_claim(request(&a, "attempt-a", "core")));
        let y = threads.spawn(try_claim(request(&b, "attempt-b", "core")));
        (x.join().unwrap(), y.join().unwrap())
    });
    let (winner, owner, other) = match (a_claim, b_claim) {
        (Claim::Acquired, Claim::Refused(DraftState::Sending { .. })) => (&a, "attempt-a", &b),
        (Claim::Refused(DraftState::Sending { .. }), Claim::Acquired) => (&b, "attempt-b", &a),
        pair => panic!("expected one claim: {pair:?}"),
    };
    assert!(
        !w.finish_issue(finish_request(winner, "wrong", "core", Finish::Unknown))
            .unwrap()
    );
    assert!(
        w.finish_issue(finish_request(
            winner,
            owner,
            "core",
            Finish::Sent {
                issue_number: 7,
                issue_url: "https://github.com/owner/repo/issues/7".into()
            }
        ))
        .unwrap()
    );
    assert!(matches!(
        db.issue_submission(&other.scope, &other.draft_ref, "core")
            .unwrap(),
        Lookup::Found(stored) if matches!(stored.state, DraftState::AlreadySent(_))
    ));
    seed(&w, "a", "a-fresh", "unrelated-local-key", 1);
    assert!(db.improvement_candidate("a-first").unwrap().is_none());
    assert!(matches!(
        db.issue_submission(&winner.scope, &winner.draft_ref, "restarted")
            .unwrap(),
        Lookup::Found(stored) if matches!(stored.state, DraftState::Sent(_))
    ));
    let fresh = draft(
        &db,
        "a",
        "a-fresh",
        "fresh",
        DraftMode::Confirm,
        "changed/repo",
    );
    let result = w.save_issue_draft(fresh, "restarted".into()).unwrap();
    assert!(
        matches!(result, SaveDraft::Saved(DraftState::AlreadySent(Receipt { repository, issue_number: 7, .. })) if repository == "owner/repo")
    );
}

#[test]
fn issue_submission_unknown_fences_restart_but_known_preflight_failure_allows_new_draft() {
    let (_temp, storage, cfg) = fixture();
    let w = storage.handle();
    seed(&w, "a", "candidate", "same", 100);
    let db = Database::open_read_only(&cfg.db_path).unwrap();
    let attempt = |reference: &str| {
        draft(
            &db,
            "a",
            "candidate",
            reference,
            DraftMode::Auto,
            "owner/repo",
        )
    };
    let draft = attempt("draft");
    w.save_issue_draft(draft.clone(), "old".into()).unwrap();
    assert_eq!(
        w.claim_issue(request(&draft, "preflight", "old")).unwrap(),
        Claim::Acquired
    );
    assert!(
        w.finish_issue(finish_request(
            &draft,
            "preflight",
            "old",
            Finish::NotSent(NotSentReason::MissingGh)
        ))
        .unwrap()
    );
    assert!(matches!(
        w.claim_issue(request(&draft, "replay", "old")).unwrap(),
        Claim::Refused(DraftState::NotSent(_))
    ));
    let next = attempt("next");
    w.save_issue_draft(next.clone(), "old".into()).unwrap();
    assert_eq!(
        w.claim_issue(request(&next, "create", "old")).unwrap(),
        Claim::Acquired
    );
    let later = attempt("later");
    assert_eq!(
        w.save_issue_draft(later.clone(), "new".into()).unwrap(),
        SaveDraft::Saved(DraftState::Unknown)
    );
    assert_eq!(
        w.claim_issue(request(&later, "retry", "new")).unwrap(),
        Claim::Refused(DraftState::Unknown)
    );
    assert!(
        !w.finish_issue(finish_request(
            &next,
            "create",
            "old",
            Finish::NotSent(NotSentReason::AuthFailed)
        ))
        .unwrap()
    );
}

fn stored(db: &Database, draft: &DraftRecord, epoch: &str, now: i64) -> Box<StoredSubmission> {
    let Lookup::Found(stored) = db
        .issue_submission_at(&draft.scope, &draft.draft_ref, epoch, now)
        .unwrap()
    else {
        panic!("expected retained ref")
    };
    stored
}

#[test]
fn issue_submission_retention_replaces_expires_and_evicts_only_within_scope() {
    let (_temp, storage, cfg) = fixture();
    seed(&storage.handle(), "a", "candidate", "key", 100);
    let db = Database::open_read_only(&cfg.db_path).unwrap();
    let conn = Connection::open(&cfg.db_path).unwrap();
    let first = draft(
        &db,
        "a",
        "candidate",
        "original",
        DraftMode::Confirm,
        "owner/repo",
    );
    let save = |draft: &DraftRecord, at| {
        save_draft_with_clock(&conn, draft, "epoch", None, || Ok(at)).unwrap()
    };
    let start = 10;
    save(&first, start);
    let isolated: Vec<_> = (0..4)
        .map(|i| {
            let mut isolated = first.clone();
            isolated.draft_ref = format!("isolated-{i}");
            match i {
                0 => isolated.producer = "some-other-producer".into(),
                1 => isolated.scope.principal_method = "another-method".into(),
                2 => isolated.scope.principal_subject = "another-subject".into(),
                _ => isolated.scope.project = "another-project".into(),
            }
            save(&isolated, start);
            isolated
        })
        .collect();
    let mut replacement = first.clone();
    replacement.draft_ref = "replacement".into();
    save(&replacement, start);
    assert_eq!(stored(&db, &first, "epoch", start).state, DraftState::Stale);
    assert_eq!(save(&first, start), SaveDraft::Replay);
    assert_eq!(
        save(
            &DraftRecord {
                scope: isolated[1].scope.clone(),
                ..first.clone()
            },
            start
        ),
        SaveDraft::NotFound
    );
    let count = || {
        conn.query_row(
            "SELECT count(*) FROM issue_submission_drafts WHERE snapshot IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let add_problem = |i| {
        let mut extra = first.clone();
        extra.draft_ref = format!("case-{i}");
        extra.problem_key = extra.draft_ref.clone();
        save(&extra, start);
        extra
    };
    let extras: Vec<_> = (1..PREVIEW_LIMIT).map(add_problem).collect();
    assert_eq!(count(), PREVIEW_LIMIT + 4);
    assert_eq!(
        stored(&db, &replacement, "epoch", start).state,
        DraftState::Ready
    );
    add_problem(PREVIEW_LIMIT);
    assert_eq!(count(), PREVIEW_LIMIT + 4);
    assert_eq!(
        stored(&db, &replacement, "epoch", start).state,
        DraftState::Stale
    );
    let at_expiry = start + PREVIEW_TTL_NS;
    assert_eq!(
        stored(&db, &extras[0], "epoch", at_expiry - 1).state,
        DraftState::Ready
    );
    assert_eq!(
        stored(&db, &extras[0], "epoch", at_expiry).state,
        DraftState::Stale
    );
    assert_eq!(
        claim_with_clock(&conn, &request(&extras[0], "attempt", "epoch"), || Ok(
            at_expiry
        ))
        .unwrap(),
        Claim::Refused(DraftState::Stale)
    );
    assert_eq!(count(), PREVIEW_LIMIT + 4); // Expiration never writes from a read or claim.
    let mut fresh = first.clone();
    fresh.draft_ref = "fresh".into();
    conn.execute_batch("CREATE TRIGGER fail_preview BEFORE INSERT ON issue_submission_drafts WHEN NEW.draft_ref='fresh' BEGIN SELECT RAISE(ABORT, 'fixture'); END").unwrap();
    assert!(save_draft_with_clock(&conn, &fresh, "epoch", None, || Ok(at_expiry)).is_err());
    assert_eq!(count(), PREVIEW_LIMIT + 4);
    conn.execute_batch("DROP TRIGGER fail_preview").unwrap();
    save(&fresh, at_expiry);
    assert_eq!(count(), 5);
    for draft in isolated {
        assert_eq!(
            stored(&db, &draft, "epoch", at_expiry - 1).state,
            DraftState::Ready
        );
    }
}

#[test]
fn issue_submission_resolve_audits_atomically_and_replays_after_next_attempt() {
    let (_temp, storage, cfg) = fixture();
    let writer = storage.handle();
    seed(&writer, "a", "candidate", "key", 100);
    let db = Database::open_read_only(&cfg.db_path).unwrap();
    let conn = Connection::open(&cfg.db_path).unwrap();
    let first = draft(
        &db,
        "a",
        "candidate",
        "original",
        DraftMode::Confirm,
        "owner/repo",
    );
    writer
        .save_issue_draft(first.clone(), "epoch".into())
        .unwrap();
    assert_eq!(
        writer
            .claim_issue(request(&first, "attempt", "epoch"))
            .unwrap(),
        Claim::Acquired
    );
    writer
        .finish_issue(finish_request(&first, "attempt", "epoch", Finish::Unknown))
        .unwrap();
    let other = DraftRecord {
        draft_ref: "other-scope".into(),
        scope: IssueScope {
            project: "b".into(),
            ..first.scope.clone()
        },
        ..first.clone()
    };
    writer
        .save_issue_draft(other.clone(), "epoch".into())
        .unwrap();
    let snapshots = || {
        conn.prepare("SELECT snapshot FROM issue_submission_drafts ORDER BY creation_order")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let originals = snapshots();
    let resolve = |decision| ResolveRequest {
        operation_id: "resolution".into(),
        scope: first.scope.clone(),
        draft_ref: first.draft_ref.clone(),
        expected_attempt_id: "attempt".into(),
        decision,
        epoch: "epoch".into(),
    };
    for scope in [
        IssueScope {
            principal_method: "forged-method".into(),
            ..first.scope.clone()
        },
        IssueScope {
            principal_subject: "forged-subject".into(),
            ..first.scope.clone()
        },
        other.scope.clone(),
    ] {
        assert_eq!(
            writer
                .resolve_issue(ResolveRequest {
                    scope,
                    ..resolve(Decision::NotCreated)
                })
                .unwrap(),
            ResolveOutcome::Rejected(ResolveRejection::NotFound)
        );
    }
    conn.execute_batch("CREATE TRIGGER fail_audit BEFORE INSERT ON issue_submission_resolutions BEGIN SELECT RAISE(ABORT, 'fixture'); END").unwrap();
    assert!(writer.resolve_issue(resolve(Decision::NotCreated)).is_err());
    assert_eq!(
        stored(&db, &first, "epoch", now_ns().unwrap()).state,
        DraftState::Unknown
    );
    let count = || {
        conn.query_row(
            "SELECT count(*) FROM issue_submission_resolutions",
            [],
            |r| r.get::<_, u32>(0),
        )
        .unwrap()
    };
    assert_eq!(count(), 0);
    assert!(
        conn.query_row(
            "SELECT attempted=0 FROM issue_submission_drafts WHERE draft_ref='other-scope'",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
    conn.execute_batch("DROP TRIGGER fail_audit").unwrap();
    assert_eq!(
        writer.resolve_issue(resolve(Decision::NotCreated)).unwrap(),
        ResolveOutcome::Applied
    );
    assert_eq!(snapshots(), originals);
    assert_eq!(
        stored(&db, &first, "epoch", now_ns().unwrap()).state,
        DraftState::NotSent(NotSentReason::Stale)
    );
    for stale in [&first, &other] {
        assert_eq!(
            writer
                .save_issue_draft(stale.clone(), "epoch".into())
                .unwrap(),
            SaveDraft::Replay
        );
        assert!(matches!(
            writer
                .claim_issue(request(stale, "retry", "epoch"))
                .unwrap(),
            Claim::Refused(DraftState::NotSent(NotSentReason::Stale) | DraftState::Stale)
        ));
    }
    let fresh = DraftRecord {
        draft_ref: "fresh".into(),
        ..first.clone()
    };
    writer
        .save_issue_draft(fresh.clone(), "epoch".into())
        .unwrap();
    assert_eq!(
        writer
            .claim_issue(request(&fresh, "new-attempt", "epoch"))
            .unwrap(),
        Claim::Acquired
    );
    drop(writer);
    storage.close();
    let reopened = Storage::open(cfg).unwrap();
    assert_eq!(
        reopened
            .handle()
            .resolve_issue(resolve(Decision::NotCreated))
            .unwrap(),
        ResolveOutcome::Replayed
    );
    assert_eq!(
        reopened
            .handle()
            .resolve_issue(resolve(Decision::Created {
                issue_url: "https://github.com/owner/repo/issues/1".into()
            }))
            .unwrap(),
        ResolveOutcome::Rejected(ResolveRejection::Conflict)
    );
    assert_eq!(count(), 1);
    assert!(conn.query_row("SELECT principal_method='local' AND principal_subject='1' AND project_scope='a' AND attempt_id='attempt' AND decision='not_created' AND issue_url IS NULL FROM issue_submission_resolutions", [], |r| r.get::<_, bool>(0)).unwrap());
}

#[test]
fn issue_submission_competing_resolutions_allow_only_one_decision() {
    let (_temp, storage, cfg) = fixture();
    let writer = storage.handle();
    seed(&writer, "a", "candidate", "key", 100);
    let db = Database::open_read_only(&cfg.db_path).unwrap();
    let original = draft(
        &db,
        "a",
        "candidate",
        "original",
        DraftMode::Confirm,
        "owner/repo",
    );
    writer
        .save_issue_draft(original.clone(), "epoch".into())
        .unwrap();
    writer
        .claim_issue(request(&original, "attempt", "epoch"))
        .unwrap();
    writer
        .finish_issue(finish_request(
            &original,
            "attempt",
            "epoch",
            Finish::Unknown,
        ))
        .unwrap();
    let barrier = Barrier::new(2);
    let results = std::thread::scope(|threads| {
        let decide = |op: &str, decision| {
            let request = ResolveRequest {
                operation_id: op.into(),
                scope: original.scope.clone(),
                draft_ref: original.draft_ref.clone(),
                expected_attempt_id: "attempt".into(),
                decision,
                epoch: "epoch".into(),
            };
            let (barrier, writer) = (&barrier, &writer);
            threads.spawn(move || {
                barrier.wait();
                writer.resolve_issue(request).unwrap()
            })
        };
        let a = decide("a", Decision::NotCreated);
        let b = decide(
            "b",
            Decision::Created {
                issue_url: "https://github.com/owner/repo/issues/1".into(),
            },
        );
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert!(results.contains(&ResolveOutcome::Applied));
    assert!(results.contains(&ResolveOutcome::Rejected(ResolveRejection::Conflict)));
    assert_eq!(
        db.conn
            .query_row(
                "SELECT count(*) FROM issue_submission_resolutions",
                [],
                |r| r.get::<_, u32>(0)
            )
            .unwrap(),
        1
    );
}
