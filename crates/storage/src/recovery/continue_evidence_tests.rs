//! What a Continue of one run reads from the recovery claims. The expectations are written
//! out by hand from the contract: only the run's own claim rows are read, a prepared or
//! released claim matches by its old incarnation and an activated one by its new one, the
//! matches come back in `claim_id` order, and a row of the run that cannot be read is an
//! error instead of "no match".
use super::*;

const RUN: &str = "run-a";
const INCARNATION: &str = "inc-current";

fn database() -> Database {
    let db = Database::open_in_memory().unwrap();
    for (run, incarnation) in [(RUN, INCARNATION), ("run-b", "inc-b")] {
        db.conn
            .execute(
                "INSERT INTO resume_intents(run_id,incarnation,payload) VALUES(?1,?2,'{}')",
                params![run, incarnation],
            )
            .unwrap();
    }
    db
}

/// One claim of its own manifest; `old` and `new` are the member's incarnations.
fn claim(db: &Database, id: &str, state: &str, run: &str, old: &str, new: &str) {
    db.conn
        .execute(
            "INSERT INTO recovery_manifests VALUES(?1,2,1,0,1,0,'[]')",
            [format!("manifest-{id}")],
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES(?1,?2,?3)",
            params![id, format!("manifest-{id}"), state],
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO recovery_claim_members VALUES(?1,?2,?3,0,?4)",
            params![id, run, old, new],
        )
        .unwrap();
}

fn states(db: &Database, run: &str) -> Vec<(String, &'static str)> {
    db.recovery_continue_evidence(run)
        .unwrap()
        .unwrap()
        .matches
        .into_iter()
        .map(|m| {
            let state = match m.state {
                RecoveryClaimState::Prepared => "prepared",
                RecoveryClaimState::Activated => "activated",
                RecoveryClaimState::Released { .. } => "released",
            };
            (m.claim_id, state)
        })
        .collect()
}

#[test]
fn a_claim_matches_by_the_incarnation_its_state_names() {
    let db = database();
    claim(
        &db,
        "c1-prepared-old",
        "prepared",
        RUN,
        INCARNATION,
        "inc-next",
    );
    claim(
        &db,
        "c2-released-new",
        "released",
        RUN,
        "inc-earlier",
        INCARNATION,
    );
    claim(
        &db,
        "c3-activated-new",
        "activated",
        RUN,
        "inc-earlier",
        INCARNATION,
    );
    claim(
        &db,
        "c4-activated-old",
        "activated",
        RUN,
        INCARNATION,
        "inc-next",
    );
    claim(
        &db,
        "c5-released-old",
        "released",
        RUN,
        INCARNATION,
        "inc-next",
    );
    claim(&db, "c6-other-run", "activated", "run-b", "x", INCARNATION);
    assert_eq!(
        states(&db, RUN),
        [
            ("c1-prepared-old".to_owned(), "prepared"),
            ("c3-activated-new".to_owned(), "activated"),
            ("c5-released-old".to_owned(), "released"),
        ],
        "only these name the run's current incarnation the way their state matches it, by claim_id"
    );
    assert!(states(&db, "run-b").is_empty());
}

#[test]
fn a_run_without_an_intent_has_no_evidence_and_one_without_claims_has_none() {
    let db = database();
    assert!(db.recovery_continue_evidence("missing").unwrap().is_none());
    let evidence = db.recovery_continue_evidence(RUN).unwrap().unwrap();
    assert!(evidence.matches.is_empty());
    assert_eq!(evidence.intent.incarnation, INCARNATION);
}

#[test]
fn an_unreadable_claim_row_of_the_run_is_an_error_and_another_runs_does_not_reach_it() {
    let db = database();
    claim(&db, "c1-good", "activated", RUN, "x", INCARNATION);
    // The relational type is wrong: TEXT affinity keeps a BLOB as a BLOB.
    db.conn
        .execute(
            "INSERT INTO recovery_manifests VALUES('manifest-bad',2,1,0,1,0,'[]')",
            [],
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES('c2-bad','manifest-bad','activated')",
            [],
        )
        .unwrap();
    db.conn
        .execute(
            "INSERT INTO recovery_claim_members VALUES('c2-bad','run-b',X'0102',0,X'0304')",
            [],
        )
        .unwrap();
    assert_eq!(
        states(&db, RUN),
        [("c1-good".to_owned(), "activated")],
        "another run's corrupt claim does not stop this run"
    );
    assert!(
        db.recovery_continue_evidence("run-b").is_err(),
        "the run's own unreadable row is never read as no match"
    );
}

/// The claim reader refuses a member whose reserved revision is not a number, so the
/// evidence of that run does too, whatever its incarnation columns say.
#[test]
fn a_reserved_revision_that_is_not_a_number_is_an_error_of_that_run_alone() {
    let db = database();
    claim(&db, "c1-good", "activated", RUN, "x", INCARNATION);
    claim(&db, "c2-other", "activated", "run-b", "x", "inc-b");
    db.conn
        .execute(
            "UPDATE recovery_claim_members SET reserved_revision=X'0102' WHERE claim_id='c2-other'",
            [],
        )
        .unwrap();
    assert!(db.recovery_continue_evidence("run-b").is_err());
    assert_eq!(
        states(&db, RUN),
        [("c1-good".to_owned(), "activated")],
        "another run's bad row does not stop this run"
    );
}
