use super::*;
use crate::{Storage, StorageConfig};

const EPOCH: &str = "core-epoch";

fn scope() -> IssueScope {
    IssueScope {
        principal_method: "local".into(),
        principal_subject: "1".into(),
        project: "evorch-report".into(),
    }
}

fn manual(reference: &str, request: &str) -> DraftRecord {
    DraftRecord {
        draft_ref: reference.into(),
        scope: scope(),
        producer: MANUAL_PRODUCER.into(),
        problem_key: format!("key-{reference}"),
        digest: "quoted".into(),
        snapshot: DraftSnapshot {
            binding: DraftBinding::Manual(ManualBinding {
                epoch: EPOCH.into(),
                settings_digest: "settings".into(),
                request: request.into(),
            }),
            mode: DraftMode::Confirm,
            repository: "owner/repo".into(),
            title: "Title".into(),
            body: "Body".into(),
        },
    }
}

fn claim(draft: &DraftRecord, epoch: &str) -> ClaimRequest {
    ClaimRequest {
        scope: draft.scope.clone(),
        draft_ref: draft.draft_ref.clone(),
        digest: draft.digest.clone(),
        attempt: Attempt {
            id: "attempt".into(),
            epoch: epoch.into(),
        },
        setup: None,
    }
}

fn storage() -> (tempfile::TempDir, Storage, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = StorageConfig {
        db_path: temp.path().join("manual-ledger.db"),
        ..StorageConfig::default()
    };
    let path = cfg.db_path.clone();
    (temp, Storage::open(cfg).unwrap(), path)
}

#[test]
fn a_manual_draft_is_saved_and_claimed_only_with_its_producer_no_proof_and_this_epoch() {
    let (_temp, storage, _) = storage();
    let w = storage.handle();
    let draft = manual("ref-1", "request-1");
    assert_eq!(
        w.save_issue_draft(draft.clone(), EPOCH.into()).unwrap(),
        SaveDraft::Saved(DraftState::Ready)
    );
    assert_eq!(
        w.claim_issue(claim(&draft, "restarted")).unwrap(),
        Claim::Refused(DraftState::Stale),
        "another core epoch"
    );
    assert_eq!(
        w.claim_issue(claim(&draft, EPOCH)).unwrap(),
        Claim::Acquired
    );
}

#[test]
fn a_manual_binding_is_refused_for_another_producer_a_proof_or_another_epoch() {
    for (name, producer, epoch) in [
        ("another producer", SETUP_PRODUCER, EPOCH),
        ("a candidate producer", "self_improvement", EPOCH),
        ("another epoch", MANUAL_PRODUCER, "restarted"),
    ] {
        let (_temp, storage, _) = storage();
        let w = storage.handle();
        let draft = DraftRecord {
            producer: producer.into(),
            ..manual("ref-1", "request-1")
        };
        assert_eq!(
            w.save_issue_draft(draft, epoch.into()).unwrap(),
            SaveDraft::Stale,
            "{name}"
        );
    }
    let (_temp, storage, _) = storage();
    let w = storage.handle();
    let draft = manual("ref-1", "request-1");
    let proof = SetupProof {
        binding: SetupBinding {
            epoch: EPOCH.into(),
            summary_ref: "s".into(),
            fingerprint: "f".into(),
            settings_digest: "d".into(),
            selected: false,
        },
        live: Arc::new(|| true),
        exact: None,
    };
    assert_eq!(
        w.save_setup_issue_draft(draft, EPOCH.into(), proof)
            .unwrap(),
        SaveDraft::Stale,
        "a setup proof"
    );
}

#[test]
fn a_candidate_binding_cannot_use_the_manual_producer() {
    let (_temp, storage, _) = storage();
    let w = storage.handle();
    let mut draft = manual("ref-1", "request-1");
    draft.snapshot.binding = DraftBinding::Candidate(CandidateBinding {
        storage_project: "p".into(),
        candidate: "c".into(),
        revision: 1,
        latest_candidate: "c".into(),
        latest_revision: 1,
        occurrences: 1,
    });
    assert_eq!(
        w.save_issue_draft(draft, EPOCH.into()).unwrap(),
        SaveDraft::Stale
    );
}

#[test]
fn saving_a_reference_again_replays_and_leaves_the_first_binding_readable() {
    let (_temp, storage, path) = storage();
    let w = storage.handle();
    assert_eq!(
        w.save_issue_draft(manual("ref-1", "request-1"), EPOCH.into())
            .unwrap(),
        SaveDraft::Saved(DraftState::Ready)
    );
    assert_eq!(
        w.save_issue_draft(manual("ref-1", "request-2"), EPOCH.into())
            .unwrap(),
        SaveDraft::Replay
    );
    let found = Database::open_read_only(&path)
        .unwrap()
        .issue_submission(&scope(), "ref-1", EPOCH)
        .unwrap();
    let Lookup::Found(stored) = found else {
        panic!("the reference is stored");
    };
    let draft = stored.draft.expect("the first preview is kept");
    let DraftBinding::Manual(binding) = draft.snapshot.binding else {
        panic!("a manual binding");
    };
    assert_eq!(binding.request, "request-1");
}
