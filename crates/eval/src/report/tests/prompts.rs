//! Reports of a candidate that replaces prompt bodies.

use std::sync::Arc;

use super::*;
use crate::changes::{self, PromptChange};

const UNUSED_WIDE: &str = "no candidate run of `category:wide` completed a model request";

fn replaced(target: &str) -> PromptChange {
    PromptChange {
        target: target.into(),
        source: "inline".into(),
        baseline_hash: format!("baseline-text-of-{target}"),
        candidate_hash: format!("candidate-text-of-{target}"),
        baseline_models: vec![model("api", ProviderTypeConfig::OpenAi, "gpt-9")],
        candidate_models: vec![model("api", ProviderTypeConfig::OpenAi, "gpt-9")],
    }
}

/// What a replay records of each `(run, role, category, requested)`: a successful agent
/// request when `requested`, and its saved context.
fn evidence(fixture: &Fixture, label: &str, runs: &[(&str, &str, Option<&str>, bool)]) {
    let database = fixture
        .dir()
        .join(format!("runs/{label}-1"))
        .join(output::DATABASE_FILE);
    let storage = storage::Storage::open(storage::StorageConfig {
        db_path: database,
        ..storage::StorageConfig::default()
    })
    .unwrap();
    let handle = storage.handle();
    for (run, role, category, requested) in runs {
        if *requested {
            let mut request = usage(&format!("{label}-{run}"), "api", "gpt-9", "agent", 10);
            request.run_id = Some((*run).into());
            handle.record_usage_requests(vec![request]).unwrap();
        }
        handle
            .upsert_run_context(&storage::RunContextRecord {
                run_id: (*run).into(),
                role: (*role).into(),
                name: (*run).into(),
                parent_run_id: None,
                config_json: serde_json::json!({ "category": category }).to_string(),
                messages_json: "[]".into(),
                checkpoints_json: "[]".into(),
                terminal_phase: "Done".into(),
                restorable: false,
                updated_at_ns: 1,
                host_inputs_json: "[]".into(),
            })
            .unwrap();
    }
}

/// The manifest replaces `targets`, with no role swapped.
fn replacing(fixture: &Fixture, targets: &[&str], affected: &[&str]) {
    edit_manifest(fixture, |manifest| {
        manifest.swapped_roles.clear();
        manifest.changes = Changes {
            prompts: targets.iter().map(|target| replaced(target)).collect(),
            affected_roles: affected.iter().map(|role| (*role).to_owned()).collect(),
            ..Changes::default()
        };
    });
}

fn system_texts(fixture: &Fixture) -> Vec<String> {
    fixture
        .judges
        .lock()
        .unwrap()
        .iter()
        .flat_map(|model| model.requests())
        .map(|messages| {
            let ContentBlock::Text { text } = &messages[0].content[0] else {
                panic!("text instruction");
            };
            text.clone()
        })
        .collect()
}

fn focused(side: &serde_json::Value, run: &str) -> bool {
    side["delegated_outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|output| output["run_id"] == run)
        .unwrap_or_else(|| panic!("{run} in {side}"))["focus"]
        .as_bool()
        .unwrap()
}

fn not_applied(report: &Report) -> Vec<String> {
    report
        .breakdown
        .validity
        .pending
        .iter()
        .filter(|pending| pending.kind == PendingKind::NotApplied)
        .map(|pending| pending.reason.clone())
        .collect()
}

fn markdown_of(fixture: &Fixture) -> String {
    std::fs::read_to_string(fixture.dir().join(output::REPORT_MARKDOWN_FILE)).unwrap()
}

#[tokio::test]
async fn a_replaced_prompt_is_in_focus_beside_a_description_change_in_both_orders() {
    // Given: the worker's `read` description and the explorer's prompt change together. The
    // candidate's explorer was sent the prompt but froze no description, its worker did
    // both, and no run had the `wide` category.
    let fixture = Fixture::new(None, CONFIG);
    describe_read(&fixture, Some(applied_read()));
    edit_manifest(&fixture, |manifest| {
        manifest.changes.prompts = ["role:explorer", "category:quick", "category:wide"]
            .into_iter()
            .map(replaced)
            .collect();
        manifest.changes.affected_roles = vec!["explorer".into(), "worker".into()];
    });
    evidence(
        &fixture,
        CANDIDATE,
        &[
            ("candidate-explorer", "Explorer", None, true),
            ("candidate-worker", "Worker", Some("quick"), true),
        ],
    );
    let deps = fixture.deps(judge_answers_without_problem()).await;

    // When: the directory is reported.
    let reports = report(fixture.args(false), &deps).await.unwrap();

    // Then: in both orders the explorer is in focus on the candidate's side, and the
    // comparison is told only the targets and hashes, in the presented order.
    let requests = fixture.judge_requests();
    for (request, candidate, first, second) in [
        (0, "B", "baseline", "candidate"),
        (1, "A", "candidate", "baseline"),
    ] {
        let comparison = &requests[request];
        assert!(focused(&comparison[candidate], "candidate-explorer"));
        let prompt = &comparison["changes"]["prompts"][0];
        assert_eq!(prompt["target"], "role:explorer");
        assert_eq!(
            prompt["prompt_hash_A"],
            format!("{first}-text-of-role:explorer")
        );
        assert_eq!(
            prompt["prompt_hash_B"],
            format!("{second}-text-of-role:explorer")
        );
        assert_eq!(
            prompt.as_object().unwrap().len(),
            3,
            "no source, model or use is told: {prompt}"
        );
        assert!(comparison.get("prompts_used").is_none());
    }

    // Then: the analysis is told which replacement a candidate run used, and every
    // instruction extends its list of differences.
    assert_eq!(
        requests[2]["prompts_used"],
        serde_json::json!([
            {"target": "role:explorer", "used": true},
            {"target": "category:quick", "used": true},
            {"target": "category:wide", "used": false},
        ])
    );
    for instruction in system_texts(&fixture) {
        assert!(
            instruction.contains(
                "a third kind of difference besides `role_bindings` and `tool_descriptions`"
            ),
            "{instruction}"
        );
    }

    // Then: the report lists the replacements, says the difference has several kinds, and
    // holds the judgment for the one no run used.
    let markdown = markdown_of(&fixture);
    for line in [
        "- Prompt of `role:explorer` replaced (inline):",
        "Several kinds of difference changed at once",
        "- Replaced prompt of `role:explorer`: used in 1 of 1 candidate replay(s)",
        "- Replaced prompt of `category:wide`: used in 0 of 1 candidate replay(s); pending",
    ] {
        assert!(markdown.contains(line), "{line}: {markdown}");
    }
    let reasons = not_applied(&reports[0]);
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(reasons[0].contains(UNUSED_WIDE), "{reasons:?}");
}

#[tokio::test]
async fn a_root_that_requested_used_the_prompt_and_a_run_that_ended_before_did_not() {
    // Given: a root that completed a request and a planner that ended before its first one.
    let fixture = Fixture::new(None, CONFIG);
    replacing(
        &fixture,
        &["role:orchestrator", "role:planner"],
        &["orchestrator", "roles.planner"],
    );
    evidence(
        &fixture,
        CANDIDATE,
        &[
            ("root", "Orchestrator", None, true),
            ("candidate-planner", "Planner", None, false),
        ],
    );
    let deps = fixture.deps(judge_answers_without_problem()).await;

    // When: the directory is reported.
    let reports = report(fixture.args(false), &deps).await.unwrap();

    // Then: only the root's prompt is used, and a prompt-only candidate is described.
    let prompts = &reports[0].breakdown.effective_changes.prompts;
    assert_eq!(prompts[0].used_in, ["candidate-1"]);
    assert_eq!(prompts[1].not_used_in, ["candidate-1"]);
    let markdown = markdown_of(&fixture);
    assert!(!markdown.contains("None recorded."), "{markdown}");
    assert!(!markdown.contains("Several kinds of difference"));
}

#[tokio::test]
async fn a_replay_without_a_record_leaves_the_replaced_prompt_pending() {
    // Given: a candidate replay whose database is gone.
    let fixture = Fixture::new(None, CONFIG);
    replacing(&fixture, &["role:orchestrator"], &["orchestrator"]);
    std::fs::remove_file(
        fixture
            .dir()
            .join("runs/candidate-1")
            .join(output::DATABASE_FILE),
    )
    .unwrap();
    let deps = fixture.deps(judge_answers_without_problem()).await;

    // When: the directory is reported.
    let reports = report(fixture.args(false), &deps).await.unwrap();

    // Then: the report is written, and holds the judgment for the missing record.
    let reasons = not_applied(&reports[0]);
    assert!(
        reasons.len() == 1 && reasons[0].contains("the candidate replay left no record"),
        "{reasons:?}"
    );
}

#[tokio::test]
async fn the_judge_warns_of_a_replaced_prompt_the_final_review_sends_to_its_model_family() {
    // Given: a Reviewer bound to another family than the judge, whose final reviews run on
    // the judge's family, and a candidate that replaces the Reviewer's prompt.
    let config = format!(
        "{CONFIG}{JUDGE_BINDING}\n[agents.reviewer]\nmodels = [{{ route = \"orchestrator\" }}]\n\
         [agents.worker]\nmodels = [{{ route = \"orchestrator\" }}]\n\
         review_models = [{{ route = \"judge\" }}]\n"
    );
    let baseline = Config::load_standalone_text(&config).unwrap();
    let mut candidate = baseline.clone();
    candidate.eval_candidate = Some(Arc::new(config::EvalCandidate {
        prompts: config::PromptOverrides {
            roles: [(
                "reviewer".to_owned(),
                config::PromptBody::new("review harder".into(), config::PromptSource::Inline),
            )]
            .into(),
            ..config::PromptOverrides::default()
        },
    }));
    let diff = changes::prompt_changes(&baseline, &candidate, None)
        .unwrap()
        .unwrap();
    let builtin = runtime::tool_descriptions::BuiltinCatalog::for_evaluation().unwrap();
    let derived = changes::derive(&baseline, &candidate, &builtin, Some(&diff)).unwrap();
    assert!(roles::swapped_roles(&baseline, &candidate).is_empty());
    let fixture = Fixture::new(None, &config);
    edit_manifest(&fixture, |manifest| {
        manifest.swapped_roles.clear();
        manifest.changes = derived;
    });
    let deps = fixture.deps(judge_answers_without_problem()).await;

    // When: the directory is reported.
    let reports = report(fixture.args(false), &deps).await.unwrap();

    // Then: the warning names the prompt, and it is not recorded as a model swap.
    let warning = reports[0]
        .warnings
        .iter()
        .find(|warning| warning.kind == WarningKind::SelfPreference)
        .expect("a self-preference warning");
    assert!(
        warning
            .message
            .contains("the prompt of `role:reviewer` is replaced for gemini-9"),
        "{}",
        warning.message
    );
    assert!(reports[0].swapped_roles.is_empty());
}
