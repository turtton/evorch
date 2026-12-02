//! Which runs graph recovery owns, as seen by a lane delivery wake that must not race it.
use super::*;

fn owns(db: &Database, run: &str) -> bool {
    db.recovery_graph_owns_run(run).unwrap()
}

#[test]
fn a_captured_member_is_owned_while_its_component_may_retry_whatever_the_phase() {
    let db = Database::open_in_memory().unwrap();
    seed(&db, "a");
    seed(&db, "outside");
    let tx = create(&db);
    let tx = step(&db, tx, RestartMutation::BeginCapture(vec![expected("a")]));
    assert!(!owns(&db, "a"), "expected but not yet captured");
    let tx = step(&db, tx, RestartMutation::SaveComponent(component("a")));
    assert_eq!(tx.phase, RestartPhase::Capturing);
    assert!(
        owns(&db, "a"),
        "no claim exists yet: Capacity can defer one"
    );
    assert!(!owns(&db, "outside"));
    let tx = step(&db, tx, RestartMutation::QuarantineCold);
    assert_eq!(tx.phase, RestartPhase::Invalidated);
    assert!(
        !owns(&db, "a"),
        "a quarantined component is not a graph owner"
    );
}

#[test]
fn a_manifest_outside_any_restart_owns_only_its_current_resumable_members() {
    let db = Database::open_in_memory().unwrap();
    let manifest = |id: &str, run: &str, incarnation: &str, resume: u8, superseded: u8| {
        db.conn
            .execute(
                "INSERT INTO recovery_manifests VALUES(?1,2,1,?2,1,0,'[]')",
                params![id, superseded],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO recovery_members VALUES(?1,?2,?3,0,NULL,?4,'{}')",
                params![id, run, incarnation, resume],
            )
            .unwrap();
    };
    for run in ["current", "stale", "paused-off", "superseded", "no-intent"] {
        if run != "no-intent" {
            seed(&db, run);
        }
    }
    manifest("m-current", "current", "old", 1, 0);
    manifest("m-stale", "stale", "older", 1, 0);
    manifest("m-off", "paused-off", "old", 0, 0);
    manifest("m-superseded", "superseded", "old", 1, 1);
    manifest("m-no-intent", "no-intent", "old", 1, 0);
    assert!(owns(&db, "current"));
    for run in ["stale", "paused-off", "superseded", "no-intent"] {
        assert!(!owns(&db, run), "{run}");
    }
}

#[test]
fn a_claim_owns_its_member_only_while_it_matches_the_current_incarnation() {
    let db = Database::open_in_memory().unwrap();
    // (claim, state, old incarnation, new incarnation, run): the run's intent is `old`.
    let cases = [
        ("prepared-current", "prepared", "old", "new", true),
        ("prepared-stale", "prepared", "older", "new", false),
        // The activation produced this very incarnation, so it is the live claim.
        ("activated-current", "activated", "older", "old", true),
        // A later incarnation began: the activated claim is only evidence now.
        ("activated-past", "activated", "old", "newer", false),
        ("released", "released", "old", "new", false),
    ];
    for (claim, state, old, new, _) in cases {
        seed(&db, claim);
        db.conn
            .execute(
                "INSERT INTO recovery_manifests VALUES(?1,2,1,0,1,0,'[]')",
                [format!("m-{claim}")],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO recovery_claims(claim_id,manifest_id,state) VALUES(?1,?2,?3)",
                params![claim, format!("m-{claim}"), state],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO recovery_claim_members VALUES(?1,?1,?2,0,?3)",
                params![claim, old, new],
            )
            .unwrap();
    }
    for (claim, _, _, _, owned) in cases {
        assert_eq!(owns(&db, claim), owned, "{claim}");
    }
    assert!(!owns(&db, "no-intent-at-all"));
}
