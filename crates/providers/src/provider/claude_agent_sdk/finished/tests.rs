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
