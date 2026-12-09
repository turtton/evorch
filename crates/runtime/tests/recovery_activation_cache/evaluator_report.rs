//! The Evaluator reads one replay's final report and shell executions through `eval_report`
//! (`run`, `report_offset`, `shell_offset`), and `eval_save_sample` offers the
//! `successful_shell_commands` check. A conversation that already ran a read-only tool under the
//! previous definitions resumes on a build whose catalog differs only in those two definitions:
//! one tools-only, one-request cache boundary on the Evaluator path, not a history replacement.
//! Reading a long report page after page is then ordinary tool use: each page is a new call whose
//! result is appended, never a rewrite of what was sent. The real Evaluator tools supply the new
//! definitions and execute against a real evaluation directory; only catalog selection of the
//! predecessor is emulated, as for the other catalog changes in this suite.
use super::*;
use eval::driver::{FinalOutput, FinalSource, Status};
use eval::evaluator::{EvaluatorContext, EvaluatorHost};
use eval::output::{BindingSummary, Manifest, RunEntry, StartSummary};
use eval::replay_evidence::ReplayEvidence;
use providers::ToolSpec;

const REPORT: &str = "eval_report";
const SAVE: &str = "eval_save_sample";
const EVALUATION: &str = "20261020-000000-thread-1";

/// `eval_report`'s description before `run` existed, written out rather than derived.
const PREDECESSOR_REPORT: &str = "Without arguments, list recent evaluations with their state and progress, and the groups eval_start launched. With group, show each of that group's evaluations with its state, progress or one-line result, and a per-thread table. With dir, summarize that evaluation's report: per-aspect results with the judge's reasons, run statuses and metrics, costs, warnings and the process analysis. Only directories under the evaluation directory can be read. It reads progress or a result; it is not how to wait: call wait with no arguments for a group you started, and do not call this repeatedly to detect completion.";

/// `eval_report`'s input before `run`, `report_offset` and `shell_offset`.
fn predecessor_report_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": {"type": "string", "minLength": 1, "description": "An evaluation directory name as listed, or its path."},
            "group": {"type": "string", "minLength": 1, "description": "A group id from eval_start or the listing."},
        },
        "additionalProperties": false,
    })
}

/// `eval_save_sample`'s `checks` before `successful_shell_commands`.
fn predecessor_checks_schema() -> Value {
    let scope = json!({
        "description": "The runs the check looks at.",
        "oneOf": [
            {"const": "tree"},
            {
                "type": "object",
                "properties": {"roles": {"type": "array", "items": {"type": "string", "minLength": 1}, "minItems": 1}},
                "required": ["roles"],
                "additionalProperties": false,
            },
        ],
    });
    let calls = json!({"enum": ["direct", "including_children"]});
    json!({
        "type": "array",
        "maxItems": 32,
        "description": "Typed conditions on the recorded thread; there is no expression language. Every check names scope ({\"roles\": [..]} or \"tree\") and tool checks name calls (\"direct\" or \"including_children\", the latter also counting calls made inside run_js).",
        "items": {"oneOf": [
            {
                "type": "object",
                "description": "A tool succeeded at least min and/or at most max times.",
                "properties": {
                    "type": {"const": "successful_calls"},
                    "tool": {"type": "string", "minLength": 1},
                    "min": {"type": "integer", "minimum": 1},
                    "max": {"type": "integer", "minimum": 0},
                    "scope": scope,
                    "calls": calls,
                },
                "required": ["type", "tool", "scope", "calls"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "description": "A tool ended in an error at most max times.",
                "properties": {
                    "type": {"const": "tool_errors"},
                    "tool": {"type": "string", "minLength": 1},
                    "max": {"type": "integer", "minimum": 0},
                    "scope": scope,
                    "calls": calls,
                },
                "required": ["type", "tool", "max", "scope", "calls"],
                "additionalProperties": false,
            },
            {
                "type": "object",
                "description": "A diagnostic code was raised at most max times.",
                "properties": {
                    "type": {"const": "diagnostics"},
                    "code": {"type": "string", "minLength": 1},
                    "max": {"type": "integer", "minimum": 0},
                    "scope": scope,
                },
                "required": ["type", "code", "max", "scope"],
                "additionalProperties": false,
            },
        ]},
    })
}

/// The catalog of the build before this change: the successor's with those two definitions of
/// that build, nothing else.
pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let mut old = successor.to_vec();
    if let Some(report) = old.iter_mut().find(|tool| tool.name == REPORT) {
        report.description = PREDECESSOR_REPORT.into();
        report.description_overridden = false;
        report.input_schema = predecessor_report_schema();
    }
    if let Some(save) = old.iter_mut().find(|tool| tool.name == SAVE) {
        save.input_schema["properties"]["checks"] = predecessor_checks_schema();
    }
    old
}

/// Only `eval_report` and `eval_save_sample` changed, to the words of this build, and nothing
/// but the tool definitions differs across the boundary.
pub(super) fn assert_transition(
    wire: Wire,
    requests: &[Value],
    boundary: usize,
    old: &[ToolSpec],
    new: &[ToolSpec],
) {
    let previous = &requests[boundary - 1];
    let current = &requests[boundary];
    assert_eq!(previous["tools"], wait_schema::wire_tools(wire, old));
    assert_eq!(current["tools"], wait_schema::wire_tools(wire, new));
    let mut expected = super::nullable_oracle::predecessor(old_tools(new));
    assert_eq!(old, expected);
    let mut changed = Vec::new();
    for (old, new) in expected.iter_mut().zip(new) {
        if old.description != new.description || old.input_schema != new.input_schema {
            changed.push(old.name.clone());
            old.description.clone_from(&new.description);
            old.input_schema.clone_from(&new.input_schema);
        }
    }
    changed.sort_unstable();
    assert_eq!(changed, [REPORT, SAVE]);
    // Only the expectation carries the mark the current build gives these tools.
    assert_eq!(super::nullable_oracle::expected_all(&expected), new);
    let report = new.iter().find(|tool| tool.name == REPORT).unwrap();
    for word in ["report_offset", "shell_offset", "run"] {
        assert!(
            report.input_schema["properties"][word].is_object(),
            "{word}"
        );
    }
    let save = new.iter().find(|tool| tool.name == SAVE).unwrap();
    assert!(
        save.input_schema["properties"]["checks"]["items"]["oneOf"]
            .to_string()
            .contains("successful_shell_commands")
    );
    assert!(
        !previous["tools"]
            .to_string()
            .contains("successful_shell_commands")
    );
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let stable = |request: &Value| {
        let mut request = request.as_object().unwrap().clone();
        request.remove(history);
        request.remove("tools");
        request
    };
    let prefix = previous[history].as_array().unwrap();
    assert_eq!(
        &current[history].as_array().unwrap()[..prefix.len()],
        prefix
    );
    assert_eq!(stable(current), stable(previous));
}

struct NoHost;
impl EvaluatorHost for NoHost {
    fn deliver_notice(&self, _: &str, _: &str) -> Result<String, String> {
        Err("no run receives notices in this test".into())
    }
    fn reload_config(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The wire definition of `name` among the request's tools, on any wire.
fn definition<'a>(request: &'a Value, name: &str) -> &'a Value {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == name || tool["function"]["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not in the request's tools"))
}

fn description(definition: &Value) -> &str {
    definition["description"]
        .as_str()
        .or_else(|| definition["function"]["description"].as_str())
        .unwrap()
}

/// A finished evaluation with one replay whose stored final report spans several pages.
fn evaluation(user: &std::path::Path) {
    let dir = user.join("eval").join(EVALUATION);
    let run_dir = dir.join("runs").join("candidate-1");
    std::fs::create_dir_all(&run_dir).unwrap();
    let entry = RunEntry {
        label: "candidate".into(),
        index: 1,
        dir: "runs/candidate-1".into(),
        nonce: "nonce".into(),
        observed: None,
        started_at: "2026-10-20T00:00:00.000Z".into(),
        finished_at: Some("2026-10-20T00:10:00.000Z".into()),
        status: None,
    };
    let manifest = Manifest {
        thread_id: "thread-1".into(),
        source_db: "/nowhere/evorch-events.db".into(),
        start: StartSummary {
            project_root: "/project".into(),
            repository: "/project".into(),
            repo_prefix: String::new(),
            head_commit: "abc".into(),
            head_ref: None,
            diff_bytes: 0,
            untracked_entries: 0,
            captured_at_ns: 1,
        },
        original_turns: Vec::new(),
        problem: None,
        sample: None,
        verify: None,
        candidate_overlay: Some(String::new()),
        swapped_roles: Vec::new(),
        common_overlay: None,
        changes: Default::default(),
        pins: None,
        configurations: vec!["baseline".into(), "candidate".into()],
        repeat: 1,
        simulator: BindingSummary {
            source: "agents.worker".into(),
            binding: Default::default(),
        },
        budget: Default::default(),
        started_at: "2026-10-20T00:00:00.000Z".into(),
        finished_at: Some("2026-10-20T00:20:00.000Z".into()),
        runs: vec![entry],
    };
    eval::output::write_json(&dir.join(eval::output::MANIFEST_FILE), &manifest).unwrap();
    ReplayEvidence::build(
        "candidate",
        1,
        Status::Completed,
        &FinalOutput::Available {
            source: FinalSource::CompletedTurn,
            text: "final report line\n".repeat(600),
        },
        Some(&[]),
    )
    .write(&run_dir)
    .unwrap();
}

/// A call as the previous build could make it, kept in the history the successor resumes.
pub(super) fn legacy_call() -> ScriptedResponse {
    ScriptedResponse::tool_call(
        "legacy-report",
        MODEL,
        0,
        "legacy-report",
        REPORT,
        ["{}".to_owned()],
    )
}

fn page(id: &str, offset: usize) -> ScriptedResponse {
    ScriptedResponse::tool_call(
        id,
        MODEL,
        0,
        id,
        REPORT,
        [json!({"dir": EVALUATION, "run": "candidate-1", "report_offset": offset}).to_string()],
    )
}

#[tokio::test]
async fn evaluator_report_definitions_are_one_tools_only_boundary_and_pages_are_ordinary_calls() {
    for wire in [Wire::Responses, Wire::Codex] {
        non_handoff(wire).await;
    }
}

#[tokio::test]
async fn planned_evaluator_report_definitions_are_one_tools_only_boundary_and_unchanged_catalog_is_not_one()
 {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        recover_case(false, true, true, false, wire, SchemaCase::EvaluatorReport).await;
        recover_case(
            false,
            true,
            true,
            false,
            wire,
            SchemaCase::EvaluatorReportUnchanged,
        )
        .await;
    }
}

async fn non_handoff(wire: Wire) {
    let h = harness_with_wire(
        wire,
        vec![
            read_response(0),
            text_response("saved"),
            page("page-1", 0),
            page("page-2", 4096),
            text_response("resumed"),
            text_response("reuse"),
        ],
        1_000_000,
        Arc::new(BulkRead),
        Vec::new(),
        None,
        0.9,
        |_| {},
    );
    let mut current = settings(&h);
    let route = current.routing.routes["orchestrator"].clone();
    current.routing.routes.insert("evaluator".into(), route);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("evaluator-report.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let user = h._directory.path().join("evaluator-user");
    std::fs::create_dir_all(&user).unwrap();
    evaluation(&user);
    let tools = eval::evaluator::tools(EvaluatorContext {
        database: config.db_path.clone(),
        storage: storage.handle(),
        user_config_dir: user,
        catalog_dir: None,
        bus: Arc::new(EventBus::new(16)),
        host: Arc::new(NoHost),
        cli: None,
    });
    let predecessor = Arc::new(wait_schema::PredecessorCatalog {
        evaluator_report: true,
        ..Default::default()
    });
    let (old, _, mut old_receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        Some(predecessor.clone()),
    );
    let run = old
        .delegate_chat(
            "evaluator-report",
            Role::Evaluator,
            "Why did the reviewer miss it?".into(),
            RunConfig {
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            },
        )
        .unwrap();
    let mut events = through_phase(&mut old_receiver, run, AgentRunPhase::Waiting).await;
    old.stop(run, runtime::StopScope::SelfOnly).unwrap();
    events.extend(through_phase(&mut old_receiver, run, AgentRunPhase::Stopped).await);
    old.wait(run).await.unwrap();
    super::super::plan_cache::age_record(&config, run);

    let (new, _, mut receiver) = process_with_prompts(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        None,
        successor_prompts(),
    );
    new.resume_chat(
        run,
        RunConfig {
            conversation: true,
            interactive: true,
            keep_alive: true,
            ..Default::default()
        },
    )
    .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Read the candidate's final report".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.send_message(run, "Continue to verify prefix reuse".into())
        .unwrap();
    events.extend(through_phase(&mut receiver, run, AgentRunPhase::Waiting).await);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| request.body)
        .collect::<Vec<_>>();
    // sent, before, boundary (page 1 asked), page 2 asked, resumed, reuse
    assert_eq!(requests.len(), 6);
    let (sent, before, after) = (&requests[0], &requests[1], &requests[2]);
    assert!(
        before.to_string().contains("result-0: 日本語とASCII"),
        "the first request after the tool call carries its result"
    );
    assert_ne!(sent["input"], before["input"]);

    // Each side carries its build's words: the previous ones written out above, the new ones
    // the production tools declare.
    let production = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap()
            .description()
    };
    assert_eq!(description(definition(before, REPORT)), PREDECESSOR_REPORT);
    assert_eq!(description(definition(after, REPORT)), production(REPORT));
    assert_ne!(production(REPORT), PREDECESSOR_REPORT);
    let successor = predecessor.successor_tools.lock().unwrap().clone();
    let old_catalog = old_tools(&successor);
    assert_ne!(
        definition(before, SAVE),
        definition(after, SAVE),
        "the checks the Evaluator may save changed"
    );
    assert!(
        !definition(before, SAVE)
            .to_string()
            .contains("successful_shell_commands")
    );
    assert!(
        definition(after, SAVE)
            .to_string()
            .contains("successful_shell_commands")
    );
    assert_eq!(old_catalog.len(), successor.len());
    let sent_before = super::nullable_oracle::sent_now_all(before["tools"].clone());
    let (changed_before, changed_after) = (
        sent_before.as_array().unwrap(),
        after["tools"].as_array().unwrap(),
    );
    assert_eq!(changed_before.len(), changed_after.len());
    let differing = changed_before
        .iter()
        .zip(changed_after)
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(differing, 2, "only eval_report and eval_save_sample change");

    // Sent history (with its ToolResult) is an unchanged prefix, and the instructions of the
    // build that sent it stay although the successor's catalog says otherwise.
    let (old_input, new_input) = (
        before["input"].as_array().unwrap(),
        after["input"].as_array().unwrap(),
    );
    assert!(
        old_input.len() < new_input.len() && &new_input[..old_input.len()] == old_input.as_slice(),
        "the catalog change must not rewrite sent history"
    );
    for request in &requests {
        let wire_text = request.to_string();
        assert!(wire_text.contains(CONTRACT_BASELINE), "{wire_text}");
        assert!(
            !wire_text.contains(SUCCESSOR_BASELINE),
            "a resumed run regenerated its instructions"
        );
        assert_eq!(request["prompt_cache_key"], after["prompt_cache_key"]);
    }
    assert!(
        !after["prompt_cache_key"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove("input");
        object
    };
    assert_eq!(stable(before), stable(after));
    assert_append_only(wire.protocol(), sent, before).unwrap();

    // The two page reads and the turn after them are ordinary calls on the new prefix: the
    // catalog is the boundary's, every request appends to the previous one, and each page
    // result stays in the history as it was sent.
    for pair in requests[2..].windows(2) {
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    let (first_page, second_page, last) = (&requests[3], &requests[4], &requests[5]);
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    let count = |request: &Value| {
        request[history]
            .to_string()
            .matches("next_report_offset")
            .count()
    };
    assert_eq!(
        (count(first_page), count(second_page), count(last)),
        (1, 2, 2)
    );
    assert!(
        second_page.to_string().contains(r#"\"offset\":4096"#),
        "the second page starts where the first one ended"
    );

    // The input-derived cache agrees: only the boundary request is cold, and every request
    // after it, the page reads included, reads the whole previous request.
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert_eq!(usage[1].1, usage[0].0, "the old build reuses its prefix");
    assert!(
        usage[2].1 < usage[1].0,
        "the changed catalog is a one-request cold boundary"
    );
    for at in 3..usage.len() {
        assert_eq!(
            usage[at].1,
            usage[at - 1].0,
            "request {at} reuses the prefix"
        );
    }
    assert_eq!(h.mock.remaining_scripts(), 0);
}
