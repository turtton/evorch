//! The Evaluator's `eval_start` description no longer says the user must approve a launch.
//! A conversation that already ran a read-only tool under the previous description resumes on
//! a build whose catalog differs only in that text, and whose instruction catalog differs too:
//! one tools-only, one-request cache boundary on the Evaluator path. The real Evaluator tools
//! supply the new description; only catalog selection of the predecessor is emulated, as for
//! the other catalog changes in this suite.
use super::*;
use eval::evaluator::{EvaluatorContext, EvaluatorHost};
use providers::ToolSpec;

const TOOL: &str = "eval_start";

/// `eval_start` as the build before the approval was removed described it, written out
/// rather than derived from the successor.
const PREDECESSOR_DESCRIPTION: &str = "Start an evaluation of a candidate overlay on a pinned sample, optionally with other samples as regression checks. The user is shown the samples, replay counts, models, overlays, a cost estimate with the budget's conversion to money and what is billed outside it, and the stop conditions, and must approve; the call waits for that answer, and the evaluation runs only on the inputs that were shown. Each sample then replays in the background, and a notice arrives when all have ended. Defaults: repeat eval.repeat_target for the sample, eval.repeat_regression for regression samples.";

pub(super) fn old_tools(successor: &[ToolSpec]) -> Vec<ToolSpec> {
    let mut old = successor.to_vec();
    let start = old
        .iter_mut()
        .find(|tool| tool.name == TOOL)
        .expect("eval_start is in the Evaluator's catalog");
    start.description = PREDECESSOR_DESCRIPTION.into();
    start.description_overridden = false;
    old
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

#[tokio::test]
async fn evaluator_start_description_change_is_one_tools_only_boundary_and_reuses_the_new_prefix() {
    for wire in [Wire::Responses, Wire::Codex] {
        non_handoff(wire).await;
    }
}

async fn non_handoff(wire: Wire) {
    let h = harness_with_wire(
        wire,
        vec![
            read_response(0),
            text_response("saved"),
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
        db_path: h._directory.path().join("evaluator-start.db"),
        ..Default::default()
    };
    let storage = storage::Storage::open(config.clone()).unwrap();
    let user = h._directory.path().join("evaluator-user");
    std::fs::create_dir_all(&user).unwrap();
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
        evaluator_start_description: true,
        ..Default::default()
    });
    let (old, _, mut old_receiver) = process_with_tools_and_catalog(
        &h,
        &current,
        &storage,
        &config,
        Arc::new(BulkRead),
        tools.clone(),
        Some(predecessor),
    );
    let run = old
        .delegate_chat(
            "evaluator-start",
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
    new.send_message(run, "Continue after the catalog update".into())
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
        .map(|request| super::flat_tools_body(request.body))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 4);
    let (sent, before, after, reuse) = (&requests[0], &requests[1], &requests[2], &requests[3]);

    // The previous build's request carried the read-only result; it is in the sent prefix.
    assert!(
        before.to_string().contains("result-0: 日本語とASCII"),
        "the first request after the tool call carries its result"
    );
    assert_ne!(sent["input"], before["input"]);

    // Only the description of eval_start differs, and each side carries its build's text:
    // the previous one written out above, the new one the production tool declares.
    let production = tools
        .iter()
        .find(|tool| tool.name() == TOOL)
        .unwrap()
        .description();
    assert_eq!(
        description(definition(before, TOOL)),
        PREDECESSOR_DESCRIPTION
    );
    assert_eq!(description(definition(after, TOOL)), production);
    assert_ne!(production, PREDECESSOR_DESCRIPTION);
    let mut expected_tools = super::nullable_oracle::sent_now_all(before["tools"].clone());
    let at = expected_tools
        .as_array()
        .unwrap()
        .iter()
        .position(|tool| tool["name"] == TOOL || tool["function"]["name"] == TOOL)
        .unwrap();
    let entry = &mut expected_tools[at];
    let text = if entry["description"].is_string() {
        &mut entry["description"]
    } else {
        &mut entry["function"]["description"]
    };
    *text = Value::String(production.to_owned());
    assert_eq!(
        after["tools"], expected_tools,
        "only the eval_start description changes"
    );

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
    }

    // Affinity is a real key and the same one before and after the boundary.
    let key = after["prompt_cache_key"].as_str().unwrap_or_default();
    assert!(!key.is_empty(), "the request carries no prompt_cache_key");
    for request in &requests {
        assert_eq!(request["prompt_cache_key"], after["prompt_cache_key"]);
    }
    let stable = |request: &Value| {
        let mut object = request.as_object().unwrap().clone();
        object.remove("tools");
        object.remove("input");
        object
    };
    assert_eq!(stable(before), stable(after));

    // The next turn reuses the new prefix.
    assert_eq!(reuse["tools"], after["tools"]);
    assert_append_only(wire.protocol(), after, reuse).unwrap();
    assert_append_only(wire.protocol(), sent, before).unwrap();

    // The input-derived cache agrees: only the boundary request is cold, and the next one
    // reads the whole previous request.
    let usage = completed_requests(&events, run);
    assert_eq!(usage.len(), requests.len());
    assert_eq!(usage[1].1, usage[0].0, "the old build reuses its prefix");
    assert!(
        usage[2].1 < usage[1].0,
        "the changed catalog is a one-request cold boundary"
    );
    assert_eq!(usage[3].1, usage[2].0);
    assert_eq!(h.mock.remaining_scripts(), 0);
}
