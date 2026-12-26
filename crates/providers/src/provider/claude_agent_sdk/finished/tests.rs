//! The host's side of the mark of a finished run's continuation: accepting an input, reading the
//! pending mark back, and what each refuses.

use super::*;
use crate::provider::claude_agent_sdk::{hub::install_host_services, intent::IntentKey};

fn install() -> tempfile::TempDir {
    let base = tempfile::tempdir().unwrap();
    install_host_services(sandbox::SpawnLedger::new(), base.path()).unwrap();
    base
}

fn input(text: &str, position: usize) -> AcceptedInput {
    AcceptedInput {
        prompt_id: format!("prompt-{position}"),
        position,
        text_digest: AcceptedInput::digest_of(text),
    }
}

fn dir(run: &str) -> RunDir {
    hub::host_services().unwrap().run_dir(run)
}

fn staged_for(run: &str) -> Intent {
    let pending = Intent::finished_pending(
        run,
        FinishedMark {
            stage: FinishedStage::Pending,
            input: input("staged", 1),
            refusal: None,
            unknown: false,
            completed: None,
            redo_of: None,
        },
    );
    pending
        .finished_staged(
            "boundary-1",
            IntentKey {
                checkpoint: "checkpoint-1".into(),
                cut: 2,
                before_digest: "before".into(),
                after_len: 1,
                after_digest: "after".into(),
            },
        )
        .unwrap()
}

// Given: a finished run with no record
// When: an input is accepted for it
// Then: its pending mark is on disk before anything else, with no text of the input, and reads
//       back whole; the general readers of the boundary record refuse it
#[test]
fn an_accepted_input_is_a_pending_mark_with_no_text() {
    let _base = install();
    assert_eq!(pending_of("run-a").unwrap(), None);
    accept_input("run-a", input("continue please", 3), true, Some(2)).unwrap();
    let view = pending_of("run-a").unwrap().unwrap();
    assert_eq!(view.input, input("continue please", 3));
    assert_eq!(
        (view.refusal, view.unknown, view.completed),
        (None, true, Some(2))
    );
    let bytes = std::fs::read_to_string(dir("run-a").0.join("intent.json")).unwrap();
    assert!(!bytes.contains("continue please"), "{bytes}");
    assert!(dir("run-a").read_intent().is_err());
}

// Given: a pending mark that holds a proof of completion and a refusal number
// When: another input is accepted for the same run, with no proof of its own
// Then: the input and the unknown flag are the new ones, the earlier proof is kept (the point
//       the host proved before the first input is still the point it proved) and the earlier
//       refusal is not (it was the refusal of the earlier input)
#[test]
fn a_second_input_takes_up_the_pending_mark_and_keeps_its_proof() {
    let _base = install();
    accept_input("run-b", input("first", 3), true, Some(2)).unwrap();
    let held = dir("run-b").read_intent_raw().unwrap().unwrap();
    dir("run-b")
        .write_intent(&held.with_refusal(Some(9)))
        .unwrap();
    assert_eq!(pending_of("run-b").unwrap().unwrap().refusal, Some(9));
    accept_input("run-b", input("second", 4), false, None).unwrap();
    let view = pending_of("run-b").unwrap().unwrap();
    assert_eq!(view.input, input("second", 4));
    assert_eq!(
        (view.refusal, view.unknown, view.completed),
        (None, false, Some(2))
    );
}

// Given: a run that holds a staged mark, another run's pending mark, a record of an ordinary
//        boundary, and one that holds a session record
// When: an input is accepted for it and its pending mark is asked for
// Then: nothing is recorded and each is refused (the staged mark by its stage), and the record
//       that was there is as it was
#[test]
fn an_input_is_accepted_only_over_no_record_or_the_runs_own_pending_mark() {
    let _base = install();
    type Make = Box<dyn Fn(&RunDir)>;
    let cases: [(&str, Make); 4] = [
        (
            "staged",
            Box::new(|run| run.write_intent(&staged_for("run-c")).unwrap()),
        ),
        (
            "another run's pending",
            Box::new(|run| {
                run.write_intent(&Intent::finished_pending(
                    "run-other",
                    FinishedMark {
                        stage: FinishedStage::Pending,
                        input: input("x", 1),
                        refusal: None,
                        unknown: false,
                        completed: None,
                        redo_of: None,
                    },
                ))
                .unwrap();
            }),
        ),
        (
            "ordinary",
            Box::new(|run| {
                run.write_intent(&Intent::new(
                    "run-c",
                    "boundary-1",
                    IntentKey::of("checkpoint-1", &[], &[]),
                    None,
                    Default::default(),
                    false,
                ))
                .unwrap();
            }),
        ),
        (
            "a session record",
            Box::new(|run| std::fs::write(run.0.join("binding.json"), b"{}").unwrap()),
        ),
    ];
    for (name, make) in cases {
        let run = dir("run-c");
        std::fs::remove_dir_all(&run.0).ok();
        std::fs::create_dir_all(&run.0).unwrap();
        make(&run);
        let before = (
            std::fs::read(run.0.join("intent.json")).ok(),
            std::fs::read(run.0.join("binding.json")).ok(),
        );
        assert!(
            accept_input("run-c", input("late", 5), false, None).is_err(),
            "{name}"
        );
        assert!(pending_of("run-c").is_err(), "{name}");
        let after = (
            std::fs::read(run.0.join("intent.json")).ok(),
            std::fs::read(run.0.join("binding.json")).ok(),
        );
        assert_eq!(before, after, "{name}: nothing was recorded");
    }
}

// Given: the digest of a text
// When: it is taken twice, and of another text
// Then: it is the same for the same text and differs for another
#[test]
fn the_digest_of_a_text_is_stable_and_tells_texts_apart() {
    assert_eq!(AcceptedInput::digest_of("a"), AcceptedInput::digest_of("a"));
    assert_ne!(AcceptedInput::digest_of("a"), AcceptedInput::digest_of("b"));
    assert_eq!(AcceptedInput::digest_of("a").len(), 64);
}

// Given: a build that keeps no evidence about the last request of a finished run
// When: it is asked
// Then: it says there is none, so the host's own proof of a completed turn decides
#[test]
fn this_build_keeps_no_evidence_of_the_last_request() {
    assert_eq!(last_request_evidence("run-d"), LastRequest::NoEvidence);
}

fn said(role: crate::Role, text: &str) -> crate::Message {
    crate::Message {
        role,
        content: vec![crate::ContentBlock::Text { text: text.into() }],
    }
}

/// The history a started boundary was made over (`before`) and what its checkpoint made of it
/// (`after`), each with the System section a comparison leaves out.
fn histories() -> (Vec<crate::Message>, Vec<crate::Message>) {
    let system = said(crate::Role::System, "instructions");
    (
        vec![
            system.clone(),
            said(crate::Role::User, "goal"),
            said(crate::Role::Assistant, "answer"),
            said(crate::Role::User, "carry on"),
        ],
        vec![system, said(crate::Role::User, "summary and carry on")],
    )
}

/// The staged mark a continuation of `run` over [`histories`] leaves.
fn write_started(run: &str) {
    let (before, after) = histories();
    let pending = Intent::finished_pending(
        run,
        FinishedMark {
            stage: FinishedStage::Pending,
            input: input("carry on", 2),
            refusal: None,
            unknown: false,
            completed: None,
            redo_of: None,
        },
    );
    let staged = pending
        .finished_staged(
            "boundary-1",
            IntentKey::of("ckpt-1", &visible(&before), &visible(&after)),
        )
        .unwrap();
    std::fs::create_dir_all(&dir(run).0).unwrap();
    dir(run).write_intent(&staged).unwrap();
}

fn mark_bytes(run: &str) -> Vec<u8> {
    std::fs::read(dir(run).0.join("intent.json")).unwrap()
}

// Given: a started continuation and the histories its boundary was made over
// When: a redo verifies them, with and without the committed checkpoint, and then with each fact
//       changed: the history before or with the checkpoint, the checkpoint's name, a message
//       added after an otherwise matching history, a history that already is the projection
// Then: only the two matching forms are proved, and nothing is ever written
#[test]
fn a_redo_proves_exactly_the_history_the_boundary_was_made_over() {
    let _base = install();
    write_started("run-p1");
    let marked = mark_bytes("run-p1");
    let evidence = staged_of("run-p1").unwrap().unwrap().evidence;
    let (before, after) = histories();
    let verify = |checkpoint: &str, before: &[crate::Message], after: Option<&[crate::Message]>| {
        verify_staged_redo("run-p1", evidence, checkpoint, before, after)
    };

    assert_eq!(verify("", &before, None), Ok(()));
    assert_eq!(verify("ckpt-1", &before, Some(&after)), Ok(()));

    let mut changed = before.clone();
    changed[1] = said(crate::Role::User, "another goal");
    let mut followed = before.clone();
    followed.push(said(crate::Role::User, "a later input"));
    let mut projected_followed = after.clone();
    projected_followed.push(said(crate::Role::User, "a later input"));
    let mut other_projection = after.clone();
    other_projection[1] = said(crate::Role::User, "another summary");
    for (name, refused) in [
        ("changed before", verify("", &changed, None)),
        ("followed before", verify("", &followed, None)),
        ("the projection", verify("", &after, None)),
        (
            "changed committed before",
            verify("ckpt-1", &changed, Some(&after)),
        ),
        (
            "followed committed before",
            verify("ckpt-1", &followed, Some(&after)),
        ),
        (
            "followed committed after",
            verify("ckpt-1", &before, Some(&projected_followed)),
        ),
        (
            "changed after",
            verify("ckpt-1", &before, Some(&other_projection)),
        ),
        (
            "another checkpoint",
            verify("ckpt-2", &before, Some(&after)),
        ),
    ] {
        let why = refused.expect_err(name);
        assert!(why.contains("does not match the history"), "{name}: {why}");
    }
    assert_eq!(mark_bytes("run-p1"), marked, "nothing was written");
}

// Given: a started continuation whose history was read and whose mark then changes: replaced by
//        another one, turned pending, turned into another run's, already redone, or with a
//        session record beside it
// When: the history is verified with the evidence of the first read
// Then: each is refused and left as it is
#[test]
fn a_redo_is_refused_once_the_record_is_not_the_one_the_input_was_read_from() {
    let _base = install();
    let (before, _) = histories();
    type Change = Box<dyn Fn(&str)>;
    let cases: [(&str, Change); 5] = [
        (
            "other bytes",
            Box::new(|run| {
                let mut bytes = mark_bytes(run);
                bytes.push(b'\n');
                std::fs::write(dir(run).0.join("intent.json"), bytes).unwrap();
            }),
        ),
        (
            "pending",
            Box::new(|run| {
                std::fs::remove_file(dir(run).0.join("intent.json")).unwrap();
                accept_input(run, input("carry on", 2), false, None).unwrap();
            }),
        ),
        (
            "another run's",
            Box::new(|run| {
                write_started("run-other");
                std::fs::write(dir(run).0.join("intent.json"), mark_bytes("run-other")).unwrap();
            }),
        ),
        (
            "already redone",
            Box::new(|run| {
                let held = dir(run).read_intent_raw().unwrap().unwrap();
                let key = held.key.clone();
                dir(run)
                    .write_intent(&held.redo_staged("boundary-2", key).unwrap())
                    .unwrap();
            }),
        ),
        (
            "a session record",
            Box::new(|run| std::fs::write(dir(run).0.join("binding.json"), b"{}").unwrap()),
        ),
    ];
    for (index, (name, change)) in cases.into_iter().enumerate() {
        let run = format!("run-p1-{index}");
        write_started(&run);
        let evidence = staged_of(&run).unwrap().unwrap().evidence;
        change(&run);
        let changed = mark_bytes(&run);
        assert!(
            verify_staged_redo(&run, evidence, "", &before, None).is_err(),
            "{name}"
        );
        assert_eq!(mark_bytes(&run), changed, "{name}: nothing was written");
    }
}

// Given: a started continuation, a pending mark, another run's started mark and a session record
// When: the staged mark is read
// Then: only the run's own started mark is given, with the digest of the very bytes on disk
#[test]
fn a_staged_view_carries_the_digest_of_the_bytes_it_was_read_from() {
    let _base = install();
    write_started("run-p5");
    let view = staged_of("run-p5").unwrap().unwrap();
    assert_eq!(
        view.evidence,
        RedoEvidence(sha2::Sha256::digest(mark_bytes("run-p5")).into())
    );
    assert_eq!(
        (
            view.boundary_id.as_str(),
            view.checkpoint.as_str(),
            view.redone
        ),
        ("boundary-1", "ckpt-1", false)
    );
    assert_eq!(view.input, input("carry on", 2));

    accept_input("run-p5-pending", input("carry on", 2), false, None).unwrap();
    assert_eq!(staged_of("run-p5-pending").unwrap(), None);
    std::fs::create_dir_all(&dir("run-p5-other").0).unwrap();
    std::fs::write(
        dir("run-p5-other").0.join("intent.json"),
        mark_bytes("run-p5"),
    )
    .unwrap();
    assert_eq!(staged_of("run-p5-other").unwrap(), None);
}

// Given: a started continuation, before and after its one redo
// When: each is read by the general reader, and the redone one as a build that does not know the
//       redo field reads it
// Then: the first refusal says nothing was done and that one more Continue redoes it once; the
//       second says it was already redone and offers no Continue; the older view is a staged
//       mark over the same record, which no build rewrites, so this build still refuses a redo
#[test]
fn a_redone_continuation_is_never_offered_again_even_after_an_older_build_read_it() {
    #[derive(serde::Deserialize)]
    struct OlderMark {
        stage: FinishedStage,
    }
    let _base = install();
    write_started("run-p3");
    let first = dir("run-p3").read_intent().unwrap_err().to_string();
    assert!(first.contains("Nothing was done now"), "{first}");
    assert!(first.contains("once more"), "{first}");
    assert!(first.contains("nothing was sent"), "{first}");

    let held = dir("run-p3").read_intent_raw().unwrap().unwrap();
    let key = held.key.clone();
    let redone = held.redo_staged("boundary-2", key.clone()).unwrap();
    assert_eq!(redone.redo_staged("boundary-3", key), None);
    dir("run-p3").write_intent(&redone).unwrap();
    let second = dir("run-p3").read_intent().unwrap_err().to_string();
    assert!(second.contains("already started again once"), "{second}");
    assert!(second.contains("nothing was sent"), "{second}");
    assert!(!second.contains("Press Continue"), "{second}");

    let written: serde_json::Value = serde_json::from_slice(&mark_bytes("run-p3")).unwrap();
    assert_eq!(written["format"], 2);
    assert_eq!(written["finished"]["redo_of"], "boundary-1");
    let older: OlderMark = serde_json::from_value(written["finished"].clone()).unwrap();
    assert_eq!(older.stage, FinishedStage::Staged);
    let view = staged_of("run-p3").unwrap().unwrap();
    assert!(view.redone);
    assert_eq!(view.refusal, second);
}
