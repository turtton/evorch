use std::cell::RefCell;

use super::*;
use crate::cost::RequestUsage;

fn prompt(target: &str) -> PromptChange {
    PromptChange {
        target: target.into(),
        source: "inline".into(),
        baseline_hash: "before".into(),
        candidate_hash: "after".into(),
        baseline_models: Vec::new(),
        candidate_models: Vec::new(),
    }
}

fn request(run: &str, purpose: RequestPurpose, failed: bool) -> RequestUsage {
    RequestUsage {
        provider: "p".into(),
        profile: None,
        model: "m".into(),
        run_id: Some(run.into()),
        role: None,
        purpose: Some(purpose.as_str().into()),
        failed,
        input_tokens: 1,
        output_tokens: 1,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        service_tier: None,
        usage_reported: true,
    }
}

fn context(run: &str, role: &str, config_json: &str) -> RunContextRecord {
    RunContextRecord {
        run_id: run.into(),
        role: role.into(),
        name: run.into(),
        parent_run_id: None,
        config_json: config_json.into(),
        messages_json: "[]".into(),
        checkpoints_json: "[]".into(),
        terminal_phase: "Done".into(),
        restorable: false,
        updated_at_ns: 0,
        host_inputs_json: "[]".into(),
    }
}

fn ids<const N: usize>(runs: [&str; N]) -> BTreeSet<String> {
    runs.into_iter().map(str::to_owned).collect()
}

#[test]
fn a_prompt_is_used_by_the_runs_of_its_role_or_category_that_completed_a_request() {
    // Given: a root, two Workers of different categories, one whose only request failed
    // and one that only another purpose's request is on record for.
    let record = RunRecord {
        requests: vec![
            request("root", RequestPurpose::Agent, false),
            request("quick", RequestPurpose::Agent, false),
            request("quick", RequestPurpose::Agent, false),
            request("wide", RequestPurpose::Agent, false),
            request("failed", RequestPurpose::Agent, true),
            request("compacted", RequestPurpose::Compaction, false),
        ],
        events: Vec::new(),
    };
    let prompts = [
        prompt("role:orchestrator"),
        prompt("role:worker"),
        prompt("category:quick"),
        prompt("category:focused"),
        prompt("category:plan-review"),
    ];
    let read = RefCell::new(Vec::new());

    // When: the replay is observed.
    let observed = observe(&prompts, &record, |runs| {
        read.borrow_mut().push(runs.to_vec());
        Ok::<_, String>(vec![
            context("root", "Orchestrator", r#"{"category":null}"#),
            context("quick", "Worker", r#"{"category":"quick"}"#),
            context("wide", "Worker", r#"{"category":"wide"}"#),
        ])
    });

    // Then: the contexts were read once, for the runs with a successful agent request, and
    // another category of the same role does not count for a category.
    assert_eq!(
        read.into_inner(),
        [["quick", "root", "wide"].map(str::to_owned).to_vec()]
    );
    assert_eq!(
        observed,
        PromptUse::Read(vec![
            ids(["root"]),
            ids(["quick", "wide"]),
            ids(["quick"]),
            ids([]),
            ids([]),
        ])
    );
    assert_eq!(observed.runs(3), None);
    assert!(
        observed
            .unused_reason("category:focused")
            .contains("no candidate run of `category:focused` completed a model request")
    );
}

#[test]
fn unreadable_evidence_shows_nothing_as_used() {
    let record = RunRecord {
        requests: vec![request("root", RequestPurpose::Agent, false)],
        events: Vec::new(),
    };
    let prompts = [prompt("role:orchestrator")];

    // A failed read, and a run whose settings are not JSON.
    let failed = observe(&prompts, &record, |_| Err("no such table".to_owned()));
    assert_eq!(failed, PromptUse::Unreadable("no such table".into()));
    assert_eq!(failed.runs(0), None);
    assert!(
        failed
            .unused_reason("role:orchestrator")
            .contains("could not be read")
    );
    let garbled = observe(&prompts, &record, |_| {
        Ok::<_, String>(vec![context("root", "Orchestrator", "{")])
    });
    assert_eq!(garbled, PromptUse::Read(vec![ids([])]));
    assert!(
        PromptUse::Missing
            .unused_reason("role:orchestrator")
            .contains("left no record")
    );
}
