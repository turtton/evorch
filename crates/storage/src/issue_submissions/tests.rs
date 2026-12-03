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
            binding: CandidateBinding::from_observation(&obs),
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
        DraftState::Ready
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
            DraftState::Ready
        );
    }
    let mut wrong_scope = request(&a, "wrong", "core");
    wrong_scope.scope.project = "b".into();
    assert_eq!(w.claim_issue(wrong_scope).unwrap(), Claim::NotFound);
    assert!(
        db.issue_submission(&b.scope, &a.draft_ref, "core")
            .unwrap()
            .is_none()
    );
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
            .unwrap()
            .unwrap()
            .1,
        DraftState::AlreadySent(_)
    ));
    seed(&w, "a", "a-fresh", "unrelated-local-key", 1);
    assert!(db.improvement_candidate("a-first").unwrap().is_none());
    assert!(matches!(
        db.issue_submission(&winner.scope, &winner.draft_ref, "restarted")
            .unwrap()
            .unwrap()
            .1,
        DraftState::Sent(_)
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
        matches!(result, DraftState::AlreadySent(Receipt { repository, issue_number: 7, .. }) if repository == "owner/repo")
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
        DraftState::Unknown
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
