//! The gate over the continuation of a finished run: stages of the same run race for one launch.
use super::*;
use providers::{
    provider::claude_agent_sdk::{AcceptedInput, accept_input, acknowledge_first_response},
    sdk_boundary::{FinishedFact, FinishedPhase},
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
