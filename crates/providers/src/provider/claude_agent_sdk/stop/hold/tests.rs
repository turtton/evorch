//! The refusal of an unconfirmed stop and its one-time confirmation: what the two records are
//! taken for, when a grant is valid, which entries void it, and what a run re-enters with. Every
//! look at the process table is given as a judgement, so that no process is needed, and nothing
//! here waits: the operations are synchronous.

use super::*;
use crate::{
    provider::claude_agent_sdk::{
        hub,
        intent::TreeRecord,
        stop::{self, RecordFault, hooks},
    },
    sdk_boundary::RestartFact,
};

/// A run directory under the process's host services (taking turns with the tests that replace
/// them) and a run ID of its own: the hold table is the process's, so two tests never share an ID.
struct Rig {
    _turn: tokio::sync::MutexGuard<'static, ()>,
    dir: RunDir,
    run: String,
}

impl Rig {
    async fn new(name: &str) -> Self {
        let turn = hub::host_turn().await;
        hub::install_test_base();
        let run = format!("hold-{name}");
        let dir = hub::host_services().unwrap().run_dir(&run);
        std::fs::create_dir_all(&dir.0).unwrap();
        forget(&run);
        let rig = Self {
            _turn: turn,
            dir,
            run,
        };
        rig.remove(LAUNCH_FILE);
        rig.remove(BINDING_FILE);
        rig
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.0.join(name)
    }

    fn put(&self, name: &str, bytes: &[u8]) {
        self.remove(name);
        std::fs::write(self.path(name), bytes).unwrap();
    }

    fn remove(&self, name: &str) {
        let path = self.path(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path).unwrap(),
            Ok(_) => std::fs::remove_file(path).unwrap(),
            Err(_) => {}
        }
    }

    /// The record's file becomes a directory of the same name: a record that cannot be read.
    fn unreadable(&self, name: &str) {
        self.remove(name);
        std::fs::create_dir(self.path(name)).unwrap();
    }

    fn view(&self) -> StopHoldView {
        stop_hold_for_tests(&self.run).expect("a hold")
    }

    /// A refusal of the stop (with the facts and the verified binding digest given): the number
    /// of the hold it leaves.
    fn refuse(&self, cause: StopCause, facts: &[BoundaryFact], verified: Option<Digest32>) -> u64 {
        let verdict = decide(
            &self.dir,
            &self.run,
            Err(StopRefusal::of(cause)),
            facts,
            verified,
        );
        assert!(matches!(verdict, Verdict::Refuse(_)), "{cause:?}");
        self.view().refusal
    }

    fn decide(&self, cause: StopCause) -> Verdict {
        decide(&self.dir, &self.run, Err(StopRefusal::of(cause)), &[], None)
    }

    fn decide_with_evidence(&self) -> Verdict {
        decide(&self.dir, &self.run, evidence(), &[], None)
    }

    fn grant(&self, observed: Option<u64>) -> Option<u64> {
        grant_in(&self.dir, &self.run, observed)
    }
}

fn evidence() -> Result<StopEvidence, StopRefusal> {
    Ok(StopEvidence {
        tree: TreeRecord::default(),
    })
}

fn passed(verdict: &Verdict) -> bool {
    matches!(verdict, Verdict::Pass)
}

fn refused_number(rig: &Rig, verdict: &Verdict) -> u64 {
    assert!(matches!(verdict, Verdict::Refuse(_)));
    rig.view().refusal
}

fn restart() -> BoundaryFact {
    BoundaryFact::Cold(RestartFact {
        old_build: Some("old".into()),
        new_build: Some("new".into()),
        ..RestartFact::default()
    })
}

// Given: records that are absent, files, a directory, a link, a file past the launch record's
//        size limit, and a read that fails once
// When: their identities are taken
// Then: absence, the digest of the bytes, and the unconfirmable are told apart; the launch record
//       has a size limit and the binding has none; a failed read is unconfirmable once
#[tokio::test]
async fn identities_tell_absence_bytes_and_unconfirmable_apart() {
    let rig = Rig::new("u1").await;
    let launch = || identity_of(&rig.dir, &rig.run, IdentityRecord::Launch);
    let binding = || identity_of(&rig.dir, &rig.run, IdentityRecord::Binding);
    assert_eq!(launch(), Identity::Absent);
    assert_eq!(binding(), Identity::Absent);

    rig.put(LAUNCH_FILE, b"one");
    let one = launch();
    assert_eq!(one, Identity::Digest(sha(b"one")));
    rig.put(LAUNCH_FILE, b"two");
    assert!(!launch().same(&one), "other bytes, other identity");
    rig.put(LAUNCH_FILE, b"not a record at all {");
    assert!(
        matches!(launch(), Identity::Digest(_)),
        "unparsable bytes still have one"
    );

    rig.unreadable(LAUNCH_FILE);
    assert_eq!(launch(), Identity::Unconfirmable, "a directory");
    rig.remove(LAUNCH_FILE);
    std::os::unix::fs::symlink("/nonexistent", rig.path(LAUNCH_FILE)).unwrap();
    assert_eq!(launch(), Identity::Unconfirmable, "a link");

    rig.remove(LAUNCH_FILE);
    let past = std::fs::File::create(rig.path(LAUNCH_FILE)).unwrap();
    past.set_len(MAX_RECORD_BYTES + 1).unwrap();
    drop(past);
    assert_eq!(
        launch(),
        Identity::Unconfirmable,
        "past the launch record's limit"
    );
    let past = std::fs::File::create(rig.path(BINDING_FILE)).unwrap();
    past.set_len(MAX_RECORD_BYTES + 1).unwrap();
    drop(past);
    assert!(
        matches!(binding(), Identity::Digest(_)),
        "the binding has no limit"
    );

    rig.put(LAUNCH_FILE, b"one");
    fail_next_identity_read_for_tests(&rig.run, IdentityRecord::Launch);
    assert_eq!(
        launch(),
        Identity::Unconfirmable,
        "the read that was made to fail"
    );
    assert_eq!(
        launch(),
        Identity::Digest(sha(b"one")),
        "and only that read"
    );
    fail_next_identity_read_for_tests(&rig.run, IdentityRecord::Launch);
    assert!(
        matches!(binding(), Identity::Digest(_)),
        "a failure scripted for one record leaves the other"
    );
    assert_eq!(launch(), Identity::Unconfirmable);
}

// Given: every pair of identities
// When: they are compared
// Then: only two absences, or two digests of the same bytes, are the same; an unconfirmable one is
//       not the same as anything, itself included
#[test]
fn an_unconfirmable_identity_never_matches_even_itself() {
    let (a, b) = (Identity::Digest([1; 32]), Identity::Digest([2; 32]));
    assert!(Identity::Absent.same(&Identity::Absent));
    assert!(a.same(&a));
    assert!(!a.same(&b));
    assert!(!Identity::Absent.same(&a));
    assert!(!a.same(&Identity::Absent));
    for other in [Identity::Absent, a, Identity::Unconfirmable] {
        assert!(!Identity::Unconfirmable.same(&other));
        assert!(!other.same(&Identity::Unconfirmable));
    }
}

// Given: a refusal made on a launch record and a binding
// When: its number is granted and consumed, with the records as they were and after a different
//       readable record, a record that cannot be read (at the grant and at the consumption), bytes
//       that parse as nothing, another binding, and a return to the first records
// Then: the grant is valid only on the very identities of the refusal; a void number is never
//       restored; a number that is not the hold's, or none, grants nothing and leaves a newer
//       hold grantable
#[tokio::test]
async fn a_grant_is_valid_only_on_the_identities_it_was_refused_on() {
    let rig = Rig::new("u3").await;
    let (launch_a, launch_b) = (b"launch-a".as_slice(), b"launch-b".as_slice());
    rig.put(LAUNCH_FILE, launch_a);
    rig.put(BINDING_FILE, b"binding-a");
    let verified = Some(sha(b"binding-a"));

    // The control: unchanged records.
    let n = rig.refuse(StopCause::LaunchUnconfirmed, &[restart()], verified);
    assert_eq!(rig.grant(Some(n)), Some(n));
    assert_eq!(rig.view().granted, Some(n));
    assert_eq!(rig.grant(Some(n)), None, "granted once");
    assert!(passed(&rig.decide(StopCause::LaunchUnconfirmed)));
    let spent = rig.view();
    assert!(
        spent.spent && spent.granted.is_none(),
        "consumed: {spent:?}"
    );
    let next = refused_number(&rig, &rig.decide(StopCause::LaunchUnconfirmed));
    assert!(next > n, "the next refusal has the next number");
    assert_eq!(rig.grant(Some(n)), None, "the old number is not the hold's");

    // Another readable launch record, at the grant; coming back does not restore the number.
    let n = rig.view().refusal;
    rig.put(LAUNCH_FILE, launch_b);
    assert_eq!(rig.grant(Some(n)), None);
    assert!(rig.view().spent, "the number is void");
    rig.put(LAUNCH_FILE, launch_a);
    assert_eq!(
        rig.grant(Some(n)),
        None,
        "and does not come back with the record"
    );

    // Bytes that parse as nothing are still an identity, and another one.
    let n = refused_number(&rig, &rig.decide(StopCause::RecordInvalid));
    assert_eq!(rig.grant(Some(n)), Some(n));
    rig.put(LAUNCH_FILE, b"{ not json");
    assert!(
        !passed(&rig.decide(StopCause::RecordInvalid)),
        "a grant on a launch record whose bytes changed"
    );

    // Another binding, at the consumption.
    rig.put(LAUNCH_FILE, launch_a);
    let n = refused_number(&rig, &rig.decide(StopCause::NotRecorded));
    assert_eq!(rig.grant(Some(n)), Some(n));
    rig.put(BINDING_FILE, b"binding-b");
    assert!(!passed(&rig.decide(StopCause::NotRecorded)));
    rig.put(BINDING_FILE, b"binding-a");

    // A record that cannot be read at the refusal: no grant is possible on it.
    rig.unreadable(LAUNCH_FILE);
    let n = refused_number(&rig, &rig.decide(StopCause::RecordInvalid));
    assert!(rig.view().launch_unconfirmable);
    assert_eq!(rig.grant(Some(n)), None, "unreadable at the grant");
    rig.put(LAUNCH_FILE, launch_a);

    // A read that fails once, at the grant and at the consumption; the verified digest is kept.
    let verdict = decide(
        &rig.dir,
        &rig.run,
        Err(StopRefusal::of(StopCause::NotRecorded)),
        &[restart()],
        verified,
    );
    let n = refused_number(&rig, &verdict);
    fail_next_identity_read_for_tests(&rig.run, IdentityRecord::Launch);
    assert_eq!(rig.grant(Some(n)), None);
    let view = rig.view();
    assert!(view.spent && view.verified && view.facts == 1, "{view:?}");
    let n = refused_number(&rig, &rig.decide(StopCause::NotRecorded));
    assert_eq!(rig.grant(Some(n)), Some(n));
    fail_next_identity_read_for_tests(&rig.run, IdentityRecord::Binding);
    match rig.decide(StopCause::NotRecorded) {
        Verdict::Refuse(refused) => assert!(refused.unreadable),
        Verdict::Pass => panic!("a binding that could not be read passed"),
    }
    assert!(rig.view().binding_unconfirmable);
    assert!(rig.view().refusal > n);

    // A number that is none, or not the hold's, grants nothing and leaves the hold as it is.
    rig.put(BINDING_FILE, b"binding-a");
    let n = refused_number(&rig, &rig.decide(StopCause::NotRecorded));
    assert_eq!(rig.grant(None), None);
    assert_eq!(rig.grant(Some(n - 1)), None);
    assert_eq!(rig.grant(Some(n + 1)), None);
    let view = rig.view();
    assert!(!view.spent && view.granted.is_none(), "{view:?}");
    assert_eq!(
        rig.grant(Some(n)),
        Some(n),
        "the newer hold is still grantable"
    );
}

// Given: a grant, and positive evidence at the stage
// When: the stage is decided with evidence on records that did not change, and then on records
//       that changed and returned before a launch that fails before it can mark
// Then: the evidence lets it through both times; an unchanged record leaves the grant for the
//       launch's marker; a change that was seen voids the number for good, and it does not come
//       back with the record; the hold stays and the next refusal has a new number
#[tokio::test]
async fn evidence_on_changed_records_still_voids_the_number() {
    let rig = Rig::new("u3-cv1").await;
    rig.put(LAUNCH_FILE, b"launch-a");
    rig.put(BINDING_FILE, b"binding-a");
    let n = rig.refuse(StopCause::NotRecorded, &[], None);

    assert_eq!(rig.grant(Some(n)), Some(n));
    assert!(passed(&rig.decide_with_evidence()));
    let view = rig.view();
    assert_eq!(
        (view.granted, view.spent),
        (Some(n), false),
        "an unchanged record: the grant is still there for the launch's marker"
    );

    rig.put(LAUNCH_FILE, b"launch-b");
    assert!(passed(&rig.decide_with_evidence()), "evidence passes");
    assert!(rig.view().spent, "the change was seen");
    rig.put(LAUNCH_FILE, b"launch-a");
    assert_eq!(rig.grant(Some(n)), None);
    assert!(
        !passed(&rig.decide(StopCause::NotRecorded)),
        "a refusal that is not evidence is refused"
    );
    assert!(rig.view().refusal > n);
}

// Given: a valid grant
// When: the stop is judged as still running
// Then: it is refused with a new number, grant or not; any other cause passes on a valid grant
#[tokio::test]
async fn still_running_wins_over_a_valid_grant() {
    let rig = Rig::new("u4").await;
    rig.put(LAUNCH_FILE, b"launch");
    let n = rig.refuse(StopCause::NotRecorded, &[], None);
    assert_eq!(rig.grant(Some(n)), Some(n));
    let next = refused_number(&rig, &rig.decide(StopCause::StillRunning));
    assert!(next > n);
    assert_eq!(rig.view().granted, None);
    assert_eq!(rig.grant(Some(n)), None);
    assert_eq!(rig.grant(Some(next)), Some(next));
    assert!(
        passed(&rig.decide(StopCause::Unobservable)),
        "any other cause passes once"
    );
}

// Given: a valid grant
// When: every launch entry runs: a marker that is written, one that is replaced by a removal (the
//       write fails, the removal is durable), one that cannot be either, and the three branches of
//       the check of a changed credential
// Then: each voids the number before it does anything and leaves the hold; a launch marked while
//       the record is absent, whose record is then absent again, does not bring the grant back
#[tokio::test]
async fn every_launch_entry_voids_the_grant_and_keeps_the_hold() {
    let rig = Rig::new("u5").await;
    let granted = |rig: &Rig| {
        let verdict = rig.decide(StopCause::NotRecorded);
        let n = refused_number(rig, &verdict);
        assert_eq!(rig.grant(Some(n)), Some(n));
        n
    };
    let voided = |rig: &Rig, n: u64| {
        let view = rig.view();
        assert_eq!(view.refusal, n, "the hold stays");
        assert!(view.spent && view.granted.is_none(), "{view:?}");
        assert_eq!(rig.grant(Some(n)), None);
    };

    let n = granted(&rig);
    let ticket = stop::mark(&rig.dir, &rig.run).unwrap();
    voided(&rig, n);

    let launched = stop::Launched::new(&rig.dir, &rig.run, &ticket, None);
    assert!(matches!(
        stop::finish(ticket, None),
        stop::Finished::Written(_)
    ));
    let n = granted(&rig);
    let check = stop::mark_check(&launched).unwrap();
    assert!(matches!(check, stop::CheckMark::Owned(_)), "{check:?}");
    voided(&rig, n);
    drop(check);

    // Another launch's record: the check skips it, and still voids the number.
    let other = stop::mark(&rig.dir, &rig.run).unwrap();
    assert!(matches!(
        stop::finish(other, None),
        stop::Finished::Written(_)
    ));
    let n = granted(&rig);
    let check = stop::mark_check(&launched).unwrap();
    assert!(matches!(check, stop::CheckMark::Skip), "{check:?}");
    voided(&rig, n);

    // No record at all: removed durably, and unattributed.
    rig.remove(LAUNCH_FILE);
    let n = granted(&rig);
    let check = stop::mark_check(&launched).unwrap();
    assert!(
        matches!(check, stop::CheckMark::Unattributed(_)),
        "{check:?}"
    );
    voided(&rig, n);
    drop(check);

    // The marker is replaced by a durable removal: the write fails, the removal succeeds.
    let n = granted(&rig);
    hooks::script(&rig.run, vec![RecordFault::Io, RecordFault::None]);
    let ticket = stop::mark(&rig.dir, &rig.run).unwrap();
    assert_eq!(ticket.expect(), stop::Expect::Cleared);
    voided(&rig, n);
    drop(ticket);

    // Neither the write nor the removal: refused, and the number is void all the same.
    let n = granted(&rig);
    hooks::script(&rig.run, vec![RecordFault::Io, RecordFault::Io]);
    assert!(stop::mark(&rig.dir, &rig.run).is_err());
    voided(&rig, n);

    // The record is absent at the refusal, a launch marks it and it is absent again: the number
    // of before the launch does not come back.
    rig.remove(LAUNCH_FILE);
    let n = granted(&rig);
    let ticket = stop::mark(&rig.dir, &rig.run).unwrap();
    rig.remove(LAUNCH_FILE);
    drop(ticket);
    voided(&rig, n);
    let verdict = rig.decide(StopCause::NotRecorded);
    assert!(
        refused_number(&rig, &verdict) > n,
        "a new refusal on the absent record has a new number"
    );
}

// Given: a refusal whose number is granted by several threads at once, and then consumed by
//        several decisions at once, with a launch marker racing them, two hundred times
// When: they all start together
// Then: one grant is given, and one decision lets through at most
#[tokio::test]
async fn concurrent_grants_decisions_and_launches_spend_a_grant_once() {
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    const THREADS: usize = 6;
    let rig = Rig::new("u6").await;
    rig.put(LAUNCH_FILE, b"launch");
    rig.put(BINDING_FILE, b"binding");
    for round in 0..200 {
        let n = rig.refuse(StopCause::NotRecorded, &[], None);
        let granted = AtomicUsize::new(0);
        let barrier = Arc::new(Barrier::new(THREADS));
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let barrier = barrier.clone();
                let (rig, granted) = (&rig, &granted);
                scope.spawn(move || {
                    barrier.wait();
                    if rig.grant(Some(n)).is_some() {
                        granted.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(
            granted.load(Ordering::SeqCst),
            1,
            "round {round}: one grant"
        );

        let passes = AtomicUsize::new(0);
        let barrier = Arc::new(Barrier::new(THREADS));
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let barrier = barrier.clone();
                let (rig, passes) = (&rig, &passes);
                scope.spawn(move || {
                    barrier.wait();
                    if thread == 0 {
                        // A launch's marker: it lets nothing through, and voids the grant.
                        let _records = records();
                        invalidate(&rig.run);
                    } else if passed(&rig.decide(StopCause::NotRecorded)) {
                        passes.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert!(
            passes.load(Ordering::SeqCst) <= 1,
            "round {round}: at most one pass"
        );
    }
}

// Given: a refusal that kept facts and the digest of the binding they were verified against
// When: the run re-enters on that binding, on another, on one that cannot be read, on none, and
//       again on the first; the entries that end a hold run; a read of the binding is made to fail
// Then: the facts are carried only on the verified binding's bytes; any other voids the number and
//       keeps the facts and the digest; a hold with no facts carries nothing; the retry of a stage
//       is recognized by its restart; the end of the hold's life (a launch, a deletion, a new core)
//       carries nothing; and the hold's own read failures do not touch the re-entry
#[tokio::test]
async fn held_facts_follow_only_the_binding_they_were_refused_on() {
    let rig = Rig::new("u7").await;
    rig.put(LAUNCH_FILE, b"launch");
    rig.put(BINDING_FILE, b"binding-a");
    let facts = [
        restart(),
        BoundaryFact::Seal {
            calls: vec!["c1".into()],
        },
    ];
    let verified = Some(sha(b"binding-a"));
    let n = rig.refuse(StopCause::NotRecorded, &facts, verified);
    let carried = |rig: &Rig| held_restart_in(&rig.dir, &rig.run);

    assert_eq!(carried(&rig), Some(facts.to_vec()), "the verified binding");
    assert!(!rig.view().spent);
    assert_eq!(
        held_retry(&rig.run, &[restart()], false),
        Some((n, sha(b"binding-a")))
    );
    assert_eq!(
        held_retry(
            &rig.run,
            &[BoundaryFact::Cold(RestartFact::default())],
            false
        ),
        None
    );
    assert_eq!(held_retry(&rig.run, &[], false), None);

    rig.put(BINDING_FILE, b"binding-b");
    assert_eq!(carried(&rig), None, "another binding");
    let view = rig.view();
    assert!(view.spent && view.facts == 2 && view.verified, "{view:?}");
    rig.unreadable(BINDING_FILE);
    assert_eq!(carried(&rig), None, "a binding that cannot be read");
    rig.remove(BINDING_FILE);
    assert_eq!(carried(&rig), None, "no binding");
    rig.put(BINDING_FILE, b"binding-a");
    assert_eq!(
        carried(&rig),
        Some(facts.to_vec()),
        "back on the verified one"
    );
    assert!(rig.view().spent, "the number stays void");

    // The hold's own failed identity read is not the re-entry's.
    fail_next_identity_read_for_tests(&rig.run, IdentityRecord::Binding);
    assert_eq!(carried(&rig), Some(facts.to_vec()));
    assert_eq!(
        identity_of(&rig.dir, &rig.run, IdentityRecord::Binding),
        Identity::Unconfirmable,
        "the failure is still there for the hold's own read"
    );

    // A hold with no facts, or an unactivated restore's, carries nothing.
    let unactivated = BoundaryFact::Unactivated {
        restart: RestartFact::default(),
        evidence: None,
    };
    rig.refuse(StopCause::NotRecorded, &[unactivated], verified);
    assert_eq!(rig.view().facts, 0, "an unactivated restore is never kept");
    assert_eq!(carried(&rig), None);
    rig.refuse(StopCause::NotRecorded, &[], verified);
    assert_eq!(carried(&rig), None);

    // The number is only void when it is the hold's: the check of a retry that read the binding.
    let n = rig.refuse(StopCause::NotRecorded, &facts, verified);
    let seen = |bytes: &[u8]| Seen::Bytes(sha(bytes));
    check_verified(&rig.run, n, &seen(b"binding-a"));
    assert!(!rig.view().spent, "the same bytes");
    check_verified(&rig.run, n + 1, &seen(b"binding-b"));
    assert!(!rig.view().spent, "the hold is no longer that number");
    for (name, what) in [
        ("other bytes", seen(b"binding-b")),
        ("unreadable", Seen::Unreadable),
        ("absent", Seen::Absent),
    ] {
        let n = rig.refuse(StopCause::NotRecorded, &facts, verified);
        check_verified(&rig.run, n, &what);
        let view = rig.view();
        assert!(view.spent && view.refusal == n, "{name}: {view:?}");
        assert!(view.facts == 2 && view.verified, "{name}: the hold is kept");
    }

    // The end of a hold's life.
    rig.refuse(StopCause::NotRecorded, &facts, verified);
    launched(&rig.run);
    assert_eq!(
        (current_refusal(&rig.run), carried(&rig)),
        (None, None),
        "launched"
    );
    rig.refuse(StopCause::NotRecorded, &facts, verified);
    forget(&rig.run);
    assert_eq!(
        (current_refusal(&rig.run), carried(&rig)),
        (None, None),
        "forgotten"
    );
    assert!(!retains(&rig.run));
    rig.refuse(StopCause::NotRecorded, &facts, verified);
    assert!(retains(&rig.run));
}

// Given: retirement outcomes noted for a run, and its hold
// When: it is refused, granted, consumed, voided and ended
// Then: the noted outcomes are as they were: a hold keeps its own table and never reads or writes
//       the retirements that others rely on
#[tokio::test]
async fn a_hold_never_touches_retirement_outcomes() {
    let rig = Rig::new("u8").await;
    hub::note_retirement_for_tests(&rig.run, Err("a tree that could not be stopped".into()));
    hub::note_retirement_for_tests(&rig.run, Ok(()));
    let before = hub::retirement_outcomes_for_tests(&rig.run);
    rig.put(LAUNCH_FILE, b"launch");
    let n = rig.refuse(StopCause::StillRunning, &[restart()], Some(sha(b"x")));
    assert_eq!(rig.grant(Some(n)), Some(n));
    drop(rig.decide(StopCause::NotRecorded));
    {
        let _records = records();
        invalidate(&rig.run);
    }
    let _ = held_restart_in(&rig.dir, &rig.run);
    forget(&rig.run);
    assert_eq!(hub::retirement_outcomes_for_tests(&rig.run), before);
}

// Given: faults scripted for a run's launch record (writes and removals) and a read of it made to
//        fail, as another test of the run's writers would
// When: the hold takes identities, refuses, grants and consumes
// Then: the scripted faults and the failing read are still there for their own operations: the
//       hold reads through its own path and never consumes them
#[tokio::test]
async fn identity_reads_leave_scripted_record_faults_in_place() {
    let rig = Rig::new("u9").await;
    rig.put(LAUNCH_FILE, b"launch");
    hooks::script(&rig.run, vec![RecordFault::Io, RecordFault::DirSync]);
    hooks::fail_read(&rig.run);
    let n = rig.refuse(StopCause::NotRecorded, &[], None);
    assert_eq!(rig.grant(Some(n)), Some(n));
    assert!(passed(&rig.decide(StopCause::NotRecorded)));
    assert_eq!(hooks::next_fault(&rig.run), RecordFault::Io);
    assert_eq!(hooks::next_fault(&rig.run), RecordFault::DirSync);
    assert_eq!(hooks::next_fault(&rig.run), RecordFault::None);
    assert!(
        hooks::read_fails(&rig.run),
        "the record read that was made to fail"
    );
}

// Given: a hold, and a core that installs its services again (a new core in one process)
// When: the services are installed
// Then: no hold of the earlier core is left, and the records on disk are as they were
#[tokio::test]
async fn a_new_core_starts_with_no_hold() {
    let rig = Rig::new("u10").await;
    rig.put(LAUNCH_FILE, b"launch");
    rig.refuse(StopCause::NotRecorded, &[restart()], Some(sha(b"binding")));
    assert!(retains(&rig.run));
    let base = tempfile::tempdir().unwrap();
    hub::install_host_services(sandbox::SpawnLedger::new(), base.path()).unwrap();
    assert_eq!(current_refusal(&rig.run), None);
    assert!(!retains(&rig.run));
    assert!(rig.path(LAUNCH_FILE).exists(), "nothing was removed");
}

// Given: what a core holds after refusing the summary of a run no restart activated (its batch
//        alone), after a summary that keeps no fact, and after a restart's summary of a batch
// When: a later stage asks whether it retries the refusal
// Then: an unactivated stage is a retry only of the very batch alone (its calls, their order and
//       the stop point); nothing else is, and a restart keeps its own rule
#[tokio::test]
async fn an_unactivated_batch_is_retried_only_over_the_very_batch() {
    use crate::sdk_boundary::StopPoint;
    let rig = Rig::new("u11").await;
    rig.put(LAUNCH_FILE, b"launch");
    rig.put(BINDING_FILE, b"binding");
    let batch = |calls: &[&str], stopped_at| BoundaryFact::CompletedBatch {
        calls: calls.iter().map(|call| (*call).to_owned()).collect(),
        stopped_at,
    };
    let held = batch(&["c1", "c2"], StopPoint::ToolsApplied);
    let verified = Some(sha(b"binding"));

    // A batch held unproven is retried as unproven only, never as applied, nor the other way.
    let unproven = batch(&["c1", "c2"], StopPoint::Unknown);
    let n = rig.refuse(
        StopCause::NotRecorded,
        std::slice::from_ref(&unproven),
        verified,
    );
    assert_eq!(
        held_retry(&rig.run, std::slice::from_ref(&unproven), true),
        Some((n, sha(b"binding")))
    );
    assert_eq!(
        held_retry(&rig.run, std::slice::from_ref(&held), true),
        None
    );

    let n = rig.refuse(
        StopCause::NotRecorded,
        std::slice::from_ref(&held),
        verified,
    );
    assert_eq!(
        held_retry(&rig.run, std::slice::from_ref(&held), true),
        Some((n, sha(b"binding")))
    );
    for other in [
        batch(&["c2", "c1"], StopPoint::ToolsApplied),
        batch(&["c1"], StopPoint::ToolsApplied),
        batch(&["c1", "c2"], StopPoint::BeforeModelRequest),
        unproven,
    ] {
        assert_eq!(held_retry(&rig.run, &[other], true), None);
    }
    assert_eq!(
        held_retry(&rig.run, std::slice::from_ref(&held), false),
        None
    );
    assert_eq!(held_retry(&rig.run, &[], true), None);
    assert_eq!(held_retry(&rig.run, &[restart(), held.clone()], true), None);

    rig.refuse(StopCause::NotRecorded, &[], verified);
    assert_eq!(held_retry(&rig.run, &[], true), None, "a hold with no fact");
    assert_eq!(
        held_retry(&rig.run, std::slice::from_ref(&held), true),
        None
    );

    let restarted = [restart(), held.clone()];
    let n = rig.refuse(StopCause::NotRecorded, &restarted, verified);
    assert_eq!(
        held_retry(&rig.run, &restarted, false),
        Some((n, sha(b"binding")))
    );
    assert_eq!(
        held_retry(&rig.run, std::slice::from_ref(&held), true),
        None
    );
}
