//! `eval_start` and `eval_apply_config` with an `[eval_candidate]` table.

use super::*;

const REPLACED: &str = "[eval_candidate.roles.worker]\nprompt = \"U1A-MARKER\"\n";

/// A fixture with the pinned sample `thread-1`, whose root is a Worker.
async fn sampled() -> Fixture {
    let fixture = Fixture::new();
    fixture.with_routes();
    fixture.thread("thread-1").await;
    fixture.pin("thread-1", "skipped the failing test").await;
    fixture
}

fn config_file(fixture: &Fixture) -> Vec<u8> {
    std::fs::read(fixture.user.path().join("config.toml")).unwrap()
}

async fn start(fixture: &Fixture, candidate: &str, common: Option<&str>) -> ToolResult {
    let mut args = json!({"thread_id": "thread-1", "candidate": candidate, "repeat": 1});
    if let Some(common) = common {
        args["common"] = common.into();
    }
    fixture.call_in_run("eval_start", args).await
}

/// Nothing was made for a job: no group, no process and no pinned run.
fn nothing_started(fixture: &Fixture) {
    assert!(!fixture.user.path().join("eval").exists());
    assert!(fixture.service.pending_runs().is_empty());
}

#[tokio::test]
async fn a_replaced_prompt_is_pinned_on_the_candidate_side_only() {
    // Given: a pinned sample.
    let fixture = sampled().await;
    let before = config_file(&fixture);

    // When: an evaluation that only replaces the worker's prompt is started.
    let result = start(&fixture, REPLACED, None).await;

    // Then: it starts and reports the replacement.
    assert!(!result.is_error, "{}", result.content);
    let value: Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(value["changes"]["prompts"][0]["target"], "role:worker");
    assert_eq!(value["swapped_roles"], json!([]));

    // Then: only the candidate's pinned configuration carries it, and the user's
    // configuration is neither written nor reloaded.
    let dir = PathBuf::from(value["evaluations"][0]["dir"].as_str().unwrap());
    let pinned = fixture
        .service
        .pending_runs()
        .peek(dir.file_name().unwrap().to_str().unwrap())
        .expect("pinned for its job");
    assert!(pinned.user.eval_candidate.is_none());
    assert!(pinned.baseline.eval_candidate.is_none());
    let carried = pinned.candidate.as_ref().unwrap().eval_candidate.as_ref();
    assert_eq!(carried.unwrap().prompts.roles["worker"].text, "U1A-MARKER");
    assert_ne!(
        pinned.inputs.baseline_prompts_hash,
        *pinned.inputs.candidate_prompts_hash.as_ref().unwrap()
    );
    assert_eq!(config_file(&fixture), before);
    assert_eq!(fixture.host.reloads.load(Ordering::SeqCst), 0);
    let _ = fixture.notice().await;
    fixture.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_preset_edited_between_the_comparison_and_the_pin_refuses_the_start() {
    // Given: a candidate that writes the baseline's own prompt, so no body differs, beside a
    // binding change; and the baseline's preset edited while the start is being checked.
    let fixture = sampled().await;
    let presets = fixture.user.path().join("presets");
    std::fs::create_dir_all(&presets).unwrap();
    let preset = presets.join("role-worker.md");
    std::fs::write(&preset, "Same text.").unwrap();
    let candidate = "[agents.worker.generation]\ntemperature = 0.2\n\
                     [eval_candidate.roles.worker]\nprompt = \"Same text.\"\n";
    let edited = preset.clone();
    *fixture.host.on_model_access.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(edited, "Another text.").unwrap();
    }));

    // When: the evaluation is started.
    let result = start(&fixture, candidate, None).await;

    // Then: it is refused for the baseline's texts, with no job and so no request.
    assert!(
        result.is_error
            && result.content.contains(
                "the prompt texts changed while this evaluation was being checked (baseline \
                 prompts"
            ),
        "{}",
        result.content
    );
    nothing_started(&fixture);
}

#[tokio::test]
async fn unsupported_candidates_are_refused_as_the_schema_tells() {
    // Given: a pinned sample, and the schema of `eval_start`.
    let fixture = sampled().await;
    let schema = fixture.tool("eval_start").schema();
    let told = schema["properties"]["candidate"]["description"]
        .as_str()
        .unwrap();

    // Then: the schema offers inline prompts only.
    assert!(told.contains("with inline `prompt` text"), "{told}");
    assert!(!told.contains("prompt_file"), "{told}");

    // When / Then: what it does not offer is refused, and so is the table in the common
    // overlay.
    let file = start(
        &fixture,
        "[eval_candidate.roles.worker]\nprompt_file = \"worker.md\"\n",
        None,
    )
    .await;
    assert!(
        file.is_error
            && file.content.contains("the candidate overlay is unusable")
            && file.content.contains("not supported by this build yet"),
        "{}",
        file.content
    );
    let common = start(&fixture, REPLACED, Some(REPLACED)).await;
    assert!(
        common.is_error
            && common
                .content
                .contains("`eval_candidate` cannot be set by a common overlay"),
        "{}",
        common.content
    );
    nothing_started(&fixture);
}

#[tokio::test]
async fn a_candidate_table_is_never_applied_even_without_the_rest() {
    // Given: the user's configuration.
    let fixture = Fixture::new();
    let before = config_file(&fixture);
    let mut events = fixture.bus.subscribe();

    // When: overlays with the table are applied, alone and beside an applicable change.
    for overlay in [
        REPLACED.to_owned(),
        format!("[agents.worker.generation]\ntemperature = 0.2\n{REPLACED}"),
    ] {
        let result = fixture
            .call_in_run("eval_apply_config", json!({"overlay": overlay}))
            .await;

        // Then: refused before the user is asked, and nothing is written.
        assert!(
            result.is_error
                && result
                    .content
                    .contains("`eval_candidate` is evaluation-only"),
            "{}",
            result.content
        );
    }
    assert!(
        events
            .drain_pending_snapshot()
            .iter()
            .all(|event| !matches!(
                event.kind,
                EventKind::Tool(ToolEvent::ApprovalRequested { .. })
            ))
    );
    assert_eq!(config_file(&fixture), before);
    assert_eq!(fixture.host.reloads.load(Ordering::SeqCst), 0);
}
