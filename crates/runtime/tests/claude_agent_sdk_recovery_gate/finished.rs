//! The gate over the continuation of a finished run: stages of the same run race for one launch.
use super::*;
use providers::{
    provider::claude_agent_sdk::{
        AcceptedInput, HostProc, accept_input, acknowledge_first_response, staged_of,
    },
    sdk_boundary::{FinishedFact, FinishedPhase, RedoEvidence},
};

/// The runs' first turns are answered and saved, they end as finished runs (the session ends with
/// the run and only its launch record stays), and the host accepts a message of the user for
/// each: the pending mark of the continuation.
async fn finished(rig: &Rig, runs: &[&str]) -> Vec<Restored> {
    let mut restored = Vec::new();
    for run in runs {
        let answered = rig
            .client
            .send(&rig.auth, &first_request(run))
            .await
            .unwrap();
        let run_dir = run_copy_dir(run).unwrap();
        let saved = vec![message(Role::User, "hello"), answered.message.clone()];
        acknowledge_first_response(run, || saved.clone());
        release_run(run);
        restored.push(Restored {
            run: (*run).to_owned(),
            run_dir,
            before: vec![
                saved[0].clone(),
                saved[1].clone(),
                message(Role::User, LATEST),
            ],
            changed: after_checkpoint_changed(run),
        });
    }
    rig.settle().await;
    assert_eq!(live_sessions(), 0, "every run finished");
    for run in &restored {
        assert!(!run.run_dir.join("binding.json").exists(), "{}", run.run);
        accept_input(
            &run.run,
            AcceptedInput {
                prompt_id: "prompt-1".into(),
                position: 2,
                text_digest: AcceptedInput::digest_of(LATEST),
            },
            false,
            Some(2),
        )
        .unwrap();
    }
    restored
}

/// The stage of the continuation of a finished run: one host summary over its history.
async fn finished_stage(client: &ClaudeAgentSdkClient, restored: &Restored) -> Entered {
    let boundary = SdkBoundary::new(
        "boundary-1",
        &restored.run,
        vec![
            BoundaryFact::Finished(FinishedFact {
                phase: FinishedPhase::Stopped,
                last_request_unknown: false,
                redo: None,
            }),
            BoundaryFact::Compaction {
                checkpoint: "ckpt-1".into(),
            },
        ],
    )
    .unwrap();
    match client
        .stage_summary_boundary(&restored.changed, &restored.before, &boundary)
        .await
    {
        Ok(candidate) => Entered {
            word: None,
            text: None,
            candidate: Some(candidate),
            live: false,
        },
        Err(error) => failed(&error),
    }
}

// Given: a finished run whose continuation's stage is held just before its candidate's process is
//        spawned (the staged mark is written), and eight more stages of the run released together
// When: they all ask, and then the held stage goes on and is adopted
// Then: every one of the eight is refused as `recovering` and starts nothing (the model, the
//       ledger and the run's records, the staged mark included, are as they were); the held stage
//       is the one candidate and the one launch (the children one candidate registers, counted on
//       a control run), and once adopted the mark of the continuation is gone
#[tokio::test(flavor = "multi_thread")]
async fn racing_stages_of_a_finished_run_launch_exactly_one() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = finished(&rig, &["g6-run", "g6-control"]).await;
    let (run, control) = (&runs[0], &runs[1]);

    let before_control = rig.registered();
    let alone = finished_stage(&rig.client, control).await;
    assert_not_refused(&alone);
    assert!(alone.candidate.is_some(), "{:?}", alone.text);
    let one = rig.registered() - before_control;
    assert!(one > 0, "a candidate starts a session");
    drop(alone);
    rig.settle().await;

    let base = rig.registered();
    let held = hold_spawns_for_tests(true).unwrap();
    let (client, owned) = (rig.client.clone(), Arc::new(clone_of(run)));
    let mut first = tokio::spawn({
        let (client, owned) = (client.clone(), owned.clone());
        async move { finished_stage(&client, &owned).await }
    });
    tokio::select! {
        () = held.reached() => {}
        _ = &mut first => panic!("the first stage ended before its launch was held"),
    }
    let before = rig.snapshot(run);
    assert!(
        before.names.contains(&"intent.json".to_owned()),
        "the staged mark stands: {:?}",
        before.names
    );
    let marked = std::fs::read(run.run_dir.join("intent.json")).unwrap();
    let mut events = rig.bus.subscribe();

    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let burst: Vec<_> = (0..8)
        .map(|_| {
            let (client, owned, barrier) = (client.clone(), owned.clone(), barrier.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                finished_stage(&client, &owned).await
            })
        })
        .collect();
    for entered in burst {
        assert_refused(&entered.await.unwrap(), "recovering");
    }
    assert_eq!(
        rig.snapshot(run),
        before,
        "the eight refusals changed nothing"
    );
    assert_eq!(
        std::fs::read(run.run_dir.join("intent.json")).unwrap(),
        marked,
        "the staged mark is the one the first stage wrote"
    );
    assert_eq!(gate_diagnostics(&mut events).len(), 8);

    held.release();
    let staged = first.await.unwrap();
    hold_spawns_for_tests(false);
    assert_not_refused(&staged);
    let candidate = staged.candidate.expect("the held stage is the candidate");
    assert_eq!(rig.registered() - base, one, "one candidate, one launch");
    assert_eq!(rig.mock.requests().len(), 2, "nothing reached the model");

    candidate.adopt("boundary-1", "ckpt-1").unwrap();
    assert!(
        !run.run_dir.join("intent.json").exists(),
        "adopting the candidate ends the mark of the continuation"
    );
    release_run(&run.run);
    release_run(&control.run);
    rig.settle().await;
}

/// The boundary of the one redo of a started continuation, over the record `evidence` names.
fn redo_boundary(restored: &Restored, boundary: &str, evidence: RedoEvidence) -> SdkBoundary {
    SdkBoundary::new(
        boundary,
        &restored.run,
        vec![
            BoundaryFact::Finished(FinishedFact {
                phase: FinishedPhase::Error,
                last_request_unknown: true,
                redo: Some(evidence),
            }),
            BoundaryFact::Compaction {
                checkpoint: "ckpt-2".into(),
            },
        ],
    )
    .unwrap()
}

async fn redo_stage(
    client: &ClaudeAgentSdkClient,
    restored: &Restored,
    evidence: RedoEvidence,
    proc: &dyn ProcSource,
) -> Result<StagedCandidate, ProviderError> {
    client
        .stage_summary_boundary_observing(
            &restored.changed,
            &restored.before,
            &redo_boundary(restored, "boundary-2", evidence),
            proc,
        )
        .await
}

// Given: a finished run whose continuation was started (its candidate was handed on and dropped),
//        and the evidence the host read it with
// When: the redo is staged over a changed record, while the old processes run, and with its
//       launch failing; then staged for real, dropped, and staged once more
// Then: the first three are refused or fail with the started mark byte for byte as it was; the
//       real redo leaves a mark that names the boundary it redoes, and no later redo goes on
#[tokio::test(flavor = "multi_thread")]
async fn a_redo_stage_writes_its_mark_only_after_the_evidence_and_the_stop_hold() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let rig = Rig::new().await;
    let runs = finished(&rig, &["g6-redo"]).await;
    let run = &runs[0];
    let started = finished_stage(&rig.client, run).await;
    assert_not_refused(&started);
    drop(started);
    rig.settle().await;
    let mark = run.run_dir.join("intent.json");
    let marked = std::fs::read(&mark).unwrap();
    let evidence = staged_of(&run.run).unwrap().unwrap().evidence;
    let requests = rig.mock.requests().len();

    // The record is not the one the history was verified against any more.
    let mut changed = marked.clone();
    changed.push(b'\n');
    std::fs::write(&mark, &changed).unwrap();
    let registered = rig.registered();
    let refused = redo_stage(&rig.client, run, evidence, &HostProc).await;
    assert!(refused.is_err());
    assert_eq!(std::fs::read(&mark).unwrap(), changed);
    assert_eq!(rig.registered(), registered, "nothing was launched");
    std::fs::write(&mark, &marked).unwrap();

    let refused = redo_stage(&rig.client, run, evidence, &Alive::of(run)).await;
    let text = refused.err().expect("the old tree runs").to_string();
    assert!(text.contains(STOP_UNCONFIRMED_TAG), "{text}");
    assert_eq!(std::fs::read(&mark).unwrap(), marked);
    assert_eq!(rig.registered(), registered, "nothing was launched");

    // A redo that fails before its candidate is armed leaves the started mark as it found it.
    fail_the_spawn_for_tests(true);
    let failed = redo_stage(&rig.client, run, evidence, &HostProc).await;
    fail_the_spawn_for_tests(false);
    assert!(failed.is_err());
    assert_eq!(std::fs::read(&mark).unwrap(), marked);
    rig.settle().await;

    // The failed launch is unconfirmed: the stop has to be confirmed, as for any such launch.
    let refused = redo_stage(&rig.client, run, evidence, &HostProc).await;
    assert!(refused.is_err());
    assert_eq!(std::fs::read(&mark).unwrap(), marked);
    let refusal = current_refusal(&run.run).expect("the refusal is held");
    assert_eq!(grant_continue(&run.run, Some(refusal)), Some(refusal));

    let candidate = redo_stage(&rig.client, run, evidence, &HostProc)
        .await
        .expect("the redo is staged");
    drop(candidate);
    rig.settle().await;
    let redone = std::fs::read(&mark).unwrap();
    let written: serde_json::Value = serde_json::from_slice(&redone).unwrap();
    assert_eq!(written["finished"]["redo_of"], "boundary-1");
    assert_eq!(written["boundary_id"], "boundary-2");
    let view = staged_of(&run.run).unwrap().unwrap();
    assert!(view.redone);
    let registered = rig.registered();
    let again = redo_stage(&rig.client, run, view.evidence, &HostProc).await;
    let text = again.err().expect("never redone twice").to_string();
    assert!(text.contains("already started again once"), "{text}");
    assert_eq!(std::fs::read(&mark).unwrap(), redone);
    assert_eq!(rig.registered(), registered, "nothing was launched");
    assert_eq!(rig.mock.requests().len(), requests, "nothing was sent");

    release_run(&run.run);
    rig.settle().await;
}
