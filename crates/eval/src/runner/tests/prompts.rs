//! Replays of a candidate that replaces prompt bodies: what each side is sent and
//! when a run is refused.

use super::*;

const MARKER: &str = "U1A-MARKER: answer in one line.";

fn candidate_text() -> String {
    format!("[eval_candidate.roles.worker]\nprompt = \"{MARKER}\"\n")
}

/// Pin `args` as `eval_start` does, the `[eval_candidate]` table resolved into the
/// candidate's configuration.
fn pin_candidate(fixture: &Fixture, args: &mut EvalArgs) -> Box<pins::PinnedRun> {
    let dir = fixture.user.path();
    let text = std::fs::read_to_string(args.candidate.as_ref().unwrap()).unwrap();
    let (value, section) = parse_overlay(&text, Some(dir)).unwrap();
    let candidate = Overlay {
        eval_candidate: Some(Arc::new(
            crate::candidate::resolve(&section.unwrap()).unwrap(),
        )),
        value,
        text,
    };
    let user = load_config(Some(dir), None, None).unwrap();
    let side = load_candidate_config(
        Some(dir),
        None,
        Some(&candidate.value),
        candidate.eval_candidate.as_ref(),
    )
    .unwrap();
    let inputs =
        pins::collect_from(Some(dir), None, None, Some(&candidate), &user, Some(&side)).unwrap();
    let pinned =
        pins::PinnedRun::new("thread-1".into(), inputs, user.clone(), user, Some(side)).unwrap();
    args.approved_digest = Some(pinned.digest.clone());
    Box::new(pinned)
}

fn steps(fixture: &Fixture) -> RunnerDeps {
    fixture.deps(vec![text("done")], vec![decision("finish", "")])
}

fn requests_sent(fixture: &Fixture) -> usize {
    fixture
        .agents
        .lock()
        .unwrap()
        .iter()
        .map(|model| model.requests().len())
        .sum()
}

#[tokio::test]
async fn a_replaced_prompt_is_sent_to_the_candidates_replay_only() {
    // Given: a run the core pinned and one started from the command line.
    for held in [true, false] {
        let fixture = Fixture::new().await;
        std::fs::write(fixture.user.path().join("config.toml"), "version = 3\n").unwrap();
        let mut args = fixture.args(Some(&candidate_text()));
        let mut deps = steps(&fixture);
        if held {
            deps.pinned = Some(pin_candidate(&fixture, &mut args));
        }

        // When: the evaluation runs.
        let evaluation = run(args, deps, |_| {}).await.unwrap();

        // Then: the baseline's replay, then the candidate's, and only the latter has the
        // replacement; the manifest records it.
        let prompts = fixture.system_prompts();
        assert_eq!(prompts.len(), 2, "held={held}");
        assert!(!prompts[0].contains(MARKER), "held={held}");
        assert!(prompts[1].contains(MARKER), "held={held}: {}", prompts[1]);
        let manifest = read_json(&evaluation.dir.join(output::MANIFEST_FILE));
        assert_eq!(manifest["changes"]["prompts"][0]["target"], "role:worker");
        assert_eq!(manifest["swapped_roles"], serde_json::json!([]));
    }
}

#[tokio::test]
async fn a_job_whose_pinned_run_is_gone_is_refused_although_nothing_changed() {
    // Given: the approval of a pinned run, with the pinned run itself gone.
    let fixture = Fixture::new().await;
    std::fs::write(fixture.user.path().join("config.toml"), "version = 3\n").unwrap();
    let mut args = fixture.args(Some(&candidate_text()));
    drop(pin_candidate(&fixture, &mut args));

    // When: the job runs it.
    let error = run(args, steps(&fixture), |_| panic!("no replay may start"))
        .await
        .unwrap_err();

    // Then: it is refused without a request.
    assert_eq!(error.to_string(), CHANGED_AFTER_START);
    assert_eq!(requests_sent(&fixture), 0);
}

#[tokio::test]
async fn a_baseline_preset_edited_after_the_pin_refuses_the_held_run() {
    // Given: a pinned run, and then another text for the prompt the candidate replaces.
    let fixture = Fixture::new().await;
    std::fs::write(fixture.user.path().join("config.toml"), "version = 3\n").unwrap();
    let mut args = fixture.args(Some(&candidate_text()));
    let mut deps = steps(&fixture);
    deps.pinned = Some(pin_candidate(&fixture, &mut args));
    let presets = fixture.user.path().join("presets");
    std::fs::create_dir_all(&presets).unwrap();
    std::fs::write(presets.join("role-worker.md"), "Edited after the start.").unwrap();

    // When: the job runs.
    let error = run(args, deps, |_| panic!("no replay may start"))
        .await
        .unwrap_err();

    // Then: the recorded change would not be what is compared, so nothing is sent.
    assert_eq!(error.to_string(), CHANGED_AFTER_START);
    assert_eq!(requests_sent(&fixture), 0);
}
