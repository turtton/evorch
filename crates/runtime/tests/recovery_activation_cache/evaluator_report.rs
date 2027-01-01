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
pub(super) use crate::evaluator_report_fixture::old_tools;
use crate::evaluator_report_fixture::{
    EVALUATION, PREDECESSOR_REPORT, REPORT, SAVE, evaluation, evaluator_tools,
};
use providers::ToolSpec;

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
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
        non_handoff(wire).await;
    }
}

#[tokio::test]
async fn planned_unchanged_evaluator_report_catalog_is_not_a_boundary() {
    for wire in [Wire::ChatCompletions, Wire::Responses, Wire::Codex] {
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
            legacy_call(),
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
    current.agents.roles.evaluator.generation.temperature = Some(0.25);
    current.agents.roles.evaluator.generation.max_tokens = Some(321);
    let config = storage::StorageConfig {
        db_path: h._directory.path().join("evaluator-report.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let user = h._directory.path().join("evaluator-user");
    std::fs::create_dir_all(&user).unwrap();
    evaluation(&user);
    let tools = evaluator_tools(
        config.db_path.clone(),
        &storage,
        &user,
        &Arc::new(EventBus::new(16)),
    );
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
    let affinity = super::evaluation_wait::affinity_key(&old, run);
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
    assert_eq!(super::evaluation_wait::affinity_key(&new, run), affinity);
    new.cancel(run).unwrap();
    new.wait(run).await.unwrap();

    let requests = h
        .mock
        .recorded_requests()
        .into_iter()
        .filter(|request| request.path == wire.path())
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    // legacy call asked, read asked, before, boundary (page 1 asked), page 2 asked, resumed,
    // reuse
    assert_eq!(requests.len(), 7);
    let (sent, before, after) = (&requests[1], &requests[2], &requests[3]);
    let history = if matches!(wire, Wire::ChatCompletions) {
        "messages"
    } else {
        "input"
    };
    assert!(
        before.to_string().contains("result-0: 日本語とASCII"),
        "the first request after the tool call carries its result"
    );
    let kept = before[history].to_string();
    assert!(
        kept.contains("legacy-report") && kept.contains(EVALUATION),
        "the previous build's eval_report call and its result are in the sent history"
    );
    assert_ne!(sent[history], before[history]);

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

    // The whole catalog on the wire, before and after, is the expected one, and sent history
    // (with the old call) is an unchanged prefix.
    let old_wire_catalog = super::nullable_oracle::predecessor(old_catalog);
    assert_transition(wire, &requests, 3, &old_wire_catalog, &successor);
    assert!(before[history].as_array().unwrap().len() < after[history].as_array().unwrap().len());
    // The instructions of the build that sent the history stay although the successor's catalog
    // says otherwise.
    for request in &requests {
        let wire_text = request.to_string();
        assert!(wire_text.contains(CONTRACT_BASELINE), "{wire_text}");
        assert!(
            !wire_text.contains(SUCCESSOR_BASELINE),
            "a resumed run regenerated its instructions"
        );
        // The wire key is the run's affinity. Chat Completions sends none, so the saved key
        // above is its only evidence.
        let wire_key = (!matches!(wire, Wire::ChatCompletions)).then_some(affinity.as_str());
        assert_eq!(request["prompt_cache_key"].as_str(), wire_key);
    }
    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove(history);
        object
    };
    assert_eq!(stable(before), stable(after));
    for pair in requests[..3].windows(2) {
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }

    // The two page reads and the turn after them are ordinary calls on the new prefix: the
    // catalog is the boundary's, every request appends to the previous one, and each page
    // result stays in the history as it was sent.
    for pair in requests[3..].windows(2) {
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        assert_append_only(wire.protocol(), &pair[0], &pair[1]).unwrap();
    }
    let (first_page, second_page, last) = (&requests[4], &requests[5], &requests[6]);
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
    for at in 1..3 {
        assert_eq!(
            usage[at].1,
            usage[at - 1].0,
            "the old build reuses its prefix"
        );
    }
    assert!(
        usage[3].1 < usage[2].0,
        "the changed catalog is a one-request cold boundary"
    );
    for at in 4..usage.len() {
        assert_eq!(
            usage[at].1,
            usage[at - 1].0,
            "request {at} reuses the prefix"
        );
    }
    super::evaluation_wait::assert_restart_tools_diagnoses(&events, requests.len(), 3);
    assert_eq!(h.mock.remaining_scripts(), 0);
}
