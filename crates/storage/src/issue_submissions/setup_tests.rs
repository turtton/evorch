use super::*;
use crate::{Storage, StorageConfig};
use std::sync::atomic::{AtomicBool, Ordering};

const EPOCH: &str = "core-epoch";

fn fixture() -> (tempfile::TempDir, Storage, StorageConfig, Connection) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = StorageConfig {
        db_path: temp.path().join("setup-ledger.db"),
        ..StorageConfig::default()
    };
    let storage = Storage::open(cfg.clone()).unwrap();
    let conn = Connection::open(&cfg.db_path).unwrap();
    conn.execute_batch(
        "INSERT INTO threads (thread_id,project_id,project_root,created_at_ns,updated_at_ns,source)
           VALUES ('t','p','/registered',0,0,'host');
         INSERT INTO thread_runs VALUES ('r','t','r',0);
         INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,status,failure,role)
           VALUES ('req',7,'private','private','r','failed','Auth','worker');",
    )
    .unwrap();
    (temp, storage, cfg, conn)
}

fn binding(selected: bool) -> SetupBinding {
    SetupBinding {
        epoch: EPOCH.into(),
        summary_ref: "summary-1".into(),
        fingerprint: "fingerprint".into(),
        settings_digest: "settings".into(),
        selected,
    }
}

fn proof(binding: &SetupBinding, live: &Arc<AtomicBool>) -> SetupProof {
    let live = live.clone();
    SetupProof {
        binding: binding.clone(),
        live: Arc::new(move || live.load(Ordering::SeqCst)),
        exact: binding.selected.then(|| ExactFailure {
            project_id: "p".into(),
            project_root: "/registered".into(),
            thread: "t".into(),
            run: "r".into(),
            request_id: "req".into(),
            matches: Arc::new(|row: &FailedAttempt| {
                row.failure.as_deref() == Some("Auth") && row.at_ns == 7
            }),
        }),
    }
}

fn setup_draft(reference: &str, binding: &SetupBinding) -> DraftRecord {
    DraftRecord {
        draft_ref: reference.into(),
        scope: IssueScope {
            principal_method: "local".into(),
            principal_subject: "1".into(),
            project: "evorch-support".into(),
        },
        producer: SETUP_PRODUCER.into(),
        problem_key: "setup-problem".into(),
        digest: "quoted".into(),
        snapshot: DraftSnapshot {
            binding: DraftBinding::Setup(binding.clone()),
            mode: DraftMode::Confirm,
            repository: "owner/repo".into(),
            title: "Title".into(),
            body: "Body".into(),
        },
    }
}

fn claim_request(draft: &DraftRecord, epoch: &str, setup: Option<SetupProof>) -> ClaimRequest {
    ClaimRequest {
        scope: draft.scope.clone(),
        draft_ref: draft.draft_ref.clone(),
        digest: draft.digest.clone(),
        attempt: Attempt {
            id: "attempt".into(),
            epoch: epoch.into(),
        },
        setup,
    }
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// What each rejected form of evidence is, for a draft with and without a
/// selected failure: the proof is absent, was made for another binding, names
/// another core epoch, or does not match the producer's binding kind.
#[test]
fn setup_save_and_claim_need_a_matching_live_proof_with_and_without_a_selection() {
    for selected in [true, false] {
        let bound = binding(selected);
        let live = Arc::new(AtomicBool::new(true));
        let other = SetupBinding {
            fingerprint: "another-summary".into(),
            ..bound.clone()
        };
        let draft = setup_draft("setup-ref", &bound);
        let wrong_producer = DraftRecord {
            producer: "self_improvement".into(),
            ..draft.clone()
        };
        let candidate_with_setup_producer = DraftRecord {
            snapshot: DraftSnapshot {
                binding: DraftBinding::Candidate(CandidateBinding {
                    storage_project: "p".into(),
                    candidate: "c".into(),
                    revision: 1,
                    latest_candidate: "c".into(),
                    latest_revision: 1,
                    occurrences: 1,
                }),
                ..draft.snapshot.clone()
            },
            ..draft.clone()
        };
        let save_cases: Vec<(&str, &DraftRecord, &str, Option<SetupProof>)> = vec![
            ("no proof", &draft, EPOCH, None),
            (
                "proof for another binding",
                &draft,
                EPOCH,
                Some(proof(&other, &live)),
            ),
            (
                "core epoch mismatch",
                &draft,
                "restarted",
                Some(proof(&bound, &live)),
            ),
            (
                "setup binding on a candidate producer",
                &wrong_producer,
                EPOCH,
                Some(proof(&bound, &live)),
            ),
            (
                "candidate binding on the setup producer",
                &candidate_with_setup_producer,
                EPOCH,
                Some(proof(&bound, &live)),
            ),
            (
                "evidence no longer live",
                &draft,
                EPOCH,
                Some(proof(&bound, &Arc::new(AtomicBool::new(false)))),
            ),
        ];
        for (name, candidate, epoch, supplied) in save_cases {
            let (_temp, storage, _cfg, conn) = fixture();
            let w = storage.handle();
            let saved = match supplied {
                Some(supplied) => {
                    w.save_setup_issue_draft(candidate.clone(), epoch.into(), supplied)
                }
                None => w.save_issue_draft(candidate.clone(), epoch.into()),
            }
            .unwrap();
            assert_eq!(
                saved,
                SaveDraft::Stale,
                "save: {name} (selected={selected})"
            );
            assert_eq!(count(&conn, "issue_submission_drafts"), 0, "{name}");
            assert_eq!(count(&conn, "issue_submissions"), 0, "{name}");
        }

        let claim_cases: Vec<(&str, &str, Option<SetupProof>)> = vec![
            ("no proof", EPOCH, None),
            (
                "proof for another binding",
                EPOCH,
                Some(proof(&other, &live)),
            ),
            (
                "core epoch mismatch",
                "restarted",
                Some(proof(&bound, &live)),
            ),
            (
                "evidence no longer live",
                EPOCH,
                Some(proof(&bound, &Arc::new(AtomicBool::new(false)))),
            ),
        ];
        for (name, epoch, supplied) in claim_cases {
            let (_temp, storage, _cfg, conn) = fixture();
            let w = storage.handle();
            assert_eq!(
                w.save_setup_issue_draft(draft.clone(), EPOCH.into(), proof(&bound, &live))
                    .unwrap(),
                SaveDraft::Saved(DraftState::Ready)
            );
            assert_eq!(
                w.claim_issue(claim_request(&draft, epoch, supplied))
                    .unwrap(),
                Claim::Refused(DraftState::Stale),
                "claim: {name} (selected={selected})"
            );
            assert_eq!(count(&conn, "issue_submissions"), 0, "{name}");
            assert_eq!(
                w.claim_issue(claim_request(&draft, EPOCH, Some(proof(&bound, &live))))
                    .unwrap(),
                Claim::Acquired,
                "a valid proof still claims after {name}"
            );
        }
    }
}

#[test]
fn setup_save_and_claim_recheck_the_selected_row_inside_the_transaction() {
    let bound = binding(true);
    let live = Arc::new(AtomicBool::new(true));
    let draft = setup_draft("setup-ref", &bound);

    let (_temp, storage, _cfg, conn) = fixture();
    let w = storage.handle();
    conn.execute("UPDATE usage_requests SET failure='Timeout'", [])
        .unwrap();
    assert_eq!(
        w.save_setup_issue_draft(draft.clone(), EPOCH.into(), proof(&bound, &live))
            .unwrap(),
        SaveDraft::Stale,
        "a row that changed after the proof was made is not saved"
    );
    assert_eq!(count(&conn, "issue_submission_drafts"), 0);

    conn.execute("UPDATE usage_requests SET failure='Auth'", [])
        .unwrap();
    assert_eq!(
        w.save_setup_issue_draft(draft.clone(), EPOCH.into(), proof(&bound, &live))
            .unwrap(),
        SaveDraft::Saved(DraftState::Ready)
    );
    for change in [
        "UPDATE usage_requests SET failure='Timeout'",
        "DELETE FROM usage_requests",
    ] {
        conn.execute(change, []).unwrap();
        assert_eq!(
            w.claim_issue(claim_request(&draft, EPOCH, Some(proof(&bound, &live))))
                .unwrap(),
            Claim::Refused(DraftState::Stale),
            "{change}"
        );
        assert_eq!(count(&conn, "issue_submissions"), 0, "{change}");
        conn.execute("DELETE FROM usage_requests", []).unwrap();
        conn.execute(
            "INSERT INTO usage_requests(request_id,at_ns,provider,model,run_id,status,failure,role)
             VALUES ('req',7,'private','private','r','failed','Auth','worker')",
            [],
        )
        .unwrap();
    }
    conn.execute("INSERT INTO thread_tombstones VALUES ('t','t',0)", [])
        .unwrap();
    assert_eq!(
        w.claim_issue(claim_request(&draft, EPOCH, Some(proof(&bound, &live))))
            .unwrap(),
        Claim::Refused(DraftState::Stale),
        "a tombstoned owner no longer vouches for the row"
    );
    assert_eq!(count(&conn, "issue_submissions"), 0);
}

/// A snapshot this build cannot read (an older single-kind layout, or a binding
/// kind from a newer build) affects only its own ref.
#[test]
fn an_unreadable_snapshot_stales_only_its_own_ref_and_leaves_the_fence_alone() {
    for unreadable in [
        r#"{"binding":{"storage_project":"p","candidate":"c","revision":1,"latest_candidate":"c","latest_revision":1,"occurrences":1},"mode":"Confirm","repository":"owner/repo","title":"T","body":"B"}"#,
        r#"{"binding":{"Future":{"x":1}},"mode":"Confirm","repository":"owner/repo","title":"T","body":"B"}"#,
    ] {
        let (_temp, storage, cfg, conn) = fixture();
        let w = storage.handle();
        let bound = binding(false);
        let live = Arc::new(AtomicBool::new(true));
        let old = setup_draft("old-ref", &bound);
        let saved = |draft: &DraftRecord| {
            w.save_setup_issue_draft(draft.clone(), EPOCH.into(), proof(&bound, &live))
                .unwrap()
        };
        assert_eq!(saved(&old), SaveDraft::Saved(DraftState::Ready));
        conn.execute(
            "UPDATE issue_submission_drafts SET snapshot=?1 WHERE draft_ref='old-ref'",
            [unreadable],
        )
        .unwrap();
        let fences = || {
            conn.prepare("SELECT producer, problem_key, status FROM issue_submissions")
                .unwrap()
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let before = fences();
        let db = Database::open_read_only(&cfg.db_path).unwrap();
        let Lookup::Found(found) = db.issue_submission(&old.scope, "old-ref", EPOCH).unwrap()
        else {
            panic!("the ref exists");
        };
        assert_eq!(found.state, DraftState::Stale);
        assert!(found.draft.is_none());
        assert!(
            w.claim_issue(claim_request(&old, EPOCH, Some(proof(&bound, &live))))
                .is_err(),
            "an unreadable snapshot is never claimed"
        );
        assert_eq!(fences(), before);

        let valid = setup_draft("valid-ref", &bound);
        assert_eq!(saved(&valid), SaveDraft::Saved(DraftState::Ready));
        let Lookup::Found(found) = db
            .issue_submission(&valid.scope, "valid-ref", EPOCH)
            .unwrap()
        else {
            panic!("the ref exists");
        };
        assert_eq!(found.state, DraftState::Ready);
        assert_eq!(
            w.claim_issue(claim_request(&valid, EPOCH, Some(proof(&bound, &live))))
                .unwrap(),
            Claim::Acquired
        );
        assert_eq!(count(&conn, "issue_submissions"), 1);
        let held = fences();
        assert_eq!(held.len(), 1, "a live fence now stands for the problem");
        assert!(
            !matches!(
                w.claim_issue(claim_request(&old, EPOCH, Some(proof(&bound, &live)))),
                Ok(Claim::Acquired)
            ),
            "the unreadable ref still cannot take the standing fence"
        );
        assert_eq!(
            fences(),
            held,
            "a non-empty fence is left exactly as it was"
        );
    }
}
